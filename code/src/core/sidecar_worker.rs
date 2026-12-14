//! Background sidecar reads, coalesced debounced writes, cull-flag updates,
//! and serialized image+sidecar OS-trash deletion.
//!
//! Routing cull-flag writes and image trashing through this single worker
//! guarantees that a pending debounced sidecar write can never race with or
//! resurrect a `.lowlab` file after its image has been moved to trash.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::core::sidecar::{self, CullFlag, GpsOverride, ImageSidecar};
use crate::core::trash;

const SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

enum Request {
    Load {
        image: PathBuf,
        generation: u64,
    },
    Save {
        image: PathBuf,
        sidecar: ImageSidecar,
    },
    SetCullFlag {
        image: PathBuf,
        flag: CullFlag,
    },
    SetGpsOverride {
        image: PathBuf,
        gps: Option<GpsOverride>,
    },
    TrashImages {
        images: Vec<PathBuf>,
    },
    Shutdown,
}

#[derive(Debug)]
pub enum SidecarUpdate {
    Loaded {
        image: PathBuf,
        generation: u64,
        result: Result<(ImageSidecar, bool), String>,
    },
    Saved {
        image: PathBuf,
        result: Result<(), String>,
    },
    Trashed {
        image: PathBuf,
        result: Result<(), String>,
    },
}

pub struct SidecarWorker {
    requests: mpsc::Sender<Request>,
    updates: mpsc::Receiver<SidecarUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SidecarWorker {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn spawn() -> Result<Self, std::io::Error> {
        Self::spawn_with_wake(|| {})
    }

    pub fn spawn_with_wake<F>(wake: F) -> Result<Self, std::io::Error>
    where
        F: Fn() + Send + 'static,
    {
        Self::spawn_inner(wake, trash::trash_image_with_sidecar)
    }

    #[cfg(test)]
    fn spawn_with_deleter<W, D>(wake: W, delete_fn: D) -> Result<Self, std::io::Error>
    where
        W: Fn() + Send + 'static,
        D: Fn(&Path) -> Result<(), String> + Send + 'static,
    {
        Self::spawn_inner(wake, delete_fn)
    }

    fn spawn_inner<W, D>(wake: W, delete_fn: D) -> Result<Self, std::io::Error>
    where
        W: Fn() + Send + 'static,
        D: Fn(&Path) -> Result<(), String> + Send + 'static,
    {
        let (requests, request_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("lowlab-sidecars".to_string())
            .spawn(move || sidecar_worker(request_rx, update_tx, wake, delete_fn))?;
        Ok(Self {
            requests,
            updates,
            thread: Some(thread),
        })
    }

    pub fn load(&self, image: PathBuf, generation: u64) {
        let _ = self.requests.send(Request::Load { image, generation });
    }

    pub fn save(&self, image: PathBuf, sidecar: ImageSidecar) {
        let _ = self.requests.send(Request::Save { image, sidecar });
    }

    pub fn set_cull_flag(&self, image: PathBuf, flag: CullFlag) {
        let _ = self.requests.send(Request::SetCullFlag { image, flag });
    }

    pub fn set_gps_override(&self, image: PathBuf, gps: Option<GpsOverride>) {
        let _ = self.requests.send(Request::SetGpsOverride { image, gps });
    }

    pub fn trash_images(&self, images: Vec<PathBuf>) {
        if images.is_empty() {
            return;
        }
        let _ = self.requests.send(Request::TrashImages { images });
    }

    pub fn drain_updates(&self) -> Vec<SidecarUpdate> {
        self.updates.try_iter().collect()
    }
}

impl Drop for SidecarWorker {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Shutdown);
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("[lowlab] sidecar worker panicked");
            }
        }
    }
}

struct WorkerState<W, D> {
    pending: HashMap<PathBuf, ImageSidecar>,
    deadline: Option<Instant>,
    trash_queue: VecDeque<PathBuf>,
    trash_queued: HashSet<PathBuf>,
    updates: mpsc::Sender<SidecarUpdate>,
    wake: W,
    delete_fn: D,
}

