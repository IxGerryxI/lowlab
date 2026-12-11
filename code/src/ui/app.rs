//! Top-level egui application shell.
//!
//! Responsibilities (AGENTS.md): orchestrate state changes and rendering
//! only. All heavy work runs on worker threads (`crate::core`); image
//! processing never happens here; textures are uploaded only when image
//! content changed.
//!
//! Layout: header (name / tabs / settings cog) at the top, a footer status
//! line at the bottom, Library navigation on the left, a right sidebar
//! with the selected file's metadata (file-system block, plus camera and
//! GPS sections once the RAW is decoded), and the viewport plus its info
//! line in the center.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui;
use uuid::Uuid;

use crate::core::export::{
    plan_export, run_export, summarize_export, ExportContext, ExportDestination,
    ExportFinishedDestination, ExportHandle, ExportUpdate,
};
use crate::core::export_presets::{self, ExportPresetDefinition};
use crate::core::import_history::{
    current_unix_secs, prune_entries_in_memory, select_recent_imports, ImportHistoryEntry,
};
use crate::core::loader::{self, ImageMetadata, LoadedContent, RawMetadata};
use crate::core::preset_worker::{PresetUpdate, PresetWorker};
use crate::core::presets::{self, PresetDefinition};
use crate::core::settings::{AppPreferences, SettingsUpdate, SettingsWorker};
use crate::core::sidecar::ImageSidecar;
use crate::core::sidecar_worker::{SidecarUpdate, SidecarWorker};
use crate::core::{AppState, LoadStatus, PollOutcome, PresetThumbJob, RenderMode};
use crate::ui::crop_overlay::{self, CropOverlayState};
use crate::ui::develop::{
    self, ColorGradingUiState, DevelopUiResult, ExposureWbUiState, MasksUiState, TechnicalContext,
    TechnicalTool, TechnicalUiState,
};
use crate::ui::export_dialog::{
    self, ExportDialogAction, ExportDialogState, ExportInitialSettings, ExportStartRequest,
};
use crate::ui::file_info::{self, FileInfo};
use crate::ui::filmstrip::{self, FilmstripState};
use crate::ui::header::{self, MainTab};
use crate::ui::histogram;
use crate::ui::import_dialog::{self, ImportDialogState};
use crate::ui::library::{LibraryAction, LibraryState};
use crate::ui::mask_overlay::{self, MaskOverlaySettings, MaskOverlayState};
use crate::ui::preset_dialog::{self, PresetDialogState};
use crate::ui::settings::{self, SettingsDialogState};
use crate::ui::sidebar::{self, ExportButtonProgress, SidebarAction, SidebarState};
use crate::ui::sidecar_controls::{self, SidecarUiResult};
use crate::ui::spot_overlay::{self, SpotOverlayState, SpotToolSettings};
use crate::ui::viewport::ViewportState;
use crate::ui::wb_overlay;
use crate::ui::workflow_bar::{self, DevelopStep};

/// Shell panel sizes.
const HEADER_HEIGHT: f32 = 42.0;
const FOOTER_HEIGHT: f32 = 24.0;
const LEFT_SIDEBAR_DEFAULT_WIDTH: f32 = 240.0;
const LEFT_SIDEBAR_MIN_WIDTH: f32 = 180.0;
const RIGHT_SIDEBAR_DEFAULT_WIDTH: f32 = 310.0;
const RIGHT_SIDEBAR_MIN_WIDTH: f32 = 240.0;

pub struct LowLabApp {
    state: AppState,
    viewport: ViewportState,
    /// Retained across frames; content is replaced only on new images
    /// (AGENTS.md memory rules).
    texture: Option<egui::TextureHandle>,
    /// `content_generation` of the image currently uploaded to `texture`.
    uploaded_generation: u64,
    /// Retained Step 4 translucent red mask overlay texture; replaced only on
    /// `mask_overlay_generation` changes and dropped when leaving Step 4.
    mask_overlay_texture: Option<(Uuid, egui::TextureHandle)>,
    uploaded_mask_overlay_generation: u64,
    /// CLI file argument, dispatched exactly once on the first frame.
    initial_file: Option<PathBuf>,
    active_tab: MainTab,
    develop_step: DevelopStep,
    tech_ui: TechnicalUiState,
    wb_ui: ExposureWbUiState,
    color_ui: ColorGradingUiState,
    masks_ui: MasksUiState,
    crop_overlay: CropOverlayState,
    spot_overlay: SpotOverlayState,
    mask_overlay: MaskOverlayState,
    preset_worker: Option<PresetWorker>,
    presets: Vec<PresetDefinition>,
    export_presets: Vec<ExportPresetDefinition>,
    preset_dialog: PresetDialogState,
    wb_sample_in_flight: bool,
    settings_open: bool,
    settings_dialog: SettingsDialogState,
    settings_worker: Option<SettingsWorker>,
    preferences: AppPreferences,
    import_history: Vec<ImportHistoryEntry>,
    recent_import_files: Vec<PathBuf>,
    recent_imports_next_expiry: Option<i64>,
    settings_error: Option<String>,
    sidecar_worker: Option<SidecarWorker>,
    sidecar_generation: u64,
    active_sidecar: Option<ActiveSidecar>,
    sidebar: SidebarState,
    library: LibraryState,
    filmstrip: FilmstripState,
    /// Metadata of the currently selected file, snapshotted at selection
    /// time for the right sidebar.
    file_info: Option<FileInfo>,
    /// The import dialog; `Some` while open. Dropped on close, taking its
    /// thumbnails, workers, and textures along.
    import: Option<ImportDialogState>,
    /// The export dialog; `Some` while open. Dropped immediately on close or
    /// when export starts so its thumbnails and worker are freed at once.
    export_dialog: Option<ExportDialogState>,
    /// Background full-resolution export job currently running, rendered as a
    /// progress bar inside the disabled sidebar Export button.
    export_job: Option<RunningExport>,
    /// One-line status summary (import/export/WB/errors), shown in the footer.
    footer_message: Option<String>,
}

struct RunningExport {
    done: usize,
    total: usize,
    current_file: String,
    handle: ExportHandle,
}

struct ActiveSidecar {
    path: PathBuf,
    generation: u64,
    state: ActiveSidecarState,
}

enum ActiveSidecarState {
    Loading,
    Ready {
        sidecar: ImageSidecar,
        exists: bool,
        save_error: Option<String>,
    },
    Failed(String),
}

impl LowLabApp {
    pub fn new(
        state: AppState,
        initial_file: Option<PathBuf>,
        ctx: egui::Context,
        settings_worker: Option<SettingsWorker>,
        preferences: AppPreferences,
        import_history: Vec<ImportHistoryEntry>,
        settings_error: Option<String>,
    ) -> Self {
        egui_extras::install_image_loaders(&ctx);
        ctx.all_styles_mut(|style| {
            style.spacing.button_padding = egui::vec2(16.0, 8.0);
            style.visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
        });
        let initial_recent = select_recent_imports(&import_history, current_unix_secs());
        let mut sidebar = SidebarState::new(
            ctx.clone(),
            preferences.library_roots.clone(),
            preferences.folders_only,
        );
        sidebar.set_recent_imports(initial_recent.files.clone());
        let library = LibraryState::new(
            preferences.include_subfolders,
            preferences.separate_by_folder,
            preferences.show_only_images,
            preferences.library_sort,
        );
        let sidecar_wake_ctx = ctx.clone();
        let sidecar_worker = match SidecarWorker::spawn_with_wake(move || {
            sidecar_wake_ctx.request_repaint();
        }) {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("[lowlab] sidecar worker unavailable: {error}");
                None
            }
        };
        let sidecar_error = sidecar_worker
            .is_none()
            .then(|| "Sidecar worker unavailable".to_string());
        let preset_worker = match PresetWorker::spawn() {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("[lowlab] preset worker unavailable: {error}");
                None
            }
        };
        Self {
            state,
            viewport: ViewportState::new(),
            texture: None,
            uploaded_generation: 0,
            mask_overlay_texture: None,
            uploaded_mask_overlay_generation: 0,
            initial_file,
            active_tab: MainTab::Library,
            develop_step: DevelopStep::DEFAULT_ACTIVE,
            tech_ui: TechnicalUiState::default(),
            wb_ui: ExposureWbUiState::default(),
            color_ui: ColorGradingUiState::default(),
            masks_ui: MasksUiState::default(),
            crop_overlay: CropOverlayState::default(),
            spot_overlay: SpotOverlayState::default(),
            mask_overlay: MaskOverlayState::default(),
            preset_worker,
            presets: presets::builtin_presets(),
            export_presets: export_presets::builtin_export_presets(),
            preset_dialog: PresetDialogState::default(),
            wb_sample_in_flight: false,
            settings_open: false,
            settings_dialog: SettingsDialogState::default(),
            sidebar,
            library,
            filmstrip: FilmstripState::new(),
            settings_worker,
            preferences,
            import_history,
            recent_import_files: initial_recent.files,
            recent_imports_next_expiry: initial_recent.next_expiry_at,
            sidecar_worker,
            sidecar_generation: 0,
            active_sidecar: None,
            footer_message: settings_error.clone().or(sidecar_error),
            settings_error,
            file_info: None,
            import: None,
            export_dialog: None,
            export_job: None,
        }
    }
}

