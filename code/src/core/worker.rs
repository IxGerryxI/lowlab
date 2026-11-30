//! Background decode worker.
//!
//! Concurrency model (AGENTS.md "Concurrency & State"):
//!
//! - All heavy work (file I/O, RAW decoding, preview rendering) runs on the
//!   worker thread; the egui update loop only sends requests and drains
//!   responses non-blockingly, so it never blocks.
//! - Communication is message passing with ownership transfer — image
//!   buffers move through channels and are never behind locks.
//! - Latest-wins: when requests pile up while the worker is busy, superseded
//!   requests are dropped before any work is spent on them.
//! - Every request carries a generation id; the UI additionally discards
//!   stale responses whose generation no longer matches the newest request.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::core::loader::{self, LoadedContent};
use crate::core::sidecar::AdjustmentState;
use crate::pipeline;

pub enum WorkerRequest {
    OpenFile {
        generation: u64,
        path: PathBuf,
        adjustment_state: AdjustmentState,
    },
    Shutdown,
}

pub enum WorkerResponse {
    Loaded {
        generation: u64,
        decode_time: Duration,
        adjustment_state: AdjustmentState,
        content: Box<LoadedContent>,
    },
    Failed {
        generation: u64,
        path: PathBuf,
        message: String,
    },
}

/// Handle owned by the UI side: request sender, response drain, and the
/// worker thread's join handle.
pub struct WorkerHandle {
    requests: mpsc::Sender<WorkerRequest>,
    responses: mpsc::Receiver<WorkerResponse>,
    thread: Option<thread::JoinHandle<()>>,
}

