//! Background preview & full-resolution workers for HDR and Focus Stacking.
//!
//! Architecture (AGENTS.md Concurrency & Memory Rules):
//! - **`StackPreviewWorker`** lives strictly while the Stack modal is open:
//!   decodes all selected RAW/DNG inputs once at `<= 1280 px`, caches aligned
//!   preview buffers privately on the worker thread, and renders latest-wins
//!   live previews (`Result`, `Source`, `Ghost Mask`, `Depth Map`) in ~150–400 ms.
//!   Dropping the handle disconnects channels and frees all preview memory.
//! - **`StackJobHandle`** runs the full-resolution merge in the background after
//!   the modal closes: Pass 1 solves alignment + exposure ratios at preview
//!   resolution (then drops them); Pass 2 decodes full-res RAWs **one frame at
//!   a time** into streaming `HdrAccumulator` / `FocusAccumulator` (`O(1)` peak
//!   RAM regardless of stack count), writes an atomic floating-point Linear DNG,
//!   and reports completion back to `LowLabApp`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::dng::{self, DngBitDepth, LinearDngMetadata};
use crate::core::loader::{self, RawMetadata};
use crate::core::sidecar;
use crate::pipeline::{
    self, AlignTransform, ColorMatrix, DeghostStrength, FocusAccumulator, FocusSmoothness,
    HdrAccumulator, LinearRgbImage,
};

/// Long-edge cap for interactive Stack modal preview frames.
const STACK_PREVIEW_MAX_EDGE: usize = 1280;

/// Computational stacking mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StackMode {
    #[default]
    Hdr,
    Focus,
}

impl StackMode {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Hdr => "HDR Stack",
            Self::Focus => "Focus Stack",
        }
    }

    pub const fn filename_suffix(self) -> &'static str {
        match self {
            Self::Hdr => "HDR",
            Self::Focus => "Focus",
        }
    }
}

/// Which buffer the Stack modal viewport currently displays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StackPreviewView {
    #[default]
    Result,
    Source(usize),
    /// Ghost Mask overlay for HDR, or false-color Depth Map for Focus.
    Diagnostic,
}

/// User-configurable stacking parameters (shared by preview & full-res workers).
#[derive(Clone, Debug, PartialEq)]
pub struct StackOptions {
    pub mode: StackMode,
    pub included: Vec<bool>,
    pub reference_idx: usize,
    pub auto_align: bool,
    pub auto_crop: bool,
    pub deghost: DeghostStrength,
    pub focus_smoothness: FocusSmoothness,
    pub preview_ev: f32,
    pub preview_auto_tone: bool,
    pub view: StackPreviewView,
}

impl StackOptions {
    pub fn for_mode(mode: StackMode, count: usize) -> Self {
        Self {
            mode,
            included: vec![true; count],
            reference_idx: count / 2,
            auto_align: true,
            auto_crop: true,
            deghost: DeghostStrength::Low,
            focus_smoothness: FocusSmoothness::Medium,
            preview_ev: 0.0,
            preview_auto_tone: mode == StackMode::Hdr,
            view: StackPreviewView::Result,
        }
    }

    pub fn included_count(&self) -> usize {
        self.included.iter().filter(|&&b| b).count()
    }
}

/// Per-frame metadata shown in the Stack modal's Source Frames list.
#[derive(Clone, Debug)]
pub struct StackFrameSummary {
    pub file_name: String,
    pub ev_100: Option<f32>,
    pub rel_ev: Option<f32>,
    pub focus_distance: Option<f32>,
    pub tooltip: String,
}

/// Computes a collision-free output filename next to `first_source`, chaining
/// suffixes cleanly when re-stacking an already-stacked Linear DNG (e.g.
/// `DSC_0101-HDR.dng` + Focus -> `DSC_0101-HDR-Focus.dng`).
pub fn suggest_stack_output_name(first_source: &Path, mode: StackMode) -> String {
    let stem = first_source
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "stack".to_string());
    let suffix = mode.filename_suffix();
    let base = format!("{stem}-{suffix}");
    let parent = first_source.parent().unwrap_or_else(|| Path::new("."));

    let first_candidate = format!("{base}.dng");
    if !parent.join(&first_candidate).exists() {
        return first_candidate;
    }
    for n in 2..=999u32 {
        let candidate = format!("{base}-{n}.dng");
        if !parent.join(&candidate).exists() {
            return candidate;
        }
    }
    format!("{base}-new.dng")
}

