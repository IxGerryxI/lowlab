//! Background decode & render worker.
//!
//! Concurrency model (AGENTS.md "Concurrency & State"):
//!
//! - All heavy work (file I/O, Lensfun XML loading, RAW decoding, linear
//!   downscaling, Step 1 spatial corrections, Steps 2–5 pipeline, sRGB
//!   encoding) runs on the worker thread; the egui update loop only sends
//!   requests and drains responses non-blockingly.
//! - Communication is message passing with ownership transfer — image
//!   buffers move through channels or stay privately owned by the worker,
//!   never behind locks.
//! - Decode once, render many: on `OpenFile`, the worker decodes the RAW once,
//!   downscales the camera-linear buffer to `<=2048 px` long edge, drops the
//!   larger half-size buffer, and keeps:
//!     1. `preview_base` (immutable camera-linear RGB)
//!     2. `post_lens` (optional cached post-Lensfun RGB when lens + dust/crop
//!        are active, so dust/straighten edits skip lens bicubic warp)
//!     3. `post_step1` (cached post-Step-1 camera-linear RGB keyed by
//!        `Step1CacheKey`, so Step 2–5 slider drags skip Step 1 completely)
//!     4. `post_step2` (cached post-Step-2 working-linear RGB keyed by
//!        `(Step1CacheKey, NormalizationState)`, reusing its `Vec<f32>` buffer
//!        in place so Step 3/5 drags and Preset switches skip Steps 1 & 2)
//!     5. `scratch` (reused `Vec<f32>` buffer across Steps 3–5 renders)
//! - Latest-wins: when requests pile up while the worker is busy, superseded
//!   requests are dropped (and same-path `RenderAdjustments` fold directly
//!   into a pending `OpenFile`) before work is spent on them.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::core::lens_db::LensDatabase;
use crate::core::loader::{self, LoadedContent, RawMetadata};
use crate::core::sidecar::{
    AdjustmentState, AppliedPreset, BlemishSpot, ColorGradingState, ColorProfile, EffectsState,
    LensCorrectionState, NegativeInversionState, NormalizationState, TechnicalState, WbRange,
};
use crate::core::thumb_worker::{self, ThumbImage};
use crate::pipeline::{self, AutoToneResult, ColorMatrix, Histogram, LinearRgbImage};

/// Compact 8-bit alpha map of the currently inspected Step 4 mask, evaluated
/// off the UI thread so the viewport can render a translucent ruby-lith overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaskOverlayData {
    pub mask_id: Uuid,
    pub size: [usize; 2],
    pub alpha: Vec<u8>,
}

/// One preset entry to render in the Step 3 Preset preview gallery.
/// `preset_id == None` represents the `"None (No Preset)"` neutral baseline.
#[derive(Clone, Debug, PartialEq)]
pub struct PresetThumbJob {
    pub preset_id: Option<String>,
    pub preset: Option<AppliedPreset>,
}

/// Controls whether Step 1 slices to the crop rectangle (`Final`) or renders
/// the full oriented + straightened canvas for 60 FPS interactive crop editing
/// (`CropPreview`). Never persisted in sidecars.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderMode {
    #[default]
    Final,
    CropPreview,
}

/// Origin of a worker-computed camera-linear WB multiplier estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WbSampleSource {
    Pipette,
    Auto,
}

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
        mode: RenderMode,
        overlay_mask_id: Option<Uuid>,
    },
    /// Samples a 5×5 camera-linear patch from `post_step1` for the WB Pipette.
    SampleWhiteBalance {
        generation: u64,
        path: PathBuf,
        norm_x: f32,
        norm_y: f32,
        technical: TechnicalState,
    },
    /// Estimates automatic camera-linear WB multipliers from `post_step1`.
    AutoWhiteBalance {
        generation: u64,
        path: PathBuf,
        technical: TechnicalState,
    },
    /// Estimates automatic Step 2 Exposure & Tone sliders (`exposure_ev`,
    /// `contrast`, `highlights`, `shadows`, `whites`, `blacks`) from `post_step1`.
    AutoExposureTone {
        generation: u64,
        path: PathBuf,
        technical: TechnicalState,
        normalization: NormalizationState,
    },
    /// Sequentially estimates camera-linear Auto WB and then Auto Exposure &
    /// Tone using the resulting WB (and extreme-IR Raw Sensor switch when
    /// applicable) in one atomic worker pass.
    AutoWbAndTone {
        generation: u64,
        path: PathBuf,
        technical: TechnicalState,
        normalization: NormalizationState,
    },
    /// Samples a 5×5 pre-inversion camera-linear patch for the Step 1 Film
    /// Negative base pipette.
    SampleNegativeBase {
        generation: u64,
        path: PathBuf,
        norm_x: f32,
        norm_y: f32,
        technical: TechnicalState,
        mode: RenderMode,
    },
    /// Estimates film base transmittance and optical density span (`d_min`,
    /// `d_max`) from the pre-inversion camera-linear buffer.
    AnalyzeNegative {
        generation: u64,
        path: PathBuf,
        technical: TechnicalState,
        mode: RenderMode,
    },
    /// Renders Step 3 Preset gallery thumbnails (`<=220 px`) from a shared
    /// post-Step-2 base, streaming one thumbnail per idle loop turn so urgent
    /// main-viewport renders preempt immediately.
    RenderPresetThumbs {
        generation: u64,
        path: PathBuf,
        base_adjustments: Box<AdjustmentState>,
        jobs: Vec<PresetThumbJob>,
    },
    /// Aborts any remaining preset gallery thumbnail jobs and drops the shared
    /// thumbnail base buffer immediately.
    CancelPresetThumbs,
    ReloadLensDb {
        extra_dir: Option<PathBuf>,
    },
    /// Updates the longest-edge pixel cap used when downscaling newly opened
    /// RAWs for the interactive Develop preview cache.
    SetPreviewMaxLongEdge(usize),
    Shutdown,
}

pub enum WorkerResponse {
    /// Emitted once on worker startup after loading Lensfun XML profiles off
    /// the UI thread.
    LensDbReady(Arc<LensDatabase>),
    Loaded {
        generation: u64,
        decode_time: Duration,
        adjustment_state: AdjustmentState,
        content: Box<LoadedContent>,
        mask_overlay: Option<MaskOverlayData>,
        /// Zero-decode downscaled Library thumbnail (`<= 256 px`) captured from
        /// the final sRGB preview whenever a non-neutral RAW is rendered in
        /// `RenderMode::Final`.
        rendered_thumb: Option<ThumbImage>,
    },
    Rendered {
        generation: u64,
        path: PathBuf,
        render_time: Duration,
        adjustment_state: AdjustmentState,
        preview_rgb: Vec<u8>,
        preview_size: [usize; 2],
        applied_lens_label: Option<String>,
        histogram: Box<Histogram>,
        mask_overlay: Option<MaskOverlayData>,
        /// Zero-decode downscaled Library thumbnail (`<= 256 px`) captured from
        /// the final sRGB preview whenever a non-neutral RAW is rendered in
        /// `RenderMode::Final`.
        rendered_thumb: Option<ThumbImage>,
    },
    WhiteBalanceSampled {
        generation: u64,
        path: PathBuf,
        multipliers: [f32; 3],
        sampled_rgb: [f32; 3],
        source: WbSampleSource,
    },
    AutoExposureToneComputed {
        generation: u64,
        path: PathBuf,
        result: AutoToneResult,
    },
    AutoWbAndToneComputed {
        generation: u64,
        path: PathBuf,
        wb_multipliers: Option<[f32; 3]>,
        tone: AutoToneResult,
    },
    NegativeBaseSampled {
        generation: u64,
        path: PathBuf,
        film_base_rgb: [f32; 3],
    },
    NegativeAnalyzed {
        generation: u64,
        path: PathBuf,
        film_base_rgb: [f32; 3],
        d_min: f32,
        d_max: f32,
    },
    PresetThumbReady {
        generation: u64,
        path: PathBuf,
        preset_id: Option<String>,
        preview_rgb: Vec<u8>,
        preview_size: [usize; 2],
    },
    Failed {
        generation: u64,
        path: PathBuf,
        message: String,
    },
}

/// Canonical cache key for Step 1a (Lens corrections). Ignores sub-toggles
/// when `enabled == false` so toggling disabled options never busts the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LensCacheKey {
    effective: LensCorrectionState,
}

