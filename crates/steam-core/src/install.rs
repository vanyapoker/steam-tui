//! Rust-only depot installation. Downloaded data is never executed. Files are
//! verified in a private, same-filesystem stage before a journaled commit.
//! Cancellation is honored until commit; callers must await `run`, not abort it.
//! A `PauseGate` holds the download between chunks and resumes without redoing
//! preflight; cancelling while paused still ends the job as Cancelled.
//! Staged chunk writes are not fsynced: resume re-hashes every chunk from disk.
//! Like Valve's client, the check after a download is a quick scan: every chunk
//! of every file must be accounted for (downloaded and verified, or re-verified
//! from disk by the resume scan or copied from a hash-verified old file), and
//! each staged file must exist with exactly its manifest size. Whole-file SHA1
//! hashing, Valve's full scan, is opt-in through `STEAM_TUI_FULL_VERIFY=1`; it
//! then runs as each file completes while later files still download, and
//! `finish_stage` hashes the rest in parallel. Either way one filesystem barrier
//! makes the stage durable before anything is committed.
//! Changed local managed files are retained under `.steam-tui/preserved`; files
//! absent from new depots are deleted only when their old manifest proves that they
//! are unchanged and not supplied by any remaining depot.
//!
//! Safety boundary: Linux filesystems with working rename, flock, fsync and
//! symlinks are required. Existing updates stay in their original library.
//! Steam must be closed; observable Steam/game processes and live Steam PID
//! markers cause refusal. Other same-user programs do not honor our locks, so
//! do not edit library paths while committing. Unreadable /proc environments
//! cannot establish that a process is a game. Symlinks never escape the game
//! tree and directory/file collisions require explicit user action.
//! UserConfig defaults are verified but never replace existing configuration.
//! Live DLC requests use a separate, validated same-build scope: unrelated depot
//! manifests stay fixed and only DLC-owned/overlaid paths may change. Normal
//! updates still require the game to be closed; Valve clients always prohibit
//! library mutation. Cached manifest receipts are bound to installed metadata
//! and contain file/chunk hashes, never keys or account credentials.
//! Depot install scripts are downloaded as data, never executed by the installer.
//! Verified script receipts are processed by launch-time setup in the game's
//! Proton prefix; Steam-dependent DRM remains a launch limitation.
mod download;
pub(crate) mod filesystem;
mod pipeline;
#[cfg(test)]
pub(crate) mod tests;
mod transaction;
mod uninstall;
pub mod workshop;

use crate::catalog::{DepotSpec, InstallPlan};
#[cfg(test)]
use crate::content;
use crate::content::{ContentClient, DepotFile, DepotManifest};
use crate::installed::InstalledGame;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error as StdError;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use steam_vent::Connection;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

pub type Error = Box<dyn StdError + Send + Sync>;
pub(crate) type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Clone)]
pub struct Destination {
    /// A library root, not its steamapps/common directory.
    pub path: PathBuf,
    pub free_bytes: Option<u64>,
    pub available: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InstallRequest {
    pub plan: InstallPlan,
    pub destination: PathBuf,
    pub steam_root: PathBuf,
    pub account: String,
    pub existing: Option<InstalledGame>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum InstallPhase {
    Preparing,
    Downloading,
    Verifying,
    Committing,
    Finished,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct InstallProgress {
    pub app_id: u32,
    pub phase: InstallPhase,
    /// Verified uncompressed depot bytes, including verified reused bytes.
    pub completed_bytes: u64,
    pub total_bytes: u64,
    /// Compressed bytes requested from the CDN, excluding reused chunks.
    pub downloaded_bytes: u64,
    pub total_download_bytes: u64,
    /// Verifying phase: bytes of staged files hashed so far and in total.
    pub verify_bytes_done: u64,
    pub verify_bytes_total: u64,
    pub message: String,
}

/// Blocking filesystem work; call from spawn_blocking in an async UI.
pub fn destinations(steam_root: Option<&Path>) -> Result<Vec<Destination>> {
    let root = crate::installed::discover_root(steam_root)?;
    let mut warnings = Vec::new();
    let paths = crate::installed::library_roots(&root, &mut warnings);
    paths.iter().map(|path| destination(path)).collect()
}

/// Inspect the nearest existing parent for a new custom library, without
/// creating it. Available space is statvfs f_bavail (the caller's usable space).
pub fn destination(path: &Path) -> Result<Destination> {
    filesystem::destination(path)
}

/// Recover interrupted commits before displaying/launching this library's games.
/// This is blocking and refuses recovery while Steam or the affected game runs.
/// A run also performs recovery automatically before opening its stage.
pub fn recover(destination: &Path) -> Result<()> {
    transaction::recover(destination)
}

/// Blocking; refuses while Steam or the game runs. Keeps compatdata, workshop
/// content and preserved originals.
pub fn uninstall(game: &InstalledGame) -> Result<()> {
    uninstall::run(game)
}

fn failure(message: impl Into<String>) -> Error {
    std::io::Error::other(message.into()).into()
}

async fn blocking<T, F>(action: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|e| failure(format!("Installer filesystem worker failed: {e}")))?
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(failure(
            "Installation cancelled; verified staging data is retained for resume",
        ))
    } else {
        Ok(())
    }
}

/// Shared pause switch. Clones control the same flag, so the UI keeps one while
/// the job holds another. Only the Downloading phase honors it, between chunks:
/// admitted chunks finish, and preflight and commit never block.
#[derive(Clone, Debug)]
pub struct PauseGate(Arc<watch::Sender<bool>>);

impl Default for PauseGate {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(false)))
    }
}

