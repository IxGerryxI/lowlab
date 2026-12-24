//! The left sidebar: Library and Cull navigation with "Folders", a flat
//! "Recently Imported" item, and "Collections".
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

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::collections::{self, CollectionRecord, SmartCollectionRecord};
use crate::core::fs_watch::RootWatcher;
use crate::core::library_query::{month_name, TimelineScope, TimelineSummary};
use crate::ui::folder_tree::{
    self, FolderTreeAction, RootStatusHints, TreeKind, TreeSelection, TreeState,
};
use crate::ui::icons;

/// A command routed out of the sidebar to the application shell.
#[derive(Debug, PartialEq, Eq)]
pub enum SidebarAction {
    OpenFile(PathBuf),
    NavigateAllPhotos,
    NavigateFolder(PathBuf),
    NavigateRecentImports,
    NavigateTimeline(TimelineScope),
    NavigateCollection(i64),
    NavigateSmartCollection(i64),
    CreateCollection(String),
    RenameCollection { id: i64, name: String },
    DeleteCollection(i64),
    RenameSmartCollection { id: i64, name: String },
    DeleteSmartCollection(i64),
    RescanFolder(PathBuf),
    ShowInFileManager(PathBuf),
}

enum CollectionDialog {
    None,
    Create {
        input: String,
        error: Option<String>,
        focus: bool,
    },
    Rename {
        id: i64,
        is_smart: bool,
        input: String,
        error: Option<String>,
        focus: bool,
    },
    ConfirmDelete {
        id: i64,
        is_smart: bool,
        name: String,
    },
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
    all_photos_selected: bool,
    total_indexed_count: usize,
    scanning_roots: HashSet<PathBuf>,
    offline_roots: HashSet<PathBuf>,
    folders_only: bool,
    folders_open: bool,
    recent_imports_count: usize,
    recent_imports_selected: bool,
    timeline_open: bool,
    timeline: TimelineSummary,
    expanded_years: HashSet<i32>,
    selected_timeline: Option<TimelineScope>,
    collections_open: bool,
    collections: Vec<CollectionRecord>,
    smart_collections: Vec<SmartCollectionRecord>,
    selected_collection: Option<i64>,
    selected_smart_collection: Option<i64>,
    collection_dialog: CollectionDialog,
}

impl SidebarState {
    #[allow(dead_code)]
    pub fn new(ctx: egui::Context, roots: Vec<PathBuf>, folders_only: bool) -> Self {
        Self::new_with_watch_callback(ctx, roots, folders_only, |_| {})
    }

    pub fn new_with_watch_callback<F>(
        ctx: egui::Context,
        roots: Vec<PathBuf>,
        folders_only: bool,
        on_paths: F,
    ) -> Self
    where
        F: Fn(Vec<PathBuf>) + Send + 'static,
    {
        // ponytail: watcher start failure degrades to interaction-driven
        // updates only — not fatal, reported once.
        let mut watcher = match RootWatcher::new_with_callback(ctx, on_paths) {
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
            all_photos_selected: false,
            total_indexed_count: 0,
            scanning_roots: HashSet::new(),
            offline_roots: HashSet::new(),
            folders_only,
            folders_open: true,
            recent_imports_count: 0,
            recent_imports_selected: false,
            timeline_open: false,
            timeline: TimelineSummary::default(),
            expanded_years: HashSet::new(),
            selected_timeline: None,
            collections_open: true,
            collections: Vec::new(),
            smart_collections: Vec::new(),
            selected_collection: None,
            selected_smart_collection: None,
            collection_dialog: CollectionDialog::None,
        }
    }

    pub fn set_index_status(
        &mut self,
        total_indexed: usize,
        scanning_roots: HashSet<PathBuf>,
        offline_roots: HashSet<PathBuf>,
    ) {
        self.total_indexed_count = total_indexed;
        self.scanning_roots = scanning_roots;
        self.offline_roots = offline_roots;
    }

    pub fn set_total_indexed_count(&mut self, count: usize) {
        self.total_indexed_count = count;
    }

    pub fn set_recent_imports_count(&mut self, count: usize) {
        self.recent_imports_count = count;
    }

    pub fn set_timeline(&mut self, timeline: TimelineSummary) {
        if self.expanded_years.is_empty() {
            if let Some(newest) = timeline.years.first() {
                self.expanded_years.insert(newest.year);
            }
        }
        self.timeline = timeline;
    }

    pub fn set_collections(&mut self, collections: Vec<CollectionRecord>) {
        if let Some(active) = self.selected_collection {
            if !collections.iter().any(|c| c.id == active) {
                self.selected_collection = None;
            }
        }
        self.collections = collections;
    }

