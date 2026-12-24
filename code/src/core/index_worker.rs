//! Background Library Index worker (`lowlab-indexer`).
//!
//! Owns the disposable SQLite `LibraryIndex` connection on a single dedicated
//! thread (zero shared locks, pure message passing — AGENTS.md concurrency
//! rules). Coordinates:
//! - Interactive instant `Query` and `RequestThumbnails` (latest-wins).
//! - Direct write-through from `Import`, `SidecarWorker`, and `Trash`.
//! - Live filesystem changes forwarded by `RootWatcher`.
//! - Instant on-open folder verification (`VerifyFolder`).
//! - Low-priority two-phase startup/background crawl with offline-root
//!   preservation, busy throttling, and user `Pause`/`Resume`.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::core::collections::CollectionRelocation;
use crate::core::fingerprint::ContentFingerprint;
use crate::core::library_index::{
    self, current_unix_secs, extract_for_index, stat_file, stat_sidecar_for_image,
    ActiveThumbLookup, CollectionHealItem, EncodedThumb, IndexQueryResult, IndexReadinessCounts,
    IndexStats, IndexedImageRow, IndexedImageWrite, LibraryIndex, SidecarIndexSummary,
};
use crate::core::library_query::{IndexScope, LibraryFilter, TagChoice, TimelineSummary};
use crate::core::loader;
use crate::core::settings::LibrarySort;
use crate::core::sidecar;
use crate::core::thumb_worker::{self, ListingOptions, ThumbImage};

const BATCH_FLUSH_COUNT: usize = 16;
const BATCH_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(120);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum IndexPhase {
    #[default]
    Idle,
    Checking {
        root: PathBuf,
    },
    Indexing {
        done: usize,
        total: usize,
    },
}

/// Snapshot of background indexing state consumed by the footer & sidebar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexProgress {
    pub phase: IndexPhase,
    pub paused: bool,
    pub scanning_roots: HashSet<PathBuf>,
    pub offline_roots: HashSet<PathBuf>,
    pub total_indexed: usize,
    /// Populated once on transition to `Idle` when >=1 photo was added/updated.
    pub completed_added: Option<usize>,
}

impl IndexProgress {
    pub fn is_active(&self) -> bool {
        !matches!(self.phase, IndexPhase::Idle)
    }
}

/// Messages sent from the UI/watchers to `IndexWorker`.
pub enum IndexCommand {
    SyncRoots {
        roots: Vec<PathBuf>,
        trigger_crawl: bool,
    },
    PathsChanged(Vec<PathBuf>),
    FilesImported(Vec<PathBuf>),
    SidecarSaved {
        path: PathBuf,
        summary: SidecarIndexSummary,
    },
    PathsTrashed(Vec<PathBuf>),
    VerifyFolder {
        folder: PathBuf,
        include_subfolders: bool,
    },
    Query {
        generation: u64,
        scope: IndexScope,
        filter: LibraryFilter,
        sort: LibrarySort,
        sort_asc: bool,
        include_non_images: bool,
    },
    RequestThumbnails {
        generation: u64,
        paths: Vec<PathBuf>,
    },
    StoreEditThumbnail {
        path: PathBuf,
        edit_id: Uuid,
        adjustments_hash: i64,
        thumb: ThumbImage,
    },
    RescanFolder(PathBuf),
    SetPaused(bool),
    SetBusyThrottle(bool),
    SetThumbCapBytes(u64),
    ClearThumbnails,
    RequestStats,
    LookupFingerprints {
        generation: u64,
        items: Vec<(PathBuf, ContentFingerprint)>,
    },
    RequestAllFingerprints {
        token: u64,
    },
    HealCollections {
        items: Vec<CollectionHealItem>,
    },
    RebuildAll,
    Shutdown,
}

/// Messages emitted from `IndexWorker` back to the UI.
pub enum IndexUpdate {
    QueryResult {
        generation: u64,
        rows: Vec<IndexedImageRow>,
        non_image_files: Vec<PathBuf>,
        missing_files: Vec<PathBuf>,
        offline_paths: HashSet<PathBuf>,
        readiness: IndexReadinessCounts,
        camera_choices: BTreeSet<String>,
        lens_choices: BTreeSet<String>,
        tag_choices: Vec<TagChoice>,
        total_indexed_count: usize,
        error: Option<String>,
    },
    CatalogMetadata {
        timeline: TimelineSummary,
        all_tags: Vec<TagChoice>,
    },
    FingerprintMatches {
        generation: u64,
        matches: Vec<(PathBuf, PathBuf)>,
    },
    AllFingerprints {
        token: u64,
        fingerprints: HashSet<ContentFingerprint>,
    },
    CollectionHealing {
        relocations: Vec<CollectionRelocation>,
        backfills: Vec<(PathBuf, ContentFingerprint)>,
    },
    ThumbnailReady {
        generation: u64,
        path: PathBuf,
        image: Option<ThumbImage>,
        /// `Some((edit_id, hash))` when `image` is a cached rendered edit
        /// thumbnail; `None` when `image` is the base embedded thumbnail.
        rendered_key: Option<(Uuid, i64)>,
        /// `Some((edit_id, hash))` when the photo is an online edited RAW
        /// whose rendered thumbnail missed `edit_thumbnails` and should be
        /// rendered lazily on `EditThumbWorker`.
        needs_edit_render: Option<(Uuid, i64)>,
    },
    Progress(IndexProgress),
    IndexMutated {
        affected_dirs: Vec<PathBuf>,
        total_indexed: usize,
    },
    Stats(IndexStats),
    Error(String),
}

/// Cloneable handle for sending commands to `IndexWorker` without holding
/// the receiver or worker thread handle (used by `LibraryState`).
#[derive(Clone)]
pub struct IndexHandle {
    tx: mpsc::Sender<IndexCommand>,
}

impl IndexHandle {
    pub fn verify_folder(&self, folder: PathBuf, include_subfolders: bool) {
        let _ = self.tx.send(IndexCommand::VerifyFolder {
            folder,
            include_subfolders,
        });
    }