impl PauseGate {
    pub fn set(&self, paused: bool) {
        self.0.send_replace(paused);
    }

    pub fn is_paused(&self) -> bool {
        *self.0.borrow()
    }
}

/// Returns at once when not paused; otherwise waits for resume or cancellation
/// (cancellation takes the usual cancelled-error path in the caller).
pub(crate) async fn wait_while_paused(gate: &PauseGate, cancel: &CancellationToken) -> Result<()> {
    if !gate.is_paused() {
        return Ok(());
    }
    let mut paused = gate.0.subscribe();
    tokio::select! {
        _ = cancel.cancelled() => check_cancel(cancel),
        _ = paused.wait_for(|paused| !*paused) => Ok(()),
    }
}

fn report(sender: &mpsc::Sender<InstallProgress>, value: &InstallProgress) {
    // Never wait on a UI which may itself be awaiting installer shutdown.
    let _ = sender.try_send(value.clone());
}

#[derive(Clone)]
struct PlannedFile {
    depot: DepotSpec,
    file: DepotFile,
}

#[derive(Clone)]
struct ReusableChunk {
    path: PathBuf,
    offset: u64,
    size: u32,
}

/// Chunks checked per blocking resume-scan call; bounds the silence before the
/// first progress report on a large file.
const SCAN_WINDOW: usize = 32;
/// Chunks (across files) gathered before they are scanned and downloaded together.
const GROUP_CHUNKS: usize = 256;
/// Minimum spacing of per-chunk progress reports.
const CHUNK_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const REUSE_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
const VERIFY_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

#[derive(Default)]
struct Group {
    /// Files not yet created in the stage.
    prepare: Vec<usize>,
    /// (file index, chunk range) windows to scan and download.
    items: Vec<(usize, std::ops::Range<usize>)>,
    /// Files whose last window is in this group.
    complete: Vec<usize>,
    chunks: usize,
}

/// Whether the file's content is staged by this install.
fn is_staged(layout: &Layout, file: &DepotFile) -> bool {
    !layout
        .active
        .as_ref()
        .is_some_and(|paths| !paths.contains(&file.path))
        && file.flags & (64 | 512) == 0
}

/// Walks the layout's files and cuts them into groups. Files are grouped so
/// many small files share one scan and one download pipeline instead of
/// paying a blocking round trip and an idle pipeline each.
struct GroupCursor {
    layout: Arc<Layout>,
    file: usize,
    chunk: usize,
}

impl GroupCursor {
    fn next_group(&mut self, cancel: &CancellationToken) -> Result<Option<Group>> {
        let mut group = Group::default();
        while let Some(planned) = self.layout.files.get(self.file) {
            let file = &planned.file;
            if self.chunk == 0 {
                check_cancel(cancel)?;
                if !is_staged(&self.layout, file) {
                    self.file += 1;
                    continue;
                }
                group.prepare.push(self.file);
            }
            let chunks = file.chunks.len();
            if chunks == 0 {
                group.complete.push(self.file);
            }
            while self.chunk < chunks {
                let start = self.chunk;
                let end = (start + SCAN_WINDOW).min(chunks);
                group.items.push((self.file, start..end));
                group.chunks += end - start;
                if end == chunks {
                    group.complete.push(self.file);
                }
                self.chunk = end;
                if group.chunks >= GROUP_CHUNKS {
                    if end == chunks {
                        self.file += 1;
                        self.chunk = 0;
                    }
                    return Ok(Some(group));
                }
            }
            self.file += 1;
            self.chunk = 0;
        }
        Ok((!group.items.is_empty() || !group.prepare.is_empty()).then_some(group))
    }
}

struct ScannedGroup {
    group: Group,
    reused: Vec<Vec<bool>>,
}

struct Installer<'a> {
    client: &'a ContentClient,
    session: &'a Arc<transaction::Session>,
    layout: &'a Arc<Layout>,
    cancel: &'a CancellationToken,
    pause: &'a PauseGate,
    progress: &'a mpsc::Sender<InstallProgress>,
    status: &'a mut InstallProgress,
    last_report: &'a mut std::time::Instant,
    ledger: &'a mut StagedLedger,
    early: &'a mut Option<EarlyVerifier>,
    cursor: GroupCursor,
}

