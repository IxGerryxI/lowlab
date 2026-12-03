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

use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::loader::{self, ImageMetadata, LoadedContent, RawMetadata};
use crate::core::settings::{AppPreferences, SettingsUpdate, SettingsWorker};
use crate::core::sidecar::ImageSidecar;
use crate::core::sidecar_worker::{SidecarUpdate, SidecarWorker};
use crate::core::{AppState, LoadStatus, PollOutcome};
use crate::ui::develop::{self, DevelopUiResult};
use crate::ui::file_info::{self, FileInfo};
use crate::ui::filmstrip::{self, FilmstripState};
use crate::ui::header::{self, MainTab};
use crate::ui::histogram;
use crate::ui::import_dialog::{self, ImportDialogState};
use crate::ui::library::{LibraryAction, LibraryState};
use crate::ui::settings;
use crate::ui::sidebar::{self, SidebarAction, SidebarState};
use crate::ui::sidecar_controls::{self, SidecarUiResult};
use crate::ui::viewport::ViewportState;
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
    /// CLI file argument, dispatched exactly once on the first frame.
    initial_file: Option<PathBuf>,
    active_tab: MainTab,
    develop_step: DevelopStep,
    settings_open: bool,
    settings_worker: Option<SettingsWorker>,
    preferences: AppPreferences,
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
    /// One-line import summary, shown in the footer until the next one.
    footer_message: Option<String>,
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
        settings_error: Option<String>,
    ) -> Self {
        egui_extras::install_image_loaders(&ctx);
        ctx.all_styles_mut(|style| {
            style.spacing.button_padding = egui::vec2(16.0, 8.0);
            style.visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
        });
        let sidebar = SidebarState::new(
            ctx.clone(),
            preferences.library_roots.clone(),
            preferences.folders_only,
        );
        let library = LibraryState::new(
            preferences.include_subfolders,
            preferences.separate_by_folder,
            preferences.show_only_images,
            preferences.library_sort,
        );
        let sidecar_worker = match SidecarWorker::spawn() {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("[lowlab] sidecar worker unavailable: {error}");
                None
            }
        };
        let sidecar_error = sidecar_worker
            .is_none()
            .then(|| "Sidecar worker unavailable".to_string());
        Self {
            state,
            viewport: ViewportState::new(),
            texture: None,
            uploaded_generation: 0,
            initial_file,
            active_tab: MainTab::Library,
            develop_step: DevelopStep::DEFAULT_ACTIVE,
            settings_open: false,
            sidebar,
            library,
            filmstrip: FilmstripState::new(),
            settings_worker,
            preferences,
            sidecar_worker,
            sidecar_generation: 0,
            active_sidecar: None,
            footer_message: settings_error.clone().or(sidecar_error),
            settings_error,
            file_info: None,
            import: None,
        }
    }
}

