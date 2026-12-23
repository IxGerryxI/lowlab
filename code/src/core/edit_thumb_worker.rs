//! Background worker for lazy rendering of active-edit Library thumbnails.
//!
//! When a Library tile (or filmstrip item) has a non-neutral active Virtual
//! Edit whose `(path, edit_id, adjustments_hash)` is not yet cached in
//! `edit_thumbnails`, the UI shows the embedded camera base thumbnail
//! immediately and enqueues the photo onto this dedicated low-priority thread.
//!
//! Concurrency & memory rules (AGENTS.md):
//! - Single dedicated thread (`lowlab-edit-thumbs`); zero locks; channels only.
//! - Latest-wins generation clearing: navigating folders or re-querying drops
//!   stale queued work before decoding.
//! - Per-path queue deduplication: flipping edits on the same photo replaces
//!   any older queued render for that path with the latest `(edit_id, hash)`.
//! - Half-size RAW decode (`loader::load_preview`) is downscaled immediately to
//!   `<= 1024 px` in linear light, and the larger half-size buffer is dropped
//!   before Steps 1–5 run. The 1-entry `last_raw` cache is dropped immediately
//!   when the queue empties or the worker is paused so idle RAM is zero.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;

use uuid::Uuid;

use crate::core::lens_db::LensDatabase;
use crate::core::loader::{self, RawMetadata};
use crate::core::settings::{find_camera_default, CameraDefaultRecord};
use crate::core::sidecar::{self, AdjustmentState, ImageSidecar};
use crate::core::thumb_worker::{ThumbImage, THUMB_MAX_DIM};
use crate::pipeline::{self, LinearRgbImage};

/// Long-edge cap for the worker's 1-entry camera-linear cache (gives crisp
/// `<= 256 px` output even after a 4× crop while keeping peak RAM <= ~9 MB).
const MAX_CACHED_RAW_EDGE: usize = 1024;

/// Long-edge cap before Steps 1–5 when the edit has no crop.
const UNCROPPED_WORKING_EDGE: usize = 512;

/// Commands sent from the UI thread to `EditThumbWorker`.
pub enum EditThumbCommand {
    /// Updates the active Library generation, dropping any queued work from
    /// older generations immediately.
    SetGeneration(u64),
    /// Queues a lazy thumbnail render for `(path, edit_id, adjustments_hash)`.
    /// Supersedes any previously queued render for the same `path`.
    Enqueue {
        generation: u64,
        path: PathBuf,
        edit_id: Uuid,
        adjustments_hash: i64,
        in_memory_sidecar: Option<ImageSidecar>,
    },
    /// Supplies the loaded Lensfun XML database so Step 1a lens corrections
    /// match Develop and Export identically.
    SetLensDb(Arc<LensDatabase>),
    /// Supplies configured per-camera defaults.
    SetCameraDefaults(Vec<CameraDefaultRecord>),
    /// Pauses background decoding while Develop, Export, or Stacking are busy.
    /// Drops any retained `last_raw` buffer immediately when paused.
    SetPaused(bool),
    Shutdown,
}

/// Completed thumbnails streamed back to the UI thread.
#[derive(Clone, Debug)]
pub enum EditThumbUpdate {
    Rendered {
        generation: u64,
        path: PathBuf,
        edit_id: Uuid,
        adjustments_hash: i64,
        thumb: ThumbImage,
    },
}

/// Non-blocking handle to the `lowlab-edit-thumbs` background thread.
pub struct EditThumbWorker {
    commands: mpsc::Sender<EditThumbCommand>,
    updates: mpsc::Receiver<EditThumbUpdate>,
    #[cfg(test)]
    thread: Option<thread::JoinHandle<()>>,
}

impl EditThumbWorker {
    /// Spawns the worker thread. `on_update` is called from the worker thread
    /// after each rendered thumbnail is sent (typically `ctx.request_repaint()`).
    pub fn spawn<F>(on_update: F) -> io::Result<Self>
    where
        F: Fn() + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (upd_tx, upd_rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("lowlab-edit-thumbs".to_string())
            .spawn(move || {
                let mut runner = WorkerRunner::new(upd_tx, Box::new(on_update));
                runner.run(cmd_rx);
            })?;
        #[cfg(not(test))]
        let _ = handle;
        Ok(Self {
            commands: cmd_tx,
            updates: upd_rx,
            #[cfg(test)]
            thread: Some(handle),
        })
    }

