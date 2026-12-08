//! Export execution: pure planning plus a background thread that decodes full-
//! resolution images, applies the complete non-destructive 5-step pipeline, and
//! atomically encodes sRGB JPEGs.
//!
//! Business logic stays independent of `egui` (AGENTS.md): the UI passes an
//! optional wake callback (`on_update`) to trigger repaints whenever progress
//! or completion arrives, while polling updates non-blockingly per frame.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;

use crate::core::import::is_safe_subfolder;
use crate::core::lens_db::LensDatabase;
use crate::core::loader;
use crate::core::sidecar::{self, AdjustmentState};
use crate::pipeline;

pub const MIN_JPEG_QUALITY: u8 = 1;
pub const MAX_JPEG_QUALITY: u8 = 100;
pub const DEFAULT_JPEG_QUALITY: u8 = 90;

const MAX_AUTO_RENAME_ATTEMPTS: u32 = 100_000;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How export handles an existing `.jpg` file with the same name at the
/// destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportCollisionPolicy {
    #[default]
    AutoRename,
    Skip,
    Overwrite,
}

impl ExportCollisionPolicy {
    pub fn as_db_value(self) -> &'static str {
        match self {
            Self::AutoRename => "auto_rename",
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
        }
    }

    pub fn parse_db_value(value: &str) -> Option<Self> {
        match value {
            "auto_rename" => Some(Self::AutoRename),
            "skip" => Some(Self::Skip),
            "overwrite" => Some(Self::Overwrite),
            _ => None,
        }
    }
}

/// Output destination and JPEG encoding settings for an export batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportSettings {
    /// Existing parent directory chosen by the user.
    pub dest_folder: PathBuf,
    /// Optional single-component child folder created on export when missing.
    pub subfolder: Option<String>,
    /// JPEG quality in `1..=100`.
    pub jpeg_quality: u8,
    pub collision: ExportCollisionPolicy,
}

impl ExportSettings {
    /// Resolves the final destination directory, rejecting empty/non-directory
    /// bases and path traversal in `subfolder`.
    pub fn destination_folder(&self) -> Result<PathBuf, &'static str> {
        if self.dest_folder.as_os_str().is_empty() || !self.dest_folder.is_dir() {
            return Err("destination folder must be an existing directory");
        }
        match self
            .subfolder
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(subfolder) if is_safe_subfolder(subfolder) => Ok(self.dest_folder.join(subfolder)),
            Some(_) => Err("new subfolder must be one relative folder name"),
            None => Ok(self.dest_folder.clone()),
        }
    }

    pub fn clamped_quality(&self) -> u8 {
        self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY)
    }
}

/// One validated source image scheduled for export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportJob {
    pub source: PathBuf,
    pub target_stem: String,
}

/// Prepared export batch plus any selections skipped up front.
#[derive(Debug)]
pub struct ExportPlan {
    pub jobs: Vec<ExportJob>,
    pub skipped: Vec<(PathBuf, &'static str)>,
}

/// Shared read-only context passed into the background export thread.
#[derive(Default)]
pub struct ExportContext {
    /// Already-loaded Lensfun XML database from `AppState` when available.
    pub lens_db: Option<Arc<LensDatabase>>,
    /// Fallback extra Lensfun XML directory if `lens_db` was not yet ready.
    pub lensfun_extra_dir: Option<PathBuf>,
    /// In-memory active sidecar adjustments overriding disk (avoids reading a
    /// stale sidecar while `SidecarWorker`'s 300 ms debounce is pending).
    pub in_memory_adjustments: HashMap<PathBuf, AdjustmentState>,
}

/// Live updates from the export thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportUpdate {
    Progress {
        done: usize,
        total: usize,
        current_file: String,
    },
    Finished {
        exported: usize,
        skipped: usize,
        failed: usize,
        destination: Option<PathBuf>,
    },
}

