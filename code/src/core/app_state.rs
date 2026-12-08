//! Application state: orchestration between the UI and the decode/render worker.
//!
//! The UI sends commands (`open_file`, `render_adjustments`), the worker does
//! the heavy work, and this module reconciles responses — never blocking,
//! never holding image buffers behind locks.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::core::lens_db::LensDatabase;
use crate::core::loader::LoadedContent;
use crate::core::sidecar::{AdjustmentState, TechnicalState};
use crate::core::worker::{
    MaskOverlayData, PresetThumbJob, RenderMode, WorkerHandle, WorkerRequest, WorkerResponse,
};
use crate::pipeline::Histogram;

/// Result of a Step 2 White Balance Pipette sample computed on the worker
/// thread directly from the post-Step-1 camera-linear buffer.
#[derive(Debug, Clone)]
pub struct WbSample {
    pub path: PathBuf,
    pub multipliers: [f32; 3],
    pub sampled_rgb: [f32; 3],
}

/// One rendered Step 3 Preset gallery thumbnail delivered off the UI thread.
#[derive(Debug, Clone)]
pub struct PresetThumbReady {
    pub path: PathBuf,
    pub preset_id: Option<String>,
    pub preview_rgb: Vec<u8>,
    pub preview_size: [usize; 2],
}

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

/// Distinguishes a newly opened image (viewport should re-fit) from an
/// in-place preview refresh (viewport zoom/pan stays locked unless output
/// dimensions changed, e.g. applying a crop or 90° turn).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    None,
    NewImage,
    PreviewUpdated { size_changed: bool },
}

/// Everything the UI needs to display the most recently loaded image.
pub struct CurrentImage {
    pub content: LoadedContent,
    pub decode_time: Duration,
    /// Elapsed time of the most recent adjustment render (if any).
    pub render_time: Option<Duration>,
    /// Edit snapshot that produced the current preview bytes.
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

    pub fn path(&self) -> &Path {
        match &self.content {
            LoadedContent::Raw { path, .. } => path,
            LoadedContent::Display(image) => &image.path,
        }
    }

    pub fn histogram(&self) -> &Histogram {
        match &self.content {
            LoadedContent::Raw { histogram, .. } => histogram,
            LoadedContent::Display(image) => &image.histogram,
        }
    }

    pub fn pre_crop_size(&self) -> Option<[usize; 2]> {
        match &self.content {
            LoadedContent::Raw { pre_crop_size, .. } => Some(*pre_crop_size),
            LoadedContent::Display(_) => None,
        }
    }

    pub fn applied_lens_label(&self) -> Option<&str> {
        match &self.content {
            LoadedContent::Raw {
                applied_lens_label, ..
            } => applied_lens_label.as_deref(),
            LoadedContent::Display(_) => None,
        }
    }
}

pub struct AppState {
    worker: Option<WorkerHandle>,
    /// Worker-start failure, surfaced once by the UI.
    startup_error: Option<String>,
    /// Read-only Lensfun XML profile database loaded off the UI thread.
    lens_db: Option<Arc<LensDatabase>>,
    /// Id of the most recent request sent; stale responses carry older ids.
    generation: u64,
    /// Separate generation counter for WB pipette sampling requests.
    wb_sample_generation: u64,
    /// Latest completed WB pipette sample waiting to be consumed by `ui::app`.
    pending_wb_sample: Option<WbSample>,
    /// Generation counter for Step 3 Preset preview gallery thumbnails.
    preset_thumb_generation: u64,
    /// Number of preset thumbnails still expected for `preset_thumb_generation`.
    preset_thumbs_remaining: usize,
    /// Completed preset gallery thumbnails waiting to be uploaded to egui textures.
    pending_preset_thumbs: Vec<PresetThumbReady>,
    /// Bumped whenever `current` or its preview bytes change; the UI compares
    /// this with its last texture upload to avoid redundant uploads.
    content_generation: u64,
    /// Latest worker-evaluated Step 4 mask overlay alpha map (when requested).
    mask_overlay: Option<MaskOverlayData>,
    /// Bumped whenever `mask_overlay` changes so the UI uploads its overlay
    /// texture only when content changes.
    mask_overlay_generation: u64,
    status: LoadStatus,
    /// True while a `RenderAdjustments` request is in flight.
    rendering: bool,
    current: Option<CurrentImage>,
    last_request: Option<(PathBuf, AdjustmentState, RenderMode)>,
}

