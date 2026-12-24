//! Embedded Import workspace: Left (Mounted Drives), Center (Source Grid),
//! Right (Destination & Mode), and a full-width bottom action bar.
//!
//! Background transfer execution (`ImportHandle`) is owned by `LowLabApp` so
//! switching away mid-import immediately drops this workspace's `ThumbWorker`,
//! `MountWatcher`, and session thumbnail textures while the transfer continues
//! in the background and feeds the `Import` header tab's progress fill
//! (AGENTS.md memory rules).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::core::fingerprint::ContentFingerprint;
use crate::core::fs_watch::MountWatcher;
use crate::core::import::{self, ImportMode, ImportSettings};
use crate::core::index_worker::IndexHandle;
use crate::core::loader;
use crate::core::thumb_worker::{ListingOptions, ThumbResponse, ThumbWorker};
use crate::ui::folder_tree::{self, FolderTreeAction, TreeKind, TreeSelection, TreeState};
use crate::ui::header::HeaderJobProgress;
use crate::ui::icons;
use crate::ui::mounts;

pub const FOOTER_HEIGHT: f32 = 46.0;
const MOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// Thumbnail cells adapt to the center width while staying readable.
const MIN_CELL_EDGE: f32 = 150.0;
const MAX_CELL_EDGE: f32 = 220.0;
const CELL_LABEL_HEIGHT: f32 = 16.0;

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

/// The full-texture UV rect (egui 0.36 carries no exported constant).
fn full_uv() -> egui::Rect {
    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0))
}

/// Completed import summary delivered back to the workspace when an import
/// finishes while the user is on the Import stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportCompletion {
    pub imported: usize,
    pub skipped: usize,
    pub failed: usize,
    pub destination: Option<PathBuf>,
    pub summary: String,
    pub imported_paths: Vec<PathBuf>,
}

/// Request emitted when the user clicks `[ Import ]` so `LowLabApp` launches
/// the background transfer.
#[derive(Clone, Debug)]
pub struct ImportStartRequest {
    pub files: Vec<PathBuf>,
    pub settings: ImportSettings,
}

/// Commands emitted by the Import workspace action bar / panels.
#[derive(Default)]
pub struct ImportAction {
    pub start_import: Option<ImportStartRequest>,
    pub handoff_to_cull: bool,
    pub go_to_library: bool,
}

/// Action emitted by the post-import completion feedback modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportCompletionDialogAction {
    KeepImporting,
    GoToLibrary,
    GoToCulling,
    Dismiss,
}

#[derive(Default)]
enum ListingState {
    #[default]
    NoFolder,
    Loading,
    Ready,
    Failed(String),
}

/// Transient UI state for one visit to the embedded Import stage; dropped on
/// stage exit so its `ThumbWorker`, `MountWatcher`, and GPU textures are freed.
pub struct ImportWorkspace {
    /// Drives parsed at open (internal, external, USB).
    drives: Vec<mounts::Drive>,
    /// Drive tree expansion state.
    tree: TreeState,
    /// Folder listed in the center grid; `None` until one is picked.
    current_folder: Option<PathBuf>,
    listing_generation: u64,
    listing_state: ListingState,
    /// Listing of `current_folder` (worker-provided; empty until it answers).
    files: Vec<PathBuf>,
    /// Whether `current_folder` includes images inside subfolders.
    include_subfolders: bool,
    /// Whether the source grid restricts to camera RAW files only.
    raw_only: bool,
    /// Whether cross-folder duplicates already in the Library Index are
    /// excluded from "Select all" and skipped during import.
    skip_duplicates: bool,
    /// Selected files across visited folders.
    selected: HashSet<PathBuf>,
    /// Session thumbnail cache: path -> texture (`None` = no preview possible).
    thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    /// Detected cross-folder Library duplicates (`source_path -> existing_library_path`).
    duplicate_matches: HashMap<PathBuf, PathBuf>,
    /// Fingerprints computed by `ThumbWorker` awaiting batched lookup on `IndexWorker`.
    pending_fp_lookups: Vec<(PathBuf, ContentFingerprint)>,
    /// Optional handle to `IndexWorker` for fingerprint duplicate lookups.
    index: Option<IndexHandle>,
    /// Configured Library roots (snapshotted on entering Import).
    roots: Vec<PathBuf>,
    dest_root: Option<PathBuf>,
    dest_folder: Option<PathBuf>,
    destination_tree: TreeState,
    subfolder: String,
    mode: ImportMode,
    worker: Option<ThumbWorker>,
    mount_watcher: Option<MountWatcher>,
    next_mount_scan: Instant,
    /// Most recent finished import during this visit (drives `[ Cull → ]`).
    last_completion: Option<ImportCompletion>,
}