/// Handle to a running background export thread. Never joined on drop so UI
/// shutdown remains non-blocking; atomic temp files prevent partial outputs.
pub struct ExportHandle {
    updates: mpsc::Receiver<ExportUpdate>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ExportHandle {
    /// Non-blocking drain of all pending updates (called once per frame).
    pub fn drain_updates(&self) -> Vec<ExportUpdate> {
        self.updates.try_iter().collect()
    }

    /// True once the export thread has exited.
    pub fn is_finished(&self) -> bool {
        self.thread
            .as_ref()
            .map(thread::JoinHandle::is_finished)
            .unwrap_or(true)
    }
}

/// Validates selected files and builds a deterministic export plan.
pub fn plan_export(selected: &[PathBuf], settings: &ExportSettings) -> ExportPlan {
    if let Err(reason) = settings.destination_folder() {
        return ExportPlan {
            jobs: Vec::new(),
            skipped: selected
                .iter()
                .cloned()
                .map(|path| (path, reason))
                .collect(),
        };
    }

    let mut ordered: Vec<PathBuf> = selected.to_vec();
    ordered.sort();
    ordered.dedup();

    let mut jobs = Vec::new();
    let mut skipped = Vec::new();
    for source in ordered {
        if !source.is_file() {
            skipped.push((source, "missing on disk"));
            continue;
        }
        if !loader::is_importable_image(&source) {
            skipped.push((source, "unsupported file type"));
            continue;
        }
        let target_stem = source
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| "export".to_string());
        jobs.push(ExportJob {
            source,
            target_stem,
        });
    }

    ExportPlan { jobs, skipped }
}