impl AppState {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new() -> Self {
        Self::with_lensfun_dir(None)
    }

    pub fn with_lensfun_dir(extra_dir: Option<PathBuf>) -> Self {
        match WorkerHandle::spawn_with_lensfun_dir(extra_dir) {
            Ok(worker) => Self {
                worker: Some(worker),
                startup_error: None,
                lens_db: None,
                generation: 0,
                wb_sample_generation: 0,
                pending_wb_sample: None,
                preset_thumb_generation: 0,
                preset_thumbs_remaining: 0,
                pending_preset_thumbs: Vec::new(),
                content_generation: 0,
                mask_overlay: None,
                mask_overlay_generation: 0,
                status: LoadStatus::Idle,
                rendering: false,
                current: None,
                last_request: None,
            },
            Err(error) => Self {
                worker: None,
                startup_error: Some(format!("failed to start the decode worker: {error}")),
                lens_db: None,
                generation: 0,
                wb_sample_generation: 0,
                pending_wb_sample: None,
                preset_thumb_generation: 0,
                preset_thumbs_remaining: 0,
                pending_preset_thumbs: Vec::new(),
                content_generation: 0,
                mask_overlay: None,
                mask_overlay_generation: 0,
                status: LoadStatus::Idle,
                rendering: false,
                current: None,
                last_request: None,
            },
        }
    }

    pub fn lens_db(&self) -> Option<&Arc<LensDatabase>> {
        self.lens_db.as_ref()
    }