    pub fn query(
        &self,
        generation: u64,
        scope: IndexScope,
        filter: LibraryFilter,
        sort: LibrarySort,
        sort_asc: bool,
        include_non_images: bool,
    ) {
        let _ = self.tx.send(IndexCommand::Query {
            generation,
            scope,
            filter,
            sort,
            sort_asc,
            include_non_images,
        });
    }

    pub fn request_thumbnails(&self, generation: u64, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            let _ = self
                .tx
                .send(IndexCommand::RequestThumbnails { generation, paths });
        }
    }

    pub fn lookup_fingerprints(&self, generation: u64, items: Vec<(PathBuf, ContentFingerprint)>) {
        if !items.is_empty() {
            let _ = self
                .tx
                .send(IndexCommand::LookupFingerprints { generation, items });
        }
    }
}

pub struct IndexWorker {
    tx: mpsc::Sender<IndexCommand>,
    rx: mpsc::Receiver<IndexUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl IndexWorker {
    pub fn handle(&self) -> IndexHandle {
        IndexHandle {
            tx: self.tx.clone(),
        }
    }
    pub fn spawn_with_wake<F>(wake: F) -> Result<Self, io::Error>
    where
        F: Fn() + Send + 'static,
    {
        Self::spawn_inner(None, wake)
    }

    #[cfg(test)]
    pub fn spawn_at<F>(db_path: PathBuf, wake: F) -> Result<Self, io::Error>
    where
        F: Fn() + Send + 'static,
    {
        Self::spawn_inner(Some(db_path), wake)
    }

    fn spawn_inner<F>(db_path: Option<PathBuf>, wake: F) -> Result<Self, io::Error>
    where
        F: Fn() + Send + 'static,
    {
        let (tx, cmd_rx) = mpsc::channel();
        let (upd_tx, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("lowlab-indexer".to_string())
            .spawn(move || {
                let index = match db_path {
                    Some(path) => LibraryIndex::open_at(&path),
                    None => LibraryIndex::open_default(),
                };
                let index = match index {
                    Ok(idx) => idx,
                    Err(error) => {
                        let _ = upd_tx.send(IndexUpdate::Error(format!(
                            "Library index unavailable: {error}"
                        )));
                        wake();
                        return;
                    }
                };
                let mut state = WorkerState::new(index, upd_tx, wake);
                state.emit_catalog_metadata();
                state.run(cmd_rx);
            })?;
        Ok(Self {
            tx,
            rx,
            thread: Some(thread),
        })
    }

    /// Returns a lightweight callback suitable for `RootWatcher::new_with_callback`.
    pub fn path_change_callback(&self) -> impl Fn(Vec<PathBuf>) + Send + 'static {
        let tx = self.tx.clone();
        move |paths: Vec<PathBuf>| {
            if !paths.is_empty() {
                let _ = tx.send(IndexCommand::PathsChanged(paths));
            }
        }
    }

    pub fn sync_roots(&self, roots: Vec<PathBuf>, trigger_crawl: bool) {
        let _ = self.tx.send(IndexCommand::SyncRoots {
            roots,
            trigger_crawl,
        });
    }

    pub fn files_imported(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            let _ = self.tx.send(IndexCommand::FilesImported(paths));
        }
    }

    pub fn sidecar_saved(&self, path: PathBuf, summary: SidecarIndexSummary) {
        let _ = self.tx.send(IndexCommand::SidecarSaved { path, summary });
    }

    pub fn store_edit_thumbnail(
        &self,
        path: PathBuf,
        edit_id: Uuid,
        adjustments_hash: i64,
        thumb: ThumbImage,
    ) {
        if adjustments_hash == 0 {
            return;
        }
        let _ = self.tx.send(IndexCommand::StoreEditThumbnail {
            path,
            edit_id,
            adjustments_hash,
            thumb,
        });
    }

    pub fn paths_trashed(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            let _ = self.tx.send(IndexCommand::PathsTrashed(paths));
        }
    }

    #[cfg(test)]
    pub fn query(
        &self,
        generation: u64,
        scope: IndexScope,
        filter: LibraryFilter,
        sort: LibrarySort,
        sort_asc: bool,
        include_non_images: bool,
    ) {
        let _ = self.tx.send(IndexCommand::Query {
            generation,
            scope,
            filter,
            sort,
            sort_asc,
            include_non_images,
        });
    }

    pub fn rescan_folder(&self, folder: PathBuf) {
        let _ = self.tx.send(IndexCommand::RescanFolder(folder));
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.tx.send(IndexCommand::SetPaused(paused));
    }

    pub fn set_busy_throttle(&self, busy: bool) {
        let _ = self.tx.send(IndexCommand::SetBusyThrottle(busy));
    }

    pub fn set_thumb_cap_bytes(&self, max_bytes: u64) {
        let _ = self.tx.send(IndexCommand::SetThumbCapBytes(max_bytes));
    }

    pub fn clear_thumbnails(&self) {
        let _ = self.tx.send(IndexCommand::ClearThumbnails);
    }

    pub fn request_stats(&self) {
        let _ = self.tx.send(IndexCommand::RequestStats);
    }

    pub fn request_all_fingerprints(&self, token: u64) {
        let _ = self
            .tx
            .send(IndexCommand::RequestAllFingerprints { token });
    }

    pub fn heal_collections(&self, items: Vec<CollectionHealItem>) {
        if !items.is_empty() {
            let _ = self.tx.send(IndexCommand::HealCollections { items });
        }
    }

    pub fn rebuild_all(&self) {
        let _ = self.tx.send(IndexCommand::RebuildAll);
    }

    pub fn drain_updates(&self) -> Vec<IndexUpdate> {
        self.rx.try_iter().collect()
    }
}

impl Drop for IndexWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(IndexCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("[lowlab] index worker panicked");
            }
        }
    }
}

struct ExtractTask {
    path: PathBuf,
    root: PathBuf,
    retried: bool,
}

