//! Export execution: pure planning plus a background thread that decodes full-
//! resolution images, applies the complete non-destructive 5-step pipeline,
//! optionally resizes, embeds filtered EXIF/DPI metadata, and atomically
//! encodes sRGB JPEGs.
//!
//! Business logic stays independent of `egui` (AGENTS.md): the UI passes an
//! optional wake callback (`on_update`) to trigger repaints whenever progress
//! or completion arrives, while polling updates non-blockingly per frame.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use image::codecs::jpeg::{JpegEncoder, PixelDensity};
use image::imageops::FilterType;
use image::{ExtendedColorType, ImageEncoder, RgbImage};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::export_metadata;
use crate::core::import::is_safe_subfolder;
use crate::core::lens_db::LensDatabase;
use crate::core::loader;
use crate::core::settings::{find_camera_default, CameraDefaultRecord};
use crate::core::sidecar::{self, AdjustmentState, GpsOverride, ImageSidecar, VirtualEdit};
use crate::pipeline;

pub const MIN_JPEG_QUALITY: u8 = 1;
pub const MAX_JPEG_QUALITY: u8 = 100;
pub const DEFAULT_JPEG_QUALITY: u8 = 90;

pub const MIN_MAX_LONG_EDGE: u32 = 100;
pub const MAX_MAX_LONG_EDGE: u32 = 20_000;
pub const DEFAULT_RESIZE_LONG_EDGE: u32 = 2048;

pub const MIN_EXPORT_DPI: u16 = 1;
pub const MAX_EXPORT_DPI: u16 = 9999;

const MAX_AUTO_RENAME_ATTEMPTS: u32 = 100_000;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How export handles an existing `.jpg` file with the same name at the
/// destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// Where exported JPEGs are written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ExportDestination {
    /// Export every selected image into one user-chosen existing directory.
    Folder { path: PathBuf },
    /// Export each selected image into its own source parent directory.
    SameAsOriginal,
}

/// Output destination, sizing, metadata, and JPEG encoding settings for an
/// export batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportSettings {
    pub destination: ExportDestination,
    /// Optional single-component child folder created on export when missing.
    /// Applies beneath `Folder { path }` or beneath each file's parent folder
    /// when `SameAsOriginal` is active.
    pub subfolder: Option<String>,
    /// JPEG quality in `1..=100`.
    pub jpeg_quality: u8,
    /// Optional maximum long edge in pixels (never upscales). `None` = full res.
    pub max_long_edge: Option<u32>,
    /// Optional JFIF/EXIF pixel density in DPI (`1..=9999`).
    pub dpi: Option<u16>,
    /// When true, omits all EXIF metadata from exported JPEGs.
    pub remove_metadata: bool,
    /// When true, strips GPS EXIF tags while keeping camera/lens/exposure EXIF.
    /// Implied when `remove_metadata` is true.
    pub remove_gps: bool,
    pub collision: ExportCollisionPolicy,
}

impl ExportSettings {
    /// Validates the batch-level destination and optional subfolder.
    pub fn validate(&self) -> Result<(), &'static str> {
        if let ExportDestination::Folder { path } = &self.destination {
            if path.as_os_str().is_empty() || !path.is_dir() {
                return Err("destination folder must be an existing directory");
            }
        }
        let _ = self.validated_subfolder()?;
        Ok(())
    }

    /// Returns the trimmed subfolder name when present, rejecting path traversal.
    pub fn validated_subfolder(&self) -> Result<Option<&str>, &'static str> {
        match self
            .subfolder
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(subfolder) if is_safe_subfolder(subfolder) => Ok(Some(subfolder)),
            Some(_) => Err("new subfolder must be one relative folder name"),
            None => Ok(None),
        }
    }

    /// Resolves the final single destination directory when `ExportDestination::Folder`
    /// is selected. Returns `Ok(None)` when `SameAsOriginal` is active.
    pub fn single_destination_folder(&self) -> Result<Option<PathBuf>, &'static str> {
        self.validate()?;
        let sub = self.validated_subfolder()?;
        match &self.destination {
            ExportDestination::Folder { path } => Ok(Some(match sub {
                Some(subfolder) => path.join(subfolder),
                None => path.clone(),
            })),
            ExportDestination::SameAsOriginal => Ok(None),
        }
    }

    /// Resolves the concrete output directory for one source image.
    pub fn destination_for_source(&self, source: &Path) -> Result<PathBuf, &'static str> {
        self.validate()?;
        let sub = self.validated_subfolder()?;
        let base = match &self.destination {
            ExportDestination::Folder { path } => path.as_path(),
            ExportDestination::SameAsOriginal => {
                let parent = source
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
                    .ok_or("source image has no accessible parent folder")?;
                parent
            }
        };
        Ok(match sub {
            Some(subfolder) => base.join(subfolder),
            None => base.to_path_buf(),
        })
    }

    pub fn clamped_quality(&self) -> u8 {
        self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY)
    }

    pub fn clamped_max_long_edge(&self) -> Option<u32> {
        self.max_long_edge
            .map(|px| px.clamp(MIN_MAX_LONG_EDGE, MAX_MAX_LONG_EDGE))
    }

    pub fn clamped_dpi(&self) -> Option<u16> {
        self.dpi.map(|d| d.clamp(MIN_EXPORT_DPI, MAX_EXPORT_DPI))
    }

    pub fn effective_remove_gps(&self) -> bool {
        self.remove_metadata || self.remove_gps
    }
}

/// Destination summary attached to a finished export batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportFinishedDestination {
    Single(PathBuf),
    OriginalFolders { subfolder: Option<String> },
}

