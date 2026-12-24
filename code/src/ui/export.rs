//! Embedded Export workspace: Left (Quick Scope + collapsible `+ Add from other
//! folders`), Center (Working Set chip + responsive Preview Grid), Right
//! (Export Presets & Settings), and a full-width bottom action bar.
//!
//! Pure presentation + lazy extra-folder preview worker (AGENTS.md):
//! - Working Set thumbnails reuse `LibraryState`'s already-decoded GPU textures
//!   directly (zero duplicate decoding or VRAM).
//! - A stage-local `ThumbWorker` is spawned lazily only when the user browses
//!   `+ Add from other folders`.
//! - Background full-resolution export execution (`ExportHandle`) is owned by
//!   `LowLabApp` so switching away mid-export immediately drops this workspace's
//!   `ThumbWorker`, `MountWatcher`, and extra-folder textures while the export
//!   continues in the background and feeds the `Export` header tab progress fill.

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;
use uuid::Uuid;

use crate::core::export::{
    ExportBitDepth, ExportCollisionPolicy, ExportDestination, ExportFinishedDestination,
    ExportFormat, ExportFormats, ExportSettings, ExportTarget, TiffCompression,
    DEFAULT_RESIZE_LONG_EDGE, MAX_EXPORT_DPI, MAX_JPEG_QUALITY, MAX_MAX_LONG_EDGE,
    MAX_WEBP_QUALITY, MIN_EXPORT_DPI, MIN_JPEG_QUALITY, MIN_MAX_LONG_EDGE, MIN_WEBP_QUALITY,
};
use crate::core::export_presets::{
    is_builtin_name, ExportPresetDefinition, ExportPresetDestination, ExportPresetValues,
};
use crate::core::fs_watch::MountWatcher;
use crate::core::import::is_safe_subfolder;
use crate::core::loader;
use crate::core::sidecar::VirtualEditSummary;
use crate::core::thumb_worker::{ListingOptions, ThumbResponse, ThumbWorker};
use crate::ui::folder_tree::{self, FolderTreeAction, TreeKind, TreeSelection, TreeState};
use crate::ui::header::{HeaderJobProgress, Stage};
use crate::ui::mounts;
use crate::ui::working_set_chip::{
    self, EmptyRecoveryAction, WorkingSetChipAction, WorkingSetSummary,
};

pub const FOOTER_HEIGHT: f32 = 46.0;
const MOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const MIN_CELL_EDGE: f32 = 150.0;
const MAX_CELL_EDGE: f32 = 220.0;
const CELL_LABEL_HEIGHT: f32 = 16.0;
const DEFAULT_EXPORT_DPI: u16 = 300;
const SECTION_TITLE_SIZE: f32 = 14.0;
const SECTION_CONTENT_INDENT: f32 = 8.0;

#[derive(Debug, PartialEq)]
struct GridLayout {
    columns: usize,
    cell_edge: f32,
}

fn grid_layout(available_width: f32, item_spacing: f32) -> GridLayout {
    let available_width = available_width.max(1.0);
    let columns = (((available_width + item_spacing) / (MIN_CELL_EDGE + item_spacing)).floor()
        as usize)
        .max(1);
    let spacing_width = item_spacing * columns.saturating_sub(1) as f32;
    let min_cell_edge = MIN_CELL_EDGE.min(available_width);
    let cell_edge =
        ((available_width - spacing_width) / columns as f32).clamp(min_cell_edge, MAX_CELL_EDGE);
    GridLayout { columns, cell_edge }
}

fn full_uv() -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
}

#[derive(Default)]
enum ListingState {
    #[default]
    NoFolder,
    Loading,
    Ready,
    Failed(String),
}

/// Top-level Quick Scope presets in the Export Left panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickScope {
    EditedInWorkingSet,
    AllInWorkingSet,
    LibrarySelection,
    CurrentPhoto,
}

impl QuickScope {
    const fn label(self) -> &'static str {
        match self {
            Self::EditedInWorkingSet => "Edited in Working Set",
            Self::AllInWorkingSet => "All in Working Set",
            Self::LibrarySelection => "Library selection",
            Self::CurrentPhoto => "Current photo",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CenterView {
    QuickScope(QuickScope),
    OtherFolder(PathBuf),
}

/// Last-used export settings passed from `AppPreferences` when opening the
/// Export workspace (and snapshotted back on stage exit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportInitialSettings {
    pub dest_dir: Option<PathBuf>,
    pub same_as_original: bool,
    pub formats: ExportFormats,
    pub jpeg_quality: u8,
    pub tiff_bit_depth: ExportBitDepth,
    pub tiff_compression: TiffCompression,
    pub png_bit_depth: ExportBitDepth,
    pub webp_lossless: bool,
    pub webp_quality: u8,
    pub max_long_edge: Option<u32>,
    pub dpi: Option<u16>,
    pub remove_metadata: bool,
    pub remove_gps: bool,
    pub collision: ExportCollisionPolicy,
}

/// Payload emitted when the user clicks `[ Export ]`.
pub struct ExportStartRequest {
    pub targets: Vec<ExportTarget>,
    pub settings: ExportSettings,
}

/// Request to save/update a user export preset via `PresetWorker`.
pub struct SaveExportPresetRequest {
    pub name: String,
    pub values: ExportPresetValues,
    pub existing: Option<(String, PathBuf)>,
}

/// Completed export summary delivered back to the workspace when an export
/// finishes while the user is on the Export stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportCompletion {
    pub exported: usize,
    pub skipped: usize,
    pub failed: usize,
    pub destination: Option<ExportFinishedDestination>,
    pub summary: String,
}

/// Commands emitted by the embedded Export workspace panels on a frame.
#[derive(Default)]
pub struct ExportAction {
    pub start_export: Option<ExportStartRequest>,
    pub save_preset: Option<SaveExportPresetRequest>,
    pub delete_preset: Option<(String, PathBuf)>,
    pub clear_working_set_filters: bool,
    pub go_to_library: bool,
    pub open_destination_folder: Option<PathBuf>,
    pub show_left_sidebar: bool,
}

impl ExportAction {
    pub fn merge(&mut self, other: Self) {
        if other.start_export.is_some() {
            self.start_export = other.start_export;
        }
        if other.save_preset.is_some() {
            self.save_preset = other.save_preset;
        }
        if other.delete_preset.is_some() {
            self.delete_preset = other.delete_preset;
        }
        self.clear_working_set_filters |= other.clear_working_set_filters;
        self.go_to_library |= other.go_to_library;
        if other.open_destination_folder.is_some() {
            self.open_destination_folder = other.open_destination_folder;
        }
        self.show_left_sidebar |= other.show_left_sidebar;
    }
}

/// Transient UI state for one visit to the embedded Export stage; dropped on
/// stage exit so any lazily spawned `ThumbWorker`, `MountWatcher`, and extra-
/// folder GPU textures are freed immediately (AGENTS.md memory rules).
pub struct ExportWorkspace {
    working_set_files: Vec<PathBuf>,
    working_set_lookup: HashSet<PathBuf>,
    edited_paths: HashSet<PathBuf>,
    /// Per-photo Virtual Edit summaries (only populated for photos with `>1`
    /// Virtual Edit, or sidecar-backed edits from extra folders).
    photo_edits: HashMap<PathBuf, Vec<VirtualEditSummary>>,
    library_selection: Vec<PathBuf>,
    current_photo: Option<PathBuf>,
    active_quick_scope: QuickScope,
    center_view: CenterView,
    /// True once the user explicitly clicks a Quick Scope or toggles any photo,
    /// so async `ThumbWorker` metadata arrival never overwrites manual choices.
    user_modified_selection: bool,
    /// Selected photos mapped to their checked Virtual Edit `Uuid`s.
    /// An empty `HashSet` represents the photo's active edit (single-edit or
    /// non-RAW photos).
    selected_edits: HashMap<PathBuf, HashSet<Uuid>>,

    // Optional "+ Add from other folders" state (collapsed by default).
    other_folders_expanded: bool,
    roots: Vec<PathBuf>,
    fallback_root: Option<PathBuf>,
    source_tree: TreeState,
    extra_folder: Option<PathBuf>,
    extra_listing_generation: u64,
    extra_listing_state: ListingState,
    extra_files: Vec<PathBuf>,
    extra_thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    extra_worker: Option<ThumbWorker>,

    // Right-panel Presets & Export Settings state.
    drives: Vec<mounts::Drive>,
    dest_tree: TreeState,
    dest_folder: Option<PathBuf>,
    dest_input: String,
    same_as_original: bool,
    subfolder: String,
    formats: ExportFormats,
    jpeg_quality: u8,
    tiff_bit_depth: ExportBitDepth,
    tiff_compression: TiffCompression,
    png_bit_depth: ExportBitDepth,
    webp_lossless: bool,
    webp_quality: u8,
    resize_enabled: bool,
    max_long_edge: u32,
    dpi_enabled: bool,
    dpi: u16,
    remove_metadata: bool,
    remove_gps: bool,
    collision: ExportCollisionPolicy,
    active_preset_id: Option<String>,
    saving_preset: bool,
    preset_name_input: String,
    preset_error: Option<String>,
    confirm_delete_preset: bool,
    mount_watcher: Option<MountWatcher>,
    next_mount_scan: Instant,

    // Completion feedback for the bottom bar (kept visible until selection
    // changes or another export starts).
    last_completion: Option<ExportCompletion>,
    selection_changed_since_completion: bool,
}