    /// Asks the decode worker to reload the Lensfun XML database with an
    /// updated optional extra directory (off the UI thread).
    pub fn reload_lens_db(&mut self, extra_dir: Option<PathBuf>) {
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::ReloadLensDb { extra_dir });
        }
    }

    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    pub fn status(&self) -> &LoadStatus {
        &self.status
    }

    pub fn is_rendering(&self) -> bool {
        self.rendering
    }

    pub fn current(&self) -> Option<&CurrentImage> {
        self.current.as_ref()
    }

    pub fn content_generation(&self) -> u64 {
        self.content_generation
    }

    pub fn mask_overlay(&self) -> Option<&MaskOverlayData> {
        self.mask_overlay.as_ref()
    }

    pub fn mask_overlay_generation(&self) -> u64 {
        self.mask_overlay_generation
    }

    /// Drops any retained mask overlay buffer immediately (e.g., when leaving Step 4).
    pub fn clear_mask_overlay(&mut self) {
        if self.mask_overlay.take().is_some() {
            self.mask_overlay_generation = self.mask_overlay_generation.wrapping_add(1);
        }
    }

    pub fn requested_path(&self) -> Option<&Path> {
        self.last_request.as_ref().map(|(path, _, _)| path.as_path())
    }

    /// Requests a file to be opened on the worker thread (latest wins).
    pub fn open_file(&mut self, path: PathBuf) {
        self.open_file_with_adjustments(path, AdjustmentState::default());
    }

    pub fn request_matches(&self, path: &Path, adjustments: &AdjustmentState) -> bool {
        self.last_request
            .as_ref()
            .is_some_and(|(requested_path, requested, mode)| {
                requested_path == path
                    && requested == adjustments
                    && *mode == RenderMode::Final
                    && self
                        .current
                        .as_ref()
                        .is_none_or(|current| current.edit_state == *adjustments)
            })
    }

    /// Opens a file with an initial adjustment snapshot. Clears `current`
    /// immediately so the previous file does not linger while decoding.
    pub fn open_file_with_adjustments(&mut self, path: PathBuf, adjustments: AdjustmentState) {
        self.generation = self.generation.wrapping_add(1);
        self.current = None;
        self.content_generation = self.content_generation.wrapping_add(1);
        self.clear_mask_overlay();
        self.last_request = Some((path.clone(), adjustments.clone(), RenderMode::Final));
        self.rendering = false;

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

    /// Dispatches a latest-wins preview re-render for the active RAW without
    /// re-decoding from disk or clearing the visible preview texture.
    pub fn render_adjustments(&mut self, path: PathBuf, adjustments: AdjustmentState) {
        self.render_adjustments_with_mode(path, adjustments, RenderMode::Final);
    }

    /// Dispatches a latest-wins preview re-render with an explicit [`RenderMode`]
    /// (`Final` or `CropPreview`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn render_adjustments_with_mode(
        &mut self,
        path: PathBuf,
        adjustments: AdjustmentState,
        mode: RenderMode,
    ) {
        self.render_adjustments_with_overlay(path, adjustments, mode, None);
    }

    /// Dispatches a latest-wins preview re-render with an explicit [`RenderMode`]
    /// and optional Step 4 mask ID whose 8-bit overlay alpha map should be
    /// returned alongside the rendered preview.
    pub fn render_adjustments_with_overlay(
        &mut self,
        path: PathBuf,
        adjustments: AdjustmentState,
        mode: RenderMode,
        overlay_mask_id: Option<Uuid>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        self.last_request = Some((path.clone(), adjustments.clone(), mode));

        let Some(worker) = self.worker.as_ref() else {
            self.status = LoadStatus::Failed {
                path,
                message: "the decode worker is not running".to_string(),
            };
            self.rendering = false;
            return;
        };

        let generation = self.generation;
        self.rendering = true;
        if let Err(message) = worker.send_request(WorkerRequest::RenderAdjustments {
            generation,
            path: path.clone(),
            adjustment_state: adjustments,
            mode,
            overlay_mask_id,
        }) {
            self.status = LoadStatus::Failed { path, message };
            self.rendering = false;
        }
    }

    /// Requests a camera-linear 5×5 WB pipette sample from the worker's
    /// `post_step1` buffer at normalized viewport coordinates `(norm_x, norm_y)`.
    pub fn sample_white_balance(
        &mut self,
        path: PathBuf,
        norm_x: f32,
        norm_y: f32,
        technical: TechnicalState,
    ) {
        self.wb_sample_generation = self.wb_sample_generation.wrapping_add(1);
        let generation = self.wb_sample_generation;
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::SampleWhiteBalance {
                generation,
                path,
                norm_x,
                norm_y,
                technical,
            });
        }
    }

    /// Consumes the latest completed WB pipette sample, if any.
    pub fn take_wb_sample(&mut self) -> Option<WbSample> {
        self.pending_wb_sample.take()
    }

    /// Requests streaming `<=220 px` gallery thumbnails for the Step 3 Presets
    /// dialog from the worker's cached `post_step1` buffer.
    pub fn request_preset_thumbs(
        &mut self,
        path: PathBuf,
        base_adjustments: AdjustmentState,
        jobs: Vec<PresetThumbJob>,
    ) {
        self.preset_thumb_generation = self.preset_thumb_generation.wrapping_add(1);
        self.pending_preset_thumbs.clear();
        let count = jobs.len();
        self.preset_thumbs_remaining = count;
        if count == 0 {
            return;
        }
        let generation = self.preset_thumb_generation;
        if let Some(worker) = self.worker.as_ref() {
            if worker
                .send_request(WorkerRequest::RenderPresetThumbs {
                    generation,
                    path,
                    base_adjustments: Box::new(base_adjustments),
                    jobs,
                })
                .is_err()
            {
                self.preset_thumbs_remaining = 0;
            }
        } else {
            self.preset_thumbs_remaining = 0;
        }
    }

    /// Cancels any in-flight preset gallery thumbnail jobs and drops pending results.
    pub fn cancel_preset_thumbs(&mut self) {
        self.preset_thumb_generation = self.preset_thumb_generation.wrapping_add(1);
        self.preset_thumbs_remaining = 0;
        self.pending_preset_thumbs.clear();
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::CancelPresetThumbs);
        }
    }

    /// Drains completed preset gallery thumbnails ready for one-time texture upload.
    pub fn drain_preset_thumbs(&mut self) -> Vec<PresetThumbReady> {
        std::mem::take(&mut self.pending_preset_thumbs)
    }

    pub fn has_preset_thumbs_in_flight(&self) -> bool {
        self.preset_thumbs_remaining > 0
    }

    /// Drains worker responses without blocking.
    pub fn poll_worker(&mut self) -> PollOutcome {
        let Some(worker) = self.worker.as_ref() else {
            return PollOutcome::None;
        };

        let mut outcome = PollOutcome::None;
        for response in worker.drain_responses() {
            match response {
                WorkerResponse::LensDbReady(db) => {
                    self.lens_db = Some(db);
                }
                WorkerResponse::WhiteBalanceSampled {
                    generation,
                    path,
                    multipliers,
                    sampled_rgb,
                } if generation == self.wb_sample_generation => {
                    self.pending_wb_sample = Some(WbSample {
                        path,
                        multipliers,
                        sampled_rgb,
                    });
                }
                WorkerResponse::PresetThumbReady {
                    generation,
                    path,
                    preset_id,
                    preview_rgb,
                    preview_size,
                } if generation == self.preset_thumb_generation => {
                    self.preset_thumbs_remaining = self.preset_thumbs_remaining.saturating_sub(1);
                    self.pending_preset_thumbs.push(PresetThumbReady {
                        path,
                        preset_id,
                        preview_rgb,
                        preview_size,
                    });
                }
                WorkerResponse::Loaded {
                    generation,
                    decode_time,
                    adjustment_state,
                    content,
                } if generation == self.generation => {
                    self.current = Some(CurrentImage {
                        content: *content,
                        decode_time,
                        render_time: None,
                        edit_state: adjustment_state,
                    });
                    self.content_generation = self.content_generation.wrapping_add(1);
                    self.status = LoadStatus::Idle;
                    self.rendering = false;
                    outcome = PollOutcome::NewImage;
                }
                WorkerResponse::Rendered {
                    generation,
                    path,
                    render_time,
                    adjustment_state,
                    preview_rgb,
                    preview_size,
                    applied_lens_label,
                    histogram,
                    mask_overlay,
                } if generation == self.generation => {
                    if let Some(current) = self.current.as_mut() {
                        if let LoadedContent::Raw {
                            path: current_path,
                            preview_rgb: current_rgb,
                            preview_size: current_size,
                            applied_lens_label: current_lens_label,
                            histogram: current_histogram,
                            ..
                        } = &mut current.content
                        {
                            if *current_path == path {
                                let size_changed = *current_size != preview_size;
                                *current_rgb = preview_rgb;
                                *current_size = preview_size;
                                *current_lens_label = applied_lens_label;
                                *current_histogram = *histogram;
                                current.render_time = Some(render_time);
                                current.edit_state = adjustment_state;
                                self.content_generation = self.content_generation.wrapping_add(1);
                                if self.mask_overlay != mask_overlay {
                                    self.mask_overlay = mask_overlay;
                                    self.mask_overlay_generation =
                                        self.mask_overlay_generation.wrapping_add(1);
                                }
                                outcome = PollOutcome::PreviewUpdated { size_changed };
                            }
                        }
                    }
                    self.status = LoadStatus::Idle;
                    self.rendering = false;
                }
                WorkerResponse::Failed {
                    generation,
                    path,
                    message,
                } if generation == self.generation => {
                    self.status = LoadStatus::Failed { path, message };
                    self.rendering = false;
                }
                _ => {
                    // Stale response from a superseded request: ignore.
                }
            }
        }
        outcome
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
    use crate::core::sidecar::NormalizationState;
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
        let mut saw_new_image = false;
        while state.current().is_none() && Instant::now() < deadline {
            if state.poll_worker() == PollOutcome::NewImage {
                saw_new_image = true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_new_image, "expected PollOutcome::NewImage");
        assert!(
            state.current().is_some(),
            "worker did not load the test image"
        );

        let adjustments = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 1.25,
                ..NormalizationState::default()
            },
            ..AdjustmentState::default()
        };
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

    #[test]
    fn render_adjustments_preserves_current_image_while_in_flight() {
        let path = std::env::temp_dir().join(format!(
            "lowlab-state-render-{}.png",
            std::process::id()
        ));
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
        assert!(state.current().is_some());

        let adjustments = AdjustmentState {
            normalization: NormalizationState {
                contrast: 30.0,
                ..NormalizationState::default()
            },
            ..AdjustmentState::default()
        };
        state.render_adjustments(path.clone(), adjustments);
        // Must NOT flash blank by clearing current image.
        assert!(state.current().is_some());
        assert!(state.is_rendering());

        let _ = fs::remove_file(path);
    }
}