impl eframe::App for LowLabApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.dispatch_initial_file();

        match self.state.poll_worker() {
            PollOutcome::NewImage | PollOutcome::PreviewUpdated { size_changed: true } => {
                self.viewport.notify_new_image();
            }
            PollOutcome::PreviewUpdated {
                size_changed: false,
            }
            | PollOutcome::None => {}
        }
        if let Some(sample) = self.state.take_wb_sample() {
            self.wb_sample_in_flight = false;
            let mut applied = false;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == sample.path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        edit.adjustments.normalization.wb_custom_mul = Some(sample.multipliers);
                        edit.adjustments.normalization.wb_temperature = 0.0;
                        edit.adjustments.normalization.wb_tint = 0.0;
                        applied = true;
                    }
                }
            }
            if applied {
                self.dispatch_active_render(RenderMode::Final);
                self.save_active_sidecar();
                self.footer_message = Some(format!(
                    "WB sampled · R {:.2} · G {:.2} · B {:.2} (linear {:.3}, {:.3}, {:.3})",
                    sample.multipliers[0],
                    sample.multipliers[1],
                    sample.multipliers[2],
                    sample.sampled_rgb[0],
                    sample.sampled_rgb[1],
                    sample.sampled_rgb[2],
                ));
                ctx.request_repaint();
            }
        }
        self.upload_texture_if_needed(ctx);
        self.upload_mask_overlay_texture_if_needed(ctx);
        for thumb in self.state.drain_preset_thumbs() {
            if self.preset_dialog.image_path.as_deref() == Some(thumb.path.as_path()) {
                self.preset_dialog.insert_thumb(
                    ctx,
                    thumb.preset_id,
                    &thumb.preview_rgb,
                    thumb.preview_size,
                );
                ctx.request_repaint();
            }
        }
        self.library.poll(ctx);
        self.poll_sidecars(ctx);
        self.poll_presets(ctx);
        if let Some(worker) = self.settings_worker.as_ref() {
            for update in worker.drain_updates() {
                let SettingsUpdate::SaveFailed(error) = update;
                self.settings_error = Some(error.clone());
                self.footer_message = Some(format!("Settings were not saved: {error}"));
            }
        }

        // Import dialog workers (thumbnails + import progress): drained
        // per frame without blocking; summaries land in the footer and
        // close the dialog.
        if let Some(dialog) = self.import.as_mut() {
            if let Some(completion) = dialog.poll(ctx) {
                self.import = None;
                self.footer_message = Some(completion.summary);
                if !completion.imported_paths.is_empty() {
                    self.record_completed_import(completion.imported_paths, ctx);
                }
            }
        }
        self.expire_recent_imports_if_due(ctx);

        // Export dialog thumbnail/mount worker while open.
        if let Some(dialog) = self.export_dialog.as_mut() {
            dialog.poll(ctx);
        }

        // Background export job (runs after the dialog closes); drains
        // progress non-blockingly and clears when finished.
        self.poll_export_job(ctx);
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let previous_tab = self.active_tab;
        egui::Panel::top("header")
            .exact_size(HEADER_HEIGHT)
            .resizable(false)
            .show(root_ui, |ui| {
                header::show(ui, &mut self.active_tab, &mut self.settings_open);
            });
        if previous_tab != self.active_tab {
            if self.active_tab == MainTab::Develop {
                self.develop_step = DevelopStep::DEFAULT_ACTIVE;
                self.exit_technical_tools(false);
                self.wb_ui.wb_pipette_active = false;
                self.exit_masks_overlay();
                self.ensure_selected_file_opened();
            } else {
                self.exit_technical_tools(true);
                self.wb_ui.wb_pipette_active = false;
                self.exit_masks_overlay();
                self.cancel_presets_dialog_if_open();
            }
        }

        egui::Panel::bottom("footer")
            .exact_size(FOOTER_HEIGHT)
            .resizable(false)
            .show(root_ui, |ui| {
                if let Some(message) = self.footer_message.as_ref() {
                    ui.label(egui::RichText::new(message).weak().small());
                }
            });

        let mut sidebar_action = None;
        egui::Panel::left("sidebar-left")
            .default_size(LEFT_SIDEBAR_DEFAULT_WIDTH)
            .min_size(LEFT_SIDEBAR_MIN_WIDTH)
            .resizable(true)
            .show(root_ui, |ui| {
                let export_progress = self.export_job.as_ref().map(|job| ExportButtonProgress {
                    done: job.done,
                    total: job.total,
                    current_file: &job.current_file,
                });
                sidebar_action = sidebar::show(ui, &mut self.sidebar, export_progress);
            });
        match sidebar_action {
            Some(SidebarAction::OpenFile(path)) => {
                self.open_file(path);
            }
            Some(SidebarAction::OpenRecentFile(path)) => {
                self.sidebar.select_recent_imports();
                if !self.library.is_recent_imports() {
                    self.library
                        .request_recent_imports(self.recent_import_files.clone());
                }
                self.open_file(path);
            }
            Some(SidebarAction::NavigateFolder(path)) => {
                self.active_tab = MainTab::Library;
                self.library.request_folder(path);
            }
            Some(SidebarAction::NavigateRecentImports) => {
                self.active_tab = MainTab::Library;
                self.library
                    .request_recent_imports(self.recent_import_files.clone());
            }
            Some(SidebarAction::ShowInFileManager(path)) => {
                open_in_file_manager(&path);
            }
            Some(SidebarAction::OpenImport) => {
                self.import = Some(ImportDialogState::open(
                    self.sidebar.roots(),
                    self.preferences.import_mode,
                    root_ui.ctx().clone(),
                ));
            }
            Some(SidebarAction::OpenExport) if self.export_job.is_none() => {
                self.open_export_dialog(root_ui.ctx());
            }
            Some(SidebarAction::OpenExport) | None => {}
        }

        let embedded_rating = self
            .current_image_metadata()
            .and_then(|metadata| metadata.rating);
        let develop_active_path = (self.active_tab == MainTab::Develop).then(|| {
            self.file_info
                .as_ref()
                .map(|info| info.path.clone())
                .or_else(|| self.state.current().map(|c| c.path().to_path_buf()))
        });
        let develop_active_path = develop_active_path.flatten();
        let develop_is_raw = develop_active_path
            .as_deref()
            .is_some_and(loader::is_raw_path);
        let mut sidecar_result = SidecarUiResult::default();
        let mut develop_result = DevelopUiResult::default();
        egui::Panel::right("sidebar-right")
            .default_size(RIGHT_SIDEBAR_DEFAULT_WIDTH)
            .min_size(RIGHT_SIDEBAR_MIN_WIDTH)
            .resizable(true)
            .show(root_ui, |ui| {
                if self.active_tab == MainTab::Develop {
                    let current_histogram = self.state.current().map(|current| current.histogram());
                    histogram::show(ui, current_histogram);
                    ui.separator();

                    // Pinned bottom Back / Next bar inside the Develop right
                    // sidebar, declared before the ScrollArea so it stays fixed
                    // over/outside scrolling sliders (matching sidebar.rs's
                    // pinned Import bar).
                    let mut step_nav_selected = None;
                    if develop_is_raw {
                        egui::Panel::bottom("develop-step-nav")
                            .exact_size(develop::STEP_NAV_BAR_HEIGHT)
                            .resizable(false)
                            .show(ui, |ui| {
                                step_nav_selected =
                                    develop::show_step_nav_bar(ui, self.develop_step);
                            });
                    }
                    if let Some(step) = step_nav_selected {
                        if step != self.develop_step {
                            let previous = self.develop_step;
                            self.develop_step = step;
                            self.on_develop_step_changed(previous);
                        }
                    }
                }
                ui.scope(|ui| {
                    // Solid scrollbar reserves its own gutter so it never
                    // overlaps sliders or editable numeric inputs.
                    ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 0,
                                    right: 6,
                                    top: 0,
                                    bottom: 4,
                                })
                                .show(ui, |ui| match self.active_tab {
                                    MainTab::Library => {
                                        file_info::show(
                                            ui,
                                            &self.file_info,
                                            self.current_image_metadata(),
                                            self.current_raw_metadata(),
                                        );
                                        let selected_image_path =
                                            self.file_info.as_ref().map(|info| info.path.clone());
                                        if let Some(path) = selected_image_path {
                                            if loader::is_importable_image(&path) {
                                                sidecar_result = self.show_sidecar_controls(
                                                    ui,
                                                    &path,
                                                    embedded_rating,
                                                );
                                            }
                                        }
                                    }
                                    MainTab::Develop => {
                                        develop_result = self.show_develop_controls(
                                            ui,
                                            develop_active_path.as_deref(),
                                        );
                                    }
                                });
                        });
                });
            });
        self.handle_develop_ui_result(develop_result);
        self.handle_sidecar_ui_result(sidecar_result);

        let mut library_action = None;
        egui::CentralPanel::default().show(root_ui, |ui| {
            library_action = self.main_area(ui);
        });
        match library_action {
            Some(LibraryAction::SelectFile(path)) => self.select_library_file(path),
            Some(LibraryAction::OpenFile(path)) => self.open_file(path),
            None => {}
        }

        if self.settings_open {
            let settings_res = settings::show(
                root_ui.ctx(),
                &mut self.settings_open,
                &mut self.settings_dialog,
                self.preferences.lensfun_dir.as_deref(),
                self.state.lens_db().map(std::sync::Arc::as_ref),
            );
            if let Some(next_dir) = settings_res.lensfun_dir_changed {
                self.preferences.lensfun_dir = next_dir.clone();
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.save(self.preferences.clone());
                }
                self.state.reload_lens_db(next_dir);
                if self.active_tab == MainTab::Develop {
                    let mode = self.active_render_mode();
                    self.dispatch_active_render(mode);
                }
            }
        }

        let mut close_import = false;
        if let Some(dialog) = self.import.as_mut() {
            close_import = import_dialog::show(root_ui.ctx(), dialog);
            self.preferences.import_mode = dialog.mode();
        }
        if close_import {
            self.import = None;
        }

        let export_action = match self.export_dialog.as_mut() {
            Some(dialog) => export_dialog::show(root_ui.ctx(), dialog, &self.export_presets),
            None => ExportDialogAction::None,
        };
        match export_action {
            ExportDialogAction::None => {}
            ExportDialogAction::Cancel => {
                self.export_dialog = None;
            }
            ExportDialogAction::StartExport(request) => {
                self.export_dialog = None;
                self.start_export(request, root_ui.ctx());
            }
            ExportDialogAction::SavePreset {
                name,
                values,
                existing,
            } => {
                if let Some(worker) = self.preset_worker.as_ref() {
                    worker.save_export_preset(name, values, existing);
                } else if let Some(dialog) = self.export_dialog.as_mut() {
                    dialog.set_preset_error("Preset worker unavailable".to_string());
                }
            }
            ExportDialogAction::DeletePreset { id, path } => {
                if let Some(worker) = self.preset_worker.as_ref() {
                    worker.delete_export_preset(id, path);
                } else if let Some(dialog) = self.export_dialog.as_mut() {
                    dialog.set_preset_error("Preset worker unavailable".to_string());
                }
            }
        }

        self.show_presets_modal(root_ui.ctx());

        self.persist_preferences();

        if matches!(self.state.status(), LoadStatus::Loading { .. })
            || self.state.is_rendering()
            || self.wb_sample_in_flight
            || self.state.has_preset_thumbs_in_flight()
            || self.state.lens_db().is_none()
            || self.library.is_loading()
            || self.import.is_some()
            || self.export_dialog.is_some()
        {
            // Pending decodes, live slider renders, and dialog-driven updates
            // need the loop to keep running.
            root_ui.ctx().request_repaint();
        } else if self.export_job.is_some() || self.library.has_pending_deletes() {
            // Background export & trash wake the UI via callback on each update;
            // a gentle fallback timer catches unexpected worker exits without busy-spin.
            root_ui
                .ctx()
                .request_repaint_after(Duration::from_millis(250));
        } else if let Some(expiry) = self.recent_imports_next_expiry {
            let remaining_secs = expiry.saturating_sub(current_unix_secs()).max(1) as u64;
            root_ui
                .ctx()
                .request_repaint_after(Duration::from_secs(remaining_secs.min(3_600)));
        }
    }
}