impl eframe::App for LowLabApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.dispatch_initial_file();

        match self.state.poll_worker() {
            PollOutcome::NewImage => self.viewport.notify_new_image(),
            PollOutcome::PreviewUpdated | PollOutcome::None => {}
        }
        self.upload_texture_if_needed(ctx);
        self.library.poll(ctx);
        self.poll_sidecars(ctx);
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
            if let Some(summary) = dialog.poll(ctx) {
                self.import = None;
                self.footer_message = Some(summary);
            }
        }
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let previous_tab = self.active_tab;
        egui::Panel::top("header")
            .exact_size(HEADER_HEIGHT)
            .resizable(false)
            .show(root_ui, |ui| {
                header::show(ui, &mut self.active_tab, &mut self.settings_open);
            });
        if previous_tab != self.active_tab && self.active_tab == MainTab::Develop {
            self.develop_step = DevelopStep::DEFAULT_ACTIVE;
            self.ensure_selected_file_opened();
        }

        egui::Panel::bottom("footer")
            .exact_size(FOOTER_HEIGHT)
            .resizable(false)
            .show(root_ui, |ui| {
                if let Some(message) = self.footer_message.as_ref() {
                    ui.label(egui::RichText::new(message).weak().small());
                }
            });

        egui::Panel::left("sidebar-left")
            .default_size(LEFT_SIDEBAR_DEFAULT_WIDTH)
            .min_size(LEFT_SIDEBAR_MIN_WIDTH)
            .resizable(true)
            .show(root_ui, |ui| match sidebar::show(ui, &mut self.sidebar) {
                Some(SidebarAction::OpenFile(path)) => {
                    self.open_file(path);
                }
                Some(SidebarAction::NavigateFolder(path)) => {
                    self.active_tab = MainTab::Library;
                    self.library.request_folder(path);
                }
                Some(SidebarAction::ShowInFileManager(path)) => {
                    open_in_file_manager(&path);
                }
                Some(SidebarAction::OpenImport) => {
                    self.import = Some(ImportDialogState::open(
                        self.sidebar.roots(),
                        self.preferences.import_mode,
                        ui.ctx().clone(),
                    ));
                }
                None => {}
            });

        let embedded_rating = self
            .current_image_metadata()
            .and_then(|metadata| metadata.rating);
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
                                        let active_path = self
                                            .file_info
                                            .as_ref()
                                            .map(|info| info.path.clone())
                                            .or_else(|| {
                                                self.state
                                                    .current()
                                                    .map(|current| current.path().to_path_buf())
                                            });
                                        develop_result =
                                            self.show_develop_controls(ui, active_path.as_deref());
                                        if let Some(path) = active_path {
                                            if loader::is_importable_image(&path) {
                                                sidecar_result = self.show_sidecar_controls(
                                                    ui,
                                                    &path,
                                                    embedded_rating,
                                                );
                                            }
                                        }
                                        ui.separator();
                                        egui::CollapsingHeader::new("File & Camera Info")
                                            .default_open(false)
                                            .show(ui, |ui| {
                                                file_info::show(
                                                    ui,
                                                    &self.file_info,
                                                    self.current_image_metadata(),
                                                    self.current_raw_metadata(),
                                                );
                                            });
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
            settings::show(root_ui.ctx(), &mut self.settings_open);
        }

        let mut close_import = false;
        if let Some(dialog) = self.import.as_mut() {
            close_import = import_dialog::show(root_ui.ctx(), dialog);
            self.preferences.import_mode = dialog.mode();
        }
        if close_import {
            self.import = None;
        }

        self.persist_preferences();

        if matches!(self.state.status(), LoadStatus::Loading { .. })
            || self.state.is_rendering()
            || self.library.is_loading()
            || self.import.is_some()
        {
            // Pending decodes, live slider renders, and dialog-driven updates
            // need the loop to keep running.
            root_ui.ctx().request_repaint();
        }
    }
}

impl LowLabApp {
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
                        Ok((sidecar, exists)) => {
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
                    let Some(active) = self.active_sidecar.as_mut() else {
                        continue;
                    };
                    if active.path != image {
                        continue;
                    }
                    if let ActiveSidecarState::Ready {
                        exists, save_error, ..
                    } = &mut active.state
                    {
                        match result {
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
                    ctx.request_repaint();
                }
            }
        }
    }

    fn show_develop_controls(
        &mut self,
        ui: &mut egui::Ui,
        path: Option<&Path>,
    ) -> DevelopUiResult {
        let step = self.develop_step;
        let Some(path) = path else {
            return develop::show(ui, step, true, None, false, None);
        };
        let is_raw = loader::is_raw_path(path);
        if !is_raw {
            return develop::show(ui, step, false, None, false, None);
        }
        let Some(active) = self
            .active_sidecar
            .as_mut()
            .filter(|active| active.path == path)
        else {
            return develop::show(ui, step, true, None, true, None);
        };
        match &mut active.state {
            ActiveSidecarState::Loading => develop::show(ui, step, true, None, true, None),
            ActiveSidecarState::Failed(error) => {
                develop::show(ui, step, true, None, false, Some(error))
            }
            ActiveSidecarState::Ready { sidecar, .. } => {
                develop::show(ui, step, true, Some(sidecar), false, None)
            }
        }
    }

    fn handle_develop_ui_result(&mut self, result: DevelopUiResult) {
        if let Some(step) = result.selected_step {
            if step.is_enabled() {
                self.develop_step = step;
            }
        }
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
        let adjustments = sidecar
            .active_edit()
            .map(|edit| edit.adjustments.clone())
            .unwrap_or_default();
        self.state.render_adjustments(path.clone(), adjustments);
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.save(path, sidecar.clone());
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

    /// Main content: Library grid in Library tab, viewport + filmstrip in Develop tab.
    fn main_area(&mut self, ui: &mut egui::Ui) -> Option<LibraryAction> {
        if self.active_tab == MainTab::Library {
            let action = self
                .library
                .show(ui, self.sidebar.selected_file().map(PathBuf::as_path));
            self.library.show_cull_dialog(ui.ctx());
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
        workflow_bar::show(ui, &mut self.develop_step, active_adjustments, is_raw);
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
        });
    }

    fn image_view(&mut self, ui: &mut egui::Ui) {
        let preview_size = self
            .state
            .current()
            .map(|current| current.preview_bytes().1);

        match (preview_size, self.texture.as_ref()) {
            (Some(size), Some(texture)) => {
                self.viewport.show(ui, texture.id(), size);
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