/// Sanitizes a user-typed output filename (strips directory separators, enforces
/// `.dng` extension, rejects blank/dot names).
pub fn normalize_dng_filename(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Output filename cannot be empty".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err("Filename must not contain path separators".to_string());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("Invalid filename".to_string());
    }
    if trimmed.to_ascii_lowercase().ends_with(".dng") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}.dng"))
    }
}

// ============================================================================
// StackPreviewWorker (interactive modal session)
// ============================================================================

enum PreviewRequest {
    Render {
        generation: u64,
        options: Box<StackOptions>,
    },
    Shutdown,
}

pub enum StackPreviewUpdate {
    Decoding {
        done: usize,
        total: usize,
        current_name: String,
    },
    FramesReady {
        frames: Vec<StackFrameSummary>,
        default_ref_idx: usize,
        warning: Option<String>,
    },
    PreviewReady {
        generation: u64,
        rgb8: Vec<u8>,
        size: [usize; 2],
        elapsed: Duration,
        warning: Option<String>,
    },
    Failed(String),
}

pub struct StackPreviewWorker {
    requests: mpsc::Sender<PreviewRequest>,
    updates: mpsc::Receiver<StackPreviewUpdate>,
    cancel: Arc<AtomicBool>,
}

impl StackPreviewWorker {
    pub fn spawn(
        paths: Vec<PathBuf>,
        initial_options: StackOptions,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, std::io::Error> {
        let (req_tx, req_rx) = mpsc::channel();
        let (upd_tx, upd_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);

        thread::Builder::new()
            .name("lowlab-stack-preview".to_string())
            .spawn(move || {
                preview_worker_loop(paths, initial_options, req_rx, upd_tx, cancel_worker, wake);
            })?;

        Ok(Self {
            requests: req_tx,
            updates: upd_rx,
            cancel,
        })
    }

    pub fn request_render(&self, generation: u64, options: StackOptions) {
        let _ = self.requests.send(PreviewRequest::Render {
            generation,
            options: Box::new(options),
        });
    }

    pub fn drain_updates(&self) -> Vec<StackPreviewUpdate> {
        let mut out = Vec::new();
        while let Ok(msg) = self.updates.try_recv() {
            out.push(msg);
        }
        out
    }
}

impl Drop for StackPreviewWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.requests.send(PreviewRequest::Shutdown);
    }
}

struct CachedPreviewFrame {
    summary: StackFrameSummary,
    metadata: RawMetadata,
    image: LinearRgbImage,
}

#[derive(Clone, PartialEq, Eq)]
struct AlignCacheKey {
    mode: StackMode,
    included: Vec<bool>,
    reference_idx: usize,
}