impl LowLabApp {
    fn record_completed_import(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let batch_id = Uuid::new_v4().to_string();
        let imported_at = current_unix_secs();
        if let Some(worker) = self.settings_worker.as_ref() {
            worker.record_import(batch_id.clone(), imported_at, paths.clone());
        }
        for path in paths {
            self.import_history.push(ImportHistoryEntry {
                batch_id: batch_id.clone(),
                path,
                imported_at,
            });
        }
        prune_entries_in_memory(&mut self.import_history, imported_at);
        self.refresh_recent_imports(imported_at, true);
        ctx.request_repaint();
    }

    fn expire_recent_imports_if_due(&mut self, ctx: &egui::Context) {
        let Some(expiry) = self.recent_imports_next_expiry else {
            return;
        };
        let now = current_unix_secs();
        if now < expiry {
            return;
        }
        prune_entries_in_memory(&mut self.import_history, now);
        if let Some(worker) = self.settings_worker.as_ref() {
            worker.prune_import_history(now);
        }
        self.refresh_recent_imports(now, true);
        ctx.request_repaint();
    }

    fn remove_deleted_recent_imports(&mut self, deleted: Vec<PathBuf>) {
        let before = self.import_history.len();
        self.import_history
            .retain(|entry| !deleted.contains(&entry.path));
        if let Some(worker) = self.settings_worker.as_ref() {
            worker.remove_imported_paths(deleted);
        }
        if self.import_history.len() != before {
            self.refresh_recent_imports(current_unix_secs(), false);
        }
    }

    fn refresh_recent_imports(&mut self, now_secs: i64, refresh_library_if_active: bool) {
        let selection = select_recent_imports(&self.import_history, now_secs);
        self.recent_import_files = selection.files;
        self.recent_imports_next_expiry = selection.next_expiry_at;
        self.sidebar
            .set_recent_imports(self.recent_import_files.clone());
        if refresh_library_if_active && self.library.is_recent_imports() {
            self.library
                .request_recent_imports(self.recent_import_files.clone());
        }
    }

    fn open_export_dialog(&mut self, ctx: &egui::Context) {
        let initial_folder = self
            .library
            .folder()
            .map(Path::to_path_buf)
            .or_else(|| self.sidebar.selected_folder().map(Path::to_path_buf))
            .or_else(|| {
                self.file_info
                    .as_ref()
                    .and_then(|info| info.path.parent())
                    .map(Path::to_path_buf)
            })
            .or_else(|| self.sidebar.roots().first().cloned());
        let initial_selected = self
            .file_info
            .as_ref()
            .map(|info| info.path.clone())
            .or_else(|| self.state.current().map(|c| c.path().to_path_buf()))
            .filter(|path| loader::is_importable_image(path));
        self.export_dialog = Some(ExportDialogState::open(
            self.sidebar.roots(),
            initial_folder,
            initial_selected,
            ExportInitialSettings {
                dest_dir: self.preferences.export_dir.clone(),
                same_as_original: self.preferences.export_same_as_original,
                jpeg_quality: self.preferences.export_quality,
                max_long_edge: self.preferences.export_max_long_edge,
                dpi: self.preferences.export_dpi,
                remove_metadata: self.preferences.export_remove_metadata,
                remove_gps: self.preferences.export_remove_gps,
                collision: self.preferences.export_collision,
            },
            ctx.clone(),
        ));
    }