impl LensCacheKey {
    fn from_state(lens: &LensCorrectionState) -> Self {
        if lens.is_active() {
            Self {
                effective: lens.clone(),
            }
        } else {
            Self {
                effective: LensCorrectionState::default(),
            }
        }
    }
}

/// Canonical cache key for Step 1d (Negative Inversion). Ignores sub-fields
/// when `enabled == false` so tweaking disabled fields never busts the cache.
#[derive(Clone, Debug, PartialEq)]
struct NegativeCacheKey {
    effective: NegativeInversionState,
}

impl NegativeCacheKey {
    fn from_state(negative: &NegativeInversionState) -> Self {
        if negative.is_active() {
            Self {
                effective: negative.clone(),
            }
        } else {
            Self {
                effective: NegativeInversionState::default(),
            }
        }
    }
}

/// Canonical cache key for the full Step 1 output (`post_step1`).
/// Ignores UI-only crop aspect-ratio lock preferences, ignores crop rectangle
/// bounds in `CropPreview` mode, and ignores disabled lens/negative sub-fields.
#[derive(Clone, Debug, PartialEq)]
struct Step1CacheKey {
    lens: LensCacheKey,
    spots: Vec<BlemishSpot>,
    crop_left: f32,
    crop_top: f32,
    crop_right: f32,
    crop_bottom: f32,
    angle_deg: f32,
    quarter_turns: u8,
    flip_horizontal: bool,
    flip_vertical: bool,
    negative: NegativeCacheKey,
    mode: RenderMode,
}

impl Step1CacheKey {
    fn from_technical(technical: &TechnicalState, mode: RenderMode) -> Self {
        let (crop_left, crop_top, crop_right, crop_bottom) = match mode {
            RenderMode::Final => (
                technical.crop.left,
                technical.crop.top,
                technical.crop.right,
                technical.crop.bottom,
            ),
            RenderMode::CropPreview => (0.0, 0.0, 1.0, 1.0),
        };
        Self {
            lens: LensCacheKey::from_state(&technical.lens),
            spots: technical.spots.clone(),
            crop_left,
            crop_top,
            crop_right,
            crop_bottom,
            angle_deg: technical.crop.angle_deg,
            quarter_turns: technical.crop.quarter_turns,
            flip_horizontal: technical.crop.flip_horizontal,
            flip_vertical: technical.crop.flip_vertical,
            negative: NegativeCacheKey::from_state(&technical.negative),
            mode,
        }
    }
}

struct PostLensCache {
    key: LensCacheKey,
    image: LinearRgbImage,
    applied_lens_label: Option<String>,
}

struct PostStep1Cache {
    key: Step1CacheKey,
    /// `None` when Step 1 is an effective no-op (Steps 2–5 read `preview_base`
    /// directly with zero extra memory or copy).
    image: Option<LinearRgbImage>,
    applied_lens_label: Option<String>,
}

/// Canonical cache key for the full Step 2 output (`post_step2`).
/// Ignores `normalization.monochrome` because Step 2 stays full linear RGB and
/// luminance collapse runs inside Step 3.
#[derive(Clone, Debug, PartialEq)]
struct Step2CacheKey {
    step1: Step1CacheKey,
    normalization: NormalizationState,
}

impl Step2CacheKey {
    fn from_states(step1: Step1CacheKey, normalization: &NormalizationState) -> Self {
        let mut effective = normalization.clone();
        effective.monochrome = false;
        Self {
            step1,
            normalization: effective,
        }
    }
}

struct PostStep2Cache {
    key: Step2CacheKey,
    image: LinearRgbImage,
}

/// Canonical cache key for the full Step 3 output (`post_step3`), allocated
/// lazily only when Step 4 masks or mask overlay inspection are active.
#[derive(Clone, Debug, PartialEq)]
struct Step3CacheKey {
    step2: Step2CacheKey,
    color: ColorGradingState,
    preset_color: Option<ColorGradingState>,
    effective_monochrome: bool,
}

struct PostStep3Cache {
    key: Step3CacheKey,
    image: LinearRgbImage,
}

/// Worker-private cache of the currently active RAW image.
struct CachedRaw {
    path: PathBuf,
    metadata: RawMetadata,
    /// Immutable downscaled camera-linear RGB (`<=2048 px` long edge).
    preview_base: LinearRgbImage,
    /// Optional post-Lensfun cache (kept only when Lens + Dust/Crop are both
    /// active so dust clicks and straighten drags skip lens bicubic warp).
    post_lens: Option<PostLensCache>,
    /// Post-Step-1 cache so Step 2–5 slider drags skip all spatial work.
    post_step1: Option<PostStep1Cache>,
    /// Post-Step-2 cache so Step 3/5 slider drags and Preset switches skip
    /// Steps 1 & 2 completely; reuses its `Vec<f32>` buffer on Step 2 misses.
    post_step2: Option<PostStep2Cache>,
    /// Lazy post-Step-3 cache (kept only while Step 4 masks or overlay preview
    /// are active) so mask drags, brush strokes, and local sliders skip Steps 1–3.
    post_step3: Option<PostStep3Cache>,
    /// Reused across Steps 3–5 slider renders to avoid per-drag heap churn.
    scratch: Vec<f32>,
    /// Reused per-mask spatial weight buffer (AGENTS.md mask memory efficiency).
    mask_buf: Vec<f32>,
    /// Reused per-component spatial weight buffer.
    comp_buf: Vec<f32>,
}

impl CachedRaw {
    /// Ensures `self.post_step1` matches `(technical, mode)`.
    fn ensure_post_step1(
        &mut self,
        lens_db: &LensDatabase,
        technical: &TechnicalState,
        mode: RenderMode,
    ) {
        let key = Step1CacheKey::from_technical(technical, mode);
        if self
            .post_step1
            .as_ref()
            .is_some_and(|cached| cached.key == key)
        {
            return;
        }

        let lens_key = key.lens.clone();
        let has_post_lens_work = !technical.spots.is_empty()
            || technical.negative.is_active()
            || match mode {
                RenderMode::Final => !technical.crop.is_neutral(),
                RenderMode::CropPreview => technical.crop.has_orientation_or_straighten(),
            };

        // Step 1a: Lens corrections (reusing `post_lens` cache on hit).
        let (lens_output_owned, applied_lens_label): (Option<LinearRgbImage>, Option<String>) =
            if !technical.lens.is_active() {
                self.post_lens = None;
                (None, None)
            } else if self
                .post_lens
                .as_ref()
                .is_some_and(|cached| cached.key == lens_key)
            {
                let label = self
                    .post_lens
                    .as_ref()
                    .and_then(|cached| cached.applied_lens_label.clone());
                (None, label)
            } else {
                let resolved = lens_db.resolve_for_shot(
                    &self.metadata,
                    technical.lens.profile_override.as_ref(),
                );
                let label = resolved.as_ref().map(|p| p.label.clone());
                let corrected = pipeline::apply_lens_correction(
                    &self.preview_base,
                    &technical.lens,
                    resolved.as_ref(),
                );
                if has_post_lens_work {
                    if let Some(img) = corrected {
                        self.post_lens = Some(PostLensCache {
                            key: lens_key,
                            image: img,
                            applied_lens_label: label.clone(),
                        });
                        (None, label)
                    } else {
                        self.post_lens = None;
                        (None, None)
                    }
                } else {
                    self.post_lens = None;
                    let used_label = corrected.as_ref().and(label);
                    (corrected, used_label)
                }
            };

        // Step 1b: Sensor dust / blemish removal (pre-crop normalized coords).
        let mut working: Option<LinearRgbImage> = if !technical.spots.is_empty() {
            let mut buf = match lens_output_owned {
                Some(img) => img,
                None => self
                    .post_lens
                    .as_ref()
                    .map(|cached| cached.image.clone())
                    .unwrap_or_else(|| self.preview_base.clone()),
            };
            pipeline::apply_blemish_removal(&mut buf, &technical.spots);
            Some(buf)
        } else {
            lens_output_owned
        };

        // Step 1c: Crop & Straighten.
        let apply_crop_rect = mode == RenderMode::Final;
        let high_quality = mode == RenderMode::Final;
        let crop_input = working
            .as_ref()
            .or_else(|| self.post_lens.as_ref().map(|cached| &cached.image))
            .unwrap_or(&self.preview_base);
        if let Some(cropped) = pipeline::apply_crop_and_straighten(
            crop_input,
            &technical.crop,
            apply_crop_rect,
            high_quality,
        ) {
            working = Some(cropped);
        } else if working.is_none() && self.post_lens.is_some() && !technical.negative.is_active() {
            // Only lens ran, and it is stored in `post_lens`: move it to
            // `post_step1` and clear `post_lens` to avoid holding two copies.
            if let Some(cached_lens) = self.post_lens.take() {
                working = Some(cached_lens.image);
            }
        }

        // Step 1d: Scanned Negative Inversion (camera-linear transmittance -> positive linear).
        if technical.negative.is_active() {
            let mut buf = match working.take() {
                Some(img) => img,
                None => self
                    .post_lens
                    .as_ref()
                    .map(|cached| cached.image.clone())
                    .unwrap_or_else(|| self.preview_base.clone()),
            };
            pipeline::apply_negative_inversion(&mut buf, &technical.negative);
            working = Some(buf);
        }

        self.post_step1 = Some(PostStep1Cache {
            key,
            image: working,
            applied_lens_label,
        });
    }

