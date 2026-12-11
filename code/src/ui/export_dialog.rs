//! The Export dialog: a near-fullscreen modal (90% of the window) for choosing
//! images across Library folders and exporting sRGB JPEGs with presets,
//! optional resizing/DPI, metadata/GPS stripping, and destination selection.
//!
//! Layout mirrors `import_dialog.rs`:
//! - Top: "Export" heading
//! - Left (25%): Library folders tree (pre-opened to active folder)
//! - Center (50%): responsive thumbnail grid with multi-folder selection and
//!   Select all / Deselect folder / Clear all actions
//! - Right (25%): Export presets (`Web` / `Print` / user), JPEG quality,
//!   optional resize & DPI, metadata/GPS options, collision policy, "Same as
//!   original folder" toggle or destination folder tree, and optional subfolder
//! - Bottom: selection count, Cancel, and Export
//!
//! Clicking Export emits `ExportDialogAction::StartExport` so the shell
//! immediately closes and drops this dialog (releasing textures and its
//! `ThumbWorker`) and runs the export on a background thread with progress
//! shown inside the disabled sidebar Export button.

use std::collections::{HashMap, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::core::export::{
    ExportCollisionPolicy, ExportDestination, ExportSettings, DEFAULT_RESIZE_LONG_EDGE,
    MAX_EXPORT_DPI, MAX_JPEG_QUALITY, MAX_MAX_LONG_EDGE, MIN_EXPORT_DPI, MIN_JPEG_QUALITY,
    MIN_MAX_LONG_EDGE,
};
use crate::core::export_presets::{
    is_builtin_name, ExportPresetDefinition, ExportPresetDestination, ExportPresetValues,
};
use crate::core::fs_watch::MountWatcher;
use crate::core::import::is_safe_subfolder;
use crate::core::loader;
use crate::core::thumb_worker::{ThumbResponse, ThumbWorker};
use crate::ui::folder_tree::{self, FolderTreeAction, TreeKind, TreeSelection, TreeState};
use crate::ui::mounts;

const DIALOG_FRACTION: f32 = 0.9;
const TITLE_HEIGHT: f32 = 36.0;
const FOOTER_HEIGHT: f32 = 48.0;
const MOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const MIN_CELL_EDGE: f32 = 150.0;
const MAX_CELL_EDGE: f32 = 220.0;
const CELL_LABEL_HEIGHT: f32 = 16.0;
const DEFAULT_EXPORT_DPI: u16 = 300;
const SECTION_TITLE_SIZE: f32 = 14.0;
const MIN_SIDE_PANEL_WIDTH: f32 = 240.0;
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

/// Last-used settings passed from `AppPreferences` when opening the dialog.
pub struct ExportInitialSettings {
    pub dest_dir: Option<PathBuf>,
    pub same_as_original: bool,
    pub jpeg_quality: u8,
    pub max_long_edge: Option<u32>,
    pub dpi: Option<u16>,
    pub remove_metadata: bool,
    pub remove_gps: bool,
    pub collision: ExportCollisionPolicy,
}

/// Payload emitted when the user clicks "Export" in the dialog.
pub struct ExportStartRequest {
    pub files: Vec<PathBuf>,
    pub settings: ExportSettings,
}

/// Outcome of rendering the Export dialog on one frame.
pub enum ExportDialogAction {
    None,
    Cancel,
    StartExport(ExportStartRequest),
    SavePreset {
        name: String,
        values: ExportPresetValues,
        existing: Option<(String, PathBuf)>,
    },
    DeletePreset {
        id: String,
        path: PathBuf,
    },
}

/// Session state for the Export dialog; created on open and dropped immediately
/// on close or when Export starts (releasing `ThumbWorker` and textures).
pub struct ExportDialogState {
    roots: Vec<PathBuf>,
    fallback_root: Option<PathBuf>,
    source_tree: TreeState,
    current_folder: Option<PathBuf>,
    listing_generation: u64,
    listing_state: ListingState,
    files: Vec<PathBuf>,
    selected: HashSet<PathBuf>,
    thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    worker: Option<ThumbWorker>,
    drives: Vec<mounts::Drive>,
    dest_tree: TreeState,
    dest_folder: Option<PathBuf>,
    dest_input: String,
    same_as_original: bool,
    subfolder: String,
    jpeg_quality: u8,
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
}

impl ExportDialogState {
    pub fn open(
        roots: &[PathBuf],
        initial_folder: Option<PathBuf>,
        initial_selected: Option<PathBuf>,
        initial: ExportInitialSettings,
        ctx: egui::Context,
    ) -> Self {
        let worker = match ThumbWorker::spawn() {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("[lowlab] export thumbnails unavailable: {error}");
                None
            }
        };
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

        let mut selected = HashSet::new();
        if let Some(file) = initial_selected.filter(|p| p.is_file() && loader::is_importable_image(p))
        {
            selected.insert(file);
        }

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

        let mut state = Self {
            roots: roots.to_vec(),
            fallback_root,
            source_tree,
            current_folder: None,
            listing_generation: 0,
            listing_state: ListingState::NoFolder,
            files: Vec::new(),
            selected,
            thumbs: HashMap::new(),
            worker,
            drives,
            dest_tree,
            dest_folder,
            dest_input,
            same_as_original: initial.same_as_original,
            subfolder: String::new(),
            jpeg_quality: initial
                .jpeg_quality
                .clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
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
        };
        if let Some(folder) = start_folder {
            state.request_folder(folder);
        }
        state
    }

    /// Called by the shell after `PresetWorker` finishes saving an export preset.
    pub fn on_preset_saved(&mut self, id: String) {
        self.active_preset_id = Some(id);
        self.saving_preset = false;
        self.preset_name_input.clear();
        self.preset_error = None;
        self.confirm_delete_preset = false;
    }

    /// Called by the shell after `PresetWorker` deletes a user export preset.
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

    /// Non-blocking per-frame poll of the dialog's thumbnail worker and drive
    /// watcher.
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

        if let Some(worker) = self.worker.as_ref() {
            for response in worker.drain_responses() {
                self.apply_thumb_response(ctx, response);
                ctx.request_repaint();
            }
        }
    }

    fn apply_thumb_response(&mut self, ctx: &egui::Context, response: ThumbResponse) {
        match response {
            ThumbResponse::Listing {
                folder,
                generation,
                files,
                error,
            } => {
                if generation == self.listing_generation
                    && self.current_folder.as_deref() == folder.as_deref()
                {
                    self.files = files;
                    self.listing_state = match error {
                        Some(error) => ListingState::Failed(error),
                        None => ListingState::Ready,
                    };
                }
            }
            ThumbResponse::Thumb {
                generation,
                path,
                image,
            } => {
                if generation != self.listing_generation || self.thumbs.contains_key(&path) {
                    return;
                }
                let texture = image.map(|thumb| {
                    ctx.load_texture(
                        format!("lowlab-export-thumb:{}", path.display()),
                        egui::ColorImage::from_rgb(thumb.size, &thumb.rgb8),
                        egui::TextureOptions::LINEAR,
                    )
                });
                self.thumbs.insert(path, texture);
            }
            ThumbResponse::Complete { .. } | ThumbResponse::Metadata { .. } => {}
        }
    }

    fn request_folder(&mut self, folder: PathBuf) {
        self.listing_generation = self.listing_generation.wrapping_add(1);
        self.current_folder = Some(folder.clone());
        self.files.clear();
        self.listing_state = ListingState::Loading;
        if let Some(worker) = self.worker.as_ref() {
            worker.request(folder, self.listing_generation);
        } else {
            self.listing_state = ListingState::Failed("thumbnail worker unavailable".into());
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
        self.jpeg_quality = v.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY);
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
        let output_matches = self.jpeg_quality == v.jpeg_quality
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
            jpeg_quality: self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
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
            jpeg_quality: self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
            max_long_edge: self.current_max_long_edge(),
            dpi: self.current_dpi(),
            remove_metadata: self.remove_metadata,
            remove_gps: self.remove_gps,
            collision: self.collision,
        })
    }

    fn build_start_request(&self) -> Option<ExportStartRequest> {
        let settings = self.settings()?;
        if self.selected.is_empty() {
            return None;
        }
        let mut files: Vec<PathBuf> = self.selected.iter().cloned().collect();
        files.sort();
        Some(ExportStartRequest { files, settings })
    }

    fn destination_preview_text(&self) -> Option<String> {
        let settings = self.settings()?;
        match settings.single_destination_folder().ok()? {
            Some(path) => Some(path.display().to_string()),
            None => {
                let sub = settings.validated_subfolder().ok().flatten();
                let mut parents = self
                    .selected
                    .iter()
                    .filter_map(|file| file.parent().map(Path::to_path_buf));
                let first_parent = parents.next();
                let single_parent = first_parent
                    .filter(|first| parents.all(|other| other == *first));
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

/// Renders the Export modal dialog and returns the user's action for the shell.
pub fn show(
    ctx: &egui::Context,
    dialog: &mut ExportDialogState,
    export_presets: &[ExportPresetDefinition],
) -> ExportDialogAction {
    let dialog_size = ctx.viewport_rect().size() * DIALOG_FRACTION;
    let frame = egui::Frame::popup(&ctx.style_of(ctx.theme()));
    let frame_margin = frame.total_margin().sum();
    let content_size = egui::vec2(
        (dialog_size.x - frame_margin.x).max(0.0),
        (dialog_size.y - frame_margin.y).max(0.0),
    );

    let mut action = ExportDialogAction::None;
    let id = egui::Id::new("lowlab-export");
    let modal = egui::Modal::new(id)
        .frame(frame)
        .area(egui::Modal::default_area(id).default_size(dialog_size))
        .show(ctx, |ui| {
            ui.set_max_size(content_size);
            ui.set_min_size(content_size);
            let max_side_width = ui.available_width() * 0.35;
            let side_width = (ui.available_width() * 0.25)
                .clamp(MIN_SIDE_PANEL_WIDTH.min(max_side_width), max_side_width);

            egui::Panel::top("lowlab-export-title")
                .exact_size(TITLE_HEIGHT)
                .resizable(false)
                .show(ui, |ui| {
                    ui.heading("Export");
                });

            egui::Panel::bottom("lowlab-export-footer")
                .exact_size(FOOTER_HEIGHT)
                .resizable(false)
                .show(ui, |ui| {
                    if let Some(start) = footer(ui, dialog) {
                        action = ExportDialogAction::StartExport(start);
                        ui.close();
                    }
                });

            egui::Panel::left("lowlab-export-sources")
                .exact_size(side_width)
                .resizable(false)
                .show(ui, |ui| sources(ui, dialog));

            egui::Panel::right("lowlab-export-settings")
                .exact_size(side_width)
                .resizable(false)
                .show(ui, |ui| {
                    // Pin settings content strictly inside the right panel's
                    // available rect so ScrollArea::vertical() can never expand
                    // the panel's returned outer rect past `side_width` (which
                    // would cause egui Panel::right to shift `min.x` rightward
                    // and let CentralPanel clip the left edge).
                    let panel_rect = ui.available_rect_before_wrap();
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(panel_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    child.set_clip_rect(panel_rect.intersect(ui.clip_rect()));
                    child.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
                    if let Some(preset_action) =
                        settings_panel(&mut child, dialog, export_presets)
                    {
                        action = preset_action;
                    }
                    ui.advance_cursor_after_rect(panel_rect);
                });

            egui::CentralPanel::default().show(ui, |ui| file_grid(ui, dialog));
        });

    if !matches!(action, ExportDialogAction::None) {
        return action;
    }
    if modal.should_close() {
        return ExportDialogAction::Cancel;
    }
    ExportDialogAction::None
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(SECTION_TITLE_SIZE).strong());
    ui.add_space(2.0);
}

fn sources(ui: &mut egui::Ui, dialog: &mut ExportDialogState) {
    section_title(ui, "Library folders");
    ui.separator();

    let source_roots: Vec<PathBuf> = if !dialog.roots.is_empty() {
        dialog.roots.clone()
    } else if let Some(fallback) = dialog.fallback_root.clone() {
        vec![fallback]
    } else {
        ui.label(
            egui::RichText::new(
                "No root folders configured.\nAdd one in the Library sidebar first.",
            )
            .weak(),
        );
        return;
    };

    let mut navigated = None;
    egui::ScrollArea::vertical()
        .id_salt("lowlab-export-source-tree")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for root in &source_roots {
                if let Some(FolderTreeAction::Navigate(path)) = folder_tree::folder_node(
                    ui,
                    &mut dialog.source_tree,
                    root,
                    0,
                    TreeKind::Navigate,
                    egui::Id::new(("export-source", root)),
                    TreeSelection {
                        folder: dialog.current_folder.as_deref(),
                        file: None,
                        show_files: false,
                    },
                ) {
                    navigated = Some(path);
                }
            }
        });
    if let Some(path) = navigated {
        dialog.request_folder(path);
    }
}

fn file_grid(ui: &mut egui::Ui, dialog: &mut ExportDialogState) {
    let Some(folder) = dialog.current_folder.clone() else {
        empty_hint(ui, "pick a folder on the left");
        return;
    };

    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let has_any_selected = !dialog.selected.is_empty();
            if ui
                .add_enabled(has_any_selected, egui::Button::new("Clear all").small())
                .clicked()
            {
                dialog.selected.clear();
            }

            let folder_selected_count = dialog
                .files
                .iter()
                .filter(|file| dialog.selected.contains(*file))
                .count();
            if ui
                .add_enabled(
                    folder_selected_count > 0,
                    egui::Button::new("Deselect folder").small(),
                )
                .clicked()
            {
                for file in &dialog.files {
                    dialog.selected.remove(file);
                }
            }

            let all_in_folder_selected =
                !dialog.files.is_empty() && folder_selected_count == dialog.files.len();
            if ui
                .add_enabled(
                    !dialog.files.is_empty() && !all_in_folder_selected,
                    egui::Button::new("Select all").small(),
                )
                .clicked()
            {
                for file in &dialog.files {
                    dialog.selected.insert(file.clone());
                }
            }

            let path_text = folder.display().to_string();
            ui.add(egui::Label::new(egui::RichText::new(&path_text).small().strong()).truncate())
                .on_hover_text(path_text);
        });
    });
    ui.separator();

    match &dialog.listing_state {
        ListingState::NoFolder => {
            empty_hint(ui, "pick a folder on the left");
            return;
        }
        ListingState::Loading => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Scanning this folder and its subfolders…");
            });
            return;
        }
        ListingState::Failed(error) => {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
            return;
        }
        ListingState::Ready if dialog.files.is_empty() => {
            ui.label(egui::RichText::new("No supported images in this folder tree.").weak());
            return;
        }
        ListingState::Ready => {}
    }

    egui::ScrollArea::vertical()
        .id_salt("lowlab-export-grid")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let files = dialog.files.clone();
            let mut toggled: Option<PathBuf> = None;
            let spacing = egui::vec2(8.0, 8.0);
            ui.spacing_mut().item_spacing = spacing;
            let layout = grid_layout(ui.available_width(), spacing.x);
            for row in files.chunks(layout.columns) {
                ui.horizontal(|ui| {
                    for file in row {
                        let selected = dialog.selected.contains(file);
                        if grid_cell(ui, dialog, file, selected, layout.cell_edge) {
                            toggled = Some(file.clone());
                        }
                    }
                });
            }
            if let Some(file) = toggled {
                if !dialog.selected.remove(&file) {
                    dialog.selected.insert(file);
                }
            }
        });
}