struct WorkerState<W> {
    index: LibraryIndex,
    updates: mpsc::Sender<IndexUpdate>,
    wake: W,
    roots: Vec<PathBuf>,
    paused: bool,
    busy_throttle: bool,
    pending_roots: VecDeque<PathBuf>,
    scanning_roots: HashSet<PathBuf>,
    offline_roots: HashSet<PathBuf>,
    extract_queue: VecDeque<ExtractTask>,
    extract_queued: HashSet<PathBuf>,
    retry_queue: Vec<(Instant, ExtractTask)>,
    batch: Vec<(IndexedImageWrite, Option<EncodedThumb>)>,
    batch_started: Option<Instant>,
    affected_dirs: HashSet<PathBuf>,
    run_done: usize,
    run_total: usize,
    run_added: usize,
    was_active: bool,
    last_progress_emit: Instant,
    thumb_gen: u64,
    thumb_queue: VecDeque<PathBuf>,
}

impl<W: Fn()> WorkerState<W> {
    fn new(index: LibraryIndex, updates: mpsc::Sender<IndexUpdate>, wake: W) -> Self {
        let offline_roots = index.offline_roots().unwrap_or_default();
        Self {
            index,
            updates,
            wake,
            roots: Vec::new(),
            paused: false,
            busy_throttle: false,
            pending_roots: VecDeque::new(),
            scanning_roots: HashSet::new(),
            offline_roots,
            extract_queue: VecDeque::new(),
            extract_queued: HashSet::new(),
            retry_queue: Vec::new(),
            batch: Vec::new(),
            batch_started: None,
            affected_dirs: HashSet::new(),
            run_done: 0,
            run_total: 0,
            run_added: 0,
            was_active: false,
            last_progress_emit: Instant::now()
                .checked_sub(PROGRESS_EMIT_INTERVAL)
                .unwrap_or_else(Instant::now),
            thumb_gen: 0,
            thumb_queue: VecDeque::new(),
        }
    }

    fn send(&self, update: IndexUpdate) {
        let _ = self.updates.send(update);
        (self.wake)();
    }

