//! The polished 5-tab Settings modal, opened from the header cog (`⚙`).
//!
//! Pure presentation (`AGENTS.md`): reads a snapshot of app state via
//! [`SettingsDialogInputs`], maintains transient UI editing state in
//! [`SettingsDialogState`], and returns declarative [`SettingsDialogResult`]
//! commands for `LowLabApp` to execute off the UI thread.

use std::fs;
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::import::ImportMode;
use crate::core::index_worker::{IndexPhase, IndexProgress};
use crate::core::lens_db::{self, LensDatabase};
use crate::core::library_index::IndexStats;
use crate::core::map_tiles::{
    MapTileCacheStats, TileProvider, ALLOWED_TILE_TTL_DAYS,
};
use crate::core::settings::{
    AppPreferences, CameraDefaultRecord, DevelopLandingStep, ALLOWED_PREVIEW_MAX_LONG_EDGES,
    ALLOWED_THUMB_CACHE_MAX_MIB,
};
use crate::core::sidecar::{ColorProfile, WbRange};
use crate::ui::icons::{self, Chevron};

const SIDEBAR_WIDTH: f32 = 164.0;
const SECTION_TITLE_SIZE: f32 = 15.5;
const SUBTITLE_SIZE: f32 = 13.0;
const BODY_SIZE: f32 = 12.5;
const HINT_SIZE: f32 = 11.5;

/// Categories shown in the left navigation rail of the Settings modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SettingsTab {
    #[default]
    General,
    LibraryCache,
    Maps,
    LensCamera,
    Storage,
}

impl SettingsTab {
    pub const ALL: [Self; 5] = [
        Self::General,
        Self::LibraryCache,
        Self::Maps,
        Self::LensCamera,
        Self::Storage,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::LibraryCache => "Library & Cache",
            Self::Maps => "Maps",
            Self::LensCamera => "Lens & Camera",
            Self::Storage => "Storage",
        }
    }
}

/// One XDG config or cache location rendered in the **Storage** tab.
#[derive(Clone, Debug)]
pub struct StorageEntry {
    pub label: &'static str,
    pub description: &'static str,
    pub path: Option<PathBuf>,
    pub is_file: bool,
    pub create_dir_on_open: bool,
}

/// Cached existence status for one standard Lensfun XML search directory.
#[derive(Clone, Debug)]
pub struct LensfunSearchPathStatus {
    pub path: PathBuf,
    pub exists: bool,
}

/// Pure-egui in-app directory picker sub-modal (zero native-dialog runtime
/// dependencies, preserving standalone Linux static linking).
#[derive(Default)]
struct FolderPickerState {
    open: bool,
    current_dir: PathBuf,
    path_input: String,
    subdirs: Vec<(String, PathBuf)>,
    error: Option<String>,
}

impl FolderPickerState {
    fn open_at(&mut self, start: PathBuf) {
        let target = if start.is_dir() {
            start
        } else {
            default_browse_dir()
        };
        self.open = true;
        self.error = None;
        self.navigate(target);
    }

    fn navigate(&mut self, dir: PathBuf) {
        self.path_input = dir.display().to_string();
        self.subdirs = list_subdirectories(&dir);
        self.current_dir = dir;
        self.error = None;
    }
}

/// Transient UI editing state for the Settings modal.
#[derive(Default)]
pub struct SettingsDialogState {
    active_tab: SettingsTab,
    lensfun_dir_input: String,
    lensfun_dir_error: Option<String>,
    synced_lensfun_dir: Option<Option<PathBuf>>,
    folder_picker: FolderPickerState,
    search_path_statuses: Vec<LensfunSearchPathStatus>,
    confirm_rebuild_index: bool,
    confirm_reset_prefs: bool,
    copied_notice: Option<String>,
}

impl SettingsDialogState {
    /// Refreshes cached Lensfun standard search-directory existence flags once
    /// when opening Settings or reloading profiles (avoids per-frame `stat()`).
    pub fn refresh_lensfun_search_paths(&mut self) {
        self.search_path_statuses = lens_db::default_search_dirs()
            .into_iter()
            .map(|path| {
                let exists = path.is_dir();
                LensfunSearchPathStatus { path, exists }
            })
            .collect();
    }

    /// Clears transient confirmation prompts and sub-modals when closing or
    /// switching tabs.
    pub fn reset_transient_prompts(&mut self) {
        self.confirm_rebuild_index = false;
        self.confirm_reset_prefs = false;
        self.copied_notice = None;
    }

    #[cfg(test)]
    pub fn active_tab(&self) -> SettingsTab {
        self.active_tab
    }

    #[cfg(test)]
    pub fn select_tab(&mut self, tab: SettingsTab) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.reset_transient_prompts();
        }
    }
}

/// Read-only snapshot passed into [`show`] on every frame while Settings is open.
pub struct SettingsDialogInputs<'a> {
    pub preferences: &'a AppPreferences,
    pub lens_db: Option<&'a LensDatabase>,
    pub index_stats: Option<&'a IndexStats>,
    pub index_progress: &'a IndexProgress,
    pub map_cache_stats: Option<&'a MapTileCacheStats>,
    pub map_cache_busy: bool,
    pub camera_defaults: &'a [CameraDefaultRecord],
    pub storage_entries: &'a [StorageEntry],
}

