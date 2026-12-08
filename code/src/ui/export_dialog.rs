//! The Export dialog: a near-fullscreen modal (90% of the window) for choosing
//! images across Library folders and exporting full-resolution sRGB JPEGs.
//!
//! Layout mirrors `import_dialog.rs`:
//! - Top: "Export" heading
//! - Left (25%): Library folders tree (pre-opened to active folder)
//! - Center (50%): responsive thumbnail grid with multi-folder selection and
//!   Select all / Deselect folder / Clear all actions
//! - Right (25%): JPEG quality slider, collision policy, path input, mounted-
//!   drives destination folder tree, and optional new subfolder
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
    ExportCollisionPolicy, ExportSettings, MAX_JPEG_QUALITY, MIN_JPEG_QUALITY,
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
    subfolder: String,
    jpeg_quality: u8,
    collision: ExportCollisionPolicy,
    mount_watcher: Option<MountWatcher>,
    next_mount_scan: Instant,
}

impl ExportDialogState {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        roots: &[PathBuf],
        initial_folder: Option<PathBuf>,
        initial_selected: Option<PathBuf>,
        initial_dest: Option<PathBuf>,
        jpeg_quality: u8,
        collision: ExportCollisionPolicy,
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

        let dest_folder = initial_dest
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
            subfolder: String::new(),
            jpeg_quality: jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
            collision,
            mount_watcher,
            next_mount_scan: Instant::now() + MOUNT_REFRESH_INTERVAL,
        };
        if let Some(folder) = start_folder {
            state.request_folder(folder);
        }
        state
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
                    && self.current_folder.as_deref() == Some(folder.as_path())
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

    fn settings(&self) -> Option<ExportSettings> {
        let dest_folder = self.dest_folder.as_ref().filter(|path| path.is_dir())?;
        let subfolder = match self.subfolder.trim() {
            "" => None,
            sub if is_safe_subfolder(sub) => Some(sub.to_string()),
            _ => return None,
        };
        Some(ExportSettings {
            dest_folder: dest_folder.clone(),
            subfolder,
            jpeg_quality: self.jpeg_quality.clamp(MIN_JPEG_QUALITY, MAX_JPEG_QUALITY),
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
pub fn show(ctx: &egui::Context, dialog: &mut ExportDialogState) -> ExportDialogAction {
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
            let side_width = ui.available_width() * 0.25;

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
                .show(ui, |ui| settings_panel(ui, dialog));

            egui::CentralPanel::default().show(ui, |ui| file_grid(ui, dialog));
        });

    if matches!(action, ExportDialogAction::StartExport(_)) {
        return action;
    }
    if modal.should_close() {
        return ExportDialogAction::Cancel;
    }
    ExportDialogAction::None
}

fn sources(ui: &mut egui::Ui, dialog: &mut ExportDialogState) {
    ui.label(egui::RichText::new("Library folders").small().strong());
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

fn settings_panel(ui: &mut egui::Ui, dialog: &mut ExportDialogState) {
    egui::ScrollArea::vertical()
        .id_salt("lowlab-export-settings-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.label(egui::RichText::new("Output format").small().strong());
            ui.label(egui::RichText::new("JPEG (full resolution, sRGB)").weak());
            ui.add_space(6.0);

            ui.label(egui::RichText::new("JPEG quality").small().strong());
            ui.add(
                egui::Slider::new(&mut dialog.jpeg_quality, MIN_JPEG_QUALITY..=MAX_JPEG_QUALITY)
                    .clamping(egui::SliderClamping::Always),
            );
            ui.add_space(6.0);

            ui.label(egui::RichText::new("If file exists").small().strong());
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
            ui.add_space(4.0);

            ui.label(egui::RichText::new("Destination folder").small().strong());
            let path_response = ui.add(
                egui::TextEdit::singleline(&mut dialog.dest_input)
                    .hint_text("/path/to/export")
                    .margin(egui::Margin::symmetric(10, 6))
                    .desired_width((ui.available_width() - 20.0).max(0.0)),
            );
            if path_response.changed() {
                dialog.sync_destination_from_input();
            }
            if !dialog.dest_input.trim().is_empty() && dialog.dest_folder.is_none() {
                ui.colored_label(egui::Color32::LIGHT_RED, "Enter an existing folder path");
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

            ui.add_space(8.0);
            ui.label(egui::RichText::new("New subfolder").small().strong());
            ui.add(
                egui::TextEdit::singleline(&mut dialog.subfolder)
                    .hint_text("optional")
                    .margin(egui::Margin::symmetric(10, 6))
                    .desired_width((ui.available_width() - 20.0).max(0.0)),
            );
            if !dialog.subfolder.trim().is_empty() && !is_safe_subfolder(dialog.subfolder.trim()) {
                ui.colored_label(
                    egui::Color32::LIGHT_RED,
                    "Use one folder name without /, \\, . or ..",
                );
            }

            if let Some(settings) = dialog.settings() {
                if let Ok(target) = settings.destination_folder() {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.label(
                        egui::RichText::new(target.display().to_string())
                            .small()
                            .weak(),
                    );
                }
            }
        });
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
}