impl ImportWorkspace {
    pub fn open(
        roots: &[PathBuf],
        mode: ImportMode,
        include_subfolders: bool,
        raw_only: bool,
        skip_duplicates: bool,
        index: Option<IndexHandle>,
        ctx: egui::Context,
    ) -> Self {
        let worker = match ThumbWorker::spawn() {
            Ok(worker) => Some(worker),
            Err(error) => {
                // The workspace still works: files list, selection, import.
                eprintln!("[lowlab] thumbnails unavailable: {error}");
                None
            }
        };
        let mount_watcher = match MountWatcher::new(ctx) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                eprintln!("[lowlab] removable-drive notifications unavailable: {error}");
                None
            }
        };
        let dest_root = roots.first().cloned();
        let dest_folder = dest_root.clone();
        let mut destination_tree = TreeState::new();
        for root in roots {
            destination_tree.open(root);
        }
        Self {
            drives: mounts::drives(),
            tree: TreeState::new(),
            current_folder: None,
            listing_generation: 0,
            listing_state: ListingState::NoFolder,
            files: Vec::new(),
            include_subfolders,
            raw_only,
            skip_duplicates,
            selected: HashSet::new(),
            thumbs: HashMap::new(),
            duplicate_matches: HashMap::new(),
            pending_fp_lookups: Vec::new(),
            index,
            dest_root,
            dest_folder,
            destination_tree,
            roots: roots.to_vec(),
            subfolder: String::new(),
            mode,
            worker,
            mount_watcher,
            next_mount_scan: Instant::now() + MOUNT_REFRESH_INTERVAL,
            last_completion: None,
        }
    }

    /// Drains the mount watcher and thumbnail worker (non-blocking, called
    /// from `LowLabApp::logic` once per frame while on Import).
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
        if !self.pending_fp_lookups.is_empty() {
            if let Some(index) = self.index.as_ref() {
                let batch = std::mem::take(&mut self.pending_fp_lookups);
                index.lookup_fingerprints(self.listing_generation, batch);
            } else {
                self.pending_fp_lookups.clear();
            }
        }
    }

    /// Applies cross-folder duplicate lookup results emitted by `IndexWorker`.
    pub fn apply_fingerprint_matches(
        &mut self,
        generation: u64,
        matches: Vec<(PathBuf, PathBuf)>,
    ) {
        if generation != self.listing_generation {
            return;
        }
        for (source, existing) in matches {
            self.duplicate_matches.insert(source, existing);
        }
    }

    pub fn skip_duplicates(&self) -> bool {
        self.skip_duplicates
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.listing_state, ListingState::Loading)
            || self.files.iter().any(|path| !self.thumbs.contains_key(path))
    }

    pub fn mode(&self) -> ImportMode {
        self.mode
    }

    pub fn include_subfolders(&self) -> bool {
        self.include_subfolders
    }

    pub fn raw_only(&self) -> bool {
        self.raw_only
    }

    pub fn set_include_subfolders(&mut self, enabled: bool) {
        if self.include_subfolders == enabled {
            return;
        }
        self.include_subfolders = enabled;
        if let Some(folder) = self.current_folder.clone() {
            self.request_folder(folder);
        }
    }

    pub fn set_raw_only(&mut self, enabled: bool) {
        if self.raw_only == enabled {
            return;
        }
        self.raw_only = enabled;
        if enabled {
            self.selected.retain(|path| loader::is_raw_path(path));
        }
        if let Some(folder) = self.current_folder.clone() {
            self.request_folder(folder);
        }
    }

    /// Applies updated Import defaults from Settings while the Import stage is open.
    pub fn apply_default_preferences(
        &mut self,
        mode: ImportMode,
        include_subfolders: bool,
        raw_only: bool,
        skip_duplicates: bool,
    ) {
        self.mode = mode;
        self.skip_duplicates = skip_duplicates;
        self.set_include_subfolders(include_subfolders);
        self.set_raw_only(raw_only);
    }

    /// Called by `LowLabApp` when a background import finishes while the user
    /// is on the Import stage: stays on Import with a completion summary and
    /// `[ Cull → ]` handoff.
    pub fn on_import_finished(&mut self, completion: ImportCompletion, mode: ImportMode) {
        let refresh_move = completion.imported > 0 && mode == ImportMode::Move;
        if completion.imported > 0 {
            self.selected.clear();
        }
        self.last_completion = Some(completion);
        if refresh_move {
            if let Some(folder) = self.current_folder.clone() {
                self.request_folder(folder);
            }
        }
    }

    pub fn select_all_in_folder(&mut self) {
        for file in &self.files {
            if self.skip_duplicates && self.duplicate_matches.contains_key(file) {
                continue;
            }
            self.selected.insert(file.clone());
        }
    }

    pub fn deselect_folder(&mut self) {
        for file in &self.files {
            self.selected.remove(file);
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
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
                fingerprint,
            } => {
                if generation != self.listing_generation {
                    return;
                }
                if let Some(fp) = fingerprint {
                    if !self.duplicate_matches.contains_key(&path) {
                        self.pending_fp_lookups.push((path.clone(), fp));
                    }
                }
                if self.thumbs.contains_key(&path) {
                    return; // navigation revisit; keep the existing texture
                }
                let texture = image.map(|thumb| {
                    ctx.load_texture(
                        format!("lowlab-import-thumb:{}", path.display()),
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
        self.pending_fp_lookups.clear();
        self.listing_state = ListingState::Loading;
        if let Some(worker) = self.worker.as_ref() {
            worker.request_with_options(
                folder,
                self.listing_generation,
                ListingOptions::import_with(self.include_subfolders, self.raw_only),
            );
        } else {
            self.listing_state = ListingState::Failed("thumbnail worker unavailable".into());
        }
    }

    fn refresh_drives(&mut self) {
        let drives = mounts::drives();
        if drives == self.drives {
            return;
        }

        // Remove selections and stale source listings when a volume vanishes
        // or a different device takes over the same mount point.
        let removed_mounts: Vec<PathBuf> = self
            .drives
            .iter()
            .filter(|old| !drives.contains(old))
            .map(|drive| drive.mount_point.clone())
            .collect();
        for mount in removed_mounts {
            self.selected.retain(|path| !path.starts_with(&mount));
            self.thumbs.retain(|path, _| !path.starts_with(&mount));
            self.duplicate_matches.retain(|path, _| !path.starts_with(&mount));
            self.tree.forget_below(&mount);
            if self
                .current_folder
                .as_deref()
                .is_some_and(|path| path.starts_with(&mount))
            {
                self.listing_generation = self.listing_generation.wrapping_add(1);
                self.current_folder = None;
                self.files.clear();
                self.listing_state = ListingState::NoFolder;
            }
        }
        self.drives = drives;
    }

    fn settings(&self) -> Option<ImportSettings> {
        let selected_root = self.dest_root.as_ref()?;
        let dest_root = self.dest_folder.as_ref()?;
        if !dest_root.starts_with(selected_root) {
            return None;
        }
        let subfolder = match self.subfolder.trim() {
            "" => None,
            subfolder if import::is_safe_subfolder(subfolder) => Some(subfolder.to_string()),
            _ => return None,
        };
        Some(ImportSettings {
            library_root: selected_root.clone(),
            dest_root: dest_root.clone(),
            subfolder,
            mode: self.mode,
            skip_duplicates: self.skip_duplicates,
        })
    }

    fn build_start_request(&mut self) -> Option<ImportStartRequest> {
        let settings = self.settings()?;
        if self.selected.is_empty() {
            return None;
        }
        let mut files: Vec<PathBuf> = self.selected.iter().cloned().collect();
        files.sort();
        self.last_completion = None;
        Some(ImportStartRequest { files, settings })
    }

    fn select_destination_folder(&mut self, path: PathBuf) {
        self.dest_root = containing_root(&self.roots, &path);
        self.dest_folder = Some(path);
        self.subfolder.clear();
    }
}

fn containing_root(roots: &[PathBuf], folder: &Path) -> Option<PathBuf> {
    roots
        .iter()
        .filter(|root| folder.starts_with(root))
        .max_by_key(|root| root.components().count())
        .cloned()
}

/// Shell Left panel: tree of all mounted drives.
pub fn show_sources(ui: &mut egui::Ui, ws: &mut ImportWorkspace) {
    ui.add_space(4.0);
    ui.label(egui::RichText::new("Mounted Drives").strong());
    ui.separator();

    let mut navigated = None;
    let drives = ws.drives.clone();
    egui::ScrollArea::vertical()
        .id_salt("lowlab-import-source-tree")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for drive in &drives {
                if let Some(FolderTreeAction::Navigate(path)) = folder_tree::folder_node(
                    ui,
                    &mut ws.tree,
                    &drive.mount_point,
                    0,
                    TreeKind::Navigate,
                    egui::Id::new(("import-source", &drive.mount_point)),
                    TreeSelection {
                        folder: ws.current_folder.as_deref(),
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
}

/// Shell Center panel: source folder header + filter & selection controls +
/// responsive thumbnail grid.
pub fn show_grid(ui: &mut egui::Ui, ws: &mut ImportWorkspace) {
    if let Some(folder) = ws.current_folder.clone() {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let has_any_selected = !ws.selected.is_empty();
                if ui
                    .add_enabled(has_any_selected, egui::Button::new("Clear all").small())
                    .on_hover_text("Clear selected files across all folders")
                    .clicked()
                {
                    ws.clear_selection();
                }

                let folder_selected_count = ws
                    .files
                    .iter()
                    .filter(|file| ws.selected.contains(*file))
                    .count();
                if ui
                    .add_enabled(
                        folder_selected_count > 0,
                        egui::Button::new("Deselect folder").small(),
                    )
                    .on_hover_text("Deselect all files in the current folder")
                    .clicked()
                {
                    ws.deselect_folder();
                }

                let selectable_in_folder = ws
                    .files
                    .iter()
                    .filter(|file| !(ws.skip_duplicates && ws.duplicate_matches.contains_key(*file)))
                    .count();
                let selectable_selected_in_folder = ws
                    .files
                    .iter()
                    .filter(|file| {
                        ws.selected.contains(*file)
                            && !(ws.skip_duplicates && ws.duplicate_matches.contains_key(*file))
                    })
                    .count();
                let can_select_all =
                    selectable_in_folder > 0 && selectable_selected_in_folder < selectable_in_folder;
                let select_all_tip = if ws.skip_duplicates {
                    "Select every new (not already in Library) image in this view"
                } else if ws.include_subfolders {
                    "Select every visible image in this folder and its subfolders"
                } else {
                    "Select every visible image in this folder"
                };
                if ui
                    .add_enabled(can_select_all, egui::Button::new("Select all").small())
                    .on_hover_text(select_all_tip)
                    .clicked()
                {
                    ws.select_all_in_folder();
                }

                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(folder.display().to_string())
                                .small()
                                .strong(),
                        )
                        .truncate(),
                    )
                    .on_hover_text(folder.display().to_string());
                });
            });
        });
    }

    let mut include_subfolders = ws.include_subfolders;
    let mut raw_only = ws.raw_only;
    ui.horizontal(|ui| {
        ui.checkbox(&mut include_subfolders, "Include subfolders")
            .on_hover_text("Also show images inside subfolders of the selected folder");
        ui.add_space(8.0);
        ui.checkbox(&mut raw_only, "RAW files only")
            .on_hover_text("Only show camera RAW files and hide JPEG/PNG/TIFF files");
    });
    if include_subfolders != ws.include_subfolders {
        ws.set_include_subfolders(include_subfolders);
    }
    if raw_only != ws.raw_only {
        ws.set_raw_only(raw_only);
    }
    ui.separator();

    if ws.current_folder.is_none() {
        empty_hint(ui, "Pick a drive or folder on the left to browse photos.");
        return;
    }

    match &ws.listing_state {
        ListingState::NoFolder => {
            empty_hint(ui, "Pick a drive or folder on the left to browse photos.");
            return;
        }
        ListingState::Loading => {
            ui.horizontal(|ui| {
                ui.spinner();
                let scanning = if ws.include_subfolders {
                    "Scanning this folder and its subfolders…"
                } else {
                    "Scanning this folder…"
                };
                ui.label(scanning);
            });
            return;
        }
        ListingState::Failed(error) => {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
            return;
        }
        ListingState::Ready if ws.files.is_empty() => {
            let empty_text = match (ws.raw_only, ws.include_subfolders) {
                (true, true) => "No RAW files in this folder or its subfolders.",
                (true, false) => "No RAW files in this folder.",
                (false, true) => "No supported images in this folder or its subfolders.",
                (false, false) => "No supported images in this folder.",
            };
            ui.label(egui::RichText::new(empty_text).weak());
            return;
        }
        ListingState::Ready => {}
    }

    egui::ScrollArea::vertical()
        .id_salt("lowlab-import-grid")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let files = ws.files.clone();
            let mut toggled: Option<PathBuf> = None;
            let spacing = egui::vec2(8.0, 8.0);
            ui.spacing_mut().item_spacing = spacing;
            let layout = grid_layout(ui.available_width(), spacing.x);
            for row in files.chunks(layout.columns) {
                ui.horizontal(|ui| {
                    for file in row {
                        let selected = ws.selected.contains(file);
                        if grid_cell(ui, ws, file, selected, layout.cell_edge) {
                            toggled = Some(file.clone());
                        }
                    }
                });
            }
            if let Some(file) = toggled {
                if !ws.selected.remove(&file) {
                    ws.selected.insert(file);
                }
            }
        });
}

