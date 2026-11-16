//! Account ownership queries share the running app's authenticated session.
//! Public metadata and installed files never confer ownership.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const MAX_APPS: usize = 128;
/// Ownership only changes with the license list, which clears the cache
/// (`answer`); the age limit bounds anything that goes unnoticed.
const TTL: Duration = Duration::from_secs(600);
/// Games poll ownership from their main thread, so an entry past `TTL` is
/// still answered at once while a background task refreshes it. Beyond this
/// age (the refresh kept failing) the old answer is no longer trusted and the
/// next call asks Steam directly.
const STALE_LIMIT: Duration = Duration::from_secs(1800);

#[derive(Debug, PartialEq, Eq)]
enum Lookup {
    Fresh(bool),
    /// Past `TTL` but within `STALE_LIMIT`: usable while a refresh runs.
    Stale(bool),
    Missing,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<u32, (Instant, bool)>,
    /// Apps with a background refresh in flight.
    refreshing: BTreeSet<u32>,
    /// Bumped by `clear`; a refresh started under an older value is dropped.
    epoch: u64,
}

impl State {
    fn lookup(&mut self, app_id: u32, now: Instant) -> Lookup {
        self.entries
            .retain(|_, (at, _)| now.saturating_duration_since(*at) < STALE_LIMIT);
        match self.entries.get(&app_id) {
            Some((at, owned)) if now.saturating_duration_since(*at) < TTL => Lookup::Fresh(*owned),
            Some((_, owned)) => Lookup::Stale(*owned),
            None => Lookup::Missing,
        }
    }

    fn record(&mut self, app_id: u32, owned: bool, now: Instant) {
        if self.entries.len() >= MAX_APPS
            && !self.entries.contains_key(&app_id)
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(id, _)| *id)
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(app_id, (now, owned));
    }
}

#[derive(Default)]
pub(super) struct Service {
    state: Arc<std::sync::Mutex<State>>,
    /// License list generation the entries were answered under.
    licenses: u64,
}

fn lock(state: &std::sync::Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Asks Steam with a CM ownership ticket (the ticket is never forwarded).
async fn fetch(
    connection: &Connection,
    running_app: u32,
    target_app: u32,
    events: &Option<EventSender>,
) -> Result<bool, &'static str> {
    let request = CMsgClientGetAppOwnershipTicket {
        app_id: Some(target_app),
        ..Default::default()
    };
    let response = timeout(
        Duration::from_secs(5),
        connection.job::<_, CMsgClientGetAppOwnershipTicketResponse>(request),
    )
    .await;
    let owned = match response {
        Ok(Ok(response)) => owns_app(&response, target_app)?,
        _ => return Err("App ownership request failed or timed out"),
    };
    events::emit(
        events,
        running_app,
        Direction::ToSteam,
        "CM",
        "ClientGetAppOwnershipTicket",
        format!("app {target_app}: owned={owned} (ticket not forwarded)"),
    );
    Ok(owned)
}

impl Service {
    pub(super) fn clear(&mut self) {
        let mut state = lock(&self.state);
        state.entries.clear();
        state.epoch += 1;
    }

    /// Ownership for the game's API calls (BIsSubscribedApp and friends): the
    /// session's license list from Steam, which Valve's client answers from
    /// too, proves ownership at once; an absent app is asked with a CM ticket.
    /// Answers hold until Steam sends a new license list (`licenses` changes);
    /// an aged answer is served while a background task renews it, so the
    /// game thread never waits on the CM round trip for an app it asked about
    /// before.
    pub(super) async fn answer(
        &mut self,
        connection: &Connection,
        running_app: u32,
        target_app: u32,
        events: &Option<EventSender>,
        licenses: u64,
    ) -> Response {
        if target_app == 0 {
            return Response::Error {
                message: "Ownership requires a nonzero app ID".into(),
            };
        }
        if licenses != self.licenses {
            self.clear();
            self.licenses = licenses;
        }
        let now = Instant::now();
        let epoch;
        let found = {
            let mut state = lock(&self.state);
            epoch = state.epoch;
            let mut found = state.lookup(target_app, now);
            if found != Lookup::Fresh(true)
                && crate::library::cached_ownership(connection)
                    .is_some_and(|(apps, _)| apps.contains(&target_app))
            {
                state.record(target_app, true, now);
                found = Lookup::Fresh(true);
            }
            found
        };
        match found {
            Lookup::Fresh(owned) => Response::Ownership { owned },
            Lookup::Stale(owned) => {
                self.refresh(connection, running_app, target_app, events, epoch);
                Response::Ownership { owned }
            }
            Lookup::Missing => {
                self.query(connection, running_app, target_app, events)
                    .await
            }
        }
    }