impl pipeline::Stages for Installer<'_> {
    type Group = Group;
    type Scanned = ScannedGroup;

    fn next(&mut self) -> Result<Option<Group>> {
        self.cursor.next_group(self.cancel)
    }

    fn scan(&self, group: Group) -> tokio::task::JoinHandle<Result<ScannedGroup>> {
        let (s, l, token) = (
            Arc::clone(self.session),
            Arc::clone(self.layout),
            self.cancel.clone(),
        );
        // One blocking call creates the files and decides, in parallel, which
        // chunks are already valid; only the missing ones are downloaded.
        tokio::task::spawn_blocking(move || {
            for &file_index in &group.prepare {
                s.prepare_file(&l.files[file_index].file)?;
            }
            let windows: Vec<_> = group
                .items
                .iter()
                .map(|(file_index, range)| (&l.files[*file_index].file, range.clone()))
                .collect();
            let reused = s.reuse_scan(&windows, &l.reuse, &token)?;
            Ok(ScannedGroup { group, reused })
        })
    }

    async fn finish(&mut self, scanned: ScannedGroup) -> Result<()> {
        let (client, session, layout, cancel, pause, progress) = (
            self.client,
            self.session,
            self.layout,
            self.cancel,
            self.pause,
            self.progress,
        );
        if self.last_report.elapsed() >= REUSE_REPORT_INTERVAL {
            self.status.message = "Reusing unchanged data".into();
            report(progress, self.status);
        }
        let ScannedGroup { mut group, reused } = scanned;
        let complete = std::mem::take(&mut group.complete);
        let mut missing = Vec::new();
        for ((file_index, range), flags) in group.items.iter().zip(&reused) {
            let file = &layout.files[*file_index].file;
            for (offset, chunk) in file.chunks[range.clone()].iter().enumerate() {
                if flags[offset] {
                    self.ledger.mark(*file_index, range.start + offset);
                    self.status.total_download_bytes -= u64::from(chunk.compressed_size);
                    self.status.completed_bytes += u64::from(chunk.uncompressed_size);
                } else {
                    let charge =
                        2 * chunk.compressed_size as usize + chunk.uncompressed_size as usize;
                    missing.push(((*file_index, range.start + offset), charge));
                }
            }
        }
        if self.last_report.elapsed() >= REUSE_REPORT_INTERVAL || missing.is_empty() {
            self.status.message = "Checked staged data".into();
            report(progress, self.status);
            *self.last_report = std::time::Instant::now();
        }
        let mut candidates = BTreeMap::<u32, (DepotSpec, u64)>::new();
        for ((file_index, chunk_index), _) in &missing {
            let planned = &layout.files[*file_index];
            candidates
                .entry(planned.depot.depot_id)
                .or_insert_with(|| (planned.depot.clone(), 0))
                .1 += u64::from(planned.file.chunks[*chunk_index].compressed_size);
        }
        let mut patches = BTreeMap::new();
        for (id, (depot, missing_bytes)) in candidates {
            if let Some(source) = session.source_manifest(id) {
                let (patch, downloaded) =
                    client.patch(&depot, source, missing_bytes, cancel).await?;
                self.status.downloaded_bytes += downloaded;
                self.status.total_download_bytes += downloaded;
                if let Some(patch) = patch {
                    patches.insert(id, patch);
                }
            }
        }
        // Reserve source and dictionary copies as well as the ordinary chunk's
        // buffers. Large reconstructions that do not fit use ordinary chunks.
        for ((file_index, chunk_index), charge) in &mut missing {
            let planned = &layout.files[*file_index];
            let chunk = &planned.file.chunks[*chunk_index];
            if let Some(source) = patches
                .get(&planned.depot.depot_id)
                .and_then(|p| p.entry(&chunk.id))
                .and_then(|e| layout.reuse.get(&e.source))
            {
                let extra = 3 * source.size as usize;
                if *charge + extra <= download::BUFFER_BUDGET {
                    *charge += extra;
                }
            }
        }
        let ledger = &mut *self.ledger;
        let status = &mut *self.status;
        let last_report = &mut *self.last_report;
        download::run(
            missing,
            cancel,
            pause,
            |(file_index, chunk_index)| {
                let token = cancel.clone();
                let (s, l) = (Arc::clone(session), Arc::clone(layout));
                let patches = &patches;
                async move {
                    let planned = &l.files[file_index];
                    let chunk = &planned.file.chunks[chunk_index];
                    let patched = if let Some(patch) = patches.get(&planned.depot.depot_id)
                        && let Some(entry) = patch.entry(&chunk.id)
                        && let Some(source) = l.reuse.get(&entry.source)
                        && 2 * chunk.compressed_size as usize
                            + chunk.uncompressed_size as usize
                            + 3 * source.size as usize
                            <= download::BUFFER_BUDGET
                    {
                        let (patch, source, target, hash, session) = (
                            Arc::clone(patch),
                            source.clone(),
                            chunk.clone(),
                            entry.source,
                            Arc::clone(&s),
                        );
                        blocking(move || {
                            let Some(bytes) = session.patch_source(&source, &hash)? else {
                                return Ok(None);
                            };
                            Ok(patch.reconstruct(&target, &bytes).ok())
                        })
                        .await
                        .unwrap_or(None)
                    } else {
                        None
                    };
                    check_cancel(&token)?;
                    let (bytes, downloaded) = match patched {
                        Some(bytes) => (bytes, 0),
                        None => (
                            client.chunk(&planned.depot, chunk, &token).await?,
                            u64::from(chunk.compressed_size),
                        ),
                    };
                    blocking(move || {
                        check_cancel(&token)?;
                        let file = &l.files[file_index].file;
                        s.write_downloaded_chunk(&file.path, &file.chunks[chunk_index], &bytes)
                    })
                    .await?;
                    Ok((file_index, chunk_index, downloaded))
                }
            },
            |(file_index, chunk_index, downloaded)| {
                ledger.mark(file_index, chunk_index);
                let file = &layout.files[file_index].file;
                let chunk = &file.chunks[chunk_index];
                status.downloaded_bytes += downloaded;
                status.total_download_bytes -= u64::from(chunk.compressed_size) - downloaded;
                status.completed_bytes += u64::from(chunk.uncompressed_size);
                if last_report.elapsed() >= CHUNK_REPORT_INTERVAL {
                    status.message = format!("Downloaded {}", file.path.display());
                    report(progress, status);
                    *last_report = std::time::Instant::now();
                }
            },
        )
        .await?;
        status.message = "Downloaded".into();
        report(progress, status);
        *last_report = std::time::Instant::now();
        // The group is fully written: with full verification its finished
        // files can be hashed now, while the next group downloads.
        if let Some(early) = self.early.as_mut() {
            complete.into_iter().for_each(|index| early.submit(index));
            early.reap()?;
        }
        Ok(())
    }
}

