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
use crate::core::sidecar::{AdjustmentState, NormalizationState, TechnicalState};
use crate::core::thumb_worker::ThumbImage;
use crate::core::worker::{
    MaskOverlayData, PresetThumbJob, RenderMode, WbSampleSource, WorkerHandle, WorkerRequest,
    WorkerResponse,
};
use crate::pipeline::{AutoToneResult, Histogram};

/// Result of a Step 2 White Balance Pipette or Auto WB sample computed on the
/// worker thread directly from the post-Step-1 camera-linear buffer.
#[derive(Debug, Clone)]
pub struct WbSample {
    pub path: PathBuf,
    pub multipliers: [f32; 3],
    pub sampled_rgb: [f32; 3],
    pub source: WbSampleSource,
}

/// Result of a Step 2 Auto Exposure & Tone analysis computed on the worker
/// thread directly from `post_step1`.
#[derive(Debug, Clone)]
pub struct AutoToneSample {
    pub path: PathBuf,
    pub result: AutoToneResult,
}

/// Result of a combined Step 2 Auto WB + Exposure & Tone pass computed
/// sequentially on the worker thread.
#[derive(Debug, Clone)]
pub struct AutoWbAndToneSample {
    pub path: PathBuf,
    pub wb_multipliers: Option<[f32; 3]>,
    pub tone: AutoToneResult,
}

/// Result of a Step 1 Film Negative base pipette sample computed on the worker
/// thread from the pre-inversion camera-linear buffer.
#[derive(Debug, Clone)]
pub struct NegativeBaseSample {
    pub path: PathBuf,
    pub film_base_rgb: [f32; 3],
}

/// Result of a Step 1 Film Negative Auto-Analyze pass computed on the worker.
#[derive(Debug, Clone)]
pub struct NegativeAutoAnalysis {
    pub path: PathBuf,
    pub film_base_rgb: [f32; 3],
    pub d_min: f32,
    pub d_max: f32,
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
    /// Generation id of the most recent `open_file_with_adjustments` request.
    /// Allows `Loaded` to populate `current` even if a same-path
    /// `RenderAdjustments` (e.g. sidecar edits arriving mid-decode) bumped
    /// `generation` while the worker was already decoding.
    open_generation: u64,
    /// True after `open_file_with_adjustments` until the newest generation
    /// delivers the first visible frame (or fails), so the viewport re-fits on
    /// first display even when `Loaded` was followed by `Rendered`.
    pending_first_frame: bool,
    /// Separate generation counter for WB pipette sampling requests.
    wb_sample_generation: u64,
    /// Latest completed WB pipette sample waiting to be consumed by `ui::app`.
    pending_wb_sample: Option<WbSample>,
    /// Separate generation counter for Step 2 Auto Exposure & Tone requests.
    auto_tone_generation: u64,
    /// Latest completed Auto Exposure & Tone result waiting to be consumed by `ui::app`.
    pending_auto_tone: Option<AutoToneSample>,
    /// Separate generation counter for combined Step 2 Auto WB & Tone requests.
    auto_wb_and_tone_generation: u64,
    /// Latest completed combined Auto WB & Tone result waiting to be consumed by `ui::app`.
    pending_auto_wb_and_tone: Option<AutoWbAndToneSample>,
    /// Separate generation counter for Step 1 Film Negative base pipette samples.
    negative_sample_generation: u64,
    pending_negative_sample: Option<NegativeBaseSample>,
    /// Separate generation counter for Step 1 Film Negative Auto-Analyze requests.
    negative_analyze_generation: u64,
    pending_negative_analysis: Option<NegativeAutoAnalysis>,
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
    /// Latest zero-decode Library thumbnail (`<= 256 px`) captured from a
    /// non-neutral `RenderMode::Final` RAW preview on the decode worker.
    latest_rendered_thumb: Option<(PathBuf, AdjustmentState, ThumbImage)>,
}

impl AppState {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new() -> Self {
        Self::with_lensfun_dir(None)
    }

    pub fn with_lensfun_dir(extra_dir: Option<PathBuf>) -> Self {
        Self::with_config(extra_dir, crate::pipeline::PREVIEW_MAX_LONG_EDGE)
    }

