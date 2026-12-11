//! The Import dialog: a near-fullscreen modal (90% of the window) for
//! copying or moving images into the Library.
//!
//! Layout per spec: "Import" title on top; left 25% a tree of all mounted
//! drives (navigable like the Folders panel); center 50% a thumbnail grid
//! of the current folder's image files where clicks toggle the selection;
//! right 25% the destination (root folder, optional subfolder, copy vs
//! move); footer with Cancel and Import. Import runs on a background
//! thread (`crate::core::import`) while a progress bar shows.
//!
//! Pure presentation + dialog-local state. Thumbnails come from
//! `crate::core::thumb_worker` (one worker per dialog session), textures
//! are cached per session and released when the dialog closes
//! (AGENTS.md memory rules).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::core::fs_watch::MountWatcher;
use crate::core::import::{plan_import, run_import, ImportHandle, ImportMode, ImportSettings};
use crate::core::thumb_worker::{ThumbResponse, ThumbWorker};
use crate::ui::folder_tree::{self, FolderTreeAction, TreeKind, TreeSelection, TreeState};
use crate::ui::mounts;

/// Fraction of the window the dialog spans (spec: 5% margin).
const DIALOG_FRACTION: f32 = 0.9;
const TITLE_HEIGHT: f32 = 36.0;
const FOOTER_HEIGHT: f32 = 48.0;
const MOUNT_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// Thumbnail cells adapt to the center width but remain readable.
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

/// Completed import result returned once when the import finishes.
pub struct ImportCompletion {
    pub summary: String,
    pub imported_paths: Vec<PathBuf>,
}

/// Modal-local import progress.
struct RunningImport {
    done: usize,
    total: usize,
    file: String,
    handle: ImportHandle,
}

#[derive(Default)]
enum ListingState {
    #[default]
    NoFolder,
    Loading,
    Ready,
    Failed(String),
}

/// All state of one import-dialog session; created on open, dropped on
/// close (textures, thumbnail worker, and import handle go with it).
pub struct ImportDialogState {
    /// Drives parsed at open (spec: internal, external, USB).
    drives: Vec<mounts::Drive>,
    /// Drive tree expansion state.
    tree: TreeState,
    /// Folder listed in the grid; `None` until one is picked.
    current_folder: Option<PathBuf>,
    listing_generation: u64,
    listing_state: ListingState,
    /// Listing of `current_folder` (worker-provided; empty until it
    /// answers).
    files: Vec<PathBuf>,
    /// Selected files, across visited folders.
    selected: HashSet<PathBuf>,
    /// Session thumbnail cache: path -> texture (`None` = no preview
    /// possible). ponytail: no on-disk cache — regenerate per dialog.
    thumbs: HashMap<PathBuf, Option<egui::TextureHandle>>,
    /// Destination: configured Library roots (snapshot at open), the
    /// chosen root and destination folder, new-child name, and mode.
    roots: Vec<PathBuf>,
    dest_root: Option<PathBuf>,
    dest_folder: Option<PathBuf>,
    destination_tree: TreeState,
    subfolder: String,
    mode: ImportMode,
    worker: Option<ThumbWorker>,
    running: Option<RunningImport>,
    mount_watcher: Option<MountWatcher>,
    next_mount_scan: Instant,
}

impl ImportDialogState {
    pub fn open(roots: &[PathBuf], mode: ImportMode, ctx: egui::Context) -> Self {
        let worker = match ThumbWorker::spawn() {
            Ok(worker) => Some(worker),
            Err(error) => {
                // The dialog still works: files list, selection, import.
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
            selected: HashSet::new(),
            thumbs: HashMap::new(),
            dest_root,
            dest_folder,
            destination_tree,
            roots: roots.to_vec(),
            subfolder: String::new(),
            mode,
            worker,
            running: None,
            mount_watcher,
            next_mount_scan: Instant::now() + MOUNT_REFRESH_INTERVAL,
        }
    }

    /// Drains the thumbnail and import workers (called from the shell's
    /// logic phase, once per frame, never blocking). Returns a completion
    /// summary plus successfully imported destination paths when done.
    pub fn poll(&mut self, ctx: &egui::Context) -> Option<ImportCompletion> {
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

        if let Some(running) = self.running.as_mut() {
            let mut finished = None;
            for update in running.handle.drain_updates() {
                match update {
                    crate::core::import::ImportUpdate::Progress { done, total, file } => {
                        running.done = done;
                        running.total = total;
                        running.file = file;
                    }
                    crate::core::import::ImportUpdate::Finished {
                        imported,
                        skipped,
                        failed,
                        destination,
                        imported_paths,
                    } => {
                        finished = Some(ImportCompletion {
                            summary: summarize(imported, skipped, failed, destination),
                            imported_paths,
                        });
                    }
                }
            }
            if let Some(completion) = finished {
                return Some(completion);
            }
            // Exited thread without a Finished update in the channel: it
            // died unexpectedly. Give up instead of spinning forever.
            if running.handle.is_finished() {
                return Some(ImportCompletion {
                    summary: "import stopped unexpectedly".to_string(),
                    imported_paths: Vec::new(),
                });
            }
            ctx.request_repaint();
        }
        None
    }

    fn apply_thumb_response(&mut self, ctx: &egui::Context, response: ThumbResponse) {
        match response {
            // The listing matches the folder the grid shows; trailing
            // listings for other folders are dropped (worker sends them in
            // request order, the guard is a formality).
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
                ..
            } => {
                if generation != self.listing_generation {
                    return;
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
            ThumbResponse::Complete { .. } => {}
            ThumbResponse::Metadata { .. } => {}
        }
    }

    /// Switches the grid to `folder`: clears the listing and asks the
    /// worker (which rescans) — cached thumbnails redisplay instantly.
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
            subfolder if crate::core::import::is_safe_subfolder(subfolder) => {
                Some(subfolder.to_string())
            }
            _ => return None,
        };
        Some(ImportSettings {
            library_root: selected_root.clone(),
            dest_root: dest_root.clone(),
            subfolder,
            mode: self.mode,
        })
    }

