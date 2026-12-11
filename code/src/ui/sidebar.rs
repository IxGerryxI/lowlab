//! The left sidebar: Library navigation with "Folders" and "Collections"
//! expansion panels, plus the pinned "Import" and "Export" buttons.
//!
//! Pure presentation plus local navigation state. Clicks return a
//! `SidebarAction` for the shell to dispatch — no image or worker access
//! here (AGENTS.md: UI emits commands).
//!
//! Root folders are added through a modal path-entry dialog (validation:
//! `is_dir`, deduped) and watched live through `RootWatcher` (see
//! `crate::core::fs_watch`). Folder rows: left-click on the name or the
//! painted chevron expands/collapses; a right-click context menu offers
//! "Show in explorer" everywhere and "Remove" on roots. Tree rendering
//! itself lives in `crate::ui::folder_tree`.
//!
//! Root folders live in memory this phase; persistence arrives with the
//! Phase 4 files/config story.

use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::fs_watch::RootWatcher;
use crate::ui::folder_tree::{self, FolderTreeAction, TreeKind, TreeSelection, TreeState};
use crate::ui::icons;

/// Height of the bottom strip holding the stacked Import and Export buttons.
const ACTION_STRIP_HEIGHT: f32 = 76.0;

/// Live export progress displayed inside the disabled Export button.
#[derive(Clone, Copy, Debug)]
pub struct ExportButtonProgress<'a> {
    pub done: usize,
    pub total: usize,
    pub current_file: &'a str,
}

/// A command routed out of the sidebar to the application shell.
pub enum SidebarAction {
    OpenFile(PathBuf),
    OpenRecentFile(PathBuf),
    NavigateFolder(PathBuf),
    NavigateRecentImports,
    ShowInFileManager(PathBuf),
    /// Open the import dialog.
    OpenImport,
    /// Open the export dialog.
    OpenExport,
}

/// Left-sidebar navigation state.
pub struct SidebarState {
    /// Root folders the user added, in insertion order.
    roots: Vec<PathBuf>,
    /// Expansion state of the folder tree.
    tree: TreeState,
    /// Watches the roots for live updates; `None` when the watcher backend
    /// failed to start (the sidebar then only refreshes on repaints that
    /// interactions cause anyway).
    watcher: Option<RootWatcher>,
    /// Whether the add-root dialog is open, plus its state.
    add_root_open: bool,
    add_root_buffer: String,
    /// Shown inside the dialog when a committed path is not a folder.
    add_root_error: Option<String>,
    /// One-frame flag: focus the dialog's text edit (set when + is used).
    focus_add_input: bool,
    /// Current file/folder paths are independently highlighted in the tree.
    selected: Option<PathBuf>,
    selected_folder: Option<PathBuf>,
    folders_only: bool,
    folders_open: bool,
    recent_imports: Vec<PathBuf>,
    recent_imports_open: bool,
    recent_imports_selected: bool,
    collections_open: bool,
}

impl SidebarState {
    pub fn new(ctx: egui::Context, roots: Vec<PathBuf>, folders_only: bool) -> Self {
        // ponytail: watcher start failure degrades to interaction-driven
        // updates only — not fatal, reported once.
        let mut watcher = match RootWatcher::new(ctx) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                eprintln!("[lowlab] live folder updates disabled: {error}");
                None
            }
        };
        if let Some(watcher) = watcher.as_mut() {
            for root in &roots {
                watcher.add_root(root);
            }
        }
        Self {
            roots,
            tree: TreeState::new(),
            watcher,
            add_root_open: false,
            add_root_buffer: String::new(),
            add_root_error: None,
            focus_add_input: false,
            selected: None,
            selected_folder: None,
            folders_only,
            folders_open: true,
            recent_imports: Vec::new(),
            recent_imports_open: true,
            recent_imports_selected: false,
            collections_open: true,
        }
    }

    pub fn set_recent_imports(&mut self, files: Vec<PathBuf>) {
        self.recent_imports = files;
    }

    pub fn select_recent_imports(&mut self) {
        self.selected_folder = None;
        self.recent_imports_selected = true;
    }

    /// Root folders, for the import dialog's destination list.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn folders_only(&self) -> bool {
        self.folders_only
    }

    pub fn selected_file(&self) -> Option<&PathBuf> {
        self.selected.as_ref()
    }

    pub fn selected_folder(&self) -> Option<&Path> {
        self.selected_folder.as_deref()
    }

    pub fn select_file(&mut self, path: PathBuf) {
        let mut ancestor = path.parent();
        while let Some(folder) = ancestor {
            self.tree.open(folder);
            ancestor = folder.parent();
        }
        self.selected = Some(path);
    }

    pub fn clear_selected_file_if(&mut self, path: &Path) {
        if self.selected.as_deref() == Some(path) {
            self.selected = None;
        }
    }
}