fn grid_cell(
    ui: &mut egui::Ui,
    ws: &ImportWorkspace,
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
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        let painter = ui.painter();

        let state = match ws.thumbs.get(file) {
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
            let text = if state == "failed" {
                "no preview"
            } else {
                "…"
            };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(12.0),
                ui.visuals().weak_text_color(),
            );
        }
        let duplicate_existing = ws.duplicate_matches.get(file);
        if duplicate_existing.is_some() && ws.skip_duplicates {
            painter.rect_filled(
                rect,
                2.0,
                egui::Color32::from_rgba_unmultiplied(18, 20, 24, 96),
            );
        }
        if let Some(existing) = duplicate_existing {
            let badge_rect = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 4.0, rect.top() + 4.0),
                egui::vec2(64.0, 16.0),
            );
            painter.rect_filled(
                badge_rect,
                3.0,
                egui::Color32::from_rgba_unmultiplied(180, 128, 36, 228),
            );
            painter.text(
                badge_rect.center(),
                egui::Align2::CENTER_CENTER,
                "In Library",
                egui::FontId::proportional(10.0),
                egui::Color32::from_rgb(20, 16, 8),
            );
            let _ = response.clone().on_hover_text(format!(
                "Already in Library:\n{}",
                existing.display()
            ));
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