    pub fn mode(&self) -> ImportMode {
        self.mode
    }

    /// Starts the import; the dialog stays open showing progress.
    fn import_now(&mut self) {
        if self.running.is_some() {
            return;
        }
        let Some(settings) = self.settings() else {
            return;
        };
        if self.selected.is_empty() {
            return;
        }
        let selected: Vec<PathBuf> = self.selected.iter().cloned().collect();
        let plan = plan_import(&selected, &settings);
        let total = plan.jobs.len();
        match run_import(plan, settings) {
            Ok(handle) => {
                self.running = Some(RunningImport {
                    done: 0,
                    total,
                    file: String::new(),
                    handle,
                });
            }
            Err(error) => {
                eprintln!("[lowlab] could not start the import thread: {error}");
            }
        }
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

fn summarize(
    imported: usize,
    skipped: usize,
    failed: usize,
    destination: Option<PathBuf>,
) -> String {
    let mut text = format!("imported {imported} files");
    if let Some(destination) = destination.as_ref() {
        text.push_str(&format!(" to {}", destination.display()));
    }
    for (what, count) in [("skipped", skipped), ("failed", failed)] {
        if count > 0 {
            text.push_str(&format!(" — {count} {what}"));
        }
    }
    text
}

/// Renders the dialog. Returns true when the user dismissed it (Cancel,
/// Esc, or a backdrop click) — the shell must then drop the state.
/// Dismissals are ignored while an import is running (it is bounded and
/// finishes in seconds).
pub fn show(ctx: &egui::Context, dialog: &mut ImportDialogState) -> bool {
    let dialog_size = ctx.viewport_rect().size() * DIALOG_FRACTION;
    let frame = egui::Frame::popup(&ctx.style_of(ctx.theme()));
    let frame_margin = frame.total_margin().sum();
    let content_size = egui::vec2(
        (dialog_size.x - frame_margin.x).max(0.0),
        (dialog_size.y - frame_margin.y).max(0.0),
    );

    let id = egui::Id::new("lowlab-import");
    let modal = egui::Modal::new(id)
        .frame(frame)
        .area(egui::Modal::default_area(id).default_size(dialog_size))
        .show(ctx, |ui| {
            // `Area::default_size` is allowed to grow with overflowing
            // contents, so pin its framed content to the intended 90%
            // viewport size. The center grid can then wrap instead of
            // widening the modal.
            ui.set_max_size(content_size);
            ui.set_min_size(content_size);
            let side_width = ui.available_width() * 0.25;

            egui::Panel::top("lowlab-import-title")
                .exact_size(TITLE_HEIGHT)
                .resizable(false)
                .show(ui, |ui| {
                    ui.heading("Import");
                });

            egui::Panel::bottom("lowlab-import-footer")
                .exact_size(FOOTER_HEIGHT)
                .resizable(false)
                .show(ui, |ui| footer(ui, dialog));

            egui::Panel::left("lowlab-import-sources")
                .exact_size(side_width)
                .resizable(false)
                .show(ui, |ui| sources(ui, dialog));

            egui::Panel::right("lowlab-import-destination")
                .exact_size(side_width)
                .resizable(false)
                .show(ui, |ui| destination(ui, dialog));

            egui::CentralPanel::default().show(ui, |ui| file_grid(ui, dialog));
        });

    modal.should_close() && dialog.running.is_none()
}

/// The drive tree: each mounted drive is a root, navigated like the
/// Folders panel.
fn sources(ui: &mut egui::Ui, dialog: &mut ImportDialogState) {
    let mut navigated = None;
    let drives = dialog.drives.clone();
    egui::ScrollArea::vertical()
        .id_salt("lowlab-import-source-tree")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for drive in &drives {
                if let Some(FolderTreeAction::Navigate(path)) = folder_tree::folder_node(
                    ui,
                    &mut dialog.tree,
                    &drive.mount_point,
                    0,
                    TreeKind::Navigate,
                    egui::Id::new(("import-source", &drive.mount_point)),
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

/// The thumbnail grid with its selected source-folder header.
fn file_grid(ui: &mut egui::Ui, dialog: &mut ImportDialogState) {
    let Some(folder) = dialog.current_folder.clone() else {
        empty_hint(ui, "pick a folder on the left");
        return;
    };

    ui.label(
        egui::RichText::new(folder.display().to_string())
            .small()
            .strong(),
    );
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
        .id_salt("lowlab-import-grid")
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

/// One responsive grid cell: the thumbnail and label are constrained to
/// `cell_edge`; the image square is clickable, and the text is below it.
fn grid_cell(
    ui: &mut egui::Ui,
    dialog: &ImportDialogState,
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
                // Fit the thumbnail into the responsive cell, preserving aspect ratio.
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

/// The destination panel: Move/Copy, Library root, existing child folders,
/// and an optional new child folder.
fn destination(ui: &mut egui::Ui, dialog: &mut ImportDialogState) {
    egui::ScrollArea::vertical()
        .id_salt("lowlab-import-destination-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.label(egui::RichText::new("Import mode").small().strong());
            ui.radio_value(&mut dialog.mode, ImportMode::Move, "Move files");
            ui.radio_value(&mut dialog.mode, ImportMode::Copy, "Copy files");
            ui.add_space(4.0);

            if dialog.roots.is_empty() {
                ui.separator();
                ui.label(egui::RichText::new("Import to").small().strong());
                ui.label(
                    egui::RichText::new(
                        "No root folders configured.\nAdd one in the Library sidebar first.",
                    )
                    .weak(),
                );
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
                    for root in dialog.roots.clone() {
                        if let Some(FolderTreeAction::SelectDestination(path)) =
                            folder_tree::folder_node(
                                ui,
                                &mut dialog.destination_tree,
                                &root,
                                0,
                                TreeKind::Destination,
                                egui::Id::new(("import-destination", &root)),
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
                        dialog.select_destination_folder(path);
                    }
                });

            ui.add_space(8.0);
            ui.label(egui::RichText::new("New subfolder").small().strong());
            ui.add(
                egui::TextEdit::singleline(&mut dialog.subfolder)
                    .hint_text("optional")
                    .margin(egui::Margin::symmetric(16, 8))
                    .desired_width((ui.available_width() - 32.0).max(0.0)),
            );
            if !dialog.subfolder.trim().is_empty()
                && !crate::core::import::is_safe_subfolder(dialog.subfolder.trim())
            {
                ui.colored_label(
                    egui::Color32::LIGHT_RED,
                    "Use one folder name without /, \\, . or ..",
                );
            }

            // Where the files will land with the current settings.
            if let Some(settings) = dialog.settings() {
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
}

/// Footer: selection count/progress on the left, Cancel + Import on the
/// right. During an import the buttons yield to the progress bar.
fn footer(ui: &mut egui::Ui, dialog: &mut ImportDialogState) {
    ui.horizontal(|ui| {
        if let Some(running) = dialog.running.as_ref() {
            let fraction = running.done as f32 / running.total.max(1) as f32;
            ui.add(
                egui::ProgressBar::new(fraction)
                    .desired_width(ui.available_width() - 180.0)
                    .text(format!(
                        "importing {}/{} — {}",
                        running.done, running.total, running.file
                    )),
            );
            return;
        }

        let total = dialog.files.len();
        let n = dialog.selected.len();
        ui.label(egui::RichText::new(format!("{n} of {total} selected")).weak());

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let import_enabled = dialog.settings().is_some() && !dialog.selected.is_empty();
            if ui
                .add_enabled(import_enabled, egui::Button::new("Import"))
                .clicked()
            {
                dialog.import_now();
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });
    });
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
            assert!(row_width <= width + 0.01, "row {layout:?} exceeds {width}");
            assert!(
                (MIN_CELL_EDGE..=MAX_CELL_EDGE).contains(&layout.cell_edge),
                "cell is too small or too large at {width}: {layout:?}"
            );
        }
    }

    #[test]
    fn responsive_grid_adds_columns_and_grows_cells_with_available_width() {
        let narrow = grid_layout(300.0, 8.0);
        let medium = grid_layout(600.0, 8.0);
        let wide = grid_layout(1200.0, 8.0);

        assert_eq!(narrow.columns, 1);
        assert_eq!(medium.columns, 3);
        assert!(medium.cell_edge > MIN_CELL_EDGE);
        assert!(wide.columns > medium.columns);
        assert!((MIN_CELL_EDGE..=MAX_CELL_EDGE).contains(&wide.cell_edge));
    }

    #[test]
    fn extremely_narrow_center_keeps_cells_inside_viewport() {
        let layout = grid_layout(120.0, 8.0);
        assert_eq!(layout.columns, 1);
        assert_eq!(layout.cell_edge, 120.0);
    }
}