/// Declarative commands emitted by the Settings modal back to `LowLabApp`.
#[derive(Default)]
pub struct SettingsDialogResult {
    /// Updated `AppPreferences` when any live preference control changed.
    pub updated_preferences: Option<AppPreferences>,
    /// `true` when the user confirmed "Reset Preferences".
    pub reset_preferences: bool,
    /// `Some(paused)` when the user toggled background indexing Pause / Resume.
    pub set_index_paused: Option<bool>,
    /// `true` when the user clicked "Clear Thumbnails".
    pub clear_thumbnails: bool,
    /// `true` when the user confirmed "Rebuild Index".
    pub rebuild_index: bool,
    /// `true` when the user clicked "Clear Map Tile Cache".
    pub clear_map_tile_cache: bool,
    /// `Some(next_dir)` when the user applied, browsed, or cleared the extra
    /// Lensfun XML directory.
    pub lensfun_dir_changed: Option<Option<PathBuf>>,
    /// `true` when the user clicked "Reload Profiles" in Lensfun settings.
    pub reload_lensfun: bool,
    /// Updated per-camera default when edited inline in Settings.
    pub update_camera_default: Option<CameraDefaultRecord>,
    /// `(make, model)` when the user removed a configured per-camera default.
    pub remove_camera_default: Option<(String, String)>,
    /// `(path, create_dir_if_missing)` when the user clicked "Open" on a Storage row.
    pub open_storage_path: Option<(PathBuf, bool)>,
    /// `true` when the user clicked "Reload User Presets" in Storage.
    pub reload_user_presets: bool,
}

pub fn show(
    ctx: &egui::Context,
    open: &mut bool,
    state: &mut SettingsDialogState,
    inputs: &SettingsDialogInputs<'_>,
) -> SettingsDialogResult {
    let mut result = SettingsDialogResult::default();
    let current_lensfun_dir = inputs.preferences.lensfun_dir.clone();
    if state.synced_lensfun_dir.as_ref() != Some(&current_lensfun_dir) {
        state.lensfun_dir_input = current_lensfun_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        state.lensfun_dir_error = None;
        state.synced_lensfun_dir = Some(current_lensfun_dir);
    }

    if state.search_path_statuses.is_empty() {
        state.refresh_lensfun_search_paths();
    }

    let mut prefs_draft = inputs.preferences.clone();
    let mut prefs_dirty = false;
    let mut close_requested = false;

    let viewport = ctx.viewport_rect();
    let modal_w = (viewport.width() - 64.0).clamp(620.0, 820.0);
    let modal_h = (viewport.height() - 64.0).clamp(440.0, 580.0);

    let picker_was_open = state.folder_picker.open;

    let modal = egui::Modal::new(egui::Id::new("lowlab-settings-modal")).show(ctx, |ui| {
        ui.set_width(modal_w);
        ui.set_height(modal_h);

        // Header bar
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Settings").size(17.5).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icons::close_button(ui).clicked() {
                    close_requested = true;
                }
            });
        });
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(6.0);

        // Two-column body: left category rail + right scrollable content pane
        let body_height = (ui.available_height() - 4.0).max(200.0);
        ui.horizontal_top(|ui| {
            // Left navigation sidebar
            ui.allocate_ui_with_layout(
                egui::vec2(SIDEBAR_WIDTH, body_height),
                egui::Layout::top_down_justified(egui::Align::LEFT),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for tab in SettingsTab::ALL {
                        let selected = state.active_tab == tab;
                        let button = egui::Button::selectable(
                            selected,
                            egui::RichText::new(tab.label()).size(13.5),
                        )
                        .min_size(egui::vec2(SIDEBAR_WIDTH - 6.0, 30.0));
                        if ui
                            .add(button)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                            && !selected
                        {
                            state.active_tab = tab;
                            state.reset_transient_prompts();
                        }
                    }
                },
            );

            ui.separator();
            ui.add_space(8.0);

            // Right scrollable content area
            let content_width = ui.available_width().max(320.0);
            ui.allocate_ui_with_layout(
                egui::vec2(content_width, body_height),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt(("settings-pane", state.active_tab))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width() - 8.0);
                            match state.active_tab {
                                SettingsTab::General => {
                                    show_general_tab(
                                        ui,
                                        state,
                                        &mut prefs_draft,
                                        &mut prefs_dirty,
                                        &mut result,
                                    );
                                }
                                SettingsTab::LibraryCache => {
                                    show_library_cache_tab(
                                        ui,
                                        state,
                                        inputs,
                                        &mut prefs_draft,
                                        &mut prefs_dirty,
                                        &mut result,
                                    );
                                }
                                SettingsTab::Maps => {
                                    show_maps_tab(
                                        ui,
                                        inputs,
                                        &mut prefs_draft,
                                        &mut prefs_dirty,
                                        &mut result,
                                    );
                                }
                                SettingsTab::LensCamera => {
                                    show_lens_camera_tab(ui, state, inputs, &mut result);
                                }
                                SettingsTab::Storage => {
                                    show_storage_tab(ui, state, inputs, &mut result);
                                }
                            }
                            ui.add_space(12.0);
                        });
                },
            );
        });
    });

    // Optional in-app folder picker modal for Additional Lensfun XML directory.
    if let Some(chosen_dir) = show_folder_picker_modal(ctx, &mut state.folder_picker) {
        state.lensfun_dir_input = chosen_dir.display().to_string();
        state.lensfun_dir_error = None;
        if inputs.preferences.lensfun_dir.as_deref() != Some(chosen_dir.as_path()) {
            result.lensfun_dir_changed = Some(Some(chosen_dir.clone()));
            state.synced_lensfun_dir = Some(Some(chosen_dir));
        }
    }

    if prefs_dirty {
        result.updated_preferences = Some(prefs_draft);
    }

    // If the folder picker was open this frame, Esc closes only the sub-picker.
    let should_close = close_requested || (!picker_was_open && modal.should_close());
    if should_close {
        *open = false;
        state.folder_picker.open = false;
        state.reset_transient_prompts();
    }

    result
}