    pub fn set_smart_collections(&mut self, smart_collections: Vec<SmartCollectionRecord>) {
        if let Some(active) = self.selected_smart_collection {
            if !smart_collections.iter().any(|c| c.id == active) {
                self.selected_smart_collection = None;
            }
        }
        self.smart_collections = smart_collections;
    }

    pub fn select_all_photos(&mut self) {
        self.selected_folder = None;
        self.selected_collection = None;
        self.selected_smart_collection = None;
        self.selected_timeline = None;
        self.recent_imports_selected = false;
        self.all_photos_selected = true;
    }

    pub fn select_recent_imports(&mut self) {
        self.selected_folder = None;
        self.selected_collection = None;
        self.selected_smart_collection = None;
        self.selected_timeline = None;
        self.all_photos_selected = false;
        self.recent_imports_selected = true;
    }

    pub fn select_timeline(&mut self, scope: TimelineScope) {
        self.selected_folder = None;
        self.selected_collection = None;
        self.selected_smart_collection = None;
        self.recent_imports_selected = false;
        self.all_photos_selected = false;
        self.selected_timeline = Some(scope);
    }

    pub fn select_collection(&mut self, id: i64) {
        self.selected_folder = None;
        self.selected_smart_collection = None;
        self.selected_timeline = None;
        self.recent_imports_selected = false;
        self.all_photos_selected = false;
        self.selected_collection = Some(id);
    }

    pub fn select_smart_collection(&mut self, id: i64) {
        self.selected_folder = None;
        self.selected_collection = None;
        self.selected_timeline = None;
        self.recent_imports_selected = false;
        self.all_photos_selected = false;
        self.selected_smart_collection = Some(id);
    }

    /// Root folders, for the import dialog's destination list.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn folders_only(&self) -> bool {
        self.folders_only
    }

    pub fn set_folders_only(&mut self, folders_only: bool) {
        self.folders_only = folders_only;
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

    pub fn is_modal_open(&self) -> bool {
        self.add_root_open || !matches!(self.collection_dialog, CollectionDialog::None)
    }
}

/// Renders the sidebar; returns a command if the user interacted with a
/// file or a folder's context menu.
pub fn show(ui: &mut egui::Ui, state: &mut SidebarState) -> Option<SidebarAction> {
    let scrolled = egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut scrolled_action = None;
            ui.add_space(4.0);

            if all_photos_row(ui, state) {
                state.select_all_photos();
                scrolled_action = scrolled_action.or(Some(SidebarAction::NavigateAllPhotos));
            }

            ui.separator();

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

            if recent_imports_row(ui, state) {
                state.select_recent_imports();
                scrolled_action = scrolled_action.or(Some(SidebarAction::NavigateRecentImports));
            }

            ui.separator();

            timeline_header(ui, state);
            if state.timeline_open {
                let body = ui.indent(egui::Id::new("sidebar-timeline-body"), |ui| {
                    timeline_body(ui, state)
                });
                scrolled_action = scrolled_action.or(body.inner);
            }

            ui.separator();

            if panel_header(ui, "Collections", &mut state.collections_open, true) {
                state.collection_dialog = CollectionDialog::Create {
                    input: String::new(),
                    error: None,
                    focus: true,
                };
            }
            if state.collections_open {
                let body = ui.indent(egui::Id::new("sidebar-collections-body"), |ui| {
                    collections_body(ui, state)
                });
                scrolled_action = scrolled_action.or(body.inner);
            }

            scrolled_action
        });
    let mut action = scrolled.inner;

    if state.add_root_open {
        show_add_root_dialog(ui.ctx(), state);
    }
    if !matches!(state.collection_dialog, CollectionDialog::None) {
        if let Some(dialog_action) = show_collection_dialog(ui.ctx(), state) {
            action = Some(dialog_action);
        }
    }

    action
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

fn all_photos_row(ui: &mut egui::Ui, state: &SidebarState) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        let title = ui
            .add(
                egui::Button::selectable(
                    state.all_photos_selected,
                    egui::RichText::new("All Photos").strong(),
                )
                .truncate(),
            )
            .on_hover_text("Browse and search all indexed photos across every library root");
        if title.clicked() {
            clicked = true;
        }
        if state.total_indexed_count > 0 {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(state.total_indexed_count.to_string())
                        .weak()
                        .small(),
                );
            });
        }
    });
    clicked
}

