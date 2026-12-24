//! Export execution: pure planning plus a background thread that decodes full-
//! resolution images, applies the complete non-destructive 5-step pipeline,
//! optionally resizes, embeds filtered EXIF/DPI metadata, and atomically
//! encodes sRGB outputs (JPEG, TIFF, PNG, or WebP).
//!
//! Business logic stays independent of `egui` (AGENTS.md): the UI passes an
//! optional wake callback (`on_update`) to trigger repaints whenever progress
//! or completion arrives, while polling updates non-blockingly per frame.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::thread;

use image::imageops::FilterType;
use image::{ImageBuffer, Rgb, RgbImage};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::export_encode::{self, ExportEncodeOptions};
use crate::core::export_metadata;
use crate::core::import::is_safe_subfolder;
use crate::core::lens_db::LensDatabase;
use crate::core::loader;
use crate::core::settings::{find_camera_default, CameraDefaultRecord};
use crate::core::sidecar::{self, AdjustmentState, GpsOverride, ImageSidecar, VirtualEdit};
use crate::pipeline::{self, ExportPixels};

pub const MIN_JPEG_QUALITY: u8 = 1;
pub const MAX_JPEG_QUALITY: u8 = 100;
pub const DEFAULT_JPEG_QUALITY: u8 = 90;

pub const MIN_WEBP_QUALITY: u8 = 1;
pub const MAX_WEBP_QUALITY: u8 = 100;
pub const DEFAULT_WEBP_QUALITY: u8 = 85;

pub const DEFAULT_TIFF_BIT_DEPTH: ExportBitDepth = ExportBitDepth::Bit16;
pub const DEFAULT_PNG_BIT_DEPTH: ExportBitDepth = ExportBitDepth::Bit8;

pub const MIN_MAX_LONG_EDGE: u32 = 100;
pub const MAX_MAX_LONG_EDGE: u32 = 20_000;
pub const DEFAULT_RESIZE_LONG_EDGE: u32 = 2048;

pub const MIN_EXPORT_DPI: u16 = 1;
pub const MAX_EXPORT_DPI: u16 = 9999;

const MAX_AUTO_RENAME_ATTEMPTS: u32 = 100_000;

/// Supported sRGB output formats for the Export stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    #[default]
    Jpeg,
    Tiff,
    Png,
    Webp,
}

impl ExportFormat {
    pub const ALL: [Self; 4] = [Self::Jpeg, Self::Tiff, Self::Png, Self::Webp];

    const fn bit(self) -> u8 {
        match self {
            Self::Jpeg => 1 << 0,
            Self::Tiff => 1 << 1,
            Self::Png => 1 << 2,
            Self::Webp => 1 << 3,
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Tiff => "tif",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::Tiff => "TIFF",
            Self::Png => "PNG",
            Self::Webp => "WebP",
        }
    }

    pub const fn as_db_value(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Tiff => "tiff",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    pub fn parse_db_value(value: &str) -> Option<Self> {
        match value {
            "jpeg" => Some(Self::Jpeg),
            "tiff" => Some(Self::Tiff),
            "png" => Some(Self::Png),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }
}

/// Non-empty set of selected sRGB output formats, always iterated in canonical
/// order (`JPEG -> TIFF -> PNG -> WebP`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportFormats {
    bits: u8,
}

impl Default for ExportFormats {
    fn default() -> Self {
        Self::single(ExportFormat::Jpeg)
    }
}

impl ExportFormats {
    pub const fn single(format: ExportFormat) -> Self {
        Self { bits: format.bit() }
    }

    pub fn try_from_slice(formats: &[ExportFormat]) -> Option<Self> {
        let mut bits = 0u8;
        for &format in formats {
            bits |= format.bit();
        }
        (bits != 0).then_some(Self { bits })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn from_iter_or_default(iter: impl IntoIterator<Item = ExportFormat>) -> Self {
        let mut bits = 0u8;
        for format in iter {
            bits |= format.bit();
        }
        if bits == 0 {
            Self::default()
        } else {
            Self { bits }
        }
    }

    pub const fn contains(self, format: ExportFormat) -> bool {
        (self.bits & format.bit()) != 0
    }

    pub const fn len(self) -> usize {
        self.bits.count_ones() as usize
    }

    pub const fn is_multi(self) -> bool {
        self.len() > 1
    }

    /// Returns the sole selected format when `len() == 1`.
    pub fn single_format(self) -> Option<ExportFormat> {
        if self.len() != 1 {
            return None;
        }
        self.iter().next()
    }

    /// Toggles `format` on or off. Refuses to remove the last remaining format
    /// (returning `false`) so an export batch can never become empty.
    pub fn toggle(&mut self, format: ExportFormat) -> bool {
        let mask = format.bit();
        if (self.bits & mask) != 0 {
            let next = self.bits & !mask;
            if next == 0 {
                return false;
            }
            self.bits = next;
        } else {
            self.bits |= mask;
        }
        true
    }

    pub fn iter(self) -> impl Iterator<Item = ExportFormat> {
        ExportFormat::ALL
            .into_iter()
            .filter(move |&f| self.contains(f))
    }

    pub fn to_vec(self) -> Vec<ExportFormat> {
        self.iter().collect()
    }

    pub fn label_list(self) -> String {
        self.iter()
            .map(ExportFormat::label)
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn as_db_value(self) -> String {
        self.iter()
            .map(ExportFormat::as_db_value)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn parse_db_value(raw: &str) -> Option<Self> {
        let mut bits = 0u8;
        for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            bits |= ExportFormat::parse_db_value(token)?.bit();
        }
        (bits != 0).then_some(Self { bits })
    }
}

/// Output sample precision for formats that support both 8-bit and 16-bit sRGB
/// (TIFF and PNG).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportBitDepth {
    #[serde(rename = "8_bit")]
    Bit8,
    #[serde(rename = "16_bit")]
    Bit16,
}

impl ExportBitDepth {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bit8 => "8-bit",
            Self::Bit16 => "16-bit",
        }
    }