impl ExportWorkspace {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        roots: &[PathBuf],
        initial_folder: Option<PathBuf>,
        working_set_files: Vec<PathBuf>,
        edited_paths: HashSet<PathBuf>,
        photo_edits: HashMap<PathBuf, Vec<VirtualEditSummary>>,
        current_photo: Option<PathBuf>,
        initial: ExportInitialSettings,
        ctx: egui::Context,
    ) -> Self {
        let mount_watcher = match MountWatcher::new(ctx) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                eprintln!("[lowlab] export drive notifications unavailable: {error}");
                None
            }
        };

        let drives = mounts::drives();
        let mut source_tree = TreeState::new();
        for root in roots {
            source_tree.open(root);
        }

        let start_folder = initial_folder
            .filter(|folder| folder.is_dir())
            .or_else(|| roots.iter().find(|root| root.is_dir()).cloned());
        let fallback_root = if roots.is_empty() {
            start_folder.clone()
        } else {
            None
        };
        if let Some(folder) = start_folder.as_deref() {
            expand_ancestors(&mut source_tree, folder);
        }

        let current_photo = current_photo
            .filter(|path| path.is_file() && loader::is_importable_image(path));

        let dest_folder = initial
            .dest_dir
            .filter(|path| path.is_dir())
            .or_else(default_destination_folder)
            .or_else(|| drives.first().map(|drive| drive.mount_point.clone()))
            .or_else(|| roots.first().cloned());
        let dest_input = dest_folder
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let mut dest_tree = TreeState::new();
        if let Some(dest) = dest_folder.as_deref() {
            expand_ancestors(&mut dest_tree, dest);
        }

        let (resize_enabled, max_long_edge) = match initial.max_long_edge {
            Some(px) => (true, px.clamp(MIN_MAX_LONG_EDGE, MAX_MAX_LONG_EDGE)),
            None => (false, DEFAULT_RESIZE_LONG_EDGE),
        };
        let (dpi_enabled, dpi) = match initial.dpi {
            Some(d) => (true, d.clamp(MIN_EXPORT_DPI, MAX_EXPORT_DPI)),
            None => (false, DEFAULT_EXPORT_DPI),
        };

        let working_set_lookup: HashSet<PathBuf> = working_set_files.iter().cloned().collect();
        let mut ws = Self {
            working_set_files,
            working_set_lookup,
            edited_paths,
            photo_edits,
            library_selection: Vec::new(),
            current_photo,
            active_quick_scope: QuickScope::AllInWorkingSet,
            center_view: CenterView::QuickScope(QuickScope::AllInWorkingSet),
            user_modified_selection: false,
            selected_edits: HashMap::new(),
            other_folders_expanded: false,
            roots: roots.to_vec(),
            fallback_root,
            source_tree,
            extra_folder: None,
            extra_listing_generation: 0,
            extra_listing_state: ListingState::NoFolder,
            extra_files: Vec::new(),
            extra_thumbs: HashMap::new(),
            extra_worker: None,
            drives,
            dest_tree,
            dest_folder,
            dest_input,
            same_as_original: initial.same_as_original,
            subfolder: String::new(),
            formats: initial.formats,
            jpeg_quality: initial
                .jpeg_quality
                .clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
            tiff_bit_depth: initial.tiff_bit_depth,
            tiff_compression: initial.tiff_compression,
            png_bit_depth: initial.png_bit_depth,
            webp_lossless: initial.webp_lossless,
            webp_quality: initial
                .webp_quality
                .clamp(MIN_WEBP_QUALITY, MAX_WEBP_QUALITY),
            resize_enabled,
            max_long_edge,
            dpi_enabled,
            dpi,
            remove_metadata: initial.remove_metadata,
            remove_gps: initial.remove_gps,
            collision: initial.collision,
            active_preset_id: None,
            saving_preset: false,
            preset_name_input: String::new(),
            preset_error: None,
            confirm_delete_preset: false,
            mount_watcher,
            next_mount_scan: Instant::now() + MOUNT_REFRESH_INTERVAL,
            last_completion: None,
            selection_changed_since_completion: false,
        };
        ws.apply_default_scope();
        ws
    }

    /// Returns the default Virtual Edit UUID set for `path`:
    /// - Single-edit or non-RAW photos return an empty set (active edit).
    /// - Multi-edit photos under `edited_only = true` (`EditedInWorkingSet`)
    ///   pre-check all non-neutral Virtual Edits (falling back to active).
    /// - Multi-edit photos under `edited_only = false` (`AllInWorkingSet`,
    ///   `LibrarySelection`, `CurrentPhoto`, manual tile click) pre-check the
    ///   active Virtual Edit only.
    fn default_edit_set(&self, path: &Path, edited_only: bool) -> HashSet<Uuid> {
        let Some(edits) = self.photo_edits.get(path).filter(|e| e.len() > 1) else {
            return HashSet::new();
        };
        if edited_only {
            let edited: HashSet<Uuid> = edits
                .iter()
                .filter(|edit| edit.is_edited)
                .map(|edit| edit.id)
                .collect();
            if !edited.is_empty() {
                return edited;
            }
        }
        edits
            .iter()
            .find(|edit| edit.is_active)
            .or_else(|| edits.first())
            .map(|edit| [edit.id].into_iter().collect())
            .unwrap_or_default()
    }

    fn select_photo_default(&mut self, path: PathBuf, edited_only: bool) {
        let set = self.default_edit_set(&path, edited_only);
        self.selected_edits.insert(path, set);
    }

    fn is_photo_selected(&self, path: &Path) -> bool {
        self.selected_edits.contains_key(path)
    }

    fn total_edit_output_count(&self) -> usize {
        self.selected_edits
            .iter()
            .map(|(path, ids)| {
                let is_multi = self
                    .photo_edits
                    .get(path)
                    .is_some_and(|edits| edits.len() > 1);
                if is_multi && !ids.is_empty() {
                    ids.len()
                } else {
                    1
                }
            })
            .sum()
    }

    fn total_output_count(&self) -> usize {
        self.total_edit_output_count() * self.formats.len()
    }

    /// Evaluates the automatic default Quick Scope:
    /// 1. `EditedInWorkingSet` when `edited > 0`
    /// 2. `AllInWorkingSet` when `working_set > 0`
    /// 3. `CurrentPhoto` when Working Set is empty but a photo is open
    /// 4. Empty `AllInWorkingSet` otherwise (Center renders empty recovery).
    fn apply_default_scope(&mut self) {
        self.selected_edits.clear();
        let edited = self.edited_in_working_set();
        if !edited.is_empty() {
            self.active_quick_scope = QuickScope::EditedInWorkingSet;
            self.center_view = CenterView::QuickScope(QuickScope::EditedInWorkingSet);
            for path in edited {
                self.select_photo_default(path, true);
            }
        } else if !self.working_set_files.is_empty() {
            self.active_quick_scope = QuickScope::AllInWorkingSet;
            self.center_view = CenterView::QuickScope(QuickScope::AllInWorkingSet);
            let files = self.working_set_files.clone();
            for path in files {
                self.select_photo_default(path, false);
            }
        } else if let Some(photo) = self.current_photo.clone() {
            self.active_quick_scope = QuickScope::CurrentPhoto;
            self.center_view = CenterView::QuickScope(QuickScope::CurrentPhoto);
            self.select_photo_default(photo, false);
        } else {
            self.active_quick_scope = QuickScope::AllInWorkingSet;
            self.center_view = CenterView::QuickScope(QuickScope::AllInWorkingSet);
        }
    }

    /// Syncs fresh Working Set files, edited flags, and Virtual Edit summaries
    /// discovered asynchronously (or after `[× Clear]` filters).
    ///
    /// When `reset_selection` is false, never overwrites manual user selections.
    pub fn sync_working_set(
        &mut self,
        working_set_files: Vec<PathBuf>,
        edited_paths: HashSet<PathBuf>,
        photo_edits: HashMap<PathBuf, Vec<VirtualEditSummary>>,
        reset_selection: bool,
    ) {
        self.working_set_lookup = working_set_files.iter().cloned().collect();
        self.working_set_files = working_set_files;
        self.edited_paths = edited_paths;
        for (path, edits) in photo_edits {
            if edits.len() > 1 {
                self.photo_edits.insert(path, edits);
            } else {
                self.photo_edits.remove(&path);
            }
        }

        if reset_selection {
            self.user_modified_selection = false;
            self.selection_changed_since_completion = true;
            self.apply_default_scope();
        } else if !self.user_modified_selection
            && matches!(self.center_view, CenterView::QuickScope(_))
        {
            self.apply_default_scope();
        }
    }

    /// Updates the optional Library multi-selection snapshot surfaced as a
    /// 1-click Quick Scope button when `paths.len() > 1` (without altering the
    /// shared Working Set per ADR-0001).
    pub fn set_library_selection(&mut self, paths: Vec<PathBuf>) {
        self.library_selection = paths;
    }

    /// Clicks a Quick Scope item in the Left panel.
    ///
    /// - Switching to a **different** Quick Scope updates selection:
    ///   - `EditedInWorkingSet` / `AllInWorkingSet` replace only the Working Set
    ///     subset of `selected_edits` (preserving any extra-folder picks).
    ///   - `CurrentPhoto` selects only the active photo.
    /// - Returning from `OtherFolder` to the **already-active** Quick Scope
    ///   restores the center view without overwriting manual per-photo toggles.
    pub fn select_quick_scope(&mut self, scope: QuickScope) {
        let returning_to_same = matches!(self.center_view, CenterView::OtherFolder(_))
            && self.active_quick_scope == scope;
        self.center_view = CenterView::QuickScope(scope);
        if returning_to_same {
            return;
        }

        self.active_quick_scope = scope;
        self.user_modified_selection = true;
        self.selection_changed_since_completion = true;
        match scope {
            QuickScope::EditedInWorkingSet => {
                self.selected_edits
                    .retain(|path, _| !self.working_set_lookup.contains(path));
                for path in self.edited_in_working_set() {
                    self.select_photo_default(path, true);
                }
            }
            QuickScope::AllInWorkingSet => {
                self.selected_edits
                    .retain(|path, _| !self.working_set_lookup.contains(path));
                let files = self.working_set_files.clone();
                for path in files {
                    self.select_photo_default(path, false);
                }
            }
            QuickScope::LibrarySelection => {
                self.selected_edits.clear();
                let sel = self.library_selection.clone();
                for path in sel {
                    self.select_photo_default(path, false);
                }
            }
            QuickScope::CurrentPhoto => {
                self.selected_edits.clear();
                if let Some(photo) = self.current_photo.clone() {
                    self.select_photo_default(photo, false);
                }
            }
        }
    }

    /// Expands `+ Add from other folders` and opens the first available folder
    /// when none is browsed yet (used by empty-Working-Set recovery).
    pub fn expand_other_folders(&mut self) {
        self.other_folders_expanded = true;
        if self.extra_folder.is_none() {
            let first_folder = self
                .roots
                .iter()
                .find(|root| root.is_dir())
                .cloned()
                .or_else(|| self.fallback_root.clone().filter(|dir| dir.is_dir()));
            if let Some(folder) = first_folder {
                self.request_folder(folder);
            }
        }
    }

    /// Clears only selections that were added from outside the active Working Set.
    pub fn clear_extra_folder_selections(&mut self) {
        let before = self.selected_edits.len();
        self.selected_edits
            .retain(|path, _| self.working_set_lookup.contains(path));
        if self.selected_edits.len() != before {
            self.user_modified_selection = true;
            self.selection_changed_since_completion = true;
        }
    }

    /// Snapshots editable export preferences back into `ExportInitialSettings`
    /// so switching away from Export preserves the user's configuration
    /// without discarding `preserved_dir` when `SameAsOriginal` is checked.
    pub fn to_initial_settings(&self, preserved_dir: Option<PathBuf>) -> ExportInitialSettings {
        let dest_dir = if self.same_as_original {
            preserved_dir
        } else {
            self.dest_folder.clone().or(preserved_dir)
        };
        ExportInitialSettings {
            dest_dir,
            same_as_original: self.same_as_original,
            formats: self.formats,
            jpeg_quality: self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
            tiff_bit_depth: self.tiff_bit_depth,
            tiff_compression: self.tiff_compression,
            png_bit_depth: self.png_bit_depth,
            webp_lossless: self.webp_lossless,
            webp_quality: self.webp_quality.clamp(MIN_WEBP_QUALITY, MAX_WEBP_QUALITY),
            max_long_edge: self.current_max_long_edge(),
            dpi: self.current_dpi(),
            remove_metadata: self.remove_metadata,
            remove_gps: self.remove_gps,
            collision: self.collision,
        }
    }

    /// True only while an extra-folder listing or its thumbnails are still
    /// streaming from `extra_worker`.
    pub fn is_loading(&self) -> bool {
        if !matches!(self.center_view, CenterView::OtherFolder(_)) {
            return false;
        }
        matches!(self.extra_listing_state, ListingState::Loading)
            || (self.extra_worker.is_some()
                && self
                    .extra_files
                    .iter()
                    .any(|path| !self.extra_thumbs.contains_key(path)))
    }

    /// Called by `LowLabApp` when a background export finishes while the user
    /// is on the Export stage. Keeps `selected` intact so re-exporting with a
    /// second preset (`Print` -> `Web`) takes two clicks.
    pub fn on_export_finished(&mut self, completion: ExportCompletion) {
        self.last_completion = Some(completion);
        self.selection_changed_since_completion = false;
    }

    /// Called by `LowLabApp` after `PresetWorker` finishes saving a preset.
    pub fn on_preset_saved(&mut self, id: String) {
        self.active_preset_id = Some(id);
        self.saving_preset = false;
        self.preset_name_input.clear();
        self.preset_error = None;
        self.confirm_delete_preset = false;
    }

    /// Called by `LowLabApp` after `PresetWorker` deletes a user preset.
    pub fn on_preset_deleted(&mut self, id: &str) {
        if self.active_preset_id.as_deref() == Some(id) {
            self.active_preset_id = None;
        }
        self.confirm_delete_preset = false;
        self.preset_error = None;
    }

    /// Displays an inline error message in the Presets section.
    pub fn set_preset_error(&mut self, error: String) {
        self.preset_error = Some(error);
    }

    /// Non-blocking per-frame poll of the drive watcher and lazy extra-folder
    /// thumbnail worker.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let notified = self
            .mount_watcher
            .as_mut()
            .is_some_and(MountWatcher::take_changed);
        let fallback_due = now >= self.next_mount_scan;
        if fallback_due {
            if let Some(watcher) = self.mount_watcher.as_mut() {
                watcher.refresh_paths();
            }
            self.next_mount_scan = now + MOUNT_REFRESH_INTERVAL;
        }
        if notified || fallback_due {
            self.refresh_drives();
        }

        if let Some(worker) = self.extra_worker.as_ref() {
            for response in worker.drain_responses() {
                self.apply_thumb_response(ctx, response);
                ctx.request_repaint();
            }
        }
    }

    fn is_edited(&self, path: &Path) -> bool {
        self.edited_paths.contains(path)
    }

    fn edited_in_working_set(&self) -> Vec<PathBuf> {
        self.working_set_files
            .iter()
            .filter(|path| self.edited_paths.contains(*path))
            .cloned()
            .collect()
    }

    fn edited_in_working_set_count(&self) -> usize {
        self.working_set_files
            .iter()
            .filter(|path| self.edited_paths.contains(*path))
            .count()
    }

    fn working_set_selected_count(&self) -> usize {
        self.selected_edits
            .keys()
            .filter(|path| self.working_set_lookup.contains(*path))
            .count()
    }

    fn extra_selected_count(&self) -> usize {
        self.selected_edits
            .keys()
            .filter(|path| !self.working_set_lookup.contains(*path))
            .count()
    }

    fn visible_files_for_active_view(&self) -> Vec<PathBuf> {
        match &self.center_view {
            CenterView::QuickScope(QuickScope::EditedInWorkingSet) => self.edited_in_working_set(),
            CenterView::QuickScope(QuickScope::AllInWorkingSet) => self.working_set_files.clone(),
            CenterView::QuickScope(QuickScope::LibrarySelection) => self.library_selection.clone(),
            CenterView::QuickScope(QuickScope::CurrentPhoto) => {
                self.current_photo.iter().cloned().collect()
            }
            CenterView::OtherFolder(_) => self.extra_files.clone(),
        }
    }

    fn apply_thumb_response(&mut self, ctx: &egui::Context, response: ThumbResponse) {
        match response {
            ThumbResponse::Listing {
                folder,
                generation,
                files,
                error,
                ..
            } => {
                if generation == self.extra_listing_generation
                    && self.extra_folder.as_deref() == folder.as_deref()
                {
                    self.extra_files = files;
                    self.extra_listing_state = match error {
                        Some(error) => ListingState::Failed(error),
                        None => ListingState::Ready,
                    };
                }
            }
            ThumbResponse::Thumb {
                generation,
                path,
                image,
                ..
            } => {
                if generation != self.extra_listing_generation
                    || self.extra_thumbs.contains_key(&path)
                {
                    return;
                }
                let texture = image.map(|thumb| {
                    ctx.load_texture(
                        format!("lowlab-export-thumb:{}", path.display()),
                        egui::ColorImage::from_rgb(thumb.size, &thumb.rgb8),
                        egui::TextureOptions::LINEAR,
                    )
                });
                self.extra_thumbs.insert(path, texture);
            }
            ThumbResponse::Metadata {
                generation,
                path,
                sidecar_has_edits,
                sidecar_edits,
                ..
            } => {
                if generation != self.extra_listing_generation {
                    return;
                }
                if sidecar_has_edits == Some(true) {
                    self.edited_paths.insert(path.clone());
                }
                if let Some(edits) = sidecar_edits {
                    if edits.len() > 1 {
                        self.photo_edits.insert(path.clone(), edits);
                        // If the user already checked this extra-folder photo
                        // before metadata arrived, seed its active edit ID.
                        if let Some(set) = self.selected_edits.get(&path) {
                            if set.is_empty() {
                                let default_set = self.default_edit_set(&path, false);
                                self.selected_edits.insert(path, default_set);
                            }
                        }
                    } else {
                        self.photo_edits.remove(&path);
                    }
                }
            }
            ThumbResponse::Complete { .. } => {}
        }
    }

    fn ensure_extra_worker(&mut self) {
        if self.extra_worker.is_none() {
            match ThumbWorker::spawn() {
                Ok(worker) => self.extra_worker = Some(worker),
                Err(error) => {
                    eprintln!("[lowlab] export thumbnails unavailable: {error}");
                }
            }
        }
    }

    fn request_folder(&mut self, folder: PathBuf) {
        self.ensure_extra_worker();
        self.extra_listing_generation = self.extra_listing_generation.wrapping_add(1);
        self.extra_folder = Some(folder.clone());
        self.center_view = CenterView::OtherFolder(folder.clone());
        self.extra_files.clear();
        self.extra_listing_state = ListingState::Loading;
        if let Some(worker) = self.extra_worker.as_ref() {
            worker.request_with_options(
                folder,
                self.extra_listing_generation,
                ListingOptions {
                    include_subfolders: true,
                    images_only: true,
                    raw_only: false,
                    include_metadata: true,
                    compute_fingerprints: false,
                },
            );
        } else {
            self.extra_listing_state = ListingState::Failed("thumbnail worker unavailable".into());
        }
    }

    fn refresh_drives(&mut self) {
        let drives = mounts::drives();
        if drives == self.drives {
            return;
        }
        let removed_mounts: Vec<PathBuf> = self
            .drives
            .iter()
            .filter(|old| !drives.contains(old))
            .map(|drive| drive.mount_point.clone())
            .collect();
        for mount in removed_mounts {
            self.dest_tree.forget_below(&mount);
        }
        self.drives = drives;
    }

    fn set_destination_from_tree(&mut self, path: PathBuf) {
        self.dest_input = path.display().to_string();
        self.dest_folder = Some(path);
    }

    fn sync_destination_from_input(&mut self) {
        match parse_existing_directory(&self.dest_input) {
            Some(path) => {
                expand_ancestors(&mut self.dest_tree, &path);
                self.dest_folder = Some(path);
            }
            None => {
                self.dest_folder = None;
            }
        }
    }

    fn current_max_long_edge(&self) -> Option<u32> {
        self.resize_enabled
            .then_some(self.max_long_edge.clamp(MIN_MAX_LONG_EDGE, MAX_MAX_LONG_EDGE))
    }

    fn current_dpi(&self) -> Option<u16> {
        self.dpi_enabled
            .then_some(self.dpi.clamp(MIN_EXPORT_DPI, MAX_EXPORT_DPI))
    }

    fn apply_preset(&mut self, preset: &ExportPresetDefinition) {
        let v = &preset.values;
        self.formats = v.formats;
        if v.formats.contains(ExportFormat::Jpeg) {
            self.jpeg_quality = v.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY);
        }
        if v.formats.contains(ExportFormat::Tiff) {
            self.tiff_bit_depth = v.tiff_bit_depth;
            self.tiff_compression = v.tiff_compression;
        }
        if v.formats.contains(ExportFormat::Png) {
            self.png_bit_depth = v.png_bit_depth;
        }
        if v.formats.contains(ExportFormat::Webp) {
            self.webp_lossless = v.webp_lossless;
            self.webp_quality = v.webp_quality.clamp(MIN_WEBP_QUALITY, MAX_WEBP_QUALITY);
        }
        match v.max_long_edge {
            Some(px) => {
                self.resize_enabled = true;
                self.max_long_edge = px.clamp(MIN_MAX_LONG_EDGE, MAX_MAX_LONG_EDGE);
            }
            None => {
                self.resize_enabled = false;
            }
        }
        match v.dpi {
            Some(dpi) => {
                self.dpi_enabled = true;
                self.dpi = dpi.clamp(MIN_EXPORT_DPI, MAX_EXPORT_DPI);
            }
            None => {
                self.dpi_enabled = false;
            }
        }
        self.remove_metadata = v.remove_metadata;
        self.remove_gps = v.remove_gps;
        self.collision = v.collision;

        if let Some(dest) = v.destination.as_ref() {
            match &dest.mode {
                ExportDestination::SameAsOriginal => {
                    self.same_as_original = true;
                }
                ExportDestination::Folder { path } => {
                    self.same_as_original = false;
                    self.dest_input = path.display().to_string();
                    self.sync_destination_from_input();
                }
            }
            self.subfolder = dest.subfolder.clone().unwrap_or_default();
        }

        self.active_preset_id = Some(preset.id.clone());
        self.confirm_delete_preset = false;
        self.preset_error = None;
    }

    fn matches_preset(&self, preset: &ExportPresetDefinition) -> bool {
        let v = &preset.values;
        if self.formats != v.formats {
            return false;
        }
        let codec_matches = v.formats.iter().all(|format| match format {
            ExportFormat::Jpeg => self.jpeg_quality == v.jpeg_quality,
            ExportFormat::Tiff => {
                self.tiff_bit_depth == v.tiff_bit_depth
                    && self.tiff_compression == v.tiff_compression
            }
            ExportFormat::Png => self.png_bit_depth == v.png_bit_depth,
            ExportFormat::Webp => {
                self.webp_lossless == v.webp_lossless
                    && (self.webp_lossless || self.webp_quality == v.webp_quality)
            }
        });
        let output_matches = codec_matches
            && self.current_max_long_edge() == v.max_long_edge
            && self.current_dpi() == v.dpi
            && self.remove_metadata == v.remove_metadata
            && self.remove_gps == v.remove_gps
            && self.collision == v.collision;
        if !output_matches {
            return false;
        }
        match v.destination.as_ref() {
            None => true,
            Some(dest) => {
                let sub = self.subfolder.trim();
                let current_sub = (!sub.is_empty()).then_some(sub);
                let mode_matches = match &dest.mode {
                    ExportDestination::SameAsOriginal => self.same_as_original,
                    ExportDestination::Folder { path } => {
                        !self.same_as_original
                            && Path::new(self.dest_input.trim()) == path.as_path()
                    }
                };
                mode_matches && current_sub == dest.subfolder.as_deref()
            }
        }
    }

    fn capture_preset_values(&self) -> Result<ExportPresetValues, &'static str> {
        let subfolder = match self.subfolder.trim() {
            "" => None,
            sub if is_safe_subfolder(sub) => Some(sub.to_string()),
            _ => return Err("Use one relative subfolder name without /, \\, . or .."),
        };
        let mode = if self.same_as_original {
            ExportDestination::SameAsOriginal
        } else {
            let trimmed = self.dest_input.trim();
            if trimmed.is_empty() {
                return Err("Choose a destination folder or enable Same as original folder");
            }
            ExportDestination::Folder {
                path: PathBuf::from(trimmed),
            }
        };
        Ok(ExportPresetValues {
            formats: self.formats,
            jpeg_quality: self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
            tiff_bit_depth: self.tiff_bit_depth,
            tiff_compression: self.tiff_compression,
            png_bit_depth: self.png_bit_depth,
            webp_lossless: self.webp_lossless,
            webp_quality: self.webp_quality.clamp(MIN_WEBP_QUALITY, MAX_WEBP_QUALITY),
            max_long_edge: self.current_max_long_edge(),
            dpi: self.current_dpi(),
            remove_metadata: self.remove_metadata,
            remove_gps: self.remove_gps,
            collision: self.collision,
            destination: Some(ExportPresetDestination { mode, subfolder }),
        })
    }

    fn settings(&self) -> Option<ExportSettings> {
        let destination = if self.same_as_original {
            ExportDestination::SameAsOriginal
        } else {
            let dest_folder = self.dest_folder.as_ref().filter(|path| path.is_dir())?;
            ExportDestination::Folder {
                path: dest_folder.clone(),
            }
        };
        let subfolder = match self.subfolder.trim() {
            "" => None,
            sub if is_safe_subfolder(sub) => Some(sub.to_string()),
            _ => return None,
        };
        Some(ExportSettings {
            destination,
            subfolder,
            formats: self.formats,
            jpeg_quality: self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
            tiff_bit_depth: self.tiff_bit_depth,
            tiff_compression: self.tiff_compression,
            png_bit_depth: self.png_bit_depth,
            webp_lossless: self.webp_lossless,
            webp_quality: self.webp_quality.clamp(MIN_WEBP_QUALITY, MAX_WEBP_QUALITY),
            max_long_edge: self.current_max_long_edge(),
            dpi: self.current_dpi(),
            remove_metadata: self.remove_metadata,
            remove_gps: self.remove_gps,
            collision: self.collision,
        })
    }

    fn build_start_request(&mut self) -> Option<ExportStartRequest> {
        let settings = self.settings()?;
        if self.selected_edits.is_empty() {
            return None;
        }
        let mut paths: Vec<PathBuf> = self.selected_edits.keys().cloned().collect();
        paths.sort();
        let targets: Vec<ExportTarget> = paths
            .into_iter()
            .map(|source| {
                let edit_ids = match (
                    self.photo_edits.get(&source).filter(|e| e.len() > 1),
                    self.selected_edits.get(&source),
                ) {
                    (Some(edits), Some(chosen)) if !chosen.is_empty() => edits
                        .iter()
                        .filter(|edit| chosen.contains(&edit.id))
                        .map(|edit| edit.id)
                        .collect(),
                    _ => Vec::new(),
                };
                ExportTarget { source, edit_ids }
            })
            .collect();
        self.last_completion = None;
        self.selection_changed_since_completion = false;
        Some(ExportStartRequest { targets, settings })
    }

    fn destination_preview_text(&self) -> Option<String> {
        let settings = self.settings()?;
        match settings.single_destination_folder().ok()? {
            Some(path) => Some(path.display().to_string()),
            None => {
                let sub = settings.validated_subfolder().ok().flatten();
                let mut parents = self
                    .selected_edits
                    .keys()
                    .filter_map(|file| file.parent().map(Path::to_path_buf));
                let first_parent = parents.next();
                let single_parent =
                    first_parent.filter(|first| parents.all(|other| other == *first));
                if let Some(parent) = single_parent {
                    let target = match sub {
                        Some(sub) => parent.join(sub),
                        None => parent,
                    };
                    Some(target.display().to_string())
                } else {
                    Some(match sub {
                        Some(sub) => format!("<original folder>/{sub}"),
                        None => "<original folder>".to_string(),
                    })
                }
            }
        }
    }
}

