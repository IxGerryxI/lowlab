//! Background sidecar reads and coalesced debounced writes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::core::sidecar::{self, ImageSidecar};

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
}

pub struct SidecarWorker {
    requests: mpsc::Sender<Request>,
    updates: mpsc::Receiver<SidecarUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SidecarWorker {
    pub fn spawn() -> Result<Self, std::io::Error> {
        let (requests, request_rx) = mpsc::channel();
        let (update_tx, updates) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("lowlab-sidecars".to_string())
            .spawn(move || sidecar_worker(request_rx, update_tx))?;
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

fn sidecar_worker(requests: mpsc::Receiver<Request>, updates: mpsc::Sender<SidecarUpdate>) {
    let mut pending: HashMap<PathBuf, ImageSidecar> = HashMap::new();
    let mut deadline: Option<Instant> = None;
    loop {
        let request = match deadline {
            Some(until) => {
                match requests.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(request) => request,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        flush_pending(&mut pending, &updates);
                        deadline = None;
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        flush_pending(&mut pending, &updates);
                        return;
                    }
                }
            }
            None => match requests.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
        };
        match request {
            Request::Load { image, generation } => {
                let result = match pending.get(&image) {
                    Some(sidecar) => Ok((sidecar.clone(), true)),
                    None => sidecar::read_for_image(&image).map_err(|error| error.to_string()),
                };
                let _ = updates.send(SidecarUpdate::Loaded {
                    image,
                    generation,
                    result,
                });
            }
            Request::Save { image, sidecar } => {
                pending.insert(image, sidecar);
                deadline = Some(Instant::now() + SAVE_DEBOUNCE);
            }
            Request::Shutdown => {
                flush_pending(&mut pending, &updates);
                return;
            }
        }
    }
}

fn flush_pending(
    pending: &mut HashMap<PathBuf, ImageSidecar>,
    updates: &mpsc::Sender<SidecarUpdate>,
) {
    let pending = std::mem::take(pending);
    for (image, sidecar) in pending {
        let result = sidecar::write_sidecar(&sidecar::sidecar_path(&image), &sidecar)
            .map_err(|error| error.to_string());
        let _ = updates.send(SidecarUpdate::Saved { image, result });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn debounced_saves_coalesce_and_flush_on_shutdown() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("lowlab-sidecar-worker-{suffix}"));
        fs::create_dir_all(&folder).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        let image = folder.join("one.jpg");

        let worker = SidecarWorker::spawn().unwrap();
        let mut sidecar = ImageSidecar::new();
        sidecar.set_rating_override(Some(2)).unwrap();
        worker.save(image.clone(), sidecar.clone());
        sidecar.set_rating_override(Some(5)).unwrap();
        worker.save(image.clone(), sidecar);
        drop(worker);

        let (saved, exists) = sidecar::read_for_image(&image).unwrap();
        assert!(exists);
        assert_eq!(saved.metadata.rating_override, Some(5));
        let _ = fs::remove_dir_all(folder);
    }

    #[test]
    fn a_reload_observes_a_pending_unsaved_snapshot() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("lowlab-sidecar-pending-{suffix}"));
        fs::create_dir_all(&folder).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        let image = folder.join("one.nef");
        let worker = SidecarWorker::spawn().unwrap();
        let mut edited = ImageSidecar::new();
        edited.set_rating_override(Some(5)).unwrap();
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
                    let (loaded, exists) = result.unwrap();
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
}