/// Live counters shared between the verification worker threads and the async
/// side, which polls them for progress reports.
#[derive(Default)]
struct VerifyProgress {
    bytes: AtomicU64,
    files: AtomicU64,
    current: Mutex<String>,
}

impl VerifyProgress {
    fn begin(&self, path: &Path) {
        *self.current.lock() = path.display().to_string();
    }

    fn add_bytes(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn finish_file(&self) {
        self.files.fetch_add(1, Ordering::Relaxed);
    }

    /// Bytes hashed, files finished, and the most recently started file.
    fn snapshot(&self) -> (u64, u64, String) {
        (
            self.bytes.load(Ordering::Relaxed),
            self.files.load(Ordering::Relaxed),
            self.current.lock().clone(),
        )
    }
}

/// How a finished stage is checked before it is committed.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum VerifyMode {
    /// Every chunk accounted for, each file present with its manifest size.
    Quick,
    /// Quick checks plus a whole-file SHA1 of every staged file.
    Full,
}

impl VerifyMode {
    fn from_environment() -> Self {
        match std::env::var("STEAM_TUI_FULL_VERIFY").as_deref() {
            Ok("1" | "true" | "yes" | "on") => Self::Full,
            _ => Self::Quick,
        }
    }
}

/// Records which chunks of the stage are known good: downloaded and written
/// after verification, or validated from disk by the resume scan, or copied
/// from a hash-verified old file. The quick scan refuses to commit while any
/// expected chunk is unaccounted for, which is what makes a size check
/// meaningful for files created at their full length up front.
#[derive(Default)]
struct StagedLedger {
    files: HashMap<usize, Vec<bool>>,
}

impl StagedLedger {
    /// Expects `chunks` chunks of `layout.files[file]`, none staged yet.
    fn expect(&mut self, file: usize, chunks: usize) {
        self.files.insert(file, vec![false; chunks]);
    }

    fn mark(&mut self, file: usize, chunk: usize) {
        if let Some(slot) = self.files.get_mut(&file).and_then(|f| f.get_mut(chunk)) {
            *slot = true;
        }
    }

    /// Fails naming the first expected chunk that was never staged.
    fn ensure_complete(&self, layout: &Layout) -> Result<()> {
        let mut missing = 0usize;
        let mut first = None;
        for (&file, chunks) in &self.files {
            for (chunk, &staged) in chunks.iter().enumerate() {
                if !staged {
                    missing += 1;
                    let candidate = (&layout.files[file].file.path, chunk);
                    if first.is_none_or(|current: (&PathBuf, usize)| candidate < current) {
                        first = Some(candidate);
                    }
                }
            }
        }
        match first {
            None => Ok(()),
            Some((path, chunk)) => Err(failure(format!(
                "{missing} staged chunk(s) were never verified and written, first {} chunk {chunk}; \
                 refusing to commit",
                path.display()
            ))),
        }
    }
}

/// Files hashed at once while the download still runs. Few enough to leave the
/// disk and cores to the transfer, many enough to outpace any connection.
const EARLY_VERIFY_WORKERS: usize = 4;

/// Verifies a file as soon as its last chunk is on disk, while its data is
/// still in the page cache and the download is still waiting on the network,
/// so the verifying phase only has the remainder left. The check is the same
/// whole-file SHA1 `finish_stage` would run.
struct EarlyVerifier {
    session: Arc<transaction::Session>,
    layout: Arc<Layout>,
    cancel: CancellationToken,
    progress: Arc<VerifyProgress>,
    permits: Arc<tokio::sync::Semaphore>,
    tasks: tokio::task::JoinSet<Result<usize>>,
    done: HashSet<PathBuf>,
}

impl EarlyVerifier {
    fn new(
        session: &Arc<transaction::Session>,
        layout: &Arc<Layout>,
        cancel: &CancellationToken,
        progress: &Arc<VerifyProgress>,
    ) -> Self {
        Self {
            session: Arc::clone(session),
            layout: Arc::clone(layout),
            cancel: cancel.child_token(),
            progress: Arc::clone(progress),
            permits: Arc::new(tokio::sync::Semaphore::new(EARLY_VERIFY_WORKERS)),
            tasks: tokio::task::JoinSet::new(),
            done: HashSet::new(),
        }
    }

    /// Queues `layout.files[index]`, whose chunks must all be written.
    fn submit(&mut self, index: usize) {
        let (s, l, token, p, permits) = (
            Arc::clone(&self.session),
            Arc::clone(&self.layout),
            self.cancel.clone(),
            Arc::clone(&self.progress),
            Arc::clone(&self.permits),
        );
        self.tasks.spawn(async move {
            let _permit = permits
                .acquire_owned()
                .await
                .map_err(|e| failure(e.to_string()))?;
            tokio::task::spawn_blocking(move || {
                s.verify_file(&l.files[index].file, &token, &p)?;
                Ok(index)
            })
            .await
            .map_err(|e| failure(format!("Installer filesystem worker failed: {e}")))?
        });
    }