    /// Renews one aged entry off the caller's thread. A failed or superseded
    /// refresh leaves the entry to age out at `STALE_LIMIT`, never to be
    /// extended by it.
    fn refresh(
        &self,
        connection: &Connection,
        running_app: u32,
        target_app: u32,
        events: &Option<EventSender>,
        epoch: u64,
    ) {
        if !lock(&self.state).refreshing.insert(target_app) {
            return;
        }
        let state = self.state.clone();
        let connection = connection.clone();
        let events = events.clone();
        tokio::spawn(async move {
            let result = fetch(&connection, running_app, target_app, &events).await;
            let mut state = lock(&state);
            state.refreshing.remove(&target_app);
            if let Ok(owned) = result
                && state.epoch == epoch
            {
                state.record(target_app, owned, Instant::now());
            }
        });
    }

    /// Authoritative ownership: this service's cache while fresh, else a CM
    /// ownership ticket. Never answers from an aged entry.
    pub(super) async fn query(
        &mut self,
        connection: &Connection,
        running_app: u32,
        target_app: u32,
        events: &Option<EventSender>,
    ) -> Response {
        if target_app == 0 {
            return Response::Error {
                message: "Ownership requires a nonzero app ID".into(),
            };
        }
        let epoch = {
            let mut state = lock(&self.state);
            if let Lookup::Fresh(owned) = state.lookup(target_app, Instant::now()) {
                return Response::Ownership { owned };
            }
            state.epoch
        };
        match fetch(connection, running_app, target_app, events).await {
            Ok(owned) => {
                let mut state = lock(&self.state);
                if state.epoch == epoch {
                    state.record(target_app, owned, Instant::now());
                }
                Response::Ownership { owned }
            }
            Err(message) => Response::Error {
                message: message.into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_is_separate_for_each_app_serves_stale_then_expires_and_clears() {
        let now = Instant::now();
        let mut service = Service::default();
        let mut state = lock(&service.state);
        state.record(10, true, now);
        state.record(11, false, now);
        assert_eq!(state.lookup(10, now), Lookup::Fresh(true));
        assert_eq!(state.lookup(11, now), Lookup::Fresh(false));
        assert_eq!(state.lookup(12, now), Lookup::Missing);
        assert_eq!(state.lookup(10, now + TTL), Lookup::Stale(true));
        assert_eq!(
            state.lookup(11, now + STALE_LIMIT - Duration::from_secs(1)),
            Lookup::Stale(false)
        );
        assert_eq!(state.lookup(10, now + STALE_LIMIT), Lookup::Missing);
        assert!(state.entries.is_empty());
        state.record(10, true, now + TTL);
        drop(state);
        service.clear();
        let mut state = lock(&service.state);
        assert_eq!(state.lookup(10, now + TTL), Lookup::Missing);
        assert_eq!(state.epoch, 1);
    }

    #[test]
    fn ownership_cache_bounds_distinct_targets_and_evicts_oldest() {
        let now = Instant::now();
        let service = Service::default();
        let mut state = lock(&service.state);
        for id in 1..=MAX_APPS as u32 {
            state.record(id, true, now + Duration::from_millis(id.into()));
        }
        state.record(1000, false, now + Duration::from_secs(1));
        assert_eq!(state.entries.len(), MAX_APPS);
        assert!(!state.entries.contains_key(&1));
        assert_eq!(
            state.lookup(1000, now + Duration::from_secs(1)),
            Lookup::Fresh(false)
        );
        assert_eq!(
            state.lookup(2, now + Duration::from_secs(1)),
            Lookup::Fresh(true)
        );
    }
}