fn expand_ancestors(tree: &mut TreeState, path: &Path) {
    let mut current = Some(path);
    while let Some(dir) = current {
        tree.open(dir);
        current = dir.parent();
    }
}

fn default_destination_folder() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

fn parse_existing_directory(input: &str) -> Option<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    path.is_dir().then_some(path)
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(SECTION_TITLE_SIZE).strong());
    ui.add_space(2.0);
}

fn short_filename(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Shell Left panel: Quick Scope (`Edited in Working Set`, `All in Working Set`,
/// `Current photo`) plus collapsible `+ Add from other folders` Library tree.
/// Returns `true` if the user clicked `"Go to Library"` when no roots exist.
pub fn show_scope_panel(ui: &mut egui::Ui, ws: &mut ExportWorkspace) -> bool {
    let mut go_to_library = false;
    ui.add_space(4.0);
    ui.label(egui::RichText::new("Export Scope").strong());
    ui.separator();

    let edited_count = ws.edited_in_working_set_count();
    let total_ws_count = ws.working_set_files.len();
    let current_name = ws.current_photo.as_deref().map(short_filename);

    let active_scope_in_center = match ws.center_view {
        CenterView::QuickScope(scope) => Some(scope),
        CenterView::OtherFolder(_) => None,
    };

    if scope_row(
        ui,
        QuickScope::EditedInWorkingSet.label(),
        &edited_count.to_string(),
        None,
        active_scope_in_center == Some(QuickScope::EditedInWorkingSet),
        edited_count > 0,
        if edited_count > 0 {
            "Pre-check edited photos in the active Working Set"
        } else {
            "No edited photos in the active Working Set"
        },
    ) {
        ws.select_quick_scope(QuickScope::EditedInWorkingSet);
    }

    if scope_row(
        ui,
        QuickScope::AllInWorkingSet.label(),
        &total_ws_count.to_string(),
        None,
        active_scope_in_center == Some(QuickScope::AllInWorkingSet),
        total_ws_count > 0,
        if total_ws_count > 0 {
            "Pre-check every photo in the active Working Set"
        } else {
            "No photos in the active Working Set"
        },
    ) {
        ws.select_quick_scope(QuickScope::AllInWorkingSet);
    }

    if ws.library_selection.len() > 1 {
        let sel_count = ws.library_selection.len();
        if scope_row(
            ui,
            QuickScope::LibrarySelection.label(),
            &sel_count.to_string(),
            None,
            active_scope_in_center == Some(QuickScope::LibrarySelection),
            true,
            "Export the photos currently selected in Library",
        ) {
            ws.select_quick_scope(QuickScope::LibrarySelection);
        }
    }

    let current_count = if current_name.is_some() { "1" } else { "0" };
    let current_tip = match &current_name {
        Some(name) => format!("Export only the current photo ({name})"),
        None => "No photo is currently open or selected".to_string(),
    };
    if scope_row(
        ui,
        QuickScope::CurrentPhoto.label(),
        current_count,
        current_name.as_deref(),
        active_scope_in_center == Some(QuickScope::CurrentPhoto),
        current_name.is_some(),
        &current_tip,
    ) {
        ws.select_quick_scope(QuickScope::CurrentPhoto);
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);

    let toggle_label = if ws.other_folders_expanded {
        "▾ Add from other folders"
    } else {
        "+ Add from other folders"
    };
    let toggle = ui
        .add(
            egui::Button::new(egui::RichText::new(toggle_label).small().strong())
                .frame(false),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Browse other Library folders to include additional photos in this export");
    if toggle.clicked() {
        ws.other_folders_expanded = !ws.other_folders_expanded;
    }

    let extra_selected = ws.extra_selected_count();
    if extra_selected > 0 {
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            let noun = if extra_selected == 1 { "photo" } else { "photos" };
            ui.label(
                egui::RichText::new(format!("+{extra_selected} extra {noun}"))
                    .small()
                    .color(ui.visuals().selection.stroke.color),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("Clear")
                    .on_hover_text("Remove photos added from other folders")
                    .clicked()
                {
                    ws.clear_extra_folder_selections();
                }
            });
        });
    }

    if !ws.other_folders_expanded {
        return go_to_library;
    }

    ui.add_space(4.0);
    let source_roots: Vec<PathBuf> = if !ws.roots.is_empty() {
        ws.roots.clone()
    } else if let Some(fallback) = ws.fallback_root.clone() {
        vec![fallback]
    } else {
        ui.label(
            egui::RichText::new(
                "No root folders configured.\nAdd one in the Library sidebar first.",
            )
            .small()
            .weak(),
        );
        ui.add_space(6.0);
        if ui.button("Go to Library").clicked() {
            go_to_library = true;
        }
        return go_to_library;
    };

    let highlighted_folder = match &ws.center_view {
        CenterView::OtherFolder(path) => Some(path.as_path()),
        CenterView::QuickScope(_) => None,
    };
    let mut navigated = None;
    egui::ScrollArea::vertical()
        .id_salt("lowlab-export-source-tree")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for root in &source_roots {
                if let Some(FolderTreeAction::Navigate(path)) = folder_tree::folder_node(
                    ui,
                    &mut ws.source_tree,
                    root,
                    0,
                    TreeKind::Navigate,
                    egui::Id::new(("export-source", root)),
                    TreeSelection {
                        folder: highlighted_folder,
                        file: None,
                        show_files: false,
                        ..Default::default()
                    },
                ) {
                    navigated = Some(path);
                }
            }
        });
    if let Some(path) = navigated {
        ws.request_folder(path);
    }

    go_to_library
}