/// One source photo and the specific Virtual Edit IDs to export from it.
/// An empty `edit_ids` list exports the photo's active Virtual Edit (used for
/// single-edit photos and non-RAW display images).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportTarget {
    pub source: PathBuf,
    pub edit_ids: Vec<Uuid>,
}

/// One validated source image scheduled for export (potentially yielding
/// multiple output JPEGs when multiple Virtual Edits are selected).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportJob {
    pub source: PathBuf,
    pub target_stem: String,
    pub edit_ids: Vec<Uuid>,
}

/// Prepared export batch plus any selections skipped up front.
#[derive(Debug)]
pub struct ExportPlan {
    pub jobs: Vec<ExportJob>,
    pub skipped: Vec<(PathBuf, &'static str)>,
}

impl ExportPlan {
    /// Total output files expected across all planned jobs (counting each
    /// selected Virtual Edit separately).
    pub fn total_outputs(&self) -> usize {
        self.jobs
            .iter()
            .map(|job| job.edit_ids.len().max(1))
            .sum()
    }
}

/// Shared read-only context passed into the background export thread.
#[derive(Default)]
pub struct ExportContext {
    /// Already-loaded Lensfun XML database from `AppState` when available.
    pub lens_db: Option<Arc<LensDatabase>>,
    /// Fallback extra Lensfun XML directory if `lens_db` was not yet ready.
    pub lensfun_extra_dir: Option<PathBuf>,
    /// In-memory sidecar snapshots overriding disk (avoids reading stale edits
    /// while `SidecarWorker`'s 300 ms debounce is pending).
    pub in_memory_sidecars: HashMap<PathBuf, ImageSidecar>,
    /// In-memory sidecar GPS overrides overriding disk (covers recent GPS
    /// Space edits while `SidecarWorker`'s debounce is pending).
    pub in_memory_gps: HashMap<PathBuf, Option<GpsOverride>>,
    /// Configured per-camera defaults (`ColorProfile` + `WbRange`) applied to
    /// unedited RAWs so Export matches Develop identically.
    pub camera_defaults: Vec<CameraDefaultRecord>,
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
        destination: Option<ExportFinishedDestination>,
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

/// Sanitizes a Virtual Edit name for safe use inside an exported filename.
pub fn sanitize_edit_name_for_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_was_sep = false;
    for ch in name.trim().chars() {
        let unsafe_char = ch.is_control()
            || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|');
        if unsafe_char || ch.is_whitespace() {
            if !last_was_sep && !out.is_empty() {
                out.push('_');
                last_was_sep = true;
            }
        } else {
            out.push(ch);
            last_was_sep = ch == '_';
        }
    }
    let trimmed = out.trim_matches(|c| c == '_' || c == '.');
    if trimmed.is_empty() {
        "edit".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Formats the output filename stem (without `.jpg`):
/// - Single-edit photos always keep `<base_stem>`.
/// - Multi-edit photos (`>1` Virtual Edit) always append `_<sanitized_edit_name>`,
///   including `"Default"` (e.g. `IMG_001_Default`, `IMG_001_BW`).
pub fn format_export_stem(base_stem: &str, edit_name: &str, is_multi_edit: bool) -> String {
    if !is_multi_edit {
        base_stem.to_string()
    } else {
        format!("{base_stem}_{}", sanitize_edit_name_for_filename(edit_name))
    }
}

/// Validates selected files (exporting each file's active edit) and builds a
/// deterministic export plan.
#[cfg_attr(not(test), allow(dead_code))]
pub fn plan_export(selected: &[PathBuf], settings: &ExportSettings) -> ExportPlan {
    let targets: Vec<ExportTarget> = selected
        .iter()
        .cloned()
        .map(|source| ExportTarget {
            source,
            edit_ids: Vec::new(),
        })
        .collect();
    plan_export_targets(&targets, settings)
}

/// Validates selected per-photo edit targets and builds a deterministic export
/// plan sorted by source path.
pub fn plan_export_targets(targets: &[ExportTarget], settings: &ExportSettings) -> ExportPlan {
    if let Err(reason) = settings.validate() {
        return ExportPlan {
            jobs: Vec::new(),
            skipped: targets
                .iter()
                .map(|target| (target.source.clone(), reason))
                .collect(),
        };
    }

    let mut merged: std::collections::BTreeMap<PathBuf, Vec<Uuid>> =
        std::collections::BTreeMap::new();
    for target in targets {
        let entry = merged.entry(target.source.clone()).or_default();
        for id in &target.edit_ids {
            if !entry.contains(id) {
                entry.push(*id);
            }
        }
    }

    let mut jobs = Vec::new();
    let mut skipped = Vec::new();
    for (source, edit_ids) in merged {
        if !source.is_file() {
            skipped.push((source, "missing on disk"));
            continue;
        }
        if !loader::is_importable_image(&source) {
            skipped.push((source, "unsupported file type"));
            continue;
        }
        if let Err(reason) = settings.destination_for_source(&source) {
            skipped.push((source, reason));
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
            edit_ids,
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
        .validate()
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
    destination: Option<&ExportFinishedDestination>,
) -> String {
    let noun = if exported == 1 { "file" } else { "files" };
    let mut text = format!("Exported {exported} {noun}");
    if let Some(destination) = destination {
        match destination {
            ExportFinishedDestination::Single(path) => {
                text.push_str(&format!(" to {}", path.display()));
            }
            ExportFinishedDestination::OriginalFolders { subfolder: None } => {
                text.push_str(" to original folders");
            }
            ExportFinishedDestination::OriginalFolders {
                subfolder: Some(sub),
            } => {
                text.push_str(&format!(" to original folders (subfolder '{sub}')"));
            }
        }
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
    let total = plan.total_outputs();
    let finish = |exported: usize,
                  skipped: usize,
                  failed: usize,
                  destination: Option<ExportFinishedDestination>| {
        let _ = updates.send(ExportUpdate::Finished {
            exported,
            skipped,
            failed,
            destination,
        });
        on_update();
    };

    let single_folder = match settings.single_destination_folder() {
        Ok(folder) => folder,
        Err(error) => {
            eprintln!("[lowlab] invalid export destination: {error}");
            return finish(0, plan.skipped.len(), total, None);
        }
    };

    let mut created_dirs: HashSet<PathBuf> = HashSet::new();
    if let Some(folder) = single_folder.as_ref() {
        if let Err(error) = fs::create_dir_all(folder) {
            eprintln!(
                "[lowlab] export destination {} unusable: {error}",
                folder.display()
            );
            return finish(0, plan.skipped.len(), total, None);
        }
        created_dirs.insert(folder.clone());
    }

    let mut lens_db = context.lens_db;
    let mut exported = 0usize;
    let mut skipped = plan.skipped.len();
    let mut failed = 0usize;
    let mut done = 0usize;
    let mut used_destinations: HashSet<PathBuf> = HashSet::new();

    for job in plan.jobs {
        let job_outputs = job.edit_ids.len().max(1);
        let base_file_name = display_file_name(&job.source);

        let job_dest = match settings.destination_for_source(&job.source) {
            Ok(dir) => dir,
            Err(error) => {
                failed += job_outputs;
                done += job_outputs;
                eprintln!(
                    "[lowlab] failed to resolve destination for {}: {error}",
                    job.source.display()
                );
                let _ = updates.send(ExportUpdate::Progress {
                    done,
                    total,
                    current_file: base_file_name,
                });
                on_update();
                continue;
            }
        };

        if !created_dirs.contains(&job_dest) {
            if let Err(error) = fs::create_dir_all(&job_dest) {
                failed += job_outputs;
                done += job_outputs;
                eprintln!(
                    "[lowlab] export destination {} unusable: {error}",
                    job_dest.display()
                );
                let _ = updates.send(ExportUpdate::Progress {
                    done,
                    total,
                    current_file: base_file_name,
                });
                on_update();
                continue;
            }
            created_dirs.insert(job_dest.clone());
        }

        if loader::is_raw_path(&job.source) {
            let batch_outcome = export_raw_job(
                &job,
                &job_dest,
                &settings,
                &mut lens_db,
                context.lensfun_extra_dir.as_deref(),
                &context.in_memory_sidecars,
                &context.in_memory_gps,
                &context.camera_defaults,
                &mut done,
                total,
                &updates,
                &on_update,
            );
            exported += batch_outcome.exported;
            skipped += batch_outcome.skipped;
            failed += batch_outcome.failed;
            if batch_outcome.exported > 0 || batch_outcome.skipped > 0 {
                used_destinations.insert(job_dest);
            }
        } else {
            let _ = updates.send(ExportUpdate::Progress {
                done,
                total,
                current_file: base_file_name.clone(),
            });
            on_update();
            match export_display_job(
                &job,
                &job_dest,
                &settings,
                &context.in_memory_sidecars,
                &context.in_memory_gps,
            ) {
                Ok(SingleExportOutcome::Exported) => {
                    exported += 1;
                    used_destinations.insert(job_dest);
                }
                Ok(SingleExportOutcome::Skipped) => {
                    skipped += 1;
                    used_destinations.insert(job_dest);
                }
                Err(error) => {
                    failed += 1;
                    eprintln!(
                        "[lowlab] failed to export {}: {error}",
                        job.source.display()
                    );
                }
            }
            done += 1;
            let _ = updates.send(ExportUpdate::Progress {
                done,
                total,
                current_file: base_file_name,
            });
            on_update();
        }
    }

    let finished_destination = if let Some(folder) = single_folder {
        Some(ExportFinishedDestination::Single(folder))
    } else if used_destinations.len() == 1 {
        used_destinations
            .into_iter()
            .next()
            .map(ExportFinishedDestination::Single)
    } else {
        let subfolder = settings
            .validated_subfolder()
            .ok()
            .flatten()
            .map(str::to_string);
        Some(ExportFinishedDestination::OriginalFolders { subfolder })
    };

    finish(exported, skipped, failed, finished_destination);
}

#[derive(Default)]
struct RawJobBatchOutcome {
    exported: usize,
    skipped: usize,
    failed: usize,
}

fn resolve_job_edits(sidecar: &ImageSidecar, requested_ids: &[Uuid]) -> Vec<VirtualEdit> {
    if requested_ids.is_empty() {
        return sidecar
            .active_edit()
            .cloned()
            .into_iter()
            .collect();
    }
    let requested: HashSet<Uuid> = requested_ids.iter().copied().collect();
    let matched: Vec<VirtualEdit> = sidecar
        .edits
        .iter()
        .filter(|edit| requested.contains(&edit.id))
        .cloned()
        .collect();
    if matched.is_empty() {
        sidecar.active_edit().cloned().into_iter().collect()
    } else {
        matched
    }
}

#[allow(clippy::too_many_arguments)]
fn export_raw_job(
    job: &ExportJob,
    destination_folder: &Path,
    settings: &ExportSettings,
    lens_db: &mut Option<Arc<LensDatabase>>,
    lensfun_extra_dir: Option<&Path>,
    in_memory_sidecars: &HashMap<PathBuf, ImageSidecar>,
    in_memory_gps: &HashMap<PathBuf, Option<GpsOverride>>,
    camera_defaults: &[CameraDefaultRecord],
    done: &mut usize,
    total: usize,
    updates: &mpsc::Sender<ExportUpdate>,
    on_update: &impl Fn(),
) -> RawJobBatchOutcome {
    let mut outcome = RawJobBatchOutcome::default();
    let base_name = display_file_name(&job.source);
    let expected_count = job.edit_ids.len().max(1);

    let sidecar = match resolve_sidecar(&job.source, in_memory_sidecars) {
        Ok(sc) => sc,
        Err(error) => {
            eprintln!("[lowlab] failed to export {}: {error}", job.source.display());
            outcome.failed += expected_count;
            *done += expected_count;
            let _ = updates.send(ExportUpdate::Progress {
                done: *done,
                total,
                current_file: base_name,
            });
            on_update();
            return outcome;
        }
    };

    let is_multi_edit = sidecar.edits.len() > 1;
    let edits_to_export = resolve_job_edits(&sidecar, &job.edit_ids);
    let gps_override = in_memory_gps
        .get(&job.source)
        .cloned()
        .unwrap_or_else(|| sidecar.metadata.gps_override.clone());

    // Pre-check Skip / same-file Overwrite per edit before spending seconds
    // decoding the full-resolution RAW.
    let mut pending_render: Vec<(VirtualEdit, String, String)> = Vec::new();
    for edit in edits_to_export {
        let output_stem = format_export_stem(&job.target_stem, &edit.name, is_multi_edit);
        let label = if is_multi_edit {
            format!("{base_name} ({})", edit.name)
        } else {
            base_name.clone()
        };
        let base_target = destination_folder.join(format!("{output_stem}.jpg"));
        match settings.collision {
            ExportCollisionPolicy::Skip if base_target.exists() => {
                outcome.skipped += 1;
                *done += 1;
                let _ = updates.send(ExportUpdate::Progress {
                    done: *done,
                    total,
                    current_file: label,
                });
                on_update();
                continue;
            }
            ExportCollisionPolicy::Overwrite
                if paths_refer_to_same_file(&job.source, &base_target) =>
            {
                eprintln!(
                    "[lowlab] failed to export {} ({}): refusing to overwrite source image",
                    job.source.display(),
                    edit.name
                );
                outcome.failed += 1;
                *done += 1;
                let _ = updates.send(ExportUpdate::Progress {
                    done: *done,
                    total,
                    current_file: label,
                });
                on_update();
                continue;
            }
            ExportCollisionPolicy::AutoRename
            | ExportCollisionPolicy::Skip
            | ExportCollisionPolicy::Overwrite => {
                pending_render.push((edit, output_stem, label));
            }
        }
    }

    if pending_render.is_empty() {
        return outcome;
    }

    // Report start of full-resolution RAW decode for the first pending edit.
    let _ = updates.send(ExportUpdate::Progress {
        done: *done,
        total,
        current_file: pending_render[0].2.clone(),
    });
    on_update();

    let loaded = match loader::load_full_raw(&job.source) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!(
                "[lowlab] failed to decode {}: {error}",
                job.source.display()
            );
            let n = pending_render.len();
            outcome.failed += n;
            *done += n;
            let _ = updates.send(ExportUpdate::Progress {
                done: *done,
                total,
                current_file: base_name,
            });
            on_update();
            return outcome;
        }
    };

    let metadata = loaded.metadata;
    let mut raw_image = Some(loaded.image);
    let max_long_edge = settings.clamped_max_long_edge();
    let dpi = settings.clamped_dpi();
    let pending_len = pending_render.len();

    for (idx, (edit, output_stem, label)) in pending_render.into_iter().enumerate() {
        if idx > 0 {
            let _ = updates.send(ExportUpdate::Progress {
                done: *done,
                total,
                current_file: label.clone(),
            });
            on_update();
        }

        let mut adjustments = edit.adjustments;
        let edit_has_edits = !adjustments.is_neutral();
        apply_export_camera_default(
            &mut adjustments,
            edit_has_edits,
            &metadata.image.make,
            &metadata.image.model,
            camera_defaults,
        );
        let lens_profile = if adjustments.technical.lens.is_active() {
            let db = lens_db.get_or_insert_with(|| {
                Arc::new(LensDatabase::load_with_extra_dir(lensfun_extra_dir))
            });
            db.resolve_for_shot(&metadata, adjustments.technical.lens.profile_override.as_ref())
        } else {
            None
        };

        // Pass the decoded LinearRgbImage by value on the final edit so it is
        // dropped immediately; clone only when another edit still needs it.
        let image_for_edit = if idx + 1 == pending_len {
            raw_image.take()
        } else {
            raw_image.as_ref().cloned()
        };
        let Some(image_for_edit) = image_for_edit else {
            outcome.failed += 1;
            *done += 1;
            continue;
        };

        let (rgb8, size) = pipeline::render_full_export_srgb(
            image_for_edit,
            metadata.camera_wb,
            &metadata.camera_to_srgb,
            lens_profile.as_ref(),
            &adjustments,
            max_long_edge,
            (!metadata.is_hdr_float).then_some(metadata.sensor_clip),
        );

        let write_result = (|| -> Result<SingleExportOutcome, String> {
            let width =
                u32::try_from(size[0]).map_err(|_| "image width exceeds u32".to_string())?;
            let height =
                u32::try_from(size[1]).map_err(|_| "image height exceeds u32".to_string())?;
            if width == 0 || height == 0 {
                return Err("decoded image has zero dimensions".to_string());
            }
            let exif_bytes = export_metadata::build_export_exif(
                &job.source,
                Some(&metadata),
                gps_override.as_ref(),
                width,
                height,
                dpi,
                settings.remove_metadata,
                settings.effective_remove_gps(),
            );
            let tmp_path = write_jpeg_temp_file(
                destination_folder,
                &rgb8,
                width,
                height,
                settings.clamped_quality(),
                dpi,
                exif_bytes,
            )?;
            drop(rgb8);
            match commit_temp_jpeg(
                &tmp_path,
                &job.source,
                destination_folder,
                &output_stem,
                settings.collision,
            ) {
                Ok(res) => Ok(res),
                Err(error) => {
                    remove_if_present(&tmp_path);
                    Err(error)
                }
            }
        })();

        match write_result {
            Ok(SingleExportOutcome::Exported) => outcome.exported += 1,
            Ok(SingleExportOutcome::Skipped) => outcome.skipped += 1,
            Err(error) => {
                outcome.failed += 1;
                eprintln!(
                    "[lowlab] failed to export {}: {error}",
                    label
                );
            }
        }
        *done += 1;
        let _ = updates.send(ExportUpdate::Progress {
            done: *done,
            total,
            current_file: label,
        });
        on_update();
    }

    outcome
}

fn export_display_job(
    job: &ExportJob,
    destination_folder: &Path,
    settings: &ExportSettings,
    in_memory_sidecars: &HashMap<PathBuf, ImageSidecar>,
    in_memory_gps: &HashMap<PathBuf, Option<GpsOverride>>,
) -> Result<SingleExportOutcome, String> {
    let base_target = destination_folder.join(format!("{}.jpg", job.target_stem));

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

    let max_long_edge = settings.clamped_max_long_edge();
    let decoded = loader::load_display_image_with_metadata(&job.source, false)
        .map_err(|error| error.to_string())?;
    let (rgb8, width, height) =
        resize_rgb8_if_needed(decoded.rgb8, decoded.width, decoded.height, max_long_edge)?;
    if width == 0 || height == 0 {
        return Err("decoded image has zero dimensions".to_string());
    }

    let gps_override = resolve_gps_override(&job.source, in_memory_sidecars, in_memory_gps)?;
    let dpi = settings.clamped_dpi();
    let exif_bytes = export_metadata::build_export_exif(
        &job.source,
        None,
        gps_override.as_ref(),
        width,
        height,
        dpi,
        settings.remove_metadata,
        settings.effective_remove_gps(),
    );

    let tmp_path = write_jpeg_temp_file(
        destination_folder,
        &rgb8,
        width,
        height,
        settings.clamped_quality(),
        dpi,
        exif_bytes,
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

fn resize_rgb8_if_needed(
    rgb8: Vec<u8>,
    width: u32,
    height: u32,
    max_long_edge: Option<u32>,
) -> Result<(Vec<u8>, u32, u32), String> {
    let Some(cap) = max_long_edge else {
        return Ok((rgb8, width, height));
    };
    let cap = cap.max(1);
    if width.max(height) <= cap {
        return Ok((rgb8, width, height));
    }
    let (target_w, target_h) = if width >= height {
        let h = ((u64::from(height) * u64::from(cap)) / u64::from(width.max(1))).max(1) as u32;
        (cap, h)
    } else {
        let w = ((u64::from(width) * u64::from(cap)) / u64::from(height.max(1))).max(1) as u32;
        (w, cap)
    };
    let img = RgbImage::from_raw(width, height, rgb8)
        .ok_or_else(|| "decoded display buffer size mismatch".to_string())?;
    let resized = image::imageops::resize(&img, target_w, target_h, FilterType::Lanczos3);
    Ok((resized.into_raw(), target_w, target_h))
}

fn resolve_sidecar(
    source: &Path,
    in_memory_sidecars: &HashMap<PathBuf, ImageSidecar>,
) -> Result<ImageSidecar, String> {
    if let Some(sidecar) = in_memory_sidecars.get(source) {
        return Ok(sidecar.clone());
    }
    let (sidecar, _exists) = sidecar::read_for_image(source)
        .map_err(|error| format!("failed to read sidecar: {error}"))?;
    Ok(sidecar)
}

fn resolve_gps_override(
    source: &Path,
    in_memory_sidecars: &HashMap<PathBuf, ImageSidecar>,
    in_memory_gps: &HashMap<PathBuf, Option<GpsOverride>>,
) -> Result<Option<GpsOverride>, String> {
    if let Some(override_) = in_memory_gps.get(source) {
        return Ok(override_.clone());
    }
    if let Some(sidecar) = in_memory_sidecars.get(source) {
        return Ok(sidecar.metadata.gps_override.clone());
    }
    let (sidecar, _exists) = sidecar::read_for_image(source)
        .map_err(|error| format!("failed to read sidecar: {error}"))?;
    Ok(sidecar.metadata.gps_override)
}

fn apply_export_camera_default(
    adjustments: &mut AdjustmentState,
    has_edits: bool,
    make: &str,
    model: &str,
    camera_defaults: &[CameraDefaultRecord],
) {
    if has_edits || adjustments.normalization.color_profile_explicit {
        return;
    }
    if let Some(cam_default) = find_camera_default(camera_defaults, make, model) {
        adjustments.normalization.color_profile = cam_default.color_profile;
        adjustments.normalization.wb_range = cam_default.wb_range;
    }
}

fn write_jpeg_temp_file(
    destination_folder: &Path,
    rgb8: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    dpi: Option<u16>,
    exif_bytes: Option<Vec<u8>>,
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
        if let Some(dpi) = dpi {
            encoder.set_pixel_density(PixelDensity::dpi(dpi));
        }
        if let Some(exif) = exif_bytes {
            let _ = encoder.set_exif_metadata(exif);
        }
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
    use std::io::{BufReader, Cursor};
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

    fn folder_settings(dest: PathBuf) -> ExportSettings {
        ExportSettings {
            destination: ExportDestination::Folder { path: dest },
            subfolder: None,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            max_long_edge: None,
            dpi: None,
            remove_metadata: false,
            remove_gps: false,
            collision: ExportCollisionPolicy::AutoRename,
        }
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

    fn write_test_jpeg_with_exif_and_gps(path: &Path, width: u32, height: u32) {
        use exif::experimental::Writer as ExifWriter;
        use exif::{Field, In, Rational, Tag, Value};

        let make = Field {
            tag: Tag::Make,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"TestCam".to_vec()]),
        };
        let model = Field {
            tag: Tag::Model,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"Model X".to_vec()]),
        };
        let lat_ref = Field {
            tag: Tag::GPSLatitudeRef,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"N".to_vec()]),
        };
        let lat = Field {
            tag: Tag::GPSLatitude,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![
                Rational::from((48, 1)),
                Rational::from((12, 1)),
                Rational::from((0, 1)),
            ]),
        };
        let mut exif_writer = ExifWriter::new();
        exif_writer.push_field(&make);
        exif_writer.push_field(&model);
        exif_writer.push_field(&lat_ref);
        exif_writer.push_field(&lat);
        let mut exif_cursor = Cursor::new(Vec::new());
        exif_writer.write(&mut exif_cursor, false).unwrap();

