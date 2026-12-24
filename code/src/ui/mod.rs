//! egui presentation: application shell, layouts, rendering, UI state
//! (AGENTS.md architecture).

mod app;
mod crop_overlay;
mod cull;
mod curve_widget;
mod develop;
mod export;
mod file_info;
mod filmstrip;
mod folder_tree;
mod gps;
mod gps_map;
mod header;
mod histogram;
mod icons;
mod import;
mod library;
mod library_dialogs;
mod library_inspector;
mod mask_overlay;
mod mounts;
mod preset_dialog;
mod settings;
mod sidebar;
mod sidecar_controls;
mod spot_overlay;
mod stack_dialog;
mod tag_editor;
mod viewport;
mod virtual_edits;
mod wb_overlay;
mod workflow_bar;
mod working_set_chip;

pub use app::LowLabApp;