/// Shell Right panel: Move/Copy mode, destination folder tree, optional new
/// subfolder, and resolved target path. Returns `true` if the user clicked
/// `"Go to Library"` when no roots are configured.
pub fn show_destination(ui: &mut egui::Ui, ws: &mut ImportWorkspace) -> bool {
    let mut go_to_library = false;
    ui.add_space(4.0);
    ui.label(egui::RichText::new("Destination & Mode").strong());
    ui.separator();

    egui::ScrollArea::vertical()
        .id_salt("lowlab-import-destination-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.label(egui::RichText::new("Import mode").small().strong());
            ui.radio_value(&mut ws.mode, ImportMode::Move, "Move files");
            ui.radio_value(&mut ws.mode, ImportMode::Copy, "Copy files");
            ui.add_space(4.0);
            ui.checkbox(&mut ws.skip_duplicates, "Skip already imported")
                .on_hover_text(
                    "Detect identical photos already indexed in your Library across any folder and skip importing duplicates",
                );
            ui.add_space(4.0);

            if ws.roots.is_empty() {
                ui.separator();
                ui.label(egui::RichText::new("Import to").small().strong());
                ui.label(
                    egui::RichText::new(
                        "No root folders configured.\nAdd one in the Library sidebar first.",
                    )
                    .weak(),
                );
                ui.add_space(8.0);
                if ui.button("Go to Library").clicked() {
                    go_to_library = true;
                }
                return;
            }

            ui.add_space(8.0);
            ui.label(egui::RichText::new("Destination folder").small().strong());
            egui::ScrollArea::vertical()
                .id_salt("lowlab-import-dest-tree")
                .max_height(360.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let mut selected = None;
                    for root in ws.roots.clone() {
                        if let Some(FolderTreeAction::SelectDestination(path)) =
                            folder_tree::folder_node(
                                ui,
                                &mut ws.destination_tree,
                                &root,
                                0,
                                TreeKind::Destination,
                                egui::Id::new(("import-destination", &root)),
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
                        ws.select_destination_folder(path);
                    }
                });

            ui.add_space(8.0);
            ui.label(egui::RichText::new("New subfolder").small().strong());
            ui.add(
                egui::TextEdit::singleline(&mut ws.subfolder)
                    .hint_text("optional")
                    .margin(egui::Margin::symmetric(12, 6))
                    .desired_width((ui.available_width() - 24.0).max(0.0)),
            );
            if !ws.subfolder.trim().is_empty() && !import::is_safe_subfolder(ws.subfolder.trim()) {
                ui.colored_label(
                    egui::Color32::LIGHT_RED,
                    "Use one folder name without /, \\, . or ..",
                );
            }

            if let Some(settings) = ws.settings() {
                ui.add_space(8.0);
                ui.separator();
                if let Ok(target) = settings.destination_folder() {
                    ui.label(
                        egui::RichText::new(target.display().to_string())
                            .small()
                            .weak(),
                    );
                }
            }
        });
    go_to_library
}