/// Spawns the background export thread. `on_update` is invoked after every
/// progress/finished message so the UI can request a repaint without polling.
pub fn run_export(
    plan: ExportPlan,
    settings: ExportSettings,
    context: ExportContext,
    on_update: impl Fn() + Send + 'static,
) -> Result<ExportHandle, io::Error> {
    settings
        .destination_folder()
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
    let (updates_tx, updates_rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("lowlab-export".to_string())
        .spawn(move || execute_export(plan, settings, context, updates_tx, on_update))?;
    Ok(ExportHandle {
        updates: updates_rx,
        thread: Some(thread),
    })
}

/// Formats a one-line footer summary for a completed export batch.
pub fn summarize_export(
    exported: usize,
    skipped: usize,
    failed: usize,
    destination: Option<&Path>,
) -> String {
    let noun = if exported == 1 { "file" } else { "files" };
    let mut text = format!("Exported {exported} {noun}");
    if let Some(destination) = destination {
        text.push_str(&format!(" to {}", destination.display()));
    }
    for (label, count) in [("skipped", skipped), ("failed", failed)] {
        if count > 0 {
            text.push_str(&format!(" — {count} {label}"));
        }
    }
    text
}

enum SingleExportOutcome {
    Exported,
    Skipped,
}

fn execute_export(
    plan: ExportPlan,
    settings: ExportSettings,
    context: ExportContext,
    updates: mpsc::Sender<ExportUpdate>,
    on_update: impl Fn(),
) {
    let total = plan.jobs.len();
    let finish = |exported: usize, skipped: usize, failed: usize, destination: Option<PathBuf>| {
        let _ = updates.send(ExportUpdate::Finished {
            exported,
            skipped,
            failed,
            destination,
        });
        on_update();
    };

    let destination_folder = match settings.destination_folder() {
        Ok(folder) => folder,
        Err(error) => {
            eprintln!("[lowlab] invalid export destination: {error}");
            return finish(0, plan.skipped.len(), total, None);
        }
    };
    if let Err(error) = fs::create_dir_all(&destination_folder) {
        eprintln!(
            "[lowlab] export destination {} unusable: {error}",
            destination_folder.display()
        );
        return finish(0, plan.skipped.len(), total, None);
    }

    let mut lens_db = context.lens_db;
    let mut exported = 0usize;
    let mut skipped = plan.skipped.len();
    let mut failed = 0usize;

    for (index, job) in plan.jobs.into_iter().enumerate() {
        let current_file = display_file_name(&job.source);
        // Report start before heavy full-res decoding so the UI shows the active
        // filename immediately.
        let _ = updates.send(ExportUpdate::Progress {
            done: index,
            total,
            current_file: current_file.clone(),
        });
        on_update();

        match export_single_job(
            &job,
            &destination_folder,
            &settings,
            &mut lens_db,
            context.lensfun_extra_dir.as_deref(),
            &context.in_memory_adjustments,
        ) {
            Ok(SingleExportOutcome::Exported) => exported += 1,
            Ok(SingleExportOutcome::Skipped) => skipped += 1,
            Err(error) => {
                failed += 1;
                eprintln!(
                    "[lowlab] failed to export {}: {error}",
                    job.source.display()
                );
            }
        }

        let _ = updates.send(ExportUpdate::Progress {
            done: index + 1,
            total,
            current_file,
        });
        on_update();
    }

    finish(exported, skipped, failed, Some(destination_folder));
}

fn export_single_job(
    job: &ExportJob,
    destination_folder: &Path,
    settings: &ExportSettings,
    lens_db: &mut Option<Arc<LensDatabase>>,
    lensfun_extra_dir: Option<&Path>,
    in_memory_adjustments: &HashMap<PathBuf, AdjustmentState>,
) -> Result<SingleExportOutcome, String> {
    let base_target = destination_folder.join(format!("{}.jpg", job.target_stem));

    // Fast-path collision & safety checks before spending seconds decoding a RAW.
    match settings.collision {
        ExportCollisionPolicy::Skip if base_target.exists() => {
            return Ok(SingleExportOutcome::Skipped);
        }
        ExportCollisionPolicy::Overwrite
            if paths_refer_to_same_file(&job.source, &base_target) =>
        {
            return Err("refusing to overwrite source image".to_string());
        }
        ExportCollisionPolicy::AutoRename
        | ExportCollisionPolicy::Skip
        | ExportCollisionPolicy::Overwrite => {}
    }

    let (rgb8, size) = if loader::is_raw_path(&job.source) {
        let adjustments = resolve_adjustments(&job.source, in_memory_adjustments)?;
        let loaded = loader::load_full_raw(&job.source).map_err(|error| error.to_string())?;
        let lens_profile = if adjustments.technical.lens.is_active() {
            let db = lens_db.get_or_insert_with(|| {
                Arc::new(LensDatabase::load_with_extra_dir(lensfun_extra_dir))
            });
            db.resolve_for_shot(
                &loaded.metadata,
                adjustments.technical.lens.profile_override.as_ref(),
            )
        } else {
            None
        };
        pipeline::render_full_export_srgb(
            loaded.image,
            loaded.metadata.camera_wb,
            &loaded.metadata.camera_to_srgb,
            lens_profile.as_ref(),
            &adjustments,
        )
    } else {
        let decoded = loader::load_display_image_with_metadata(&job.source, false)
            .map_err(|error| error.to_string())?;
        let size = [decoded.width as usize, decoded.height as usize];
        (decoded.rgb8, size)
    };

    let width = u32::try_from(size[0]).map_err(|_| "image width exceeds u32".to_string())?;
    let height = u32::try_from(size[1]).map_err(|_| "image height exceeds u32".to_string())?;
    if width == 0 || height == 0 {
        return Err("decoded image has zero dimensions".to_string());
    }

    let tmp_path = write_jpeg_temp_file(
        destination_folder,
        &rgb8,
        width,
        height,
        settings.clamped_quality(),
    )?;
    drop(rgb8);

    match commit_temp_jpeg(
        &tmp_path,
        &job.source,
        destination_folder,
        &job.target_stem,
        settings.collision,
    ) {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            remove_if_present(&tmp_path);
            Err(error)
        }
    }
}

fn resolve_adjustments(
    source: &Path,
    in_memory_adjustments: &HashMap<PathBuf, AdjustmentState>,
) -> Result<AdjustmentState, String> {
    if let Some(adjustments) = in_memory_adjustments.get(source) {
        return Ok(adjustments.clone());
    }
    let (sidecar, _exists) = sidecar::read_for_image(source)
        .map_err(|error| format!("failed to read sidecar: {error}"))?;
    Ok(sidecar
        .active_edit()
        .map(|edit| edit.adjustments.clone())
        .unwrap_or_default())
}