/// Renders the sidebar; returns a command if the user interacted with a
/// file, a folder's context menu, or the Import/Export buttons.
pub fn show(
    ui: &mut egui::Ui,
    state: &mut SidebarState,
    export_progress: Option<ExportButtonProgress<'_>>,
) -> Option<SidebarAction> {
    let mut action = None;

    // Import and Export pin to the bottom: a non-resizable bottom strip inside
    // the sidebar panel; the folder tree scrolls above it.
    egui::Panel::bottom("sidebar-actions")
        .exact_size(ACTION_STRIP_HEIGHT)
        .resizable(false)
        .show(ui, |ui| {
            let button_height = (ui.text_style_height(&egui::TextStyle::Button)
                + 2.0 * ui.spacing().button_padding.y)
                .max(22.0);
            let width = ui.available_width();
            if ui
                .add_sized(egui::vec2(width, button_height), egui::Button::new("Import"))
                .clicked()
            {
                action = Some(SidebarAction::OpenImport);
            }
            ui.add_space(4.0);
            if let Some(progress) = export_progress {
                export_progress_button(ui, egui::vec2(width, button_height), progress);
            } else if ui
                .add_sized(egui::vec2(width, button_height), egui::Button::new("Export"))
                .clicked()
            {
                action = Some(SidebarAction::OpenExport);
            }
        });

    let scrolled = egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut scrolled_action = None;
            ui.add_space(4.0);

            if folders_header(ui, state) {
                state.add_root_open = true;
                state.add_root_error = None;
                state.focus_add_input = true;
            }
            if state.folders_open {
                let body = ui.indent(egui::Id::new("sidebar-folders-body"), |ui| {
                    folders_body(ui, state)
                });
                scrolled_action = scrolled_action.or(body.inner);
            }

            ui.separator();

            if recent_imports_header(ui, state) {
                state.select_recent_imports();
                scrolled_action = scrolled_action.or(Some(SidebarAction::NavigateRecentImports));
            }
            if state.recent_imports_open {
                let body = ui.indent(egui::Id::new("sidebar-recent-imports-body"), |ui| {
                    recent_imports_body(ui, state)
                });
                scrolled_action = scrolled_action.or(body.inner);
            }

            ui.separator();

            panel_header(ui, "Collections", &mut state.collections_open, false);
            if state.collections_open {
                ui.indent(egui::Id::new("sidebar-collections-body"), |ui| {
                    ui.label(egui::RichText::new("Coming soon.").weak());
                });
            }

            scrolled_action
        });
    action = action.or(scrolled.inner);

    if state.add_root_open {
        show_add_root_dialog(ui.ctx(), state);
    }

    action
}