fn show_general_tab(
    ui: &mut egui::Ui,
    state: &mut SettingsDialogState,
    prefs: &mut AppPreferences,
    dirty: &mut bool,
    result: &mut SettingsDialogResult,
) {
    section_heading(ui, "Develop Defaults");
    ui.add_space(6.0);

    settings_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Default landing step").size(SUBTITLE_SIZE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("settings-develop-landing-step")
                    .selected_text(prefs.develop_landing_step.label())
                    .width(210.0)
                    .show_ui(ui, |ui| {
                        for choice in DevelopLandingStep::ALL {
                            if ui
                                .selectable_value(
                                    &mut prefs.develop_landing_step,
                                    choice,
                                    choice.label(),
                                )
                                .changed()
                            {
                                *dirty = true;
                            }
                        }
                    });
            });
        });
        ui.label(
            egui::RichText::new(
                "Step opened when entering Develop or advancing with Step 5 Next photo.",
            )
            .size(HINT_SIZE)
            .weak(),
        );

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Preview resolution cap").size(SUBTITLE_SIZE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("settings-preview-cap")
                    .selected_text(preview_cap_label(prefs.preview_max_long_edge))
                    .width(210.0)
                    .show_ui(ui, |ui| {
                        for &px in &ALLOWED_PREVIEW_MAX_LONG_EDGES {
                            if ui
                                .selectable_value(
                                    &mut prefs.preview_max_long_edge,
                                    px,
                                    preview_cap_label(px),
                                )
                                .changed()
                            {
                                *dirty = true;
                            }
                        }
                    });
            });
        });
        ui.label(
            egui::RichText::new(
                "Longest edge for interactive Develop previews (full-resolution export is unaffected). Changing this immediately re-decodes an open RAW.",
            )
            .size(HINT_SIZE)
            .weak(),
        );
    });

    ui.add_space(16.0);
    section_heading(ui, "Import Defaults");
    ui.add_space(6.0);

    settings_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Default transfer mode").size(SUBTITLE_SIZE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut mode = prefs.import_mode;
                if ui
                    .selectable_value(&mut mode, ImportMode::Copy, "Copy")
                    .changed()
                    | ui
                        .selectable_value(&mut mode, ImportMode::Move, "Move")
                        .changed()
                {
                    prefs.import_mode = mode;
                    *dirty = true;
                }
            });
        });
        ui.add_space(6.0);
        if ui
            .checkbox(
                &mut prefs.import_skip_duplicates,
                "Skip photos already in Library (content fingerprint match)",
            )
            .changed()
        {
            *dirty = true;
        }
        if ui
            .checkbox(&mut prefs.import_raw_only, "Show RAW files only by default")
            .changed()
        {
            *dirty = true;
        }
        if ui
            .checkbox(
                &mut prefs.import_include_subfolders,
                "Include subfolders when browsing import sources",
            )
            .changed()
        {
            *dirty = true;
        }
    });

    ui.add_space(16.0);
    section_heading(ui, "Library Browsing");
    ui.add_space(6.0);

    settings_card(ui, |ui| {
        if ui
            .checkbox(
                &mut prefs.include_subfolders,
                "Include subfolders when browsing a folder",
            )
            .changed()
        {
            *dirty = true;
        }
        if ui
            .checkbox(
                &mut prefs.separate_by_folder,
                "Separate grid thumbnails by folder heading",
            )
            .changed()
        {
            *dirty = true;
        }
        if ui
            .checkbox(&mut prefs.show_only_images, "Show only image files")
            .changed()
        {
            *dirty = true;
        }
        if ui
            .checkbox(
                &mut prefs.folders_only,
                "Show folders only in the left sidebar tree",
            )
            .changed()
        {
            *dirty = true;
        }
    });

    ui.add_space(16.0);
    section_heading(ui, "Reset Preferences");
    ui.add_space(6.0);

    settings_card(ui, |ui| {
        ui.label(
            egui::RichText::new(
                "Restore workflow, preview, cache, map, import, library, and export preferences to defaults. Library roots, Collections, Smart Collections, Import History, Camera Defaults, Lensfun path, and user presets are preserved.",
            )
            .size(HINT_SIZE)
            .weak(),
        );
        ui.add_space(8.0);
        if state.confirm_reset_prefs {
            ui.horizontal(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
                let confirm_btn = egui::Button::new(
                    egui::RichText::new("Confirm Reset").color(egui::Color32::WHITE),
                )
                .fill(egui::Color32::from_rgb(170, 55, 55));
                if ui.add(confirm_btn).clicked() {
                    result.reset_preferences = true;
                    state.confirm_reset_prefs = false;
                }
                if ui.button("Cancel").clicked() {
                    state.confirm_reset_prefs = false;
                }
            });
        } else {
            ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
            if ui.button("Reset Preferences…").clicked() {
                state.confirm_reset_prefs = true;
            }
        }
    });
}