fn scope_row(
    ui: &mut egui::Ui,
    label: &str,
    count_badge: &str,
    subtitle: Option<&str>,
    active: bool,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let height = if subtitle.is_some() { 38.0 } else { 28.0 };
    let width = ui.available_width().max(80.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    if enabled {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response = response.on_hover_text(tooltip);

    let visuals = ui.visuals();
    let (fill, stroke, text_color, count_color) = if !enabled {
        (
            egui::Color32::TRANSPARENT,
            egui::Stroke::NONE,
            visuals.weak_text_color().gamma_multiply(0.7),
            visuals.weak_text_color().gamma_multiply(0.6),
        )
    } else if active {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
            visuals.strong_text_color(),
        )
    } else if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.hovered.bg_stroke,
            visuals.strong_text_color(),
            visuals.text_color(),
        )
    } else {
        (
            egui::Color32::TRANSPARENT,
            egui::Stroke::NONE,
            visuals.text_color(),
            visuals.weak_text_color(),
        )
    };

    let painter = ui.painter();
    let radius = 4.0;
    if fill != egui::Color32::TRANSPARENT {
        painter.rect_filled(rect, radius, fill);
    }
    if stroke != egui::Stroke::NONE {
        painter.rect_stroke(rect, radius, stroke, egui::StrokeKind::Inside);
    }

    let font_body = egui::TextStyle::Body.resolve(ui.style());
    let font_small = egui::TextStyle::Small.resolve(ui.style());
    let count_galley = painter.layout_no_wrap(count_badge.to_string(), font_small.clone(), count_color);
    let pad_x = 8.0;
    let count_pos = egui::pos2(
        rect.right() - pad_x - count_galley.size().x,
        if subtitle.is_some() {
            rect.top() + 5.0
        } else {
            rect.center().y - count_galley.size().y * 0.5
        },
    );
    painter.galley(count_pos, count_galley, count_color);

    let max_label_width = (rect.width() - pad_x * 2.0 - 28.0).max(20.0);
    let label_galley = painter.layout(label.to_string(), font_body, text_color, max_label_width);
    let label_y = if subtitle.is_some() {
        rect.top() + 4.0
    } else {
        rect.center().y - label_galley.size().y * 0.5
    };
    painter
        .with_clip_rect(rect.shrink2(egui::vec2(pad_x, 0.0)))
        .galley(egui::pos2(rect.left() + pad_x, label_y), label_galley, text_color);

    if let Some(sub) = subtitle {
        let sub_color = if active {
            visuals.text_color().gamma_multiply(0.85)
        } else {
            visuals.weak_text_color()
        };
        let sub_galley = painter.layout_no_wrap(sub.to_string(), font_small, sub_color);
        let sub_clip = egui::Rect::from_min_max(
            egui::pos2(rect.left() + pad_x, rect.top() + 20.0),
            egui::pos2(rect.right() - pad_x, rect.bottom() - 2.0),
        );
        painter
            .with_clip_rect(sub_clip)
            .galley(egui::pos2(rect.left() + pad_x, rect.top() + 21.0), sub_galley, sub_color);
    }

    enabled && response.clicked()
}

/// Shell Center panel: Working Set chip + selection toolbar + responsive
/// Preview Grid (or stage-aware empty-Working-Set recovery screen).
pub fn show_grid(
    ui: &mut egui::Ui,
    ws: &mut ExportWorkspace,
    library_thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
    summary: &WorkingSetSummary,
) -> ExportAction {
    let mut action = ExportAction::default();

    let empty_working_set_state = matches!(ws.center_view, CenterView::QuickScope(_))
        && ws.working_set_files.is_empty()
        && ws.current_photo.is_none()
        && ws.selected_edits.is_empty();

    if empty_working_set_state {
        if summary.source_label.is_some() {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Export").strong());
                ui.add_space(6.0);
                if matches!(
                    working_set_chip::show_chip(ui, summary),
                    Some(WorkingSetChipAction::ClearFilters)
                ) {
                    action.clear_working_set_filters = true;
                }
            });
            ui.separator();
        }
        if let Some(recovery) = working_set_chip::show_empty_recovery(ui, Stage::Export, summary) {
            match recovery {
                EmptyRecoveryAction::ClearFilters => action.clear_working_set_filters = true,
                EmptyRecoveryAction::GoToLibrary => action.go_to_library = true,
                EmptyRecoveryAction::BrowseOtherFolders => {
                    ws.expand_other_folders();
                    action.show_left_sidebar = true;
                }
                EmptyRecoveryAction::OpenImport => {}
            }
        }
        return action;
    }

    let visible_files = ws.visible_files_for_active_view();
    let in_other_folder = matches!(ws.center_view, CenterView::OtherFolder(_));
    let mut return_to_quick_scope = false;

    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let has_any_selected = !ws.selected_edits.is_empty();
            if ui
                .add_enabled(has_any_selected, egui::Button::new("Clear all").small())
                .on_hover_text("Clear selected photos across Working Set and other folders")
                .clicked()
            {
                ws.selected_edits.clear();
                ws.user_modified_selection = true;
                ws.selection_changed_since_completion = true;
            }

            let view_selected_count = visible_files
                .iter()
                .filter(|file| ws.is_photo_selected(file))
                .count();
            let deselect_label = if in_other_folder {
                "Deselect folder"
            } else {
                "Deselect view"
            };
            if ui
                .add_enabled(
                    view_selected_count > 0,
                    egui::Button::new(deselect_label).small(),
                )
                .clicked()
            {
                for file in &visible_files {
                    ws.selected_edits.remove(file);
                }
                ws.user_modified_selection = true;
                ws.selection_changed_since_completion = true;
            }

            let all_in_view_selected =
                !visible_files.is_empty() && view_selected_count == visible_files.len();
            if ui
                .add_enabled(
                    !visible_files.is_empty() && !all_in_view_selected,
                    egui::Button::new("Select all").small(),
                )
                .clicked()
            {
                let edited_only = matches!(
                    ws.center_view,
                    CenterView::QuickScope(QuickScope::EditedInWorkingSet)
                );
                for file in &visible_files {
                    if !ws.is_photo_selected(file) {
                        ws.select_photo_default(file.clone(), edited_only);
                    }
                }
                ws.user_modified_selection = true;
                ws.selection_changed_since_completion = true;
            }

            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                match &ws.center_view {
                    CenterView::QuickScope(scope) => {
                        ui.label(egui::RichText::new(scope.label()).strong());
                        if summary.source_label.is_some() {
                            ui.add_space(6.0);
                            if matches!(
                                working_set_chip::show_chip(ui, summary),
                                Some(WorkingSetChipAction::ClearFilters)
                            ) {
                                action.clear_working_set_filters = true;
                            }
                        }
                    }
                    CenterView::OtherFolder(folder) => {
                        if !ws.working_set_files.is_empty() || ws.current_photo.is_some() {
                            if ui
                                .small_button("← Working Set")
                                .on_hover_text("Return to the active Quick Scope view")
                                .clicked()
                            {
                                return_to_quick_scope = true;
                            }
                            ui.add_space(4.0);
                        }
                        let path_text = folder.display().to_string();
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&path_text).small().strong(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(path_text);
                    }
                }
            });
        });
    });
    ui.separator();

    if return_to_quick_scope {
        let scope = ws.active_quick_scope;
        ws.select_quick_scope(scope);
        return action;
    }

    if in_other_folder {
        match &ws.extra_listing_state {
            ListingState::NoFolder => {
                empty_hint(ui, "Pick a folder on the left to add photos.");
                return action;
            }
            ListingState::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Scanning this folder and its subfolders…");
                });
                return action;
            }
            ListingState::Failed(error) => {
                ui.colored_label(egui::Color32::LIGHT_RED, error);
                return action;
            }
            ListingState::Ready if visible_files.is_empty() => {
                ui.label(
                    egui::RichText::new("No supported images in this folder tree.").weak(),
                );
                return action;
            }
            ListingState::Ready => {}
        }
    } else if visible_files.is_empty() {
        match ws.center_view {
            CenterView::QuickScope(QuickScope::EditedInWorkingSet)
                if !ws.working_set_files.is_empty() =>
            {
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() * 0.3).max(32.0));
                    ui.label(
                        egui::RichText::new("No edited photos in the active Working Set").weak(),
                    );
                    ui.add_space(10.0);
                    if ui.button("Show all in Working Set").clicked() {
                        ws.select_quick_scope(QuickScope::AllInWorkingSet);
                    }
                });
            }
            CenterView::QuickScope(QuickScope::CurrentPhoto) => {
                empty_hint(ui, "No active photo selected.");
            }
            _ => {
                empty_hint(ui, "No photos in this scope.");
            }
        }
        return action;
    }

    let show_edited_badge = !matches!(
        ws.center_view,
        CenterView::QuickScope(QuickScope::EditedInWorkingSet)
    );

    egui::ScrollArea::vertical()
        .id_salt("lowlab-export-grid")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut toggled: Option<PathBuf> = None;
            let mut edit_update: Option<(PathBuf, Option<HashSet<Uuid>>)> = None;
            let spacing = egui::vec2(8.0, 8.0);
            ui.spacing_mut().item_spacing = spacing;
            let layout = grid_layout(ui.available_width(), spacing.x);
            for row in visible_files.chunks(layout.columns) {
                ui.horizontal(|ui| {
                    for file in row {
                        let selected = ws.is_photo_selected(file);
                        let chosen_edits = ws.selected_edits.get(file);
                        let multi_edits = ws
                            .photo_edits
                            .get(file)
                            .filter(|edits| edits.len() > 1)
                            .map(Vec::as_slice);
                        let thumb = if in_other_folder {
                            ws.extra_thumbs
                                .get(file)
                                .or_else(|| library_thumbs.get(file))
                        } else {
                            library_thumbs
                                .get(file)
                                .or_else(|| ws.extra_thumbs.get(file))
                        };
                        let edited = show_edited_badge && ws.is_edited(file);
                        let cell_res = grid_cell(
                            ui,
                            file,
                            thumb,
                            selected,
                            edited,
                            multi_edits,
                            chosen_edits,
                            layout.cell_edge,
                        );
                        if let Some(next_edits) = cell_res.updated_edits {
                            edit_update = Some((file.clone(), next_edits));
                        } else if cell_res.toggled {
                            toggled = Some(file.clone());
                        }
                    }
                });
            }
            if let Some((file, next_edits)) = edit_update {
                match next_edits {
                    Some(ids) if !ids.is_empty() => {
                        ws.selected_edits.insert(file, ids);
                    }
                    _ => {
                        ws.selected_edits.remove(&file);
                    }
                }
                ws.user_modified_selection = true;
                ws.selection_changed_since_completion = true;
            } else if let Some(file) = toggled {
                if ws.selected_edits.remove(&file).is_none() {
                    ws.select_photo_default(file, false);
                }
                ws.user_modified_selection = true;
                ws.selection_changed_since_completion = true;
            }
        });

    action
}