fn recent_imports_row(ui: &mut egui::Ui, state: &SidebarState) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        let title = ui
            .add(
                egui::Button::selectable(
                    state.recent_imports_selected,
                    egui::RichText::new("Recently Imported").strong(),
                )
                .truncate(),
            )
            .on_hover_text("View files imported in the last 24 hours");
        if title.clicked() {
            clicked = true;
        }
        if state.recent_imports_count > 0 {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(state.recent_imports_count.to_string())
                        .weak()
                        .small(),
                );
            });
        }
    });
    clicked
}

fn timeline_header(ui: &mut egui::Ui, state: &mut SidebarState) {
    ui.horizontal(|ui| {
        if folder_tree::chevron(ui, state.timeline_open).clicked() {
            state.timeline_open = !state.timeline_open;
        }
        ui.label(egui::RichText::new("Timeline").strong());
    });
}

fn timeline_body(ui: &mut egui::Ui, state: &mut SidebarState) -> Option<SidebarAction> {
    if state.timeline.is_empty() {
        ui.label(egui::RichText::new("No indexed photos yet.").weak().small());
        return None;
    }
    let mut action = None;
    let years = state.timeline.years.clone();
    for year in years {
        let expanded = state.expanded_years.contains(&year.year);
        let year_scope = TimelineScope::Year(year.year);
        let year_selected = state.selected_timeline == Some(year_scope);
        ui.horizontal(|ui| {
            if folder_tree::chevron(ui, expanded).clicked() {
                if expanded {
                    state.expanded_years.remove(&year.year);
                } else {
                    state.expanded_years.insert(year.year);
                }
            }
            let row = ui
                .add(
                    egui::Button::selectable(year_selected, year.year.to_string()).truncate(),
                )
                .on_hover_text(format!("{} photos in {}", year.count, year.year));
            if row.clicked() {
                state.select_timeline(year_scope);
                action = Some(SidebarAction::NavigateTimeline(year_scope));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(year.count.to_string()).weak().small());
            });
        });

        if state.expanded_years.contains(&year.year) {
            ui.indent(egui::Id::new(("sidebar-timeline-year", year.year)), |ui| {
                for m in &year.months {
                    let m_scope = TimelineScope::Month {
                        year: year.year,
                        month: m.month,
                    };
                    let m_selected = state.selected_timeline == Some(m_scope);
                    ui.horizontal(|ui| {
                        let row = ui
                            .add(
                                egui::Button::selectable(m_selected, month_name(m.month))
                                    .truncate(),
                            )
                            .on_hover_text(format!(
                                "{} photos in {} {}",
                                m.count,
                                month_name(m.month),
                                year.year
                            ));
                        if row.clicked() {
                            state.select_timeline(m_scope);
                            action = Some(SidebarAction::NavigateTimeline(m_scope));
                        }
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(egui::RichText::new(m.count.to_string()).weak().small());
                            },
                        );
                    });
                }
            });
        }
    }

    if state.timeline.undated_count > 0 {
        let undated_selected = state.selected_timeline == Some(TimelineScope::Undated);
        ui.horizontal(|ui| {
            let row = ui
                .add(egui::Button::selectable(undated_selected, "Undated").truncate())
                .on_hover_text("Photos without a recorded capture date");
            if row.clicked() {
                state.select_timeline(TimelineScope::Undated);
                action = Some(SidebarAction::NavigateTimeline(TimelineScope::Undated));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(state.timeline.undated_count.to_string())
                        .weak()
                        .small(),
                );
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

fn collections_body(ui: &mut egui::Ui, state: &mut SidebarState) -> Option<SidebarAction> {
    if state.collections.is_empty() && state.smart_collections.is_empty() {
        ui.label(egui::RichText::new("No collections yet — click + to create one.").weak());
        return None;
    }
    let mut action = None;
    let mut open_rename: Option<(i64, bool, String)> = None;
    let mut open_delete: Option<(i64, bool, String)> = None;
    let snapshot: Vec<(i64, String, usize)> = state
        .collections
        .iter()
        .map(|c| (c.id, c.name.clone(), c.paths.len()))
        .collect();
    let smart_snapshot: Vec<(i64, String)> = state
        .smart_collections
        .iter()
        .map(|c| (c.id, c.name.clone()))
        .collect();

    for (id, name, count) in snapshot {
        let is_selected = state.selected_collection == Some(id);
        ui.horizontal(|ui| {
            let row = ui
                .add(egui::Button::selectable(is_selected, &name).truncate())
                .on_hover_text(format!("{name} ({count})"));
            if row.clicked() {
                state.select_collection(id);
                action = Some(SidebarAction::NavigateCollection(id));
            }
            row.context_menu(|ui| {
                if ui.button("Rename…").clicked() {
                    open_rename = Some((id, false, name.clone()));
                    ui.close();
                }
                if ui
                    .button(egui::RichText::new("Delete…").color(egui::Color32::LIGHT_RED))
                    .clicked()
                {
                    open_delete = Some((id, false, name.clone()));
                    ui.close();
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(count.to_string()).weak().small());
            });
        });
    }

    for (id, name) in smart_snapshot {
        let is_selected = state.selected_smart_collection == Some(id);
        ui.horizontal(|ui| {
            let row = ui
                .add(egui::Button::selectable(is_selected, &name).truncate())
                .on_hover_text(format!("{name} (Smart Collection)"));
            if row.clicked() {
                state.select_smart_collection(id);
                action = Some(SidebarAction::NavigateSmartCollection(id));
            }
            row.context_menu(|ui| {
                if ui.button("Rename…").clicked() {
                    open_rename = Some((id, true, name.clone()));
                    ui.close();
                }
                if ui
                    .button(egui::RichText::new("Delete…").color(egui::Color32::LIGHT_RED))
                    .clicked()
                {
                    open_delete = Some((id, true, name.clone()));
                    ui.close();
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new("Smart").weak().small().italics());
            });
        });
    }

    if let Some((id, is_smart, name)) = open_rename {
        state.collection_dialog = CollectionDialog::Rename {
            id,
            is_smart,
            input: name,
            error: None,
            focus: true,
        };
    } else if let Some((id, is_smart, name)) = open_delete {
        state.collection_dialog = CollectionDialog::ConfirmDelete { id, is_smart, name };
    }
    action
}

fn show_collection_dialog(
    ctx: &egui::Context,
    state: &mut SidebarState,
) -> Option<SidebarAction> {
    let mut emitted = None;
    let mut close_dialog = false;

    match &mut state.collection_dialog {
        CollectionDialog::None => return None,
        CollectionDialog::Create {
            input,
            error,
            focus,
        } => {
            let modal =
                egui::Modal::new(egui::Id::new("lowlab-sidebar-create-collection")).show(ctx, |ui| {
                    ui.set_min_width(340.0);
                    ui.heading("New Collection");
                    ui.add_space(6.0);
                    let mut commit = false;
                    let response = ui.add(
                        egui::TextEdit::singleline(input)
                            .hint_text("Collection name")
                            .desired_width(ui.available_width()),
                    );
                    if *focus {
                        response.request_focus();
                        *focus = false;
                    }
                    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        commit = true;
                    }
                    if let Some(err) = error.as_deref() {
                        ui.colored_label(egui::Color32::LIGHT_RED, err);
                    }
                    ui.add_space(8.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Create").clicked() {
                            commit = true;
                        }
                        if ui.button("Cancel").clicked() {
                            ui.close();
                        }
                    });
                    if commit {
                        match collections::validate_collection_or_smart_name(
                            input,
                            &state.collections,
                            &state.smart_collections,
                            None,
                            None,
                        ) {
                            Ok(valid) => {
                                emitted = Some(SidebarAction::CreateCollection(valid));
                                ui.close();
                            }
                            Err(msg) => {
                                *error = Some(msg);
                            }
                        }
                    }
                });
            if modal.should_close() || emitted.is_some() {
                close_dialog = true;
            }
        }
        CollectionDialog::Rename {
            id,
            is_smart,
            input,
            error,
            focus,
        } => {
            let target_id = *id;
            let smart = *is_smart;
            let title = if smart {
                "Rename Smart Collection"
            } else {
                "Rename Collection"
            };
            let modal =
                egui::Modal::new(egui::Id::new("lowlab-sidebar-rename-collection")).show(ctx, |ui| {
                    ui.set_min_width(340.0);
                    ui.heading(title);
                    ui.add_space(6.0);
                    let mut commit = false;
                    let response = ui.add(
                        egui::TextEdit::singleline(input)
                            .hint_text("Collection name")
                            .desired_width(ui.available_width()),
                    );
                    if *focus {
                        response.request_focus();
                        *focus = false;
                    }
                    if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        commit = true;
                    }
                    if let Some(err) = error.as_deref() {
                        ui.colored_label(egui::Color32::LIGHT_RED, err);
                    }
                    ui.add_space(8.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Rename").clicked() {
                            commit = true;
                        }
                        if ui.button("Cancel").clicked() {
                            ui.close();
                        }
                    });
                    if commit {
                        let ignore_static = (!smart).then_some(target_id);
                        let ignore_smart = smart.then_some(target_id);
                        match collections::validate_collection_or_smart_name(
                            input,
                            &state.collections,
                            &state.smart_collections,
                            ignore_static,
                            ignore_smart,
                        ) {
                            Ok(valid) => {
                                emitted = Some(if smart {
                                    SidebarAction::RenameSmartCollection {
                                        id: target_id,
                                        name: valid,
                                    }
                                } else {
                                    SidebarAction::RenameCollection {
                                        id: target_id,
                                        name: valid,
                                    }
                                });
                                ui.close();
                            }
                            Err(msg) => {
                                *error = Some(msg);
                            }
                        }
                    }
                });
            if modal.should_close() || emitted.is_some() {
                close_dialog = true;
            }
        }
        CollectionDialog::ConfirmDelete {
            id,
            is_smart,
            name,
        } => {
            let target_id = *id;
            let smart = *is_smart;
            let label = name.clone();
            let heading = if smart {
                "Delete Smart Collection"
            } else {
                "Delete Collection"
            };
            let modal =
                egui::Modal::new(egui::Id::new("lowlab-sidebar-delete-collection")).show(ctx, |ui| {
                    ui.set_min_width(340.0);
                    ui.heading(heading);
                    ui.add_space(4.0);
                    ui.label(format!("Delete \"{label}\"?"));
                    ui.label(
                        egui::RichText::new("Image files on disk will not be modified or deleted.")
                            .weak()
                            .small(),
                    );
                    ui.add_space(10.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button(egui::RichText::new("Delete").color(egui::Color32::LIGHT_RED))
                            .clicked()
                        {
                            emitted = Some(if smart {
                                SidebarAction::DeleteSmartCollection(target_id)
                            } else {
                                SidebarAction::DeleteCollection(target_id)
                            });
                            ui.close();
                        }
                        if ui.button("Cancel").clicked() {
                            ui.close();
                        }
                    });
                });
            if modal.should_close() || emitted.is_some() {
                close_dialog = true;
            }
        }
    }

    if close_dialog {
        state.collection_dialog = CollectionDialog::None;
    }
    emitted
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
                root_status: RootStatusHints {
                    scanning: Some(&state.scanning_roots),
                    offline: Some(&state.offline_roots),
                },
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
        FolderTreeAction::RescanFolder(path) => Some(SidebarAction::RescanFolder(path)),
        FolderTreeAction::Navigate(path) => {
            state.selected_folder = Some(path.clone());
            state.all_photos_selected = false;
            state.recent_imports_selected = false;
            state.selected_collection = None;
            state.selected_smart_collection = None;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        ctx
    }

    #[test]
    fn recently_imported_is_a_flat_row_without_file_list() {
        let ctx = test_ctx();
        let mut state = SidebarState::new(ctx.clone(), Vec::new(), false);
        state.set_recent_imports_count(4);

        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(260.0, 600.0),
            )),
            ..Default::default()
        };
        let mut action = None;
        let mut output = ctx.run_ui(input, |ui| {
            egui::Panel::left("sidebar-test")
                .exact_size(240.0)
                .show(ui, |ui| {
                    action = show(ui, &mut state);
                });
        });
        output.textures_delta.clear();
        assert_eq!(action, None);
        assert_eq!(state.recent_imports_count, 4);
        assert!(!state.recent_imports_selected);

        state.select_recent_imports();
        assert!(state.recent_imports_selected);
        assert_eq!(state.selected_folder(), None);
    }

    #[test]
    fn collections_render_and_selection_is_mutually_exclusive_with_recent_imports() {
        let ctx = test_ctx();
        let mut state = SidebarState::new(ctx.clone(), Vec::new(), false);
        state.set_collections(vec![CollectionRecord {
            id: 42,
            name: "Portfolio".to_string(),
            paths: vec![PathBuf::from("/p/a.nef"), PathBuf::from("/p/b.nef")],
            fingerprints: std::collections::HashMap::new(),
        }]);
        state.select_collection(42);
        assert_eq!(state.selected_collection, Some(42));
        assert!(!state.recent_imports_selected);

        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(260.0, 600.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::Panel::left("sidebar-col-test")
                .exact_size(240.0)
                .show(ui, |ui| {
                    let _ = show(ui, &mut state);
                });
        });
        output.textures_delta.clear();

        // Removing the active collection clears `selected_collection`.
        state.set_collections(Vec::new());
        assert_eq!(state.selected_collection, None);
    }
}