fn show_library_cache_tab(
    ui: &mut egui::Ui,
    state: &mut SettingsDialogState,
    inputs: &SettingsDialogInputs<'_>,
    prefs: &mut AppPreferences,
    dirty: &mut bool,
    result: &mut SettingsDialogResult,
) {
    section_heading(ui, "Library Index & Thumbnail Cache");
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(
            "Disposable local SQLite cache storing derived EXIF metadata, sidecar summaries, and 256 px LRU thumbnails. Clearing thumbnails or rebuilding the index never loses edits, ratings, flags, GPS overrides, tags, groups, or collections.",
        )
        .size(BODY_SIZE)
        .weak(),
    );
    ui.add_space(10.0);

    // Background indexing status + Pause / Resume control
    settings_card(ui, |ui| {
        ui.horizontal(|ui| {
            let status_text = if inputs.index_progress.paused {
                "Background indexing: Paused".to_string()
            } else {
                match &inputs.index_progress.phase {
                    IndexPhase::Idle => "Background indexing: Idle".to_string(),
                    IndexPhase::Checking { root } => {
                        let name = root
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| root.display().to_string());
                        format!("Background indexing: Checking {name}…")
                    }
                    IndexPhase::Indexing { done, total } => {
                        format!("Background indexing: {done} / {total} photos")
                    }
                }
            };
            if inputs.index_progress.is_active() && !inputs.index_progress.paused {
                ui.add(egui::Spinner::new().size(13.0));
            }
            ui.label(egui::RichText::new(status_text).size(SUBTITLE_SIZE).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(12.0, 4.0);
                let toggle_label = if inputs.index_progress.paused {
                    "Resume"
                } else {
                    "Pause"
                };
                if ui
                    .button(toggle_label)
                    .on_hover_text("Pause or resume background folder crawling")
                    .clicked()
                {
                    result.set_index_paused = Some(!inputs.index_progress.paused);
                }
            });
        });
    });

    ui.add_space(10.0);

    // Statistics & Breakdown card
    settings_card(ui, |ui| {
        if let Some(stats) = inputs.index_stats {
            let total_mb = bytes_to_mib(stats.thumb_bytes);
            let cap_mb = bytes_to_mib(stats.thumb_cap_bytes).max(1.0);
            let base_mb = bytes_to_mib(stats.base_thumb_bytes);
            let edit_mb = bytes_to_mib(stats.edit_thumb_bytes);
            let db_mb = bytes_to_mib(stats.db_bytes);

            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{} indexed photos", stats.indexed_photos))
                        .size(SUBTITLE_SIZE)
                        .strong(),
                );
                ui.label(
                    egui::RichText::new(format!("·  index file {db_mb:.1} MiB"))
                        .size(BODY_SIZE)
                        .weak(),
                );
            });
            ui.add_space(6.0);

            let frac = (total_mb / cap_mb).clamp(0.0, 1.0) as f32;
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_width(ui.available_width())
                    .text(format!(
                        "Thumbnails: {} total ({total_mb:.1} / {cap_mb:.0} MiB)",
                        stats.cached_thumbnails
                    )),
            );
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "Base embedded: {} ({base_mb:.1} MiB)",
                        stats.base_thumbnails
                    ))
                    .size(HINT_SIZE)
                    .weak(),
                );
                ui.label(egui::RichText::new("·").size(HINT_SIZE).weak());
                ui.label(
                    egui::RichText::new(format!(
                        "Rendered edits: {} ({edit_mb:.1} MiB)",
                        stats.edit_thumbnails
                    ))
                    .size(HINT_SIZE)
                    .weak(),
                );
            });
            ui.add_space(4.0);

            if let Some(path) = stats.db_path.as_ref() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("Location: {}", path.display()))
                            .size(HINT_SIZE)
                            .weak(),
                    )
                    .truncate(),
                )
                .on_hover_text(path.display().to_string());
            } else if stats.in_memory_fallback {
                ui.label(
                    egui::RichText::new("Location: in-memory fallback (cache folder unavailable)")
                        .size(HINT_SIZE)
                        .weak(),
                );
            }
        } else {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(13.0));
                ui.label(
                    egui::RichText::new("Loading index statistics…")
                        .size(BODY_SIZE)
                        .weak(),
                );
            });
        }
    });

    ui.add_space(10.0);

    // Cache limit & maintenance actions
    settings_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Thumbnail cache limit").size(SUBTITLE_SIZE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("settings-thumb-cap")
                    .selected_text(format_mib_limit(prefs.thumb_cache_max_mib))
                    .width(140.0)
                    .show_ui(ui, |ui| {
                        for &mib in &ALLOWED_THUMB_CACHE_MAX_MIB {
                            if ui
                                .selectable_value(
                                    &mut prefs.thumb_cache_max_mib,
                                    mib,
                                    format_mib_limit(mib),
                                )
                                .changed()
                            {
                                *dirty = true;
                            }
                        }
                    });
            });
        });
        ui.label(
            egui::RichText::new(
                "Lowering the limit immediately evicts the least-recently-used cached thumbnails.",
            )
            .size(HINT_SIZE)
            .weak(),
        );

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
            if ui
                .button("Clear Thumbnails")
                .on_hover_text(
                    "Delete cached base and rendered-edit thumbnails without removing EXIF metadata, tags, or sidecar index rows",
                )
                .clicked()
            {
                result.clear_thumbnails = true;
                state.confirm_rebuild_index = false;
            }

            if state.confirm_rebuild_index {
                let confirm_btn = egui::Button::new(
                    egui::RichText::new("Confirm Rebuild").color(egui::Color32::WHITE),
                )
                .fill(egui::Color32::from_rgb(170, 55, 55));
                if ui.add(confirm_btn).clicked() {
                    result.rebuild_index = true;
                    state.confirm_rebuild_index = false;
                }
                if ui.button("Cancel").clicked() {
                    state.confirm_rebuild_index = false;
                }
            } else if ui
                .button("Rebuild Index…")
                .on_hover_text(
                    "Clear all cached metadata and thumbnails, then re-scan every library root",
                )
                .clicked()
            {
                state.confirm_rebuild_index = true;
            }
        });
        if state.confirm_rebuild_index {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "This clears the disposable index and re-scans all library roots. Sidecars and collections are untouched.",
                )
                .size(HINT_SIZE)
                .weak(),
            );
        }
    });
}