    fn start_export(&mut self, request: ExportStartRequest, ctx: &egui::Context) {
        let (next_dir, next_same_as_original) = match &request.settings.destination {
            ExportDestination::Folder { path } => (Some(path.clone()), false),
            ExportDestination::SameAsOriginal => (self.preferences.export_dir.clone(), true),
        };
        let next_quality = request.settings.clamped_quality();
        let next_max_long_edge = request.settings.clamped_max_long_edge();
        let next_dpi = request.settings.clamped_dpi();
        let next_remove_metadata = request.settings.remove_metadata;
        let next_remove_gps = request.settings.remove_gps;
        let next_collision = request.settings.collision;
        if self.preferences.export_dir != next_dir
            || self.preferences.export_same_as_original != next_same_as_original
            || self.preferences.export_quality != next_quality
            || self.preferences.export_max_long_edge != next_max_long_edge
            || self.preferences.export_dpi != next_dpi
            || self.preferences.export_remove_metadata != next_remove_metadata
            || self.preferences.export_remove_gps != next_remove_gps
            || self.preferences.export_collision != next_collision
        {
            self.preferences.export_dir = next_dir;
            self.preferences.export_same_as_original = next_same_as_original;
            self.preferences.export_quality = next_quality;
            self.preferences.export_max_long_edge = next_max_long_edge;
            self.preferences.export_dpi = next_dpi;
            self.preferences.export_remove_metadata = next_remove_metadata;
            self.preferences.export_remove_gps = next_remove_gps;
            self.preferences.export_collision = next_collision;
            if let Some(worker) = self.settings_worker.as_ref() {
                worker.save(self.preferences.clone());
            }
        }

        let plan = plan_export(&request.files, &request.settings);
        let total = plan.jobs.len();
        if total == 0 {
            let summary_dest = match request.settings.single_destination_folder().ok().flatten() {
                Some(path) => Some(ExportFinishedDestination::Single(path)),
                None => Some(ExportFinishedDestination::OriginalFolders {
                    subfolder: request
                        .settings
                        .validated_subfolder()
                        .ok()
                        .flatten()
                        .map(str::to_string),
                }),
            };
            self.footer_message = Some(summarize_export(
                0,
                plan.skipped.len(),
                0,
                summary_dest.as_ref(),
            ));
            return;
        }

        let mut in_memory_adjustments = HashMap::new();
        if let Some(active) = self.active_sidecar.as_ref() {
            if let ActiveSidecarState::Ready { sidecar, .. } = &active.state {
                if let Some(edit) = sidecar.active_edit() {
                    in_memory_adjustments.insert(active.path.clone(), edit.adjustments.clone());
                }
            }
        }
        let context = ExportContext {
            lens_db: self.state.lens_db().cloned(),
            lensfun_extra_dir: self.preferences.lensfun_dir.clone(),
            in_memory_adjustments,
        };
        let wake_ctx = ctx.clone();
        match run_export(plan, request.settings, context, move || {
            wake_ctx.request_repaint();
        }) {
            Ok(handle) => {
                self.export_job = Some(RunningExport {
                    done: 0,
                    total,
                    current_file: String::new(),
                    handle,
                });
                ctx.request_repaint();
            }
            Err(error) => {
                self.footer_message = Some(format!("Could not start export: {error}"));
            }
        }
    }

    fn poll_export_job(&mut self, ctx: &egui::Context) {
        let Some(job) = self.export_job.as_mut() else {
            return;
        };
        let mut finished_summary = None;
        for update in job.handle.drain_updates() {
            match update {
                ExportUpdate::Progress {
                    done,
                    total,
                    current_file,
                } => {
                    job.done = done;
                    job.total = total;
                    job.current_file = current_file;
                    ctx.request_repaint();
                }
                ExportUpdate::Finished {
                    exported,
                    skipped,
                    failed,
                    destination,
                } => {
                    finished_summary = Some(summarize_export(
                        exported,
                        skipped,
                        failed,
                        destination.as_ref(),
                    ));
                }
            }
        }
        if let Some(summary) = finished_summary {
            self.export_job = None;
            self.footer_message = Some(summary);
            ctx.request_repaint();
        } else if job.handle.is_finished() {
            self.export_job = None;
            self.footer_message = Some("Export stopped unexpectedly".to_string());
            ctx.request_repaint();
        }
    }

    fn persist_preferences(&mut self) {
        let (include_subfolders, separate_by_folder, show_only_images, library_sort) =
            self.library.persistent_settings();
        let preferences = AppPreferences {
            library_roots: self.sidebar.roots().to_vec(),
            folders_only: self.sidebar.folders_only(),
            include_subfolders,
            separate_by_folder,
            show_only_images,
            import_mode: self.preferences.import_mode,
            library_sort,
            lensfun_dir: self.preferences.lensfun_dir.clone(),
            export_dir: self.preferences.export_dir.clone(),
            export_same_as_original: self.preferences.export_same_as_original,
            export_quality: self.preferences.export_quality,
            export_max_long_edge: self.preferences.export_max_long_edge,
            export_dpi: self.preferences.export_dpi,
            export_remove_metadata: self.preferences.export_remove_metadata,
            export_remove_gps: self.preferences.export_remove_gps,
            export_collision: self.preferences.export_collision,
        };
        if preferences != self.preferences {
            self.preferences = preferences.clone();
            if let Some(worker) = self.settings_worker.as_ref() {
                worker.save(preferences);
            } else if self.settings_error.is_none() {
                self.settings_error = Some("Settings database is unavailable".to_string());
                self.footer_message = self.settings_error.clone();
            }
        }
    }

    fn current_image_metadata(&self) -> Option<&ImageMetadata> {
        let info = self.file_info.as_ref()?;
        let from_loaded = self.state.current().and_then(|current| match &current.content {
            LoadedContent::Raw { path, metadata, .. } => {
                (path == &info.path).then_some(&metadata.image)
            }
            LoadedContent::Display(image) => (image.path == info.path).then_some(&image.metadata),
        });
        let metadata = from_loaded.or_else(|| self.library.image_metadata(&info.path))?;
        metadata.has_displayable_info().then_some(metadata)
    }

    fn current_raw_metadata(&self) -> Option<&RawMetadata> {
        let info = self.file_info.as_ref()?;
        let current = self.state.current()?;
        match &current.content {
            LoadedContent::Raw { path, metadata, .. } if path == &info.path => Some(metadata),
            _ => None,
        }
    }

    fn ensure_selected_file_opened(&mut self) {
        let Some(path) = self.file_info.as_ref().map(|info| info.path.clone()) else {
            return;
        };
        if !loader::is_importable_image(&path) {
            return;
        }
        if self.state.requested_path() != Some(path.as_path()) {
            self.open_file(path);
        }
    }

    fn select_library_file(&mut self, path: PathBuf) {
        self.file_info = FileInfo::from_path(&path);
        self.sidebar.select_file(path.clone());
        let already_active = self
            .active_sidecar
            .as_ref()
            .is_some_and(|active| active.path == path);
        if !already_active {
            self.load_sidecar(&path);
        }
    }

    fn open_file(&mut self, path: PathBuf) {
        let entering_develop = self.active_tab != MainTab::Develop;
        self.active_tab = MainTab::Develop;
        if entering_develop {
            self.develop_step = DevelopStep::DEFAULT_ACTIVE;
        }
        self.exit_technical_tools(false);
        self.wb_ui.wb_pipette_active = false;
        self.wb_sample_in_flight = false;
        self.masks_ui.reset_selection();
        self.exit_masks_overlay();
        self.cancel_presets_dialog_if_open();
        self.file_info = FileInfo::from_path(&path);
        self.sidebar.select_file(path.clone());
        self.library.ensure_folder_for_file(&path);

        // Reuse already-loaded sidecar adjustments when opening a file that
        // was selected in Library first, avoiding an extra render pass.
        let ready_adjustments = self
            .active_sidecar
            .as_ref()
            .filter(|active| active.path == path)
            .and_then(|active| match &active.state {
                ActiveSidecarState::Ready { sidecar, .. } => sidecar
                    .active_edit()
                    .map(|edit| edit.adjustments.clone()),
                _ => None,
            });

        if let Some(adjustments) = ready_adjustments {
            self.state.open_file_with_adjustments(path, adjustments);
        } else {
            self.load_sidecar(&path);
            self.state.open_file(path);
        }
    }