    fn run(&mut self, commands: mpsc::Receiver<IndexCommand>) {
        loop {
            // 1. Drain all pending commands first so interactive queries and
            // latest-wins updates are never stuck behind background crawls.
            let mut latest_query: Option<IndexCommand> = None;
            let mut shutdown = false;
            while let Ok(cmd) = commands.try_recv() {
                match cmd {
                    IndexCommand::Shutdown => {
                        shutdown = true;
                        break;
                    }
                    q @ IndexCommand::Query { .. } => {
                        latest_query = Some(q);
                    }
                    other => self.handle_command(other),
                }
            }
            if shutdown {
                self.flush_batch(true);
                return;
            }
            if let Some(q) = latest_query {
                self.flush_batch(false);
                self.handle_command(q);
            }

            // 2. Serve one interactive thumbnail request (fast DB read or
            // on-demand extraction).
            if let Some(path) = self.thumb_queue.pop_front() {
                self.serve_thumbnail(path);
                continue;
            }

            // 3. Re-enqueue due half-written file retries.
            self.promote_due_retries();

            // 4. Flush pending batch if interval elapsed.
            if let Some(started) = self.batch_started {
                if started.elapsed() >= BATCH_FLUSH_INTERVAL {
                    self.flush_batch(false);
                }
            }

            // 5. Perform one slice of background indexing when unpaused and
            // not throttled by Develop/Import/Export.
            if !self.paused && !self.busy_throttle {
                if let Some(root) = self.pending_roots.pop_front() {
                    self.crawl_root(&root);
                    continue;
                }
                if let Some(task) = self.extract_queue.pop_front() {
                    self.extract_queued.remove(&task.path);
                    self.process_extract_task(task);
                    continue;
                }
            }

            // 6. No immediate work — flush any trailing batch and transition
            // progress cleanly to Idle before sleeping.
            if !self.batch.is_empty() {
                self.flush_batch(true);
            } else if self.extract_queue.is_empty()
                && self.pending_roots.is_empty()
                && self.was_active
                && !self.paused
            {
                self.finish_active_run();
            }

            // 7. Block until the next command or the next retry deadline.
            let next_cmd = match self.next_wakeup_delay() {
                Some(delay) => match commands.recv_timeout(delay) {
                    Ok(cmd) => Some(cmd),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        self.flush_batch(true);
                        return;
                    }
                },
                None => match commands.recv() {
                    Ok(cmd) => Some(cmd),
                    Err(_) => {
                        self.flush_batch(true);
                        return;
                    }
                },
            };

            if let Some(cmd) = next_cmd {
                if matches!(cmd, IndexCommand::Shutdown) {
                    self.flush_batch(true);
                    return;
                }
                self.handle_command(cmd);
            }
        }
    }

    fn next_wakeup_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut earliest: Option<Instant> = None;
        if let Some(started) = self.batch_started {
            earliest = Some(started + BATCH_FLUSH_INTERVAL);
        }
        for (due, _) in &self.retry_queue {
            earliest = Some(match earliest {
                Some(cur) => cur.min(*due),
                None => *due,
            });
        }
        earliest.map(|t| t.saturating_duration_since(now))
    }

    fn handle_command(&mut self, cmd: IndexCommand) {
        match cmd {
            IndexCommand::SyncRoots {
                roots,
                trigger_crawl,
            } => {
                self.roots = roots.clone();
                if let Err(error) = self.index.sync_roots(&roots) {
                    self.send(IndexUpdate::Error(format!("Failed to sync roots: {error}")));
                    return;
                }
                self.offline_roots = self.index.offline_roots().unwrap_or_default();
                if trigger_crawl {
                    self.pending_roots.clear();
                    self.scanning_roots.clear();
                    for root in &self.roots {
                        self.pending_roots.push_back(root.clone());
                        self.scanning_roots.insert(root.clone());
                    }
                    if !self.pending_roots.is_empty() {
                        self.was_active = true;
                        self.emit_progress(true, None);
                    } else {
                        self.emit_progress(true, None);
                    }
                }
            }
            IndexCommand::PathsChanged(paths) => {
                self.handle_paths_changed(paths, false);
            }
            IndexCommand::FilesImported(paths) => {
                self.handle_paths_changed(paths, true);
            }
            IndexCommand::SidecarSaved { path, summary } => {
                let sc_stat = stat_sidecar_for_image(&path);
                match self.index.update_sidecar_summary(&path, sc_stat, &summary) {
                    Ok(true) => {
                        let parent = path.parent().map(Path::to_path_buf).into_iter().collect();
                        let total = self.index.total_indexed_count().unwrap_or(0);
                        self.send(IndexUpdate::IndexMutated {
                            affected_dirs: parent,
                            total_indexed: total,
                        });
                        self.emit_catalog_metadata();
                    }
                    Ok(false) => {
                        // Image wasn't indexed yet (e.g. opened from outside roots or
                        // before crawl reached it) — enqueue for full extraction.
                        let root = self.owning_root_for(&path);
                        self.enqueue_extract(path, root, true);
                    }
                    Err(error) => {
                        self.send(IndexUpdate::Error(format!(
                            "Failed to update cached sidecar: {error}"
                        )));
                    }
                }
            }
            IndexCommand::PathsTrashed(paths) => {
                let dirs: Vec<PathBuf> = paths
                    .iter()
                    .filter_map(|p| p.parent().map(Path::to_path_buf))
                    .collect();
                if let Err(error) = self.index.remove_paths(&paths) {
                    self.send(IndexUpdate::Error(format!(
                        "Failed to remove trashed paths from index: {error}"
                    )));
                    return;
                }
                let total = self.index.total_indexed_count().unwrap_or(0);
                self.send(IndexUpdate::IndexMutated {
                    affected_dirs: dirs,
                    total_indexed: total,
                });
                self.emit_catalog_metadata();
                self.emit_progress(true, None);
            }
            IndexCommand::VerifyFolder {
                folder,
                include_subfolders,
            } => {
                self.verify_folder_on_open(&folder, include_subfolders);
            }
            IndexCommand::Query {
                generation,
                scope,
                filter,
                sort,
                sort_asc,
                include_non_images,
            } => {
                self.handle_query(
                    generation,
                    scope,
                    filter,
                    sort,
                    sort_asc,
                    include_non_images,
                );
            }
            IndexCommand::RequestThumbnails { generation, paths } => {
                if generation >= self.thumb_gen {
                    if generation > self.thumb_gen {
                        self.thumb_gen = generation;
                        self.thumb_queue.clear();
                    }
                    for path in paths {
                        self.thumb_queue.push_back(path);
                    }
                }
            }
            IndexCommand::StoreEditThumbnail {
                path,
                edit_id,
                adjustments_hash,
                thumb,
            } => {
                let now = current_unix_secs();
                if let Some(encoded) = library_index::encode_thumb_jpeg(&thumb) {
                    let _ = self.index.store_edit_thumbnail(
                        &path,
                        edit_id,
                        adjustments_hash,
                        &encoded,
                        now,
                    );
                }
            }
            IndexCommand::RescanFolder(folder) => {
                self.verify_folder_on_open(&folder, true);
            }
            IndexCommand::SetPaused(paused) => {
                if self.paused != paused {
                    self.paused = paused;
                    self.emit_progress(true, None);
                }
            }
            IndexCommand::SetBusyThrottle(busy) => {
                self.busy_throttle = busy;
            }
            IndexCommand::RequestStats => match self.index.stats() {
                Ok(stats) => self.send(IndexUpdate::Stats(stats)),
                Err(error) => self.send(IndexUpdate::Error(format!(
                    "Failed to read index stats: {error}"
                ))),
            },
            IndexCommand::LookupFingerprints { generation, items } => {
                if let Ok(matches) = self.index.lookup_fingerprints(&items) {
                    if !matches.is_empty() {
                        self.send(IndexUpdate::FingerprintMatches {
                            generation,
                            matches,
                        });
                    }
                }
            }
            IndexCommand::RequestAllFingerprints { token } => {
                let fingerprints = self.index.all_fingerprints().unwrap_or_default();
                self.send(IndexUpdate::AllFingerprints {
                    token,
                    fingerprints,
                });
            }
            IndexCommand::HealCollections { items } => {
                if let Ok(outcome) = self.index.heal_collections(&items) {
                    if !outcome.relocations.is_empty() || !outcome.backfills.is_empty() {
                        self.send(IndexUpdate::CollectionHealing {
                            relocations: outcome.relocations,
                            backfills: outcome.backfills,
                        });
                    }
                }
            }
            IndexCommand::SetThumbCapBytes(max_bytes) => {
                if let Err(error) = self.index.set_thumb_cap_and_evict(max_bytes) {
                    self.send(IndexUpdate::Error(format!(
                        "Failed to update thumbnail cache limit: {error}"
                    )));
                    return;
                }
                if let Ok(stats) = self.index.stats() {
                    self.send(IndexUpdate::Stats(stats));
                }
            }
            IndexCommand::ClearThumbnails => {
                self.thumb_queue.clear();
                if let Err(error) = self.index.clear_thumbnails() {
                    self.send(IndexUpdate::Error(format!(
                        "Failed to clear cached thumbnails: {error}"
                    )));
                    return;
                }
                if let Ok(stats) = self.index.stats() {
                    self.send(IndexUpdate::Stats(stats));
                }
            }
            IndexCommand::RebuildAll => {
                self.batch.clear();
                self.batch_started = None;
                self.extract_queue.clear();
                self.extract_queued.clear();
                self.retry_queue.clear();
                self.run_done = 0;
                self.run_total = 0;
                self.run_added = 0;
                if let Err(error) = self.index.clear_all() {
                    self.send(IndexUpdate::Error(format!(
                        "Failed to clear index: {error}"
                    )));
                    return;
                }
                self.pending_roots.clear();
                self.scanning_roots.clear();
                for root in &self.roots {
                    self.pending_roots.push_back(root.clone());
                    self.scanning_roots.insert(root.clone());
                }
                self.was_active = !self.pending_roots.is_empty();
                self.emit_catalog_metadata();
                self.emit_progress(true, None);
                if let Ok(stats) = self.index.stats() {
                    self.send(IndexUpdate::Stats(stats));
                }
            }
            IndexCommand::Shutdown => {}
        }
    }

    fn owning_root_for(&self, path: &Path) -> PathBuf {
        self.roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.as_os_str().len())
            .cloned()
            .unwrap_or_else(|| {
                path.parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| path.to_path_buf())
            })
    }

    fn enqueue_extract(&mut self, path: PathBuf, root: PathBuf, high_priority: bool) {
        if !self.extract_queued.insert(path.clone()) {
            return;
        }
        let task = ExtractTask {
            path,
            root,
            retried: false,
        };
        if high_priority {
            self.extract_queue.push_front(task);
        } else {
            self.extract_queue.push_back(task);
        }
        self.run_total += 1;
        self.was_active = true;
    }

    fn handle_paths_changed(&mut self, paths: Vec<PathBuf>, high_priority: bool) {
        let mut to_remove = Vec::new();
        let mut dirs_to_verify = HashSet::new();
        let mut mutated_dirs = HashSet::new();

        for raw_path in paths {
            // If a `.lowlab` sidecar changed, map it back to its paired image path.
            let candidate = map_sidecar_event_to_image(&raw_path).unwrap_or(raw_path);

            if candidate.is_dir() {
                dirs_to_verify.insert(candidate);
                continue;
            }
            if !loader::is_importable_image(&candidate) {
                continue;
            }
            if candidate.is_file() {
                let root = self.owning_root_for(&candidate);
                // Check if disk stat actually changed before queuing extraction.
                let needs_extract = match self.index.list_stats_in_folder(
                    candidate.parent().unwrap_or(Path::new("")),
                    false,
                ) {
                    Ok(stats) => match (stats.get(&candidate), stat_file(&candidate)) {
                        (Some(stored), Some(disk)) => {
                            !stored.matches_disk(disk, stat_sidecar_for_image(&candidate))
                        }
                        (None, Some(_)) => true,
                        _ => false,
                    },
                    Err(_) => true,
                };
                if needs_extract {
                    self.enqueue_extract(candidate, root, high_priority);
                }
            } else {
                // Only prune if its owning root is still mounted/accessible.
                let root = self.owning_root_for(&candidate);
                if root.is_dir() {
                    if let Some(parent) = candidate.parent() {
                        mutated_dirs.insert(parent.to_path_buf());
                    }
                    to_remove.push(candidate);
                }
            }
        }

        if !to_remove.is_empty() {
            let _ = self.index.remove_paths(&to_remove);
            let total = self.index.total_indexed_count().unwrap_or(0);
            self.send(IndexUpdate::IndexMutated {
                affected_dirs: mutated_dirs.into_iter().collect(),
                total_indexed: total,
            });
        }
        for dir in dirs_to_verify {
            self.verify_folder_on_open(&dir, false);
        }
        if !self.extract_queue.is_empty() {
            self.emit_progress(false, None);
        }
    }

    fn verify_folder_on_open(&mut self, folder: &Path, include_subfolders: bool) {
        if !folder.is_dir() {
            return;
        }
        let options = ListingOptions {
            include_subfolders,
            images_only: true,
            raw_only: false,
            include_metadata: false,
            compute_fingerprints: false,
        };
        let Ok(disk_files) = thumb_worker::list_files(folder, options) else {
            return;
        };
        let stored = self
            .index
            .list_stats_in_folder(folder, include_subfolders)
            .unwrap_or_default();
        let disk_set: HashSet<&Path> = disk_files.iter().map(PathBuf::as_path).collect();

        let vanished: Vec<PathBuf> = stored
            .keys()
            .filter(|p| !disk_set.contains(p.as_path()))
            .cloned()
            .collect();
        if !vanished.is_empty() {
            let _ = self.index.remove_paths(&vanished);
            let total = self.index.total_indexed_count().unwrap_or(0);
            self.send(IndexUpdate::IndexMutated {
                affected_dirs: vec![folder.to_path_buf()],
                total_indexed: total,
            });
        }

        let root = self.owning_root_for(folder);
        for file in disk_files {
            let Some(disk_stat) = stat_file(&file) else {
                continue;
            };
            let sc_stat = stat_sidecar_for_image(&file);
            let unchanged = stored
                .get(&file)
                .is_some_and(|s| s.matches_disk(disk_stat, sc_stat));
            if !unchanged {
                self.enqueue_extract(file, root.clone(), true);
            }
        }
        if !self.extract_queue.is_empty() {
            self.emit_progress(false, None);
        }
    }

    fn crawl_root(&mut self, root: &Path) {
        let now = current_unix_secs();
        if !root.is_dir() {
            // Offline Root Preservation (ADR-0004): mark offline and never wipe rows.
            let _ = self.index.set_root_online(root, false, Some(now));
            self.offline_roots.insert(root.to_path_buf());
            self.scanning_roots.remove(root);
            self.emit_progress(true, None);
            return;
        }

        let was_offline = self.offline_roots.remove(root);
        let _ = self.index.set_root_online(root, true, Some(now));
        self.emit_checking(root);

        let options = ListingOptions {
            include_subfolders: true,
            images_only: true,
            raw_only: false,
            include_metadata: false,
            compute_fingerprints: false,
        };
        let Ok(disk_files) = thumb_worker::list_files(root, options) else {
            self.scanning_roots.remove(root);
            self.emit_progress(true, None);
            return;
        };

        let stored = self
            .index
            .list_stats_under_root(root)
            .unwrap_or_default();
        let disk_set: HashSet<&Path> = disk_files.iter().map(PathBuf::as_path).collect();

        let vanished: Vec<PathBuf> = stored
            .keys()
            .filter(|p| !disk_set.contains(p.as_path()))
            .cloned()
            .collect();
        let mut mutated_dirs = HashSet::new();
        if !vanished.is_empty() {
            for p in &vanished {
                if let Some(parent) = p.parent() {
                    mutated_dirs.insert(parent.to_path_buf());
                }
            }
            let _ = self.index.remove_paths(&vanished);
        }

        let mut queued_any = false;
        for file in disk_files {
            let Some(disk_stat) = stat_file(&file) else {
                continue;
            };
            let sc_stat = stat_sidecar_for_image(&file);
            let unchanged = stored
                .get(&file)
                .is_some_and(|s| s.matches_disk(disk_stat, sc_stat));
            if !unchanged {
                self.enqueue_extract(file, root.to_path_buf(), false);
                queued_any = true;
            }
        }

        self.scanning_roots.remove(root);
        if !mutated_dirs.is_empty() || was_offline {
            if was_offline {
                mutated_dirs.insert(root.to_path_buf());
            }
            let total = self.index.total_indexed_count().unwrap_or(0);
            self.send(IndexUpdate::IndexMutated {
                affected_dirs: mutated_dirs.into_iter().collect(),
                total_indexed: total,
            });
        }
        if queued_any || self.pending_roots.is_empty() {
            self.emit_progress(true, None);
        }
    }

    fn process_extract_task(&mut self, mut task: ExtractTask) {
        let Some(before) = stat_file(&task.path) else {
            self.run_done += 1;
            return;
        };
        let now = current_unix_secs();
        let extracted = extract_for_index(&task.path, &task.root, now);
        let after = stat_file(&task.path);

        // Guard against half-written files during large copies/moves: if size or
        // mtime changed mid-read (or decode yielded nothing on a brand-new file),
        // retry once after 2 seconds instead of caching broken data.
        let unstable = after != Some(before);
        let decode_empty = extracted
            .as_ref()
            .is_some_and(|(w, t)| t.is_none() && !w.metadata.has_displayable_info());
        if (unstable || decode_empty) && !task.retried {
            task.retried = true;
            self.retry_queue
                .push((Instant::now() + RETRY_DELAY, task));
            return;
        }

        if let Some((write, thumb)) = extracted {
            if let Some(parent) = write.path.parent() {
                self.affected_dirs.insert(parent.to_path_buf());
            }
            if self.batch.is_empty() {
                self.batch_started = Some(Instant::now());
            }
            self.batch.push((write, thumb));
            self.run_added += 1;
        }
        self.run_done += 1;

        if self.batch.len() >= BATCH_FLUSH_COUNT {
            self.flush_batch(false);
        } else {
            self.emit_progress(false, None);
        }
    }

    fn promote_due_retries(&mut self) {
        if self.retry_queue.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut remaining = Vec::new();
        for (due, task) in self.retry_queue.drain(..) {
            if due <= now {
                if self.extract_queued.insert(task.path.clone()) {
                    self.extract_queue.push_front(task);
                }
            } else {
                remaining.push((due, task));
            }
        }
        self.retry_queue = remaining;
    }

    fn flush_batch(&mut self, force_progress: bool) {
        if self.batch.is_empty() {
            return;
        }
        let to_write = std::mem::take(&mut self.batch);
        self.batch_started = None;
        if let Err(error) = self.index.upsert_batch(&to_write) {
            self.send(IndexUpdate::Error(format!(
                "Failed to write library index batch: {error}"
            )));
            return;
        }
        let dirs: Vec<PathBuf> = self.affected_dirs.drain().collect();
        let total = self.index.total_indexed_count().unwrap_or(0);
        if !dirs.is_empty() {
            self.send(IndexUpdate::IndexMutated {
                affected_dirs: dirs,
                total_indexed: total,
            });
            self.emit_catalog_metadata();
        }
        self.emit_progress(force_progress, None);
    }

    fn emit_catalog_metadata(&self) {
        let timeline = self.index.timeline_summary().unwrap_or_default();
        let all_tags = self.index.list_all_tags().unwrap_or_default();
        self.send(IndexUpdate::CatalogMetadata { timeline, all_tags });
    }

    fn finish_active_run(&mut self) {
        let added = (self.run_added > 0).then_some(self.run_added);
        self.run_done = 0;
        self.run_total = 0;
        self.run_added = 0;
        self.was_active = false;
        self.emit_progress(true, added);
    }

    fn emit_checking(&mut self, root: &Path) {
        let total_indexed = self.index.total_indexed_count().unwrap_or(0);
        self.last_progress_emit = Instant::now();
        self.send(IndexUpdate::Progress(IndexProgress {
            phase: IndexPhase::Checking {
                root: root.to_path_buf(),
            },
            paused: self.paused,
            scanning_roots: self.scanning_roots.clone(),
            offline_roots: self.offline_roots.clone(),
            total_indexed,
            completed_added: None,
        }));
    }

    fn emit_progress(&mut self, force: bool, completed_added: Option<usize>) {
        if !force && self.last_progress_emit.elapsed() < PROGRESS_EMIT_INTERVAL {
            return;
        }
        self.last_progress_emit = Instant::now();
        let phase = if let Some(root) = self.pending_roots.front() {
            IndexPhase::Checking { root: root.clone() }
        } else if !self.extract_queue.is_empty() || !self.batch.is_empty() {
            IndexPhase::Indexing {
                done: self.run_done.min(self.run_total),
                total: self.run_total.max(self.run_done),
            }
        } else {
            IndexPhase::Idle
        };
        let total_indexed = self.index.total_indexed_count().unwrap_or(0);
        self.send(IndexUpdate::Progress(IndexProgress {
            phase,
            paused: self.paused,
            scanning_roots: self.scanning_roots.clone(),
            offline_roots: self.offline_roots.clone(),
            total_indexed,
            completed_added,
        }));
    }

    fn handle_query(
        &mut self,
        generation: u64,
        scope: IndexScope,
        filter: LibraryFilter,
        sort: LibrarySort,
        sort_asc: bool,
        include_non_images: bool,
    ) {
        let now = current_unix_secs();

        // For ExplicitFiles (Collections / Recent Imports), detect missing
        // files off the UI thread — treating files under offline roots as
        // offline rather than missing!
        let mut missing_files = Vec::new();
        let effective_scope = match &scope {
            IndexScope::ExplicitFiles(paths) => {
                let mut present = Vec::with_capacity(paths.len());
                let mut unindexed_present = Vec::new();
                for path in paths {
                    let root = self.owning_root_for(path);
                    let root_offline = self.offline_roots.contains(&root);
                    if path.is_file() {
                        present.push(path.clone());
                        unindexed_present.push((path.clone(), root));
                    } else if root_offline {
                        present.push(path.clone());
                    } else {
                        missing_files.push(path.clone());
                    }
                }
                // Ensure any existing explicit files not yet in the index get
                // queued immediately at high priority.
                let mut newly_extracted = Vec::new();
                for (path, root) in unindexed_present {
                    let already_indexed = self
                        .index
                        .list_stats_in_folder(path.parent().unwrap_or(Path::new("")), false)
                        .ok()
                        .is_some_and(|map| map.contains_key(&path));
                    if !already_indexed {
                        if let Some(pair) = extract_for_index(&path, &root, now) {
                            newly_extracted.push(pair);
                        }
                    }
                }
                if !newly_extracted.is_empty() {
                    let _ = self.index.upsert_batch(&newly_extracted);
                }
                IndexScope::ExplicitFiles(present)
            }
            other => other.clone(),
        };

        // Optional non-image files when browsing a Folder with
        // `show_only_images == false`.
        let mut non_image_files = Vec::new();
        let mut folder_error = None;
        if let IndexScope::Folder {
            path,
            include_subfolders,
        } = &effective_scope
        {
            let root = self.owning_root_for(path);
            if !path.is_dir() && !self.offline_roots.contains(&root) {
                folder_error = Some(format!("{}: folder is not accessible", path.display()));
            } else if include_non_images && path.is_dir() {
                if let Ok(all) = thumb_worker::list_files(
                    path,
                    ListingOptions {
                        include_subfolders: *include_subfolders,
                        images_only: false,
                        raw_only: false,
                        include_metadata: false,
                        compute_fingerprints: false,
                    },
                ) {
                    for p in all {
                        if !loader::is_importable_image(&p) {
                            non_image_files.push(p);
                        }
                    }
                }
            }
        }

        if let Some(error) = folder_error {
            let total_indexed_count = self.index.total_indexed_count().unwrap_or(0);
            self.send(IndexUpdate::QueryResult {
                generation,
                rows: Vec::new(),
                non_image_files: Vec::new(),
                missing_files,
                offline_paths: HashSet::new(),
                readiness: IndexReadinessCounts::default(),
                camera_choices: BTreeSet::new(),
                lens_choices: BTreeSet::new(),
                tag_choices: Vec::new(),
                total_indexed_count,
                error: Some(error),
            });
            return;
        }

        match self
            .index
            .query_scope(&effective_scope, &filter, sort, sort_asc, now)
        {
            Ok(IndexQueryResult {
                rows,
                offline_paths,
                readiness,
                camera_choices,
                lens_choices,
                tag_choices,
                total_indexed_count,
            }) => {
                self.send(IndexUpdate::QueryResult {
                    generation,
                    rows,
                    non_image_files,
                    missing_files,
                    offline_paths,
                    readiness,
                    camera_choices,
                    lens_choices,
                    tag_choices,
                    total_indexed_count,
                    error: None,
                });
            }
            Err(error) => {
                self.send(IndexUpdate::QueryResult {
                    generation,
                    rows: Vec::new(),
                    non_image_files: Vec::new(),
                    missing_files,
                    offline_paths: HashSet::new(),
                    readiness: IndexReadinessCounts::default(),
                    camera_choices: BTreeSet::new(),
                    lens_choices: BTreeSet::new(),
                    tag_choices: Vec::new(),
                    total_indexed_count: 0,
                    error: Some(error.to_string()),
                });
            }
        }
    }

    fn serve_thumbnail(&mut self, path: PathBuf) {
        let now = current_unix_secs();
        match self.index.load_active_thumbnail(&path, now) {
            Ok(ActiveThumbLookup::EditedHit {
                edit_id,
                adjustments_hash,
                thumb,
            }) => {
                self.send(IndexUpdate::ThumbnailReady {
                    generation: self.thumb_gen,
                    path,
                    image: Some(thumb),
                    rendered_key: Some((edit_id, adjustments_hash)),
                    needs_edit_render: None,
                });
                return;
            }
            Ok(ActiveThumbLookup::EditedMiss {
                edit_id,
                adjustments_hash,
                base_thumb,
                is_offline,
            }) => {
                let image = match base_thumb {
                    Some(thumb) => Some(thumb),
                    None => self.extract_and_cache_base_thumb(&path, now),
                };
                self.send(IndexUpdate::ThumbnailReady {
                    generation: self.thumb_gen,
                    path,
                    image,
                    rendered_key: None,
                    needs_edit_render: (!is_offline).then_some((edit_id, adjustments_hash)),
                });
                return;
            }
            Ok(ActiveThumbLookup::Base(Some(cached))) => {
                self.send(IndexUpdate::ThumbnailReady {
                    generation: self.thumb_gen,
                    path,
                    image: Some(cached),
                    rendered_key: None,
                    needs_edit_render: None,
                });
                return;
            }
            Ok(ActiveThumbLookup::Base(None)) | Err(_) => {}
        }

        let image = self.extract_and_cache_base_thumb(&path, now);
        self.send(IndexUpdate::ThumbnailReady {
            generation: self.thumb_gen,
            path,
            image,
            rendered_key: None,
            needs_edit_render: None,
        });
    }

    fn extract_and_cache_base_thumb(&mut self, path: &Path, now: i64) -> Option<ThumbImage> {
        if !path.is_file() || !loader::is_importable_image(path) {
            return None;
        }
        let extracted = thumb_worker::extract_file_data(path, false).image;
        if let Some(ref thumb) = extracted {
            if let Some(encoded) = library_index::encode_thumb_jpeg(thumb) {
                let _ = self.index.store_thumbnail(path, &encoded, now);
            }
        }
        extracted
    }
}