fn preview_worker_loop(
    paths: Vec<PathBuf>,
    mut initial_options: StackOptions,
    requests: mpsc::Receiver<PreviewRequest>,
    updates: mpsc::Sender<StackPreviewUpdate>,
    cancel: Arc<AtomicBool>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let notify = || {
        if let Some(ref w) = wake {
            w();
        }
    };

    let total = paths.len();
    if total < 2 {
        let _ = updates.send(StackPreviewUpdate::Failed(
            "At least 2 RAW images are required for stacking.".to_string(),
        ));
        notify();
        return;
    }

    // 1. Decode all source frames once into `<= 1280 px` camera-linear buffers.
    let mut cached: Vec<CachedPreviewFrame> = Vec::with_capacity(total);
    let mut expected_dims: Option<(u32, u32)> = None;

    for (idx, path) in paths.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let _ = updates.send(StackPreviewUpdate::Decoding {
            done: idx,
            total,
            current_name: file_name.clone(),
        });
        notify();

        let loaded = match loader::load_preview(path) {
            Ok(raw) => raw,
            Err(err) => {
                let _ = updates.send(StackPreviewUpdate::Failed(format!(
                    "Failed to decode {file_name}: {err}"
                )));
                notify();
                return;
            }
        };

        let dims = (loaded.metadata.sensor_width, loaded.metadata.sensor_height);
        if let Some(exp) = expected_dims {
            if exp != dims {
                let _ = updates.send(StackPreviewUpdate::Failed(format!(
                    "Dimension mismatch: {file_name} is {}×{}, expected {}×{}.",
                    dims.0, dims.1, exp.0, exp.1
                )));
                notify();
                return;
            }
        } else {
            expected_dims = Some(dims);
        }

        let preview_img =
            pipeline::downscale_linear_to_max_edge(&loaded.image, STACK_PREVIEW_MAX_EDGE);
        drop(loaded.image);

        let ev_100 = loader::exposure_ev_from_metadata(&loaded.metadata);
        let mut details = vec![format!("{}×{}", dims.0, dims.1)];
        if loaded.metadata.shutter > 0.0 {
            if loaded.metadata.shutter >= 1.0 {
                details.push(format!("{:.1}s", loaded.metadata.shutter));
            } else {
                details.push(format!("1/{:.0}s", 1.0 / loaded.metadata.shutter));
            }
        }
        if loaded.metadata.aperture > 0.0 {
            details.push(format!("f/{:.1}", loaded.metadata.aperture));
        }
        if loaded.metadata.iso_speed > 0 {
            details.push(format!("ISO {}", loaded.metadata.iso_speed));
        }
        let summary = StackFrameSummary {
            file_name,
            ev_100,
            rel_ev: None,
            focus_distance: loaded.metadata.focus_distance,
            tooltip: format!(
                "{}\n{}\nClick to inspect this source frame",
                path.display(),
                details.join(" · ")
            ),
        };
        cached.push(CachedPreviewFrame {
            summary,
            metadata: loaded.metadata,
            image: preview_img,
        });
    }

    if cancel.load(Ordering::Relaxed) {
        return;
    }

    // Choose default reference frame: middle exposure for HDR (when EVs exist),
    // or middle index for Focus.
    let default_ref_idx = pick_default_reference(&cached, initial_options.mode);
    populate_relative_evs(&mut cached, default_ref_idx);
    let initial_warning = mode_hint_warning(&cached, initial_options.mode);

    let summaries: Vec<StackFrameSummary> = cached.iter().map(|c| c.summary.clone()).collect();
    if updates
        .send(StackPreviewUpdate::FramesReady {
            frames: summaries,
            default_ref_idx,
            warning: initial_warning,
        })
        .is_err()
    {
        return;
    }
    notify();

    // Render initial preview immediately with default reference.
    initial_options.reference_idx = default_ref_idx;
    let mut align_cache: Option<(AlignCacheKey, Vec<AlignTransform>)> = None;

    let mut pending: Option<(u64, StackOptions)> = Some((0, initial_options));

    loop {
        if let Some((generation, options)) = pending.take() {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let started = Instant::now();
            match render_preview_from_cache(&cached, &options, &mut align_cache) {
                Ok(rendered) => {
                    if updates
                        .send(StackPreviewUpdate::PreviewReady {
                            generation,
                            rgb8: rendered.rgb8,
                            size: rendered.size,
                            elapsed: started.elapsed(),
                            warning: rendered.warning,
                        })
                        .is_err()
                    {
                        return;
                    }
                    notify();
                }
                Err(msg) => {
                    let _ = updates.send(StackPreviewUpdate::Failed(msg));
                    notify();
                }
            }
        }

        // Wait for next request, then drain latest-wins.
        let first = match requests.recv() {
            Ok(req) => req,
            Err(_) => return,
        };
        let mut latest = match first {
            PreviewRequest::Shutdown => return,
            PreviewRequest::Render {
                generation,
                options,
            } => (generation, *options),
        };
        while let Ok(next) = requests.try_recv() {
            match next {
                PreviewRequest::Shutdown => return,
                PreviewRequest::Render {
                    generation,
                    options,
                } => latest = (generation, *options),
            }
        }
        pending = Some(latest);
    }
}

