//! egui presentation: application shell, layouts, rendering, UI state
//! (AGENTS.md architecture).

mod app;
mod cull_dialog;
mod develop;
mod file_info;
mod filmstrip;
mod folder_tree;
mod header;
mod histogram;
mod icons;
mod import_dialog;
mod library;
mod mounts;
mod settings;
mod sidebar;
mod sidecar_controls;
mod viewport;
mod workflow_bar;

pub use app::LowLabApp;