fn grid_cell(
    ui: &mut egui::Ui,
    dialog: &ExportDialogState,
    file: &Path,
    selected: bool,
    cell_edge: f32,
) -> bool {
    let cell_size = egui::vec2(
        cell_edge,
        cell_edge + CELL_LABEL_HEIGHT + ui.spacing().item_spacing.y,
    );
    ui.allocate_ui_with_layout(cell_size, egui::Layout::top_down(egui::Align::Min), |ui| {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(cell_edge, cell_edge), egui::Sense::click());
        let painter = ui.painter();

        let state = match dialog.thumbs.get(file) {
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

        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        ui.add_sized(
            egui::vec2(cell_edge, CELL_LABEL_HEIGHT),
            egui::Label::new(egui::RichText::new(&name).small()).truncate(),
        )
        .on_hover_text(name);
        response.clicked()
    })
    .inner
}

fn preset_tooltip(preset: &ExportPresetDefinition) -> String {
    let v = &preset.values;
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
    format!("{size}{dpi}, Q{}, {meta}", v.jpeg_quality)
}

fn presets_section(
    ui: &mut egui::Ui,
    dialog: &mut ExportDialogState,
    export_presets: &[ExportPresetDefinition],
) -> Option<ExportDialogAction> {
    let mut action = None;
    section_title(ui, "Preset");

    let active_preset = dialog
        .active_preset_id
        .as_deref()
        .and_then(|id| export_presets.iter().find(|p| p.id == id));
    let selected_label = match active_preset {
        Some(preset) if dialog.matches_preset(preset) => preset.name.clone(),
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
                let is_active = dialog.active_preset_id.as_deref() == Some(preset.id.as_str());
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
                    let is_active =
                        dialog.active_preset_id.as_deref() == Some(preset.id.as_str());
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
            dialog.saving_preset = !dialog.saving_preset;
            dialog.confirm_delete_preset = false;
            dialog.preset_error = None;
            if dialog.saving_preset && dialog.preset_name_input.trim().is_empty() {
                if let Some(user_preset) = active_user_preset {
                    dialog.preset_name_input = user_preset.name.clone();
                }
            }
        }

        if active_user_preset.is_some()
            && ui
                .small_button("Delete")
                .on_hover_text("Delete this user preset")
                .clicked()
        {
            dialog.confirm_delete_preset = !dialog.confirm_delete_preset;
            dialog.saving_preset = false;
            dialog.preset_error = None;
        }
    });

    if let Some(preset) = chosen {
        dialog.apply_preset(&preset);
    }

    if dialog.confirm_delete_preset {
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
                        action = Some(ExportDialogAction::DeletePreset {
                            id: user_preset.id.clone(),
                            path,
                        });
                    }
                    dialog.confirm_delete_preset = false;
                }
                if ui.small_button("Cancel").clicked() {
                    dialog.confirm_delete_preset = false;
                }
            });
        } else {
            dialog.confirm_delete_preset = false;
        }
    }

    if dialog.saving_preset {
        ui.add_space(4.0);
        let trimmed = dialog.preset_name_input.trim().to_string();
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
            egui::TextEdit::singleline(&mut dialog.preset_name_input)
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
                dialog.saving_preset = false;
                dialog.preset_error = None;
            }
        });
        if submit {
            if trimmed.is_empty() {
                dialog.preset_error = Some("Enter a preset name".to_string());
            } else if is_builtin_name(&trimmed) {
                dialog.preset_error = Some(format!(
                    "'{trimmed}' is a built-in preset; choose another name"
                ));
            } else {
                match dialog.capture_preset_values() {
                    Ok(values) => {
                        let existing = matching_user
                            .and_then(|p| p.path.clone().map(|path| (p.id.clone(), path)));
                        dialog.preset_error = None;
                        action = Some(ExportDialogAction::SavePreset {
                            name: trimmed,
                            values,
                            existing,
                        });
                    }
                    Err(msg) => {
                        dialog.preset_error = Some(msg.to_string());
                    }
                }
            }
        }
    }

    if let Some(error) = dialog.preset_error.as_deref() {
        ui.add(
            egui::Label::new(
                egui::RichText::new(error)
                    .small()
                    .color(egui::Color32::LIGHT_RED),
            )
            .wrap(),
        );
    }

    action
}