fn pick_default_reference(frames: &[CachedPreviewFrame], mode: StackMode) -> usize {
    if frames.is_empty() {
        return 0;
    }
    if mode == StackMode::Hdr {
        let mut with_ev: Vec<(usize, f32)> = frames
            .iter()
            .enumerate()
            .filter_map(|(i, f)| f.summary.ev_100.map(|ev| (i, ev)))
            .collect();
        if with_ev.len() == frames.len() {
            with_ev.sort_by(|a, b| a.1.total_cmp(&b.1));
            return with_ev[with_ev.len() / 2].0;
        }
    }
    frames.len() / 2
}

fn populate_relative_evs(frames: &mut [CachedPreviewFrame], ref_idx: usize) {
    let ref_ev = frames.get(ref_idx).and_then(|f| f.summary.ev_100);
    for f in frames.iter_mut() {
        f.summary.rel_ev = match (ref_ev, f.summary.ev_100) {
            // Higher EV_100 means darker capture -> negative relative exposure.
            (Some(r), Some(e)) => Some(r - e),
            _ => None,
        };
    }
}

fn mode_hint_warning(frames: &[CachedPreviewFrame], mode: StackMode) -> Option<String> {
    if mode != StackMode::Hdr {
        return None;
    }
    let evs: Vec<f32> = frames.iter().filter_map(|f| f.summary.ev_100).collect();
    if evs.len() >= 2 {
        let min_ev = evs.iter().copied().fold(f32::INFINITY, f32::min);
        let max_ev = evs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        if (max_ev - min_ev).abs() < 0.2 {
            return Some(
                "All frames share nearly identical exposure — did you mean Focus Stack?"
                    .to_string(),
            );
        }
    }
    None
}

struct RenderedPreview {
    rgb8: Vec<u8>,
    size: [usize; 2],
    warning: Option<String>,
}