fn show_maps_tab(
    ui: &mut egui::Ui,
    inputs: &SettingsDialogInputs<'_>,
    prefs: &mut AppPreferences,
    dirty: &mut bool,
    result: &mut SettingsDialogResult,
) {
    section_heading(ui, "Maps & Tile Cache");
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(
            "Controls slippy-map tiles used in the GPS stage and Library Map view. Map tiles are the only network traffic LowLab makes.",
        )
        .size(BODY_SIZE)
        .weak(),
    );
    ui.add_space(10.0);

    settings_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Default map provider").size(SUBTITLE_SIZE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("settings-map-provider")
                    .selected_text(prefs.map_tile_provider.label())
                    .width(180.0)
                    .show_ui(ui, |ui| {
                        for provider in TileProvider::ALL {
                            if ui
                                .selectable_value(
                                    &mut prefs.map_tile_provider,
                                    provider,
                                    provider.label(),
                                )
                                .changed()
                            {
                                *dirty = true;
                            }
                        }
                    });
            });
        });
        ui.label(
            egui::RichText::new(
                "Synced live with both the GPS stage and Library → Map.",
            )
            .size(HINT_SIZE)
            .weak(),
        );

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        if ui
            .checkbox(
                &mut prefs.map_offline_mode,
                "Offline mode (use cached map tiles only)",
            )
            .changed()
        {
            *dirty = true;
        }
        ui.label(
            egui::RichText::new(
                "Disables all online tile downloads and serves previously cached tiles even past their expiration date.",
            )
            .size(HINT_SIZE)
            .weak(),
        );

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Tile cache expiration").size(SUBTITLE_SIZE));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                egui::ComboBox::from_id_salt("settings-map-ttl")
                    .selected_text(format!("{} days", prefs.map_tile_ttl_days))
                    .width(140.0)
                    .show_ui(ui, |ui| {
                        for &days in &ALLOWED_TILE_TTL_DAYS {
                            if ui
                                .selectable_value(
                                    &mut prefs.map_tile_ttl_days,
                                    days,
                                    format!("{days} days"),
                                )
                                .changed()
                            {
                                *dirty = true;
                            }
                        }
                    });
            });
        });
        ui.label(
            egui::RichText::new(
                "Cached tiles older than this are refreshed when online (stale tiles still serve as offline fallback).",
            )
            .size(HINT_SIZE)
            .weak(),
        );
    });

    ui.add_space(10.0);

    settings_card(ui, |ui| {
        ui.label(egui::RichText::new("Disk Cache").size(SUBTITLE_SIZE).strong());
        ui.add_space(6.0);
        if inputs.map_cache_busy {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(13.0));
                ui.label(
                    egui::RichText::new("Scanning map tile cache…")
                        .size(BODY_SIZE)
                        .weak(),
                );
            });
        } else if let Some(stats) = inputs.map_cache_stats {
            let size_mb = bytes_to_mib(stats.total_bytes);
            ui.label(
                egui::RichText::new(format!(
                    "{} cached {}  ·  {size_mb:.2} MiB",
                    stats.tile_count,
                    if stats.tile_count == 1 { "tile" } else { "tiles" }
                ))
                .size(BODY_SIZE),
            );
            if let Some(dir) = stats.cache_dir.as_ref() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("Location: {}", dir.display()))
                            .size(HINT_SIZE)
                            .weak(),
                    )
                    .truncate(),
                )
                .on_hover_text(dir.display().to_string());
            }
        } else {
            ui.label(
                egui::RichText::new("Map tile cache location unavailable.")
                    .size(BODY_SIZE)
                    .weak(),
            );
        }

        ui.add_space(8.0);
        ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
        let can_clear = !inputs.map_cache_busy
            && inputs
                .map_cache_stats
                .is_some_and(|stats| stats.tile_count > 0);
        if ui
            .add_enabled(can_clear, egui::Button::new("Clear Map Tile Cache"))
            .on_hover_text("Delete all cached OpenStreetMap and OpenTopoMap tiles from disk")
            .clicked()
        {
            result.clear_map_tile_cache = true;
        }
    });
}

