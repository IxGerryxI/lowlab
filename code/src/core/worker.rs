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
//!     4. `scratch` (reused `Vec<f32>` buffer across Steps 2–5 renders)
//! - Latest-wins: when requests pile up while the worker is busy, superseded
//!   requests are dropped (and same-path `RenderAdjustments` fold directly
//!   into a pending `OpenFile`) before work is spent on them.

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::lens_db::LensDatabase;
use crate::core::loader::{self, LoadedContent, RawMetadata};
use crate::core::sidecar::{
    AdjustmentState, BlemishSpot, LensCorrectionState, TechnicalState,
};
use crate::pipeline::{self, Histogram, LinearRgbImage};

/// Controls whether Step 1 slices to the crop rectangle (`Final`) or renders
/// the full oriented + straightened canvas for 60 FPS interactive crop editing
/// (`CropPreview`). Never persisted in sidecars.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderMode {
    #[default]
    Final,
    CropPreview,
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
    },
    ReloadLensDb {
        extra_dir: Option<PathBuf>,
    },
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

/// Canonical cache key for the full Step 1 output (`post_step1`).
/// Ignores UI-only crop aspect-ratio lock preferences, ignores crop rectangle
/// bounds in `CropPreview` mode, and ignores disabled lens sub-toggles.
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
    /// Reused across Steps 2–5 slider renders to avoid per-drag heap churn.
    scratch: Vec<f32>,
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
        } else if working.is_none() && self.post_lens.is_some() {
            // Only lens ran, and it is stored in `post_lens`: move it to
            // `post_step1` and clear `post_lens` to avoid holding two copies.
            if let Some(cached_lens) = self.post_lens.take() {
                working = Some(cached_lens.image);
            }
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
        mode: RenderMode,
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
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn spawn() -> Result<Self, std::io::Error> {
        Self::spawn_with_lensfun_dir(None)
    }

    pub fn spawn_with_lensfun_dir(extra_dir: Option<PathBuf>) -> Result<Self, std::io::Error> {
        let (request_tx, request_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("lowlab-decode".to_string())
            .spawn(move || worker_loop(request_rx, response_tx, extra_dir))?;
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
) {
    let mut lens_db = Arc::new(LensDatabase::load_with_extra_dir(
        initial_extra_lensfun_dir.as_deref(),
    ));
    let _ = responses.send(WorkerResponse::LensDbReady(Arc::clone(&lens_db)));

    let mut cached_raw: Option<CachedRaw> = None;

    while let Ok(request) = requests.recv() {
        let mut pending_reload: Option<Option<PathBuf>> = None;
        let initial = match request {
            WorkerRequest::Shutdown => return,
            WorkerRequest::ReloadLensDb { extra_dir } => {
                pending_reload = Some(extra_dir);
                None
            }
            WorkerRequest::OpenFile {
                generation,
                path,
                adjustment_state,
            } => Some(PendingWork::Open {
                generation,
                path,
                adjustment_state,
            }),
            WorkerRequest::RenderAdjustments {
                generation,
                path,
                adjustment_state,
                mode,
            } => Some(PendingWork::Render {
                generation,
                path,
                adjustment_state,
                mode,
            }),
        };

        // Latest-wins: absorb requests that queued up while busy; always apply
        // any queued Lensfun reload before executing the newest render/open.
        let Some((work, reload)) = drain_to_latest(&requests, initial, pending_reload) else {
            return; // Shutdown superseded the pending work
        };

        if let Some(extra_dir) = reload {
            lens_db = Arc::new(LensDatabase::load_with_extra_dir(extra_dir.as_deref()));
            if let Some(raw) = cached_raw.as_mut() {
                raw.post_lens = None;
                raw.post_step1 = None;
            }
            let _ = responses.send(WorkerResponse::LensDbReady(Arc::clone(&lens_db)));
        }

        match work {
            Some(PendingWork::Open {
                generation,
                path,
                adjustment_state,
            }) => {
                process_open_file(
                    &lens_db,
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
                mode,
            }) => {
                process_render_adjustments(
                    &lens_db,
                    &mut cached_raw,
                    &responses,
                    generation,
                    &path,
                    adjustment_state,
                    mode,
                );
            }
            None => {}
        }
    }
}

/// Consumes queued requests, keeping only the newest effective work item and
/// any latest `ReloadLensDb` request. Returns `None` if a Shutdown request was
/// among them.
fn drain_to_latest(
    requests: &mpsc::Receiver<WorkerRequest>,
    mut pending: Option<PendingWork>,
    mut pending_reload: Option<Option<PathBuf>>,
) -> Option<(Option<PendingWork>, Option<Option<PathBuf>>)> {
    while let Ok(next) = requests.try_recv() {
        match next {
            WorkerRequest::Shutdown => return None,
            WorkerRequest::ReloadLensDb { extra_dir } => {
                pending_reload = Some(extra_dir);
            }
            WorkerRequest::OpenFile {
                generation,
                path,
                adjustment_state,
            } => {
                pending = Some(PendingWork::Open {
                    generation,
                    path,
                    adjustment_state,
                });
            }
            WorkerRequest::RenderAdjustments {
                generation,
                path,
                adjustment_state,
                mode,
            } => {
                // If an OpenFile for the same path is still queued and this is
                // a Final render, fold the newer adjustment state directly into
                // it to avoid a second pass.
                if mode == RenderMode::Final {
                    if let Some(PendingWork::Open {
                        path: ref open_path,
                        ..
                    }) = pending
                    {
                        if *open_path == path {
                            pending = Some(PendingWork::Open {
                                generation,
                                path,
                                adjustment_state,
                            });
                            continue;
                        }
                    }
                }
                pending = Some(PendingWork::Render {
                    generation,
                    path,
                    adjustment_state,
                    mode,
                });
            }
        }
    }
    Some((pending, pending_reload))
}

fn process_open_file(
    lens_db: &LensDatabase,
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
                scratch,
            };

            let (preview_rgb, preview_size, applied_lens_label) =
                render_from_cached_raw(&mut raw_cache, lens_db, &adjustment_state, RenderMode::Final);
            let histogram = Histogram::from_srgb_rgb8(&preview_rgb);

            *cached_raw = Some(raw_cache);

            LoadedContent::Raw {
                path: loaded_path,
                metadata,
                preview_rgb,
                preview_size,
                pre_crop_size,
                applied_lens_label,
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
    lens_db: &LensDatabase,
    cached_raw: &mut Option<CachedRaw>,
    responses: &mpsc::Sender<WorkerResponse>,
    generation: u64,
    path: &Path,
    adjustment_state: AdjustmentState,
    mode: RenderMode,
) {
    if let Some(cached) = cached_raw.as_mut().filter(|raw| raw.path == path) {
        let started = Instant::now();
        let (preview_rgb, preview_size, applied_lens_label) =
            render_from_cached_raw(cached, lens_db, &adjustment_state, mode);
        let histogram = Box::new(Histogram::from_srgb_rgb8(&preview_rgb));
        let _ = responses.send(WorkerResponse::Rendered {
            generation,
            path: cached.path.clone(),
            render_time: started.elapsed(),
            adjustment_state,
            preview_rgb,
            preview_size,
            applied_lens_label,
            histogram,
        });
        return;
    }

    // Cache miss: only RAW files participate in the adjustment pipeline.
    if loader::is_raw_path(path) {
        process_open_file(lens_db, cached_raw, responses, generation, path, adjustment_state);
    }
}

fn render_from_cached_raw(
    cached: &mut CachedRaw,
    lens_db: &LensDatabase,
    adjustment_state: &AdjustmentState,
    mode: RenderMode,
) -> (Vec<u8>, [usize; 2], Option<String>) {
    let camera_wb = cached.metadata.camera_wb;
    let color_matrix = cached.metadata.camera_to_srgb;
    let mut scratch = std::mem::take(&mut cached.scratch);

    cached.ensure_post_step1(lens_db, &adjustment_state.technical, mode);
    let (post_step1, applied_lens_label) = cached.post_step1_image();
    let preview_size = [post_step1.width, post_step1.height];
    let preview_rgb = pipeline::render_post_step1_into(
        post_step1,
        &mut scratch,
        camera_wb,
        &color_matrix,
        adjustment_state,
    );

    cached.scratch = scratch;
    (preview_rgb, preview_size, applied_lens_label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::loader::ImageMetadata;
    use crate::core::sidecar::{
        BlemishMode, ColorGradingState, CropAspectRatio, CropState, NormalizationState,
    };
    use crate::pipeline::ColorMatrix;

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
            mode: RenderMode::Final,
        })
        .unwrap();
        let folded = drain_to_latest(&rx, Some(initial), None);
        assert_eq!(
            folded,
            Some((
                Some(PendingWork::Open {
                    generation: 2,
                    path: path.clone(),
                    adjustment_state: edited.clone(),
                }),
                None,
            ))
        );

        // Rapid burst of RenderAdjustments collapses to only the newest one.
        let burst_start = PendingWork::Render {
            generation: 3,
            path: path.clone(),
            adjustment_state: AdjustmentState::default(),
            mode: RenderMode::Final,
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
        };
        tx.send(WorkerRequest::RenderAdjustments {
            generation: 5,
            path: path.clone(),
            adjustment_state: final_adj.clone(),
            mode: RenderMode::Final,
        })
        .unwrap();
        assert_eq!(
            drain_to_latest(&rx, Some(burst_start), None),
            Some((
                Some(PendingWork::Render {
                    generation: 5,
                    path,
                    adjustment_state: final_adj,
                    mode: RenderMode::Final,
                }),
                None,
            ))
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
            gps: None,
        };
        let mut cached = CachedRaw {
            path: PathBuf::from("test.NEF"),
            metadata,
            preview_base,
            post_lens: None,
            post_step1: None,
            scratch: Vec::new(),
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

        let (_, size1, _) = render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final);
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
        let (_, size2, _) = render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final);
        assert_eq!(size2, [16, 10]);
        let ptr_after_step2 = cached
            .post_step1
            .as_ref()
            .and_then(|c| c.image.as_ref())
            .map(|img| img.data.as_ptr())
            .unwrap();
        assert_eq!(ptr_after_first, ptr_after_step2);

        // Switching to CropPreview bypasses the crop rect (full 20x10 canvas).
        let (_, size_preview, _) =
            render_from_cached_raw(&mut cached, &db, &adj, RenderMode::CropPreview);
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
        let (_, size_spot, _) = render_from_cached_raw(&mut cached, &db, &adj, RenderMode::Final);
        assert_eq!(size_spot, [16, 10]);
        assert!(cached.post_step1.as_ref().unwrap().image.is_some());
    }
}