    fn post_step1_image(&self) -> (&LinearRgbImage, Option<String>) {
        match self.post_step1.as_ref() {
            Some(cache) => (
                cache.image.as_ref().unwrap_or(&self.preview_base),
                cache.applied_lens_label.clone(),
            ),
            None => (&self.preview_base, None),
        }
    }

    /// Ensures `self.post_step2` matches `(technical, normalization, mode)`.
    /// Reuses the previous `post_step2` `Vec<f32>` buffer on miss so Step 2
    /// slider drags incur zero heap churn.
    fn ensure_post_step2(
        &mut self,
        lens_db: &LensDatabase,
        technical: &TechnicalState,
        normalization: &NormalizationState,
        mode: RenderMode,
    ) {
        self.ensure_post_step1(lens_db, technical, mode);
        let step1_key = match self.post_step1.as_ref() {
            Some(c) => c.key.clone(),
            None => Step1CacheKey::from_technical(technical, mode),
        };
        let key = Step2CacheKey::from_states(step1_key, normalization);
        if self
            .post_step2
            .as_ref()
            .is_some_and(|cached| cached.key == key)
        {
            return;
        }

        let mut reuse = self
            .post_step2
            .take()
            .map(|c| c.image.data)
            .unwrap_or_default();
        let camera_wb = self.metadata.camera_wb;
        let color_matrix = self.metadata.camera_to_srgb;
        let sensor_clip = (!self.metadata.is_hdr_float).then_some(self.metadata.sensor_clip);
        let (post_step1, _) = self.post_step1_image();
        let image = pipeline::apply_normalization_into(
            post_step1,
            &mut reuse,
            camera_wb,
            &color_matrix,
            normalization,
            technical.negative.is_active(),
            sensor_clip,
        );
        self.post_step2 = Some(PostStep2Cache { key, image });
    }

    fn post_step2_image(&self) -> (&LinearRgbImage, Option<String>) {
        let label = self
            .post_step1
            .as_ref()
            .and_then(|c| c.applied_lens_label.clone());
        match self.post_step2.as_ref() {
            Some(cache) => (&cache.image, label),
            None => (&self.preview_base, label),
        }
    }

    /// Ensures `self.post_step3` matches `(technical, normalization, color,
    /// preset_color, mode)`, reusing its `Vec<f32>` buffer on miss.
    fn ensure_post_step3(
        &mut self,
        lens_db: &LensDatabase,
        adjustment_state: &AdjustmentState,
        mode: RenderMode,
    ) {
        self.ensure_post_step2(
            lens_db,
            &adjustment_state.technical,
            &adjustment_state.normalization,
            mode,
        );
        let step2_key = match self.post_step2.as_ref() {
            Some(c) => c.key.clone(),
            None => Step2CacheKey::from_states(
                Step1CacheKey::from_technical(&adjustment_state.technical, mode),
                &adjustment_state.normalization,
            ),
        };
        let preset_color = adjustment_state.preset.as_ref().map(|p| p.color.clone());
        let key = Step3CacheKey {
            step2: step2_key,
            color: adjustment_state.color.clone(),
            preset_color,
            effective_monochrome: adjustment_state.effective_monochrome(),
        };
        if self
            .post_step3
            .as_ref()
            .is_some_and(|cached| cached.key == key)
        {
            return;
        }

        let mut reuse = self
            .post_step3
            .take()
            .map(|c| c.image.data)
            .unwrap_or_default();
        let (post_step2, _) = self.post_step2_image();
        let image = pipeline::apply_color_grading_into(
            post_step2,
            &mut reuse,
            adjustment_state.preset.as_ref().map(|p| &p.color),
            &adjustment_state.color,
            adjustment_state.normalization.monochrome,
        );
        self.post_step3 = Some(PostStep3Cache { key, image });
    }

    fn post_step3_image(&self) -> (&LinearRgbImage, Option<String>) {
        let label = self
            .post_step1
            .as_ref()
            .and_then(|c| c.applied_lens_label.clone());
        match self.post_step3.as_ref() {
            Some(cache) => (&cache.image, label),
            None => self.post_step2_image(),
        }
    }
}

#[derive(Debug, PartialEq)]
enum PendingWork {
    Open {
        generation: u64,
        path: PathBuf,
        adjustment_state: AdjustmentState,
        mode: RenderMode,
        overlay_mask_id: Option<Uuid>,
    },
    Render {
        generation: u64,
        path: PathBuf,
        adjustment_state: AdjustmentState,
        mode: RenderMode,
        overlay_mask_id: Option<Uuid>,
    },
}

#[derive(Debug, PartialEq)]
struct PendingWbSample {
    generation: u64,
    path: PathBuf,
    norm_x: f32,
    norm_y: f32,
    technical: TechnicalState,
}

#[derive(Debug, PartialEq)]
struct PendingAutoWb {
    generation: u64,
    path: PathBuf,
    technical: TechnicalState,
}

#[derive(Debug, PartialEq)]
struct PendingAutoTone {
    generation: u64,
    path: PathBuf,
    technical: TechnicalState,
    normalization: NormalizationState,
}

#[derive(Debug, PartialEq)]
struct PendingAutoWbAndTone {
    generation: u64,
    path: PathBuf,
    technical: TechnicalState,
    normalization: NormalizationState,
}

#[derive(Debug, PartialEq)]
struct PendingNegativeSample {
    generation: u64,
    path: PathBuf,
    norm_x: f32,
    norm_y: f32,
    technical: TechnicalState,
    mode: RenderMode,
}

#[derive(Debug, PartialEq)]
struct PendingNegativeAnalyze {
    generation: u64,
    path: PathBuf,
    technical: TechnicalState,
    mode: RenderMode,
}

#[derive(Debug, PartialEq)]
struct PendingPresetThumbs {
    generation: u64,
    path: PathBuf,
    base_adjustments: Box<AdjustmentState>,
    jobs: Vec<PresetThumbJob>,
}

#[derive(Debug, PartialEq)]
enum PresetThumbCommand {
    Start(PendingPresetThumbs),
    Cancel,
}

/// Active cooperative thumbnail render queue kept private to the worker thread.
/// Dropped immediately on completion, cancellation, or switching files.
struct PresetThumbQueue {
    generation: u64,
    path: PathBuf,
    post_step2: LinearRgbImage,
    user_color: ColorGradingState,
    user_effects: EffectsState,
    normalization_monochrome: bool,
    scratch: Vec<f32>,
    jobs: VecDeque<PresetThumbJob>,
}

#[derive(Debug, Default, PartialEq)]
struct DrainedBatch {
    work: Option<PendingWork>,
    reload_lens_db: Option<Option<PathBuf>>,
    preview_max_long_edge: Option<usize>,
    wb_sample: Option<PendingWbSample>,
    auto_wb: Option<PendingAutoWb>,
    auto_tone: Option<PendingAutoTone>,
    auto_wb_and_tone: Option<PendingAutoWbAndTone>,
    negative_sample: Option<PendingNegativeSample>,
    negative_analyze: Option<PendingNegativeAnalyze>,
    preset_thumbs: Option<PresetThumbCommand>,
}