fn show_lens_camera_tab(
    ui: &mut egui::Ui,
    state: &mut SettingsDialogState,
    inputs: &SettingsDialogInputs<'_>,
    result: &mut SettingsDialogResult,
) {
    section_heading(ui, "Lens Corrections (Lensfun XML)");
    ui.add_space(6.0);

    settings_card(ui, |ui| {
        ui.horizontal(|ui| {
            if let Some(db) = inputs.lens_db {
                let summary = if db.extra_dir_files_loaded() > 0 {
                    format!(
                        "{} lens profiles loaded ({} bundled · +{} extra XML {})",
                        db.lens_count(),
                        db.bundled_lens_count(),
                        db.extra_dir_files_loaded(),
                        if db.extra_dir_files_loaded() == 1 {
                            "file"
                        } else {
                            "files"
                        },
                    )
                } else {
                    format!(
                        "{} lens profiles loaded ({} bundled)",
                        db.lens_count(),
                        db.bundled_lens_count(),
                    )
                };
                ui.label(egui::RichText::new(summary).size(BODY_SIZE));
            } else {
                ui.add(egui::Spinner::new().size(13.0));
                ui.label(
                    egui::RichText::new("Loading Lensfun database…")
                        .size(BODY_SIZE)
                        .weak(),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(10.0, 4.0);
                if ui
                    .button("Reload Profiles")
                    .on_hover_text("Re-read bundled, standard, and additional Lensfun XML folders")
                    .clicked()
                {
                    result.reload_lensfun = true;
                }
            });
        });

        ui.add_space(10.0);
        ui.label(
            egui::RichText::new("Additional Lensfun XML directory")
                .size(SUBTITLE_SIZE)
                .strong(),
        );
        ui.label(
            egui::RichText::new(
                "Optional folder containing extra .xml Lensfun profile files. Files here extend or override the bundled database.",
            )
            .size(HINT_SIZE)
            .weak(),
        );
        ui.add_space(6.0);

        let current_lensfun_dir = inputs.preferences.lensfun_dir.as_deref();
        let mut commit = false;
        ui.horizontal(|ui| {
            let input_width = (ui.available_width() - 220.0).clamp(180.0, 440.0);
            let response = ui.add(
                egui::TextEdit::singleline(&mut state.lensfun_dir_input)
                    .hint_text("/path/to/lensfun-xml-directory")
                    .desired_width(input_width),
            );
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                commit = true;
            }
            ui.spacing_mut().button_padding = egui::vec2(10.0, 5.0);
            if ui
                .button("Browse…")
                .on_hover_text("Browse folders to pick an additional Lensfun XML directory")
                .clicked()
            {
                let start = PathBuf::from(state.lensfun_dir_input.trim());
                let seed = if start.is_dir() {
                    start
                } else if let Some(existing) = current_lensfun_dir.filter(|p| p.is_dir()) {
                    existing.to_path_buf()
                } else {
                    default_browse_dir()
                };
                state.folder_picker.open_at(seed);
            }
            if ui.button("Apply").clicked() {
                commit = true;
            }
            let can_clear =
                current_lensfun_dir.is_some() || !state.lensfun_dir_input.trim().is_empty();
            if ui
                .add_enabled(can_clear, egui::Button::new("Clear"))
                .on_hover_text("Use only the bundled and standard Lensfun profiles")
                .clicked()
            {
                state.lensfun_dir_input.clear();
                state.lensfun_dir_error = None;
                if current_lensfun_dir.is_some() {
                    result.lensfun_dir_changed = Some(None);
                    state.synced_lensfun_dir = Some(None);
                }
            }
        });

        if commit {
            match validate_lensfun_dir_input(&state.lensfun_dir_input) {
                Ok(next) => {
                    state.lensfun_dir_error = None;
                    if current_lensfun_dir != next.as_deref() {
                        result.lensfun_dir_changed = Some(next.clone());
                        state.synced_lensfun_dir = Some(next);
                    }
                }
                Err(msg) => {
                    state.lensfun_dir_error = Some(msg);
                }
            }
        }

        if let Some(error) = state.lensfun_dir_error.as_deref() {
            ui.add_space(4.0);
            ui.colored_label(egui::Color32::LIGHT_RED, egui::RichText::new(error).size(HINT_SIZE));
        }

        ui.add_space(8.0);
        egui::CollapsingHeader::new(
            egui::RichText::new("Standard search paths").size(BODY_SIZE),
        )
        .id_salt("settings-lensfun-search-paths")
        .default_open(false)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(
                    "LowLab automatically checks these directories after the bundled database (later entries override earlier ones):",
                )
                .size(HINT_SIZE)
                .weak(),
            );
            ui.add_space(4.0);
            for item in &state.search_path_statuses {
                ui.horizontal(|ui| {
                    let (badge, color) = if item.exists {
                        ("found", egui::Color32::from_rgb(120, 200, 140))
                    } else {
                        ("absent", ui.visuals().weak_text_color())
                    };
                    ui.label(egui::RichText::new(format!("[{badge}]")).size(HINT_SIZE).color(color));
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(item.path.display().to_string())
                                .size(HINT_SIZE)
                                .weak(),
                        )
                        .truncate(),
                    )
                    .on_hover_text(item.path.display().to_string());
                });
            }
        });
    });

    ui.add_space(16.0);
    section_heading(ui, "Camera Defaults (Color Profile & WB)");
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(
            "Per-camera Step 2 defaults applied automatically to unedited RAWs in Develop and Export. Ideal for dedicated full-spectrum / infrared converted camera bodies.",
        )
        .size(BODY_SIZE)
        .weak(),
    );
    ui.add_space(6.0);

    settings_card(ui, |ui| {
        if inputs.camera_defaults.is_empty() {
            ui.label(
                egui::RichText::new(
                    "No per-camera defaults configured. Create one from Develop → Step 2 → Color Profile.",
                )
                .size(BODY_SIZE)
                .weak(),
            );
        } else {
            for (idx, record) in inputs.camera_defaults.iter().enumerate() {
                if idx > 0 {
                    ui.separator();
                    ui.add_space(4.0);
                }
                let mut profile = record.color_profile;
                let mut wb_range = record.wb_range;
                let mut row_changed = false;

                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(record.display_name())
                                .size(SUBTITLE_SIZE)
                                .strong(),
                        )
                        .truncate(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().button_padding = egui::vec2(10.0, 3.0);
                        if ui
                            .button("Remove")
                            .on_hover_text(
                                "Clear default for this camera (previously edited photos keep their saved sidecar profile)",
                            )
                            .clicked()
                        {
                            result.remove_camera_default =
                                Some((record.make.clone(), record.model.clone()));
                        }

                        egui::ComboBox::from_id_salt(("settings-cam-wb", idx))
                            .selected_text(format!("{} WB", wb_range.label()))
                            .width(108.0)
                            .show_ui(ui, |ui| {
                                for choice in [WbRange::Standard, WbRange::Wide] {
                                    if ui
                                        .selectable_value(
                                            &mut wb_range,
                                            choice,
                                            format!("{} WB", choice.label()),
                                        )
                                        .changed()
                                    {
                                        row_changed = true;
                                    }
                                }
                            });

                        egui::ComboBox::from_id_salt(("settings-cam-profile", idx))
                            .selected_text(profile.label())
                            .width(114.0)
                            .show_ui(ui, |ui| {
                                for choice in
                                    [ColorProfile::CameraDefault, ColorProfile::RawSensorIdentity]
                                {
                                    if ui
                                        .selectable_value(&mut profile, choice, choice.label())
                                        .changed()
                                    {
                                        row_changed = true;
                                    }
                                }
                            });
                    });
                });

                if row_changed {
                    result.update_camera_default = Some(CameraDefaultRecord {
                        make: record.make.clone(),
                        model: record.model.clone(),
                        color_profile: profile,
                        wb_range,
                    });
                }
                ui.add_space(4.0);
            }
        }
    });
}