fn write_jpeg_temp_file(
    destination_folder: &Path,
    rgb8: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<PathBuf, String> {
    let pid = std::process::id();
    let mut tmp_path = None;
    let mut file = None;
    for _ in 0..64 {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = destination_folder.join(format!(".lowlab-export-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(opened) => {
                tmp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "could not create temporary file in {}: {error}",
                    destination_folder.display()
                ));
            }
        }
    }
    let (Some(tmp_path), Some(file)) = (tmp_path, file) else {
        return Err("could not allocate temporary export file".to_string());
    };

    let encode_result = (|| -> Result<(), String> {
        let mut writer = BufWriter::new(file);
        let mut encoder = JpegEncoder::new_with_quality(&mut writer, quality);
        encoder
            .encode(rgb8, width, height, ExtendedColorType::Rgb8)
            .map_err(|error| format!("JPEG encoding failed: {error}"))?;
        let file = writer
            .into_inner()
            .map_err(|error| format!("flush failed: {}", error.error()))?;
        file.sync_all()
            .map_err(|error| format!("sync failed: {error}"))?;
        Ok(())
    })();

    if let Err(error) = encode_result {
        remove_if_present(&tmp_path);
        return Err(error);
    }
    Ok(tmp_path)
}

fn commit_temp_jpeg(
    tmp_path: &Path,
    source: &Path,
    destination_folder: &Path,
    target_stem: &str,
    collision: ExportCollisionPolicy,
) -> Result<SingleExportOutcome, String> {
    let base_target = destination_folder.join(format!("{target_stem}.jpg"));
    match collision {
        ExportCollisionPolicy::Overwrite => {
            if paths_refer_to_same_file(source, &base_target) {
                return Err("refusing to overwrite source image".to_string());
            }
            fs::rename(tmp_path, &base_target)
                .map_err(|error| format!("could not write {}: {error}", base_target.display()))?;
            Ok(SingleExportOutcome::Exported)
        }
        ExportCollisionPolicy::Skip => match link_or_rename_no_clobber(tmp_path, &base_target) {
            Ok(true) => Ok(SingleExportOutcome::Exported),
            Ok(false) => {
                remove_if_present(tmp_path);
                Ok(SingleExportOutcome::Skipped)
            }
            Err(error) => Err(format!(
                "could not write {}: {error}",
                base_target.display()
            )),
        },
        ExportCollisionPolicy::AutoRename => {
            for suffix in 0..MAX_AUTO_RENAME_ATTEMPTS {
                let candidate = if suffix == 0 {
                    base_target.clone()
                } else {
                    destination_folder.join(format!("{target_stem}_{suffix}.jpg"))
                };
                match link_or_rename_no_clobber(tmp_path, &candidate) {
                    Ok(true) => return Ok(SingleExportOutcome::Exported),
                    Ok(false) => continue,
                    Err(error) => {
                        return Err(format!(
                            "could not write {}: {error}",
                            candidate.display()
                        ));
                    }
                }
            }
            Err(format!(
                "too many colliding filenames for {target_stem}.jpg"
            ))
        }
    }
}