fn render_preview_from_cache(
    cached: &[CachedPreviewFrame],
    options: &StackOptions,
    align_cache: &mut Option<(AlignCacheKey, Vec<AlignTransform>)>,
) -> Result<RenderedPreview, String> {
    let active_indices: Vec<usize> = cached
        .iter()
        .enumerate()
        .filter(|(i, _)| options.included.get(*i).copied().unwrap_or(true))
        .map(|(i, _)| i)
        .collect();
    if active_indices.len() < 2 {
        return Err("Select at least 2 source frames to merge.".to_string());
    }

    // If viewing an individual source frame, render it directly with reference WB/matrix.
    if let StackPreviewView::Source(src_idx) = options.view {
        let idx = src_idx.min(cached.len() - 1);
        let frame = &cached[idx];
        let rgb8 = pipeline::render_stack_preview_srgb(
            &frame.image,
            frame.metadata.camera_wb,
            &frame.metadata.camera_to_srgb,
            options.preview_ev,
            options.preview_auto_tone,
        );
        return Ok(RenderedPreview {
            rgb8,
            size: [frame.image.width, frame.image.height],
            warning: None,
        });
    }

    let local_ref_idx = active_indices
        .iter()
        .position(|&i| i == options.reference_idx)
        .unwrap_or(active_indices.len() / 2);
    let global_ref_idx = active_indices[local_ref_idx];
    let ref_meta = &cached[global_ref_idx].metadata;

    // Resolve alignment transforms (cached per `(mode, included, reference_idx)`).
    let transforms: Vec<AlignTransform> = if options.auto_align {
        let key = AlignCacheKey {
            mode: options.mode,
            included: options.included.clone(),
            reference_idx: global_ref_idx,
        };
        if let Some((cached_key, cached_tr)) = align_cache.as_ref() {
            if *cached_key == key && cached_tr.len() == active_indices.len() {
                cached_tr.clone()
            } else {
                let active_imgs: Vec<LinearRgbImage> = active_indices
                    .iter()
                    .map(|&i| cached[i].image.clone())
                    .collect();
                let computed = match options.mode {
                    StackMode::Hdr => pipeline::align_hdr_sequence(&active_imgs, local_ref_idx),
                    StackMode::Focus => pipeline::align_focus_sequence(&active_imgs, local_ref_idx),
                };
                *align_cache = Some((key, computed.clone()));
                computed
            }
        } else {
            let active_imgs: Vec<LinearRgbImage> = active_indices
                .iter()
                .map(|&i| cached[i].image.clone())
                .collect();
            let computed = match options.mode {
                StackMode::Hdr => pipeline::align_hdr_sequence(&active_imgs, local_ref_idx),
                StackMode::Focus => pipeline::align_focus_sequence(&active_imgs, local_ref_idx),
            };
            *align_cache = Some((key, computed.clone()));
            computed
        }
    } else {
        vec![AlignTransform::IDENTITY; active_indices.len()]
    };

    // Warp preview frames using fast bilinear sampling.
    let aligned: Vec<LinearRgbImage> = active_indices
        .iter()
        .zip(transforms.iter())
        .map(|(&idx, &tr)| pipeline::warp_linear_image(&cached[idx].image, tr, false))
        .collect();

    let crop_rect = if options.auto_crop && options.auto_align {
        pipeline::common_valid_crop_rect(aligned[0].width, aligned[0].height, &transforms)
    } else {
        None
    };

    let warning = mode_hint_warning(cached, options.mode);

    match options.mode {
        StackMode::Hdr => {
            let exif_evs: Vec<Option<f32>> =
                active_indices.iter().map(|&i| cached[i].summary.ev_100).collect();
            let ratios = pipeline::estimate_exposure_ratios(&aligned, local_ref_idx, &exif_evs);
            let (mut merged, mut ghost_mask) =
                pipeline::merge_hdr_frames(&aligned, local_ref_idx, &ratios, options.deghost)
                    .ok_or_else(|| "HDR merge failed".to_string())?;

            if let Some((x0, y0, cw, ch)) = crop_rect {
                let old_w = merged.width;
                merged = pipeline::crop_linear_subrect(&merged, x0, y0, cw, ch);
                ghost_mask = crop_u8_plane(&ghost_mask, old_w, x0, y0, cw, ch);
            }

            let mut rgb8 = pipeline::render_stack_preview_srgb(
                &merged,
                ref_meta.camera_wb,
                &ref_meta.camera_to_srgb,
                options.preview_ev,
                options.preview_auto_tone,
            );
            if options.view == StackPreviewView::Diagnostic {
                rgb8 = pipeline::blend_ghost_mask_overlay(&rgb8, &ghost_mask);
            }
            Ok(RenderedPreview {
                rgb8,
                size: [merged.width, merged.height],
                warning,
            })
        }
        StackMode::Focus => {
            let (mut fused, mut depth) =
                pipeline::merge_focus_frames(&aligned, options.focus_smoothness)
                    .ok_or_else(|| "Focus merge failed".to_string())?;

            if let Some((x0, y0, cw, ch)) = crop_rect {
                let old_w = fused.width;
                fused = pipeline::crop_linear_subrect(&fused, x0, y0, cw, ch);
                depth = crop_u8_plane(&depth, old_w, x0, y0, cw, ch);
            }

            let rgb8 = if options.view == StackPreviewView::Diagnostic {
                pipeline::render_depth_map_rgb8(&depth, active_indices.len())
            } else {
                pipeline::render_stack_preview_srgb(
                    &fused,
                    ref_meta.camera_wb,
                    &ref_meta.camera_to_srgb,
                    options.preview_ev,
                    options.preview_auto_tone,
                )
            };
            Ok(RenderedPreview {
                rgb8,
                size: [fused.width, fused.height],
                warning,
            })
        }
    }
}

fn crop_u8_plane(src: &[u8], src_w: usize, x0: usize, y0: usize, w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h);
    for y in y0..(y0 + h) {
        let start = y * src_w + x0;
        out.extend_from_slice(&src[start..start + w]);
    }
    out
}

// ============================================================================
// StackJobHandle (non-blocking background full-resolution merge & DNG write)
// ============================================================================

