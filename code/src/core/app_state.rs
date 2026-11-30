//! Application state: orchestration between the UI and the decode worker.
//!
//! The UI sends commands (open file), the worker does the heavy work, and
//! this module reconciles responses — never blocking, never holding image
//! buffers behind locks.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::core::loader::LoadedContent;
use crate::core::sidecar::AdjustmentState;
use crate::core::worker::{WorkerHandle, WorkerRequest, WorkerResponse};

/// What the status bar shows.
#[derive(Debug, Clone)]
pub enum LoadStatus {
    /// Nothing in flight (an image may or may not be loaded).
    Idle,
    Loading {
        path: PathBuf,
    },
    Failed {
        path: PathBuf,
        message: String,
    },
}

/// Everything the UI needs to display the most recently loaded image.
pub struct CurrentImage {
    pub content: LoadedContent,
    pub decode_time: Duration,
    /// Edit snapshot that accompanied this background render request.
    pub edit_state: AdjustmentState,
}

impl CurrentImage {
    /// 8-bit sRGB preview bytes (RGB, row-major) — display only. Produced
    /// off the UI thread; the UI must never re-derive them.
    pub fn preview_bytes(&self) -> (&[u8], [usize; 2]) {
        match &self.content {
            LoadedContent::Raw {
                preview_rgb,
                preview_size,
                ..
            } => (preview_rgb, *preview_size),
            LoadedContent::Display(image) => {
                (&image.rgb8, [image.width as usize, image.height as usize])
            }
        }
    }
}

pub struct AppState {
    worker: Option<WorkerHandle>,
    /// Worker-start failure, surfaced once by the UI.
    startup_error: Option<String>,
    /// Id of the most recent request sent; stale responses carry older ids.
    generation: u64,
    /// Bumped whenever `current` is replaced; the UI compares this with the
    /// generation of its last texture upload to avoid redundant uploads.
    content_generation: u64,
    status: LoadStatus,
    current: Option<CurrentImage>,
    last_request: Option<(PathBuf, AdjustmentState)>,
}

impl AppState {
    pub fn new() -> Self {
        match WorkerHandle::spawn() {
            Ok(worker) => Self {
                worker: Some(worker),
                startup_error: None,
                generation: 0,
                content_generation: 0,
                status: LoadStatus::Idle,
                current: None,
                last_request: None,
            },
            Err(error) => Self {
                worker: None,
                startup_error: Some(format!("failed to start the decode worker: {error}")),
                generation: 0,
                content_generation: 0,
                status: LoadStatus::Idle,
                current: None,
                last_request: None,
            },
        }
    }

    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    pub fn status(&self) -> &LoadStatus {
        &self.status
    }

    pub fn current(&self) -> Option<&CurrentImage> {
        self.current.as_ref()
    }

    pub fn content_generation(&self) -> u64 {
        self.content_generation
    }

    /// Requests a file to be opened on the worker thread (latest wins).
    pub fn open_file(&mut self, path: PathBuf) {
        self.open_file_with_adjustments(path, AdjustmentState::default());
    }

    pub fn request_matches(&self, path: &Path, adjustments: &AdjustmentState) -> bool {
        self.last_request
            .as_ref()
            .is_some_and(|(requested_path, requested)| {
                requested_path == path
                    && requested == adjustments
                    && self
                        .current
                        .as_ref()
                        .is_none_or(|current| current.edit_state == *adjustments)
            })
    }

    /// Queues the selected edit's immutable adjustment snapshot with its
    /// decode request. Pixel processing controls can consume it later; the
    /// current render remains unchanged until such controls are added.
    pub fn open_file_with_adjustments(&mut self, path: PathBuf, adjustments: AdjustmentState) {
        self.generation = self.generation.wrapping_add(1);
        self.current = None;
        self.content_generation = self.content_generation.wrapping_add(1);
        self.last_request = Some((path.clone(), adjustments.clone()));

        let Some(worker) = self.worker.as_ref() else {
            self.status = LoadStatus::Failed {
                path,
                message: "the decode worker is not running".to_string(),
            };
            return;
        };

        let generation = self.generation;
        self.status = LoadStatus::Loading { path: path.clone() };
        if let Err(message) = worker.send_request(WorkerRequest::OpenFile {
            generation,
            path: path.clone(),
            adjustment_state: adjustments,
        }) {
            self.status = LoadStatus::Failed { path, message };
        }
    }

    /// Drains worker responses without blocking. Returns true when new image
    /// content arrived and the UI should refresh its texture.
    pub fn poll_worker(&mut self) -> bool {
        let Some(worker) = self.worker.as_ref() else {
            return false;
        };

        let mut new_content = false;
        for response in worker.drain_responses() {
            match response {
                WorkerResponse::Loaded {
                    generation,
                    decode_time,
                    adjustment_state,
                    content,
                } if generation == self.generation => {
                    self.current = Some(CurrentImage {
                        content: *content,
                        decode_time,
                        edit_state: adjustment_state,
                    });
                    self.content_generation += 1;
                    self.status = LoadStatus::Idle;
                    new_content = true;
                }
                WorkerResponse::Failed {
                    generation,
                    path,
                    message,
                } if generation == self.generation => {
                    self.status = LoadStatus::Failed { path, message };
                }
                _ => {
                    // Stale response from a superseded request: ignore.
                }
            }
        }
        new_content
    }

    pub fn shutdown(&mut self) {
        if let Some(worker) = self.worker.as_mut() {
            worker.shutdown();
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn opening_a_new_path_clears_the_previous_image_immediately() {
        let path = std::env::temp_dir().join(format!("lowlab-state-{}.png", std::process::id()));
        let _ = fs::remove_file(&path);
        image::RgbImage::from_pixel(1, 1, image::Rgb([10u8, 20, 30]))
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap_or_else(|error| panic!("test setup failed: {error}"));

        let mut state = AppState::new();
        state.open_file(path.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.current().is_none() && Instant::now() < deadline {
            state.poll_worker();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            state.current().is_some(),
            "worker did not load the test image"
        );

        let adjustments = AdjustmentState { exposure_ev: 1.25 };
        state.open_file_with_adjustments(path.clone(), adjustments.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while state
            .current()
            .is_none_or(|current| current.edit_state != adjustments)
            && Instant::now() < deadline
        {
            state.poll_worker();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(state.current().unwrap().edit_state, adjustments);

        let previous_content_generation = state.content_generation();
        state.open_file(path.with_file_name("missing-lowlab-image.png"));
        assert!(state.current().is_none());
        assert!(state.content_generation() > previous_content_generation);

        let _ = fs::remove_file(path);
    }
}