    pub fn with_config(extra_dir: Option<PathBuf>, preview_max_long_edge: usize) -> Self {
        match WorkerHandle::spawn_with_config(extra_dir, preview_max_long_edge) {
            Ok(worker) => Self {
                worker: Some(worker),
                startup_error: None,
                lens_db: None,
                generation: 0,
                open_generation: 0,
                pending_first_frame: false,
                wb_sample_generation: 0,
                pending_wb_sample: None,
                auto_tone_generation: 0,
                pending_auto_tone: None,
                auto_wb_and_tone_generation: 0,
                pending_auto_wb_and_tone: None,
                negative_sample_generation: 0,
                pending_negative_sample: None,
                negative_analyze_generation: 0,
                pending_negative_analysis: None,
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
                latest_rendered_thumb: None,
            },
            Err(error) => Self {
                worker: None,
                startup_error: Some(format!("failed to start the decode worker: {error}")),
                lens_db: None,
                generation: 0,
                open_generation: 0,
                pending_first_frame: false,
                wb_sample_generation: 0,
                pending_wb_sample: None,
                auto_tone_generation: 0,
                pending_auto_tone: None,
                auto_wb_and_tone_generation: 0,
                pending_auto_wb_and_tone: None,
                negative_sample_generation: 0,
                pending_negative_sample: None,
                negative_analyze_generation: 0,
                pending_negative_analysis: None,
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
                latest_rendered_thumb: None,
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

    /// Updates the Develop preview downscale cap on the decode worker.
    pub fn set_preview_max_long_edge(&mut self, max_edge: usize) {
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::SetPreviewMaxLongEdge(max_edge));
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

    pub fn is_busy(&self) -> bool {
        self.rendering || matches!(self.status, LoadStatus::Loading { .. })
    }

    /// Consumes the latest zero-decode Library thumbnail captured from a
    /// `RenderMode::Final` RAW preview on the decode worker.
    pub fn take_rendered_thumb(&mut self) -> Option<(PathBuf, AdjustmentState, ThumbImage)> {
        self.latest_rendered_thumb.take()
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
        self.open_generation = self.generation;
        self.pending_first_frame = true;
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

    /// Requests an off-UI-thread Auto WB pass computed from `post_step1`.
    pub fn request_auto_white_balance(&mut self, path: PathBuf, technical: TechnicalState) {
        self.wb_sample_generation = self.wb_sample_generation.wrapping_add(1);
        let generation = self.wb_sample_generation;
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::AutoWhiteBalance {
                generation,
                path,
                technical,
            });
        }
    }

    /// Consumes the latest completed WB pipette or Auto WB sample, if any.
    pub fn take_wb_sample(&mut self) -> Option<WbSample> {
        self.pending_wb_sample.take()
    }

    /// Requests an off-UI-thread Step 2 Auto Exposure & Tone pass from `post_step1`.
    pub fn request_auto_exposure_tone(
        &mut self,
        path: PathBuf,
        technical: TechnicalState,
        normalization: NormalizationState,
    ) {
        self.auto_tone_generation = self.auto_tone_generation.wrapping_add(1);
        let generation = self.auto_tone_generation;
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::AutoExposureTone {
                generation,
                path,
                technical,
                normalization,
            });
        }
    }

    /// Consumes the latest completed Auto Exposure & Tone result, if any.
    pub fn take_auto_tone(&mut self) -> Option<AutoToneSample> {
        self.pending_auto_tone.take()
    }