/// If `path` is a `.lowlab` sidecar (`foo.NEF.lowlab`), returns its paired
/// source image path (`foo.NEF`).
fn map_sidecar_event_to_image(path: &Path) -> Option<PathBuf> {
    let ext = path.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("lowlab") {
        return None;
    }
    let stem = path.file_stem()?;
    let parent = path.parent()?;
    let candidate = parent.join(stem);
    if sidecar::sidecar_path(&candidate) == path {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::library_query::{CullFlagFilter, LibraryFilter};
    use crate::core::sidecar::CullFlag;
    use std::fs;
    use uuid::Uuid;

    fn fresh_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lowlab-idx-worker-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_png(path: &Path, color: [u8; 3]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        image::RgbImage::from_pixel(24, 16, image::Rgb(color))
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    fn wait_for_idle_count(worker: &IndexWorker, expected_total: usize) -> IndexProgress {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last = IndexProgress::default();
        while Instant::now() < deadline {
            for upd in worker.drain_updates() {
                if let IndexUpdate::Progress(p) = upd {
                    last = p;
                    if matches!(last.phase, IndexPhase::Idle) && last.total_indexed == expected_total
                    {
                        return last;
                    }
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for idle with {expected_total} indexed; last={last:?}"
        );
    }

    #[test]
    fn startup_crawl_live_drop_sidecar_write_through_and_offline_root_preservation() {
        let base = fresh_dir("e2e");
        let db_path = base.join("cache/index.sqlite3");
        let root_a = base.join("root_a");
        let root_b = base.join("root_b");
        let img1 = root_a.join("one.png");
        let img2 = root_b.join("two.png");
        write_png(&img1, [200, 40, 40]);
        write_png(&img2, [40, 200, 40]);

        let worker = IndexWorker::spawn_at(db_path.clone(), || {}).unwrap();
        worker.sync_roots(vec![root_a.clone(), root_b.clone()], true);
        wait_for_idle_count(&worker, 2);

        // Live drop into root_a via path-change callback.
        let img3 = root_a.join("three.png");
        write_png(&img3, [40, 40, 200]);
        (worker.path_change_callback())(vec![img3.clone()]);
        wait_for_idle_count(&worker, 3);

        // Sidecar direct write-through makes img3 immediately match Green filter.
        worker.sidecar_saved(
            img3.clone(),
            SidecarIndexSummary {
                cull_flag: CullFlag::Green,
                has_edits: true,
                ..SidecarIndexSummary::default()
            },
        );
        worker.query(
            1,
            IndexScope::AllPhotos,
            LibraryFilter {
                cull_flag: CullFlagFilter::Green,
                ..LibraryFilter::default()
            },
            LibrarySort::Filename,
            true,
            false,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut matched = None;
        while Instant::now() < deadline && matched.is_none() {
            for upd in worker.drain_updates() {
                if let IndexUpdate::QueryResult {
                    generation: 1,
                    rows,
                    ..
                } = upd
                {
                    matched = Some(rows);
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        let rows = matched.expect("query result");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, img3);

        // Simulate unplugging root_b (move/remove directory) -> must stay indexed
        // as offline, NEVER pruned!
        let parked = base.join("parked_root_b");
        fs::rename(&root_b, &parked).unwrap();
        worker.sync_roots(vec![root_a.clone(), root_b.clone()], true);
        let prog = wait_for_idle_count(&worker, 3);
        assert!(prog.offline_roots.contains(&root_b));

        // Reconnect root_b -> transitions back online.
        fs::rename(&parked, &root_b).unwrap();
        worker.sync_roots(vec![root_a.clone(), root_b.clone()], true);
        let prog = wait_for_idle_count(&worker, 3);
        assert!(!prog.offline_roots.contains(&root_b));

        // RebuildAll wipes and re-indexes all 3 cleanly.
        worker.rebuild_all();
        wait_for_idle_count(&worker, 3);

        drop(worker);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn maps_sidecar_events_back_to_source_image() {
        let p = Path::new("/photos/DSC_0001.NEF.lowlab");
        assert_eq!(
            map_sidecar_event_to_image(p),
            Some(PathBuf::from("/photos/DSC_0001.NEF"))
        );
        assert_eq!(map_sidecar_event_to_image(Path::new("/photos/DSC_0001.NEF")), None);
    }

    #[test]
    fn paused_worker_still_serves_interactive_queries_and_resumes_crawl() {
        let base = fresh_dir("pause");
        let db_path = base.join("cache/index.sqlite3");
        let root = base.join("root");
        let img = root.join("shot.png");
        write_png(&img, [80, 120, 200]);

        let worker = IndexWorker::spawn_at(db_path, || {}).unwrap();
        worker.set_paused(true);
        worker.sync_roots(vec![root], true);
        // Query must answer immediately even while background crawl is paused.
        worker.query(
            9,
            IndexScope::AllPhotos,
            LibraryFilter::default(),
            LibrarySort::Filename,
            true,
            false,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_query = false;
        while Instant::now() < deadline && !saw_query {
            for upd in worker.drain_updates() {
                if let IndexUpdate::QueryResult { generation: 9, .. } = upd {
                    saw_query = true;
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_query, "interactive query must respond while paused");

        // Unpausing completes the deferred crawl.
        worker.set_paused(false);
        wait_for_idle_count(&worker, 1);

        drop(worker);
        let _ = fs::remove_dir_all(&base);
    }
}
