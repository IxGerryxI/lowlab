//! A reusable folder-tree widget: expansion state, disclosure chevrons,
//! directory scanning, and recursive node rendering.
//!
//! Shared by the Library sidebar (click opens files, context menus, root
//! removal) and the Import dialog's drive tree (click navigates, files are
//! shown in the thumbnail grid instead). Pure presentation plus navigation
//! state — callers interpret the returned actions (AGENTS.md: UI emits
//! commands).
//!
//! Folder scanning is synchronous `std::fs` and runs only on frames where a
//! node is expanded, not per frame. That is fine at the tree sizes a
//! photographer browses through; move scanning to a worker if huge
//! directories ever hitch the UI loop.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use eframe::egui;

/// How deep the folder tree may nest (guards against symlink cycles).
pub const MAX_TREE_DEPTH: usize = 16;

/// Expansion state for one tree. Each consumer (sidebar, import dialog)
/// owns its own instance.
#[derive(Default)]
pub struct TreeState {
    expanded: HashSet<PathBuf>,
}

impl TreeState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the node currently shows its children.
    pub fn is_open(&self, path: &Path) -> bool {
        self.expanded.contains(path)
    }

    /// Inserts or removes the node's path from the expanded set.
    pub fn toggle(&mut self, path: &Path) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_path_buf());
        }
    }

    /// Ensures a node is expanded without toggling a currently open node.
    pub fn open(&mut self, path: &Path) {
        self.expanded.insert(path.to_path_buf());
    }

    /// Drops all expanded entries at or below `root` (used when a root is
    /// removed; harmless no-op for entries that don't exist).
    pub fn forget_below(&mut self, root: &Path) {
        self.expanded.retain(|entry| !entry.starts_with(root));
    }
}

/// How nodes in one tree behave. Each variant is also an egui id namespace;
/// separate trees must not share widget ids when paths overlap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TreeKind {
    /// Library sidebar: clicking a folder name navigates there, files render
    /// as rows that open on click, and folders carry a context menu.
    Library,
    /// Import dialog: clicking a folder name navigates there (and expands),
    /// no file rows, no context menu — files are shown in the grid.
    Navigate,
    /// Import destination: clicking a folder selects it (and expands).
    Destination,
}

/// A user interaction inside the tree, interpreted by the consumer.
#[derive(Clone)]
pub enum FolderTreeAction {
    /// A file row was clicked (Library only).
    OpenFile(PathBuf),
    /// A folder name was clicked (Navigate trees: set as current folder).
    Navigate(PathBuf),
    /// A destination folder name was clicked.
    SelectDestination(PathBuf),
    /// "Show in explorer" was picked from a folder's context menu.
    ShowInFileManager(PathBuf),
    /// "Rescan folder" was picked from a folder's context menu (Library only).
    RescanFolder(PathBuf),
    /// "Remove" was picked from a root's context menu (Library only). The
    /// consumer removes the root and its expansion/watch state.
    RemoveRoot(PathBuf),
}

/// Optional status indicators for top-level Library roots.
#[derive(Clone, Copy, Default)]
pub struct RootStatusHints<'a> {
    pub scanning: Option<&'a HashSet<PathBuf>>,
    pub offline: Option<&'a HashSet<PathBuf>>,
}

/// Current folder and file rows to highlight in one tree.
#[derive(Clone, Copy, Default)]
pub struct TreeSelection<'a> {
    pub folder: Option<&'a Path>,
    pub file: Option<&'a Path>,
    pub show_files: bool,
    pub root_status: RootStatusHints<'a>,
}

/// Renders one folder node — chevron and clickable name — and its children
/// when expanded, recursively. `selected_file` highlights the matching file
/// row (Library). Recursion is bounded by `MAX_TREE_DEPTH`.
pub fn folder_node(
    ui: &mut egui::Ui,
    tree: &mut TreeState,
    path: &Path,
    depth: usize,
    kind: TreeKind,
    scope: egui::Id,
    selection: TreeSelection<'_>,
) -> Option<FolderTreeAction> {
    let was_open = tree.is_open(path);
    let mut action = None;

    ui.horizontal(|ui| {
        if chevron(ui, was_open).clicked() {
            tree.toggle(path);
        }
        // The chevron alone changes expansion; clicking a name selects it.
        // Long names ellipsize to the row width; the full name is on hover.
        let label = display_name(path);
        let name = ui
            .add(
                egui::Button::selectable(
                    selection.folder == Some(path),
                    egui::RichText::new(&label).strong(),
                )
                .truncate(),
            )
            .on_hover_text(&label);
        if name.clicked() {
            match kind {
                TreeKind::Library | TreeKind::Navigate | TreeKind::Destination => tree.open(path),
            }
            match kind {
                TreeKind::Library | TreeKind::Navigate => {
                    action = Some(FolderTreeAction::Navigate(path.to_path_buf()));
                }
                TreeKind::Destination => {
                    action = Some(FolderTreeAction::SelectDestination(path.to_path_buf()));
                }
            }
        }
        if kind == TreeKind::Library {
            name.context_menu(|ui| {
                if ui.button("Rescan folder").clicked() {
                    action = Some(FolderTreeAction::RescanFolder(path.to_path_buf()));
                    ui.close();
                }
                if ui.button("Show in explorer").clicked() {
                    action = Some(FolderTreeAction::ShowInFileManager(path.to_path_buf()));
                    ui.close();
                }
                if depth == 0 && ui.button("Remove").clicked() {
                    action = Some(FolderTreeAction::RemoveRoot(path.to_path_buf()));
                    ui.close();
                }
            });
            if depth == 0 {
                let is_scanning = selection
                    .root_status
                    .scanning
                    .is_some_and(|set| set.contains(path));
                let is_offline = selection
                    .root_status
                    .offline
                    .is_some_and(|set| set.contains(path));
                if is_scanning || is_offline {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_offline {
                            ui.label(
                                egui::RichText::new("offline")
                                    .small()
                                    .weak()
                                    .italics(),
                            )
                            .on_hover_text(
                                "Drive or folder is currently disconnected — cached photos remain browsable",
                            );
                        } else if is_scanning {
                            ui.add(egui::Spinner::new().size(11.0))
                                .on_hover_text("Checking folder for new or updated photos…");
                        }
                    });
                }
            }
        }
    });

    let open_now = tree.is_open(path);
    if !open_now || depth >= MAX_TREE_DEPTH {
        return action;
    }

    let body = ui.indent(egui::Id::new((scope, kind, path)), |ui| {
        let mut clicked = action;
        for entry in scan_directory(path) {
            if entry.is_dir {
                if let Some(entry_action) =
                    folder_node(ui, tree, &entry.path, depth + 1, kind, scope, selection)
                {
                    keep_first_action(&mut clicked, entry_action);
                }
            } else if kind == TreeKind::Library && selection.show_files {
                if let Some(entry_action) = file_row(ui, selection.file, &entry.path, &entry.name) {
                    keep_first_action(&mut clicked, entry_action);
                }
            }
        }
        clicked
    });
    body.inner
}