/// Full-width bottom action bar directly above the shell footer:
/// - While importing: live progress bar (blocking concurrent imports).
/// - After completion: summary on left + highlighted bottom-right `[ Cull → ]`.
/// - Idle: selection summary on left + `[ Import ]` on right.
pub fn show_footer(
    ui: &mut egui::Ui,
    ws: &mut ImportWorkspace,
    running: Option<HeaderJobProgress<'_>>,
) -> ImportAction {
    let mut action = ImportAction::default();
    ui.horizontal_centered(|ui| {
        if let Some(job) = running {
            let fraction = (job.done as f32 / job.total.max(1) as f32).clamp(0.0, 1.0);
            let label = if job.current_file.is_empty() {
                format!("Importing {}/{}…", job.done, job.total)
            } else {
                format!("Importing {}/{} — {}", job.done, job.total, job.current_file)
            };
            ui.add(
                egui::ProgressBar::new(fraction)
                    .desired_width((ui.available_width() - 12.0).max(120.0))
                    .text(label),
            );
            return;
        }

        if let Some(completion) = ws.last_completion.as_ref().filter(|_| ws.selected.is_empty()) {
            let text = egui::RichText::new(&completion.summary);
            if completion.imported > 0 {
                ui.label(text.strong());
            } else {
                ui.label(text.weak());
            }
        } else {
            let total = ws.files.len();
            let in_folder = ws
                .files
                .iter()
                .filter(|file| ws.selected.contains(*file))
                .count();
            let selected_total = ws.selected.len();
            let dups_in_folder = ws
                .files
                .iter()
                .filter(|file| ws.duplicate_matches.contains_key(*file))
                .count();
            let mut status = if ws.current_folder.is_none() {
                format!("{selected_total} selected")
            } else if selected_total > in_folder {
                format!("{in_folder} of {total} in folder · {selected_total} total selected")
            } else {
                format!("{in_folder} of {total} selected")
            };
            if dups_in_folder > 0 {
                status.push_str(&format!(" · {dups_in_folder} already in Library"));
            }
            ui.label(egui::RichText::new(status).weak());
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let show_cull_handoff = ws
                .last_completion
                .as_ref()
                .is_some_and(|completion| completion.imported > 0);
            if show_cull_handoff
                && icons::handoff_button(
                    ui,
                    "Cull",
                    true,
                    "Switch Working Set to Recently Imported and open Cull",
                )
            {
                action.handoff_to_cull = true;
            }

            let import_enabled = ws.settings().is_some() && !ws.selected.is_empty();
            let import_tooltip = if ws.roots.is_empty() {
                "Add a Library root folder first"
            } else if ws.selected.is_empty() {
                "Select one or more photos to import"
            } else if ws.settings().is_none() {
                "Choose a valid destination folder and subfolder name"
            } else {
                "Start importing selected photos"
            };
            if ui
                .add_enabled(import_enabled, egui::Button::new("Import"))
                .on_hover_text(import_tooltip)
                .on_disabled_hover_text(import_tooltip)
                .clicked()
            {
                action.start_import = ws.build_start_request();
            }
        });
    });
    action
}

