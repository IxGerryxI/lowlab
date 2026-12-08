//! egui presentation: application shell, layouts, rendering, UI state
//! (AGENTS.md architecture).

mod app;
mod crop_overlay;
mod cull_dialog;
mod curve_widget;
mod develop;
mod export_dialog;
mod file_info;
mod filmstrip;
mod folder_tree;
mod header;
mod histogram;
mod icons;
mod import_dialog;
mod library;
mod mask_overlay;
mod mounts;
mod preset_dialog;
mod settings;
mod sidebar;
mod sidecar_controls;
mod spot_overlay;
mod viewport;
mod wb_overlay;
mod workflow_bar;

pub use app::LowLabApp;