    /// Requests a sequential off-UI-thread Step 2 Auto WB + Exposure & Tone pass.
    pub fn request_auto_wb_and_tone(
        &mut self,
        path: PathBuf,
        technical: TechnicalState,
        normalization: NormalizationState,
    ) {
        self.auto_wb_and_tone_generation = self.auto_wb_and_tone_generation.wrapping_add(1);
        let generation = self.auto_wb_and_tone_generation;
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::AutoWbAndTone {
                generation,
                path,
                technical,
                normalization,
            });
        }
    }

    /// Consumes the latest completed combined Auto WB & Tone result, if any.
    pub fn take_auto_wb_and_tone(&mut self) -> Option<AutoWbAndToneSample> {
        self.pending_auto_wb_and_tone.take()
    }

    /// Requests a pre-inversion 5×5 Film Negative base pipette sample.
    pub fn sample_negative_base(
        &mut self,
        path: PathBuf,
        norm_x: f32,
        norm_y: f32,
        technical: TechnicalState,
        mode: RenderMode,
    ) {
        self.negative_sample_generation = self.negative_sample_generation.wrapping_add(1);
        let generation = self.negative_sample_generation;
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::SampleNegativeBase {
                generation,
                path,
                norm_x,
                norm_y,
                technical,
                mode,
            });
        }
    }

    /// Consumes the latest completed Film Negative base pipette sample, if any.
    pub fn take_negative_base_sample(&mut self) -> Option<NegativeBaseSample> {
        self.pending_negative_sample.take()
    }

    /// Requests an off-UI-thread Auto-Analyze pass for Film Negative inversion.
    pub fn analyze_negative(
        &mut self,
        path: PathBuf,
        technical: TechnicalState,
        mode: RenderMode,
    ) {
        self.negative_analyze_generation = self.negative_analyze_generation.wrapping_add(1);
        let generation = self.negative_analyze_generation;
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.send_request(WorkerRequest::AnalyzeNegative {
                generation,
                path,
                technical,
                mode,
            });
        }
    }

    /// Consumes the latest completed Film Negative Auto-Analyze result, if any.
    pub fn take_negative_analysis(&mut self) -> Option<NegativeAutoAnalysis> {
        self.pending_negative_analysis.take()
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
        let Some(responses) = self.worker.as_ref().map(WorkerHandle::drain_responses) else {
            return PollOutcome::None;
        };

        let mut outcome = PollOutcome::None;
        for response in responses {
            self.handle_worker_response(response, &mut outcome);
        }
        outcome
    }

    fn handle_worker_response(&mut self, response: WorkerResponse, outcome: &mut PollOutcome) {
        match response {
            WorkerResponse::LensDbReady(db) => {
                self.lens_db = Some(db);
            }
            WorkerResponse::WhiteBalanceSampled {
                generation,
                path,
                multipliers,
                sampled_rgb,
                source,
            } if generation == self.wb_sample_generation => {
                self.pending_wb_sample = Some(WbSample {
                    path,
                    multipliers,
                    sampled_rgb,
                    source,
                });
            }
            WorkerResponse::AutoExposureToneComputed {
                generation,
                path,
                result,
            } if generation == self.auto_tone_generation => {
                self.pending_auto_tone = Some(AutoToneSample { path, result });
            }
            WorkerResponse::AutoWbAndToneComputed {
                generation,
                path,
                wb_multipliers,
                tone,
            } if generation == self.auto_wb_and_tone_generation => {
                self.pending_auto_wb_and_tone = Some(AutoWbAndToneSample {
                    path,
                    wb_multipliers,
                    tone,
                });
            }
            WorkerResponse::NegativeBaseSampled {
                generation,
                path,
                film_base_rgb,
            } if generation == self.negative_sample_generation => {
                self.pending_negative_sample = Some(NegativeBaseSample {
                    path,
                    film_base_rgb,
                });
            }
            WorkerResponse::NegativeAnalyzed {
                generation,
                path,
                film_base_rgb,
                d_min,
                d_max,
            } if generation == self.negative_analyze_generation => {
                self.pending_negative_analysis = Some(NegativeAutoAnalysis {
                    path,
                    film_base_rgb,
                    d_min,
                    d_max,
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
                mask_overlay,
                rendered_thumb,
            } if generation == self.generation => {
                if let Some(thumb) = rendered_thumb {
                    let loaded_path = match content.as_ref() {
                        LoadedContent::Raw { path, .. } => path.clone(),
                        LoadedContent::Display(image) => image.path.clone(),
                    };
                    self.latest_rendered_thumb =
                        Some((loaded_path, adjustment_state.clone(), thumb));
                }
                self.current = Some(CurrentImage {
                    content: *content,
                    decode_time,
                    render_time: None,
                    edit_state: adjustment_state,
                });
                self.content_generation = self.content_generation.wrapping_add(1);
                if self.mask_overlay != mask_overlay {
                    self.mask_overlay = mask_overlay;
                    self.mask_overlay_generation = self.mask_overlay_generation.wrapping_add(1);
                }
                self.status = LoadStatus::Idle;
                self.rendering = false;
                self.pending_first_frame = false;
                *outcome = PollOutcome::NewImage;
            }
            WorkerResponse::Loaded {
                generation,
                decode_time,
                adjustment_state,
                content,
                ..
            } if generation == self.open_generation && self.current.is_none() => {
                // `OpenFile` finished after a same-path `RenderAdjustments`
                // (e.g. sidecar edits arriving mid-decode) bumped `generation`.
                // Retain `current` so the imminent `Rendered` response has
                // metadata/target state to update, without flashing the
                // unedited frame or clearing `LoadStatus::Loading`.
                self.current = Some(CurrentImage {
                    content: *content,
                    decode_time,
                    render_time: None,
                    edit_state: adjustment_state,
                });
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
                rendered_thumb,
            } if generation == self.generation => {
                let mut updated = false;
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
                            current.edit_state = adjustment_state.clone();
                            self.content_generation = self.content_generation.wrapping_add(1);
                            if self.mask_overlay != mask_overlay {
                                self.mask_overlay = mask_overlay;
                                self.mask_overlay_generation =
                                    self.mask_overlay_generation.wrapping_add(1);
                            }
                            if let Some(thumb) = rendered_thumb {
                                self.latest_rendered_thumb =
                                    Some((path.clone(), adjustment_state.clone(), thumb));
                            }
                            if self.pending_first_frame {
                                self.pending_first_frame = false;
                                *outcome = PollOutcome::NewImage;
                            } else if *outcome != PollOutcome::NewImage {
                                *outcome = PollOutcome::PreviewUpdated { size_changed };
                            }
                            updated = true;
                        }
                    }
                }
                if !updated && self.current.is_none() {
                    // Defensive self-healing fallback: never transition to
                    // `Idle` with `current == None` if a `Rendered` ever arrives
                    // without a preceding `Loaded`.
                    self.open_file_with_adjustments(path, adjustment_state);
                    return;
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
                self.pending_first_frame = false;
            }
            _ => {
                // Stale response from a superseded request: ignore.
            }
        }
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

    fn dummy_loaded_raw(path: PathBuf, rgb: Vec<u8>) -> Box<LoadedContent> {
        use crate::core::loader::{ImageMetadata, RawMetadata};
        use crate::pipeline::ColorMatrix;

        Box::new(LoadedContent::Raw {
            path,
            metadata: RawMetadata {
                image: ImageMetadata::default(),
                sensor_width: 4,
                sensor_height: 4,
                camera_wb: [1.0, 1.0, 1.0],
                camera_to_srgb: ColorMatrix::IDENTITY,
                iso_speed: 100,
                shutter: 0.01,
                aperture: 2.8,
                focal_len: 50.0,
                focal_len_35mm_equiv: None,
                focus_distance: None,
                is_hdr_float: false,
                sensor_clip: [1.0, 1.0, 1.0],
                gps: None,
            },
            preview_rgb: rgb,
            preview_size: [2, 2],
            pre_crop_size: [2, 2],
            applied_lens_label: None,
            histogram: Histogram::default(),
        })
    }

    #[test]
    fn loaded_response_for_superseded_open_populates_current_for_followup_render() {
        let mut state = AppState {
            worker: None,
            startup_error: None,
            lens_db: None,
            generation: 0,
            open_generation: 0,
            pending_first_frame: false,
            wb_sample_generation: 0,
            pending_wb_sample: None,
            auto_tone_generation: 0,
            pending_auto_tone: None,
            auto_wb_and_tone_generation: 0,
            pending_auto_wb_and_tone: None,
            negative_sample_generation: 0,
            pending_negative_sample: None,
            negative_analyze_generation: 0,
            pending_negative_analysis: None,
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
            latest_rendered_thumb: None,
        };
        let path = PathBuf::from("/photos/edited.NEF");
        let edited = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 1.5,
                ..NormalizationState::default()
            },
            ..AdjustmentState::default()
        };

        // Simulate OpenFile(gen=1) followed immediately by sidecar-driven
        // RenderAdjustments(gen=2) while OpenFile is still decoding on the worker.
        state.generation = 1;
        state.open_generation = 1;
        state.pending_first_frame = true;
        state.status = LoadStatus::Loading { path: path.clone() };
        state.last_request = Some((path.clone(), AdjustmentState::default(), RenderMode::Final));

        state.generation = 2;
        state.rendering = true;
        state.last_request = Some((path.clone(), edited.clone(), RenderMode::Final));

        let content_gen_before = state.content_generation();
        let mut outcome = PollOutcome::None;

        // 1. OpenFile finishes -> Loaded(gen=1) arrives.
        state.handle_worker_response(
            WorkerResponse::Loaded {
                generation: 1,
                decode_time: Duration::from_millis(400),
                adjustment_state: AdjustmentState::default(),
                content: dummy_loaded_raw(path.clone(), vec![10; 2 * 2 * 3]),
                mask_overlay: None,
                rendered_thumb: None,
            },
            &mut outcome,
        );
        // `current` is populated for the imminent Rendered response, but we
        // stay in Loading without flashing the unedited preview.
        assert!(state.current().is_some());
        assert!(matches!(state.status(), LoadStatus::Loading { .. }));
        assert_eq!(state.content_generation(), content_gen_before);
        assert_eq!(outcome, PollOutcome::None);

        // 2. RenderAdjustments finishes -> Rendered(gen=2) arrives.
        state.handle_worker_response(
            WorkerResponse::Rendered {
                generation: 2,
                path: path.clone(),
                render_time: Duration::from_millis(15),
                adjustment_state: edited.clone(),
                preview_rgb: vec![200; 2 * 2 * 3],
                preview_size: [2, 2],
                applied_lens_label: None,
                histogram: Box::new(Histogram::default()),
                mask_overlay: None,
                rendered_thumb: None,
            },
            &mut outcome,
        );
        assert_eq!(outcome, PollOutcome::NewImage);
        assert!(matches!(state.status(), LoadStatus::Idle));
        assert!(!state.is_rendering());
        assert!(state.content_generation() > content_gen_before);
        let current = state.current().expect("current image should be populated");
        assert_eq!(current.path(), path.as_path());
        assert_eq!(current.edit_state, edited);
        assert_eq!(current.preview_bytes().0, &[200u8; 12][..]);
    }

    #[test]
    fn stale_loaded_from_previous_file_is_ignored_after_switching_files() {
        let mut state = AppState {
            worker: None,
            startup_error: None,
            lens_db: None,
            generation: 0,
            open_generation: 0,
            pending_first_frame: false,
            wb_sample_generation: 0,
            pending_wb_sample: None,
            auto_tone_generation: 0,
            pending_auto_tone: None,
            auto_wb_and_tone_generation: 0,
            pending_auto_wb_and_tone: None,
            negative_sample_generation: 0,
            pending_negative_sample: None,
            negative_analyze_generation: 0,
            pending_negative_analysis: None,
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
            latest_rendered_thumb: None,
        };
        let path_a = PathBuf::from("/photos/a.NEF");
        let path_b = PathBuf::from("/photos/b.NEF");

        // Opened A (gen=1), sidecar rendered A (gen=2), then user opened B (gen=3).
        state.generation = 3;
        state.open_generation = 3;
        state.pending_first_frame = true;
        state.status = LoadStatus::Loading {
            path: path_b.clone(),
        };

        let mut outcome = PollOutcome::None;
        state.handle_worker_response(
            WorkerResponse::Loaded {
                generation: 1,
                decode_time: Duration::from_millis(300),
                adjustment_state: AdjustmentState::default(),
                content: dummy_loaded_raw(path_a, vec![10; 12]),
                mask_overlay: None,
                rendered_thumb: None,
            },
            &mut outcome,
        );
        assert!(state.current().is_none());
        assert_eq!(outcome, PollOutcome::None);
        assert!(matches!(
            state.status(),
            LoadStatus::Loading { path } if path == &path_b
        ));
    }
}