#[derive(Default)]
struct GridCellOutcome {
    toggled: bool,
    updated_edits: Option<Option<HashSet<Uuid>>>,
}

#[allow(clippy::too_many_arguments)]
fn grid_cell(
    ui: &mut egui::Ui,
    file: &Path,
    thumb: Option<&Option<egui::TextureHandle>>,
    selected: bool,
    edited: bool,
    multi_edits: Option<&[VirtualEditSummary]>,
    chosen_edits: Option<&HashSet<Uuid>>,
    cell_edge: f32,
) -> GridCellOutcome {
    let cell_size = egui::vec2(
        cell_edge,
        cell_edge + CELL_LABEL_HEIGHT + ui.spacing().item_spacing.y,
    );
    ui.allocate_ui_with_layout(cell_size, egui::Layout::top_down(egui::Align::Min), |ui| {
        let mut outcome = GridCellOutcome::default();
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(cell_edge, cell_edge), egui::Sense::click());
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        let painter = ui.painter();

        let state = match thumb {
            Some(Some(texture)) => {
                let size = texture.size_vec2();
                let scale = (cell_edge / size.x).min(cell_edge / size.y);
                let image_rect = egui::Rect::from_center_size(
                    rect.center(),
                    egui::vec2(size.x * scale, size.y * scale),
                );
                painter.rect_filled(image_rect, 2.0, ui.visuals().widgets.inactive.bg_fill);
                painter.image(texture.id(), image_rect, full_uv(), egui::Color32::WHITE);
                "ok"
            }
            Some(None) => "failed",
            None => "pending",
        };
        if state != "ok" {
            let placeholder = ui.visuals().widgets.noninteractive.weak_bg_fill;
            painter.rect_filled(rect, 2.0, placeholder);
            let text = if state == "failed" { "no preview" } else { "…" };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(12.0),
                ui.visuals().weak_text_color(),
            );
        }
        if edited {
            let pill_rect = egui::Rect::from_min_size(
                egui::pos2(rect.min.x + 5.0, rect.min.y + 5.0),
                egui::vec2(44.0, 16.0),
            );
            painter.rect_filled(pill_rect, 3.0, egui::Color32::from_black_alpha(175));
            painter.text(
                pill_rect.center(),
                egui::Align2::CENTER_CENTER,
                "Edited",
                egui::FontId::proportional(10.0),
                egui::Color32::WHITE,
            );
        }
        if response.hovered() && !selected {
            let hover_color = ui.visuals().widgets.hovered.bg_stroke.color;
            painter.rect_stroke(
                rect,
                2.0,
                egui::Stroke::new(1.0, hover_color),
                egui::StrokeKind::Middle,
            );
        }
        if selected {
            let accent = ui.visuals().selection.stroke.color;
            painter.rect_stroke(
                rect,
                2.0,
                egui::Stroke::new(2.5, accent),
                egui::StrokeKind::Middle,
            );
            let badge_center = egui::pos2(rect.max.x - 12.0, rect.min.y + 12.0);
            painter.circle_filled(badge_center, 9.0, accent);
            painter.text(
                badge_center,
                egui::Align2::CENTER_CENTER,
                "✓",
                egui::FontId::proportional(12.0),
                ui.visuals().panel_fill,
            );
        }

        // Bottom-right clickable Virtual Edits pill ("2/3 edits" + vector triangle) for multi-edit photos.
        let mut pill_clicked = false;
        if let Some(edits) = multi_edits {
            let total_edits = edits.len();
            let chosen_count = if selected {
                chosen_edits
                    .map(|set| edits.iter().filter(|e| set.contains(&e.id)).count())
                    .filter(|&n| n > 0)
                    .unwrap_or(1)
            } else {
                0
            };
            let pill_label = if selected {
                format!("{chosen_count}/{total_edits} edits")
            } else {
                format!("{total_edits} edits")
            };
            let font = egui::FontId::proportional(10.5);
            let galley = ui
                .painter()
                .layout_no_wrap(pill_label, font, egui::Color32::WHITE);
            let tri_space = 9.0;
            let pill_size = egui::vec2(galley.size().x + tri_space + 10.0, 18.0);
            let pill_rect = egui::Rect::from_min_size(
                egui::pos2(
                    rect.max.x - pill_size.x - 4.0,
                    rect.max.y - pill_size.y - 4.0,
                ),
                pill_size,
            );
            let pill_resp = ui
                .interact(
                    pill_rect,
                    ui.make_persistent_id(("export-edit-pill", file)),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Choose which Virtual Edits of this photo to export");
            if pill_resp.clicked() {
                pill_clicked = true;
            }
            let pill_bg = if pill_resp.hovered() {
                egui::Color32::from_rgba_unmultiplied(40, 110, 190, 230)
            } else if selected {
                egui::Color32::from_rgba_unmultiplied(24, 68, 122, 215)
            } else {
                egui::Color32::from_black_alpha(185)
            };
            let painter = ui.painter();
            painter.rect_filled(pill_rect, 4.0, pill_bg);
            let text_x = pill_rect.left() + 5.0;
            let text_w = galley.size().x;
            painter.galley(
                egui::pos2(text_x, pill_rect.center().y - galley.size().y * 0.5),
                galley,
                egui::Color32::WHITE,
            );
            crate::ui::icons::paint_disclosure_triangle(
                painter,
                egui::pos2(text_x + text_w + 5.5, pill_rect.center().y),
                true,
                egui::Color32::WHITE,
            );

            egui::Popup::from_toggle_button_response(&pill_resp)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    ui.set_min_width(185.0);
                    ui.set_max_width(260.0);
                    let mut current: HashSet<Uuid> = if selected {
                        chosen_edits.cloned().unwrap_or_default()
                    } else {
                        HashSet::new()
                    };
                    if selected && current.is_empty() {
                        if let Some(active) = edits.iter().find(|e| e.is_active).or(edits.first()) {
                            current.insert(active.id);
                        }
                    }
                    let mut changed = false;

                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Virtual Edits").small().strong());
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui.small_button("Active").clicked() {
                                    current.clear();
                                    if let Some(active) =
                                        edits.iter().find(|e| e.is_active).or(edits.first())
                                    {
                                        current.insert(active.id);
                                    }
                                    changed = true;
                                }
                                let any_edited = edits.iter().any(|e| e.is_edited);
                                if ui
                                    .add_enabled(any_edited, egui::Button::new("Edited").small())
                                    .clicked()
                                {
                                    current = edits
                                        .iter()
                                        .filter(|e| e.is_edited)
                                        .map(|e| e.id)
                                        .collect();
                                    changed = true;
                                }
                                if ui.small_button("All").clicked() {
                                    current = edits.iter().map(|e| e.id).collect();
                                    changed = true;
                                }
                            },
                        );
                    });
                    ui.separator();

                    for edit in edits {
                        let mut checked = current.contains(&edit.id);
                        let mut row_label = edit.name.clone();
                        if edit.is_active {
                            row_label.push_str(" (active)");
                        }
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut checked, &row_label).changed() {
                                if checked {
                                    current.insert(edit.id);
                                } else {
                                    current.remove(&edit.id);
                                }
                                changed = true;
                            }
                            if edit.is_edited {
                                ui.label(
                                    egui::RichText::new("•")
                                        .color(ui.visuals().selection.stroke.color),
                                )
                                .on_hover_text("Has adjustments");
                            }
                        });
                    }

                    if changed {
                        outcome.updated_edits = if current.is_empty() {
                            Some(None)
                        } else {
                            Some(Some(current))
                        };
                    }
                });
        }

        let name = short_filename(file);
        ui.add_sized(
            egui::vec2(cell_edge, CELL_LABEL_HEIGHT),
            egui::Label::new(egui::RichText::new(&name).small()).truncate(),
        )
        .on_hover_text(name);
        if !pill_clicked && response.clicked() {
            outcome.toggled = true;
        }
        outcome
    })
    .inner
}