fn keep_first_action(action: &mut Option<FolderTreeAction>, next: FolderTreeAction) {
    if action.is_none() {
        *action = Some(next);
    }
}

/// One directory entry prepared for display.
pub struct DirEntryView {
    pub is_dir: bool,
    pub name: String,
    pub path: PathBuf,
}

/// Lists a directory for display: dot-entries skipped, directories first,
/// then case-insensitive by name. Unreadable directories yield an empty
/// list (permission errors must not break the tree walk). Note:
/// `file_type` does not follow symlinks — symlinked folders list as files.
pub fn scan_directory(path: &Path) -> Vec<DirEntryView> {
    let mut entries = Vec::new();
    let Ok(iterator) = std::fs::read_dir(path) else {
        return entries;
    };
    for entry in iterator.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push(DirEntryView {
            is_dir,
            name,
            path: entry.path(),
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries
}

/// How far the disclosure triangle is nudged below its row position. The
/// click box moves with it so the hit target matches the glyph.
const CHEVRON_Y_OFFSET: f32 = 8.0;

/// A painted disclosure triangle — not a font glyph, since the "▸"/"▾"
/// characters render as tofu on some systems. Points right when closed,
/// down when open. Clickable.
pub fn chevron(ui: &mut egui::Ui, open: bool) -> egui::Response {
    let width = ui.spacing().icon_width;
    let (id, rect) = ui.allocate_space(egui::vec2(width, width));
    let moved = rect.translate(egui::vec2(0.0, CHEVRON_Y_OFFSET));
    let response = ui
        .interact(moved, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    egui::containers::collapsing_header::paint_default_icon(
        ui,
        if open { 1.0 } else { 0.0 },
        &response,
    );
    response
}

/// File name (or full path as fallback) for display.
pub fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn file_row(
    ui: &mut egui::Ui,
    selected: Option<&Path>,
    path: &Path,
    name: &str,
) -> Option<FolderTreeAction> {
    let is_selected = selected == Some(path);
    if ui.selectable_label(is_selected, name).clicked() {
        return Some(FolderTreeAction::OpenFile(path.to_path_buf()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn fresh_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lowlab-sidebar-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("test setup failed: {error}"));
        dir
    }

    #[test]
    fn scan_directory_sorts_and_skips_hidden_entries() {
        let dir = fresh_dir("scan");
        for name in ["zeta", "Beta", ".git", ".config"] {
            fs::create_dir(dir.join(name))
                .unwrap_or_else(|error| panic!("test setup failed: {error}"));
        }
        for name in ["gamma.jpg", "alpha.txt", ".DS_Store"] {
            fs::write(dir.join(name), b"x")
                .unwrap_or_else(|error| panic!("test setup failed: {error}"));
        }

        let entries = scan_directory(&dir);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Beta", "zeta", "alpha.txt", "gamma.jpg"],
            "directories first, case-insensitive order, hidden entries skipped"
        );
        assert!(entries.iter().all(|entry| entry.path.starts_with(&dir)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tree_state_toggles_and_forgets_below() {
        let mut tree = TreeState::new();
        let root = PathBuf::from("/photos");
        let child = PathBuf::from("/photos/2026");

        assert!(!tree.is_open(&root));
        tree.toggle(&root);
        assert!(tree.is_open(&root));
        tree.toggle(&root);
        assert!(!tree.is_open(&root));

        tree.toggle(&root);
        tree.toggle(&child);
        tree.forget_below(&root);
        assert!(!tree.is_open(&root));
        assert!(!tree.is_open(&child));

        // Selecting an already-open import folder must not collapse it.
        tree.open(&root);
        tree.open(&root);
        assert!(tree.is_open(&root));
    }

    #[test]
    fn nested_actions_reach_the_tree_consumer() {
        let child = PathBuf::from("/media/card/DCIM");
        let later = PathBuf::from("/media/card/DCIM/100");
        let mut action = None;

        keep_first_action(&mut action, FolderTreeAction::Navigate(child.clone()));
        keep_first_action(&mut action, FolderTreeAction::Navigate(later));

        match action {
            Some(FolderTreeAction::Navigate(path)) => assert_eq!(path, child),
            _ => panic!("the first nested action should reach the consumer"),
        }
    }
}