fn settings_panel(
    ui: &mut egui::Ui,
    dialog: &mut ExportDialogState,
    export_presets: &[ExportPresetDefinition],
) -> Option<ExportDialogAction> {
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt("lowlab-export-settings-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 4,
                    right: 8,
                    top: 2,
                    bottom: 6,
                })
                .show(ui, |ui| {
                    if let Some(preset_action) = presets_section(ui, dialog, export_presets) {
                        action = Some(preset_action);
                    }

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "Output format");
                    ui.label(egui::RichText::new("JPEG (sRGB)").weak());
                    ui.add_space(8.0);

                    section_title(ui, "JPEG quality");
                    ui.scope(|ui| {
                        ui.spacing_mut().slider_width =
                            (ui.available_width() - 68.0).clamp(80.0, 220.0);
                        ui.add(
                            egui::Slider::new(
                                &mut dialog.jpeg_quality,
                                MIN_JPEG_QUALITY..=MAX_JPEG_QUALITY,
                            )
                            .clamping(egui::SliderClamping::Always),
                        );
                    });
                    ui.add_space(8.0);

                    section_title(ui, "Size & resolution");
                    ui.checkbox(&mut dialog.resize_enabled, "Limit long edge");
                    ui.horizontal(|ui| {
                        ui.add_space(SECTION_CONTENT_INDENT);
                        if dialog.resize_enabled {
                            ui.add(
                                egui::DragValue::new(&mut dialog.max_long_edge)
                                    .range(MIN_MAX_LONG_EDGE..=MAX_MAX_LONG_EDGE)
                                    .speed(16.0)
                                    .suffix(" px"),
                            );
                        } else {
                            ui.label(egui::RichText::new("Full resolution").small().weak());
                        }
                    });
                    ui.add_space(4.0);
                    ui.checkbox(&mut dialog.dpi_enabled, "Set DPI");
                    ui.horizontal(|ui| {
                        ui.add_space(SECTION_CONTENT_INDENT);
                        if dialog.dpi_enabled {
                            ui.add(
                                egui::DragValue::new(&mut dialog.dpi)
                                    .range(MIN_EXPORT_DPI..=MAX_EXPORT_DPI)
                                    .speed(1.0)
                                    .suffix(" DPI"),
                            );
                            if ui.small_button("72").clicked() {
                                dialog.dpi = 72;
                            }
                            if ui.small_button("300").clicked() {
                                dialog.dpi = 300;
                            }
                        } else {
                            ui.label(egui::RichText::new("Default").small().weak());
                        }
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "Metadata");
                    ui.checkbox(&mut dialog.remove_metadata, "Remove all metadata");
                    if dialog.remove_metadata {
                        let mut always_on = true;
                        ui.add_enabled(false, egui::Checkbox::new(&mut always_on, "Remove GPS"));
                    } else {
                        ui.checkbox(&mut dialog.remove_gps, "Remove GPS");
                    }
                    let meta_hint = if dialog.remove_metadata {
                        "Strips all EXIF metadata"
                    } else if dialog.remove_gps {
                        "Keeps camera/lens EXIF; strips GPS"
                    } else {
                        "Keeps camera, lens, date & GPS EXIF"
                    };
                    ui.add(egui::Label::new(egui::RichText::new(meta_hint).small().weak()).wrap());

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "If file exists");
                    ui.radio_value(
                        &mut dialog.collision,
                        ExportCollisionPolicy::AutoRename,
                        "Auto-rename (photo_1.jpg)",
                    );
                    ui.radio_value(&mut dialog.collision, ExportCollisionPolicy::Skip, "Skip");
                    ui.radio_value(
                        &mut dialog.collision,
                        ExportCollisionPolicy::Overwrite,
                        "Overwrite",
                    );

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);

                    section_title(ui, "Destination folder");
                    ui.checkbox(&mut dialog.same_as_original, "Same as original folder");

                    if dialog.same_as_original {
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
                            egui::TextEdit::singleline(&mut dialog.dest_input)
                                .hint_text("/path/to/export")
                                .margin(egui::Margin::symmetric(8, 5))
                                .desired_width((ui.available_width() - 18.0).max(40.0)),
                        );
                        if path_response.changed() {
                            dialog.sync_destination_from_input();
                        }
                        if !dialog.dest_input.trim().is_empty() && dialog.dest_folder.is_none() {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new("Enter an existing folder path")
                                        .color(egui::Color32::LIGHT_RED),
                                )
                                .wrap(),
                            );
                        }

                        ui.add_space(6.0);
                        let tree_roots: Vec<PathBuf> = if !dialog.drives.is_empty() {
                            dialog
                                .drives
                                .iter()
                                .map(|drive| drive.mount_point.clone())
                                .collect()
                        } else {
                            dialog.roots.clone()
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
                                                &mut dialog.dest_tree,
                                                root,
                                                0,
                                                TreeKind::Destination,
                                                egui::Id::new(("export-destination", root)),
                                                TreeSelection {
                                                    folder: dialog.dest_folder.as_deref(),
                                                    file: None,
                                                    show_files: false,
                                                },
                                            )
                                        {
                                            selected = Some(path);
                                        }
                                    }
                                    if let Some(path) = selected {
                                        dialog.set_destination_from_tree(path);
                                    }
                                });
                        }
                    }

                    ui.add_space(8.0);
                    section_title(ui, "New subfolder");
                    ui.add(
                        egui::TextEdit::singleline(&mut dialog.subfolder)
                            .hint_text("optional")
                            .margin(egui::Margin::symmetric(8, 5))
                            .desired_width((ui.available_width() - 18.0).max(40.0)),
                    );
                    if !dialog.subfolder.trim().is_empty()
                        && !is_safe_subfolder(dialog.subfolder.trim())
                    {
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

                    if let Some(target_preview) = dialog.destination_preview_text() {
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
    action
}

fn footer(ui: &mut egui::Ui, dialog: &ExportDialogState) -> Option<ExportStartRequest> {
    let mut start_request = None;
    ui.horizontal(|ui| {
        let selected_total = dialog.selected.len();
        let in_folder = dialog
            .files
            .iter()
            .filter(|file| dialog.selected.contains(*file))
            .count();
        let count_text = if dialog.current_folder.is_some() {
            format!("{selected_total} selected ({in_folder} in this folder)")
        } else {
            format!("{selected_total} selected")
        };
        ui.label(egui::RichText::new(count_text).weak());

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let export_enabled = dialog.settings().is_some() && !dialog.selected.is_empty();
            if ui
                .add_enabled(export_enabled, egui::Button::new("Export"))
                .clicked()
            {
                start_request = dialog.build_start_request();
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });
    });
    start_request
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
        let dir = std::env::temp_dir().join(format!("lowlab-export-dlg-{}", std::process::id()));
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
    fn right_sidebar_never_overflows_or_clips_left_edge_across_viewport_sizes() {
        use crate::core::export_presets::builtin_export_presets;

        let dir = std::env::temp_dir().join(format!(
            "lowlab-export-layout-very-long-directory-name-for-clipping-regression-{}",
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
                jpeg_quality: 84,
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

        for (same_as_original, saving_preset) in [(false, true), (true, false)] {
            for (vw, vh) in [(1024.0f32, 700.0f32), (1280.0, 800.0), (1920.0, 1080.0)] {
                let ctx = egui::Context::default();
                let mut dialog = ExportDialogState {
                    roots: vec![dir.clone()],
                    fallback_root: None,
                    source_tree: TreeState::new(),
                    current_folder: Some(dir.clone()),
                    listing_generation: 1,
                    listing_state: ListingState::Ready,
                    files: Vec::new(),
                    selected: HashSet::new(),
                    thumbs: HashMap::new(),
                    worker: None,
                    drives: Vec::new(),
                    dest_tree: TreeState::new(),
                    dest_folder: Some(dir.clone()),
                    dest_input: dir.display().to_string(),
                    same_as_original,
                    subfolder: "client-web-exports".to_string(),
                    jpeg_quality: 88, // deliberately differs from preset to trigger "(modified)"
                    resize_enabled: true,
                    max_long_edge: 2048,
                    dpi_enabled: true,
                    dpi: 300,
                    remove_metadata: false,
                    remove_gps: true,
                    collision: ExportCollisionPolicy::AutoRename,
                    active_preset_id: Some(long_preset_id.clone()),
                    saving_preset,
                    preset_name_input: "Another Long Preset Name".to_string(),
                    preset_error: Some("Example validation error that should wrap cleanly".into()),
                    confirm_delete_preset: !saving_preset,
                    mount_watcher: None,
                    next_mount_scan: Instant::now() + MOUNT_REFRESH_INTERVAL,
                };

                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(vw, vh),
                    )),
                    ..Default::default()
                };

                for _ in 0..3 {
                    let mut output = ctx.run_ui(input.clone(), |ui| {
                        let _ = show(ui.ctx(), &mut dialog, &presets);
                    });
                    output.textures_delta.clear();
                }

                let frame = egui::Frame::popup(&ctx.style_of(ctx.theme()));
                let dialog_w = vw * DIALOG_FRACTION;
                let content_w = (dialog_w - frame.total_margin().sum().x).max(0.0);
                let max_side = content_w * 0.35;
                let expected_side =
                    (content_w * 0.25).clamp(MIN_SIDE_PANEL_WIDTH.min(max_side), max_side);
                let modal_right_content_x = (vw + content_w) * 0.5;

                let right_panel = egui::containers::panel::PanelState::load(
                    &ctx,
                    egui::Id::new("lowlab-export-settings"),
                )
                .expect("right export settings panel state must exist");
                assert!(
                    (right_panel.outer_rect.width() - expected_side).abs() <= 2.0,
                    "viewport {vw}x{vh}: right panel width {} != expected {expected_side}",
                    right_panel.outer_rect.width()
                );
                assert!(
                    right_panel.outer_rect.max.x <= modal_right_content_x + 2.0,
                    "viewport {vw}x{vh}: right panel overflowed modal right edge ({} > {modal_right_content_x})",
                    right_panel.outer_rect.max.x
                );
                let expected_left_x = right_panel.outer_rect.max.x - expected_side;
                assert!(
                    (right_panel.outer_rect.min.x - expected_left_x).abs() <= 2.0,
                    "viewport {vw}x{vh}: right panel min.x shifted ({} vs {expected_left_x})",
                    right_panel.outer_rect.min.x
                );
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