fn preset_tooltip(preset: &ExportPresetDefinition) -> String {
    let v = &preset.values;
    let format_desc = v
        .formats
        .iter()
        .map(|format| match format {
            ExportFormat::Jpeg => format!("JPEG Q{}", v.jpeg_quality),
            ExportFormat::Tiff => format!(
                "TIFF {} ({})",
                v.tiff_bit_depth.label(),
                v.tiff_compression.label()
            ),
            ExportFormat::Png => format!("PNG {}", v.png_bit_depth.label()),
            ExportFormat::Webp => {
                if v.webp_lossless {
                    "WebP lossless".to_string()
                } else {
                    format!("WebP Q{}", v.webp_quality)
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" + ");
    let size = match v.max_long_edge {
        Some(px) => format!("{px} px"),
        None => "Full res".to_string(),
    };
    let dpi = match v.dpi {
        Some(d) => format!(", {d} DPI"),
        None => String::new(),
    };
    let meta = if v.remove_metadata {
        "no metadata"
    } else if v.remove_gps {
        "no GPS"
    } else {
        "keep EXIF"
    };
    format!("{format_desc}, {size}{dpi}, {meta}")
}

fn presets_section(
    ui: &mut egui::Ui,
    ws: &mut ExportWorkspace,
    export_presets: &[ExportPresetDefinition],
    action: &mut ExportAction,
) {
    section_title(ui, "Preset");

    let active_preset = ws
        .active_preset_id
        .as_deref()
        .and_then(|id| export_presets.iter().find(|p| p.id == id));
    let selected_label = match active_preset {
        Some(preset) if ws.matches_preset(preset) => preset.name.clone(),
        Some(preset) => format!("{} (modified)", preset.name),
        None => "Custom".to_string(),
    };
    let active_user_preset = active_preset.filter(|p| !p.builtin);

    let mut chosen: Option<ExportPresetDefinition> = None;
    let combo_width = ui.available_width().max(80.0);
    egui::ComboBox::from_id_salt("lowlab-export-preset")
        .width(combo_width)
        .truncate()
        .selected_text(selected_label)
        .show_ui(ui, |ui| {
            let builtins: Vec<&ExportPresetDefinition> =
                export_presets.iter().filter(|p| p.builtin).collect();
            let users: Vec<&ExportPresetDefinition> =
                export_presets.iter().filter(|p| !p.builtin).collect();

            for preset in &builtins {
                let is_active = ws.active_preset_id.as_deref() == Some(preset.id.as_str());
                if ui
                    .selectable_label(is_active, &preset.name)
                    .on_hover_text(preset_tooltip(preset))
                    .clicked()
                {
                    chosen = Some((*preset).clone());
                }
            }
            if !users.is_empty() {
                ui.separator();
                for preset in &users {
                    let is_active = ws.active_preset_id.as_deref() == Some(preset.id.as_str());
                    if ui
                        .selectable_label(is_active, &preset.name)
                        .on_hover_text(preset_tooltip(preset))
                        .clicked()
                    {
                        chosen = Some((*preset).clone());
                    }
                }
            }
        });

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui
            .small_button("Save preset")
            .on_hover_text("Save current export settings as a preset")
            .clicked()
        {
            ws.saving_preset = !ws.saving_preset;
            ws.confirm_delete_preset = false;
            ws.preset_error = None;
            if ws.saving_preset && ws.preset_name_input.trim().is_empty() {
                if let Some(user_preset) = active_user_preset {
                    ws.preset_name_input = user_preset.name.clone();
                }
            }
        }

        if active_user_preset.is_some()
            && ui
                .small_button("Delete")
                .on_hover_text("Delete this user preset")
                .clicked()
        {
            ws.confirm_delete_preset = !ws.confirm_delete_preset;
            ws.saving_preset = false;
            ws.preset_error = None;
        }
    });

    if let Some(preset) = chosen {
        ws.apply_preset(&preset);
    }

    if ws.confirm_delete_preset {
        if let Some(user_preset) = active_user_preset {
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("Delete '{}'?", user_preset.name))
                        .small()
                        .color(egui::Color32::LIGHT_RED),
                )
                .wrap(),
            );
            ui.horizontal(|ui| {
                if ui.small_button("Confirm").clicked() {
                    if let Some(path) = user_preset.path.clone() {
                        action.delete_preset = Some((user_preset.id.clone(), path));
                    }
                    ws.confirm_delete_preset = false;
                }
                if ui.small_button("Cancel").clicked() {
                    ws.confirm_delete_preset = false;
                }
            });
        } else {
            ws.confirm_delete_preset = false;
        }
    }

    if ws.saving_preset {
        ui.add_space(4.0);
        let trimmed = ws.preset_name_input.trim().to_string();
        let matching_user = export_presets
            .iter()
            .find(|p| !p.builtin && p.name.eq_ignore_ascii_case(&trimmed));
        let save_label = if matching_user.is_some() {
            "Update"
        } else {
            "Save"
        };
        let mut submit = false;
        let resp = ui.add(
            egui::TextEdit::singleline(&mut ws.preset_name_input)
                .hint_text("Preset name…")
                .margin(egui::Margin::symmetric(8, 5))
                .desired_width((ui.available_width() - 18.0).max(40.0)),
        );
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            submit = true;
        }
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            if ui.small_button(save_label).clicked() {
                submit = true;
            }
            if ui.small_button("Cancel").clicked() {
                ws.saving_preset = false;
                ws.preset_error = None;
            }
        });
        if submit {
            if trimmed.is_empty() {
                ws.preset_error = Some("Enter a preset name".to_string());
            } else if is_builtin_name(&trimmed) {
                ws.preset_error = Some(format!(
                    "'{trimmed}' is a built-in preset; choose another name"
                ));
            } else {
                match ws.capture_preset_values() {
                    Ok(values) => {
                        let existing = matching_user
                            .and_then(|p| p.path.clone().map(|path| (p.id.clone(), path)));
                        ws.preset_error = None;
                        action.save_preset = Some(SaveExportPresetRequest {
                            name: trimmed,
                            values,
                            existing,
                        });
                    }
                    Err(msg) => {
                        ws.preset_error = Some(msg.to_string());
                    }
                }
            }
        }
    }

    if let Some(error) = ws.preset_error.as_deref() {
        ui.add(
            egui::Label::new(
                egui::RichText::new(error)
                    .small()
                    .color(egui::Color32::LIGHT_RED),
            )
            .wrap(),
        );
    }
}

/// Shell Right panel: Export Presets & Settings, pinned strictly inside the
/// panel rect so long paths or preset names never widen `Panel::right`.
pub fn show_settings_panel(
    ui: &mut egui::Ui,
    ws: &mut ExportWorkspace,
    export_presets: &[ExportPresetDefinition],
) -> ExportAction {
    let mut action = ExportAction::default();
    let panel_rect = ui.available_rect_before_wrap();
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(panel_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(panel_rect.intersect(ui.clip_rect()));
    child.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();

    egui::ScrollArea::vertical()
        .id_salt("lowlab-export-settings-scroll")
        .auto_shrink([false, false])
        .show(&mut child, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 4,
                    right: 8,
                    top: 4,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    presets_section(ui, ws, export_presets, &mut action);

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "Output formats (sRGB)");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let is_single = !ws.formats.is_multi();
                        for format in ExportFormat::ALL {
                            let selected = ws.formats.contains(format);
                            let base_tip = match format {
                                ExportFormat::Jpeg => "8-bit lossy sRGB JPEG (.jpg) — universal compatibility",
                                ExportFormat::Tiff => "8-bit or 16-bit lossless sRGB TIFF (.tif) — archival & external editing",
                                ExportFormat::Png => "8-bit or 16-bit lossless sRGB PNG (.png)",
                                ExportFormat::Webp => "8-bit lossy or lossless sRGB WebP (.webp) — compact web delivery",
                            };
                            let tip = if selected && is_single {
                                format!("{base_tip}\nAt least one format must remain selected (click others to export multiple formats at once)")
                            } else {
                                format!("{base_tip}\nClick to toggle (select multiple formats to export at once)")
                            };
                            if ui
                                .selectable_label(selected, format.label())
                                .on_hover_text(tip)
                                .clicked()
                            {
                                ws.formats.toggle(format);
                            }
                        }
                    });
                    ui.add_space(6.0);

                    let multi = ws.formats.is_multi();
                    for (idx, format) in ws.formats.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(6.0);
                        }
                        match format {
                            ExportFormat::Jpeg => {
                                if multi {
                                    ui.label(egui::RichText::new("JPEG quality").small().strong());
                                } else {
                                    section_title(ui, "JPEG quality");
                                }
                                ui.scope(|ui| {
                                    ui.spacing_mut().slider_width =
                                        (ui.available_width() - 68.0).clamp(80.0, 220.0);
                                    ui.add(
                                        egui::Slider::new(
                                            &mut ws.jpeg_quality,
                                            MIN_JPEG_QUALITY..=MAX_JPEG_QUALITY,
                                        )
                                        .clamping(egui::SliderClamping::Always),
                                    );
                                });
                            }
                            ExportFormat::Tiff => {
                                if multi {
                                    ui.label(egui::RichText::new("TIFF").small().strong());
                                }
                                ui.horizontal(|ui| {
                                    ui.label("Bit depth");
                                    ui.add_space(4.0);
                                    ui.selectable_value(
                                        &mut ws.tiff_bit_depth,
                                        ExportBitDepth::Bit16,
                                        ExportBitDepth::Bit16.label(),
                                    )
                                    .on_hover_text("16-bit per channel — maximum tonal precision");
                                    ui.selectable_value(
                                        &mut ws.tiff_bit_depth,
                                        ExportBitDepth::Bit8,
                                        ExportBitDepth::Bit8.label(),
                                    )
                                    .on_hover_text("8-bit per channel — smaller files");
                                });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label("Compression");
                                    ui.add_space(4.0);
                                    ui.selectable_value(
                                        &mut ws.tiff_compression,
                                        TiffCompression::Deflate,
                                        TiffCompression::Deflate.label(),
                                    )
                                    .on_hover_text("Lossless ZIP/Deflate with horizontal predictor (best ratio)");
                                    ui.selectable_value(
                                        &mut ws.tiff_compression,
                                        TiffCompression::Lzw,
                                        TiffCompression::Lzw.label(),
                                    )
                                    .on_hover_text("Lossless LZW with horizontal predictor (wide legacy support)");
                                    ui.selectable_value(
                                        &mut ws.tiff_compression,
                                        TiffCompression::None,
                                        TiffCompression::None.label(),
                                    )
                                    .on_hover_text("Uncompressed (fastest encode, largest files)");
                                });
                            }
                            ExportFormat::Png => {
                                if multi {
                                    ui.label(egui::RichText::new("PNG").small().strong());
                                }
                                ui.horizontal(|ui| {
                                    ui.label("Bit depth");
                                    ui.add_space(4.0);
                                    ui.selectable_value(
                                        &mut ws.png_bit_depth,
                                        ExportBitDepth::Bit8,
                                        ExportBitDepth::Bit8.label(),
                                    )
                                    .on_hover_text("8-bit per channel sRGB PNG");
                                    ui.selectable_value(
                                        &mut ws.png_bit_depth,
                                        ExportBitDepth::Bit16,
                                        ExportBitDepth::Bit16.label(),
                                    )
                                    .on_hover_text("16-bit per channel sRGB PNG");
                                });
                                if !multi {
                                    ui.label(
                                        egui::RichText::new("Lossless compression").small().weak(),
                                    );
                                }
                            }
                            ExportFormat::Webp => {
                                if multi {
                                    ui.label(egui::RichText::new("WebP").small().strong());
                                }
                                ui.checkbox(&mut ws.webp_lossless, "Lossless");
                                if !ws.webp_lossless {
                                    ui.add_space(4.0);
                                    if multi {
                                        ui.label(
                                            egui::RichText::new("WebP quality").small().weak(),
                                        );
                                    } else {
                                        section_title(ui, "WebP quality");
                                    }
                                    ui.scope(|ui| {
                                        ui.spacing_mut().slider_width =
                                            (ui.available_width() - 68.0).clamp(80.0, 220.0);
                                        ui.add(
                                            egui::Slider::new(
                                                &mut ws.webp_quality,
                                                MIN_WEBP_QUALITY..=MAX_WEBP_QUALITY,
                                            )
                                            .clamping(egui::SliderClamping::Always),
                                        );
                                    });
                                }
                            }
                        }
                    }
                    ui.add_space(8.0);

                    section_title(ui, "Size & resolution");
                    ui.checkbox(&mut ws.resize_enabled, "Limit long edge");
                    ui.horizontal(|ui| {
                        ui.add_space(SECTION_CONTENT_INDENT);
                        if ws.resize_enabled {
                            ui.add(
                                egui::DragValue::new(&mut ws.max_long_edge)
                                    .range(MIN_MAX_LONG_EDGE..=MAX_MAX_LONG_EDGE)
                                    .speed(16.0)
                                    .suffix(" px"),
                            );
                        } else {
                            ui.label(egui::RichText::new("Full resolution").small().weak());
                        }
                    });
                    ui.add_space(4.0);
                    ui.checkbox(&mut ws.dpi_enabled, "Set DPI");
                    ui.horizontal(|ui| {
                        ui.add_space(SECTION_CONTENT_INDENT);
                        if ws.dpi_enabled {
                            ui.add(
                                egui::DragValue::new(&mut ws.dpi)
                                    .range(MIN_EXPORT_DPI..=MAX_EXPORT_DPI)
                                    .speed(1.0)
                                    .suffix(" DPI"),
                            );
                            if ui.small_button("72").clicked() {
                                ws.dpi = 72;
                            }
                            if ui.small_button("300").clicked() {
                                ws.dpi = 300;
                            }
                        } else {
                            ui.label(egui::RichText::new("Default").small().weak());
                        }
                    });
                    if ws.formats.contains(ExportFormat::Webp)
                        && ws.dpi_enabled
                        && ws.remove_metadata
                    {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "WebP stores DPI in EXIF (omitted when metadata is removed)",
                                )
                                .small()
                                .weak(),
                            )
                            .wrap(),
                        );
                    }

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "Metadata");
                    ui.checkbox(&mut ws.remove_metadata, "Remove all metadata");
                    if ws.remove_metadata {
                        let mut always_on = true;
                        ui.add_enabled(false, egui::Checkbox::new(&mut always_on, "Remove GPS"));
                    } else {
                        ui.checkbox(&mut ws.remove_gps, "Remove GPS");
                    }
                    let meta_hint = if ws.remove_metadata {
                        "Strips all EXIF metadata"
                    } else if ws.remove_gps {
                        "Keeps camera/lens EXIF; strips GPS"
                    } else {
                        "Keeps camera, lens, date & GPS EXIF"
                    };
                    ui.add(egui::Label::new(egui::RichText::new(meta_hint).small().weak()).wrap());

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "If file exists");
                    let rename_label = match ws.formats.single_format() {
                        Some(single) => format!("Auto-rename (photo_1.{})", single.extension()),
                        None => "Auto-rename (photo_1.<ext>)".to_string(),
                    };
                    ui.radio_value(
                        &mut ws.collision,
                        ExportCollisionPolicy::AutoRename,
                        rename_label,
                    );
                    ui.radio_value(&mut ws.collision, ExportCollisionPolicy::Skip, "Skip");
                    ui.radio_value(
                        &mut ws.collision,
                        ExportCollisionPolicy::Overwrite,
                        "Overwrite",
                    );

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "Destination folder");
                    ui.checkbox(&mut ws.same_as_original, "Same as original folder");

                    if ws.same_as_original {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("Exports next to each source image.")
                                    .small()
                                    .weak(),
                            )
                            .wrap(),
                        );
                    } else {
                        let path_response = ui.add(
                            egui::TextEdit::singleline(&mut ws.dest_input)
                                .hint_text("/path/to/export")
                                .margin(egui::Margin::symmetric(8, 5))
                                .desired_width((ui.available_width() - 18.0).max(40.0)),
                        );
                        if path_response.changed() {
                            ws.sync_destination_from_input();
                        }
                        if !ws.dest_input.trim().is_empty() && ws.dest_folder.is_none() {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new("Enter an existing folder path")
                                        .color(egui::Color32::LIGHT_RED),
                                )
                                .wrap(),
                            );
                        }

                        ui.add_space(6.0);
                        let tree_roots: Vec<PathBuf> = if !ws.drives.is_empty() {
                            ws.drives
                                .iter()
                                .map(|drive| drive.mount_point.clone())
                                .collect()
                        } else {
                            ws.roots.clone()
                        };
                        if !tree_roots.is_empty() {
                            egui::ScrollArea::vertical()
                                .id_salt("lowlab-export-dest-tree")
                                .max_height(240.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    let mut selected = None;
                                    for root in &tree_roots {
                                        if let Some(FolderTreeAction::SelectDestination(path)) =
                                            folder_tree::folder_node(
                                                ui,
                                                &mut ws.dest_tree,
                                                root,
                                                0,
                                                TreeKind::Destination,
                                                egui::Id::new(("export-destination", root)),
                                                TreeSelection {
                                                    folder: ws.dest_folder.as_deref(),
                                                    file: None,
                                                    show_files: false,
                                                    ..Default::default()
                                                },
                                            )
                                        {
                                            selected = Some(path);
                                        }
                                    }
                                    if let Some(path) = selected {
                                        ws.set_destination_from_tree(path);
                                    }
                                });
                        }
                    }

                    ui.add_space(8.0);
                    section_title(ui, "New subfolder");
                    ui.add(
                        egui::TextEdit::singleline(&mut ws.subfolder)
                            .hint_text("optional")
                            .margin(egui::Margin::symmetric(8, 5))
                            .desired_width((ui.available_width() - 18.0).max(40.0)),
                    );
                    if !ws.subfolder.trim().is_empty() && !is_safe_subfolder(ws.subfolder.trim()) {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "Use one folder name without /, \\, . or ..",
                                )
                                .color(egui::Color32::LIGHT_RED),
                            )
                            .wrap(),
                        );
                    }

                    if let Some(target_preview) = ws.destination_preview_text() {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&target_preview).small().weak(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(target_preview);
                    }
                });
        });

    ui.advance_cursor_after_rect(panel_rect);
    action
}