/// Parameters for a background full-resolution stack job.
#[derive(Clone, Debug)]
pub struct StackJobRequest {
    pub mode: StackMode,
    pub source_paths: Vec<PathBuf>,
    pub reference_idx: usize,
    pub auto_align: bool,
    pub auto_crop: bool,
    pub deghost: DeghostStrength,
    pub focus_smoothness: FocusSmoothness,
    pub output_path: PathBuf,
    pub bit_depth: DngBitDepth,
    pub group_with_sources: bool,
    pub open_in_develop: bool,
}

#[derive(Clone, Debug)]
pub enum StackJobUpdate {
    Progress {
        stage: String,
        done: usize,
        total: usize,
    },
    Completed {
        mode: StackMode,
        output_path: PathBuf,
        source_paths: Vec<PathBuf>,
        group_with_sources: bool,
        open_in_develop: bool,
        elapsed: Duration,
    },
    Cancelled,
    Failed(String),
}

pub struct StackJobHandle {
    updates: mpsc::Receiver<StackJobUpdate>,
    cancel: Arc<AtomicBool>,
}

impl StackJobHandle {
    pub fn spawn(
        request: StackJobRequest,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, std::io::Error> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);

        thread::Builder::new()
            .name("lowlab-stack-job".to_string())
            .spawn(move || {
                run_full_stack_job(request, tx, cancel_worker, wake);
            })?;

        Ok(Self {
            updates: rx,
            cancel,
        })
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn drain_updates(&self) -> Vec<StackJobUpdate> {
        let mut out = Vec::new();
        while let Ok(msg) = self.updates.try_recv() {
            out.push(msg);
        }
        out
    }
}