    /// Collects finished checks without waiting for the others.
    fn reap(&mut self) -> Result<()> {
        while let Some(joined) = self.tasks.try_join_next() {
            self.record(joined)?;
        }
        Ok(())
    }

    /// Waits for every queued check and returns the paths that passed.
    async fn finish(&mut self) -> Result<HashSet<PathBuf>> {
        while let Some(joined) = self.tasks.join_next().await {
            self.record(joined)?;
        }
        Ok(std::mem::take(&mut self.done))
    }

    fn record(&mut self, joined: Result<Result<usize>, tokio::task::JoinError>) -> Result<()> {
        let index =
            joined.map_err(|e| failure(format!("Installer verification task failed: {e}")))??;
        self.done.insert(self.layout.files[index].file.path.clone());
        Ok(())
    }
}

impl Drop for EarlyVerifier {
    fn drop(&mut self) {
        // Stops hashing promptly when the install ends early.
        self.cancel.cancel();
    }
}

/// Operations finished in the commit phase, polled by the UI.
#[derive(Default)]
struct CommitProgress {
    done: AtomicU64,
    total: AtomicU64,
}

impl CommitProgress {
    fn start(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
    }

    fn advance(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }
}

struct Layout {
    files: Vec<PlannedFile>,
    old_files: BTreeMap<PathBuf, DepotFile>,
    reuse: HashMap<[u8; 20], ReusableChunk>,
    bytes: u64,
    download_bytes: u64,
    install_scripts: bool,
    active: Option<std::collections::BTreeSet<PathBuf>>,
    /// Files verified in place, by layout index and disk fingerprint.
    retained: Vec<(usize, [u8; 20])>,
    removed: Vec<PathBuf>,
    old_depots: BTreeMap<PathBuf, u32>,
}

impl Layout {
    fn active_files(&self) -> impl Iterator<Item = &PlannedFile> {
        self.files.iter().filter(|p| {
            self.active
                .as_ref()
                .is_none_or(|paths| paths.contains(&p.file.path))
        })
    }

    /// A live DLC transaction may change only paths supplied by its depots,
    /// including restoring a base file previously overlaid by that DLC.
    fn restrict_to_dlc(&mut self, allowed: &std::collections::BTreeSet<u32>) -> Result<()> {
        let mut active = std::collections::BTreeSet::new();
        for planned in &self.files {
            let file = &planned.file;
            let same = self.old_files.get(&file.path).is_some_and(|old| {
                old.size == file.size
                    && old.sha1 == file.sha1
                    && old.flags == file.flags
                    && old.link_target == file.link_target
            });
            if same {
                continue;
            }
            if !allowed.contains(&planned.depot.depot_id)
                && !self
                    .old_depots
                    .get(&file.path)
                    .is_some_and(|id| allowed.contains(id))
            {
                return Err(failure(
                    "DLC job would change unrelated base-game content; update the game while closed",
                ));
            }
            active.insert(file.path.clone());
        }
        self.reconcile_removals(allowed);
        self.active = Some(active);
        self.update_download_bytes();
        Ok(())
    }

    fn update_download_bytes(&mut self) {
        self.download_bytes = self
            .active_files()
            .flat_map(|p| &p.file.chunks)
            .map(|c| u64::from(c.compressed_size))
            .sum();
    }

    fn reconcile_removals(&mut self, allowed: &std::collections::BTreeSet<u32>) {
        let remaining: std::collections::BTreeSet<_> =
            self.files.iter().map(|p| &p.file.path).collect();
        self.removed = self
            .old_files
            .iter()
            .filter(|(path, file)| {
                !remaining.contains(path)
                    && file.flags & (64 | 3) == 0
                    && self
                        .old_depots
                        .get(*path)
                        .is_some_and(|id| allowed.contains(id))
            })
            .map(|(path, _)| path.clone())
            .collect();
    }
    /// Regular files that `finish_stage` hashes, and their total size.
    fn verify_files(&self) -> u64 {
        self.active_files()
            .filter(|planned| planned.file.flags & (64 | 512) == 0)
            .count() as u64
    }

    fn verify_bytes(&self) -> u64 {
        self.active_files()
            .filter(|planned| planned.file.flags & (64 | 512) == 0)
            .map(|planned| planned.file.size)
            .sum()
    }