/// Full-width bottom action bar directly above the shell footer:
/// - While exporting: live progress bar (blocking concurrent exports).
/// - After completion: completion summary (+ `Show in folder` when single dir).
/// - Idle: selection breakdown on left + primary `[ Export ]` button on right.
pub fn show_footer(
    ui: &mut egui::Ui,
    ws: &mut ExportWorkspace,
    running: Option<HeaderJobProgress<'_>>,
) -> ExportAction {
    let mut action = ExportAction::default();
    ui.horizontal_centered(|ui| {
        if let Some(job) = running {
            let fraction = (job.done as f32 / job.total.max(1) as f32).clamp(0.0, 1.0);
            let label = if job.current_file.is_empty() {
                format!("Exporting {}/{}…", job.done, job.total)
            } else {
                format!("Exporting {}/{} — {}", job.done, job.total, job.current_file)
            };
            ui.add(
                egui::ProgressBar::new(fraction)
                    .desired_width((ui.available_width() - 12.0).max(120.0))
                    .text(label),
            );
            return;
        }

        let show_completion = ws.last_completion.is_some() && !ws.selection_changed_since_completion;
        if show_completion {
            if let Some(completion) = ws.last_completion.as_ref() {
                let summary_text = if completion.exported > 0 {
                    egui::RichText::new(&completion.summary).strong()
                } else if completion.failed > 0 {
                    egui::RichText::new(&completion.summary).color(egui::Color32::LIGHT_RED)
                } else {
                    egui::RichText::new(&completion.summary).weak()
                };
                ui.add(egui::Label::new(summary_text).truncate())
                    .on_hover_text(&completion.summary);

                if completion.exported > 0 {
                    if let Some(ExportFinishedDestination::Single(path)) =
                        completion.destination.as_ref()
                    {
                        if ui
                            .small_button("Show in folder")
                            .on_hover_text(format!("Open {}", path.display()))
                            .clicked()
                        {
                            action.open_destination_folder = Some(path.clone());
                        }
                    }
                }
            }
        } else {
            let selected_photos = ws.selected_edits.len();
            let output_files = ws.total_output_count();
            let in_ws = ws.working_set_selected_count();
            let extra = ws.extra_selected_count();
            let count_text = if ws.formats.is_multi() && selected_photos > 0 {
                let photo_noun = if selected_photos == 1 { "photo" } else { "photos" };
                format!(
                    "{output_files} files from {selected_photos} {photo_noun} ({})",
                    ws.formats.label_list()
                )
            } else if output_files > selected_photos {
                let photo_noun = if selected_photos == 1 { "photo" } else { "photos" };
                format!("{output_files} exports from {selected_photos} {photo_noun}")
            } else if extra > 0 && in_ws > 0 {
                format!("{selected_photos} selected ({in_ws} in Working Set · {extra} from other folders)")
            } else if matches!(ws.center_view, CenterView::OtherFolder(_)) {
                let in_folder = ws
                    .extra_files
                    .iter()
                    .filter(|file| ws.is_photo_selected(file))
                    .count();
                format!("{selected_photos} selected ({in_folder} in this folder)")
            } else {
                let noun = if selected_photos == 1 { "photo" } else { "photos" };
                format!("{selected_photos} {noun} selected")
            };
            ui.label(egui::RichText::new(count_text).weak());
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let output_count = ws.total_output_count();
            let settings_valid = ws.settings().is_some();
            let export_enabled = settings_valid && output_count > 0;
            let button_label = if output_count > 0 {
                format!("Export ({output_count})")
            } else {
                "Export".to_string()
            };
            let format_desc = match ws.formats.single_format() {
                Some(single) => format!("{} file(s)", single.label()),
                None => format!("files ({})", ws.formats.label_list()),
            };
            let tooltip = if output_count == 0 {
                "Select one or more photos to export".to_string()
            } else if !settings_valid {
                "Choose a valid destination folder and subfolder name".to_string()
            } else if let Some(dest) = ws.destination_preview_text() {
                format!("Export {output_count} {format_desc} to {dest}")
            } else {
                format!("Export {output_count} {format_desc}")
            };
            let visuals = ui.visuals();
            let button = egui::Button::new(egui::RichText::new(button_label).strong()).fill(
                if export_enabled {
                    visuals.selection.bg_fill
                } else {
                    visuals.widgets.noninteractive.bg_fill
                },
            );
            if ui
                .add_enabled(export_enabled, button)
                .on_hover_text(&tooltip)
                .on_disabled_hover_text(&tooltip)
                .clicked()
            {
                action.start_export = ws.build_start_request();
            }
        });
    });
    action
}