/// Renders the disabled Export button with an integrated progress bar while an
/// export batch runs on the background thread.
fn export_progress_button(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    progress: ExportButtonProgress<'_>,
) {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    let response = response.on_hover_cursor(egui::CursorIcon::Default);
    let painter = ui.painter();
    let visuals = ui.visuals();
    let disabled = visuals.widgets.noninteractive;
    let corner_radius = visuals.widgets.inactive.corner_radius;

    // Disabled button frame background.
    painter.rect_filled(rect, corner_radius, disabled.bg_fill);

    // Progress bar fill clipped cleanly to the button interior.
    let fraction = (progress.done as f32 / progress.total.max(1) as f32).clamp(0.0, 1.0);
    let inner = rect.shrink(1.0);
    if fraction > 0.0 && inner.width() > 0.0 && inner.height() > 0.0 {
        let fill_rect = egui::Rect::from_min_max(
            inner.min,
            egui::pos2(inner.min.x + inner.width() * fraction, inner.max.y),
        );
        painter
            .with_clip_rect(inner)
            .rect_filled(fill_rect, corner_radius, visuals.selection.bg_fill);
    }

    painter.rect_stroke(
        rect,
        corner_radius,
        disabled.bg_stroke,
        egui::StrokeKind::Inside,
    );

    let label = format!("Exporting {}/{}", progress.done, progress.total);
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::TextStyle::Button.resolve(ui.style()),
        visuals.text_color(),
    );

    if !progress.current_file.is_empty() {
        response.on_hover_text(format!(
            "Exporting {}/{} — {}",
            progress.done, progress.total, progress.current_file
        ));
    }
}

/// One expansion-panel header row: chevron, title, and a right-aligned "+"
/// button. Returns true when the enabled "+" was clicked.
fn folders_header(ui: &mut egui::Ui, state: &mut SidebarState) -> bool {
    let mut plus_clicked = false;
    ui.horizontal(|ui| {
        if folder_tree::chevron(ui, state.folders_open).clicked() {
            state.folders_open = !state.folders_open;
        }
        ui.label(egui::RichText::new("Folders").strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            icons::vertical_dots_menu(ui, |ui| {
                ui.checkbox(&mut state.folders_only, "Show folders only");
            });
            if icons::add_folder_button(ui, true).clicked() {
                plus_clicked = true;
            }
        });
    });
    plus_clicked
}

fn recent_imports_header(ui: &mut egui::Ui, state: &mut SidebarState) -> bool {
    let mut header_clicked = false;
    ui.horizontal(|ui| {
        if folder_tree::chevron(ui, state.recent_imports_open).clicked() {
            state.recent_imports_open = !state.recent_imports_open;
        }
        let title = ui
            .add(
                egui::Button::selectable(
                    state.recent_imports_selected,
                    egui::RichText::new("Recently Imported").strong(),
                )
                .truncate(),
            )
            .on_hover_text("View files imported in the last 24 hours in Library");
        if title.clicked() {
            header_clicked = true;
        }
        if !state.recent_imports.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(state.recent_imports.len().to_string())
                        .weak()
                        .small(),
                );
            });
        }
    });
    header_clicked
}

fn recent_imports_body(ui: &mut egui::Ui, state: &SidebarState) -> Option<SidebarAction> {
    if state.recent_imports.is_empty() {
        ui.label(egui::RichText::new("No recent imports.").weak());
        return None;
    }

    let mut action = None;
    for path in &state.recent_imports {
        let name = folder_tree::display_name(path);
        let is_selected = state.selected.as_deref() == Some(path.as_path());
        ui.push_id(("recent-import", path), |ui| {
            let row = ui
                .add(egui::Button::selectable(is_selected, &name).truncate())
                .on_hover_text(path.display().to_string());
            if row.clicked() && action.is_none() {
                action = Some(SidebarAction::OpenRecentFile(path.clone()));
            }
            row.context_menu(|ui| {
                if ui.button("Show in explorer").clicked() {
                    if action.is_none() {
                        action = Some(SidebarAction::ShowInFileManager(path.clone()));
                    }
                    ui.close();
                }
            });
        });
    }
    action
}

fn panel_header(ui: &mut egui::Ui, title: &str, open: &mut bool, plus_enabled: bool) -> bool {
    let mut plus_clicked = false;
    ui.horizontal(|ui| {
        if folder_tree::chevron(ui, *open).clicked() {
            *open = !*open;
        }
        ui.label(egui::RichText::new(title).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if icons::add_folder_button(ui, plus_enabled).clicked() {
                plus_clicked = true;
            }
        });
    });
    plus_clicked
}

