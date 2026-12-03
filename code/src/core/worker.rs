//! Background decode & render worker.
//!
//! Concurrency model (AGENTS.md "Concurrency & State"):
//!
//! - All heavy work (file I/O, RAW decoding, linear downscaling, adjustment
//!   pipeline, sRGB encoding) runs on the worker thread; the egui update loop
//!   only sends requests and drains responses non-blockingly.
//! - Communication is message passing with ownership transfer — image
//!   buffers move through channels or stay privately owned by the worker,
//!   never behind locks.
//! - Decode once, render many: on `OpenFile`, the worker decodes the RAW once,
//!   downscales the camera-linear buffer to `<=2048 px` long edge, drops the
//!   larger half-size buffer, and keeps the immutable preview base + a reused
//!   `Vec<f32>` scratch buffer for fast `RenderAdjustments` slider updates.
//! - Latest-wins: when requests pile up while the worker is busy, superseded
//!   requests are dropped (and same-path `RenderAdjustments` fold directly
//!   into a pending `OpenFile`) before work is spent on them.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::core::loader::{self, LoadedContent, RawMetadata};
use crate::core::sidecar::AdjustmentState;
use crate::pipeline::{self, Histogram, LinearRgbImage};

pub enum WorkerRequest {
    OpenFile {
        generation: u64,
        path: PathBuf,
        adjustment_state: AdjustmentState,
    },
    RenderAdjustments {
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
    Rendered {
        generation: u64,
        path: PathBuf,
        render_time: Duration,
        adjustment_state: AdjustmentState,
        preview_rgb: Vec<u8>,
        preview_size: [usize; 2],
        histogram: Box<Histogram>,
    },
    Failed {
        generation: u64,
        path: PathBuf,
        message: String,
    },
}

/// Worker-private cache of the currently active RAW image.
/// When Step 1 spatial operations (lens, crop, blemish repair) land, a second
/// post-Step-1 cache entry attaches here so Step 2–5 slider drags skip spatial
/// recomputation.
struct CachedRaw {
    path: PathBuf,
    metadata: RawMetadata,
    /// Immutable downscaled camera-linear RGB (<=2048 px long edge).
    preview_base: LinearRgbImage,
    /// Reused across slider renders to avoid per-drag heap churn.
    scratch: Vec<f32>,
}

#[derive(Debug, PartialEq)]
enum PendingWork {
    Open {
        generation: u64,
        path: PathBuf,
        adjustment_state: AdjustmentState,
    },
    Render {
        generation: u64,
        path: PathBuf,
        adjustment_state: AdjustmentState,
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
    let mut cached_raw: Option<CachedRaw> = None;

    while let Ok(request) = requests.recv() {
        let initial = match request {
            WorkerRequest::Shutdown => return,
            WorkerRequest::OpenFile {
                generation,
                path,
                adjustment_state,
            } => PendingWork::Open {
                generation,
                path,
                adjustment_state,
            },
            WorkerRequest::RenderAdjustments {
                generation,
                path,
                adjustment_state,
            } => PendingWork::Render {
                generation,
                path,
                adjustment_state,
            },
        };

        // Latest-wins: absorb requests that queued up while busy and only
        // execute the newest effective operation.
        match drain_to_latest(&requests, initial) {
            Some(PendingWork::Open {
                generation,
                path,
                adjustment_state,
            }) => {
                process_open_file(
                    &mut cached_raw,
                    &responses,
                    generation,
                    &path,
                    adjustment_state,
                );
            }
            Some(PendingWork::Render {
                generation,
                path,
                adjustment_state,
            }) => {
                process_render_adjustments(
                    &mut cached_raw,
                    &responses,
                    generation,
                    &path,
                    adjustment_state,
                );
            }
            None => return, // Shutdown superseded the pending work
        }
    }
}

/// Consumes queued requests, keeping only the newest effective work item.
/// Returns `None` if a Shutdown request was among them.
fn drain_to_latest(
    requests: &mpsc::Receiver<WorkerRequest>,
    mut pending: PendingWork,
) -> Option<PendingWork> {
    while let Ok(next) = requests.try_recv() {
        match next {
            WorkerRequest::Shutdown => return None,
            WorkerRequest::OpenFile {
                generation,
                path,
                adjustment_state,
            } => {
                pending = PendingWork::Open {
                    generation,
                    path,
                    adjustment_state,
                };
            }
            WorkerRequest::RenderAdjustments {
                generation,
                path,
                adjustment_state,
            } => {
                // If an OpenFile for the same path is still queued, fold the
                // newer adjustment state directly into it to avoid a second pass.
                if let PendingWork::Open {
                    path: ref open_path,
                    ..
                } = pending
                {
                    if *open_path == path {
                        pending = PendingWork::Open {
                            generation,
                            path,
                            adjustment_state,
                        };
                        continue;
                    }
                }
                pending = PendingWork::Render {
                    generation,
                    path,
                    adjustment_state,
                };
            }
        }
    }
    Some(pending)
}

fn process_open_file(
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    generation: u64,
    path: &Path,
    adjustment_state: AdjustmentState,
) {
    let started = Instant::now();

    let result = if loader::is_raw_path(path) {
        loader::load_preview(path).map(|loaded| {
            // Downscale once to working preview resolution and drop the larger
            // half-size buffer promptly (AGENTS.md memory rules).
            let preview_base = pipeline::downscale_linear_to_max_edge(
                &loaded.image,
                pipeline::PREVIEW_MAX_LONG_EDGE,
            );
            let metadata = loaded.metadata;
            let loaded_path = loaded.path;
            drop(loaded.image);

            let mut scratch = Vec::with_capacity(preview_base.data.len());
            let preview_rgb = pipeline::render_preview_into(
                &preview_base,
                &mut scratch,
                metadata.camera_wb,
                &metadata.camera_to_srgb,
                &adjustment_state,
            );
            let preview_size = [preview_base.width, preview_base.height];
            let histogram = Histogram::from_srgb_rgb8(&preview_rgb);

            *cached_raw = Some(CachedRaw {
                path: loaded_path.clone(),
                metadata: metadata.clone(),
                preview_base,
                scratch,
            });

            LoadedContent::Raw {
                path: loaded_path,
                metadata,
                preview_rgb,
                preview_size,
                histogram,
            }
        })
    } else {
        // Switching to a non-RAW display image releases any cached RAW buffer.
        *cached_raw = None;
        loader::load_display_image(path).map(LoadedContent::Display)
    };

    match result {
        Ok(content) => {
            let _ = responses.send(WorkerResponse::Loaded {
                generation,
                decode_time: started.elapsed(),
                adjustment_state,
                content: Box::new(content),
            });
        }
        Err(error) => {
            *cached_raw = None;
            let _ = responses.send(WorkerResponse::Failed {
                generation,
                path: path.to_path_buf(),
                message: error.to_string(),
            });
        }
    }
}

fn process_render_adjustments(
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    generation: u64,
    path: &Path,
    adjustment_state: AdjustmentState,
) {
    if let Some(cached) = cached_raw.as_mut().filter(|raw| raw.path == path) {
        let started = Instant::now();
        let preview_rgb = pipeline::render_preview_into(
            &cached.preview_base,
            &mut cached.scratch,
            cached.metadata.camera_wb,
            &cached.metadata.camera_to_srgb,
            &adjustment_state,
        );
        let preview_size = [cached.preview_base.width, cached.preview_base.height];
        let histogram = Box::new(Histogram::from_srgb_rgb8(&preview_rgb));
        let _ = responses.send(WorkerResponse::Rendered {
            generation,
            path: cached.path.clone(),
            render_time: started.elapsed(),
            adjustment_state,
            preview_rgb,
            preview_size,
            histogram,
        });
        return;
    }

    // Cache miss: only RAW files participate in the adjustment pipeline.
    if loader::is_raw_path(path) {
        process_open_file(cached_raw, responses, generation, path, adjustment_state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::sidecar::{ColorGradingState, NormalizationState};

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

    #[test]
    fn drain_coalesces_render_burst_and_folds_into_same_path_open() {
        let (tx, rx) = mpsc::channel();
        let path = PathBuf::from("/photos/shot.NEF");

        // Same-path RenderAdjustments folds into a pending OpenFile.
        let initial = PendingWork::Open {
            generation: 1,
            path: path.clone(),
            adjustment_state: AdjustmentState::default(),
        };
        let edited = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 1.5,
                contrast: 25.0,
                ..NormalizationState::default()
            },
            ..AdjustmentState::default()
        };
        tx.send(WorkerRequest::RenderAdjustments {
            generation: 2,
            path: path.clone(),
            adjustment_state: edited.clone(),
        })
        .unwrap();
        let folded = drain_to_latest(&rx, initial);
        assert_eq!(
            folded,
            Some(PendingWork::Open {
                generation: 2,
                path: path.clone(),
                adjustment_state: edited.clone(),
            })
        );

        // Rapid burst of RenderAdjustments collapses to only the newest one.
        let burst_start = PendingWork::Render {
            generation: 3,
            path: path.clone(),
            adjustment_state: AdjustmentState::default(),
        };
        tx.send(WorkerRequest::RenderAdjustments {
            generation: 4,
            path: path.clone(),
            adjustment_state: AdjustmentState {
                normalization: NormalizationState {
                    exposure_ev: 0.5,
                    ..NormalizationState::default()
                },
                ..AdjustmentState::default()
            },
        })
        .unwrap();
        let final_adj = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 2.0,
                ..NormalizationState::default()
            },
            color: ColorGradingState {
                saturation: 30.0,
                ..ColorGradingState::default()
            },
        };
        tx.send(WorkerRequest::RenderAdjustments {
            generation: 5,
            path: path.clone(),
            adjustment_state: final_adj.clone(),
        })
        .unwrap();
        assert_eq!(
            drain_to_latest(&rx, burst_start),
            Some(PendingWork::Render {
                generation: 5,
                path,
                adjustment_state: final_adj,
            })
        );
    }
}