        let pixels = vec![128u8; (width * height * 3) as usize];
        let file = fs::File::create(path).unwrap();
        let mut encoder = JpegEncoder::new_with_quality(BufWriter::new(file), 90);
        encoder
            .set_exif_metadata(exif_cursor.into_inner())
            .unwrap();
        encoder
            .encode(&pixels, width, height, ExtendedColorType::Rgb8)
            .unwrap();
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
            subfolder: Some("web-export".to_string()),
            ..folder_settings(base.clone())
        };
        assert_eq!(
            valid.single_destination_folder().unwrap(),
            Some(base.join("web-export"))
        );

        let blank_sub = ExportSettings {
            subfolder: Some("   ".to_string()),
            ..valid.clone()
        };
        assert_eq!(
            blank_sub.single_destination_folder().unwrap(),
            Some(base.clone())
        );

        for unsafe_sub in ["..", ".", "../escape", "a/b", "a\\b"] {
            let bad = ExportSettings {
                subfolder: Some(unsafe_sub.to_string()),
                ..valid.clone()
            };
            assert!(
                bad.single_destination_folder().is_err(),
                "accepted {unsafe_sub:?}"
            );
        }

        let missing_base = folder_settings(base.join("does-not-exist"));
        assert!(missing_base.single_destination_folder().is_err());