    fn new(
        mut manifests: Vec<(DepotSpec, DepotManifest)>,
        mut old: Vec<DepotManifest>,
    ) -> Result<Self> {
        // Plan and installed-depot sources arrive in different orders. Use one
        // numeric overlay order for both so ownership classification is stable.
        manifests.sort_by_key(|(depot, _)| depot.depot_id);
        old.sort_by_key(|manifest| manifest.depot_id);
        let mut selected: BTreeMap<PathBuf, PlannedFile> = BTreeMap::new();
        // Later selected depots overlay earlier depots, as Steam does for DLC
        // and localized content. Ancestor/type conflicts are still rejected.
        for (depot, manifest) in manifests {
            if depot.depot_id != manifest.depot_id || depot.manifest_id != manifest.manifest_id {
                return Err(failure(
                    "Requested depot and returned manifest identities differ",
                ));
            }
            for file in manifest.files {
                filesystem::relative(&file.path)?;
                selected.insert(
                    file.path.clone(),
                    PlannedFile {
                        depot: depot.clone(),
                        file,
                    },
                );
            }
        }
        let mut old_files = BTreeMap::new();
        let mut old_depots = BTreeMap::new();
        let mut reuse = HashMap::new();
        for manifest in old {
            for file in manifest.files {
                filesystem::relative(&file.path)?;
                if file.flags & (64 | 512) == 0 {
                    for chunk in &file.chunks {
                        reuse.entry(chunk.id).or_insert_with(|| ReusableChunk {
                            path: file.path.clone(),
                            offset: chunk.offset,
                            size: chunk.uncompressed_size,
                        });
                    }
                }
                old_depots.insert(file.path.clone(), manifest.depot_id);
                old_files.insert(file.path.clone(), file);
            }
        }
        let mut bytes = 0u64;
        let mut download_bytes = 0u64;
        let mut install_scripts = false;
        for planned in selected.values() {
            let file = &planned.file;
            if file.flags & 4 != 0 {
                return Err(failure(format!(
                    "Encrypted depot file {} is unsupported",
                    file.path.display()
                )));
            }
            for ancestor in file
                .path
                .ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
            {
                if let Some(parent) = selected.get(ancestor)
                    && parent.file.flags & 64 == 0
                {
                    return Err(failure(format!(
                        "Depot file has a non-directory ancestor: {}",
                        file.path.display()
                    )));
                }
            }
            if file.flags & 512 != 0 {
                Self::resolve_link(&selected, &file.path)?;
            } else if file.flags & 64 == 0 {
                let mut offset = 0u64;
                for chunk in &file.chunks {
                    if chunk.offset != offset || chunk.uncompressed_size == 0 {
                        return Err(failure(format!(
                            "Invalid chunk coverage in {}",
                            file.path.display()
                        )));
                    }
                    offset = offset
                        .checked_add(u64::from(chunk.uncompressed_size))
                        .ok_or_else(|| failure("Depot size overflow"))?;
                    download_bytes = download_bytes
                        .checked_add(u64::from(chunk.compressed_size))
                        .ok_or_else(|| failure("Depot size overflow"))?;
                }
                if offset != file.size || file.sha1.is_none() {
                    return Err(failure(format!(
                        "Incomplete content hash/coverage in {}",
                        file.path.display()
                    )));
                }
                bytes = bytes
                    .checked_add(file.size)
                    .ok_or_else(|| failure("Depot size overflow"))?;
            }
            install_scripts |= file.flags & 256 != 0;
        }
        Ok(Self {
            files: selected.into_values().collect(),
            old_files,
            reuse,
            bytes,
            download_bytes,
            install_scripts,
            active: None,
            retained: Vec::new(),
            removed: Vec::new(),
            old_depots,
        })
    }

    fn resolve_link<'a>(
        files: &'a BTreeMap<PathBuf, PlannedFile>,
        link: &'a Path,
    ) -> Result<PathBuf> {
        let mut resolved = PathBuf::new();
        let mut pending: VecDeque<_> = link.components().collect();
        let mut expansions = 0usize;
        while let Some(component) = pending.pop_front() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !resolved.pop() {
                        return Err(failure("Depot symlink escapes install directory"));
                    }
                }
                Component::Normal(part) => {
                    resolved.push(part);
                    if let Some(entry) = files.get(&resolved) {
                        if entry.file.flags & 512 != 0 {
                            expansions += 1;
                            if expansions > 256 {
                                return Err(failure("Cyclic/excessively chained depot symlink"));
                            }
                            let target = entry
                                .file
                                .link_target
                                .as_ref()
                                .ok_or_else(|| failure("Symlink has no target"))?;
                            if target.is_absolute() || target.as_os_str().is_empty() {
                                return Err(failure("Unsafe depot symlink target"));
                            }
                            resolved.pop();
                            for part in target.components().rev() {
                                pending.push_front(part);
                            }
                        } else if !pending.is_empty() && entry.file.flags & 64 == 0 {
                            return Err(failure(
                                "Depot symlink target passes through a non-directory",
                            ));
                        }
                    } else if !pending.is_empty()
                        && !files
                            .keys()
                            .any(|path| path.starts_with(&resolved) && path != &resolved)
                    {
                        return Err(failure(
                            "Depot symlink target has an unavailable directory ancestor",
                        ));
                    }
                }
                _ => return Err(failure("Unsafe depot symlink target")),
            }
        }
        if resolved.as_os_str().is_empty()
            || files.contains_key(&resolved)
            || files
                .keys()
                .any(|p| p.starts_with(&resolved) && p != &resolved)
        {
            Ok(resolved)
        } else {
            Err(failure(format!(
                "Depot symlink target {} is not supplied by selected depots",
                resolved.display()
            )))
        }
    }
}

/// Install/update one app. Must run on a LocalSet when required by Connection.
/// No Steam process, helper executable, install script or prerequisite is run.
/// Once Committing is published cancellation is deferred until the durable
/// transaction has either completed or rolled back; do not abort this future.
/// `pause` holds the Downloading phase between chunks without ending the job.
pub async fn run(
    connection: Connection,
    request: InstallRequest,
    progress: mpsc::Sender<InstallProgress>,
    cancel: CancellationToken,
    pause: PauseGate,
) -> Result<InstalledGame> {
    run_scoped(connection, request, progress, cancel, pause, None).await
}

pub(crate) async fn run_dlc(
    connection: Connection,
    request: InstallRequest,
    progress: mpsc::Sender<InstallProgress>,
    cancel: CancellationToken,
    scope: std::collections::BTreeSet<u32>,
) -> Result<InstalledGame> {
    run_scoped(
        connection,
        request,
        progress,
        cancel,
        PauseGate::default(),
        Some(scope),
    )
    .await
}