    pub fn set_generation(&self, generation: u64) {
        let _ = self.commands.send(EditThumbCommand::SetGeneration(generation));
    }

    pub fn enqueue(
        &self,
        generation: u64,
        path: PathBuf,
        edit_id: Uuid,
        adjustments_hash: i64,
        in_memory_sidecar: Option<ImageSidecar>,
    ) {
        let _ = self.commands.send(EditThumbCommand::Enqueue {
            generation,
            path,
            edit_id,
            adjustments_hash,
            in_memory_sidecar,
        });
    }

    pub fn set_lens_db(&self, lens_db: Arc<LensDatabase>) {
        let _ = self.commands.send(EditThumbCommand::SetLensDb(lens_db));
    }

    pub fn set_camera_defaults(&self, defaults: Vec<CameraDefaultRecord>) {
        let _ = self
            .commands
            .send(EditThumbCommand::SetCameraDefaults(defaults));
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.commands.send(EditThumbCommand::SetPaused(paused));
    }

    pub fn drain_updates(&self) -> Vec<EditThumbUpdate> {
        self.updates.try_iter().collect()
    }

    #[cfg(test)]
    pub fn shutdown(mut self) {
        let _ = self.commands.send(EditThumbCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for EditThumbWorker {
    fn drop(&mut self) {
        // Non-blocking shutdown on UI exit (AGENTS.md): send Shutdown and let
        // the worker exit cleanly after its current item.
        let _ = self.commands.send(EditThumbCommand::Shutdown);
        #[cfg(test)]
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct QueuedEditThumb {
    generation: u64,
    path: PathBuf,
    edit_id: Uuid,
    adjustments_hash: i64,
    in_memory_sidecar: Option<ImageSidecar>,
}

struct CachedEditThumbRaw {
    path: PathBuf,
    image: LinearRgbImage,
    metadata: RawMetadata,
}

struct WorkerRunner {
    updates: mpsc::Sender<EditThumbUpdate>,
    on_update: Box<dyn Fn() + Send + 'static>,
    current_generation: u64,
    paused: bool,
    queue: VecDeque<QueuedEditThumb>,
    lens_db: Option<Arc<LensDatabase>>,
    camera_defaults: Vec<CameraDefaultRecord>,
    last_raw: Option<CachedEditThumbRaw>,
}

impl WorkerRunner {
    fn new(
        updates: mpsc::Sender<EditThumbUpdate>,
        on_update: Box<dyn Fn() + Send + 'static>,
    ) -> Self {
        Self {
            updates,
            on_update,
            current_generation: 0,
            paused: false,
            queue: VecDeque::new(),
            lens_db: None,
            camera_defaults: Vec::new(),
            last_raw: None,
        }
    }

    fn run(&mut self, commands: mpsc::Receiver<EditThumbCommand>) {
        loop {
            // Drain all pending commands first so generation bumps, pause
            // toggles, deduplicated re-enqueues, and Shutdown take effect
            // before spending time decoding a RAW.
            if !self.drain_pending_commands(&commands) {
                self.last_raw = None;
                return;
            }

            if self.paused || self.queue.is_empty() {
                // Idle or paused: release any retained RAW immediately so
                // background memory stays at zero (AGENTS.md).
                self.last_raw = None;
                match commands.recv() {
                    Ok(cmd) => {
                        if !self.apply_command(cmd) {
                            return;
                        }
                    }
                    Err(_) => return,
                }
                continue;
            }

            if let Some(job) = self.queue.pop_front() {
                self.process_job(job);
            }

            if self.queue.is_empty() {
                self.last_raw = None;
            }
        }
    }

    fn drain_pending_commands(&mut self, commands: &mpsc::Receiver<EditThumbCommand>) -> bool {
        loop {
            match commands.try_recv() {
                Ok(cmd) => {
                    if !self.apply_command(cmd) {
                        return false;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn apply_command(&mut self, cmd: EditThumbCommand) -> bool {
        match cmd {
            EditThumbCommand::SetGeneration(gen) => {
                if gen > self.current_generation {
                    self.current_generation = gen;
                    self.queue.retain(|job| job.generation >= gen);
                    if self.queue.is_empty() {
                        self.last_raw = None;
                    }
                }
            }
            EditThumbCommand::Enqueue {
                generation,
                path,
                edit_id,
                adjustments_hash,
                in_memory_sidecar,
            } => {
                if adjustments_hash == 0 {
                    return true;
                }
                if generation < self.current_generation {
                    return true;
                }
                if generation > self.current_generation {
                    self.current_generation = generation;
                    self.queue.retain(|job| job.generation >= generation);
                }
                // Per-path deduplication: newest edit key wins.
                self.queue.retain(|job| job.path != path);
                self.queue.push_back(QueuedEditThumb {
                    generation,
                    path,
                    edit_id,
                    adjustments_hash,
                    in_memory_sidecar,
                });
            }
            EditThumbCommand::SetLensDb(db) => {
                self.lens_db = Some(db);
            }
            EditThumbCommand::SetCameraDefaults(defaults) => {
                self.camera_defaults = defaults;
            }
            EditThumbCommand::SetPaused(paused) => {
                self.paused = paused;
                if paused {
                    self.last_raw = None;
                }
            }
            EditThumbCommand::Shutdown => return false,
        }
        true
    }

    fn process_job(&mut self, job: QueuedEditThumb) {
        if job.generation < self.current_generation {
            return;
        }
        if !loader::is_raw_path(&job.path) || !job.path.is_file() {
            return;
        }

        let sidecar = match job.in_memory_sidecar {
            Some(sc) => sc,
            None => match sidecar::read_for_image(&job.path) {
                Ok((sc, true)) => sc,
                _ => return,
            },
        };

        let Some(edit) = sidecar.edits.iter().find(|e| e.id == job.edit_id) else {
            return;
        };
        let actual_hash = edit.adjustments.fingerprint_hash();
        if actual_hash == 0 || actual_hash != job.adjustments_hash {
            return;
        }

        if !self.ensure_raw_loaded(&job.path) {
            return;
        }
        let Some(cached) = self.last_raw.as_ref() else {
            return;
        };

        let mut adjustments = edit.adjustments.clone();
        apply_camera_default_if_needed(
            &mut adjustments,
            &cached.metadata.image.make,
            &cached.metadata.image.model,
            &self.camera_defaults,
        );

        let target_edge = if adjustments.technical.crop.is_neutral() {
            UNCROPPED_WORKING_EDGE
        } else {
            MAX_CACHED_RAW_EDGE
        };
        let working_image = if cached.image.width.max(cached.image.height) > target_edge {
            pipeline::downscale_linear_to_max_edge(&cached.image, target_edge)
        } else {
            cached.image.clone()
        };

        let lens_profile = if adjustments.technical.lens.is_active() {
            self.lens_db.as_ref().and_then(|db| {
                db.resolve_for_shot(
                    &cached.metadata,
                    adjustments.technical.lens.profile_override.as_ref(),
                )
            })
        } else {
            None
        };

        let sensor_clip = (!cached.metadata.is_hdr_float).then_some(cached.metadata.sensor_clip);
        let (rgb8, size) = pipeline::render_full_export_srgb(
            working_image,
            cached.metadata.camera_wb,
            &cached.metadata.camera_to_srgb,
            lens_profile.as_ref(),
            &adjustments,
            Some(THUMB_MAX_DIM),
            sensor_clip,
        );

        if size[0] == 0 || size[1] == 0 {
            return;
        }

        let _ = self.updates.send(EditThumbUpdate::Rendered {
            generation: job.generation,
            path: job.path,
            edit_id: job.edit_id,
            adjustments_hash: actual_hash,
            thumb: ThumbImage { rgb8, size },
        });
        (self.on_update)();
    }

    fn ensure_raw_loaded(&mut self, path: &Path) -> bool {
        if self.last_raw.as_ref().is_some_and(|c| c.path == path) {
            return true;
        }
        // Drop previous cached RAW before decoding the next one so peak RAM
        // never holds two decoded images simultaneously.
        self.last_raw = None;
        let Ok(loaded) = loader::load_preview(path) else {
            return false;
        };
        let image = if loaded.image.width.max(loaded.image.height) > MAX_CACHED_RAW_EDGE {
            pipeline::downscale_linear_to_max_edge(&loaded.image, MAX_CACHED_RAW_EDGE)
        } else {
            loaded.image
        };
        self.last_raw = Some(CachedEditThumbRaw {
            path: path.to_path_buf(),
            image,
            metadata: loaded.metadata,
        });
        true
    }
}

fn apply_camera_default_if_needed(
    adjustments: &mut AdjustmentState,
    make: &str,
    model: &str,
    camera_defaults: &[CameraDefaultRecord],
) {
    if !adjustments.is_neutral() || adjustments.normalization.color_profile_explicit {
        return;
    }
    if let Some(cam_default) = find_camera_default(camera_defaults, make, model) {
        adjustments.normalization.color_profile = cam_default.color_profile;
        adjustments.normalization.wb_range = cam_default.wb_range;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::dng::{self, DngBitDepth, LinearDngMetadata};
    use crate::core::sidecar::{CropState, NormalizationState, TechnicalState};
    use crate::pipeline::ColorMatrix;
    use std::fs;
    use std::time::{Duration, Instant};

    fn fresh_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lowlab-edit-thumb-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes a synthetic floating-point Linear DNG (`640×400`, half-size
    /// `320×200`) whose left half is vivid red and right half is vivid blue so
    /// both monochrome downscaling (`256 px`) and crop renders produce
    /// unmistakable pixel differences.
    fn write_synthetic_dng(path: &Path) {
        let width = 640;
        let height = 400;
        let mut data = vec![0.0f32; width * height * 3];
        for y in 0..height {
            for x in 0..width {
                let idx = (y * width + x) * 3;
                if x < width / 2 {
                    data[idx] = 0.6;
                    data[idx + 1] = 0.05;
                    data[idx + 2] = 0.05;
                } else {
                    data[idx] = 0.05;
                    data[idx + 1] = 0.05;
                    data[idx + 2] = 0.6;
                }
            }
        }
        let img = LinearRgbImage {
            width,
            height,
            data,
        };
        let meta = LinearDngMetadata {
            make: "TestCam".to_string(),
            model: "SyntheticDNG".to_string(),
            lens_make: String::new(),
            lens_name: String::new(),
            captured_at: None,
            camera_wb: [1.0, 1.0, 1.0],
            camera_to_srgb: ColorMatrix::IDENTITY,
            iso_speed: 100,
            shutter: 0.01,
            aperture: 4.0,
            focal_len: 50.0,
            focal_len_35mm_equiv: Some(50),
            focus_distance: None,
            gps: None,
        };
        dng::write_linear_dng(path, &img, &meta, DngBitDepth::Float16).unwrap();
    }

    fn wait_for_one_update(worker: &EditThumbWorker) -> EditThumbUpdate {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let mut updates = worker.drain_updates();
            if !updates.is_empty() {
                return updates.remove(0);
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for EditThumbUpdate");
    }

    #[test]
    fn renders_monochrome_and_cropped_virtual_edits_from_synthetic_dng() {
        let dir = fresh_dir("render");
        let dng_path = dir.join("shot.dng");
        write_synthetic_dng(&dng_path);

        let mut sc = ImageSidecar::new();
        let bw_id = sc.create_edit("B&W".to_string()).unwrap();
        sc.active_edit_mut().unwrap().adjustments.normalization = NormalizationState {
            monochrome: true,
            ..NormalizationState::default()
        };
        let bw_hash = sc.active_edit().unwrap().adjustments.fingerprint_hash();
        assert_ne!(bw_hash, 0);

        let crop_id = sc.create_edit("Blue Crop".to_string()).unwrap();
        sc.active_edit_mut().unwrap().adjustments.technical = TechnicalState {
            crop: CropState {
                left: 0.5,
                top: 0.0,
                right: 1.0,
                bottom: 1.0,
                ..CropState::default()
            },
            ..TechnicalState::default()
        };
        let crop_hash = sc.active_edit().unwrap().adjustments.fingerprint_hash();
        assert_ne!(crop_hash, 0);
        sidecar::write_sidecar(&sidecar::sidecar_path(&dng_path), &sc).unwrap();

        let worker = EditThumbWorker::spawn(|| {}).unwrap();
        worker.set_generation(1);
        worker.enqueue(1, dng_path.clone(), bw_id, bw_hash, None);

        let EditThumbUpdate::Rendered {
            generation,
            path,
            edit_id,
            adjustments_hash,
            thumb,
        } = wait_for_one_update(&worker);
        assert_eq!(generation, 1);
        assert_eq!(path, dng_path);
        assert_eq!(edit_id, bw_id);
        assert_eq!(adjustments_hash, bw_hash);
        assert_eq!(thumb.size[0].max(thumb.size[1]), THUMB_MAX_DIM as usize);
        // Monochrome thumbnail: every pixel has R == G == B (within 1 LSB).
        for px in thumb.rgb8.as_chunks::<3>().0 {
            assert!(px[0].abs_diff(px[1]) <= 1 && px[1].abs_diff(px[2]) <= 1);
        }

        // Now render the right-half blue crop edit.
        worker.enqueue(1, dng_path.clone(), crop_id, crop_hash, None);
        let EditThumbUpdate::Rendered {
            edit_id,
            adjustments_hash,
            thumb: crop_thumb,
            ..
        } = wait_for_one_update(&worker);
        assert_eq!(edit_id, crop_id);
        assert_eq!(adjustments_hash, crop_hash);
        // Cropped 160x200 -> portrait aspect ratio (height > width).
        assert!(crop_thumb.size[1] > crop_thumb.size[0]);
        // Center pixel of right half is strongly blue (B >> R).
        let center = (crop_thumb.size[1] / 2 * crop_thumb.size[0] + crop_thumb.size[0] / 2) * 3;
        assert!(crop_thumb.rgb8[center + 2] > crop_thumb.rgb8[center] + 80);

        worker.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_deduplication_and_generation_cancellation() {
        let dir = fresh_dir("dedup");
        let dng_path = dir.join("shot.dng");
        write_synthetic_dng(&dng_path);

        let mut sc = ImageSidecar::new();
        let edit_a = sc.create_edit("A".to_string()).unwrap();
        sc.active_edit_mut()
            .unwrap()
            .adjustments
            .normalization
            .exposure_ev = 0.5;
        let hash_a = sc.active_edit().unwrap().adjustments.fingerprint_hash();

        let edit_b = sc.create_edit("B".to_string()).unwrap();
        sc.active_edit_mut()
            .unwrap()
            .adjustments
            .normalization
            .exposure_ev = -0.5;
        let hash_b = sc.active_edit().unwrap().adjustments.fingerprint_hash();
        sidecar::write_sidecar(&sidecar::sidecar_path(&dng_path), &sc).unwrap();

        let worker = EditThumbWorker::spawn(|| {}).unwrap();
        // Pause first so we can deterministically queue both A and B.
        worker.set_paused(true);
        worker.set_generation(1);
        worker.enqueue(1, dng_path.clone(), edit_a, hash_a, None);
        // Enqueueing B for the same path must replace A.
        worker.enqueue(1, dng_path.clone(), edit_b, hash_b, None);
        // Generation 2 supersedes generation 1 before unpausing.
        worker.set_generation(2);
        worker.enqueue(2, dng_path.clone(), edit_b, hash_b, Some(sc.clone()));
        worker.set_paused(false);

        let EditThumbUpdate::Rendered {
            generation,
            edit_id,
            adjustments_hash,
            ..
        } = wait_for_one_update(&worker);
        assert_eq!(generation, 2);
        assert_eq!(edit_id, edit_b);
        assert_eq!(adjustments_hash, hash_b);
        // No stale edit_a update should have been produced.
        thread::sleep(Duration::from_millis(50));
        assert!(worker.drain_updates().is_empty());

        worker.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