fn show_storage_tab(
    ui: &mut egui::Ui,
    state: &mut SettingsDialogState,
    inputs: &SettingsDialogInputs<'_>,
    result: &mut SettingsDialogResult,
) {
    section_heading(ui, "Storage & Data Folders");
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(
            "LowLab stores preferences and user preset TOMLs under your XDG config directory, and disposable caches under your XDG cache directory.",
        )
        .size(BODY_SIZE)
        .weak(),
    );
    ui.add_space(10.0);

    settings_card(ui, |ui| {
        for (idx, entry) in inputs.storage_entries.iter().enumerate() {
            if idx > 0 {
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(6.0);
            }
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(entry.label).size(SUBTITLE_SIZE).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(10.0, 3.0);
                    let enabled = entry.path.is_some();
                    if ui
                        .add_enabled(enabled, egui::Button::new("Open"))
                        .on_hover_text(if entry.is_file {
                            "Open containing folder in file manager"
                        } else if entry.create_dir_on_open {
                            "Open folder in file manager (creates directory if missing)"
                        } else {
                            "Open folder in file manager"
                        })
                        .clicked()
                    {
                        if let Some(path) = entry.path.as_ref() {
                            let target = if entry.is_file {
                                path.parent().map(Path::to_path_buf).unwrap_or_else(|| path.clone())
                            } else {
                                path.clone()
                            };
                            result.open_storage_path = Some((target, entry.create_dir_on_open));
                        }
                    }
                    if ui
                        .add_enabled(enabled, egui::Button::new("Copy Path"))
                        .on_hover_text("Copy path to clipboard")
                        .clicked()
                    {
                        if let Some(path) = entry.path.as_ref() {
                            ui.ctx().copy_text(path.display().to_string());
                            state.copied_notice = Some(format!("Copied {} path", entry.label));
                        }
                    }
                });
            });
            ui.label(egui::RichText::new(entry.description).size(HINT_SIZE).weak());
            if let Some(path) = entry.path.as_ref() {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(path.display().to_string())
                            .size(HINT_SIZE)
                            .monospace()
                            .weak(),
                    )
                    .truncate(),
                )
                .on_hover_text(path.display().to_string());
            } else {
                ui.label(egui::RichText::new("Unavailable (XDG/HOME unset)").size(HINT_SIZE).weak());
            }
        }
    });

    if let Some(notice) = state.copied_notice.as_deref() {
        ui.add_space(6.0);
        ui.label(egui::RichText::new(notice).size(HINT_SIZE).weak());
    }

    ui.add_space(12.0);
    settings_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("Reload User Presets").size(SUBTITLE_SIZE).strong());
                ui.label(
                    egui::RichText::new(
                        "Re-scan Creative Presets, IR / Filter Profiles, and Export Presets after adding or editing .toml files externally.",
                    )
                    .size(HINT_SIZE)
                    .weak(),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
                if ui.button("Reload User Presets").clicked() {
                    result.reload_user_presets = true;
                }
            });
        });
    });
}