fn run_full_stack_job(
    req: StackJobRequest,
    tx: mpsc::Sender<StackJobUpdate>,
    cancel: Arc<AtomicBool>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let notify = || {
        if let Some(ref w) = wake {
            w();
        }
    };
    let send_progress = |stage: String, done: usize, total: usize| {
        let _ = tx.send(StackJobUpdate::Progress { stage, done, total });
        notify();
    };

    let started = Instant::now();
    let count = req.source_paths.len();
    if count < 2 {
        let _ = tx.send(StackJobUpdate::Failed(
            "At least 2 RAW images are required.".to_string(),
        ));
        notify();
        return;
    }
    let ref_idx = req.reference_idx.min(count - 1);
    let total_steps = count * 2 + 1; // Pass 1 (align/ratios) + Pass 2 (full merge) + DNG write

    // ------------------------------------------------------------------------
    // Pass 1: Preview-resolution decode for alignment transforms & HDR ratios.
    // All preview buffers drop before Pass 2 begins so full-res RAM stays O(1).
    // ------------------------------------------------------------------------
    let mut prev_frames: Vec<LinearRgbImage> = Vec::with_capacity(count);
    let mut exif_evs: Vec<Option<f32>> = Vec::with_capacity(count);
    let mut prev_dims: Option<(usize, usize)> = None;

    for (i, path) in req.source_paths.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(StackJobUpdate::Cancelled);
            notify();
            return;
        }
        send_progress(format!("Analyzing frame {}/{count}…", i + 1), i, total_steps);
        let loaded = match loader::load_preview(path) {
            Ok(r) => r,
            Err(err) => {
                let _ = tx.send(StackJobUpdate::Failed(format!(
                    "Failed to decode {}: {err}",
                    path.display()
                )));
                notify();
                return;
            }
        };
        let scaled = pipeline::downscale_linear_to_max_edge(&loaded.image, STACK_PREVIEW_MAX_EDGE);
        drop(loaded.image);
        if let Some(exp) = prev_dims {
            if (scaled.width, scaled.height) != exp {
                let _ = tx.send(StackJobUpdate::Failed(
                    "Selected frames have different dimensions.".to_string(),
                ));
                notify();
                return;
            }
        } else {
            prev_dims = Some((scaled.width, scaled.height));
        }
        exif_evs.push(loader::exposure_ev_from_metadata(&loaded.metadata));
        prev_frames.push(scaled);
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = tx.send(StackJobUpdate::Cancelled);
        notify();
        return;
    }

    let (prev_w, prev_h) = prev_dims.unwrap_or((1, 1));
    send_progress("Aligning frames…".to_string(), count, total_steps);
    let prev_transforms: Vec<AlignTransform> = if req.auto_align {
        match req.mode {
            StackMode::Hdr => pipeline::align_hdr_sequence(&prev_frames, ref_idx),
            StackMode::Focus => pipeline::align_focus_sequence(&prev_frames, ref_idx),
        }
    } else {
        vec![AlignTransform::IDENTITY; count]
    };

    let hdr_ratios: Vec<f32> = if req.mode == StackMode::Hdr {
        let aligned_prev: Vec<LinearRgbImage> = prev_frames
            .iter()
            .zip(prev_transforms.iter())
            .map(|(img, &tr)| pipeline::warp_linear_image(img, tr, false))
            .collect();
        pipeline::estimate_exposure_ratios(&aligned_prev, ref_idx, &exif_evs)
    } else {
        vec![1.0; count]
    };

    // Release preview buffers immediately before full-resolution streaming!
    drop(prev_frames);

    // ------------------------------------------------------------------------
    // Pass 2: Full-resolution streaming merge (O(1) peak RAM).
    // ------------------------------------------------------------------------
    let ref_path = &req.source_paths[ref_idx];
    if cancel.load(Ordering::Relaxed) {
        let _ = tx.send(StackJobUpdate::Cancelled);
        notify();
        return;
    }
    send_progress(
        format!("Decoding reference frame (1/{count})…"),
        count,
        total_steps,
    );
    let ref_loaded = match loader::load_full_raw(ref_path) {
        Ok(r) => r,
        Err(err) => {
            let _ = tx.send(StackJobUpdate::Failed(format!(
                "Failed to decode {}: {err}",
                ref_path.display()
            )));
            notify();
            return;
        }
    };
    let full_w = ref_loaded.image.width;
    let full_h = ref_loaded.image.height;
    let ref_metadata = ref_loaded.metadata;

    // Rescale alignment transforms from preview resolution to full resolution.
    let full_transforms: Vec<AlignTransform> = prev_transforms
        .iter()
        .map(|tr| tr.rescale_for_dimensions(prev_w, prev_h, full_w, full_h))
        .collect();

    let mut merged: LinearRgbImage = match req.mode {
        StackMode::Hdr => {
            let mut acc = HdrAccumulator::new(&ref_loaded.image, req.deghost);
            acc.push_frame(&ref_loaded.image, hdr_ratios[ref_idx], true);
            drop(ref_loaded.image);

            let mut processed_count = 1usize;
            for (i, path) in req.source_paths.iter().enumerate() {
                if i == ref_idx {
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(StackJobUpdate::Cancelled);
                    notify();
                    return;
                }
                processed_count += 1;
                send_progress(
                    format!("Merging HDR frame {processed_count}/{count}…"),
                    count + processed_count - 1,
                    total_steps,
                );
                let loaded = match loader::load_full_raw(path) {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = tx.send(StackJobUpdate::Failed(format!(
                            "Failed to decode {}: {err}",
                            path.display()
                        )));
                        notify();
                        return;
                    }
                };
                if loaded.image.width != full_w || loaded.image.height != full_h {
                    let _ = tx.send(StackJobUpdate::Failed(
                        "Full-resolution frame dimensions do not match reference.".to_string(),
                    ));
                    notify();
                    return;
                }
                let warped = pipeline::warp_linear_image(&loaded.image, full_transforms[i], true);
                drop(loaded.image);
                acc.push_frame(&warped, hdr_ratios[i], false);
                drop(warped);
            }
            let (img, _) = acc.finish();
            img
        }
        StackMode::Focus => {
            let mut acc = FocusAccumulator::new(full_w, full_h, req.focus_smoothness);
            acc.push_frame(&ref_loaded.image, ref_idx);
            drop(ref_loaded.image);

            let mut processed_count = 1usize;
            for (i, path) in req.source_paths.iter().enumerate() {
                if i == ref_idx {
                    continue;
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(StackJobUpdate::Cancelled);
                    notify();
                    return;
                }
                processed_count += 1;
                send_progress(
                    format!("Fusing focus frame {processed_count}/{count}…"),
                    count + processed_count - 1,
                    total_steps,
                );
                let loaded = match loader::load_full_raw(path) {
                    Ok(r) => r,
                    Err(err) => {
                        let _ = tx.send(StackJobUpdate::Failed(format!(
                            "Failed to decode {}: {err}",
                            path.display()
                        )));
                        notify();
                        return;
                    }
                };
                if loaded.image.width != full_w || loaded.image.height != full_h {
                    let _ = tx.send(StackJobUpdate::Failed(
                        "Full-resolution frame dimensions do not match reference.".to_string(),
                    ));
                    notify();
                    return;
                }
                let warped = pipeline::warp_linear_image(&loaded.image, full_transforms[i], true);
                drop(loaded.image);
                acc.push_frame(&warped, i);
                drop(warped);
            }
            let (img, _) = acc.finish();
            img
        }
    };

    if cancel.load(Ordering::Relaxed) {
        let _ = tx.send(StackJobUpdate::Cancelled);
        notify();
        return;
    }

    if req.auto_crop && req.auto_align {
        if let Some((x0, y0, cw, ch)) =
            pipeline::common_valid_crop_rect(merged.width, merged.height, &full_transforms)
        {
            merged = pipeline::crop_linear_subrect(&merged, x0, y0, cw, ch);
        }
    }

    // ------------------------------------------------------------------------
    // Pass 3: Resolve effective GPS from reference sidecar and write Linear DNG.
    // ------------------------------------------------------------------------
    send_progress("Writing Linear DNG…".to_string(), count * 2, total_steps);
    let sidecar_gps = sidecar::read_for_image(ref_path)
        .ok()
        .and_then(|(sc, _)| sc.metadata.gps_override);
    let effective_gps = sidecar::resolve_effective_gps(ref_metadata.image.gps, sidecar_gps.as_ref());
    let dng_meta = LinearDngMetadata::from_raw_metadata(&ref_metadata, effective_gps);

    if let Err(err) = dng::write_linear_dng(&req.output_path, &merged, &dng_meta, req.bit_depth) {
        let _ = tx.send(StackJobUpdate::Failed(format!(
            "Failed to write Linear DNG: {err}"
        )));
        notify();
        return;
    }

    let _ = tx.send(StackJobUpdate::Completed {
        mode: req.mode,
        output_path: req.output_path,
        source_paths: req.source_paths,
        group_with_sources: req.group_with_sources,
        open_in_develop: req.open_in_develop,
        elapsed: started.elapsed(),
    });
    notify();
}