fn folders_body(ui: &mut egui::Ui, state: &mut SidebarState) -> Option<SidebarAction> {
    if state.roots.is_empty() {
        ui.label(egui::RichText::new("No root folders yet — click + to add one.").weak());
    }

    let roots = state.roots.clone();
    let mut action = None;
    for root in roots {
        let tree_action = folder_tree::folder_node(
            ui,
            &mut state.tree,
            &root,
            0,
            TreeKind::Library,
            egui::Id::new(("library-root", &root)),
            TreeSelection {
                folder: state.selected_folder.as_deref(),
                file: state.selected.as_deref(),
                show_files: !state.folders_only,
            },
        );
        action =
            action.or(tree_action.and_then(|tree_action| apply_tree_action(state, tree_action)));
    }
    action
}

/// Consumes one tree interaction: shell-relevant ones become
/// `SidebarAction`s, root removal is handled here (roots and their watches
/// belong to the sidebar).
fn apply_tree_action(state: &mut SidebarState, action: FolderTreeAction) -> Option<SidebarAction> {
    match action {
        FolderTreeAction::OpenFile(path) => Some(SidebarAction::OpenFile(path)),
        FolderTreeAction::ShowInFileManager(path) => Some(SidebarAction::ShowInFileManager(path)),
        FolderTreeAction::Navigate(path) => {
            state.selected_folder = Some(path.clone());
            state.recent_imports_selected = false;
            Some(SidebarAction::NavigateFolder(path))
        }
        FolderTreeAction::SelectDestination(_) => None, // only used by Import
        FolderTreeAction::RemoveRoot(path) => {
            state.roots.retain(|root| root != &path);
            state.tree.forget_below(&path);
            if state
                .selected_folder
                .as_deref()
                .is_some_and(|folder| folder.starts_with(&path))
            {
                state.selected_folder = None;
            }
            if let Some(watcher) = state.watcher.as_mut() {
                watcher.remove_root(&path);
            }
            None
        }
    }
}

/// The add-root modal dialog: a path text edit with "Add" and "Cancel".
/// Enter or "Add" commits; Esc, backdrop clicks, and "Cancel" dismiss (the
/// latter via `ui.close` + `should_close`). Validation: non-empty,
/// `is_dir`, deduped against existing roots.
fn show_add_root_dialog(ctx: &egui::Context, state: &mut SidebarState) {
    let modal = egui::Modal::new(egui::Id::new("lowlab-sidebar-add-root")).show(ctx, |ui| {
        ui.set_min_width(360.0);
        ui.heading("Add root folder");
        ui.add_space(6.0);

        let mut commit = false;
        let response = ui.add(
            egui::TextEdit::singleline(&mut state.add_root_buffer)
                .hint_text("/path/to/folder")
                .margin(egui::Margin::symmetric(16, 8))
                .desired_width(ui.available_width()),
        );
        if state.focus_add_input {
            response.request_focus();
        }
        if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            commit = true;
        }
        if let Some(error) = state.add_root_error.as_ref() {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
        }
        ui.add_space(6.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Add").clicked() {
                commit = true;
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });

        if commit {
            let text = state.add_root_buffer.trim().to_string();
            if text.is_empty() {
                ui.close();
            } else {
                let candidate = PathBuf::from(text);
                if candidate.is_dir() {
                    if !state.roots.contains(&candidate) {
                        state.roots.push(candidate.clone());
                        if let Some(watcher) = state.watcher.as_mut() {
                            watcher.add_root(&candidate);
                        }
                    }
                    ui.close();
                } else {
                    state.add_root_error = Some("not a folder".to_string());
                }
            }
        }
    });

    state.focus_add_input = false;
    if modal.should_close() {
        state.add_root_open = false;
        state.add_root_error = None;
        state.add_root_buffer.clear();
    }
}