async fn run_scoped(
    connection: Connection,
    request: InstallRequest,
    progress: mpsc::Sender<InstallProgress>,
    cancel: CancellationToken,
    pause: PauseGate,
    scope: Option<std::collections::BTreeSet<u32>>,
) -> Result<InstalledGame> {
    let mut status = InstallProgress {
        app_id: request.plan.app_id,
        phase: InstallPhase::Preparing,
        completed_bytes: 0,
        total_bytes: request.plan.installed_bytes,
        downloaded_bytes: 0,
        total_download_bytes: request.plan.download_bytes,
        verify_bytes_done: 0,
        verify_bytes_total: 0,
        message: "Checking library, running processes and interrupted transactions".into(),
    };
    report(&progress, &status);
    let result = run_inner(
        connection,
        request,
        &progress,
        &cancel,
        &pause,
        &mut status,
        scope,
    )
    .await;
    if result.is_err() && cancel.is_cancelled() && status.phase != InstallPhase::Committing {
        status.phase = InstallPhase::Cancelled;
        status.message =
            "Cancelled; prior installation is unchanged and verified staging data can resume"
                .into();
        report(&progress, &status);
    }
    result
}

async fn install_manifest(
    client: &ContentClient,
    session: &Arc<transaction::Session>,
    spec: &DepotSpec,
    cancel: &CancellationToken,
    branch: Option<&str>,
) -> Result<DepotManifest> {
    let (s, requested) = (session.clone(), spec.clone());
    if let Some(manifest) = blocking(move || s.cached_manifest(&requested)).await? {
        client.register_manifest(spec, &manifest).await?;
        return Ok(manifest);
    }
    let manifest = match branch {
        Some(branch) => client.manifest_on_branch(spec, branch, cancel).await?,
        None => client.manifest(spec, cancel).await?,
    };
    let (s, requested) = (session.clone(), spec.clone());
    blocking(move || {
        s.remember_manifest(&requested, &manifest)?;
        Ok(manifest)
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    connection: Connection,
    request: InstallRequest,
    progress: &mpsc::Sender<InstallProgress>,
    cancel: &CancellationToken,
    pause: &PauseGate,
    status: &mut InstallProgress,
    dlc_scope: Option<std::collections::BTreeSet<u32>>,
) -> Result<InstalledGame> {
    check_cancel(cancel)?;
    let owner = connection.steam_id().steam64();
    let request_copy = request.clone();
    let session = Arc::new(
        blocking(move || transaction::Session::prepare_scoped(request_copy, owner, dlc_scope))
            .await?,
    );
    check_cancel(cancel)?;
    let client = ContentClient::new(connection)
        .await?
        .with_branch(&request.plan.branch);
    let mut manifests = Vec::new();
    for depot in &request.plan.depots {
        check_cancel(cancel)?;
        status.message = format!(
            "Reading depot {} manifest {}",
            depot.depot_id, depot.manifest_id
        );
        report(progress, status);
        manifests.push((
            depot.clone(),
            install_manifest(&client, &session, depot, cancel, None).await?,
        ));
    }
    let mut old = Vec::new();
    if let Some(existing) = &request.existing {
        let recorded = crate::installed::read_vdf(
            &existing
                .library_root
                .join(format!("steamapps/appmanifest_{}.acf", existing.app_id)),
        )?;
        for (&depot_id, &manifest_id) in &existing.installed_depots {
            check_cancel(cancel)?;
            if let Some((_, same)) = manifests
                .iter()
                .find(|(spec, _)| spec.depot_id == depot_id && spec.manifest_id == manifest_id)
            {
                old.push(same.clone());
            } else {
                let source_app_id = request
                    .plan
                    .depots
                    .iter()
                    .find(|d| d.depot_id == depot_id)
                    .map(|d| d.source_app_id)
                    .or_else(|| {
                        recorded
                            .at(&["appstate", "installeddepots", &depot_id.to_string()])
                            .and_then(|d| d.text("dlcappid"))
                            .and_then(|s| s.parse::<u32>().ok())
                    })
                    .unwrap_or(request.plan.app_id);
                old.push(
                    install_manifest(
                        &client,
                        &session,
                        &DepotSpec {
                            depot_id,
                            manifest_id,
                            source_app_id,
                        },
                        cancel,
                        Some(&existing.branch),
                    )
                    .await
                    .map_err(|e| {
                        failure(format!(
                            "Cannot safely classify existing depot {depot_id} files: {e}"
                        ))
                    })?,
                );
            }
        }
    }
    let mut layout = Layout::new(manifests, old)?;
    let mode = VerifyMode::from_environment();
    if let Some(scope) = session.dlc_scope() {
        layout.restrict_to_dlc(scope)?;
    } else {
        let managed = layout.old_depots.values().copied().collect();
        layout.reconcile_removals(&managed);
        if !layout.old_files.is_empty() {
            let s = Arc::clone(&session);
            let token = cancel.clone();
            let scan = Arc::new(VerifyProgress::default());
            let counters = Arc::clone(&scan);
            status.total_bytes = layout.bytes;
            let files = layout.verify_files();
            let job = blocking(move || {
                s.retain_verified(&mut layout, mode, &token, &counters)?;
                Ok(layout)
            });
            layout = poll_verify(job, &scan, files, progress, status).await?;
            status.completed_bytes = 0;
        }
    }
    let layout = Arc::new(layout);
    status.total_bytes = layout.verify_bytes();
    status.total_download_bytes = layout.download_bytes;
    status.message = "Checking verified staging data, collisions and required disk space".into();
    report(progress, status);
    let s = Arc::clone(&session);
    let l = Arc::clone(&layout);
    let token = cancel.clone();
    blocking(move || s.preflight(&l, &token)).await?;
    check_cancel(cancel)?;
    status.phase = InstallPhase::Downloading;
    // Files are grouped so many small files share one scan and one download
    // pipeline instead of paying a blocking round trip and an idle pipeline each.
    let mut last_report = std::time::Instant::now();
    let verify = Arc::new(VerifyProgress::default());
    let mut early =
        (mode == VerifyMode::Full).then(|| EarlyVerifier::new(&session, &layout, cancel, &verify));
    let mut ledger = StagedLedger::default();
    for (file_index, planned) in layout.files.iter().enumerate() {
        if is_staged(&layout, &planned.file) {
            ledger.expect(file_index, planned.file.chunks.len());
        }
    }
    // While one group downloads, the next is already being scanned.
    let mut installer = Installer {
        client: &client,
        session: &session,
        layout: &layout,
        cancel,
        pause,
        progress,
        status: &mut *status,
        last_report: &mut last_report,
        ledger: &mut ledger,
        early: &mut early,
        cursor: GroupCursor {
            layout: Arc::clone(&layout),
            file: 0,
            chunk: 0,
        },
    };
    pipeline::run(&mut installer, pause, cancel).await?;
    drop(installer);
    // Valve's commit asserts the same: every chunk must be accounted for.
    ledger.ensure_complete(&layout)?;
    status.phase = InstallPhase::Verifying;
    status.verify_bytes_total = layout.verify_bytes();
    let verify_files = layout.verify_files();
    let (bytes, files, _) = verify.snapshot();
    status.verify_bytes_done = bytes.min(status.verify_bytes_total);
    status.message = format!("{files}/{verify_files} files");
    report(progress, status);
    // Files hashed during the download are not hashed again.
    let verified = match early.as_mut() {
        Some(early) => poll_verify(early.finish(), &verify, verify_files, progress, status).await?,
        None => HashSet::new(),
    };
    let (s, l, token, v) = (
        Arc::clone(&session),
        Arc::clone(&layout),
        cancel.clone(),
        Arc::clone(&verify),
    );
    // Hashing (full mode) runs on worker threads; poll its counters so the UI
    // sees steady progress.
    let job = async move {
        tokio::task::spawn_blocking(move || s.finish_stage(&l, &token, &v, &verified, mode))
            .await
            .map_err(|e| failure(format!("Installer filesystem worker failed: {e}")))?
    };
    poll_verify(job, &verify, verify_files, progress, status).await?;
    status.verify_bytes_done = status.verify_bytes_total;
    check_cancel(cancel)?;
    status.phase = InstallPhase::Committing;
    status.message = "Moving files into place".into();
    report(progress, status);
    let commit = Arc::new(CommitProgress::default());
    let (s, l, c) = (
        Arc::clone(&session),
        Arc::clone(&layout),
        Arc::clone(&commit),
    );
    let job = tokio::task::spawn_blocking(move || s.commit_with_progress(&l, &c));
    tokio::pin!(job);
    let mut tick = tokio::time::interval(VERIFY_REPORT_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (game, preserved) = loop {
        tokio::select! {
            joined = &mut job => {
                break joined
                    .map_err(|e| failure(format!("Installer filesystem worker failed: {e}")))??;
            }
            _ = tick.tick() => {
                let (done, total) = commit.snapshot();
                if let Some(percent) = (done * 100).checked_div(total) {
                    status.message = format!("Moving files into place {percent}%");
                    report(progress, status);
                }
            }
        }
    };
    status.phase = InstallPhase::Finished;
    status.completed_bytes = status.total_bytes;
    status.message = "Installed".into();
    if let Some(path) = preserved {
        status.message.push_str(&format!(
            "; modified originals preserved in {}",
            path.display()
        ));
    }
    if layout.install_scripts {
        status
            .message
            .push_str("; first-run scripts recorded for launch-time prerequisite checks");
    }
    report(progress, status);
    Ok(game)
}

/// Drives `job` to completion while publishing the verification counters.
async fn poll_verify<T>(
    job: impl Future<Output = Result<T>>,
    verify: &VerifyProgress,
    verify_files: u64,
    progress: &mpsc::Sender<InstallProgress>,
    status: &mut InstallProgress,
) -> Result<T> {
    tokio::pin!(job);
    let mut tick = tokio::time::interval(VERIFY_REPORT_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = &mut job => return result,
            _ = tick.tick() => {
                let (bytes, files, _) = verify.snapshot();
                if status.phase == InstallPhase::Preparing {
                    status.completed_bytes = bytes.min(status.total_bytes);
                    status.message = format!("Checking installed files: {files}/{verify_files}");
                } else {
                    status.verify_bytes_done = bytes.min(status.verify_bytes_total);
                    status.message = format!("{files}/{verify_files} files");
                }
                report(progress, status);
            }
        }
    }
}

fn hash_bytes(bytes: &[u8]) -> [u8; 20] {
    crate::content::sha1(bytes)
}