/// Unused-safe re-export helper so callers don't need extra imports.
#[allow(dead_code)]
pub fn default_preview_matrix() -> ColorMatrix {
    ColorMatrix::IDENTITY
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_stack_output_name_chains_restack_suffixes_cleanly() {
        let tmp = std::env::temp_dir().join("lowlab_nonexistent_stack_dir_test");
        assert_eq!(
            suggest_stack_output_name(&tmp.join("DSC_0101.NEF"), StackMode::Hdr),
            "DSC_0101-HDR.dng"
        );
        assert_eq!(
            suggest_stack_output_name(&tmp.join("DSC_0101-HDR.dng"), StackMode::Focus),
            "DSC_0101-HDR-Focus.dng"
        );
        assert_eq!(
            suggest_stack_output_name(&tmp.join("DSC_0101-Focus.dng"), StackMode::Hdr),
            "DSC_0101-Focus-HDR.dng"
        );
    }

    #[test]
    fn normalize_dng_filename_appends_extension_and_rejects_separators() {
        assert_eq!(normalize_dng_filename("my_hdr").unwrap(), "my_hdr.dng");
        assert_eq!(normalize_dng_filename("my_hdr.DNG").unwrap(), "my_hdr.DNG");
        assert!(normalize_dng_filename("").is_err());
        assert!(normalize_dng_filename("../evil.dng").is_err());
    }
}