impl<W, D> WorkerState<W, D>
where
    W: Fn(),
    D: Fn(&Path) -> Result<(), String>,
{
    fn new(updates: mpsc::Sender<SidecarUpdate>, wake: W, delete_fn: D) -> Self {
        Self {
            pending: HashMap::new(),
            deadline: None,
            trash_queue: VecDeque::new(),
            trash_queued: HashSet::new(),
            updates,
            wake,
            delete_fn,
        }
    }

    fn send_update(&self, update: SidecarUpdate) {
        let _ = self.updates.send(update);
        (self.wake)();
    }

    /// Handles one incoming request. Returns `true` when `Request::Shutdown`
    /// was received.
    fn handle_request(&mut self, request: Request) -> bool {
        match request {
            Request::Load { image, generation } => {
                let result = match self.pending.get(&image) {
                    Some(sidecar) => Ok((sidecar.clone(), true)),
                    None => sidecar::read_for_image(&image).map_err(|error| error.to_string()),
                };
                self.send_update(SidecarUpdate::Loaded {
                    image,
                    generation,
                    result,
                });
            }
            Request::Save { image, sidecar } => {
                self.pending.insert(image, sidecar);
                self.deadline = Some(Instant::now() + SAVE_DEBOUNCE);
            }
            Request::SetCullFlag { image, flag } => {
                if let Some(sidecar) = self.pending.get_mut(&image) {
                    sidecar.set_cull_flag(flag);
                    self.deadline = Some(Instant::now() + SAVE_DEBOUNCE);
                } else {
                    match sidecar::read_for_image(&image) {
                        Ok((mut sidecar, _)) => {
                            sidecar.set_cull_flag(flag);
                            self.pending.insert(image, sidecar);
                            self.deadline = Some(Instant::now() + SAVE_DEBOUNCE);
                        }
                        Err(error) => {
                            self.send_update(SidecarUpdate::Saved {
                                image,
                                result: Err(error.to_string()),
                            });
                        }
                    }
                }
            }
            Request::SetGpsOverride { image, gps } => {
                if let Some(sidecar) = self.pending.get_mut(&image) {
                    match sidecar.set_gps_override(gps) {
                        Ok(()) => {
                            self.deadline = Some(Instant::now() + SAVE_DEBOUNCE);
                        }
                        Err(error) => {
                            self.send_update(SidecarUpdate::Saved {
                                image,
                                result: Err(error.to_string()),
                            });
                        }
                    }
                } else {
                    match sidecar::read_for_image(&image) {
                        Ok((mut sidecar, _)) => match sidecar.set_gps_override(gps) {
                            Ok(()) => {
                                self.pending.insert(image, sidecar);
                                self.deadline = Some(Instant::now() + SAVE_DEBOUNCE);
                            }
                            Err(error) => {
                                self.send_update(SidecarUpdate::Saved {
                                    image,
                                    result: Err(error.to_string()),
                                });
                            }
                        },
                        Err(error) => {
                            self.send_update(SidecarUpdate::Saved {
                                image,
                                result: Err(error.to_string()),
                            });
                        }
                    }
                }
            }
            Request::TrashImages { images } => {
                for image in images {
                    if self.trash_queued.insert(image.clone()) {
                        self.trash_queue.push_back(image);
                    }
                }
            }
            Request::Shutdown => return true,
        }
        false
    }

    fn flush_pending(&mut self) {
        let to_flush: Vec<PathBuf> = self
            .pending
            .keys()
            .filter(|path| !self.trash_queued.contains(*path))
            .cloned()
            .collect();
        for image in to_flush {
            if let Some(sidecar) = self.pending.remove(&image) {
                let result = sidecar::write_sidecar(&sidecar::sidecar_path(&image), &sidecar)
                    .map_err(|error| error.to_string());
                self.send_update(SidecarUpdate::Saved { image, result });
            }
        }
        self.deadline = if self.pending.is_empty() {
            None
        } else {
            Some(Instant::now() + SAVE_DEBOUNCE)
        };
    }

    fn process_one_trash(&mut self) {
        let Some(image) = self.trash_queue.pop_front() else {
            return;
        };
        self.trash_queued.remove(&image);
        let cancelled_pending = self.pending.remove(&image);
        let result = (self.delete_fn)(&image);
        if result.is_err() {
            if let Some(sidecar) = cancelled_pending {
                self.pending.insert(image.clone(), sidecar);
                self.deadline
                    .get_or_insert_with(|| Instant::now() + SAVE_DEBOUNCE);
            }
        }
        if self.pending.is_empty() {
            self.deadline = None;
        }
        self.send_update(SidecarUpdate::Trashed { image, result });
    }

    fn drain_all_trash_and_flush(&mut self) {
        while !self.trash_queue.is_empty() {
            self.process_one_trash();
        }
        self.flush_pending();
    }
}