        let same_as_orig = ExportSettings {
            destination: ExportDestination::SameAsOriginal,
            subfolder: Some("web".to_string()),
            ..valid
        };
        assert_eq!(same_as_orig.single_destination_folder().unwrap(), None);
        assert_eq!(
            same_as_orig
                .destination_for_source(&base.join("shot.nef"))
                .unwrap(),
            base.join("web")
        );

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

        let settings = folder_settings(dst.clone());
        let plan = plan_export(
            &[img.clone(), img.clone(), txt.clone(), missing.clone()],
            &settings,
        );
        assert_eq!(
            plan.jobs,
            vec![ExportJob {
                source: img,
                target_stem: "frame".to_string(),
                edit_ids: Vec::new(),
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
            jpeg_quality: 88,
            ..folder_settings(dst.clone())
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
                destination: Some(ExportFinishedDestination::Single(dst.clone())),
            }
        );

        assert_eq!(fs::read(dst.join("shot.jpg")).unwrap(), b"existing");
        let out_1 = image::open(dst.join("shot_1.jpg")).unwrap();
        let out_2 = image::open(dst.join("shot_2.jpg")).unwrap();
        assert_ne!(
            (out_1.width(), out_1.height()),
            (out_2.width(), out_2.height())
        );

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
            collision: ExportCollisionPolicy::Skip,
            ..folder_settings(dst.clone())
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
                destination: Some(ExportFinishedDestination::Single(dst.clone())),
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
            jpeg_quality: 92,
            collision: ExportCollisionPolicy::Overwrite,
            ..folder_settings(dst.clone())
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
                destination: Some(ExportFinishedDestination::Single(dst.clone())),
            }
        );
        let overwritten = image::open(dst.join("photo.jpg")).unwrap();
        assert_eq!((overwritten.width(), overwritten.height()), (32, 24));

        // Now try overwriting a JPEG source file with itself -> must fail safely.
        let self_source = dst.join("photo.jpg");
        let original_bytes = fs::read(&self_source).unwrap();
        let self_settings = ExportSettings {
            destination: ExportDestination::SameAsOriginal,
            jpeg_quality: 50,
            collision: ExportCollisionPolicy::Overwrite,
            ..folder_settings(dst.clone())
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
                destination: Some(ExportFinishedDestination::OriginalFolders { subfolder: None }),
            }
        );
        assert_eq!(fs::read(&self_source).unwrap(), original_bytes);

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn same_as_original_exports_to_each_source_folder_with_and_without_subfolder() {
        let src_a = temp_dir("orig-a");
        let src_b = temp_dir("orig-b");
        let a = src_a.join("first.png");
        let b = src_b.join("second.png");
        write_test_png(&a, 24, 16);
        write_test_png(&b, 16, 24);

        // Directly next to originals.
        let settings = ExportSettings {
            destination: ExportDestination::SameAsOriginal,
            subfolder: None,
            jpeg_quality: 90,
            max_long_edge: None,
            dpi: None,
            remove_metadata: false,
            remove_gps: false,
            collision: ExportCollisionPolicy::AutoRename,
        };
        let plan = plan_export(&[a.clone(), b.clone()], &settings);
        let handle = run_export(plan, settings.clone(), ExportContext::default(), || {}).unwrap();
        let (_, finished) = wait_for_finish(&handle);
        assert_eq!(
            finished,
            ExportUpdate::Finished {
                exported: 2,
                skipped: 0,
                failed: 0,
                destination: Some(ExportFinishedDestination::OriginalFolders { subfolder: None }),
            }
        );
        assert!(src_a.join("first.jpg").is_file());
        assert!(src_b.join("second.jpg").is_file());

        // Inside an optional subfolder per source folder.
        let sub_settings = ExportSettings {
            subfolder: Some("web".to_string()),
            ..settings
        };
        let plan = plan_export(&[a, b], &sub_settings);
        let handle = run_export(plan, sub_settings, ExportContext::default(), || {}).unwrap();
        let (_, finished) = wait_for_finish(&handle);
        assert_eq!(
            finished,
            ExportUpdate::Finished {
                exported: 2,
                skipped: 0,
                failed: 0,
                destination: Some(ExportFinishedDestination::OriginalFolders {
                    subfolder: Some("web".to_string()),
                }),
            }
        );
        assert!(src_a.join("web/first.jpg").is_file());
        assert!(src_b.join("web/second.jpg").is_file());

        let _ = fs::remove_dir_all(&src_a);
        let _ = fs::remove_dir_all(&src_b);
    }

    #[test]
    fn resize_and_metadata_strip_options_produce_expected_jpeg_output() {
        use exif::{Context, In, Reader as ExifReader, Tag};

        let src = temp_dir("meta-src");
        let dst = temp_dir("meta-dst");
        let img = src.join("tagged.jpg");
        write_test_jpeg_with_exif_and_gps(&img, 400, 200);

        // 1. Keep all metadata + resize to 200 px + 72 DPI.
        let keep_all = ExportSettings {
            subfolder: Some("keep".to_string()),
            max_long_edge: Some(200),
            dpi: Some(72),
            remove_metadata: false,
            remove_gps: false,
            ..folder_settings(dst.clone())
        };
        let h = run_export(
            plan_export(std::slice::from_ref(&img), &keep_all),
            keep_all,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        wait_for_finish(&h);

        let keep_path = dst.join("keep/tagged.jpg");
        let keep_img = image::open(&keep_path).unwrap();
        assert_eq!((keep_img.width(), keep_img.height()), (200, 100));
        let keep_exif = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&keep_path).unwrap()))
            .unwrap();
        assert!(keep_exif.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(keep_exif.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());
        assert_eq!(
            keep_exif
                .get_field(Tag::PixelXDimension, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(200)
        );
        assert_eq!(
            keep_exif
                .get_field(Tag::XResolution, In::PRIMARY)
                .map(|f| f.display_value().to_string()),
            Some("72".to_string())
        );

        // 2. Remove GPS only -> camera EXIF preserved, GPS absent.
        let no_gps = ExportSettings {
            subfolder: Some("no-gps".to_string()),
            max_long_edge: Some(1000), // larger than 400 -> must not upscale
            dpi: Some(300),
            remove_metadata: false,
            remove_gps: true,
            ..folder_settings(dst.clone())
        };
        let h = run_export(
            plan_export(std::slice::from_ref(&img), &no_gps),
            no_gps,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        wait_for_finish(&h);

        let no_gps_path = dst.join("no-gps/tagged.jpg");
        let no_gps_img = image::open(&no_gps_path).unwrap();
        assert_eq!((no_gps_img.width(), no_gps_img.height()), (400, 200));
        let no_gps_exif = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&no_gps_path).unwrap()))
            .unwrap();
        assert!(no_gps_exif.get_field(Tag::Make, In::PRIMARY).is_some());
        assert!(no_gps_exif
            .fields()
            .all(|field| field.tag.0 != Context::Gps));

        // 3. Remove all metadata -> no EXIF container at all.
        let stripped = ExportSettings {
            subfolder: Some("stripped".to_string()),
            remove_metadata: true,
            remove_gps: false,
            ..folder_settings(dst.clone())
        };
        let h = run_export(
            plan_export(std::slice::from_ref(&img), &stripped),
            stripped,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        wait_for_finish(&h);

        let stripped_path = dst.join("stripped/tagged.jpg");
        let stripped_res = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&stripped_path).unwrap()));
        assert!(
            stripped_res.is_err(),
            "expected no EXIF metadata when remove_metadata=true"
        );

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
            subfolder: Some("low".to_string()),
            jpeg_quality: 25,
            collision: ExportCollisionPolicy::Overwrite,
            ..folder_settings(dst.clone())
        };
        let high = ExportSettings {
            subfolder: Some("high".to_string()),
            jpeg_quality: 96,
            collision: ExportCollisionPolicy::Overwrite,
            ..folder_settings(dst.clone())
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
            summarize_export(
                1,
                0,
                0,
                Some(&ExportFinishedDestination::Single(PathBuf::from("/out")))
            ),
            "Exported 1 file to /out"
        );
        assert_eq!(
            summarize_export(
                3,
                1,
                2,
                Some(&ExportFinishedDestination::Single(PathBuf::from(
                    "/out/web"
                )))
            ),
            "Exported 3 files to /out/web — 1 skipped — 2 failed"
        );
        assert_eq!(
            summarize_export(
                4,
                0,
                0,
                Some(&ExportFinishedDestination::OriginalFolders { subfolder: None })
            ),
            "Exported 4 files to original folders"
        );
        assert_eq!(
            summarize_export(
                2,
                1,
                0,
                Some(&ExportFinishedDestination::OriginalFolders {
                    subfolder: Some("web".to_string()),
                })
            ),
            "Exported 2 files to original folders (subfolder 'web') — 1 skipped"
        );
    }

    #[test]
    fn export_embeds_sidecar_and_in_memory_gps_into_jpeg_exif() {
        let src = temp_dir("gps-src");
        let dst = temp_dir("gps-dst");
        let png = src.join("tagged.png");
        image::RgbImage::from_pixel(32, 24, image::Rgb([80u8, 140, 200]))
            .save_with_format(&png, image::ImageFormat::Png)
            .unwrap();

        let mut in_memory_gps = HashMap::new();
        in_memory_gps.insert(
            png.clone(),
            Some(GpsOverride::Set {
                latitude: 47.2692,
                longitude: 11.4041,
                altitude: Some(574.0),
            }),
        );
        let settings = ExportSettings {
            destination: ExportDestination::Folder { path: dst.clone() },
            subfolder: None,
            jpeg_quality: 90,
            max_long_edge: None,
            dpi: Some(300),
            remove_metadata: false,
            remove_gps: false,
            collision: ExportCollisionPolicy::Overwrite,
        };
        let plan = plan_export(std::slice::from_ref(&png), &settings);
        let handle = run_export(
            plan,
            settings,
            ExportContext {
                in_memory_gps,
                ..ExportContext::default()
            },
            || {},
        )
        .unwrap();
        let mut done = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done {
            for update in handle.drain_updates() {
                if let ExportUpdate::Finished { exported, failed, .. } = update {
                    assert_eq!(exported, 1);
                    assert_eq!(failed, 0);
                    done = true;
                }
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let exported_jpg = dst.join("tagged.jpg");
        let meta = loader::read_embedded_metadata(&exported_jpg);
        let coords = meta.gps.expect("exported JPEG must carry embedded EXIF GPS");
        assert!((coords.latitude - 47.2692).abs() < 1e-4);
        assert!((coords.longitude - 11.4041).abs() < 1e-4);
        assert!((coords.altitude.expect("altitude") - 574.0).abs() < 0.1);

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn export_camera_default_applies_only_to_unedited_raws_without_explicit_override() {
        use crate::core::sidecar::{ColorProfile, WbRange};

        let defaults = vec![CameraDefaultRecord {
            make: "SONY".to_string(),
            model: "ILCE-6000".to_string(),
            color_profile: ColorProfile::RawSensorIdentity,
            wb_range: WbRange::Wide,
        }];

        // Unedited RAW inherits camera default.
        let mut unedited = AdjustmentState::default();
        apply_export_camera_default(&mut unedited, false, "SONY", "ILCE-6000", &defaults);
        assert_eq!(unedited.normalization.color_profile, ColorProfile::RawSensorIdentity);
        assert_eq!(unedited.normalization.wb_range, WbRange::Wide);

        // Edited RAW keeps its sidecar profile verbatim.
        let mut edited = AdjustmentState::default();
        edited.normalization.exposure_ev = 0.5;
        apply_export_camera_default(&mut edited, true, "SONY", "ILCE-6000", &defaults);
        assert_eq!(edited.normalization.color_profile, ColorProfile::CameraDefault);
        assert_eq!(edited.normalization.wb_range, WbRange::Standard);

        // Explicit Camera override (hot-mirror filter) is preserved even if has_edits == false.
        let mut hot_mirror = AdjustmentState::default();
        hot_mirror.normalization.color_profile_explicit = true;
        apply_export_camera_default(&mut hot_mirror, false, "SONY", "ILCE-6000", &defaults);
        assert_eq!(hot_mirror.normalization.color_profile, ColorProfile::CameraDefault);
        assert_eq!(hot_mirror.normalization.wb_range, WbRange::Standard);
    }

    #[test]
    fn format_export_stem_suffixes_all_edits_when_multi_edit_and_sanitizes_names() {
        assert_eq!(format_export_stem("IMG_001", "Default", false), "IMG_001");
        assert_eq!(format_export_stem("IMG_001", "B&W", false), "IMG_001");
        assert_eq!(
            format_export_stem("IMG_001", "Default", true),
            "IMG_001_Default"
        );
        assert_eq!(format_export_stem("IMG_001", "B&W", true), "IMG_001_B&W");
        assert_eq!(
            format_export_stem("IMG_001", "Warm / Sunset: Final?", true),
            "IMG_001_Warm_Sunset_Final"
        );
        assert_eq!(format_export_stem("IMG_001", "///", true), "IMG_001_edit");
    }

    #[test]
    fn plan_export_targets_merges_edit_ids_and_counts_total_outputs() {
        let src = temp_dir("targets-src");
        let dst = temp_dir("targets-dst");
        let a = src.join("a.nef");
        let b = src.join("b.png");
        fs::write(&a, b"raw").unwrap();
        write_test_png(&b, 16, 16);

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let settings = folder_settings(dst.clone());
        let plan = plan_export_targets(
            &[
                ExportTarget {
                    source: a.clone(),
                    edit_ids: vec![e1],
                },
                ExportTarget {
                    source: a.clone(),
                    edit_ids: vec![e2, e1],
                },
                ExportTarget {
                    source: b.clone(),
                    edit_ids: Vec::new(),
                },
            ],
            &settings,
        );
        assert_eq!(plan.jobs.len(), 2);
        assert_eq!(plan.jobs[0].edit_ids, vec![e1, e2]);
        assert!(plan.jobs[1].edit_ids.is_empty());
        assert_eq!(plan.total_outputs(), 3);

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn resolve_job_edits_preserves_sidecar_order_and_falls_back_to_active() {
        let mut sc = ImageSidecar::new();
        let id1 = sc.active_edit_id;
        let id2 = sc.create_edit("B&W").unwrap();
        let id3 = sc.create_edit("Warm").unwrap();
        sc.select_edit(id2).unwrap();

        let default_pick = resolve_job_edits(&sc, &[]);
        assert_eq!(default_pick.len(), 1);
        assert_eq!(default_pick[0].id, id2);

        let subset = resolve_job_edits(&sc, &[id3, id1]);
        assert_eq!(subset.len(), 2);
        assert_eq!(subset[0].id, id1);
        assert_eq!(subset[1].id, id3);
    }
}