    fn load_sidecar(&mut self, path: &Path) {
        self.sidecar_generation = self.sidecar_generation.wrapping_add(1);
        if !loader::is_importable_image(path) {
            self.active_sidecar = None;
            return;
        }
        let generation = self.sidecar_generation;
        self.active_sidecar = Some(ActiveSidecar {
            path: path.to_path_buf(),
            generation,
            state: ActiveSidecarState::Loading,
        });
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.load(path.to_path_buf(), generation);
        } else {
            self.active_sidecar = Some(ActiveSidecar {
                path: path.to_path_buf(),
                generation,
                state: ActiveSidecarState::Failed("Sidecar worker unavailable".to_string()),
            });
        }
    }

    fn poll_sidecars(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.sidecar_worker.as_ref() else {
            return;
        };
        for update in worker.drain_updates() {
            match update {
                SidecarUpdate::Loaded {
                    image,
                    generation,
                    result,
                } => {
                    let Some(active) = self.active_sidecar.as_mut() else {
                        continue;
                    };
                    if active.generation != generation || active.path != image {
                        continue;
                    }
                    match result {
                        Ok((mut sidecar, exists)) => {
                            if let Some(flag) = self.library.cull_flag_override(&image) {
                                sidecar.set_cull_flag(flag);
                            }
                            self.library
                                .apply_sidecar_rating(&image, sidecar.metadata.rating_override);
                            let adjustments = sidecar
                                .active_edit()
                                .map(|edit| edit.adjustments.clone())
                                .unwrap_or_default();
                            active.state = ActiveSidecarState::Ready {
                                sidecar,
                                exists,
                                save_error: None,
                            };
                            if self.active_tab == MainTab::Develop
                                && self.state.requested_path() == Some(image.as_path())
                                && loader::is_raw_path(&image)
                                && !self.state.request_matches(&image, &adjustments)
                            {
                                // Render via cached preview (or fold into an
                                // in-flight OpenFile) without re-decoding.
                                self.state.render_adjustments(image, adjustments);
                            }
                        }
                        Err(error) => active.state = ActiveSidecarState::Failed(error),
                    }
                    ctx.request_repaint();
                }
                SidecarUpdate::Saved { image, result } => {
                    let mut handled_active = false;
                    if let Some(active) = self.active_sidecar.as_mut() {
                        if active.path == image {
                            handled_active = true;
                            if let ActiveSidecarState::Ready {
                                exists, save_error, ..
                            } = &mut active.state
                            {
                                match &result {
                                    Ok(()) => {
                                        *exists = true;
                                        *save_error = None;
                                    }
                                    Err(error) => {
                                        *save_error = Some(error.clone());
                                        self.footer_message =
                                            Some(format!("Sidecar was not saved: {error}"));
                                    }
                                }
                            }
                        }
                    }
                    if !handled_active {
                        if let Err(error) = result {
                            eprintln!(
                                "[lowlab] sidecar not saved for {}: {error}",
                                image.display()
                            );
                            self.footer_message = Some(format!("Sidecar was not saved: {error}"));
                        }
                    }
                    ctx.request_repaint();
                }
                SidecarUpdate::Trashed { image, result } => {
                    self.library.apply_trashed_file(&image, &result);
                    match result {
                        Ok(()) => {
                            self.sidebar.clear_selected_file_if(&image);
                            if self
                                .file_info
                                .as_ref()
                                .is_some_and(|info| info.path == image)
                            {
                                self.file_info = None;
                            }
                            if self
                                .active_sidecar
                                .as_ref()
                                .is_some_and(|active| active.path == image)
                            {
                                self.active_sidecar = None;
                            }
                            self.remove_deleted_recent_imports(vec![image]);
                        }
                        Err(error) => {
                            eprintln!(
                                "[lowlab] cull delete failed for {}: {error}",
                                image.display()
                            );
                            self.footer_message =
                                Some(format!("Could not move to trash: {error}"));
                        }
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn active_render_mode(&self) -> RenderMode {
        if self.active_tab == MainTab::Develop
            && self.develop_step == DevelopStep::Technical
            && self.tech_ui.active_tool == TechnicalTool::Crop
        {
            RenderMode::CropPreview
        } else {
            RenderMode::Final
        }
    }

    fn exit_technical_tools(&mut self, trigger_final_render: bool) {
        let was_crop = self.tech_ui.active_tool == TechnicalTool::Crop;
        self.tech_ui.active_tool = TechnicalTool::None;
        self.tech_ui.horizon_drawing = false;
        self.tech_ui.straightening_drag = false;
        self.tech_ui.selected_spot = None;
        self.crop_overlay.reset();
        self.spot_overlay.reset();
        if trigger_final_render && was_crop {
            self.dispatch_active_render(RenderMode::Final);
        }
    }

    fn exit_masks_overlay(&mut self) {
        self.mask_overlay.reset();
        self.masks_ui.sidebar_editing_active = false;
        self.state.clear_mask_overlay();
        self.mask_overlay_texture = None;
        self.uploaded_mask_overlay_generation = self.state.mask_overlay_generation();
    }

    fn on_develop_step_changed(&mut self, previous: DevelopStep) {
        if previous == self.develop_step {
            return;
        }
        if self.develop_step != DevelopStep::Technical {
            self.exit_technical_tools(true);
        }
        if self.develop_step != DevelopStep::ExposureWb {
            self.wb_ui.wb_pipette_active = false;
        }
        if self.develop_step != DevelopStep::Masks {
            self.exit_masks_overlay();
        } else {
            // Entering Step 4: ensure a mask is selected if any exist, and warm
            // the red overlay texture when overlay display is enabled.
            if self.masks_ui.selected_mask_id.is_none() {
                if let Some(active) = self.active_sidecar.as_ref() {
                    if let ActiveSidecarState::Ready { sidecar, .. } = &active.state {
                        if let Some(first) = sidecar
                            .active_edit()
                            .and_then(|e| e.adjustments.masks.items.first())
                        {
                            self.masks_ui.selected_mask_id = Some(first.id);
                            self.masks_ui.selected_component_id =
                                first.components.first().map(|c| c.id);
                        }
                    }
                }
            }
            if self.active_overlay_mask_id().is_some() {
                self.dispatch_active_render(RenderMode::Final);
            }
        }
    }

    fn active_overlay_mask_id(&self) -> Option<Uuid> {
        if self.active_tab == MainTab::Develop
            && self.develop_step == DevelopStep::Masks
            && (self.masks_ui.show_overlay || self.masks_ui.auto_show_overlay)
        {
            self.masks_ui.selected_mask_id
        } else {
            None
        }
    }

    fn dispatch_active_render(&mut self, mode: RenderMode) {
        let Some(active) = self.active_sidecar.as_ref() else {
            return;
        };
        let ActiveSidecarState::Ready { sidecar, .. } = &active.state else {
            return;
        };
        let path = active.path.clone();
        if !loader::is_raw_path(&path) {
            return;
        }
        let adjustments = sidecar
            .active_edit()
            .map(|edit| edit.adjustments.clone())
            .unwrap_or_default();
        let overlay_mask_id = self.active_overlay_mask_id();
        self.state
            .render_adjustments_with_overlay(path, adjustments, mode, overlay_mask_id);
    }

    fn save_active_sidecar(&self) {
        let Some(active) = self.active_sidecar.as_ref() else {
            return;
        };
        let ActiveSidecarState::Ready { sidecar, .. } = &active.state else {
            return;
        };
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.save(active.path.clone(), sidecar.clone());
        }
    }

    fn show_develop_controls(
        &mut self,
        ui: &mut egui::Ui,
        path: Option<&Path>,
    ) -> DevelopUiResult {
        let step = self.develop_step;
        let raw_metadata = self.file_info.as_ref().and_then(|info| {
            let current = self.state.current()?;
            match &current.content {
                LoadedContent::Raw {
                    path: raw_path,
                    metadata,
                    ..
                } if raw_path == &info.path => Some(metadata),
                _ => None,
            }
        });
        let tech_ctx = TechnicalContext {
            lens_db: self.state.lens_db().map(std::sync::Arc::as_ref),
            raw_metadata,
            applied_lens_label: self
                .state
                .current()
                .and_then(|current| current.applied_lens_label()),
            pre_crop_size: self
                .state
                .current()
                .and_then(|current| current.pre_crop_size()),
        };

        let Some(path) = path else {
            return develop::show(
                ui,
                step,
                true,
                None,
                false,
                None,
                &mut self.tech_ui,
                &mut self.wb_ui,
                &mut self.color_ui,
                &mut self.masks_ui,
                &tech_ctx,
            );
        };
        let is_raw = loader::is_raw_path(path);
        if !is_raw {
            return develop::show(
                ui,
                step,
                false,
                None,
                false,
                None,
                &mut self.tech_ui,
                &mut self.wb_ui,
                &mut self.color_ui,
                &mut self.masks_ui,
                &tech_ctx,
            );
        }
        let Some(active) = self
            .active_sidecar
            .as_mut()
            .filter(|active| active.path == path)
        else {
            return develop::show(
                ui,
                step,
                true,
                None,
                true,
                None,
                &mut self.tech_ui,
                &mut self.wb_ui,
                &mut self.color_ui,
                &mut self.masks_ui,
                &tech_ctx,
            );
        };
        match &mut active.state {
            ActiveSidecarState::Loading => develop::show(
                ui,
                step,
                true,
                None,
                true,
                None,
                &mut self.tech_ui,
                &mut self.wb_ui,
                &mut self.color_ui,
                &mut self.masks_ui,
                &tech_ctx,
            ),
            ActiveSidecarState::Failed(error) => develop::show(
                ui,
                step,
                true,
                None,
                false,
                Some(error),
                &mut self.tech_ui,
                &mut self.wb_ui,
                &mut self.color_ui,
                &mut self.masks_ui,
                &tech_ctx,
            ),
            ActiveSidecarState::Ready { sidecar, .. } => develop::show(
                ui,
                step,
                true,
                Some(sidecar),
                false,
                None,
                &mut self.tech_ui,
                &mut self.wb_ui,
                &mut self.color_ui,
                &mut self.masks_ui,
                &tech_ctx,
            ),
        }
    }

    fn handle_develop_ui_result(&mut self, result: DevelopUiResult) {
        if result.open_presets_modal {
            let open_info = self
                .active_sidecar
                .as_ref()
                .and_then(|active| match &active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => sidecar
                        .active_edit()
                        .map(|e| (active.path.clone(), e.adjustments.clone())),
                    _ => None,
                });
            if let Some((path, adjustments)) = open_info {
                self.preset_dialog
                    .open_with(adjustments.preset.clone(), Some(path.clone()));
                let mut jobs = Vec::with_capacity(self.presets.len() + 1);
                jobs.push(PresetThumbJob {
                    preset_id: None,
                    preset: None,
                });
                for def in &self.presets {
                    jobs.push(PresetThumbJob {
                        preset_id: Some(def.id.clone()),
                        preset: Some(def.to_applied_preset()),
                    });
                }
                self.state.request_preset_thumbs(path, adjustments, jobs);
            } else {
                self.preset_dialog.open_with(None, None);
            }
        }
        if result.tool_changed {
            self.crop_overlay.reset();
            self.spot_overlay.reset();
        }
        if !result.changed && !result.needs_render && !result.tool_changed {
            return;
        }
        if result.needs_render || result.tool_changed {
            let mode = self.active_render_mode();
            self.dispatch_active_render(mode);
        }
        if result.changed {
            self.save_active_sidecar();
        }
    }

    fn poll_presets(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.preset_worker.as_ref() else {
            return;
        };
        for update in worker.drain_updates() {
            match update {
                PresetUpdate::Loaded { presets, warning } => {
                    self.presets = presets;
                    if let Some(msg) = warning {
                        self.footer_message = Some(format!("Presets: {msg}"));
                    }
                    ctx.request_repaint();
                }
                PresetUpdate::Saved(Ok(def)) => {
                    let def = *def;
                    let name = def.name.clone();
                    let new_job = PresetThumbJob {
                        preset_id: Some(def.id.clone()),
                        preset: Some(def.to_applied_preset()),
                    };
                    self.presets.retain(|p| p.id != def.id);
                    self.presets.push(def);
                    self.footer_message = Some(format!("Saved preset '{name}'"));
                    self.preset_dialog.status_error = None;
                    if self.preset_dialog.open {
                        if let Some(active) = self.active_sidecar.as_ref() {
                            if let ActiveSidecarState::Ready { sidecar, .. } = &active.state {
                                if let Some(edit) = sidecar.active_edit() {
                                    self.state.request_preset_thumbs(
                                        active.path.clone(),
                                        edit.adjustments.clone(),
                                        vec![new_job],
                                    );
                                }
                            }
                        }
                    }
                    ctx.request_repaint();
                }
                PresetUpdate::Saved(Err(error)) => {
                    self.preset_dialog.status_error = Some(error.clone());
                    self.footer_message = Some(format!("Could not save preset: {error}"));
                    ctx.request_repaint();
                }
                PresetUpdate::Deleted { id, result } => {
                    match result {
                        Ok(()) => {
                            self.presets.retain(|p| p.id != id);
                            self.preset_dialog.remove_thumb(&id);
                            self.footer_message = Some("Deleted user preset".to_string());
                        }
                        Err(error) => {
                            self.preset_dialog.status_error = Some(error.clone());
                            self.footer_message =
                                Some(format!("Could not delete preset: {error}"));
                        }
                    }
                    ctx.request_repaint();
                }
                PresetUpdate::ExportPresetsLoaded { presets, warning } => {
                    self.export_presets = presets;
                    if let Some(msg) = warning {
                        self.footer_message = Some(format!("Export presets: {msg}"));
                    }
                    ctx.request_repaint();
                }
                PresetUpdate::ExportPresetSaved(Ok(def)) => {
                    let def = *def;
                    let id = def.id.clone();
                    let name = def.name.clone();
                    self.export_presets.retain(|p| p.id != id);
                    self.export_presets.push(def);
                    self.export_presets.sort_by(|a, b| {
                        b.builtin
                            .cmp(&a.builtin)
                            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                            .then_with(|| a.id.cmp(&b.id))
                    });
                    if let Some(dialog) = self.export_dialog.as_mut() {
                        dialog.on_preset_saved(id);
                    }
                    self.footer_message = Some(format!("Saved export preset '{name}'"));
                    ctx.request_repaint();
                }
                PresetUpdate::ExportPresetSaved(Err(error)) => {
                    if let Some(dialog) = self.export_dialog.as_mut() {
                        dialog.set_preset_error(error.clone());
                    }
                    self.footer_message = Some(format!("Could not save export preset: {error}"));
                    ctx.request_repaint();
                }
                PresetUpdate::ExportPresetDeleted { id, result } => {
                    match result {
                        Ok(()) => {
                            self.export_presets.retain(|p| p.id != id);
                            if let Some(dialog) = self.export_dialog.as_mut() {
                                dialog.on_preset_deleted(&id);
                            }
                            self.footer_message = Some("Deleted export preset".to_string());
                        }
                        Err(error) => {
                            if let Some(dialog) = self.export_dialog.as_mut() {
                                dialog.set_preset_error(error.clone());
                            }
                            self.footer_message =
                                Some(format!("Could not delete export preset: {error}"));
                        }
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn cancel_presets_dialog_if_open(&mut self) {
        if !self.preset_dialog.open {
            return;
        }
        self.preset_dialog.close_and_clear();
        self.state.cancel_preset_thumbs();
        let restore = self.preset_dialog.initial_preset.clone();
        if let Some(active) = self.active_sidecar.as_mut() {
            if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                if let Some(edit) = sidecar.active_edit_mut() {
                    if edit.adjustments.preset != restore {
                        edit.adjustments.preset = restore;
                        self.dispatch_active_render(RenderMode::Final);
                    }
                }
            }
        }
    }

    fn show_presets_modal(&mut self, ctx: &egui::Context) {
        if !self.preset_dialog.open {
            return;
        }
        let active_preset = self
            .active_sidecar
            .as_ref()
            .and_then(|active| match &active.state {
                ActiveSidecarState::Ready { sidecar, .. } => sidecar
                    .active_edit()
                    .and_then(|edit| edit.adjustments.preset.clone()),
                _ => None,
            });
        let res = preset_dialog::show(
            ctx,
            &mut self.preset_dialog,
            &self.presets,
            active_preset.as_ref(),
        );

        if let Some(next_preset) = res.preview_preset {
            let mut changed = false;
            if let Some(active) = self.active_sidecar.as_mut() {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        if edit.adjustments.preset != next_preset {
                            edit.adjustments.preset = next_preset;
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                self.dispatch_active_render(RenderMode::Final);
            }
        }

        if let Some(name) = res.save_new_name {
            let effective = self
                .active_sidecar
                .as_ref()
                .and_then(|active| match &active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => sidecar
                        .active_edit()
                        .map(|edit| presets::compose_effective_look(&edit.adjustments)),
                    _ => None,
                });
            if let Some((color, effects)) = effective {
                if let Some(worker) = self.preset_worker.as_ref() {
                    worker.save(name, color, effects);
                } else {
                    self.preset_dialog.status_error =
                        Some("Preset worker is unavailable".to_string());
                }
            }
        }

        if let Some((id, path)) = res.delete_preset {
            if let Some(worker) = self.preset_worker.as_ref() {
                worker.delete(id, path);
            }
        }

        if res.applied {
            self.state.cancel_preset_thumbs();
            self.save_active_sidecar();
        } else if res.cancelled {
            self.state.cancel_preset_thumbs();
            let restore = self.preset_dialog.initial_preset.clone();
            let mut reverted = false;
            if let Some(active) = self.active_sidecar.as_mut() {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        if edit.adjustments.preset != restore {
                            edit.adjustments.preset = restore;
                            reverted = true;
                        }
                    }
                }
            }
            if reverted {
                self.dispatch_active_render(RenderMode::Final);
            }
        }
    }

    fn show_sidecar_controls(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
        embedded_rating: Option<u8>,
    ) -> SidecarUiResult {
        let Some(active) = self
            .active_sidecar
            .as_mut()
            .filter(|active| active.path == path)
        else {
            return sidecar_controls::show(ui, None, true, None, embedded_rating);
        };
        match &mut active.state {
            ActiveSidecarState::Loading => {
                sidecar_controls::show(ui, None, true, None, embedded_rating)
            }
            ActiveSidecarState::Failed(error) => {
                sidecar_controls::show(ui, None, false, Some(error), embedded_rating)
            }
            ActiveSidecarState::Ready {
                sidecar,
                save_error,
                ..
            } => {
                if let Some(error) = save_error.as_deref() {
                    ui.colored_label(egui::Color32::LIGHT_RED, format!("Save failed: {error}"));
                }
                sidecar_controls::show(ui, Some(sidecar), false, None, embedded_rating)
            }
        }
    }

    fn handle_sidecar_ui_result(&mut self, result: SidecarUiResult) {
        if !result.changed {
            return;
        }
        let Some(active) = self.active_sidecar.as_ref() else {
            return;
        };
        let ActiveSidecarState::Ready { sidecar, .. } = &active.state else {
            return;
        };
        let path = active.path.clone();
        let sidecar = sidecar.clone();
        self.library
            .apply_sidecar_rating(&path, sidecar.metadata.rating_override);
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.save(path.clone(), sidecar);
        }
    }

    fn dispatch_initial_file(&mut self) {
        if let Some(path) = self.initial_file.take() {
            self.open_file(path);
        }
    }

    fn upload_texture_if_needed(&mut self, ctx: &egui::Context) {
        if self.state.content_generation() == self.uploaded_generation {
            return;
        }
        let Some(current) = self.state.current() else {
            self.texture = None;
            self.uploaded_generation = self.state.content_generation();
            return;
        };

        let (preview_rgb, preview_size) = current.preview_bytes();
        let color_image = egui::ColorImage::from_rgb(preview_size, preview_rgb);
        match self.texture.as_mut() {
            Some(handle) => handle.set(color_image, egui::TextureOptions::LINEAR),
            None => {
                self.texture = Some(ctx.load_texture(
                    "lowlab-preview",
                    color_image,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
        self.uploaded_generation = self.state.content_generation();
    }

    fn upload_mask_overlay_texture_if_needed(&mut self, ctx: &egui::Context) {
        if self.state.mask_overlay_generation() == self.uploaded_mask_overlay_generation {
            return;
        }
        let Some(overlay) = self.state.mask_overlay() else {
            self.mask_overlay_texture = None;
            self.uploaded_mask_overlay_generation = self.state.mask_overlay_generation();
            return;
        };

        // Ruby-lith translucent red tint (max alpha ~55% so underlying image detail stays readable).
        let mut rgba = Vec::with_capacity(overlay.alpha.len() * 4);
        for &a in &overlay.alpha {
            let scaled_a = ((u16::from(a) * 140 + 127) / 255) as u8;
            rgba.extend_from_slice(&[225, 45, 45, scaled_a]);
        }
        let color_image = egui::ColorImage::from_rgba_unmultiplied(overlay.size, &rgba);
        match self.mask_overlay_texture.as_mut() {
            Some((id, handle)) => {
                *id = overlay.mask_id;
                handle.set(color_image, egui::TextureOptions::LINEAR);
            }
            None => {
                let handle = ctx.load_texture(
                    "lowlab-mask-overlay",
                    color_image,
                    egui::TextureOptions::LINEAR,
                );
                self.mask_overlay_texture = Some((overlay.mask_id, handle));
            }
        }
        self.uploaded_mask_overlay_generation = self.state.mask_overlay_generation();
    }

    /// Main content: Library grid in Library tab, viewport + filmstrip in Develop tab.
    fn main_area(&mut self, ui: &mut egui::Ui) -> Option<LibraryAction> {
        if self.active_tab == MainTab::Library {
            let action = self
                .library
                .show(ui, self.sidebar.selected_file().map(PathBuf::as_path));
            let cull = self.library.show_cull_dialog(ui.ctx());
            for (path, flag) in cull.flagged {
                if let Some(active) = self
                    .active_sidecar
                    .as_mut()
                    .filter(|active| active.path == path)
                {
                    if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                        sidecar.set_cull_flag(flag);
                    }
                }
                if let Some(worker) = self.sidecar_worker.as_ref() {
                    worker.set_cull_flag(path, flag);
                } else {
                    self.footer_message =
                        Some("Cull flag was not saved: sidecar worker unavailable".to_string());
                }
            }
            if !cull.trash_requested.is_empty() {
                if let Some(worker) = self.sidecar_worker.as_ref() {
                    worker.trash_images(cull.trash_requested);
                    ui.ctx().request_repaint();
                } else {
                    let error = "Sidecar worker unavailable".to_string();
                    for path in cull.trash_requested {
                        self.library.apply_trashed_file(&path, &Err(error.clone()));
                    }
                    self.footer_message = Some(format!("Could not move to trash: {error}"));
                }
            }
            return action;
        }
        self.info_line(ui);
        ui.separator();

        let active_path = self
            .file_info
            .as_ref()
            .map(|info| info.path.clone())
            .or_else(|| self.state.current().map(|c| c.path().to_path_buf()));
        let is_raw = active_path.as_deref().is_some_and(loader::is_raw_path);
        let active_adjustments = active_path.as_deref().and_then(|path| {
            self.active_sidecar
                .as_ref()
                .filter(|active| active.path == path)
                .and_then(|active| match &active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => {
                        sidecar.active_edit().map(|edit| &edit.adjustments)
                    }
                    _ => None,
                })
        });
        let previous_step = self.develop_step;
        workflow_bar::show(ui, &mut self.develop_step, active_adjustments, is_raw);
        if previous_step != self.develop_step {
            self.on_develop_step_changed(previous_step);
        }
        ui.separator();

        // Reserve space at the bottom for the separator + scrollable filmstrip
        // so the viewport fills the rest cleanly without clipping it.
        let filmstrip_reserve = filmstrip::FILMSTRIP_HEIGHT + 12.0;
        let viewport_height = (ui.available_height() - filmstrip_reserve).max(80.0);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), viewport_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                self.image_view(ui);
            },
        );

        ui.separator();
        let (files, thumbs) = self.library.filmstrip_items();
        if let Some(clicked) = self
            .filmstrip
            .show(ui, files, thumbs, active_path.as_deref())
        {
            if active_path.as_deref() != Some(clicked.as_path()) {
                return Some(LibraryAction::OpenFile(clicked));
            }
        }
        None
    }

    fn info_line(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.set_min_height(18.0);
            match self.state.status() {
                LoadStatus::Idle => match self.state.current() {
                    Some(current) => match &current.content {
                        LoadedContent::Raw {
                            path,
                            metadata,
                            preview_size,
                            ..
                        } => {
                            ui.label(file_label(path));
                            ui.separator();
                            ui.label(format!(
                                "{} {}",
                                metadata.image.make, metadata.image.model
                            ));
                            ui.separator();
                            ui.label(format!(
                                "{}x{}",
                                metadata.sensor_width, metadata.sensor_height
                            ));
                            ui.label(format!(
                                "(preview {}x{})",
                                preview_size[0], preview_size[1]
                            ));
                            ui.separator();
                            if let Some(render_time) = current.render_time {
                                ui.label(format!(
                                    "decoded in {:.1}s · render {}ms",
                                    current.decode_time.as_secs_f32(),
                                    render_time.as_millis()
                                ));
                            } else {
                                ui.label(format!(
                                    "decoded in {:.1}s",
                                    current.decode_time.as_secs_f32()
                                ));
                            }
                        }
                        LoadedContent::Display(image) => {
                            ui.label(file_label(&image.path));
                            ui.separator();
                            ui.label(image.format);
                            ui.separator();
                            ui.label(format!("{}x{}", image.width, image.height));
                            ui.separator();
                            ui.label(format!(
                                "decoded in {:.1}s",
                                current.decode_time.as_secs_f32()
                            ));
                        }
                    },
                    None => {
                        ui.label("LowLab — open a file via the Folders panel or start with: lowlab <file>");
                    }
                },
                LoadStatus::Loading { path } => {
                    ui.spinner();
                    ui.label(format!("decoding {}…", path.display()));
                }
                LoadStatus::Failed { path, message } => {
                    ui.colored_label(
                        egui::Color32::LIGHT_RED,
                        format!("could not open {}: {}", path.display(), message),
                    );
                }
            }

            // Right-aligned live calculation spinner whenever edits, WB
            // sampling, or preset thumbnails are being computed on the worker.
            let busy_tooltip = if matches!(self.state.status(), LoadStatus::Loading { .. }) {
                None
            } else if self.wb_sample_in_flight {
                Some("Sampling white balance…")
            } else if self.state.is_rendering() {
                Some("Calculating image changes…")
            } else if self.state.has_preset_thumbs_in_flight() {
                Some("Rendering preset previews…")
            } else {
                None
            };
            if let Some(tooltip) = busy_tooltip {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::Spinner::new().size(13.0))
                        .on_hover_text(tooltip);
                });
            }
        });
    }

    fn image_view(&mut self, ui: &mut egui::Ui) {
        let current_info = self.state.current().map(|current| {
            (
                current.preview_bytes().1,
                current.path().to_path_buf(),
                current.pre_crop_size(),
            )
        });

        match (current_info, self.texture.as_ref()) {
            (Some((size, current_path, pre_crop_size)), Some(texture)) => {
                let sidecar_ready = self.active_sidecar.as_ref().is_some_and(|active| {
                    active.path == current_path
                        && matches!(active.state, ActiveSidecarState::Ready { .. })
                });
                let overlay_tool = if sidecar_ready
                    && pre_crop_size.is_some()
                    && self.develop_step == DevelopStep::Technical
                {
                    self.tech_ui.active_tool
                } else {
                    TechnicalTool::None
                };
                let wb_pipette_overlay = sidecar_ready
                    && pre_crop_size.is_some()
                    && self.develop_step == DevelopStep::ExposureWb
                    && self.wb_ui.wb_pipette_active;
                let masks_step_active = sidecar_ready
                    && pre_crop_size.is_some()
                    && self.develop_step == DevelopStep::Masks;
                let (mask_pointer_active, mask_brush_active) = if masks_step_active {
                    self.active_sidecar
                        .as_ref()
                        .filter(|active| active.path == current_path)
                        .and_then(|active| match &active.state {
                            ActiveSidecarState::Ready { sidecar, .. } => sidecar.active_edit(),
                            _ => None,
                        })
                        .map(|edit| {
                            (
                                mask_overlay::component_uses_viewport_pointer(
                                    &edit.adjustments.masks,
                                    self.masks_ui.selected_mask_id,
                                    self.masks_ui.selected_component_id,
                                ),
                                mask_overlay::is_brush_active(
                                    &edit.adjustments.masks,
                                    self.masks_ui.selected_mask_id,
                                    self.masks_ui.selected_component_id,
                                ),
                            )
                        })
                        .unwrap_or((false, false))
                } else {
                    (false, false)
                };
                let overlay_active = overlay_tool != TechnicalTool::None
                    || wb_pipette_overlay
                    || mask_pointer_active;
                let suppress_scroll_zoom = (overlay_tool == TechnicalTool::SpotRemoval
                    || mask_brush_active)
                    && ui.input(|input| input.modifiers.shift);

                let frame = self.viewport.show(
                    ui,
                    texture.id(),
                    size,
                    overlay_active,
                    suppress_scroll_zoom,
                );

                if masks_step_active {
                    let overlay_tex = self
                        .mask_overlay_texture
                        .as_ref()
                        .map(|(id, h)| (*id, h.id()));
                    let mut settings = MaskOverlaySettings {
                        selected_mask_id: self.masks_ui.selected_mask_id,
                        selected_component_id: self.masks_ui.selected_component_id,
                        show_overlay: self.masks_ui.show_overlay,
                        auto_show_overlay: self.masks_ui.auto_show_overlay,
                        sidebar_editing_active: self.masks_ui.sidebar_editing_active,
                        brush_erase: self.masks_ui.brush_erase,
                        brush_radius: self.masks_ui.brush_radius,
                        brush_feather: self.masks_ui.brush_feather,
                        brush_flow: self.masks_ui.brush_flow,
                    };
                    let mut mask_res = mask_overlay::MaskOverlayResult::default();
                    if let Some(active) = self
                        .active_sidecar
                        .as_mut()
                        .filter(|active| active.path == current_path)
                    {
                        if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                            if let Some(edit) = sidecar.active_edit_mut() {
                                mask_res = mask_overlay::show(
                                    ui,
                                    &frame,
                                    &mut edit.adjustments.masks,
                                    &mut settings,
                                    &mut self.mask_overlay,
                                    overlay_tex,
                                );
                            }
                        }
                    }
                    self.masks_ui.show_overlay = settings.show_overlay;
                    self.masks_ui.brush_radius = settings.brush_radius;
                    if mask_res.changed {
                        self.dispatch_active_render(RenderMode::Final);
                        self.save_active_sidecar();
                    } else if mask_res.overlay_toggled && self.active_overlay_mask_id().is_some() {
                        self.dispatch_active_render(RenderMode::Final);
                    }
                }

                if wb_pipette_overlay {
                    let wb_res = wb_overlay::show(ui, &frame);
                    if wb_res.exit_requested {
                        self.wb_ui.wb_pipette_active = false;
                    }
                    if let Some((norm_x, norm_y)) = wb_res.sample_point {
                        let technical = self
                            .active_sidecar
                            .as_ref()
                            .filter(|active| active.path == current_path)
                            .and_then(|active| match &active.state {
                                ActiveSidecarState::Ready { sidecar, .. } => sidecar
                                    .active_edit()
                                    .map(|e| e.adjustments.technical.clone()),
                                _ => None,
                            })
                            .unwrap_or_default();
                        self.wb_sample_in_flight = true;
                        self.state.sample_white_balance(
                            current_path.clone(),
                            norm_x,
                            norm_y,
                            technical,
                        );
                    }
                }

                match overlay_tool {
                    TechnicalTool::Crop => {
                        let mut crop_res = crop_overlay::CropOverlayResult::default();
                        if let Some(active) = self
                            .active_sidecar
                            .as_mut()
                            .filter(|active| active.path == current_path)
                        {
                            if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                                if let Some(edit) = sidecar.active_edit_mut() {
                                    crop_res = crop_overlay::show(
                                        ui,
                                        &frame,
                                        &mut edit.adjustments.technical.crop,
                                        &mut self.crop_overlay,
                                        &mut self.tech_ui.horizon_drawing,
                                        self.tech_ui.straightening_drag,
                                    );
                                }
                            }
                        }
                        if crop_res.commit_requested {
                            if crop_res.crop_changed {
                                self.save_active_sidecar();
                            }
                            self.exit_technical_tools(true);
                        } else {
                            if crop_res.angle_changed {
                                self.dispatch_active_render(RenderMode::CropPreview);
                            }
                            if crop_res.crop_changed {
                                self.save_active_sidecar();
                            }
                        }
                    }
                    TechnicalTool::SpotRemoval => {
                        let pre_dims = pre_crop_size.unwrap_or(size);
                        let mut spot_res = spot_overlay::SpotOverlayResult::default();
                        let mut settings = SpotToolSettings {
                            mode: self.tech_ui.spot_mode,
                            radius: self.tech_ui.spot_radius,
                            feather: self.tech_ui.spot_feather,
                            opacity: self.tech_ui.spot_opacity,
                            show_pins: self.tech_ui.show_spot_pins,
                            selected_spot: self.tech_ui.selected_spot,
                        };
                        if let Some(active) = self
                            .active_sidecar
                            .as_mut()
                            .filter(|active| active.path == current_path)
                        {
                            if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                                if let Some(edit) = sidecar.active_edit_mut() {
                                    let crop_snapshot = edit.adjustments.technical.crop.clone();
                                    spot_res = spot_overlay::show(
                                        ui,
                                        &frame,
                                        pre_dims,
                                        &crop_snapshot,
                                        &mut edit.adjustments.technical.spots,
                                        &mut settings,
                                        &mut self.spot_overlay,
                                    );
                                }
                            }
                        }
                        self.tech_ui.spot_radius = settings.radius;
                        self.tech_ui.selected_spot = settings.selected_spot;
                        if spot_res.exit_requested {
                            self.exit_technical_tools(false);
                        }
                        if spot_res.changed {
                            self.dispatch_active_render(RenderMode::Final);
                            self.save_active_sidecar();
                        }
                    }
                    TechnicalTool::None => {}
                }
            }
            _ => {
                let hint = match self.state.status() {
                    LoadStatus::Loading { .. } => "decoding…",
                    LoadStatus::Failed { .. } => "load failed — see the info line above",
                    LoadStatus::Idle => {
                        "open a file via the Folders panel or start with: lowlab <file>"
                    }
                };
                let rect = ui.max_rect();
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    hint,
                    egui::FontId::proportional(24.0),
                    ui.visuals().weak_text_color(),
                );
            }
        }
    }
}

/// File name for the info line; the full path when there is no name.
fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Opens `path` in the user's file manager. A short blocking `status()`
/// call (the opener exits immediately after handing over) — cheaper than
/// leaking a child per click. Errors are logged, never fatal.
fn open_in_file_manager(path: &Path) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    match std::process::Command::new(opener).arg(path).status() {
        Ok(_) => {}
        Err(error) => {
            eprintln!("[lowlab] could not open {}: {error}", path.display());
        }
    }
}