/// Modal dialog shown when an import completes: reports how many images were
/// imported and offers `[ Keep importing ]` or `[ Go to Culling ]`.
pub fn show_completion_dialog(
    ctx: &egui::Context,
    completion: &ImportCompletion,
) -> Option<ImportCompletionDialogAction> {
    let mut action = None;
    let modal = egui::Modal::new(egui::Id::new("lowlab-import-complete")).show(ctx, |ui| {
        ui.set_min_width(400.0);
        let heading = if completion.imported > 0 {
            "Import complete"
        } else {
            "Import finished"
        };
        ui.heading(heading);
        ui.add_space(8.0);

        let noun = if completion.imported == 1 {
            "image"
        } else {
            "images"
        };
        ui.label(egui::RichText::new(format!("Imported {} {noun}", completion.imported)).size(15.0));

        if let Some(destination) = completion.destination.as_ref() {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!("Destination: {}", destination.display()))
                    .small()
                    .weak(),
            );
        }

        let mut details = Vec::new();
        if completion.skipped > 0 {
            details.push(format!("{} skipped", completion.skipped));
        }
        if completion.failed > 0 {
            details.push(format!("{} failed", completion.failed));
        }
        if !details.is_empty() {
            ui.add_space(4.0);
            let detail_text = details.join(" · ");
            if completion.failed > 0 {
                ui.colored_label(egui::Color32::LIGHT_RED, detail_text);
            } else {
                ui.label(egui::RichText::new(detail_text).small().weak());
            }
        } else if completion.imported == 0
            && completion.destination.is_none()
            && !completion.summary.is_empty()
        {
            ui.add_space(4.0);
            ui.colored_label(egui::Color32::LIGHT_RED, &completion.summary);
        }

        ui.add_space(14.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let can_cull = completion.imported > 0;
            let cull_tooltip = if can_cull {
                "Switch Working Set to Recently Imported and open Cull"
            } else {
                "No images were imported"
            };
            let cull_button = egui::Button::new(egui::RichText::new("Go to Culling").strong())
                .fill(if can_cull {
                    ui.visuals().selection.bg_fill
                } else {
                    ui.visuals().widgets.noninteractive.bg_fill
                });
            if ui
                .add_enabled(can_cull, cull_button)
                .on_hover_text(cull_tooltip)
                .on_disabled_hover_text(cull_tooltip)
                .clicked()
            {
                action = Some(ImportCompletionDialogAction::GoToCulling);
                ui.close();
            }
            let library_tooltip = if can_cull {
                "Open Library on Recently Imported"
            } else {
                "No images were imported"
            };
            if ui
                .add_enabled(can_cull, egui::Button::new("Go to Library"))
                .on_hover_text(library_tooltip)
                .on_disabled_hover_text(library_tooltip)
                .clicked()
            {
                action = Some(ImportCompletionDialogAction::GoToLibrary);
                ui.close();
            }
            if ui
                .button("Keep importing")
                .on_hover_text("Dismiss and continue importing photos")
                .clicked()
            {
                action = Some(ImportCompletionDialogAction::KeepImporting);
                ui.close();
            }
        });
    });

    if action.is_none() && modal.should_close() {
        action = Some(ImportCompletionDialogAction::Dismiss);
    }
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

    fn test_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        ctx
    }

    #[test]
    fn destination_folder_uses_the_most_specific_configured_root() {
        let roots = vec![PathBuf::from("/photos"), PathBuf::from("/photos/edited")];
        assert_eq!(
            containing_root(&roots, Path::new("/photos/edited/2026")),
            Some(PathBuf::from("/photos/edited"))
        );
        assert_eq!(
            containing_root(&roots, Path::new("/photos/originals")),
            Some(PathBuf::from("/photos"))
        );
        assert_eq!(containing_root(&roots, Path::new("/outside")), None);
    }

    #[test]
    fn responsive_grid_cells_fit_rows_without_shrinking_below_minimum() {
        let spacing = 8.0;
        for width in [150.0, 160.0, 220.0, 300.0, 308.0, 600.0, 1200.0] {
            let layout = grid_layout(width, spacing);
            let row_width = layout.columns as f32 * layout.cell_edge
                + layout.columns.saturating_sub(1) as f32 * spacing;
            assert!(layout.columns >= 1);
            assert!(layout.cell_edge >= MIN_CELL_EDGE.min(width));
            assert!(layout.cell_edge <= MAX_CELL_EDGE);
            assert!(row_width <= width + 0.01);
        }
    }

    #[test]
    fn select_all_and_deselect_folder_operate_on_current_folder() {
        let mut ws = ImportWorkspace::open(
            &[PathBuf::from("/photos")],
            ImportMode::Copy,
            false,
            false,
            true,
            None,
            test_ctx(),
        );
        let a = PathBuf::from("/card/a.nef");
        let b = PathBuf::from("/card/b.nef");
        let other = PathBuf::from("/other/c.nef");
        ws.files = vec![a.clone(), b.clone()];
        ws.selected.insert(other.clone());

        ws.select_all_in_folder();
        assert!(ws.selected.contains(&a));
        assert!(ws.selected.contains(&b));
        assert!(ws.selected.contains(&other));

        ws.deselect_folder();
        assert!(!ws.selected.contains(&a));
        assert!(!ws.selected.contains(&b));
        assert!(ws.selected.contains(&other));

        ws.clear_selection();
        assert!(ws.selected.is_empty());
    }

    #[test]
    fn raw_only_toggle_prunes_non_raw_selections_and_preserves_raws() {
        let mut ws = ImportWorkspace::open(
            &[PathBuf::from("/photos")],
            ImportMode::Copy,
            false,
            false,
            true,
            None,
            test_ctx(),
        );
        assert!(!ws.include_subfolders());
        assert!(!ws.raw_only());

        let raw = PathBuf::from("/card/frame.NEF");
        let jpeg = PathBuf::from("/card/frame.JPG");
        ws.selected.insert(raw.clone());
        ws.selected.insert(jpeg.clone());

        ws.set_raw_only(true);
        assert!(ws.raw_only());
        assert!(ws.selected.contains(&raw));
        assert!(!ws.selected.contains(&jpeg));

        ws.set_include_subfolders(true);
        assert!(ws.include_subfolders());
    }

    #[test]
    fn import_completion_records_summary_and_clears_selection_when_imported() {
        let mut ws = ImportWorkspace::open(
            &[PathBuf::from("/photos")],
            ImportMode::Copy,
            false,
            false,
            true,
            None,
            test_ctx(),
        );
        ws.selected.insert(PathBuf::from("/card/a.nef"));

        let completion = ImportCompletion {
            imported: 1,
            skipped: 0,
            failed: 0,
            destination: Some(PathBuf::from("/photos")),
            summary: "Imported 1 file to /photos".to_string(),
            imported_paths: vec![PathBuf::from("/photos/a.nef")],
        };
        ws.on_import_finished(completion.clone(), ImportMode::Copy);
        assert!(ws.selected.is_empty());
        assert_eq!(ws.last_completion, Some(completion));

        // Zero imported keeps selection intact so user can inspect or retry.
        ws.selected.insert(PathBuf::from("/card/b.nef"));
        let skipped = ImportCompletion {
            imported: 0,
            skipped: 1,
            failed: 0,
            destination: Some(PathBuf::from("/photos")),
            summary: "Imported 0 files to /photos — 1 skipped".to_string(),
            imported_paths: Vec::new(),
        };
        ws.on_import_finished(skipped.clone(), ImportMode::Copy);
        assert!(ws.selected.contains(&PathBuf::from("/card/b.nef")));
        assert_eq!(ws.last_completion, Some(skipped));
    }

    #[test]
    fn completion_dialog_renders_and_dismisses_on_escape() {
        let ctx = test_ctx();
        let completion = ImportCompletion {
            imported: 3,
            skipped: 1,
            failed: 0,
            destination: Some(PathBuf::from("/photos/shoot")),
            summary: "Imported 3 files to /photos/shoot — 1 skipped".to_string(),
            imported_paths: vec![],
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            ..Default::default()
        };
        let mut action = None;
        let mut output = ctx.run_ui(input, |ui| {
            action = show_completion_dialog(ui.ctx(), &completion);
        });
        output.textures_delta.clear();
        assert_eq!(action, None);

        let esc_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut output = ctx.run_ui(esc_input, |ui| {
            action = show_completion_dialog(ui.ctx(), &completion);
        });
        output.textures_delta.clear();
        assert_eq!(action, Some(ImportCompletionDialogAction::Dismiss));
    }

    #[test]
    fn completion_dialog_offers_go_to_library_and_disables_when_nothing_imported() {
        let ctx = test_ctx();
        let zero_completion = ImportCompletion {
            imported: 0,
            skipped: 2,
            failed: 0,
            destination: Some(PathBuf::from("/photos/2026")),
            summary: "2 skipped".to_string(),
            imported_paths: Vec::new(),
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            ..Default::default()
        };
        let mut action = None;
        let mut output = ctx.run_ui(input, |ui| {
            action = show_completion_dialog(ui.ctx(), &zero_completion);
        });
        output.textures_delta.clear();
        assert_eq!(action, None);
    }

    #[test]
    fn footer_blocks_concurrent_import_while_running() {
        let ctx = test_ctx();
        let mut ws = ImportWorkspace::open(
            &[PathBuf::from("/photos")],
            ImportMode::Copy,
            false,
            false,
            true,
            None,
            ctx.clone(),
        );
        ws.selected.insert(PathBuf::from("/card/a.nef"));
        let progress = HeaderJobProgress {
            done: 1,
            total: 4,
            current_file: "a.nef",
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 200.0),
            )),
            ..Default::default()
        };
        let mut action = ImportAction::default();
        let mut output = ctx.run_ui(input, |ui| {
            egui::Panel::bottom("import-footer-test")
                .exact_size(FOOTER_HEIGHT)
                .show(ui, |ui| {
                    action = show_footer(ui, &mut ws, Some(progress));
                });
        });
        output.textures_delta.clear();
        assert!(action.start_import.is_none());
        assert!(!action.handoff_to_cull);
    }
}