impl WorkerHandle {
    pub fn spawn() -> Result<Self, std::io::Error> {
        let (request_tx, request_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("lowlab-decode".to_string())
            .spawn(move || worker_loop(request_rx, response_tx))?;
        Ok(Self {
            requests: request_tx,
            responses: response_rx,
            thread: Some(handle),
        })
    }

    /// Queues a request. Fails only if the worker thread has died.
    pub fn send_request(&self, request: WorkerRequest) -> Result<(), String> {
        self.requests
            .send(request)
            .map_err(|_| "the decode worker is no longer running".to_string())
    }

    /// Non-blocking drain of all completed responses (called once per frame).
    pub fn drain_responses(&self) -> Vec<WorkerResponse> {
        let mut responses = Vec::new();
        while let Ok(response) = self.responses.try_recv() {
            responses.push(response);
        }
        responses
    }

    /// Asks the worker to exit and waits for it. Idempotent.
    pub fn shutdown(&mut self) {
        // Sending can fail if the worker already exited; that is fine.
        let _ = self.requests.send(WorkerRequest::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(requests: mpsc::Receiver<WorkerRequest>, responses: mpsc::Sender<WorkerResponse>) {
    while let Ok(request) = requests.recv() {
        match request {
            WorkerRequest::Shutdown => return,
            WorkerRequest::OpenFile {
                generation,
                path,
                adjustment_state,
            } => {
                // Latest-wins: absorb requests that queued up while busy and
                // only work on the newest one.
                match drain_to_latest(&requests, generation, path, adjustment_state) {
                    Some((generation, path, adjustment_state)) => {
                        process_open_file(&responses, generation, &path, adjustment_state);
                    }
                    None => return, // Shutdown superseded the pending work
                }
            }
        }
    }
}

/// Consumes queued requests, keeping only the newest. Returns `None` if a
/// Shutdown request was among them.
fn drain_to_latest(
    requests: &mpsc::Receiver<WorkerRequest>,
    mut generation: u64,
    mut path: PathBuf,
    mut adjustment_state: AdjustmentState,
) -> Option<(u64, PathBuf, AdjustmentState)> {
    while let Ok(next) = requests.try_recv() {
        match next {
            WorkerRequest::OpenFile {
                generation: newer_generation,
                path: newer_path,
                adjustment_state: newer_adjustment_state,
            } => {
                generation = newer_generation;
                path = newer_path;
                adjustment_state = newer_adjustment_state;
            }
            WorkerRequest::Shutdown => return None,
        }
    }
    Some((generation, path, adjustment_state))
}

fn process_open_file(
    responses: &mpsc::Sender<WorkerResponse>,
    generation: u64,
    path: &Path,
    adjustment_state: AdjustmentState,
) {
    let started = Instant::now();

    // Preview render off the UI thread: sRGB-encoding a multi-MP buffer
    // costs tens of ms.
    //
    // Color-space transition (RAW only): camera-linear RGB ->
    // white-balanced linear (in place, ownership held here) -> sRGB
    // display bytes. Display images arrive as final sRGB bytes.
    let result = if loader::is_raw_path(path) {
        loader::load_preview(path).map(|mut loaded| {
            let multipliers =
                pipeline::normalize_white_balance_multipliers(loaded.metadata.camera_wb);
            pipeline::apply_white_balance(&mut loaded.image, multipliers);
            let preview_rgb = pipeline::encode_srgb_preview(&loaded.image);
            let preview_size = [loaded.image.width, loaded.image.height];
            LoadedContent::Raw {
                loaded,
                preview_rgb,
                preview_size,
            }
        })
    } else {
        loader::load_display_image(path).map(LoadedContent::Display)
    };

    match result {
        Ok(content) => {
            // Send failure means the app is shutting down; nothing to report.
            let _ = responses.send(WorkerResponse::Loaded {
                generation,
                decode_time: started.elapsed(),
                adjustment_state,
                content: Box::new(content),
            });
        }
        Err(error) => {
            let _ = responses.send(WorkerResponse::Failed {
                generation,
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_or_panic() -> WorkerHandle {
        match WorkerHandle::spawn() {
            Ok(handle) => handle,
            Err(error) => panic!("failed to spawn worker: {error}"),
        }
    }

    fn send_or_panic(handle: &WorkerHandle, request: WorkerRequest) {
        if let Err(message) = handle.send_request(request) {
            panic!("failed to send request: {message}");
        }
    }

    /// The newest queued request must win: two opens back-to-back for
    /// nonexistent files; the final response must belong to the second one.
    #[test]
    fn latest_request_wins() {
        let handle = spawn_or_panic();
        send_or_panic(
            &handle,
            WorkerRequest::OpenFile {
                generation: 1,
                path: PathBuf::from("/nonexistent/lowlab-test-a.raw"),
                adjustment_state: AdjustmentState::default(),
            },
        );
        send_or_panic(
            &handle,
            WorkerRequest::OpenFile {
                generation: 2,
                path: PathBuf::from("/nonexistent/lowlab-test-b.raw"),
                adjustment_state: AdjustmentState::default(),
            },
        );

        // Wait until both responses are observable (both paths fail fast).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut last_generation = 0u64;
        let mut last_path = PathBuf::new();
        let mut saw_generation_two = false;
        while Instant::now() < deadline && !saw_generation_two {
            for response in handle.drain_responses() {
                if let WorkerResponse::Failed {
                    generation, path, ..
                } = response
                {
                    last_generation = generation;
                    last_path = path;
                    saw_generation_two = generation == 2;
                }
            }
            if !saw_generation_two {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(saw_generation_two, "never received generation 2");
        assert_eq!(last_generation, 2);
        assert_eq!(last_path, PathBuf::from("/nonexistent/lowlab-test-b.raw"));
    }

    #[test]
    fn reports_missing_files_as_failures() {
        let handle = spawn_or_panic();
        send_or_panic(
            &handle,
            WorkerRequest::OpenFile {
                generation: 1,
                path: PathBuf::from("/nonexistent/lowlab-test.raw"),
                adjustment_state: AdjustmentState::default(),
            },
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for response in handle.drain_responses() {
                if let WorkerResponse::Failed {
                    generation,
                    message,
                    ..
                } = response
                {
                    assert_eq!(generation, 1);
                    assert!(!message.is_empty());
                    return;
                }
            }
            if Instant::now() > deadline {
                panic!("no failure response in time");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