fn show_folder_picker_modal(
    ctx: &egui::Context,
    picker: &mut FolderPickerState,
) -> Option<PathBuf> {
    if !picker.open {
        return None;
    }
    let mut chosen: Option<PathBuf> = None;
    let mut navigate_to: Option<PathBuf> = None;
    let mut close_picker = false;

    let modal = egui::Modal::new(egui::Id::new("lowlab-settings-folder-picker")).show(ctx, |ui| {
        ui.set_width(520.0);
        ui.heading("Select Lensfun XML Directory");
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Navigate to a folder containing .xml Lensfun profiles:")
                .size(BODY_SIZE)
                .weak(),
        );
        ui.add_space(6.0);

        let mut submit_path = false;
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 68.0).max(160.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut picker.path_input)
                    .hint_text("/path/to/lensfun-xml")
                    .desired_width(w),
            );
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                submit_path = true;
            }
            ui.spacing_mut().button_padding = egui::vec2(10.0, 4.0);
            if ui.button("Go").clicked() {
                submit_path = true;
            }
        });

        if submit_path {
            let candidate = PathBuf::from(picker.path_input.trim());
            if candidate.is_dir() {
                navigate_to = Some(candidate);
            } else {
                picker.error = Some("Directory does not exist or is not readable.".to_string());
            }
        }

        if let Some(err) = picker.error.as_deref() {
            ui.add_space(2.0);
            ui.colored_label(
                egui::Color32::LIGHT_RED,
                egui::RichText::new(err).size(HINT_SIZE),
            );
        }

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            let parent = picker.current_dir.parent().map(Path::to_path_buf);
            ui.spacing_mut().button_padding = egui::vec2(10.0, 3.0);
            if ui
                .add_enabled(parent.is_some(), egui::Button::new("Up"))
                .on_hover_text("Go to parent directory")
                .clicked()
            {
                navigate_to = parent;
            }
            ui.add(
                egui::Label::new(
                    egui::RichText::new(picker.current_dir.display().to_string())
                        .size(HINT_SIZE)
                        .weak(),
                )
                .truncate(),
            );
        });
        ui.add_space(4.0);

        egui::ScrollArea::vertical()
            .id_salt("settings-folder-picker-list")
            .max_height(240.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if picker.subdirs.is_empty() {
                    ui.label(
                        egui::RichText::new("No subfolders in this directory.")
                            .size(HINT_SIZE)
                            .weak(),
                    );
                    return;
                }
                let tint = ui.visuals().text_color();
                for (name, path) in &picker.subdirs {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add(icons::chevron_icon(Chevron::Right, 13.0, tint));
                        let resp = ui
                            .add(
                                egui::Button::selectable(
                                    false,
                                    egui::RichText::new(format!("{name}/")).size(BODY_SIZE),
                                )
                                .truncate(),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() {
                            navigate_to = Some(path.clone());
                        }
                    });
                }
            });

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(6.0);

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
            if ui.button("Select This Folder").clicked() {
                if picker.current_dir.is_dir() {
                    chosen = Some(picker.current_dir.clone());
                    close_picker = true;
                } else {
                    picker.error = Some("Current directory is not readable.".to_string());
                }
            }
            if ui.button("Cancel").clicked() {
                close_picker = true;
            }
        });
    });

    if let Some(dir) = navigate_to {
        picker.navigate(dir);
    }
    if close_picker || modal.should_close() {
        picker.open = false;
    }
    chosen
}

fn section_heading(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(SECTION_TITLE_SIZE).strong());
}

fn settings_card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::symmetric(12, 10))
        .corner_radius(6.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn preview_cap_label(px: u32) -> &'static str {
    match px {
        1600 => "1600 px (Fast)",
        3072 => "3072 px (Sharp)",
        _ => "2048 px (Balanced)",
    }
}

fn format_mib_limit(mib: u32) -> String {
    if mib >= 1024 && mib.is_multiple_of(1024) {
        format!("{} GiB", mib / 1024)
    } else {
        format!("{mib} MiB")
    }
}

fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn validate_lensfun_dir_input(raw: &str) -> Result<Option<PathBuf>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let candidate = PathBuf::from(trimmed);
    if candidate.is_dir() {
        Ok(Some(candidate))
    } else {
        Err("Directory does not exist or is not readable.".to_string())
    }
}

fn list_subdirectories(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            dirs.push((name, entry.path()));
        }
    }
    dirs.sort_by_key(|(name, _)| name.to_lowercase());
    dirs
}

fn default_browse_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_tabs_resets_transient_confirmations() {
        let mut state = SettingsDialogState::default();
        assert_eq!(state.active_tab(), SettingsTab::General);
        state.confirm_reset_prefs = true;
        state.confirm_rebuild_index = true;
        state.copied_notice = Some("Copied".to_string());

        state.select_tab(SettingsTab::Maps);
        assert_eq!(state.active_tab(), SettingsTab::Maps);
        assert!(!state.confirm_reset_prefs);
        assert!(!state.confirm_rebuild_index);
        assert!(state.copied_notice.is_none());
    }

    #[test]
    fn validates_lensfun_directory_input_cleanly() {
        assert_eq!(validate_lensfun_dir_input("   ").unwrap(), None);
        let temp = std::env::temp_dir();
        assert_eq!(
            validate_lensfun_dir_input(&temp.display().to_string()).unwrap(),
            Some(temp)
        );
        assert!(validate_lensfun_dir_input("/definitely/nonexistent/lowlab/lensfun").is_err());
    }

    #[test]
    fn formats_cache_limits_and_preview_labels() {
        assert_eq!(format_mib_limit(256), "256 MiB");
        assert_eq!(format_mib_limit(512), "512 MiB");
        assert_eq!(format_mib_limit(1024), "1 GiB");
        assert_eq!(format_mib_limit(2048), "2 GiB");
        assert_eq!(preview_cap_label(1600), "1600 px (Fast)");
        assert_eq!(preview_cap_label(2048), "2048 px (Balanced)");
        assert_eq!(preview_cap_label(3072), "3072 px (Sharp)");
    }
}