/// Atomically publishes `tmp_path` to `target` without overwriting an existing
/// file. Returns `Ok(true)` if published, `Ok(false)` if `target` already exists.
fn link_or_rename_no_clobber(tmp_path: &Path, target: &Path) -> io::Result<bool> {
    if target.exists() {
        return Ok(false);
    }
    match fs::hard_link(tmp_path, target) {
        Ok(()) => {
            remove_if_present(tmp_path);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        // Filesystems without hard-link support (e.g. FAT32/exFAT) fall back
        // to checking non-existence and renaming.
        Err(_) => {
            if target.exists() {
                return Ok(false);
            }
            fs::rename(tmp_path, target)?;
            Ok(true)
        }
    }
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn display_file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn remove_if_present(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != io::ErrorKind::NotFound {
            eprintln!(
                "[lowlab] could not remove temporary export {}: {error}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lowlab-export-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        dir
    }

    fn write_test_png(path: &Path, width: u32, height: u32) {
        let mut img = image::RgbImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            let r = ((x * 255) / width.max(1)) as u8;
            let g = ((y * 255) / height.max(1)) as u8;
            let b = (((x + y) * 127) / (width + height).max(1)) as u8;
            *pixel = image::Rgb([r, g, b]);
        }
        img.save(path)
            .unwrap_or_else(|error| panic!("failed to write test png: {error}"));
    }

    fn wait_for_finish(handle: &ExportHandle) -> (Vec<ExportUpdate>, ExportUpdate) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut all = Vec::new();
        loop {
            for update in handle.drain_updates() {
                let is_done = matches!(update, ExportUpdate::Finished { .. });
                all.push(update.clone());
                if is_done {
                    return (all, update);
                }
            }
            assert!(Instant::now() < deadline, "export did not finish in time");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn destination_folder_validates_base_and_subfolder() {
        let base = temp_dir("dest");
        let valid = ExportSettings {
            dest_folder: base.clone(),
            subfolder: Some("web-export".to_string()),
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            collision: ExportCollisionPolicy::AutoRename,
        };
        assert_eq!(valid.destination_folder().unwrap(), base.join("web-export"));

        let blank_sub = ExportSettings {
            subfolder: Some("   ".to_string()),
            ..valid.clone()
        };
        assert_eq!(blank_sub.destination_folder().unwrap(), base);

        for unsafe_sub in ["..", ".", "../escape", "a/b", "a\\b"] {
            let bad = ExportSettings {
                subfolder: Some(unsafe_sub.to_string()),
                ..valid.clone()
            };
            assert!(bad.destination_folder().is_err(), "accepted {unsafe_sub:?}");
        }

        let missing_base = ExportSettings {
            dest_folder: base.join("does-not-exist"),
            subfolder: None,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            collision: ExportCollisionPolicy::AutoRename,
        };
        assert!(missing_base.destination_folder().is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn plan_export_filters_missing_and_non_images_and_dedups() {
        let src = temp_dir("plan-src");
        let dst = temp_dir("plan-dst");
        let img = src.join("frame.png");
        let txt = src.join("notes.txt");
        let missing = src.join("missing.nef");
        write_test_png(&img, 8, 6);
        fs::write(&txt, b"hello").unwrap();

        let settings = ExportSettings {
            dest_folder: dst.clone(),
            subfolder: None,
            jpeg_quality: 90,
            collision: ExportCollisionPolicy::AutoRename,
        };
        let plan = plan_export(&[img.clone(), img.clone(), txt.clone(), missing.clone()], &settings);
        assert_eq!(
            plan.jobs,
            vec![ExportJob {
                source: img,
                target_stem: "frame".to_string(),
            }]
        );
        assert_eq!(plan.skipped.len(), 2);

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn auto_rename_handles_existing_files_and_duplicate_stems_across_folders() {
        let src_a = temp_dir("rename-a");
        let src_b = temp_dir("rename-b");
        let dst = temp_dir("rename-dst");
        let a = src_a.join("shot.png");
        let b = src_b.join("shot.png");
        write_test_png(&a, 24, 16);
        write_test_png(&b, 16, 24);
        fs::write(dst.join("shot.jpg"), b"existing").unwrap();

        let settings = ExportSettings {
            dest_folder: dst.clone(),
            subfolder: None,
            jpeg_quality: 88,
            collision: ExportCollisionPolicy::AutoRename,
        };
        let plan = plan_export(&[a, b], &settings);
        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_clone = Arc::clone(&wake_count);
        let handle = run_export(plan, settings, ExportContext::default(), move || {
            wake_clone.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();

        let (updates, finished) = wait_for_finish(&handle);
        assert!(wake_count.load(Ordering::Relaxed) >= updates.len());
        assert_eq!(
            finished,
            ExportUpdate::Finished {
                exported: 2,
                skipped: 0,
                failed: 0,
                destination: Some(dst.clone()),
            }
        );

        // Original file untouched; two new auto-renamed JPEGs written.
        assert_eq!(fs::read(dst.join("shot.jpg")).unwrap(), b"existing");
        let out_1 = image::open(dst.join("shot_1.jpg")).unwrap();
        let out_2 = image::open(dst.join("shot_2.jpg")).unwrap();
        assert_ne!((out_1.width(), out_1.height()), (out_2.width(), out_2.height()));

        let _ = fs::remove_dir_all(&src_a);
        let _ = fs::remove_dir_all(&src_b);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn skip_policy_leaves_existing_file_untouched() {
        let src = temp_dir("skip-src");
        let dst = temp_dir("skip-dst");
        let img = src.join("keep.png");
        write_test_png(&img, 20, 20);
        fs::write(dst.join("keep.jpg"), b"do-not-touch").unwrap();

        let settings = ExportSettings {
            dest_folder: dst.clone(),
            subfolder: None,
            jpeg_quality: 90,
            collision: ExportCollisionPolicy::Skip,
        };
        let plan = plan_export(&[img], &settings);
        let handle = run_export(plan, settings, ExportContext::default(), || {}).unwrap();
        let (_, finished) = wait_for_finish(&handle);

        assert_eq!(
            finished,
            ExportUpdate::Finished {
                exported: 0,
                skipped: 1,
                failed: 0,
                destination: Some(dst.clone()),
            }
        );
        assert_eq!(fs::read(dst.join("keep.jpg")).unwrap(), b"do-not-touch");

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn overwrite_replaces_target_but_refuses_to_overwrite_source_file() {
        let src = temp_dir("ow-src");
        let dst = temp_dir("ow-dst");
        let img = src.join("photo.png");
        write_test_png(&img, 32, 24);
        fs::write(dst.join("photo.jpg"), b"stale").unwrap();

        let settings = ExportSettings {
            dest_folder: dst.clone(),
            subfolder: None,
            jpeg_quality: 92,
            collision: ExportCollisionPolicy::Overwrite,
        };
        let plan = plan_export(&[img], &settings);
        let handle = run_export(plan, settings, ExportContext::default(), || {}).unwrap();
        let (_, finished) = wait_for_finish(&handle);
        assert_eq!(
            finished,
            ExportUpdate::Finished {
                exported: 1,
                skipped: 0,
                failed: 0,
                destination: Some(dst.clone()),
            }
        );
        let overwritten = image::open(dst.join("photo.jpg")).unwrap();
        assert_eq!((overwritten.width(), overwritten.height()), (32, 24));

        // Now try overwriting a JPEG source file with itself -> must fail safely.
        let self_source = dst.join("photo.jpg");
        let original_bytes = fs::read(&self_source).unwrap();
        let self_settings = ExportSettings {
            dest_folder: dst.clone(),
            subfolder: None,
            jpeg_quality: 50,
            collision: ExportCollisionPolicy::Overwrite,
        };
        let plan = plan_export(std::slice::from_ref(&self_source), &self_settings);
        let handle = run_export(plan, self_settings, ExportContext::default(), || {}).unwrap();
        let (_, finished) = wait_for_finish(&handle);
        assert_eq!(
            finished,
            ExportUpdate::Finished {
                exported: 0,
                skipped: 0,
                failed: 1,
                destination: Some(dst.clone()),
            }
        );
        assert_eq!(fs::read(&self_source).unwrap(), original_bytes);

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn jpeg_quality_slider_changes_output_file_size() {
        let src = temp_dir("qual-src");
        let dst = temp_dir("qual-dst");
        let img = src.join("gradient.png");
        write_test_png(&img, 128, 128);

        let low = ExportSettings {
            dest_folder: dst.clone(),
            subfolder: Some("low".to_string()),
            jpeg_quality: 25,
            collision: ExportCollisionPolicy::Overwrite,
        };
        let high = ExportSettings {
            dest_folder: dst.clone(),
            subfolder: Some("high".to_string()),
            jpeg_quality: 96,
            collision: ExportCollisionPolicy::Overwrite,
        };

        let h_low = run_export(
            plan_export(std::slice::from_ref(&img), &low),
            low,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        wait_for_finish(&h_low);

        let h_high = run_export(
            plan_export(std::slice::from_ref(&img), &high),
            high,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        wait_for_finish(&h_high);

        let low_size = fs::metadata(dst.join("low/gradient.jpg")).unwrap().len();
        let high_size = fs::metadata(dst.join("high/gradient.jpg")).unwrap().len();
        assert!(
            high_size > low_size,
            "expected q96 ({high_size} B) > q25 ({low_size} B)"
        );

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn summarize_export_formats_counts_and_destination() {
        assert_eq!(
            summarize_export(1, 0, 0, Some(Path::new("/out"))),
            "Exported 1 file to /out"
        );
        assert_eq!(
            summarize_export(3, 1, 2, Some(Path::new("/out/web"))),
            "Exported 3 files to /out/web — 1 skipped — 2 failed"
        );
    }
}