fn sidecar_worker<W, D>(
    requests: mpsc::Receiver<Request>,
    updates: mpsc::Sender<SidecarUpdate>,
    wake: W,
    delete_fn: D,
) where
    W: Fn(),
    D: Fn(&Path) -> Result<(), String>,
{
    let mut state = WorkerState::new(updates, wake, delete_fn);
    loop {
        if !state.trash_queue.is_empty() {
            // Drain immediately available control requests between trash items
            // so Load/Save/SetCullFlag/Shutdown stay responsive.
            loop {
                match requests.try_recv() {
                    Ok(request) => {
                        if state.handle_request(request) {
                            state.drain_all_trash_and_flush();
                            return;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        state.drain_all_trash_and_flush();
                        return;
                    }
                }
            }
            if let Some(until) = state.deadline {
                if Instant::now() >= until {
                    state.flush_pending();
                }
            }
            state.process_one_trash();
            continue;
        }

        let request = match state.deadline {
            Some(until) => match requests
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    state.flush_pending();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    state.flush_pending();
                    return;
                }
            },
            None => match requests.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
        };
        if state.handle_request(request) {
            state.drain_all_trash_and_flush();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_folder(label: &str) -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("lowlab-sidecar-{label}-{suffix}"));
        fs::create_dir_all(&folder).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        folder
    }

    #[test]
    fn debounced_saves_coalesce_and_flush_on_shutdown() {
        let folder = make_temp_folder("worker");
        let image = folder.join("one.jpg");

        let worker = SidecarWorker::spawn().unwrap_or_else(|e| panic!("spawn failed: {e}"));
        let mut sidecar = ImageSidecar::new();
        sidecar
            .set_rating_override(Some(2))
            .unwrap_or_else(|e| panic!("rating failed: {e}"));
        worker.save(image.clone(), sidecar.clone());
        sidecar
            .set_rating_override(Some(5))
            .unwrap_or_else(|e| panic!("rating failed: {e}"));
        worker.save(image.clone(), sidecar);
        drop(worker);

        let (saved, exists) =
            sidecar::read_for_image(&image).unwrap_or_else(|e| panic!("read failed: {e}"));
        assert!(exists);
        assert_eq!(saved.metadata.rating_override, Some(5));
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn a_reload_observes_a_pending_unsaved_snapshot() {
        let folder = make_temp_folder("pending");
        let image = folder.join("one.nef");
        let worker = SidecarWorker::spawn().unwrap_or_else(|e| panic!("spawn failed: {e}"));
        let mut edited = ImageSidecar::new();
        edited
            .set_rating_override(Some(5))
            .unwrap_or_else(|e| panic!("rating failed: {e}"));
        worker.save(image.clone(), edited);
        worker.load(image.clone(), 1);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for update in worker.drain_updates() {
                if let SidecarUpdate::Loaded {
                    generation, result, ..
                } = update
                {
                    assert_eq!(generation, 1);
                    let (loaded, exists) =
                        result.unwrap_or_else(|e| panic!("load failed: {e}"));
                    assert!(exists);
                    assert_eq!(loaded.metadata.rating_override, Some(5));
                    drop(worker);
                    let _ = fs::remove_dir_all(folder);
                    return;
                }
            }
            assert!(Instant::now() < deadline, "sidecar reload timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn set_cull_flag_coalesces_with_pending_save_and_flushes() {
        let folder = make_temp_folder("cull-coalesce");
        let image = folder.join("shot.nef");
        let worker = SidecarWorker::spawn().unwrap_or_else(|e| panic!("spawn failed: {e}"));

        let mut edited = ImageSidecar::new();
        edited
            .set_rating_override(Some(4))
            .unwrap_or_else(|e| panic!("rating failed: {e}"));
        worker.save(image.clone(), edited);
        worker.set_cull_flag(image.clone(), CullFlag::Green);
        drop(worker);

        let (saved, exists) =
            sidecar::read_for_image(&image).unwrap_or_else(|e| panic!("read failed: {e}"));
        assert!(exists);
        assert_eq!(saved.metadata.rating_override, Some(4));
        assert_eq!(saved.metadata.cull_flag, CullFlag::Green);
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn set_cull_flag_does_not_clobber_corrupt_sidecar() {
        let folder = make_temp_folder("cull-corrupt");
        let image = folder.join("broken.nef");
        let sidecar_file = sidecar::sidecar_path(&image);
        let corrupt_content = "schema_version = 999\nnot valid = [[\n";
        fs::write(&sidecar_file, corrupt_content)
            .unwrap_or_else(|e| panic!("write failed: {e}"));

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_bg = Arc::clone(&wakes);
        let worker = SidecarWorker::spawn_with_wake(move || {
            wakes_bg.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap_or_else(|e| panic!("spawn failed: {e}"));
        worker.set_cull_flag(image.clone(), CullFlag::Red);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_error = false;
        while !saw_error {
            for update in worker.drain_updates() {
                if let SidecarUpdate::Saved {
                    image: updated,
                    result,
                } = update
                {
                    assert_eq!(updated, image);
                    assert!(result.is_err());
                    saw_error = true;
                }
            }
            if !saw_error {
                assert!(Instant::now() < deadline, "corrupt sidecar error timed out");
                thread::sleep(Duration::from_millis(5));
            }
        }
        drop(worker);

        assert!(wakes.load(Ordering::SeqCst) >= 1);
        let on_disk =
            fs::read_to_string(&sidecar_file).unwrap_or_else(|e| panic!("read failed: {e}"));
        assert_eq!(on_disk, corrupt_content);
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn trash_cancels_pending_sidecar_write_so_no_orphan_is_created() {
        let folder = make_temp_folder("trash-cancel-pending");
        let image = folder.join("doomed.nef");
        let sidecar_file = sidecar::sidecar_path(&image);
        fs::write(&image, b"raw").unwrap_or_else(|e| panic!("write failed: {e}"));

        let worker = SidecarWorker::spawn_with_deleter(
            || {},
            |path| {
                trash::delete_image_with_sidecar(path, |target| {
                    fs::remove_file(target).map_err(|e| e.to_string())
                })
            },
        )
        .unwrap_or_else(|e| panic!("spawn failed: {e}"));

        // Queue a debounced flag write, then immediately trash before the
        // 300 ms debounce fires.
        worker.set_cull_flag(image.clone(), CullFlag::Red);
        worker.trash_images(vec![image.clone(), image.clone()]);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut trashed_count = 0usize;
        while trashed_count == 0 {
            for update in worker.drain_updates() {
                if let SidecarUpdate::Trashed {
                    image: trashed,
                    result,
                } = update
                {
                    assert_eq!(trashed, image);
                    assert_eq!(result, Ok(()));
                    trashed_count += 1;
                }
            }
            if trashed_count == 0 {
                assert!(Instant::now() < deadline, "trash update timed out");
                thread::sleep(Duration::from_millis(5));
            }
        }
        // Duplicate path in the batch must only be processed once.
        drop(worker);
        assert_eq!(trashed_count, 1);
        assert!(!image.exists());
        assert!(
            !sidecar_file.exists(),
            "debounced write must not resurrect an orphaned sidecar"
        );
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn failed_trash_restores_pending_sidecar_write() {
        let folder = make_temp_folder("trash-fail-restore");
        let image = folder.join("protected.nef");
        fs::write(&image, b"raw").unwrap_or_else(|e| panic!("write failed: {e}"));

        let worker = SidecarWorker::spawn_with_deleter(
            || {},
            |_path| Err("permission denied".to_string()),
        )
        .unwrap_or_else(|e| panic!("spawn failed: {e}"));

        worker.set_cull_flag(image.clone(), CullFlag::Yellow);
        worker.trash_images(vec![image.clone()]);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_err = false;
        while !saw_err {
            for update in worker.drain_updates() {
                if let SidecarUpdate::Trashed {
                    image: trashed,
                    result,
                } = update
                {
                    assert_eq!(trashed, image);
                    assert_eq!(result, Err("permission denied".to_string()));
                    saw_err = true;
                }
            }
            if !saw_err {
                assert!(Instant::now() < deadline, "failed trash update timed out");
                thread::sleep(Duration::from_millis(5));
            }
        }
        drop(worker);

        let (saved, exists) =
            sidecar::read_for_image(&image).unwrap_or_else(|e| panic!("read failed: {e}"));
        assert!(exists);
        assert_eq!(saved.metadata.cull_flag, CullFlag::Yellow);
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn set_gps_override_coalesces_with_pending_save_and_flushes() {
        let folder = make_temp_folder("gps-coalesce");
        let image = folder.join("hike.nef");
        let worker = SidecarWorker::spawn().unwrap_or_else(|e| panic!("spawn failed: {e}"));

        worker.set_cull_flag(image.clone(), CullFlag::Green);
        worker.set_gps_override(
            image.clone(),
            Some(GpsOverride::Set {
                latitude: 47.2692,
                longitude: 11.4041,
                altitude: Some(574.0),
            }),
        );
        drop(worker);

        let (saved, exists) =
            sidecar::read_for_image(&image).unwrap_or_else(|e| panic!("read failed: {e}"));
        assert!(exists);
        assert_eq!(saved.metadata.cull_flag, CullFlag::Green);
        assert_eq!(
            saved.metadata.gps_override,
            Some(GpsOverride::Set {
                latitude: 47.2692,
                longitude: 11.4041,
                altitude: Some(574.0),
            })
        );
        let _ = fs::remove_dir_all(folder);
    }
}