fn empty_hint(ui: &mut egui::Ui, text: &str) {
    let rect = ui.max_rect();
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(18.0),
        ui.visuals().weak_text_color(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn default_initial_settings(dest_dir: Option<PathBuf>) -> ExportInitialSettings {
        ExportInitialSettings {
            dest_dir,
            same_as_original: false,
            formats: ExportFormats::single(ExportFormat::Jpeg),
            jpeg_quality: 90,
            tiff_bit_depth: ExportBitDepth::Bit16,
            tiff_compression: TiffCompression::Deflate,
            png_bit_depth: ExportBitDepth::Bit8,
            webp_lossless: false,
            webp_quality: 85,
            max_long_edge: None,
            dpi: None,
            remove_metadata: false,
            remove_gps: false,
            collision: ExportCollisionPolicy::AutoRename,
        }
    }

    #[test]
    fn responsive_grid_fits_rows_within_width() {
        let spacing = 8.0;
        for width in [150.0, 220.0, 480.0, 900.0] {
            let layout = grid_layout(width, spacing);
            let row_width = layout.columns as f32 * layout.cell_edge
                + layout.columns.saturating_sub(1) as f32 * spacing;
            assert!(row_width <= width + 0.01);
            assert!((MIN_CELL_EDGE..=MAX_CELL_EDGE).contains(&layout.cell_edge));
        }
    }

    #[test]
    fn parse_existing_directory_accepts_dirs_and_rejects_blank_or_missing() {
        let dir = std::env::temp_dir().join(format!("lowlab-export-ws-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert_eq!(parse_existing_directory(""), None);
        assert_eq!(parse_existing_directory("   "), None);
        assert_eq!(
            parse_existing_directory(&format!("  {}  ", dir.display())),
            Some(dir.clone())
        );
        assert_eq!(
            parse_existing_directory(&dir.join("missing").display().to_string()),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_scope_prefers_edited_then_all_then_current_photo() {
        let dir =
            std::env::temp_dir().join(format!("lowlab-export-scope-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.nef");
        let b = dir.join("b.nef");
        fs::write(&a, b"raw").unwrap();
        fs::write(&b, b"raw").unwrap();

        let ctx = egui::Context::default();

        // 1. Edited > 0 -> pre-checks EditedInWorkingSet.
        let edited: HashSet<PathBuf> = [a.clone()].into_iter().collect();
        let ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            vec![a.clone(), b.clone()],
            edited,
            HashMap::new(),
            Some(b.clone()),
            default_initial_settings(Some(dir.clone())),
            ctx.clone(),
        );
        assert_eq!(ws.active_quick_scope, QuickScope::EditedInWorkingSet);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [a.clone()].into_iter().collect()
        );

        // 2. Edited == 0 && Working Set > 0 -> pre-checks AllInWorkingSet.
        let ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            vec![a.clone(), b.clone()],
            HashSet::new(),
            HashMap::new(),
            Some(b.clone()),
            default_initial_settings(Some(dir.clone())),
            ctx.clone(),
        );
        assert_eq!(ws.active_quick_scope, QuickScope::AllInWorkingSet);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [a.clone(), b.clone()].into_iter().collect()
        );

        // 3. Empty Working Set + Current photo -> pre-checks CurrentPhoto.
        let ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            Vec::new(),
            HashSet::new(),
            HashMap::new(),
            Some(b.clone()),
            default_initial_settings(Some(dir.clone())),
            ctx.clone(),
        );
        assert_eq!(ws.active_quick_scope, QuickScope::CurrentPhoto);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [b.clone()].into_iter().collect()
        );

        // 4. Empty Working Set + no Current photo -> empty selection.
        let ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            Vec::new(),
            HashSet::new(),
            HashMap::new(),
            None,
            default_initial_settings(Some(dir.clone())),
            ctx,
        );
        assert!(ws.selected_edits.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_quick_scopes_preserves_extra_folder_picks_except_current_photo() {
        let dir =
            std::env::temp_dir().join(format!("lowlab-export-extra-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.nef");
        let b = dir.join("b.nef");
        let extra = dir.join("extra.nef");
        for p in [&a, &b, &extra] {
            fs::write(p, b"raw").unwrap();
        }

        let mut ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            vec![a.clone(), b.clone()],
            [a.clone()].into_iter().collect(),
            HashMap::new(),
            Some(b.clone()),
            default_initial_settings(Some(dir.clone())),
            egui::Context::default(),
        );

        // Simulate adding a photo from another folder and manually unchecking `a`.
        ws.center_view = CenterView::OtherFolder(dir.clone());
        ws.select_photo_default(extra.clone(), false);
        ws.selected_edits.remove(&a);
        assert_eq!(ws.extra_selected_count(), 1);

        // Clicking back on the already-active Quick Scope preserves manual unchecks + extra.
        ws.select_quick_scope(QuickScope::EditedInWorkingSet);
        assert_eq!(
            ws.center_view,
            CenterView::QuickScope(QuickScope::EditedInWorkingSet)
        );
        assert!(!ws.is_photo_selected(&a));
        assert!(ws.is_photo_selected(&extra));

        // Switching to AllInWorkingSet selects all Working Set photos + preserves extra.
        ws.select_quick_scope(QuickScope::AllInWorkingSet);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [a.clone(), b.clone(), extra.clone()].into_iter().collect()
        );

        // Switching to EditedInWorkingSet drops unedited WS photo `b`, keeps `a` + `extra`.
        ws.select_quick_scope(QuickScope::EditedInWorkingSet);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [a.clone(), extra.clone()].into_iter().collect()
        );

        // Switching to CurrentPhoto selects strictly the current photo (`b`).
        ws.select_quick_scope(QuickScope::CurrentPhoto);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [b.clone()].into_iter().collect()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_working_set_updates_auto_default_until_user_modifies_selection() {
        let dir =
            std::env::temp_dir().join(format!("lowlab-export-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.nef");
        let b = dir.join("b.nef");
        fs::write(&a, b"raw").unwrap();
        fs::write(&b, b"raw").unwrap();

        let mut ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            vec![a.clone(), b.clone()],
            HashSet::new(),
            HashMap::new(),
            None,
            default_initial_settings(Some(dir.clone())),
            egui::Context::default(),
        );
        assert_eq!(ws.active_quick_scope, QuickScope::AllInWorkingSet);
        assert_eq!(ws.selected_edits.len(), 2);

        // Async metadata scan discovers `a` is edited -> auto-upgrades to EditedInWorkingSet.
        ws.sync_working_set(
            vec![a.clone(), b.clone()],
            [a.clone()].into_iter().collect(),
            HashMap::new(),
            false,
        );
        assert_eq!(ws.active_quick_scope, QuickScope::EditedInWorkingSet);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [a.clone()].into_iter().collect()
        );

        // Once the user manually changes scope, subsequent async scans keep their selection.
        ws.select_quick_scope(QuickScope::AllInWorkingSet);
        ws.sync_working_set(
            vec![a.clone(), b.clone()],
            [a.clone()].into_iter().collect(),
            HashMap::new(),
            false,
        );
        assert_eq!(ws.active_quick_scope, QuickScope::AllInWorkingSet);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [a.clone(), b.clone()].into_iter().collect()
        );

        // Explicit reset (e.g., clicking [× Clear] filters) re-evaluates default cleanly.
        ws.sync_working_set(
            vec![a.clone(), b.clone()],
            [a.clone()].into_iter().collect(),
            HashMap::new(),
            true,
        );
        assert_eq!(ws.active_quick_scope, QuickScope::EditedInWorkingSet);
        assert_eq!(
            ws.selected_edits.keys().cloned().collect::<HashSet<_>>(),
            [a.clone()].into_iter().collect()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn right_sidebar_never_overflows_or_clips_left_edge_across_viewport_sizes() {
        use crate::core::export_presets::builtin_export_presets;

        let dir = std::env::temp_dir().join(format!(
            "lowlab-export-ws-layout-very-long-directory-name-for-clipping-regression-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut presets = builtin_export_presets();
        let long_preset_id = "user:long-layout-test".to_string();
        presets.push(ExportPresetDefinition {
            id: long_preset_id.clone(),
            name: "Ultra Long Client Delivery Preset Name For Testing Truncation".to_string(),
            builtin: false,
            path: Some(dir.join("preset.toml")),
            values: ExportPresetValues {
                formats: ExportFormats::single(ExportFormat::Jpeg),
                jpeg_quality: 84,
                tiff_bit_depth: ExportBitDepth::Bit16,
                tiff_compression: TiffCompression::Deflate,
                png_bit_depth: ExportBitDepth::Bit8,
                webp_lossless: false,
                webp_quality: 85,
                max_long_edge: Some(2048),
                dpi: Some(300),
                remove_metadata: false,
                remove_gps: true,
                collision: ExportCollisionPolicy::AutoRename,
                destination: Some(ExportPresetDestination {
                    mode: ExportDestination::Folder { path: dir.clone() },
                    subfolder: Some("very-long-subfolder-name".to_string()),
                }),
            },
        });

        let right_width = 310.0f32;
        let format_cases = [
            ExportFormats::single(ExportFormat::Jpeg),
            ExportFormats::single(ExportFormat::Tiff),
            ExportFormats::single(ExportFormat::Png),
            ExportFormats::single(ExportFormat::Webp),
            ExportFormats::from_iter_or_default(ExportFormat::ALL),
        ];
        for formats in format_cases {
            for (same_as_original, saving_preset) in [(false, true), (true, false)] {
                for (vw, vh) in [(1024.0f32, 700.0f32), (1280.0, 800.0), (1920.0, 1080.0)] {
                    let ctx = egui::Context::default();
                    let mut ws = ExportWorkspace::open(
                        std::slice::from_ref(&dir),
                        Some(dir.clone()),
                        Vec::new(),
                        HashSet::new(),
                        HashMap::new(),
                        None,
                        ExportInitialSettings {
                            dest_dir: Some(dir.clone()),
                            same_as_original,
                            formats,
                            jpeg_quality: 88,
                            tiff_bit_depth: ExportBitDepth::Bit16,
                            tiff_compression: TiffCompression::Deflate,
                            png_bit_depth: ExportBitDepth::Bit16,
                            webp_lossless: false,
                            webp_quality: 85,
                            max_long_edge: Some(2048),
                            dpi: Some(300),
                            remove_metadata: false,
                            remove_gps: true,
                            collision: ExportCollisionPolicy::AutoRename,
                        },
                        ctx.clone(),
                    );
                    ws.subfolder = "client-web-exports".to_string();
                    ws.active_preset_id = Some(long_preset_id.clone());
                    ws.saving_preset = saving_preset;
                    ws.preset_name_input = "Another Long Preset Name".to_string();
                    ws.preset_error =
                        Some("Example validation error that should wrap cleanly".into());
                    ws.confirm_delete_preset = !saving_preset;

                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(vw, vh),
                        )),
                        ..Default::default()
                    };

                    for _ in 0..3 {
                        let mut output = ctx.run_ui(input.clone(), |ui| {
                            egui::Panel::right("sidebar-right")
                                .exact_size(right_width)
                                .resizable(false)
                                .show(ui, |ui| {
                                    let _ = show_settings_panel(ui, &mut ws, &presets);
                                });
                            egui::CentralPanel::default().show(ui, |_ui| {});
                        });
                        output.textures_delta.clear();
                    }

                    let right_panel = egui::containers::panel::PanelState::load(
                        &ctx,
                        egui::Id::new("sidebar-right"),
                    )
                    .expect("right export settings panel state must exist");
                    assert!(
                        (right_panel.outer_rect.width() - right_width).abs() <= 2.0,
                        "formats {formats:?} viewport {vw}x{vh}: right panel width {} != expected {right_width}",
                        right_panel.outer_rect.width()
                    );
                    assert!(
                        right_panel.outer_rect.max.x <= vw + 2.0,
                        "formats {formats:?} viewport {vw}x{vh}: right panel overflowed viewport right edge ({} > {vw})",
                        right_panel.outer_rect.max.x
                    );
                    let expected_left_x = right_panel.outer_rect.max.x - right_width;
                    assert!(
                        (right_panel.outer_rect.min.x - expected_left_x).abs() <= 2.0,
                        "formats {formats:?} viewport {vw}x{vh}: right panel min.x shifted ({} vs {expected_left_x})",
                        right_panel.outer_rect.min.x
                    );
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_selection_quick_scope_selects_exact_subset_without_mutating_working_set() {
        let dir =
            std::env::temp_dir().join(format!("lowlab-export-libsel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.nef");
        let b = dir.join("b.nef");
        let c = dir.join("c.nef");
        for path in [&a, &b, &c] {
            fs::write(path, b"raw").unwrap();
        }
        let mut ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            vec![a.clone(), b.clone(), c.clone()],
            HashSet::new(),
            HashMap::new(),
            Some(a.clone()),
            default_initial_settings(Some(dir.clone())),
            egui::Context::default(),
        );
        ws.set_library_selection(vec![b.clone(), c.clone()]);
        ws.select_quick_scope(QuickScope::LibrarySelection);
        assert_eq!(ws.working_set_files.len(), 3);
        assert_eq!(ws.selected_edits.len(), 2);
        assert!(ws.is_photo_selected(&b));
        assert!(ws.is_photo_selected(&c));
        assert!(!ws.is_photo_selected(&a));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_edit_default_selection_checks_all_edited_under_edited_scope_and_active_otherwise() {
        let dir =
            std::env::temp_dir().join(format!("lowlab-export-multiedit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.nef");
        fs::write(&a, b"raw").unwrap();

        let e_default = Uuid::new_v4();
        let e_bw = Uuid::new_v4();
        let e_blank = Uuid::new_v4();
        let mut photo_edits = HashMap::new();
        photo_edits.insert(
            a.clone(),
            vec![
                VirtualEditSummary {
                    id: e_default,
                    name: "Default".to_string(),
                    is_active: false,
                    is_edited: true,
                },
                VirtualEditSummary {
                    id: e_bw,
                    name: "B&W".to_string(),
                    is_active: true,
                    is_edited: true,
                },
                VirtualEditSummary {
                    id: e_blank,
                    name: "Blank".to_string(),
                    is_active: false,
                    is_edited: false,
                },
            ],
        );

        let mut ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            vec![a.clone()],
            [a.clone()].into_iter().collect(),
            photo_edits,
            Some(a.clone()),
            default_initial_settings(Some(dir.clone())),
            egui::Context::default(),
        );
        // Under EditedInWorkingSet: both edited edits (Default + B&W) are checked; Blank is not.
        assert_eq!(ws.active_quick_scope, QuickScope::EditedInWorkingSet);
        assert_eq!(ws.total_output_count(), 2);
        let req = ws.build_start_request().expect("request");
        assert_eq!(req.targets.len(), 1);
        assert_eq!(req.targets[0].edit_ids, vec![e_default, e_bw]);

        // Switching to AllInWorkingSet checks active edit (B&W) only.
        ws.select_quick_scope(QuickScope::AllInWorkingSet);
        assert_eq!(ws.total_output_count(), 1);
        let req = ws.build_start_request().expect("request");
        assert_eq!(req.targets[0].edit_ids, vec![e_bw]);

        // Switching to CurrentPhoto checks active edit (B&W) only.
        ws.select_quick_scope(QuickScope::CurrentPhoto);
        assert_eq!(ws.total_output_count(), 1);
        let req = ws.build_start_request().expect("request");
        assert_eq!(req.targets[0].edit_ids, vec![e_bw]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_presets_preserves_independent_format_settings_and_matches_accurately() {
        use crate::core::export_presets::{
            builtin_export_presets, BUILTIN_ARCHIVE_ID, BUILTIN_WEB_ID,
        };

        let dir =
            std::env::temp_dir().join(format!("lowlab-export-presets-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let presets = builtin_export_presets();
        let web = presets.iter().find(|p| p.id == BUILTIN_WEB_ID).unwrap();
        let archive = presets.iter().find(|p| p.id == BUILTIN_ARCHIVE_ID).unwrap();

        let mut ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            Vec::new(),
            HashSet::new(),
            HashMap::new(),
            None,
            default_initial_settings(Some(dir.clone())),
            egui::Context::default(),
        );

        ws.apply_preset(web);
        assert_eq!(ws.formats, ExportFormats::single(ExportFormat::Jpeg));
        assert_eq!(ws.jpeg_quality, 82);
        assert!(ws.matches_preset(web));
        assert!(!ws.matches_preset(archive));

        // Applying Archive switches to 16-bit TIFF Deflate without overwriting JPEG quality.
        ws.apply_preset(archive);
        assert_eq!(ws.formats, ExportFormats::single(ExportFormat::Tiff));
        assert_eq!(ws.tiff_bit_depth, ExportBitDepth::Bit16);
        assert_eq!(ws.tiff_compression, TiffCompression::Deflate);
        assert_eq!(ws.jpeg_quality, 82);
        assert!(ws.matches_preset(archive));

        // Toggling JPEG on creates a multi-format selection (JPEG + TIFF) and marks Archive modified.
        assert!(ws.formats.toggle(ExportFormat::Jpeg));
        assert!(!ws.matches_preset(archive));
        assert_eq!(
            ws.formats,
            ExportFormats::from_iter_or_default([ExportFormat::Jpeg, ExportFormat::Tiff])
        );

        // Capturing and matching a multi-format user preset works cleanly.
        let multi_values = ws.capture_preset_values().unwrap();
        let multi_preset = ExportPresetDefinition {
            id: "user:delivery".to_string(),
            name: "Delivery".to_string(),
            builtin: false,
            path: None,
            values: multi_values,
        };
        assert!(ws.matches_preset(&multi_preset));
        assert!(preset_tooltip(&multi_preset).contains("JPEG Q82 + TIFF 16-bit (Deflate)"));

        // Changing TIFF compression marks multi-format preset as modified.
        ws.tiff_compression = TiffCompression::Lzw;
        assert!(!ws.matches_preset(&multi_preset));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_format_multiplies_output_count_across_selected_edits() {
        let dir = std::env::temp_dir().join(format!(
            "lowlab-export-multiformat-count-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.nef");
        fs::write(&a, b"raw").unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let mut photo_edits = HashMap::new();
        photo_edits.insert(
            a.clone(),
            vec![
                VirtualEditSummary {
                    id: e1,
                    name: "Default".to_string(),
                    is_active: true,
                    is_edited: true,
                },
                VirtualEditSummary {
                    id: e2,
                    name: "B&W".to_string(),
                    is_active: false,
                    is_edited: true,
                },
            ],
        );

        let mut ws = ExportWorkspace::open(
            std::slice::from_ref(&dir),
            Some(dir.clone()),
            vec![a.clone()],
            [a.clone()].into_iter().collect(),
            photo_edits,
            Some(a),
            default_initial_settings(Some(dir.clone())),
            egui::Context::default(),
        );
        // 2 edited Virtual Edits × 1 format = 2 outputs.
        assert_eq!(ws.total_output_count(), 2);

        // Enable TIFF + WebP -> 2 edits × 3 formats = 6 outputs.
        assert!(ws.formats.toggle(ExportFormat::Tiff));
        assert!(ws.formats.toggle(ExportFormat::Webp));
        assert_eq!(ws.total_output_count(), 6);

        let _ = fs::remove_dir_all(&dir);
    }
}