    pub const fn as_db_value(self) -> &'static str {
        match self {
            Self::Bit8 => "8_bit",
            Self::Bit16 => "16_bit",
        }
    }

    pub fn parse_db_value(value: &str) -> Option<Self> {
        match value {
            "8_bit" => Some(Self::Bit8),
            "16_bit" => Some(Self::Bit16),
            _ => None,
        }
    }
}

/// Lossless compression method for exported TIFF files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TiffCompression {
    /// Zlib/Deflate with horizontal differencing predictor (best ratio).
    #[default]
    Deflate,
    /// LZW with horizontal differencing predictor (broad legacy compatibility).
    Lzw,
    /// Uncompressed TIFF (fastest encode, largest files).
    None,
}

impl TiffCompression {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Deflate => "Deflate",
            Self::Lzw => "LZW",
            Self::None => "None",
        }
    }

    pub const fn as_db_value(self) -> &'static str {
        match self {
            Self::Deflate => "deflate",
            Self::Lzw => "lzw",
            Self::None => "none",
        }
    }

    pub fn parse_db_value(value: &str) -> Option<Self> {
        match value {
            "deflate" => Some(Self::Deflate),
            "lzw" => Some(Self::Lzw),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// How export handles an existing output file with the same name at the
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

/// Output destination, format, sizing, metadata, and codec settings for an
/// export batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportSettings {
    pub destination: ExportDestination,
    /// Optional single-component child folder created on export when missing.
    /// Applies beneath `Folder { path }` or beneath each file's parent folder
    /// when `SameAsOriginal` is active.
    pub subfolder: Option<String>,
    /// One or more sRGB output formats written for every exported photo/edit.
    pub formats: ExportFormats,
    /// JPEG quality in `1..=100`.
    pub jpeg_quality: u8,
    /// TIFF bit depth (`16-bit` default or `8-bit`).
    pub tiff_bit_depth: ExportBitDepth,
    /// TIFF lossless compression (`Deflate`, `Lzw`, or `None`).
    pub tiff_compression: TiffCompression,
    /// PNG bit depth (`8-bit` default or `16-bit`).
    pub png_bit_depth: ExportBitDepth,
    /// Whether WebP uses lossless VP8L instead of lossy VP8.
    pub webp_lossless: bool,
    /// Lossy WebP quality in `1..=100`.
    pub webp_quality: u8,
    /// Optional maximum long edge in pixels (never upscales). `None` = full res.
    pub max_long_edge: Option<u32>,
    /// Optional pixel density in DPI (`1..=9999`).
    pub dpi: Option<u16>,
    /// When true, omits all EXIF metadata from exported files.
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

    pub fn clamped_webp_quality(&self) -> u8 {
        self.webp_quality.clamp(MIN_WEBP_QUALITY, MAX_WEBP_QUALITY)
    }

    pub fn bit_depth_for(&self, format: ExportFormat) -> ExportBitDepth {
        match format {
            ExportFormat::Jpeg | ExportFormat::Webp => ExportBitDepth::Bit8,
            ExportFormat::Tiff => self.tiff_bit_depth,
            ExportFormat::Png => self.png_bit_depth,
        }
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
    pub format_count: usize,
}

impl ExportPlan {
    /// Total output files expected across all planned jobs (counting each
    /// selected Virtual Edit and each selected output format separately).
    pub fn total_outputs(&self) -> usize {
        let edit_outputs: usize = self
            .jobs
            .iter()
            .map(|job| job.edit_ids.len().max(1))
            .sum();
        edit_outputs * self.format_count.max(1)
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
    let format_count = settings.formats.len();
    if let Err(reason) = settings.validate() {
        return ExportPlan {
            jobs: Vec::new(),
            skipped: targets
                .iter()
                .map(|target| (target.source.clone(), reason))
                .collect(),
            format_count,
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

    ExportPlan {
        jobs,
        skipped,
        format_count,
    }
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

    let format_count = settings.formats.len();
    for job in plan.jobs {
        let job_outputs = job.edit_ids.len().max(1) * format_count;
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

        let batch_outcome = if loader::is_raw_path(&job.source) {
            export_raw_job(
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
            )
        } else {
            export_display_job(
                &job,
                &job_dest,
                &settings,
                &context.in_memory_sidecars,
                &context.in_memory_gps,
                &mut done,
                total,
                &updates,
                &on_update,
            )
        };
        exported += batch_outcome.exported;
        skipped += batch_outcome.skipped;
        failed += batch_outcome.failed;
        if batch_outcome.exported > 0 || batch_outcome.skipped > 0 {
            used_destinations.insert(job_dest);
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
struct JobBatchOutcome {
    exported: usize,
    skipped: usize,
    failed: usize,
}

fn format_progress_label(
    base_name: &str,
    edit_name: Option<&str>,
    format: ExportFormat,
    multi_format: bool,
) -> String {
    match (edit_name, multi_format) {
        (Some(edit), true) => format!("{base_name} ({edit} · {})", format.label()),
        (Some(edit), false) => format!("{base_name} ({edit})"),
        (None, true) => format!("{base_name} ({})", format.label()),
        (None, false) => base_name.to_string(),
    }
}

/// Pre-checks `Skip` and same-file `Overwrite` across every selected format
/// before spending time decoding or rendering. Returns the subset of formats
/// that still need to be written.
#[allow(clippy::too_many_arguments)]
fn precheck_formats(
    source: &Path,
    destination_folder: &Path,
    output_stem: &str,
    base_name: &str,
    edit_name: Option<&str>,
    settings: &ExportSettings,
    outcome: &mut JobBatchOutcome,
    done: &mut usize,
    total: usize,
    updates: &mpsc::Sender<ExportUpdate>,
    on_update: &impl Fn(),
) -> Vec<ExportFormat> {
    let multi_format = settings.formats.is_multi();
    let mut pending = Vec::new();
    for format in settings.formats.iter() {
        let label = format_progress_label(base_name, edit_name, format, multi_format);
        let base_target = destination_folder.join(format!("{output_stem}.{}", format.extension()));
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
            }
            ExportCollisionPolicy::Overwrite
                if paths_refer_to_same_file(source, &base_target) =>
            {
                eprintln!(
                    "[lowlab] failed to export {label}: refusing to overwrite source image"
                );
                outcome.failed += 1;
                *done += 1;
                let _ = updates.send(ExportUpdate::Progress {
                    done: *done,
                    total,
                    current_file: label,
                });
                on_update();
            }
            ExportCollisionPolicy::AutoRename
            | ExportCollisionPolicy::Skip
            | ExportCollisionPolicy::Overwrite => {
                pending.push(format);
            }
        }
    }
    pending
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
) -> JobBatchOutcome {
    let mut outcome = JobBatchOutcome::default();
    let base_name = display_file_name(&job.source);
    let expected_count = job.edit_ids.len().max(1) * settings.formats.len();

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

    // Pre-check Skip / same-file Overwrite per (edit, format) before spending
    // seconds decoding the full-resolution RAW.
    struct PendingRawEdit {
        edit: VirtualEdit,
        output_stem: String,
        edit_label: Option<String>,
        formats: Vec<ExportFormat>,
    }

    let mut pending_render: Vec<PendingRawEdit> = Vec::new();
    for edit in edits_to_export {
        let output_stem = format_export_stem(&job.target_stem, &edit.name, is_multi_edit);
        let edit_label = is_multi_edit.then(|| edit.name.clone());
        let formats = precheck_formats(
            &job.source,
            destination_folder,
            &output_stem,
            &base_name,
            edit_label.as_deref(),
            settings,
            &mut outcome,
            done,
            total,
            updates,
            on_update,
        );
        if !formats.is_empty() {
            pending_render.push(PendingRawEdit {
                edit,
                output_stem,
                edit_label,
                formats,
            });
        }
    }

    if pending_render.is_empty() {
        return outcome;
    }

    let multi_format = settings.formats.is_multi();
    let first_label = format_progress_label(
        &base_name,
        pending_render[0].edit_label.as_deref(),
        pending_render[0].formats[0],
        multi_format,
    );
    let _ = updates.send(ExportUpdate::Progress {
        done: *done,
        total,
        current_file: first_label,
    });
    on_update();

    let loaded = match loader::load_full_raw(&job.source) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!(
                "[lowlab] failed to decode {}: {error}",
                job.source.display()
            );
            let n: usize = pending_render.iter().map(|item| item.formats.len()).sum();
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

    for (idx, pending) in pending_render.into_iter().enumerate() {
        let mut adjustments = pending.edit.adjustments;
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
            let n = pending.formats.len();
            outcome.failed += n;
            *done += n;
            continue;
        };

        // Run the 5-step f32 pipeline ONCE per edit, then encode 16-bit before
        // dropping the linear buffer so peak RAM never exceeds a single-format
        // 16-bit export.
        let linear = pipeline::render_full_export_linear(
            image_for_edit,
            metadata.camera_wb,
            &metadata.camera_to_srgb,
            lens_profile.as_ref(),
            &adjustments,
            max_long_edge,
            (!metadata.is_hdr_float).then_some(metadata.sensor_clip),
        );
        let width_usize = linear.width;
        let height_usize = linear.height;
        let dims = (u32::try_from(width_usize), u32::try_from(height_usize));
        let (width, height) = match dims {
            (Ok(w), Ok(h)) if w > 0 && h > 0 => (w, h),
            _ => {
                drop(linear);
                let n = pending.formats.len();
                outcome.failed += n;
                *done += n;
                eprintln!(
                    "[lowlab] failed to export {}: invalid output dimensions",
                    job.source.display()
                );
                continue;
            }
        };

        let needs_16bit = pending
            .formats
            .iter()
            .any(|&f| settings.bit_depth_for(f) == ExportBitDepth::Bit16);
        let pixels = if needs_16bit {
            ExportPixels::Rgb16(pipeline::encode_srgb_u16(&linear))
        } else {
            ExportPixels::Rgb8(pipeline::encode_srgb_preview(&linear))
        };
        drop(linear);

        write_formats_for_pixels(
            pixels,
            width,
            height,
            &job.source,
            Some(&metadata),
            gps_override.as_ref(),
            destination_folder,
            &pending.output_stem,
            &base_name,
            pending.edit_label.as_deref(),
            &pending.formats,
            settings,
            dpi,
            &mut outcome,
            done,
            total,
            updates,
            on_update,
        );
    }

    outcome
}

#[allow(clippy::too_many_arguments)]
fn export_display_job(
    job: &ExportJob,
    destination_folder: &Path,
    settings: &ExportSettings,
    in_memory_sidecars: &HashMap<PathBuf, ImageSidecar>,
    in_memory_gps: &HashMap<PathBuf, Option<GpsOverride>>,
    done: &mut usize,
    total: usize,
    updates: &mpsc::Sender<ExportUpdate>,
    on_update: &impl Fn(),
) -> JobBatchOutcome {
    let mut outcome = JobBatchOutcome::default();
    let base_name = display_file_name(&job.source);
    let pending_formats = precheck_formats(
        &job.source,
        destination_folder,
        &job.target_stem,
        &base_name,
        None,
        settings,
        &mut outcome,
        done,
        total,
        updates,
        on_update,
    );
    if pending_formats.is_empty() {
        return outcome;
    }

    let first_label = format_progress_label(
        &base_name,
        None,
        pending_formats[0],
        settings.formats.is_multi(),
    );
    let _ = updates.send(ExportUpdate::Progress {
        done: *done,
        total,
        current_file: first_label,
    });
    on_update();

    let max_long_edge = settings.clamped_max_long_edge();
    let prefer_16bit = pending_formats
        .iter()
        .any(|&f| settings.bit_depth_for(f) == ExportBitDepth::Bit16);
    let decoded = match loader::load_display_image_for_export(&job.source, prefer_16bit) {
        Ok(d) => d,
        Err(error) => {
            eprintln!("[lowlab] failed to export {}: {error}", job.source.display());
            let n = pending_formats.len();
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
    let (pixels, width, height) = match resize_export_pixels_if_needed(
        decoded.pixels,
        decoded.width,
        decoded.height,
        max_long_edge,
    ) {
        Ok((p, w, h)) if w > 0 && h > 0 => (p, w, h),
        Ok(_) => {
            eprintln!(
                "[lowlab] failed to export {}: decoded image has zero dimensions",
                job.source.display()
            );
            let n = pending_formats.len();
            outcome.failed += n;
            *done += n;
            return outcome;
        }
        Err(error) => {
            eprintln!("[lowlab] failed to export {}: {error}", job.source.display());
            let n = pending_formats.len();
            outcome.failed += n;
            *done += n;
            return outcome;
        }
    };

    let gps_override = match resolve_gps_override(&job.source, in_memory_sidecars, in_memory_gps) {
        Ok(g) => g,
        Err(error) => {
            eprintln!("[lowlab] failed to export {}: {error}", job.source.display());
            let n = pending_formats.len();
            outcome.failed += n;
            *done += n;
            return outcome;
        }
    };
    let dpi = settings.clamped_dpi();

    write_formats_for_pixels(
        pixels,
        width,
        height,
        &job.source,
        None,
        gps_override.as_ref(),
        destination_folder,
        &job.target_stem,
        &base_name,
        None,
        &pending_formats,
        settings,
        dpi,
        &mut outcome,
        done,
        total,
        updates,
        on_update,
    );
    outcome
}

/// Writes all pending output formats for one already-rendered image.
///
/// Memory & I/O discipline:
/// - Collects EXIF fields from disk once and serializes `exif_bytes` once.
/// - Writes all 16-bit formats first, then quantizes `Rgb16 -> Rgb8` and drops
///   `Rgb16` before writing any 8-bit formats so both buffers never coexist
///   longer than the quantization pass.
#[allow(clippy::too_many_arguments)]
fn write_formats_for_pixels(
    pixels: ExportPixels,
    width: u32,
    height: u32,
    source: &Path,
    raw_metadata: Option<&loader::RawMetadata>,
    gps_override: Option<&GpsOverride>,
    destination_folder: &Path,
    output_stem: &str,
    base_name: &str,
    edit_label: Option<&str>,
    pending_formats: &[ExportFormat],
    settings: &ExportSettings,
    dpi: Option<u16>,
    outcome: &mut JobBatchOutcome,
    done: &mut usize,
    total: usize,
    updates: &mpsc::Sender<ExportUpdate>,
    on_update: &impl Fn(),
) {
    let remove_metadata = settings.remove_metadata;
    let remove_gps = settings.effective_remove_gps();
    let shared_fields = export_metadata::collect_export_fields_for_source(
        source,
        raw_metadata,
        gps_override,
        width,
        height,
        dpi,
        remove_metadata,
        remove_gps,
    );
    let needs_serialized_exif = !remove_metadata
        && pending_formats
            .iter()
            .any(|&f| f != ExportFormat::Tiff);
    let shared_exif_bytes = if needs_serialized_exif {
        export_metadata::serialize_export_exif_fields(shared_fields.clone())
    } else {
        None
    };

    let multi_format = settings.formats.is_multi();
    let formats_16: Vec<ExportFormat> = pending_formats
        .iter()
        .copied()
        .filter(|&f| settings.bit_depth_for(f) == ExportBitDepth::Bit16)
        .collect();
    let formats_8: Vec<ExportFormat> = pending_formats
        .iter()
        .copied()
        .filter(|&f| settings.bit_depth_for(f) == ExportBitDepth::Bit8)
        .collect();

    let mut write_one = |format: ExportFormat, buf: &ExportPixels| {
        let label = format_progress_label(base_name, edit_label, format, multi_format);
        let encode_opts = ExportEncodeOptions {
            format,
            jpeg_quality: settings.clamped_quality(),
            tiff_compression: settings.tiff_compression,
            webp_lossless: settings.webp_lossless,
            webp_quality: settings.clamped_webp_quality(),
            dpi,
            remove_metadata,
            exif_fields: if format == ExportFormat::Tiff {
                shared_fields.clone()
            } else {
                Vec::new()
            },
            exif_bytes: if format == ExportFormat::Tiff {
                None
            } else {
                shared_exif_bytes.clone()
            },
        };
        let res = (|| -> Result<SingleExportOutcome, String> {
            let tmp_path = export_encode::write_export_temp_file(
                destination_folder,
                buf,
                width,
                height,
                &encode_opts,
            )?;
            match commit_temp_file(
                &tmp_path,
                source,
                destination_folder,
                output_stem,
                format.extension(),
                settings.collision,
            ) {
                Ok(r) => Ok(r),
                Err(error) => {
                    remove_if_present(&tmp_path);
                    Err(error)
                }
            }
        })();
        match res {
            Ok(SingleExportOutcome::Exported) => outcome.exported += 1,
            Ok(SingleExportOutcome::Skipped) => outcome.skipped += 1,
            Err(error) => {
                outcome.failed += 1;
                eprintln!("[lowlab] failed to export {label}: {error}");
            }
        }
        *done += 1;
        let _ = updates.send(ExportUpdate::Progress {
            done: *done,
            total,
            current_file: label,
        });
        on_update();
    };

    match pixels {
        ExportPixels::Rgb16(rgb16) => {
            let buf16 = ExportPixels::Rgb16(rgb16);
            for format in formats_16 {
                write_one(format, &buf16);
            }
            if !formats_8.is_empty() {
                let rgb8 = match buf16 {
                    ExportPixels::Rgb16(raw16) => {
                        let q = pipeline::quantize_srgb_u16_to_u8(
                            &raw16,
                            width as usize,
                            height as usize,
                        );
                        drop(raw16);
                        ExportPixels::Rgb8(q)
                    }
                    ExportPixels::Rgb8(raw8) => ExportPixels::Rgb8(raw8),
                };
                for format in formats_8 {
                    write_one(format, &rgb8);
                }
            }
        }
        ExportPixels::Rgb8(rgb8) => {
            let buf8 = ExportPixels::Rgb8(rgb8);
            for format in formats_8 {
                write_one(format, &buf8);
            }
        }
    }
}

fn resize_export_pixels_if_needed(
    pixels: ExportPixels,
    width: u32,
    height: u32,
    max_long_edge: Option<u32>,
) -> Result<(ExportPixels, u32, u32), String> {
    let Some(cap) = max_long_edge else {
        return Ok((pixels, width, height));
    };
    let cap = cap.max(1);
    if width.max(height) <= cap {
        return Ok((pixels, width, height));
    }
    let (target_w, target_h) = if width >= height {
        let h = ((u64::from(height) * u64::from(cap)) / u64::from(width.max(1))).max(1) as u32;
        (cap, h)
    } else {
        let w = ((u64::from(width) * u64::from(cap)) / u64::from(height.max(1))).max(1) as u32;
        (w, cap)
    };
    match pixels {
        ExportPixels::Rgb8(rgb8) => {
            let img = RgbImage::from_raw(width, height, rgb8)
                .ok_or_else(|| "decoded display buffer size mismatch".to_string())?;
            let resized = image::imageops::resize(&img, target_w, target_h, FilterType::Lanczos3);
            Ok((ExportPixels::Rgb8(resized.into_raw()), target_w, target_h))
        }
        ExportPixels::Rgb16(rgb16) => {
            let img = ImageBuffer::<Rgb<u16>, Vec<u16>>::from_raw(width, height, rgb16)
                .ok_or_else(|| "decoded 16-bit display buffer size mismatch".to_string())?;
            let resized = image::imageops::resize(&img, target_w, target_h, FilterType::Lanczos3);
            Ok((ExportPixels::Rgb16(resized.into_raw()), target_w, target_h))
        }
    }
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

fn commit_temp_file(
    tmp_path: &Path,
    source: &Path,
    destination_folder: &Path,
    target_stem: &str,
    extension: &str,
    collision: ExportCollisionPolicy,
) -> Result<SingleExportOutcome, String> {
    let base_target = destination_folder.join(format!("{target_stem}.{extension}"));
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
                    destination_folder.join(format!("{target_stem}_{suffix}.{extension}"))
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
                "too many colliding filenames for {target_stem}.{extension}"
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
    use std::io::{BufReader, BufWriter, Cursor};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use image::codecs::jpeg::JpegEncoder;
    use image::{ExtendedColorType, ImageEncoder};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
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
            formats: ExportFormats::single(ExportFormat::Jpeg),
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            tiff_bit_depth: DEFAULT_TIFF_BIT_DEPTH,
            tiff_compression: TiffCompression::default(),
            png_bit_depth: DEFAULT_PNG_BIT_DEPTH,
            webp_lossless: false,
            webp_quality: DEFAULT_WEBP_QUALITY,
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
            formats: ExportFormats::single(ExportFormat::Jpeg),
            jpeg_quality: 90,
            tiff_bit_depth: DEFAULT_TIFF_BIT_DEPTH,
            tiff_compression: TiffCompression::default(),
            png_bit_depth: DEFAULT_PNG_BIT_DEPTH,
            webp_lossless: false,
            webp_quality: DEFAULT_WEBP_QUALITY,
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
            formats: ExportFormats::single(ExportFormat::Jpeg),
            jpeg_quality: 90,
            tiff_bit_depth: DEFAULT_TIFF_BIT_DEPTH,
            tiff_compression: TiffCompression::default(),
            png_bit_depth: DEFAULT_PNG_BIT_DEPTH,
            webp_lossless: false,
            webp_quality: DEFAULT_WEBP_QUALITY,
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

    #[test]
    fn exports_16bit_png_to_16bit_tiff_and_webp_with_collision_and_metadata() {
        use exif::{In, Reader as ExifReader, Tag};

        let src = temp_dir("multiformat-src");
        let dst = temp_dir("multiformat-dst");
        let src_png16 = src.join("grad16.png");
        // Write a genuine 16-bit PNG with distinct 16-bit values.
        let mut img16 = ImageBuffer::<Rgb<u16>, Vec<u16>>::new(24, 16);
        for (x, y, px) in img16.enumerate_pixels_mut() {
            *px = Rgb([(x * 2048) as u16, (y * 3072) as u16, (x * 17 + y * 31) as u16]);
        }
        img16.save(&src_png16).unwrap();

        let mut in_memory_gps = HashMap::new();
        in_memory_gps.insert(
            src_png16.clone(),
            Some(GpsOverride::Set {
                latitude: 47.0,
                longitude: 11.5,
                altitude: None,
            }),
        );

        // 1. Export to 16-bit TIFF (Deflate) -> keeps exact 16-bit values & GPS.
        let tiff_settings = ExportSettings {
            formats: ExportFormats::single(ExportFormat::Tiff),
            tiff_bit_depth: ExportBitDepth::Bit16,
            tiff_compression: TiffCompression::Deflate,
            dpi: Some(300),
            ..folder_settings(dst.clone())
        };
        let handle = run_export(
            plan_export(std::slice::from_ref(&src_png16), &tiff_settings),
            tiff_settings.clone(),
            ExportContext {
                in_memory_gps: in_memory_gps.clone(),
                ..ExportContext::default()
            },
            || {},
        )
        .unwrap();
        let (_, finished) = wait_for_finish(&handle);
        assert!(matches!(
            finished,
            ExportUpdate::Finished {
                exported: 1,
                skipped: 0,
                failed: 0,
                ..
            }
        ));
        let out_tif = dst.join("grad16.tif");
        let decoded_tif = image::open(&out_tif).unwrap();
        assert_eq!(decoded_tif.color(), image::ColorType::Rgb16);
        assert_eq!(decoded_tif.into_rgb16().into_raw(), img16.into_raw());
        let tif_exif = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&out_tif).unwrap()))
            .unwrap();
        assert!(tif_exif.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());

        // Second export with AutoRename creates grad16_1.tif.
        let handle2 = run_export(
            plan_export(std::slice::from_ref(&src_png16), &tiff_settings),
            tiff_settings,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        wait_for_finish(&handle2);
        assert!(dst.join("grad16_1.tif").is_file());

        // 2. Export to Lossy WebP with Remove GPS -> .webp output, EXIF kept, GPS absent.
        let webp_settings = ExportSettings {
            formats: ExportFormats::single(ExportFormat::Webp),
            webp_lossless: false,
            webp_quality: 85,
            remove_gps: true,
            ..folder_settings(dst.clone())
        };
        let handle_webp = run_export(
            plan_export(std::slice::from_ref(&src_png16), &webp_settings),
            webp_settings,
            ExportContext {
                in_memory_gps,
                ..ExportContext::default()
            },
            || {},
        )
        .unwrap();
        wait_for_finish(&handle_webp);
        let out_webp = dst.join("grad16.webp");
        let decoded_webp = image::open(&out_webp).unwrap();
        assert_eq!((decoded_webp.width(), decoded_webp.height()), (24, 16));
        let webp_exif = ExifReader::new()
            .read_from_container(&mut BufReader::new(fs::File::open(&out_webp).unwrap()))
            .unwrap();
        assert!(webp_exif.get_field(Tag::Software, In::PRIMARY).is_some());
        assert!(webp_exif.get_field(Tag::GPSLatitude, In::PRIMARY).is_none());

        // 3. Export PNG self-overwrite into SameAsOriginal refuses cleanly.
        let self_png = ExportSettings {
            destination: ExportDestination::SameAsOriginal,
            formats: ExportFormats::single(ExportFormat::Png),
            collision: ExportCollisionPolicy::Overwrite,
            ..folder_settings(dst.clone())
        };
        let handle_self = run_export(
            plan_export(std::slice::from_ref(&src_png16), &self_png),
            self_png,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        let (_, finished_self) = wait_for_finish(&handle_self);
        assert!(matches!(
            finished_self,
            ExportUpdate::Finished {
                exported: 0,
                failed: 1,
                ..
            }
        ));

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn export_formats_enforces_non_empty_canonical_order_and_db_roundtrip() {
        let mut formats = ExportFormats::single(ExportFormat::Tiff);
        // Cannot uncheck the last remaining format.
        assert!(!formats.toggle(ExportFormat::Tiff));
        assert_eq!(formats.to_vec(), vec![ExportFormat::Tiff]);
        assert!(!formats.is_multi());

        // Adding JPEG places it canonically before TIFF.
        assert!(formats.toggle(ExportFormat::Jpeg));
        assert!(formats.is_multi());
        assert_eq!(formats.to_vec(), vec![ExportFormat::Jpeg, ExportFormat::Tiff]);
        assert_eq!(formats.label_list(), "JPEG, TIFF");
        assert_eq!(formats.as_db_value(), "jpeg,tiff");
        assert_eq!(ExportFormats::parse_db_value("tiff,jpeg"), Some(formats));
        assert_eq!(
            ExportFormats::parse_db_value("jpeg"),
            Some(ExportFormats::single(ExportFormat::Jpeg))
        );
        assert_eq!(ExportFormats::parse_db_value(""), None);
        assert_eq!(ExportFormats::parse_db_value("jpeg,bogus"), None);

        // Removing TIFF leaves JPEG intact.
        assert!(formats.toggle(ExportFormat::Tiff));
        assert_eq!(formats.single_format(), Some(ExportFormat::Jpeg));
    }

    #[test]
    fn simultaneous_multi_format_export_writes_all_formats_and_handles_partial_skip_and_overwrite() {
        use exif::{In, Reader as ExifReader, Tag};

        let src = temp_dir("batch-multi-src");
        let dst = temp_dir("batch-multi-dst");
        let src_png16 = src.join("scene.png");
        let mut img16 = ImageBuffer::<Rgb<u16>, Vec<u16>>::new(32, 20);
        for (x, y, px) in img16.enumerate_pixels_mut() {
            *px = Rgb([(x * 2000) as u16, (y * 3000) as u16, (x * 19 + y * 37) as u16]);
        }
        img16.save(&src_png16).unwrap();

        let all_four = ExportFormats::from_iter_or_default(ExportFormat::ALL);
        let settings = ExportSettings {
            formats: all_four,
            tiff_bit_depth: ExportBitDepth::Bit16,
            tiff_compression: TiffCompression::Deflate,
            png_bit_depth: ExportBitDepth::Bit16,
            webp_lossless: false,
            webp_quality: 85,
            dpi: Some(300),
            ..folder_settings(dst.clone())
        };
        let plan = plan_export(std::slice::from_ref(&src_png16), &settings);
        assert_eq!(plan.total_outputs(), 4);

        let mut in_memory_gps = HashMap::new();
        in_memory_gps.insert(
            src_png16.clone(),
            Some(GpsOverride::Set {
                latitude: 48.2,
                longitude: 16.3,
                altitude: None,
            }),
        );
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
        let (_, finished) = wait_for_finish(&handle);
        assert_eq!(
            finished,
            ExportUpdate::Finished {
                exported: 4,
                skipped: 0,
                failed: 0,
                destination: Some(ExportFinishedDestination::Single(dst.clone())),
            }
        );

        // Verify all 4 files exist side by side with exact 16-bit preservation on TIFF & PNG.
        let expected_raw16 = img16.into_raw();
        for ext in ["tif", "png"] {
            let p = dst.join(format!("scene.{ext}"));
            let dec = image::open(&p).unwrap();
            assert_eq!(dec.color(), image::ColorType::Rgb16);
            assert_eq!(dec.into_rgb16().into_raw(), expected_raw16);
            let exif = ExifReader::new()
                .read_from_container(&mut BufReader::new(fs::File::open(&p).unwrap()))
                .unwrap();
            assert!(exif.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());
        }
        for ext in ["jpg", "webp"] {
            let p = dst.join(format!("scene.{ext}"));
            let dec = image::open(&p).unwrap();
            assert_eq!((dec.width(), dec.height()), (32, 20));
            let exif = ExifReader::new()
                .read_from_container(&mut BufReader::new(fs::File::open(&p).unwrap()))
                .unwrap();
            assert!(exif.get_field(Tag::GPSLatitude, In::PRIMARY).is_some());
        }

        // Partial Skip: remove scene.tif, keep scene.jpg, export JPEG+TIFF with Skip.
        fs::remove_file(dst.join("scene.tif")).unwrap();
        let jpeg_and_tiff =
            ExportFormats::from_iter_or_default([ExportFormat::Jpeg, ExportFormat::Tiff]);
        let skip_settings = ExportSettings {
            formats: jpeg_and_tiff,
            collision: ExportCollisionPolicy::Skip,
            ..folder_settings(dst.clone())
        };
        let handle_skip = run_export(
            plan_export(std::slice::from_ref(&src_png16), &skip_settings),
            skip_settings,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        let (_, finished_skip) = wait_for_finish(&handle_skip);
        assert_eq!(
            finished_skip,
            ExportUpdate::Finished {
                exported: 1,
                skipped: 1,
                failed: 0,
                destination: Some(ExportFinishedDestination::Single(dst.clone())),
            }
        );
        assert!(dst.join("scene.tif").is_file());

        // Partial self-overwrite refusal: JPEG + PNG into SameAsOriginal + Overwrite
        // writes scene.jpg cleanly while refusing to overwrite source scene.png.
        let jpeg_and_png =
            ExportFormats::from_iter_or_default([ExportFormat::Jpeg, ExportFormat::Png]);
        let partial_ow = ExportSettings {
            destination: ExportDestination::SameAsOriginal,
            formats: jpeg_and_png,
            collision: ExportCollisionPolicy::Overwrite,
            ..folder_settings(dst.clone())
        };
        let handle_ow = run_export(
            plan_export(std::slice::from_ref(&src_png16), &partial_ow),
            partial_ow,
            ExportContext::default(),
            || {},
        )
        .unwrap();
        let (_, finished_ow) = wait_for_finish(&handle_ow);
        assert!(matches!(
            finished_ow,
            ExportUpdate::Finished {
                exported: 1,
                skipped: 0,
                failed: 1,
                ..
            }
        ));
        assert!(src.join("scene.jpg").is_file());

        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }
}