/// Handle owned by the UI side: request sender, response drain, and the
/// worker thread's join handle.
pub struct WorkerHandle {
    requests: mpsc::Sender<WorkerRequest>,
    responses: mpsc::Receiver<WorkerResponse>,
    thread: Option<thread::JoinHandle<()>>,
}

impl WorkerHandle {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn spawn() -> Result<Self, std::io::Error> {
        Self::spawn_with_lensfun_dir(None)
    }

    pub fn spawn_with_lensfun_dir(extra_dir: Option<PathBuf>) -> Result<Self, std::io::Error> {
        Self::spawn_with_config(extra_dir, pipeline::PREVIEW_MAX_LONG_EDGE)
    }

    pub fn spawn_with_config(
        extra_dir: Option<PathBuf>,
        preview_max_long_edge: usize,
    ) -> Result<Self, std::io::Error> {
        let (request_tx, request_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();
        let cap = preview_max_long_edge.clamp(512, 8192);
        let handle = thread::Builder::new()
            .name("lowlab-decode".to_string())
            .spawn(move || worker_loop(request_rx, response_tx, extra_dir, cap))?;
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

fn worker_loop(
    requests: mpsc::Receiver<WorkerRequest>,
    responses: mpsc::Sender<WorkerResponse>,
    initial_extra_lensfun_dir: Option<PathBuf>,
    initial_preview_max_long_edge: usize,
) {
    let mut lens_db = Arc::new(LensDatabase::load_with_extra_dir(
        initial_extra_lensfun_dir.as_deref(),
    ));
    let _ = responses.send(WorkerResponse::LensDbReady(Arc::clone(&lens_db)));

    let mut preview_max_long_edge = initial_preview_max_long_edge.clamp(512, 8192);
    let mut cached_raw: Option<CachedRaw> = None;
    let mut thumb_queue: Option<PresetThumbQueue> = None;

    loop {
        let mut initial_batch = DrainedBatch::default();
        let first_request = if thumb_queue.is_some() {
            match requests.try_recv() {
                Ok(req) => Some(req),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        } else {
            match requests.recv() {
                Ok(req) => Some(req),
                Err(_) => return,
            }
        };

        if let Some(req) = first_request {
            if !absorb_request(req, &mut initial_batch) {
                return; // Shutdown
            }
        }

        // Latest-wins: absorb requests that queued up while busy; always apply
        // any queued Lensfun reload before executing the newest render/open.
        let Some(batch) = drain_to_latest(&requests, initial_batch) else {
            return; // Shutdown superseded the pending work
        };

        if let Some(next_cap) = batch.preview_max_long_edge {
            preview_max_long_edge = next_cap.clamp(512, 8192);
        }

        if let Some(extra_dir) = batch.reload_lens_db {
            lens_db = Arc::new(LensDatabase::load_with_extra_dir(extra_dir.as_deref()));
            if let Some(raw) = cached_raw.as_mut() {
                raw.post_lens = None;
                raw.post_step1 = None;
                raw.post_step2 = None;
                raw.post_step3 = None;
            }
            let _ = responses.send(WorkerResponse::LensDbReady(Arc::clone(&lens_db)));
        }

        match batch.work {
            Some(PendingWork::Open {
                generation,
                path,
                adjustment_state,
                mode,
                overlay_mask_id,
            }) => {
                thumb_queue = None;
                process_open_file(
                    &lens_db,
                    &mut cached_raw,
                    &responses,
                    generation,
                    &path,
                    adjustment_state,
                    mode,
                    overlay_mask_id,
                    preview_max_long_edge,
                );
            }
            Some(PendingWork::Render {
                generation,
                path,
                adjustment_state,
                mode,
                overlay_mask_id,
            }) => {
                process_render_adjustments(
                    &lens_db,
                    &mut cached_raw,
                    &responses,
                    generation,
                    &path,
                    adjustment_state,
                    mode,
                    overlay_mask_id,
                    preview_max_long_edge,
                );
            }
            None => {}
        }

        if let Some(sample) = batch.wb_sample {
            process_sample_white_balance(&lens_db, &mut cached_raw, &responses, sample);
        }
        if let Some(auto_wb) = batch.auto_wb {
            process_auto_white_balance(&lens_db, &mut cached_raw, &responses, auto_wb);
        }
        if let Some(auto_tone) = batch.auto_tone {
            process_auto_exposure_tone(&lens_db, &mut cached_raw, &responses, auto_tone);
        }
        if let Some(auto_both) = batch.auto_wb_and_tone {
            process_auto_wb_and_tone(&lens_db, &mut cached_raw, &responses, auto_both);
        }
        if let Some(sample) = batch.negative_sample {
            process_sample_negative_base(&lens_db, &mut cached_raw, &responses, sample);
        }
        if let Some(analyze) = batch.negative_analyze {
            process_analyze_negative(&lens_db, &mut cached_raw, &responses, analyze);
        }

        match batch.preset_thumbs {
            Some(PresetThumbCommand::Cancel) => {
                thumb_queue = None;
            }
            Some(PresetThumbCommand::Start(pending)) => {
                thumb_queue = build_preset_thumb_queue(&lens_db, &mut cached_raw, pending);
            }
            None => {}
        }

        // Render at most one preset gallery thumbnail (~1 ms) per loop turn so
        // urgent OpenFile / RenderAdjustments requests preempt immediately.
        if let Some(queue) = thumb_queue.as_mut() {
            if let Some(job) = queue.jobs.pop_front() {
                let preview_size = [queue.post_step2.width, queue.post_step2.height];
                let preview_rgb = pipeline::render_preset_thumb_into(
                    &queue.post_step2,
                    &mut queue.scratch,
                    &queue.user_color,
                    &queue.user_effects,
                    job.preset.as_ref(),
                    queue.normalization_monochrome,
                );
                let _ = responses.send(WorkerResponse::PresetThumbReady {
                    generation: queue.generation,
                    path: queue.path.clone(),
                    preset_id: job.preset_id,
                    preview_rgb,
                    preview_size,
                });
            }
            if queue.jobs.is_empty() {
                thumb_queue = None;
            }
        }
    }
}

/// Folds a single `WorkerRequest` into `batch`. Returns `false` on `Shutdown`.
fn absorb_request(request: WorkerRequest, batch: &mut DrainedBatch) -> bool {
    match request {
        WorkerRequest::Shutdown => return false,
        WorkerRequest::ReloadLensDb { extra_dir } => {
            batch.reload_lens_db = Some(extra_dir);
        }
        WorkerRequest::SetPreviewMaxLongEdge(max_edge) => {
            batch.preview_max_long_edge = Some(max_edge);
        }
        WorkerRequest::OpenFile {
            generation,
            path,
            adjustment_state,
        } => {
            batch.work = Some(PendingWork::Open {
                generation,
                path,
                adjustment_state,
                mode: RenderMode::Final,
                overlay_mask_id: None,
            });
            batch.preset_thumbs = Some(PresetThumbCommand::Cancel);
        }
        WorkerRequest::RenderAdjustments {
            generation,
            path,
            adjustment_state,
            mode,
            overlay_mask_id,
        } => {
            // If an OpenFile for the same path is still queued, always fold the
            // newer adjustment state, render mode, and mask overlay request
            // directly into it so `PendingWork::Open` is never overwritten by a
            // `PendingWork::Render` (which would skip `WorkerResponse::Loaded`).
            if let Some(PendingWork::Open {
                path: ref open_path,
                ..
            }) = batch.work
            {
                if *open_path == path {
                    batch.work = Some(PendingWork::Open {
                        generation,
                        path,
                        adjustment_state,
                        mode,
                        overlay_mask_id,
                    });
                    return true;
                }
            }
            batch.work = Some(PendingWork::Render {
                generation,
                path,
                adjustment_state,
                mode,
                overlay_mask_id,
            });
        }
        WorkerRequest::SampleWhiteBalance {
            generation,
            path,
            norm_x,
            norm_y,
            technical,
        } => {
            batch.wb_sample = Some(PendingWbSample {
                generation,
                path,
                norm_x,
                norm_y,
                technical,
            });
            batch.auto_wb = None;
        }
        WorkerRequest::AutoWhiteBalance {
            generation,
            path,
            technical,
        } => {
            batch.auto_wb = Some(PendingAutoWb {
                generation,
                path,
                technical,
            });
            batch.wb_sample = None;
        }
        WorkerRequest::AutoExposureTone {
            generation,
            path,
            technical,
            normalization,
        } => {
            batch.auto_tone = Some(PendingAutoTone {
                generation,
                path,
                technical,
                normalization,
            });
            batch.auto_wb_and_tone = None;
        }
        WorkerRequest::AutoWbAndTone {
            generation,
            path,
            technical,
            normalization,
        } => {
            batch.auto_wb_and_tone = Some(PendingAutoWbAndTone {
                generation,
                path,
                technical,
                normalization,
            });
            batch.auto_wb = None;
            batch.auto_tone = None;
        }
        WorkerRequest::SampleNegativeBase {
            generation,
            path,
            norm_x,
            norm_y,
            technical,
            mode,
        } => {
            batch.negative_sample = Some(PendingNegativeSample {
                generation,
                path,
                norm_x,
                norm_y,
                technical,
                mode,
            });
        }
        WorkerRequest::AnalyzeNegative {
            generation,
            path,
            technical,
            mode,
        } => {
            batch.negative_analyze = Some(PendingNegativeAnalyze {
                generation,
                path,
                technical,
                mode,
            });
        }
        WorkerRequest::RenderPresetThumbs {
            generation,
            path,
            base_adjustments,
            jobs,
        } => {
            batch.preset_thumbs = Some(PresetThumbCommand::Start(PendingPresetThumbs {
                generation,
                path,
                base_adjustments,
                jobs,
            }));
        }
        WorkerRequest::CancelPresetThumbs => {
            batch.preset_thumbs = Some(PresetThumbCommand::Cancel);
        }
    }
    true
}

/// Consumes queued requests, keeping only the newest effective work item,
/// newest `ReloadLensDb`, newest `SampleWhiteBalance`, and newest preset
/// thumbnail command. Returns `None` if a `Shutdown` request was among them.
fn drain_to_latest(
    requests: &mpsc::Receiver<WorkerRequest>,
    mut batch: DrainedBatch,
) -> Option<DrainedBatch> {
    while let Ok(next) = requests.try_recv() {
        if !absorb_request(next, &mut batch) {
            return None;
        }
    }
    Some(batch)
}

fn build_preset_thumb_queue(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    pending: PendingPresetThumbs,
) -> Option<PresetThumbQueue> {
    if pending.jobs.is_empty() {
        return None;
    }
    let cached = cached_raw
        .as_mut()
        .filter(|raw| raw.path == pending.path)?;
    cached.ensure_post_step2(
        lens_db,
        &pending.base_adjustments.technical,
        &pending.base_adjustments.normalization,
        RenderMode::Final,
    );
    let (full_post_step2, _) = cached.post_step2_image();
    let post_step2 =
        pipeline::downscale_linear_to_max_edge(full_post_step2, pipeline::PRESET_THUMB_MAX_EDGE);
    let scratch = Vec::with_capacity(post_step2.data.len());
    Some(PresetThumbQueue {
        generation: pending.generation,
        path: pending.path,
        post_step2,
        user_color: pending.base_adjustments.color,
        user_effects: pending.base_adjustments.effects,
        normalization_monochrome: pending.base_adjustments.normalization.monochrome,
        scratch,
        jobs: pending.jobs.into_iter().collect(),
    })
}

fn process_sample_white_balance(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    sample: PendingWbSample,
) {
    let Some(cached) = cached_raw
        .as_mut()
        .filter(|raw| raw.path == sample.path)
    else {
        return;
    };
    cached.ensure_post_step1(lens_db, &sample.technical, RenderMode::Final);
    let (post_step1, _) = cached.post_step1_image();
    if let Some((multipliers, sampled_rgb)) =
        pipeline::sample_white_balance_from_linear(post_step1, sample.norm_x, sample.norm_y, 2)
    {
        let _ = responses.send(WorkerResponse::WhiteBalanceSampled {
            generation: sample.generation,
            path: sample.path,
            multipliers,
            sampled_rgb,
            source: WbSampleSource::Pipette,
        });
    }
}

fn process_auto_white_balance(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    req: PendingAutoWb,
) {
    let Some(cached) = cached_raw.as_mut().filter(|raw| raw.path == req.path) else {
        return;
    };
    cached.ensure_post_step1(lens_db, &req.technical, RenderMode::Final);
    let (post_step1, _) = cached.post_step1_image();
    if let Some((multipliers, sampled_rgb)) = pipeline::auto_white_balance_from_linear(post_step1) {
        let _ = responses.send(WorkerResponse::WhiteBalanceSampled {
            generation: req.generation,
            path: req.path,
            multipliers,
            sampled_rgb,
            source: WbSampleSource::Auto,
        });
    }
}

fn process_auto_exposure_tone(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    req: PendingAutoTone,
) {
    let Some(cached) = cached_raw.as_mut().filter(|raw| raw.path == req.path) else {
        return;
    };
    cached.ensure_post_step1(lens_db, &req.technical, RenderMode::Final);
    let camera_wb = cached.metadata.camera_wb;
    let color_matrix = cached.metadata.camera_to_srgb;
    let sensor_clip = (!cached.metadata.is_hdr_float).then_some(cached.metadata.sensor_clip);
    let (post_step1, _) = cached.post_step1_image();
    let result = pipeline::auto_exposure_tone_from_linear(
        post_step1,
        camera_wb,
        &color_matrix,
        &req.normalization,
        req.technical.negative.is_active(),
        sensor_clip,
    );
    let _ = responses.send(WorkerResponse::AutoExposureToneComputed {
        generation: req.generation,
        path: req.path,
        result,
    });
}

fn process_auto_wb_and_tone(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    req: PendingAutoWbAndTone,
) {
    let Some(cached) = cached_raw.as_mut().filter(|raw| raw.path == req.path) else {
        return;
    };
    cached.ensure_post_step1(lens_db, &req.technical, RenderMode::Final);
    let camera_wb = cached.metadata.camera_wb;
    let color_matrix = cached.metadata.camera_to_srgb;
    let sensor_clip = (!cached.metadata.is_hdr_float).then_some(cached.metadata.sensor_clip);
    let negative_inverted = req.technical.negative.is_active();
    let (post_step1, _) = cached.post_step1_image();

    let wb_multipliers = pipeline::auto_white_balance_from_linear(post_step1).map(|(mul, _)| mul);

    // Measure Exposure & Tone on the post-WB (and post-extreme-IR-switch)
    // working-linear luminance so WB neutralization informs Tone accurately.
    let mut post_wb_norm = req.normalization;
    if let Some(mul) = wb_multipliers {
        post_wb_norm.wb_custom_mul = Some(mul);
        post_wb_norm.wb_temperature = 0.0;
        post_wb_norm.wb_tint = 0.0;
        if pipeline::is_extreme_wb_cast(mul)
            && post_wb_norm.color_profile == ColorProfile::CameraDefault
            && color_matrix != ColorMatrix::IDENTITY
            && !negative_inverted
        {
            post_wb_norm.color_profile = ColorProfile::RawSensorIdentity;
            post_wb_norm.wb_range = WbRange::Wide;
            post_wb_norm.color_profile_explicit = false;
        }
    }

    let tone = pipeline::auto_exposure_tone_from_linear(
        post_step1,
        camera_wb,
        &color_matrix,
        &post_wb_norm,
        negative_inverted,
        sensor_clip,
    );
    let _ = responses.send(WorkerResponse::AutoWbAndToneComputed {
        generation: req.generation,
        path: req.path,
        wb_multipliers,
        tone,
    });
}

fn process_sample_negative_base(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    sample: PendingNegativeSample,
) {
    let Some(cached) = cached_raw
        .as_mut()
        .filter(|raw| raw.path == sample.path)
    else {
        return;
    };
    let mut pre_inv = sample.technical;
    pre_inv.negative.enabled = false;
    cached.ensure_post_step1(lens_db, &pre_inv, sample.mode);
    let (pre_inv_image, _) = cached.post_step1_image();
    if let Some(film_base_rgb) =
        pipeline::sample_film_base_from_linear(pre_inv_image, sample.norm_x, sample.norm_y, 2)
    {
        let _ = responses.send(WorkerResponse::NegativeBaseSampled {
            generation: sample.generation,
            path: sample.path,
            film_base_rgb,
        });
    }
}

fn process_analyze_negative(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    analyze: PendingNegativeAnalyze,
) {
    let Some(cached) = cached_raw
        .as_mut()
        .filter(|raw| raw.path == analyze.path)
    else {
        return;
    };
    let mut pre_inv = analyze.technical;
    pre_inv.negative.enabled = false;
    cached.ensure_post_step1(lens_db, &pre_inv, analyze.mode);
    let (pre_inv_image, _) = cached.post_step1_image();
    if let Some(result) = pipeline::analyze_negative_from_linear(pre_inv_image) {
        let _ = responses.send(WorkerResponse::NegativeAnalyzed {
            generation: analyze.generation,
            path: analyze.path,
            film_base_rgb: result.film_base_rgb,
            d_min: result.d_min,
            d_max: result.d_max,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn process_open_file(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    generation: u64,
    path: &Path,
    adjustment_state: AdjustmentState,
    mode: RenderMode,
    overlay_mask_id: Option<Uuid>,
    preview_max_long_edge: usize,
) {
    let started = Instant::now();

    let result = if loader::is_raw_path(path) {
        loader::load_preview(path).map(|loaded| {
            // Downscale once to working preview resolution and drop the larger
            // half-size buffer promptly (AGENTS.md memory rules).
            let preview_base =
                pipeline::downscale_linear_to_max_edge(&loaded.image, preview_max_long_edge);
            let pre_crop_size = [preview_base.width, preview_base.height];
            let metadata = loaded.metadata;
            let loaded_path = loaded.path;
            drop(loaded.image);

            let scratch = Vec::with_capacity(preview_base.data.len());
            let mut raw_cache = CachedRaw {
                path: loaded_path.clone(),
                metadata: metadata.clone(),
                preview_base,
                post_lens: None,
                post_step1: None,
                post_step2: None,
                post_step3: None,
                scratch,
                mask_buf: Vec::new(),
                comp_buf: Vec::new(),
            };

            let (preview_rgb, preview_size, applied_lens_label, mask_overlay) =
                render_from_cached_raw(
                    &mut raw_cache,
                    lens_db,
                    &adjustment_state,
                    mode,
                    overlay_mask_id,
                );
            let histogram = Histogram::from_srgb_rgb8(&preview_rgb);
            let rendered_thumb =
                if mode == RenderMode::Final && !adjustment_state.is_neutral() {
                    thumb_worker::downscale_rgb8_to_thumb(&preview_rgb, preview_size)
                } else {
                    None
                };

            *cached_raw = Some(raw_cache);

            (
                LoadedContent::Raw {
                    path: loaded_path,
                    metadata,
                    preview_rgb,
                    preview_size,
                    pre_crop_size,
                    applied_lens_label,
                    histogram,
                },
                mask_overlay,
                rendered_thumb,
            )
        })
    } else {
        // Switching to a non-RAW display image releases any cached RAW buffer.
        *cached_raw = None;
        loader::load_display_image(path).map(|img| (LoadedContent::Display(img), None, None))
    };

    match result {
        Ok((content, mask_overlay, rendered_thumb)) => {
            let _ = responses.send(WorkerResponse::Loaded {
                generation,
                decode_time: started.elapsed(),
                adjustment_state,
                content: Box::new(content),
                mask_overlay,
                rendered_thumb,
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

#[allow(clippy::too_many_arguments)]
fn process_render_adjustments(
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    generation: u64,
    path: &Path,
    adjustment_state: AdjustmentState,
    mode: RenderMode,
    overlay_mask_id: Option<Uuid>,
    preview_max_long_edge: usize,
) {
    if let Some(cached) = cached_raw.as_mut().filter(|raw| raw.path == path) {
        let started = Instant::now();
        let (preview_rgb, preview_size, applied_lens_label, mask_overlay) =
            render_from_cached_raw(cached, lens_db, &adjustment_state, mode, overlay_mask_id);
        let histogram = Box::new(Histogram::from_srgb_rgb8(&preview_rgb));
        let rendered_thumb = if mode == RenderMode::Final && !adjustment_state.is_neutral() {
            thumb_worker::downscale_rgb8_to_thumb(&preview_rgb, preview_size)
        } else {
            None
        };
        let _ = responses.send(WorkerResponse::Rendered {
            generation,
            path: cached.path.clone(),
            render_time: started.elapsed(),
            adjustment_state,
            preview_rgb,
            preview_size,
            applied_lens_label,
            histogram,
            mask_overlay,
            rendered_thumb,
        });
        return;
    }

    // Cache miss: only RAW files participate in the adjustment pipeline.
    if loader::is_raw_path(path) {
        process_open_file(
            lens_db,
            cached_raw,
            responses,
            generation,
            path,
            adjustment_state,
            mode,
            overlay_mask_id,
            preview_max_long_edge,
        );
    }
}

fn render_from_cached_raw(
    cached: &mut CachedRaw,
    lens_db: &LensDatabase,
    adjustment_state: &AdjustmentState,
    mode: RenderMode,
    overlay_mask_id: Option<Uuid>,
) -> (Vec<u8>, [usize; 2], Option<String>, Option<MaskOverlayData>) {
    let mut scratch = std::mem::take(&mut cached.scratch);
    let use_step3_cache = !adjustment_state.masks.is_neutral() || overlay_mask_id.is_some();

    let (preview_rgb, preview_size, applied_lens_label, mask_overlay) = if use_step3_cache {
        cached.ensure_post_step3(lens_db, adjustment_state, mode);
        let mut mask_buf = std::mem::take(&mut cached.mask_buf);
        let mut comp_buf = std::mem::take(&mut cached.comp_buf);
        let (post_step3, applied_lens_label) = cached.post_step3_image();
        let preview_size = [post_step3.width, post_step3.height];
        let (preview_rgb, overlay_alpha) = pipeline::render_post_step3_into(
            post_step3,
            &mut scratch,
            &mut mask_buf,
            &mut comp_buf,
            adjustment_state,
            overlay_mask_id,
        );
        cached.mask_buf = mask_buf;
        cached.comp_buf = comp_buf;
        let mask_overlay = match (overlay_mask_id, overlay_alpha) {
            (Some(mask_id), Some(alpha)) => Some(MaskOverlayData {
                mask_id,
                size: preview_size,
                alpha,
            }),
            _ => None,
        };
        (preview_rgb, preview_size, applied_lens_label, mask_overlay)
    } else {
        // Release lazy post_step3 buffer immediately when no masks or overlay are active.
        cached.post_step3 = None;
        cached.ensure_post_step2(
            lens_db,
            &adjustment_state.technical,
            &adjustment_state.normalization,
            mode,
        );
        let (post_step2, applied_lens_label) = cached.post_step2_image();
        let preview_size = [post_step2.width, post_step2.height];
        let preview_rgb =
            pipeline::render_post_step2_into(post_step2, &mut scratch, adjustment_state);
        (preview_rgb, preview_size, applied_lens_label, None)
    };

    cached.scratch = scratch;
    (preview_rgb, preview_size, applied_lens_label, mask_overlay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::loader::ImageMetadata;
    use crate::core::sidecar::{BlemishMode, CropAspectRatio, CropState};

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
            mode: RenderMode::Final,
            overlay_mask_id: None,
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
            mode: RenderMode::Final,
            overlay_mask_id: None,
        })
        .unwrap();
        let folded = drain_to_latest(
            &rx,
            DrainedBatch {
                work: Some(initial),
                ..DrainedBatch::default()
            },
        );
        assert_eq!(
            folded,
            Some(DrainedBatch {
                work: Some(PendingWork::Open {
                    generation: 2,
                    path: path.clone(),
                    adjustment_state: edited.clone(),
                    mode: RenderMode::Final,
                    overlay_mask_id: None,
                }),
                ..DrainedBatch::default()
            })
        );

        // Same-path RenderAdjustments with CropPreview + mask overlay also folds
        // into a queued OpenFile rather than overwriting it with PendingWork::Render.
        let mask_id = Uuid::new_v4();
        let initial_crop = PendingWork::Open {
            generation: 10,
            path: path.clone(),
            adjustment_state: AdjustmentState::default(),
            mode: RenderMode::Final,
            overlay_mask_id: None,
        };
        tx.send(WorkerRequest::RenderAdjustments {
            generation: 11,
            path: path.clone(),
            adjustment_state: edited.clone(),
            mode: RenderMode::CropPreview,
            overlay_mask_id: Some(mask_id),
        })
        .unwrap();
        let folded_overlay = drain_to_latest(
            &rx,
            DrainedBatch {
                work: Some(initial_crop),
                ..DrainedBatch::default()
            },
        );
        assert_eq!(
            folded_overlay,
            Some(DrainedBatch {
                work: Some(PendingWork::Open {
                    generation: 11,
                    path: path.clone(),
                    adjustment_state: edited.clone(),
                    mode: RenderMode::CropPreview,
                    overlay_mask_id: Some(mask_id),
                }),
                ..DrainedBatch::default()
            })
        );

        // Rapid burst of RenderAdjustments collapses to only the newest one.
        let burst_start = PendingWork::Render {
            generation: 3,
            path: path.clone(),
            adjustment_state: AdjustmentState::default(),
            mode: RenderMode::Final,
            overlay_mask_id: None,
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
            mode: RenderMode::Final,
            overlay_mask_id: None,
        })
        .unwrap();
        let final_adj = AdjustmentState {
            technical: TechnicalState::default(),
            normalization: NormalizationState {
                exposure_ev: 2.0,
                ..NormalizationState::default()
            },
            color: ColorGradingState {
                saturation: 30.0,
                ..ColorGradingState::default()
            },
            ..AdjustmentState::default()
        };
        tx.send(WorkerRequest::RenderAdjustments {
            generation: 5,
            path: path.clone(),
            adjustment_state: final_adj.clone(),
            mode: RenderMode::Final,
            overlay_mask_id: None,
        })
        .unwrap();
        assert_eq!(
            drain_to_latest(
                &rx,
                DrainedBatch {
                    work: Some(burst_start),
                    ..DrainedBatch::default()
                }
            ),
            Some(DrainedBatch {
                work: Some(PendingWork::Render {
                    generation: 5,
                    path,
                    adjustment_state: final_adj,
                    mode: RenderMode::Final,
                    overlay_mask_id: None,
                }),
                ..DrainedBatch::default()
            })
        );
    }

    #[test]
    fn reload_lens_db_emits_updated_database() {
        let handle = spawn_or_panic();
        send_or_panic(&handle, WorkerRequest::ReloadLensDb { extra_dir: None });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ready_count = 0usize;
        while Instant::now() < deadline && ready_count < 2 {
            for response in handle.drain_responses() {
                if let WorkerResponse::LensDbReady(db) = response {
                    assert!(db.bundled_lens_count() > 1000);
                    ready_count += 1;
                }
            }
            if ready_count < 2 {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(ready_count >= 2, "expected startup + reloaded LensDbReady");
    }

    #[test]
    fn post_step1_cache_hits_on_step2_changes_and_invalidates_on_step1_changes() {
        let preview_base = LinearRgbImage::new(20, 10, vec![0.3; 20 * 10 * 3]).unwrap();
        let metadata = RawMetadata {
            image: ImageMetadata::default(),
            sensor_width: 20,
            sensor_height: 10,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture: 4.0,
            focal_len: 35.0,
            focal_len_35mm_equiv: None,
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        };
        let mut cached = CachedRaw {
            path: PathBuf::from("test.NEF"),
            metadata,
            preview_base,
            post_lens: None,
            post_step1: None,
            post_step2: None,
            post_step3: None,
            scratch: Vec::new(),
            mask_buf: Vec::new(),
            comp_buf: Vec::new(),
        };
        let db = LensDatabase::default();

        let mut adj = AdjustmentState::default();
        adj.technical.crop = CropState {
            left: 0.1,
            top: 0.0,
            right: 0.9,
            bottom: 1.0,
            aspect_ratio: CropAspectRatio::Free,
            ..CropState::default()
        };

        let (_, size1, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        assert_eq!(size1, [16, 10]);
        let ptr_after_first = cached
            .post_step1
            .as_ref()
            .and_then(|c| c.image.as_ref())
            .map(|img| img.data.as_ptr())
            .unwrap();

        // Changing Step 2 exposure & Step 3 vibrance MUST hit the exact cached buffer.
        adj.normalization.exposure_ev = 1.25;
        adj.color.vibrance = 40.0;
        let (_, size2, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        assert_eq!(size2, [16, 10]);
        let ptr_after_step2 = cached
            .post_step1
            .as_ref()
            .and_then(|c| c.image.as_ref())
            .map(|img| img.data.as_ptr())
            .unwrap();
        assert_eq!(ptr_after_first, ptr_after_step2);

        // Switching to CropPreview bypasses the crop rect (full 20x10 canvas).
        let (_, size_preview, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::CropPreview, None);
        assert_eq!(size_preview, [20, 10]);

        // Adding a dust spot invalidates the cache.
        adj.technical.spots.push(BlemishSpot {
            x: 0.5,
            y: 0.5,
            radius: 0.05,
            feather: 0.35,
            opacity: 1.0,
            mode: BlemishMode::Heal,
            source_x: None,
            source_y: None,
        });
        let (_, size_spot, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        assert_eq!(size_spot, [16, 10]);
        assert!(cached.post_step1.as_ref().unwrap().image.is_some());
    }

    #[test]
    fn preset_thumb_queue_renders_jobs_and_cancels_cleanly() {
        let preview_base = LinearRgbImage::new(40, 20, vec![0.4; 40 * 20 * 3]).unwrap();
        let metadata = RawMetadata {
            image: ImageMetadata::default(),
            sensor_width: 40,
            sensor_height: 20,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture: 4.0,
            focal_len: 35.0,
            focal_len_35mm_equiv: None,
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        };
        let mut cached_opt = Some(CachedRaw {
            path: PathBuf::from("shot.NEF"),
            metadata,
            preview_base,
            post_lens: None,
            post_step1: None,
            post_step2: None,
            post_step3: None,
            scratch: Vec::new(),
            mask_buf: Vec::new(),
            comp_buf: Vec::new(),
        });
        let db = LensDatabase::default();
        let jobs = vec![
            PresetThumbJob {
                preset_id: None,
                preset: None,
            },
            PresetThumbJob {
                preset_id: Some("builtin:classic-bw".to_string()),
                preset: Some(AppliedPreset {
                    id: "builtin:classic-bw".to_string(),
                    name: "Classic B&W".to_string(),
                    color: ColorGradingState {
                        saturation: -100.0,
                        ..ColorGradingState::default()
                    },
                    effects: EffectsState::default(),
                }),
            },
        ];
        let mut queue = build_preset_thumb_queue(
            &db,
            &mut cached_opt,
            PendingPresetThumbs {
                generation: 7,
                path: PathBuf::from("shot.NEF"),
                base_adjustments: Box::new(AdjustmentState::default()),
                jobs,
            },
        )
        .unwrap();
        assert_eq!(queue.jobs.len(), 2);
        let first = queue.jobs.pop_front().unwrap();
        assert_eq!(first.preset_id, None);
        let rgb = pipeline::render_preset_thumb_into(
            &queue.post_step2,
            &mut queue.scratch,
            &queue.user_color,
            &queue.user_effects,
            first.preset.as_ref(),
            queue.normalization_monochrome,
        );
        assert_eq!(rgb.len(), 40 * 20 * 3);

        // CancelPresetThumbs supersedes a queued RenderPresetThumbs batch.
        let (tx, rx) = mpsc::channel();
        tx.send(WorkerRequest::RenderPresetThumbs {
            generation: 8,
            path: PathBuf::from("shot.NEF"),
            base_adjustments: Box::new(AdjustmentState::default()),
            jobs: vec![PresetThumbJob {
                preset_id: None,
                preset: None,
            }],
        })
        .unwrap();
        tx.send(WorkerRequest::CancelPresetThumbs).unwrap();
        let drained = drain_to_latest(&rx, DrainedBatch::default()).unwrap();
        assert_eq!(drained.preset_thumbs, Some(PresetThumbCommand::Cancel));
    }

    #[test]
    fn post_step2_cache_hits_on_step3_step5_and_preset_changes() {
        let preview_base = LinearRgbImage::new(20, 10, vec![0.3; 20 * 10 * 3]).unwrap();
        let metadata = RawMetadata {
            image: ImageMetadata::default(),
            sensor_width: 20,
            sensor_height: 10,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture: 4.0,
            focal_len: 35.0,
            focal_len_35mm_equiv: None,
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        };
        let mut cached = CachedRaw {
            path: PathBuf::from("test.NEF"),
            metadata,
            preview_base,
            post_lens: None,
            post_step1: None,
            post_step2: None,
            post_step3: None,
            scratch: Vec::new(),
            mask_buf: Vec::new(),
            comp_buf: Vec::new(),
        };
        let db = LensDatabase::default();

        let mut adj = AdjustmentState::default();
        adj.normalization.exposure_ev = 0.5;
        let (rgb1, _, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        let ptr_after_first = cached.post_step2.as_ref().unwrap().image.data.as_ptr();
        let first_pixel_after_step2 = cached.post_step2.as_ref().unwrap().image.data[0];

        // Changing Step 3, Step 5, and Preset MUST reuse the exact post_step2 buffer
        // without recomputing Step 2.
        adj.color.saturation = -80.0;
        adj.effects.vignette.amount = -40.0;
        adj.preset = Some(AppliedPreset {
            id: "test:warm".to_string(),
            name: "Warm".to_string(),
            color: ColorGradingState {
                vibrance: 25.0,
                ..ColorGradingState::default()
            },
            effects: EffectsState::default(),
        });
        let (rgb2, _, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        let ptr_after_step35 = cached.post_step2.as_ref().unwrap().image.data.as_ptr();
        assert_eq!(ptr_after_first, ptr_after_step35);
        assert_eq!(
            cached.post_step2.as_ref().unwrap().image.data[0],
            first_pixel_after_step2
        );
        assert_ne!(rgb1, rgb2);

        // Changing Step 2 exposure MUST recompute post_step2 (while reusing the Vec capacity).
        let cap_before = cached.post_step2.as_ref().unwrap().image.data.capacity();
        adj.normalization.exposure_ev = 1.5;
        let _ = render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        let updated_pixel = cached.post_step2.as_ref().unwrap().image.data[0];
        assert!(updated_pixel > first_pixel_after_step2 * 1.5);
        assert_eq!(
            cached.post_step2.as_ref().unwrap().image.data.capacity(),
            cap_before
        );
    }

    #[test]
    fn post_step3_cache_hits_on_mask_edits_and_emits_overlay() {
        use crate::core::sidecar::{LinearGradientMask, LocalMask, MaskShape};

        let preview_base = LinearRgbImage::new(20, 10, vec![0.3; 20 * 10 * 3]).unwrap();
        let metadata = RawMetadata {
            image: ImageMetadata::default(),
            sensor_width: 20,
            sensor_height: 10,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture: 4.0,
            focal_len: 35.0,
            focal_len_35mm_equiv: None,
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        };
        let mut cached = CachedRaw {
            path: PathBuf::from("test.NEF"),
            metadata,
            preview_base,
            post_lens: None,
            post_step1: None,
            post_step2: None,
            post_step3: None,
            scratch: Vec::new(),
            mask_buf: Vec::new(),
            comp_buf: Vec::new(),
        };
        let db = LensDatabase::default();

        let mut adj = AdjustmentState::default();
        // Neutral masks -> lazy post_step3 stays None.
        let (_, _, _, ov0) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        assert!(cached.post_step3.is_none());
        assert!(ov0.is_none());

        // Add a Step 4 mask and request overlay.
        let mut mask = LocalMask::new(
            "Sky",
            MaskShape::LinearGradient(LinearGradientMask::default()),
        );
        mask.adjustments.exposure_ev = -1.0;
        let mask_id = mask.id;
        adj.masks.items.push(mask);

        let (rgb1, _, _, ov1) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, Some(mask_id));
        assert!(cached.post_step3.is_some());
        let ptr1 = cached.post_step3.as_ref().unwrap().image.data.as_ptr();
        let ov_data = ov1.expect("expected mask overlay alpha");
        assert_eq!(ov_data.mask_id, mask_id);
        assert_eq!(ov_data.size, [20, 10]);
        assert_eq!(ov_data.alpha.len(), 200);

        // Editing the local slider hits post_step3 without recomputing Steps 1–3.
        adj.masks.items[0].adjustments.exposure_ev = 1.0;
        let (rgb2, _, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, Some(mask_id));
        let ptr2 = cached.post_step3.as_ref().unwrap().image.data.as_ptr();
        assert_eq!(ptr1, ptr2);
        assert_ne!(rgb1, rgb2);
    }

    #[test]
    fn monochrome_toggle_hits_post_step2_cache_and_busts_post_step3_cache() {
        use crate::core::sidecar::{LinearGradientMask, LocalMask, MaskShape};

        let mut data = Vec::with_capacity(20 * 10 * 3);
        for _ in 0..(20 * 10) {
            data.extend_from_slice(&[0.6, 0.25, 0.1]);
        }
        let preview_base = LinearRgbImage::new(20, 10, data).unwrap();
        let metadata = RawMetadata {
            image: ImageMetadata::default(),
            sensor_width: 20,
            sensor_height: 10,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture: 4.0,
            focal_len: 35.0,
            focal_len_35mm_equiv: None,
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        };
        let mut cached = CachedRaw {
            path: PathBuf::from("mono.NEF"),
            metadata,
            preview_base,
            post_lens: None,
            post_step1: None,
            post_step2: None,
            post_step3: None,
            scratch: Vec::new(),
            mask_buf: Vec::new(),
            comp_buf: Vec::new(),
        };
        let db = LensDatabase::default();

        let mut adj = AdjustmentState::default();
        adj.masks.items.push(LocalMask::new(
            "Grad",
            MaskShape::LinearGradient(LinearGradientMask::default()),
        ));

        let (color_rgb, _, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        let step2_ptr_color = cached.post_step2.as_ref().unwrap().image.data.as_ptr();
        assert!(color_rgb[0] > color_rgb[2]);

        // Toggling Step 2 monochrome must reuse post_step2 (full RGB) while
        // recomputing post_step3 into neutral monochrome.
        adj.normalization.monochrome = true;
        let (mono_rgb, _, _, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final, None);
        let step2_ptr_mono = cached.post_step2.as_ref().unwrap().image.data.as_ptr();
        assert_eq!(step2_ptr_color, step2_ptr_mono);
        assert_eq!(mono_rgb[0], mono_rgb[1]);
        assert_eq!(mono_rgb[1], mono_rgb[2]);
    }

    #[test]
    fn auto_wb_and_tone_runs_sequentially_on_post_wb_luminance() {
        // Underexposed warm/tinted scene (R >> B): WB must neutralize first and
        // Tone must compute positive EV against the neutralized luminance.
        let mut data = Vec::with_capacity(32 * 32 * 3);
        for i in 0..(32 * 32) {
            let t = i as f32 / (32 * 32 - 1) as f32;
            let base = 0.005 + 0.08 * t * t;
            data.extend_from_slice(&[base * 2.0, base, base * 0.4]);
        }
        let preview_base = LinearRgbImage::new(32, 32, data).unwrap();
        let metadata = RawMetadata {
            image: ImageMetadata::default(),
            sensor_width: 32,
            sensor_height: 32,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture: 4.0,
            focal_len: 35.0,
            focal_len_35mm_equiv: None,
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        };
        let mut cached_opt = Some(CachedRaw {
            path: PathBuf::from("tinted.NEF"),
            metadata,
            preview_base,
            post_lens: None,
            post_step1: None,
            post_step2: None,
            post_step3: None,
            scratch: Vec::new(),
            mask_buf: Vec::new(),
            comp_buf: Vec::new(),
        });
        let db = LensDatabase::default();
        let (tx, rx) = mpsc::channel();
        process_auto_wb_and_tone(
            &db,
            &mut cached_opt,
            &tx,
            PendingAutoWbAndTone {
                generation: 9,
                path: PathBuf::from("tinted.NEF"),
                technical: TechnicalState::default(),
                normalization: NormalizationState::default(),
            },
        );
        match rx.try_recv().expect("expected AutoWbAndToneComputed") {
            WorkerResponse::AutoWbAndToneComputed {
                generation,
                wb_multipliers,
                tone,
                ..
            } => {
                assert_eq!(generation, 9);
                let mul = wb_multipliers.expect("expected WB multipliers");
                assert!(mul[2] > mul[0], "expected blue boost over red, got {mul:?}");
                assert!(tone.exposure_ev > 1.0, "expected positive EV, got {tone:?}");
            }
            _ => panic!("unexpected response variant"),
        }
    }
}
