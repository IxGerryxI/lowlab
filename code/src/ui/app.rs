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

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui;
use uuid::Uuid;

use crate::core::collections::{CollectionRecord, SmartCollectionRecord};
use crate::core::edit_thumb_worker::{EditThumbUpdate, EditThumbWorker};
use crate::core::export::{
    plan_export_targets, run_export, summarize_export, ExportContext, ExportDestination,
    ExportFinishedDestination, ExportHandle, ExportUpdate,
};
use crate::core::export_presets::{self, ExportPresetDefinition};
use crate::core::fingerprint::ContentFingerprint;
use crate::core::gps::GpsCoordinates;
use crate::core::import::{
    plan_import, run_import_with_wake_and_fingerprints, summarize_import, ImportHandle, ImportMode,
    ImportUpdate,
};
use crate::core::import_history::{
    current_unix_secs, prune_entries_in_memory, select_recent_imports, ImportHistoryEntry,
};
use crate::core::index_worker::{IndexPhase, IndexProgress, IndexUpdate, IndexWorker};
use crate::core::ir_profiles::{self, IrProfileDefinition};
use crate::core::library_groups::{self, GroupMutation};
use crate::core::library_index::{self, CollectionHealItem, IndexStats, SidecarIndexSummary};
use crate::core::library_query::TagChoice;
use crate::core::loader::{self, ImageMetadata, LoadedContent, RawMetadata};
use crate::core::map_tiles::{self, MapTileCacheStats};
use crate::core::preset_worker::{PresetUpdate, PresetWorker};
use crate::core::presets::{self, PresetDefinition};
use crate::core::settings::{
    self as settings_core, find_camera_default, AppPreferences, CameraDefaultRecord,
    DevelopLandingStep, LoadedSettings, SettingsUpdate, SettingsWorker,
};
use crate::core::sidecar::{
    self, AdjustmentPasteMask, AdjustmentState, AppliedPreset, ColorProfile, CullFlag,
    ImageSidecar, WbRange,
};
use crate::core::sidecar_worker::{SidecarUpdate, SidecarWorker};
use crate::core::stack_worker::{StackJobHandle, StackJobRequest, StackJobUpdate, StackMode};
use crate::core::thumb_worker::ThumbImage;
use crate::core::{AppState, LoadStatus, PollOutcome, PresetThumbJob, RenderMode, WbSampleSource};
use crate::pipeline;
use crate::ui::crop_overlay::{self, CropOverlayState};
use crate::ui::cull::{CullOutcome, CullWorkspace};
use crate::ui::develop::{
    self, ColorGradingUiState, DevelopUiResult, ExposureWbUiState, MasksUiState, StepNavAction,
    TechnicalContext, TechnicalTool, TechnicalUiState,
};
use crate::ui::export::{
    self, ExportAction, ExportCompletion, ExportInitialSettings, ExportStartRequest,
    ExportWorkspace,
};
use crate::ui::file_info::{self, FileInfo};
use crate::ui::filmstrip::{self, DevelopFilmstripAction, FilmstripState};
use crate::ui::gps::{GpsDataView, GpsOutcome, GpsWorkspace};
use crate::ui::header::{self, HeaderJobProgress, Stage, Workspace};
use crate::ui::histogram;
use crate::ui::import::{
    self, ImportAction, ImportCompletion, ImportCompletionDialogAction, ImportStartRequest,
    ImportWorkspace,
};
use crate::ui::library::{CullFlagFilter, LibraryAction, LibraryState};
use crate::ui::library_dialogs::{self, LibraryDialogAction, LibraryDialogState};
use crate::ui::library_inspector::{self, MultiSelectionAction, MultiSelectionSummary};
use crate::ui::tag_editor::{self, TagEditorAction, TagEditorState};
use crate::ui::mask_overlay::{self, MaskOverlaySettings, MaskOverlayState};
use crate::ui::preset_dialog::{self, PresetDialogState};
use crate::ui::settings::{
    self, SettingsDialogInputs, SettingsDialogResult, SettingsDialogState, StorageEntry,
};
use crate::ui::sidebar::{self, SidebarAction, SidebarState};
use crate::ui::sidecar_controls::{self, SidecarUiResult};
use crate::ui::spot_overlay::{self, SpotOverlayState, SpotToolSettings};
use crate::ui::stack_dialog::{self, StackDialogAction, StackDialogState};
use crate::ui::viewport::ViewportState;
use crate::ui::virtual_edits::{self, InlineEditTarget, VirtualEditAction, VirtualEditUiState};
use crate::ui::wb_overlay;
use crate::ui::workflow_bar::{self, DevelopStep};
use crate::ui::working_set_chip::{self, EmptyRecoveryAction, WorkingSetChipAction};

/// Shell panel sizes.
const HEADER_HEIGHT: f32 = 42.0;
const FOOTER_HEIGHT: f32 = 24.0;
const LEFT_SIDEBAR_DEFAULT_WIDTH: f32 = 240.0;
const LEFT_SIDEBAR_MIN_WIDTH: f32 = 180.0;
const RIGHT_SIDEBAR_DEFAULT_WIDTH: f32 = 310.0;
const RIGHT_SIDEBAR_MIN_WIDTH: f32 = 240.0;
const DEVELOP_THUMB_PERSIST_DEBOUNCE: Duration = Duration::from_millis(400);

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
    workspace: Workspace,
    /// Left Folder Sidebar visibility: open by default in Library and Cull,
    /// auto-collapsed when entering Develop, toggleable in 1 click.
    left_sidebar_open: bool,
    /// True when the user entered Develop while the active Working Set had no
    /// photos; cleared once a photo opens.
    develop_empty_working_set: bool,
    /// Last known 0-based index of the open Develop photo in the Working Set
    /// (used so Step 5 `[ Next photo → ]` still advances if editing removes
    /// the active photo from an `Edited: Unedited` Working Set).
    last_develop_working_set_index: Option<usize>,
    develop_step: DevelopStep,
    tech_ui: TechnicalUiState,
    wb_ui: ExposureWbUiState,
    color_ui: ColorGradingUiState,
    masks_ui: MasksUiState,
    virtual_edit_ui: VirtualEditUiState,
    crop_overlay: CropOverlayState,
    spot_overlay: SpotOverlayState,
    mask_overlay: MaskOverlayState,
    preset_worker: Option<PresetWorker>,
    presets: Vec<PresetDefinition>,
    export_presets: Vec<ExportPresetDefinition>,
    ir_profiles: Vec<IrProfileDefinition>,
    preset_dialog: PresetDialogState,
    wb_sample_in_flight: bool,
    auto_wb_in_flight: bool,
    auto_tone_in_flight: bool,
    auto_wb_and_tone_in_flight: bool,
    settings_open: bool,
    settings_dialog: SettingsDialogState,
    storage_entries: Vec<StorageEntry>,
    map_cache_stats: Option<MapTileCacheStats>,
    map_cache_rx: Option<mpsc::Receiver<Result<MapTileCacheStats, String>>>,
    settings_worker: Option<SettingsWorker>,
    preferences: AppPreferences,
    import_history: Vec<ImportHistoryEntry>,
    collections: Vec<CollectionRecord>,
    smart_collections: Vec<SmartCollectionRecord>,
    camera_defaults: Vec<CameraDefaultRecord>,
    recent_import_files: Vec<PathBuf>,
    recent_imports_next_expiry: Option<i64>,
    settings_error: Option<String>,
    index_worker: Option<IndexWorker>,
    index_progress: IndexProgress,
    index_activity_started: Option<Instant>,
    index_stats: Option<IndexStats>,
    index_busy_throttled: bool,
    edit_thumb_worker: Option<EditThumbWorker>,
    edit_thumb_paused: bool,
    edit_thumb_generation: u64,
    edit_thumb_lens_db_ptr: Option<usize>,
    pending_develop_thumb: Option<PendingDevelopThumb>,
    sidecar_worker: Option<SidecarWorker>,
    sidecar_generation: u64,
    active_sidecar: Option<ActiveSidecar>,
    sidebar: SidebarState,
    library: LibraryState,
    tag_editor: TagEditorState,
    all_tags: Vec<TagChoice>,
    pending_import_start: Option<(u64, ImportStartRequest)>,
    import_fp_token: u64,
    adjustment_clipboard: Option<AdjustmentState>,
    paste_mask: AdjustmentPasteMask,
    library_dialog: LibraryDialogState,
    stack_dialog: StackDialogState,
    stack_job: Option<RunningStackJob>,
    multi_selection_bytes: Option<(Vec<PathBuf>, u64)>,
    filmstrip: FilmstripState,
    /// Metadata of the currently selected file, snapshotted at selection
    /// time for the right sidebar.
    file_info: Option<FileInfo>,
    /// Embedded Cull workspace; `Some` while on Cull with a non-empty pass.
    /// Dropped on stage switch, releasing its preview worker and GPU texture.
    cull: Option<CullWorkspace>,
    /// Prevents auto-reopening Cull after the user trashes the final photo in
    /// the pass; cleared on next entry into Cull.
    cull_emptied_by_trash: bool,
    /// Embedded GPS workspace; `Some` while on GPS. Dropped on stage exit so
    /// its map tile worker threads and tile GPU textures are freed immediately.
    gps: Option<GpsWorkspace>,
    /// Embedded Import workspace; `Some` while on Import. Dropped on stage
    /// exit so its thumbnail worker, mount watcher, and textures are freed.
    import: Option<ImportWorkspace>,
    /// Background file import job currently running; survives switching away
    /// from Import and feeds the `Import` header tab's progress fill.
    import_job: Option<RunningImport>,
    /// Modal completion dialog shown when a background import finishes.
    import_completion_dialog: Option<ImportCompletion>,
    /// Embedded Export workspace; `Some` while on Export. Dropped on stage exit
    /// so any lazily spawned extra-folder `ThumbWorker`, `MountWatcher`, and
    /// extra-folder textures are freed immediately.
    export: Option<ExportWorkspace>,
    /// Background full-resolution export job currently running, rendered as a
    /// live progress fill on the `Export` header tab.
    export_job: Option<RunningExport>,
    /// One-line status summary (import/export/WB/errors), shown in the footer.
    footer_message: Option<String>,
    /// One-click undo payload offered in the footer after an extreme-IR
    /// auto-switch from `Camera` to `Raw Sensor` + `Wide`.
    footer_undo: Option<FooterUndoAction>,
}

struct FooterUndoAction {
    path: PathBuf,
    previous_profile: ColorProfile,
    previous_wb_range: WbRange,
    previous_explicit: bool,
}

struct RunningImport {
    done: usize,
    total: usize,
    current_file: String,
    mode: ImportMode,
    handle: ImportHandle,
}

struct RunningStackJob {
    mode: StackMode,
    stage: String,
    done: usize,
    total: usize,
    handle: StackJobHandle,
}

struct RunningExport {
    done: usize,
    total: usize,
    current_file: String,
    handle: ExportHandle,
}

struct PendingDevelopThumb {
    path: PathBuf,
    edit_id: Uuid,
    adjustments_hash: i64,
    thumb: ThumbImage,
    due: Instant,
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
        loaded_settings: LoadedSettings,
        settings_error: Option<String>,
    ) -> Self {
        let LoadedSettings {
            preferences,
            import_history,
            collections,
            smart_collections,
            camera_defaults,
        } = loaded_settings;
        egui_extras::install_image_loaders(&ctx);
        ctx.all_styles_mut(|style| {
            style.spacing.button_padding = egui::vec2(16.0, 8.0);
            style.visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
        });
        let initial_recent = select_recent_imports(&import_history, current_unix_secs());
        let index_wake_ctx = ctx.clone();
        let index_worker = match IndexWorker::spawn_with_wake(move || {
            index_wake_ctx.request_repaint();
        }) {
            Ok(worker) => {
                worker.set_thumb_cap_bytes(preferences.thumb_cache_max_bytes());
                worker.sync_roots(preferences.library_roots.clone(), true);
                Some(worker)
            }
            Err(error) => {
                eprintln!("[lowlab] library index worker unavailable: {error}");
                None
            }
        };
        let mut sidebar = if let Some(ref worker) = index_worker {
            SidebarState::new_with_watch_callback(
                ctx.clone(),
                preferences.library_roots.clone(),
                preferences.folders_only,
                worker.path_change_callback(),
            )
        } else {
            SidebarState::new(
                ctx.clone(),
                preferences.library_roots.clone(),
                preferences.folders_only,
            )
        };
        sidebar.set_recent_imports_count(initial_recent.files.len());
        sidebar.set_collections(collections.clone());
        sidebar.set_smart_collections(smart_collections.clone());
        let mut library = LibraryState::new(
            preferences.include_subfolders,
            preferences.separate_by_folder,
            preferences.show_only_images,
            preferences.library_sort,
            preferences.library_sort_asc,
        );
        library.set_map_provider(preferences.map_tile_provider);
        library.set_map_policy(preferences.map_tile_policy());
        if let Some(ref worker) = index_worker {
            library.attach_index(worker.handle());
        }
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
        let edit_thumb_wake_ctx = ctx.clone();
        let edit_thumb_worker = match EditThumbWorker::spawn(move || {
            edit_thumb_wake_ctx.request_repaint();
        }) {
            Ok(worker) => {
                worker.set_camera_defaults(camera_defaults.clone());
                Some(worker)
            }
            Err(error) => {
                eprintln!("[lowlab] edit thumbnail worker unavailable: {error}");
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
        let initial_develop_step = resolve_develop_landing_step(&preferences);
        let storage_entries = build_storage_entries();
        Self {
            state,
            viewport: ViewportState::new(),
            texture: None,
            uploaded_generation: 0,
            mask_overlay_texture: None,
            uploaded_mask_overlay_generation: 0,
            initial_file,
            workspace: Workspace::Library,
            left_sidebar_open: true,
            develop_empty_working_set: false,
            last_develop_working_set_index: None,
            develop_step: initial_develop_step,
            tech_ui: TechnicalUiState::default(),
            wb_ui: ExposureWbUiState::default(),
            color_ui: ColorGradingUiState::default(),
            masks_ui: MasksUiState::default(),
            virtual_edit_ui: VirtualEditUiState::default(),
            crop_overlay: CropOverlayState::default(),
            spot_overlay: SpotOverlayState::default(),
            mask_overlay: MaskOverlayState::default(),
            preset_worker,
            presets: presets::builtin_presets(),
            export_presets: export_presets::builtin_export_presets(),
            ir_profiles: ir_profiles::builtin_ir_profiles(),
            preset_dialog: PresetDialogState::default(),
            wb_sample_in_flight: false,
            auto_wb_in_flight: false,
            auto_tone_in_flight: false,
            auto_wb_and_tone_in_flight: false,
            settings_open: false,
            settings_dialog: SettingsDialogState::default(),
            storage_entries,
            map_cache_stats: None,
            map_cache_rx: None,
            sidebar,
            library,
            tag_editor: TagEditorState::default(),
            all_tags: Vec::new(),
            pending_import_start: None,
            import_fp_token: 0,
            adjustment_clipboard: None,
            paste_mask: AdjustmentPasteMask::default(),
            library_dialog: LibraryDialogState::None,
            stack_dialog: StackDialogState::default(),
            stack_job: None,
            multi_selection_bytes: None,
            filmstrip: FilmstripState::new(),
            settings_worker,
            preferences,
            import_history,
            collections,
            smart_collections,
            camera_defaults,
            recent_import_files: initial_recent.files,
            recent_imports_next_expiry: initial_recent.next_expiry_at,
            index_worker,
            index_progress: IndexProgress::default(),
            index_activity_started: None,
            index_stats: None,
            index_busy_throttled: false,
            edit_thumb_worker,
            edit_thumb_paused: false,
            edit_thumb_generation: 0,
            edit_thumb_lens_db_ptr: None,
            pending_develop_thumb: None,
            sidecar_worker,
            sidecar_generation: 0,
            active_sidecar: None,
            footer_message: settings_error.clone().or(sidecar_error),
            footer_undo: None,
            settings_error,
            file_info: None,
            cull: None,
            cull_emptied_by_trash: false,
            gps: None,
            import: None,
            import_job: None,
            import_completion_dialog: None,
            export: None,
            export_job: None,
        }
    }
}

impl Drop for LowLabApp {
    fn drop(&mut self) {
        self.flush_pending_develop_thumb();
    }
}

impl eframe::App for LowLabApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.dispatch_initial_file();

        match self.state.poll_worker() {
            PollOutcome::NewImage => {
                self.viewport.notify_new_image();
                self.apply_camera_default_to_active_sidecar();
            }
            PollOutcome::PreviewUpdated { size_changed: true } => {
                self.viewport.notify_new_image();
            }
            PollOutcome::PreviewUpdated {
                size_changed: false,
            }
            | PollOutcome::None => {}
        }
        if let Some((path, adjustments, thumb)) = self.state.take_rendered_thumb() {
            self.handle_develop_rendered_thumb(ctx, path, adjustments, thumb);
        }
        if let Some(due) = self.pending_develop_thumb.as_ref().map(|p| p.due) {
            let now = Instant::now();
            if now >= due {
                self.flush_pending_develop_thumb();
            } else {
                ctx.request_repaint_after(due.saturating_duration_since(now));
            }
        }
        if let Some(db) = self.state.lens_db() {
            let ptr = Arc::as_ptr(db) as usize;
            if self.edit_thumb_lens_db_ptr != Some(ptr) {
                self.edit_thumb_lens_db_ptr = Some(ptr);
                if let Some(worker) = self.edit_thumb_worker.as_ref() {
                    worker.set_lens_db(Arc::clone(db));
                }
            }
        }
        if let Some(sample) = self.state.take_wb_sample() {
            self.wb_sample_in_flight = false;
            self.auto_wb_in_flight = false;
            let has_camera_matrix = self
                .active_raw_metadata()
                .map(|m| m.camera_to_srgb != pipeline::ColorMatrix::IDENTITY)
                .unwrap_or(false);
            let mut applied = false;
            let mut auto_switched = false;
            let mut undo_payload = None;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == sample.path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        let neg_active = edit.adjustments.technical.negative.is_active();
                        let norm = &mut edit.adjustments.normalization;
                        norm.wb_custom_mul = Some(sample.multipliers);
                        norm.wb_temperature = 0.0;
                        norm.wb_tint = 0.0;

                        if pipeline::is_extreme_wb_cast(sample.multipliers)
                            && norm.color_profile == ColorProfile::CameraDefault
                            && has_camera_matrix
                            && !neg_active
                        {
                            undo_payload = Some(FooterUndoAction {
                                path: sample.path.clone(),
                                previous_profile: norm.color_profile,
                                previous_wb_range: norm.wb_range,
                                previous_explicit: norm.color_profile_explicit,
                            });
                            norm.color_profile = ColorProfile::RawSensorIdentity;
                            norm.wb_range = WbRange::Wide;
                            norm.color_profile_explicit = false;
                            auto_switched = true;
                        }
                        applied = true;
                    }
                }
            }
            if applied {
                if auto_switched {
                    self.wb_ui.request_full_spectrum_open(true);
                    self.wb_ui.last_seen_profile = Some(ColorProfile::RawSensorIdentity);
                    self.footer_undo = undo_payload;
                    self.footer_message = Some(format!(
                        "Extreme IR/UV cast detected · switched to Raw Sensor + Wide (R {:.2} · G {:.2} · B {:.2})",
                        sample.multipliers[0], sample.multipliers[1], sample.multipliers[2],
                    ));
                } else {
                    self.footer_undo = None;
                    self.footer_message = Some(match sample.source {
                        WbSampleSource::Auto => format!(
                            "Auto WB · R {:.2} · G {:.2} · B {:.2}",
                            sample.multipliers[0], sample.multipliers[1], sample.multipliers[2],
                        ),
                        WbSampleSource::Pipette => {
                            let sensor_clip = self
                                .active_raw_metadata()
                                .map(|m| m.sensor_clip)
                                .unwrap_or([1.0, 1.0, 1.0]);
                            let quality =
                                pipeline::classify_wb_sample(sample.sampled_rgb, sensor_clip);
                            if let Some(channels) = quality.clipped_channel_names() {
                                format!(
                                    "WB sample clipped in {channels} — click a midtone neutral area or foliage · R {:.2} · G {:.2} · B {:.2}",
                                    sample.multipliers[0],
                                    sample.multipliers[1],
                                    sample.multipliers[2],
                                )
                            } else if quality.near_black {
                                format!(
                                    "WB sample near black — click a brighter neutral area · R {:.2} · G {:.2} · B {:.2}",
                                    sample.multipliers[0],
                                    sample.multipliers[1],
                                    sample.multipliers[2],
                                )
                            } else {
                                format!(
                                    "WB sampled · R {:.2} · G {:.2} · B {:.2} (linear {:.3}, {:.3}, {:.3})",
                                    sample.multipliers[0],
                                    sample.multipliers[1],
                                    sample.multipliers[2],
                                    sample.sampled_rgb[0],
                                    sample.sampled_rgb[1],
                                    sample.sampled_rgb[2],
                                )
                            }
                        }
                    });
                }
                self.dispatch_active_render(RenderMode::Final);
                self.save_active_sidecar();
                ctx.request_repaint();
            }
        }
        if let Some(sample) = self.state.take_auto_tone() {
            self.auto_tone_in_flight = false;
            let mut applied = false;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == sample.path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        let norm = &mut edit.adjustments.normalization;
                        norm.exposure_ev = sample.result.exposure_ev;
                        norm.contrast = sample.result.contrast;
                        norm.highlights = sample.result.highlights;
                        norm.shadows = sample.result.shadows;
                        norm.whites = sample.result.whites;
                        norm.blacks = sample.result.blacks;
                        applied = true;
                    }
                }
            }
            if applied {
                let r = sample.result;
                self.footer_message = Some(format!(
                    "Auto Tone · EV {:+.2} · C {:+.0} · H {:+.0} · S {:+.0} · W {:+.0} · B {:+.0}",
                    r.exposure_ev, r.contrast, r.highlights, r.shadows, r.whites, r.blacks
                ));
                self.dispatch_active_render(RenderMode::Final);
                self.save_active_sidecar();
                ctx.request_repaint();
            }
        }
        if let Some(sample) = self.state.take_auto_wb_and_tone() {
            self.auto_wb_and_tone_in_flight = false;
            let has_camera_matrix = self
                .active_raw_metadata()
                .map(|m| m.camera_to_srgb != pipeline::ColorMatrix::IDENTITY)
                .unwrap_or(false);
            let mut applied = false;
            let mut auto_switched = false;
            let mut undo_payload = None;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == sample.path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        let neg_active = edit.adjustments.technical.negative.is_active();
                        let norm = &mut edit.adjustments.normalization;
                        if let Some(mul) = sample.wb_multipliers {
                            norm.wb_custom_mul = Some(mul);
                            norm.wb_temperature = 0.0;
                            norm.wb_tint = 0.0;
                            if pipeline::is_extreme_wb_cast(mul)
                                && norm.color_profile == ColorProfile::CameraDefault
                                && has_camera_matrix
                                && !neg_active
                            {
                                undo_payload = Some(FooterUndoAction {
                                    path: sample.path.clone(),
                                    previous_profile: norm.color_profile,
                                    previous_wb_range: norm.wb_range,
                                    previous_explicit: norm.color_profile_explicit,
                                });
                                norm.color_profile = ColorProfile::RawSensorIdentity;
                                norm.wb_range = WbRange::Wide;
                                norm.color_profile_explicit = false;
                                auto_switched = true;
                            }
                        }
                        norm.exposure_ev = sample.tone.exposure_ev;
                        norm.contrast = sample.tone.contrast;
                        norm.highlights = sample.tone.highlights;
                        norm.shadows = sample.tone.shadows;
                        norm.whites = sample.tone.whites;
                        norm.blacks = sample.tone.blacks;
                        applied = true;
                    }
                }
            }
            if applied {
                let t = sample.tone;
                if auto_switched {
                    self.wb_ui.request_full_spectrum_open(true);
                    self.wb_ui.last_seen_profile = Some(ColorProfile::RawSensorIdentity);
                    self.footer_undo = undo_payload;
                    self.footer_message = Some(format!(
                        "Auto WB & Tone · Extreme IR/UV cast → Raw Sensor + Wide · EV {:+.2} · C {:+.0} · H {:+.0} · S {:+.0} · W {:+.0} · B {:+.0}",
                        t.exposure_ev, t.contrast, t.highlights, t.shadows, t.whites, t.blacks
                    ));
                } else {
                    self.footer_undo = None;
                    self.footer_message = Some(format!(
                        "Auto WB & Tone · EV {:+.2} · C {:+.0} · H {:+.0} · S {:+.0} · W {:+.0} · B {:+.0}",
                        t.exposure_ev, t.contrast, t.highlights, t.shadows, t.whites, t.blacks
                    ));
                }
                self.dispatch_active_render(RenderMode::Final);
                self.save_active_sidecar();
                ctx.request_repaint();
            }
        }
        if let Some(sample) = self.state.take_negative_base_sample() {
            let mut applied = false;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == sample.path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        edit.adjustments.technical.negative.enabled = true;
                        edit.adjustments.technical.negative.film_base_rgb =
                            Some(sample.film_base_rgb);
                        applied = true;
                    }
                }
            }
            if applied {
                self.tech_ui.active_tool = TechnicalTool::None;
                let mode = self.active_render_mode();
                self.dispatch_active_render(mode);
                self.save_active_sidecar();
                self.footer_message = Some(format!(
                    "Film base sampled · R {:.3} · G {:.3} · B {:.3}",
                    sample.film_base_rgb[0], sample.film_base_rgb[1], sample.film_base_rgb[2],
                ));
                ctx.request_repaint();
            }
        }
        if let Some(analysis) = self.state.take_negative_analysis() {
            let mut applied = false;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == analysis.path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        edit.adjustments.technical.negative.enabled = true;
                        edit.adjustments.technical.negative.film_base_rgb =
                            Some(analysis.film_base_rgb);
                        edit.adjustments.technical.negative.d_min = analysis.d_min;
                        edit.adjustments.technical.negative.d_max = analysis.d_max;
                        applied = true;
                    }
                }
            }
            if applied {
                let mode = self.active_render_mode();
                self.dispatch_active_render(mode);
                self.save_active_sidecar();
                self.footer_message = Some(format!(
                    "Film negative analyzed · base ({:.3}, {:.3}, {:.3}) · D-max {:.2}",
                    analysis.film_base_rgb[0],
                    analysis.film_base_rgb[1],
                    analysis.film_base_rgb[2],
                    analysis.d_max,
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
        let library_poll = self.library.poll(ctx);
        if self.workspace == Workspace::Library {
            self.library.poll_map(ctx);
        }
        if library_poll.cull_flags_changed {
            if let Some(cull) = self.cull.as_mut() {
                cull.sync_scanned_flags(|path| self.library.cull_flag_override(path));
            }
        }
        if library_poll.listing_changed || library_poll.edits_changed {
            self.sync_export_working_set(false);
        }
        if library_poll.listing_changed || library_poll.gps_changed {
            if let Some(gps) = self.gps.as_mut() {
                gps.mark_data_changed();
            }
        }
        if let Some(ws) = self.gps.as_mut() {
            ws.poll(ctx);
        }
        self.poll_map_cache_task();
        self.poll_index(ctx);
        self.poll_edit_thumbs(ctx);
        self.library.tick_debounced_query(ctx);
        let lib_gen = self.library.current_generation();
        if lib_gen != self.edit_thumb_generation {
            self.edit_thumb_generation = lib_gen;
            if let Some(worker) = self.edit_thumb_worker.as_ref() {
                worker.set_generation(lib_gen);
            }
        }
        let edit_thumb_paused =
            self.state.is_busy() || self.export_job.is_some() || self.stack_job.is_some();
        if edit_thumb_paused != self.edit_thumb_paused {
            self.edit_thumb_paused = edit_thumb_paused;
            if let Some(worker) = self.edit_thumb_worker.as_ref() {
                worker.set_paused(edit_thumb_paused);
            }
        }
        let index_busy = matches!(self.state.status(), LoadStatus::Loading { .. })
            || self.state.is_rendering()
            || self.import_job.is_some()
            || self.export_job.is_some();
        if index_busy != self.index_busy_throttled {
            self.index_busy_throttled = index_busy;
            if let Some(worker) = self.index_worker.as_ref() {
                worker.set_busy_throttle(index_busy);
            }
        }
        self.poll_sidecars(ctx);
        self.poll_presets(ctx);
        if let Some(worker) = self.settings_worker.as_ref() {
            for update in worker.drain_updates() {
                match update {
                    SettingsUpdate::SaveFailed(error) => {
                        self.settings_error = Some(error.clone());
                        self.footer_message = Some(format!("Settings were not saved: {error}"));
                    }
                    SettingsUpdate::CollectionsUpdated {
                        collections,
                        created_id,
                    } => {
                        self.collections = collections.clone();
                        self.sidebar.set_collections(collections.clone());
                        self.library.sync_collections(&collections);
                        if let Some(new_id) = created_id {
                            if let Some(col) = self.collections.iter().find(|c| c.id == new_id) {
                                self.footer_message = Some(format!(
                                    "Collection \"{}\" created ({} {})",
                                    col.name,
                                    col.paths.len(),
                                    if col.paths.len() == 1 { "photo" } else { "photos" }
                                ));
                            }
                        }
                        ctx.request_repaint();
                    }
                    SettingsUpdate::CollectionError(error) => {
                        self.footer_message = Some(format!("Collection error: {error}"));
                        ctx.request_repaint();
                    }
                    SettingsUpdate::SmartCollectionsUpdated {
                        smart_collections,
                        created_id,
                    } => {
                        self.smart_collections = smart_collections.clone();
                        self.sidebar
                            .set_smart_collections(smart_collections.clone());
                        self.library.sync_smart_collections(&smart_collections);
                        if let Some(new_id) = created_id {
                            if let Some(sc) = self
                                .smart_collections
                                .iter()
                                .find(|c| c.id == new_id)
                                .cloned()
                            {
                                self.footer_message =
                                    Some(format!("Smart Collection \"{}\" saved", sc.name));
                                self.sidebar.select_smart_collection(sc.id);
                                self.library.request_smart_collection(sc);
                            }
                        }
                        ctx.request_repaint();
                    }
                    SettingsUpdate::SmartCollectionError(error) => {
                        self.footer_message = Some(format!("Smart Collection error: {error}"));
                        ctx.request_repaint();
                    }
                    SettingsUpdate::CameraDefaultsUpdated(defaults) => {
                        self.camera_defaults = defaults.clone();
                        if let Some(worker) = self.edit_thumb_worker.as_ref() {
                            worker.set_camera_defaults(defaults);
                        }
                        ctx.request_repaint();
                    }
                    SettingsUpdate::CameraDefaultError(error) => {
                        self.footer_message = Some(format!("Camera default error: {error}"));
                        ctx.request_repaint();
                    }
                }
            }
        }

        // Embedded Import workspace (drive watcher + thumbnail worker) and
        // app-level background import job.
        if let Some(ws) = self.import.as_mut() {
            ws.poll(ctx);
            self.preferences.import_mode = ws.mode();
            self.preferences.import_include_subfolders = ws.include_subfolders();
            self.preferences.import_raw_only = ws.raw_only();
            self.preferences.import_skip_duplicates = ws.skip_duplicates();
        }
        self.poll_import_job(ctx);
        self.expire_recent_imports_if_due(ctx);

        // Embedded Export workspace (drive watcher + lazy extra-folder thumbs)
        // and app-level background export job.
        if let Some(ws) = self.export.as_mut() {
            ws.poll(ctx);
        }
        self.poll_export_job(ctx);
        self.poll_stack_job(ctx);
        self.stack_dialog.poll_worker(ctx);
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let modal_open = self.settings_open
            || self.preset_dialog.open
            || self.wb_ui.is_modal_open()
            || self.sidebar.is_modal_open()
            || self.library.is_modal_open()
            || self.library_dialog.is_open()
            || self.stack_dialog.is_open()
            || self.import_completion_dialog.is_some()
            || self.gps.as_ref().is_some_and(GpsWorkspace::is_modal_open);

        if let Some(shortcut_target) = header::shortcut_workspace(root_ui.ctx(), modal_open) {
            self.navigate_to(shortcut_target, root_ui.ctx());
        }

        // Develop Step 2 `W` shortcut toggles the White Balance Pipette.
        if !modal_open
            && self.workspace == Workspace::Stage(Stage::Develop)
            && self.develop_step == DevelopStep::ExposureWb
            && self
                .state
                .current()
                .is_some_and(|c| loader::is_raw_path(c.path()))
            && !root_ui.ctx().egui_wants_keyboard_input()
            && root_ui.ctx().input(|input| {
                !input.modifiers.ctrl
                    && !input.modifiers.command
                    && !input.modifiers.alt
                    && input.key_pressed(egui::Key::W)
            })
        {
            self.wb_ui.wb_pipette_active = !self.wb_ui.wb_pipette_active;
        }

        // Develop `Alt+[` / `Alt+]` shortcuts cycle Virtual Edits when >1 edit exists.
        if self.workspace == Workspace::Stage(Stage::Develop) {
            let develop_edit_count = self
                .state
                .current()
                .filter(|c| loader::is_raw_path(c.path()))
                .and_then(|c| {
                    self.active_sidecar
                        .as_ref()
                        .filter(|active| active.path == c.path())
                        .and_then(|active| match &active.state {
                            ActiveSidecarState::Ready { sidecar, .. } => Some(sidecar.edits.len()),
                            _ => None,
                        })
                })
                .unwrap_or(0);
            if let Some(ve_action) = virtual_edits::handle_develop_shortcuts(
                root_ui.ctx(),
                develop_edit_count,
                modal_open || self.virtual_edit_ui.is_editing_text(),
            ) {
                self.handle_virtual_edit_action(ve_action, root_ui.ctx());
            }
        }

        // Develop `Ctrl+C` / `Ctrl+V` / `Ctrl+Shift+V` adjustment shortcuts on
        // the currently open RAW photo (matching Library's shortcuts).
        if !modal_open
            && self.workspace == Workspace::Stage(Stage::Develop)
            && !root_ui.ctx().egui_wants_keyboard_input()
            && !self.virtual_edit_ui.is_editing_text()
        {
            if let Some(active_raw) = self
                .state
                .current()
                .map(|c| c.path().to_path_buf())
                .filter(|p| loader::is_raw_path(p))
            {
                let mut copy_adj = false;
                let mut paste_adj: Option<bool> = None;
                root_ui.ctx().input(|input| {
                    let cmd = input.modifiers.command || input.modifiers.ctrl;
                    let shift = input.modifiers.shift;
                    let alt = input.modifiers.alt;
                    if cmd && !alt && !shift && input.key_pressed(egui::Key::C) {
                        copy_adj = true;
                    } else if cmd && !alt && input.key_pressed(egui::Key::V) {
                        paste_adj = Some(shift);
                    }
                });
                if copy_adj {
                    self.request_copy_adjustments(&active_raw);
                } else if let Some(open_picker) = paste_adj {
                    if self.adjustment_clipboard.is_some() {
                        self.handle_library_action(
                            LibraryAction::PasteAdjustments {
                                paths: vec![active_raw],
                                open_picker,
                            },
                            root_ui.ctx(),
                        );
                    }
                }
            }
        }

        let mut header_outcome = header::HeaderOutcome::default();
        egui::Panel::top("header")
            .exact_size(HEADER_HEIGHT)
            .resizable(false)
            .show(root_ui, |ui| {
                let import_progress = self.import_job.as_ref().map(|job| HeaderJobProgress {
                    done: job.done,
                    total: job.total,
                    current_file: &job.current_file,
                });
                let export_progress = self.export_job.as_ref().map(|job| HeaderJobProgress {
                    done: job.done,
                    total: job.total,
                    current_file: &job.current_file,
                });
                header_outcome = header::show(
                    ui,
                    self.workspace,
                    self.left_sidebar_open,
                    import_progress,
                    export_progress,
                );
            });
        if header_outcome.toggle_left_sidebar {
            self.left_sidebar_open = !self.left_sidebar_open;
        }
        if header_outcome.toggle_settings {
            self.settings_open = !self.settings_open;
            if self.settings_open {
                self.on_settings_opened(root_ui.ctx());
            } else {
                self.settings_dialog.reset_transient_prompts();
            }
        }
        if let Some(target) = header_outcome.select_workspace {
            self.navigate_to(target, root_ui.ctx());
        }

        egui::Panel::bottom("footer")
            .exact_size(FOOTER_HEIGHT)
            .resizable(false)
            .show(root_ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some(job) = self.stack_job.as_ref() {
                        ui.spinner();
                        let frac = if job.total > 0 {
                            (job.done as f32 / job.total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_width(170.0)
                                .text(format!("{} · {}", job.mode.title(), job.stage)),
                        );
                        if ui.small_button("Cancel").clicked() {
                            job.handle.cancel();
                        }
                        ui.separator();
                    }
                    // Unobtrusive background Library Index feedback (delayed
                    // 400 ms so fast no-op startup checks never flicker).
                    let show_index_footer = self.index_progress.is_active()
                        && (self.index_progress.paused
                            || self
                                .index_activity_started
                                .is_some_and(|t| t.elapsed() >= Duration::from_millis(400)));
                    if show_index_footer {
                        match &self.index_progress.phase {
                            IndexPhase::Checking { root } => {
                                if !self.index_progress.paused {
                                    ui.add(egui::Spinner::new().size(12.0));
                                }
                                ui.label(
                                    egui::RichText::new(if self.index_progress.paused {
                                        "Folder check paused"
                                    } else {
                                        "Checking folders…"
                                    })
                                    .weak()
                                    .small(),
                                )
                                .on_hover_text(format!("Checking {}", root.display()));
                            }
                            IndexPhase::Indexing { done, total } => {
                                if !self.index_progress.paused {
                                    ui.add(egui::Spinner::new().size(12.0));
                                }
                                let frac = if *total > 0 {
                                    (*done as f32 / *total as f32).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let label = if self.index_progress.paused {
                                    format!("Indexing paused ({done} / {total})")
                                } else {
                                    format!("Indexing {done} / {total}")
                                };
                                ui.add(
                                    egui::ProgressBar::new(frac)
                                        .desired_width(170.0)
                                        .text(label),
                                );
                            }
                            IndexPhase::Idle => {}
                        }
                        let toggle_label = if self.index_progress.paused {
                            "Resume"
                        } else {
                            "Pause"
                        };
                        if ui.small_button(toggle_label).clicked() {
                            let next = !self.index_progress.paused;
                            self.index_progress.paused = next;
                            if let Some(worker) = self.index_worker.as_ref() {
                                worker.set_paused(next);
                            }
                        }
                        ui.separator();
                    } else if self.index_progress.is_active() {
                        if let Some(started) = self.index_activity_started {
                            let remaining = Duration::from_millis(400)
                                .saturating_sub(started.elapsed());
                            ui.ctx().request_repaint_after(remaining);
                        }
                    }
                    if let Some(message) = self.footer_message.as_ref() {
                        ui.label(egui::RichText::new(message).weak().small());
                    }
                    let can_undo_auto_switch = self.footer_undo.as_ref().is_some_and(|u| {
                        self.state.current().map(|c| c.path()) == Some(u.path.as_path())
                    });
                    if can_undo_auto_switch && ui.small_button("Undo").clicked() {
                        if let Some(undo) = self.footer_undo.take() {
                            if let Some(active) = self
                                .active_sidecar
                                .as_mut()
                                .filter(|a| a.path == undo.path)
                            {
                                if let ActiveSidecarState::Ready { sidecar, .. } =
                                    &mut active.state
                                {
                                    if let Some(edit) = sidecar.active_edit_mut() {
                                        edit.adjustments.normalization.color_profile =
                                            undo.previous_profile;
                                        edit.adjustments.normalization.wb_range =
                                            undo.previous_wb_range;
                                        edit.adjustments.normalization.color_profile_explicit =
                                            undo.previous_explicit;
                                        self.wb_ui.last_seen_profile = Some(undo.previous_profile);
                                    }
                                }
                            }
                            self.footer_message =
                                Some("Reverted Color Profile to Camera (kept sampled WB)".to_string());
                            self.dispatch_active_render(RenderMode::Final);
                            self.save_active_sidecar();
                        }
                    }
                });
            });

        let in_import = self.workspace == Workspace::Stage(Stage::Import);
        let in_export = self.workspace == Workspace::Stage(Stage::Export);
        let mut import_action = ImportAction::default();
        let mut export_action = ExportAction::default();
        if in_import {
            if let Some(ws) = self.import.as_mut() {
                let import_progress = self.import_job.as_ref().map(|job| HeaderJobProgress {
                    done: job.done,
                    total: job.total,
                    current_file: &job.current_file,
                });
                egui::Panel::bottom("import-footer")
                    .exact_size(import::FOOTER_HEIGHT)
                    .resizable(false)
                    .show(root_ui, |ui| {
                        import_action = import::show_footer(ui, ws, import_progress);
                    });
            }
        } else if in_export {
            if let Some(ws) = self.export.as_mut() {
                let export_progress = self.export_job.as_ref().map(|job| HeaderJobProgress {
                    done: job.done,
                    total: job.total,
                    current_file: &job.current_file,
                });
                egui::Panel::bottom("export-footer")
                    .exact_size(export::FOOTER_HEIGHT)
                    .resizable(false)
                    .show(root_ui, |ui| {
                        export_action.merge(export::show_footer(ui, ws, export_progress));
                    });
            }
        }

        let mut sidebar_action = None;
        if self.left_sidebar_open {
            egui::Panel::left("sidebar-left")
                .default_size(LEFT_SIDEBAR_DEFAULT_WIDTH)
                .min_size(LEFT_SIDEBAR_MIN_WIDTH)
                .resizable(true)
                .show(root_ui, |ui| {
                    if in_import {
                        if let Some(ws) = self.import.as_mut() {
                            import::show_sources(ui, ws);
                        }
                    } else if in_export {
                        if let Some(ws) = self.export.as_mut() {
                            if export::show_scope_panel(ui, ws) {
                                export_action.go_to_library = true;
                            }
                        }
                    } else {
                        sidebar_action = sidebar::show(ui, &mut self.sidebar);
                    }
                });
        }
        match sidebar_action {
            Some(SidebarAction::OpenFile(path)) => {
                if self.workspace == Workspace::Stage(Stage::Cull) {
                    if !self.cull.as_mut().is_some_and(|ws| ws.select_path(&path)) {
                        self.open_file(path);
                    }
                } else {
                    self.open_file(path);
                }
            }
            Some(SidebarAction::NavigateAllPhotos) => {
                if self.workspace == Workspace::Stage(Stage::Cull) {
                    self.cull = None;
                    self.cull_emptied_by_trash = false;
                } else if self.workspace == Workspace::Stage(Stage::Gps) {
                    if let Some(ws) = self.gps.as_mut() {
                        ws.mark_data_changed();
                    }
                } else {
                    self.navigate_to(Workspace::Library, root_ui.ctx());
                }
                self.library.request_all_photos();
            }
            Some(SidebarAction::NavigateFolder(path)) => {
                if self.workspace == Workspace::Stage(Stage::Cull) {
                    self.cull = None;
                    self.cull_emptied_by_trash = false;
                } else if self.workspace == Workspace::Stage(Stage::Gps) {
                    if let Some(ws) = self.gps.as_mut() {
                        ws.mark_data_changed();
                    }
                } else {
                    self.navigate_to(Workspace::Library, root_ui.ctx());
                }
                self.library.request_folder(path);
            }
            Some(SidebarAction::NavigateRecentImports) => {
                if self.workspace == Workspace::Stage(Stage::Cull) {
                    self.cull = None;
                    self.cull_emptied_by_trash = false;
                } else if self.workspace == Workspace::Stage(Stage::Gps) {
                    if let Some(ws) = self.gps.as_mut() {
                        ws.mark_data_changed();
                    }
                } else {
                    self.navigate_to(Workspace::Library, root_ui.ctx());
                }
                self.library
                    .request_recent_imports(self.recent_import_files.clone());
            }
            Some(SidebarAction::NavigateTimeline(scope)) => {
                if self.workspace == Workspace::Stage(Stage::Cull) {
                    self.cull = None;
                    self.cull_emptied_by_trash = false;
                } else if self.workspace == Workspace::Stage(Stage::Gps) {
                    if let Some(ws) = self.gps.as_mut() {
                        ws.mark_data_changed();
                    }
                } else {
                    self.navigate_to(Workspace::Library, root_ui.ctx());
                }
                self.library.request_timeline(scope);
            }
            Some(SidebarAction::NavigateCollection(id)) => {
                if let Some(col) = self.collections.iter().find(|c| c.id == id).cloned() {
                    if self.workspace == Workspace::Stage(Stage::Cull) {
                        self.cull = None;
                        self.cull_emptied_by_trash = false;
                    } else if self.workspace == Workspace::Stage(Stage::Gps) {
                        if let Some(ws) = self.gps.as_mut() {
                            ws.mark_data_changed();
                        }
                    } else {
                        self.navigate_to(Workspace::Library, root_ui.ctx());
                    }
                    self.library
                        .request_collection(col.id, col.name, col.paths);
                    self.trigger_collection_healing();
                }
            }
            Some(SidebarAction::NavigateSmartCollection(id)) => {
                if let Some(sc) = self.smart_collections.iter().find(|c| c.id == id).cloned() {
                    if self.workspace == Workspace::Stage(Stage::Cull) {
                        self.cull = None;
                        self.cull_emptied_by_trash = false;
                    } else if self.workspace == Workspace::Stage(Stage::Gps) {
                        if let Some(ws) = self.gps.as_mut() {
                            ws.mark_data_changed();
                        }
                    } else {
                        self.navigate_to(Workspace::Library, root_ui.ctx());
                    }
                    self.library.request_smart_collection(sc);
                }
            }
            Some(SidebarAction::CreateCollection(name)) => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.create_collection(name, Vec::new());
                    root_ui.ctx().request_repaint_after(Duration::from_millis(40));
                } else {
                    self.footer_message =
                        Some("Could not create collection: settings database unavailable".to_string());
                }
            }
            Some(SidebarAction::RenameCollection { id, name }) => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.rename_collection(id, name);
                    root_ui.ctx().request_repaint_after(Duration::from_millis(40));
                } else {
                    self.footer_message =
                        Some("Could not rename collection: settings database unavailable".to_string());
                }
            }
            Some(SidebarAction::DeleteCollection(id)) => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.delete_collection(id);
                    root_ui.ctx().request_repaint_after(Duration::from_millis(40));
                } else {
                    self.footer_message =
                        Some("Could not delete collection: settings database unavailable".to_string());
                }
            }
            Some(SidebarAction::RenameSmartCollection { id, name }) => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.rename_smart_collection(id, name);
                    root_ui.ctx().request_repaint_after(Duration::from_millis(40));
                } else {
                    self.footer_message = Some(
                        "Could not rename Smart Collection: settings database unavailable"
                            .to_string(),
                    );
                }
            }
            Some(SidebarAction::DeleteSmartCollection(id)) => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.delete_smart_collection(id);
                    root_ui.ctx().request_repaint_after(Duration::from_millis(40));
                } else {
                    self.footer_message = Some(
                        "Could not delete Smart Collection: settings database unavailable"
                            .to_string(),
                    );
                }
            }
            Some(SidebarAction::RescanFolder(path)) => {
                if let Some(worker) = self.index_worker.as_ref() {
                    worker.rescan_folder(path.clone());
                    self.footer_message = Some(format!("Rescanning {}…", path.display()));
                }
            }
            Some(SidebarAction::ShowInFileManager(path)) => {
                open_in_file_manager(&path);
            }
            None => {}
        }

        let embedded_rating = self
            .current_image_metadata()
            .and_then(|metadata| metadata.rating);
        let in_develop = self.workspace == Workspace::Stage(Stage::Develop);
        let in_gps = self.workspace == Workspace::Stage(Stage::Gps);
        let gps_working_set_files = if in_gps {
            self.library.working_set_images()
        } else {
            Vec::new()
        };
        let mut gps_outcome = GpsOutcome::default();
        let develop_active_path = (in_develop && !self.develop_empty_working_set)
            .then(|| {
                self.file_info
                    .as_ref()
                    .map(|info| info.path.clone())
                    .or_else(|| self.state.current().map(|c| c.path().to_path_buf()))
            })
            .flatten();
        if let Some(path) = develop_active_path.as_deref() {
            if let Some(idx) = self.library.working_set_index(path) {
                self.last_develop_working_set_index = Some(idx);
            }
        }
        let next_develop_photo = develop_active_path.as_deref().and_then(|path| {
            self.library
                .next_working_set_image(path, self.last_develop_working_set_index)
        });
        let develop_is_raw = develop_active_path
            .as_deref()
            .is_some_and(loader::is_raw_path);
        let mut sidecar_result = SidecarUiResult::default();
        let mut develop_result = DevelopUiResult::default();
        let mut virtual_edit_action: Option<VirtualEditAction> = None;
        let mut multi_select_action: Option<MultiSelectionAction> = None;
        let mut single_group_stack: Option<(StackMode, Vec<PathBuf>)> = None;
        let mut advance_next_photo = false;
        let mut go_to_export = false;
        let show_right_sidebar = self.workspace == Workspace::Library
            || (in_import && self.import.is_some())
            || (in_export && self.export.is_some())
            || (in_gps && self.gps.is_some() && !gps_working_set_files.is_empty())
            || (in_develop && !self.develop_empty_working_set);
        if show_right_sidebar {
            egui::Panel::right("sidebar-right")
                .default_size(RIGHT_SIDEBAR_DEFAULT_WIDTH)
                .min_size(RIGHT_SIDEBAR_MIN_WIDTH)
                .resizable(true)
                .show(root_ui, |ui| {
                    if in_import {
                        if let Some(ws) = self.import.as_mut() {
                            if import::show_destination(ui, ws) {
                                import_action.go_to_library = true;
                            }
                        }
                        return;
                    }
                    if in_export {
                        if let Some(ws) = self.export.as_mut() {
                            export_action.merge(export::show_settings_panel(
                                ui,
                                ws,
                                &self.export_presets,
                            ));
                        }
                        return;
                    }
                    if in_gps {
                        if let Some(ws) = self.gps.as_mut() {
                            let data_view = GpsDataView {
                                files: &gps_working_set_files,
                                thumbs: self.library.thumbs(),
                                metadata: self.library.all_metadata(),
                                gps_overrides: self.library.all_gps_overrides(),
                            };
                            ws.show_right_sidebar(
                                ui,
                                &data_view,
                                self.library.folder(),
                                &mut gps_outcome,
                            );
                        }
                        return;
                    }
                    if in_develop {
                        let current_histogram =
                            self.state.current().map(|current| current.histogram());
                        let camera_default =
                            self.active_develop_camera_default(develop_active_path.as_deref());
                        let reset_all_tooltip = develop_is_raw
                            .then(|| {
                                let path = develop_active_path.as_deref()?;
                                let active = self
                                    .active_sidecar
                                    .as_ref()
                                    .filter(|active| active.path == path)?;
                                let ActiveSidecarState::Ready { sidecar, .. } = &active.state
                                else {
                                    return None;
                                };
                                let edit = sidecar.active_edit()?;
                                (!edit
                                    .adjustments
                                    .is_neutral_for_camera_default(camera_default))
                                .then_some(if camera_default.is_some() {
                                    "Reset all steps back to the camera default"
                                } else {
                                    "Reset all steps to neutral"
                                })
                            })
                            .flatten();
                        if histogram::show(ui, current_histogram, reset_all_tooltip) {
                            self.reset_all_develop_adjustments(camera_default);
                        }
                        if develop_is_raw {
                            if let Some(path) = develop_active_path.as_deref() {
                                ui.add_space(2.0);
                                if let Some(action) = self.show_develop_virtual_edit_bar(ui, path) {
                                    virtual_edit_action = Some(action);
                                }
                            }
                        }
                        ui.separator();

                        // Pinned bottom Back / Next (or Next photo / Export on
                        // Step 5) bar inside the Develop right sidebar.
                        let mut step_nav_action = None;
                        if develop_is_raw {
                            let next_name = next_develop_photo.as_deref().map(file_label);
                            egui::Panel::bottom("develop-step-nav")
                                .exact_size(develop::STEP_NAV_BAR_HEIGHT)
                                .resizable(false)
                                .show(ui, |ui| {
                                    step_nav_action = develop::show_step_nav_bar(
                                        ui,
                                        self.develop_step,
                                        next_name.as_deref(),
                                    );
                                });
                        }
                        match step_nav_action {
                            Some(StepNavAction::GoToStep(step)) if step != self.develop_step => {
                                let previous = self.develop_step;
                                self.develop_step = step;
                                self.on_develop_step_changed(previous);
                            }
                            Some(StepNavAction::NextPhoto) => {
                                advance_next_photo = true;
                            }
                            Some(StepNavAction::GoToExport) => {
                                go_to_export = true;
                            }
                            _ => {}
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
                                    .show(ui, |ui| match self.workspace {
                                        Workspace::Library => {
                                            if self.library.selection_len() > 1 {
                                                let stats = self.library.selection_stats();
                                                let total_bytes = self.cached_multi_selection_bytes();
                                                let active_col = self
                                                    .library
                                                    .active_collection()
                                                    .map(|(id, name)| (id, name.to_string()));
                                                let summary = MultiSelectionSummary {
                                                    count: stats.count,
                                                    raw_count: stats.raw_count,
                                                    total_bytes,
                                                    shared_rating: stats.shared_rating,
                                                    shared_cull: stats.shared_cull,
                                                    has_clipboard: self.adjustment_clipboard.is_some(),
                                                    any_in_group: stats.any_in_group,
                                                    tag_counts: &stats.tag_counts,
                                                    all_tags: &self.all_tags,
                                                    collections: &self.collections,
                                                    active_collection: active_col
                                                        .as_ref()
                                                        .map(|(id, name)| (*id, name.as_str())),
                                                };
                                                multi_select_action = library_inspector::show(
                                                    ui,
                                                    &summary,
                                                    &mut self.tag_editor,
                                                );
                                            } else {
                                                let effective_gps = self.current_effective_gps();
                                                file_info::show(
                                                    ui,
                                                    &self.file_info,
                                                    self.current_image_metadata(),
                                                    self.current_raw_metadata(),
                                                    effective_gps,
                                                );
                                                let selected_image_path = self
                                                    .file_info
                                                    .as_ref()
                                                    .map(|info| info.path.clone());
                                                if let Some(path) = selected_image_path {
                                                    if loader::is_importable_image(&path) {
                                                        sidecar_result = self.show_sidecar_controls(
                                                            ui,
                                                            &path,
                                                            embedded_rating,
                                                        );
                                                        let single_tags = self.current_single_tags(&path);
                                                        if let Some(tag_act) = tag_editor::show_single(
                                                            ui,
                                                            &mut self.tag_editor,
                                                            &single_tags,
                                                            &self.all_tags,
                                                        ) {
                                                            self.apply_single_tag_action(
                                                                &path, tag_act,
                                                            );
                                                        }
                                                        if loader::is_raw_path(&path) {
                                                            if let Some(action) = self
                                                                .show_library_virtual_edits(
                                                                    ui, &path,
                                                                )
                                                            {
                                                                virtual_edit_action = Some(action);
                                                            }
                                                        }
                                                    }
                                                    if let Some(group_members) = self
                                                        .library
                                                        .collapsed_group_members_for_stack(&path)
                                                    {
                                                        let raw_cnt = group_members
                                                            .iter()
                                                            .filter(|p| loader::is_raw_path(p))
                                                            .count();
                                                        ui.add_space(8.0);
                                                        ui.separator();
                                                        ui.add_space(4.0);
                                                        ui.label(
                                                            egui::RichText::new(format!(
                                                                "Image Group ({raw_cnt} RAWs)"
                                                            ))
                                                            .size(13.5)
                                                            .strong(),
                                                        );
                                                        ui.add_space(2.0);
                                                        ui.horizontal(|ui| {
                                                            if ui.button("HDR Stack").clicked() {
                                                                single_group_stack = Some((
                                                                    StackMode::Hdr,
                                                                    group_members.clone(),
                                                                ));
                                                            }
                                                            if ui.button("Focus Stack").clicked() {
                                                                single_group_stack = Some((
                                                                    StackMode::Focus,
                                                                    group_members,
                                                                ));
                                                            }
                                                        });
                                                    }
                                                }
                                            }
                                        }
                                        Workspace::Stage(Stage::Develop) => {
                                            develop_result = self.show_develop_controls(
                                                ui,
                                                develop_active_path.as_deref(),
                                            );
                                        }
                                        Workspace::Stage(_) => {}
                                    });
                            });
                    });
                });
        }
        self.handle_develop_ui_result(develop_result);
        self.handle_sidecar_ui_result(sidecar_result);
        if let Some(action) = virtual_edit_action {
            self.handle_virtual_edit_action(action, root_ui.ctx());
        }
        if let Some(action) = multi_select_action {
            self.handle_multi_selection_action(action, root_ui.ctx());
        }
        if let Some((mode, paths)) = single_group_stack {
            self.open_stack_dialog(mode, paths, root_ui.ctx());
        }
        if advance_next_photo {
            if let Some(next_path) = next_develop_photo {
                let previous = self.develop_step;
                self.develop_step = resolve_develop_landing_step(&self.preferences);
                self.on_develop_step_changed(previous);
                self.open_file(next_path);
            }
        }

        let mut library_action = None;
        egui::CentralPanel::default().show(root_ui, |ui| {
            library_action = self.main_area(
                ui,
                modal_open,
                &mut export_action,
                &gps_working_set_files,
                &mut gps_outcome,
            );
        });
        self.handle_gps_outcome(gps_outcome, root_ui.ctx());
        self.sync_map_provider_from_workspaces();
        if let Some(action) = library_action {
            self.handle_library_action(action, root_ui.ctx());
        }

        if let Some(dialog_action) = library_dialogs::show(
            root_ui.ctx(),
            &mut self.library_dialog,
            &mut self.paste_mask,
            &self.presets,
            &self.collections,
        ) {
            self.handle_library_dialog_action(dialog_action, root_ui.ctx());
        }

        if let Some(StackDialogAction::StartMerge(request)) =
            stack_dialog::show(root_ui.ctx(), &mut self.stack_dialog)
        {
            self.start_stack_job(*request, root_ui.ctx());
        }

        if go_to_export {
            self.navigate_to(Workspace::Stage(Stage::Export), root_ui.ctx());
            root_ui.ctx().request_repaint();
        }

        if let Some(request) = import_action.start_import {
            self.start_import(request, root_ui.ctx());
        } else if import_action.handoff_to_cull {
            self.handoff_recent_imports(Workspace::Stage(Stage::Cull), root_ui.ctx());
        } else if import_action.go_to_library {
            self.navigate_to(Workspace::Library, root_ui.ctx());
        }

        if let Some(completion) = self.import_completion_dialog.clone() {
            if let Some(dialog_action) =
                import::show_completion_dialog(root_ui.ctx(), &completion)
            {
                self.import_completion_dialog = None;
                match dialog_action {
                    ImportCompletionDialogAction::KeepImporting => {
                        if self.workspace != Workspace::Stage(Stage::Import) {
                            self.navigate_to(Workspace::Stage(Stage::Import), root_ui.ctx());
                        }
                    }
                    ImportCompletionDialogAction::GoToLibrary => {
                        self.handoff_recent_imports(Workspace::Library, root_ui.ctx());
                    }
                    ImportCompletionDialogAction::GoToCulling => {
                        self.handoff_recent_imports(Workspace::Stage(Stage::Cull), root_ui.ctx());
                    }
                    ImportCompletionDialogAction::Dismiss => {}
                }
            }
        }

        if self.settings_open {
            let inputs = SettingsDialogInputs {
                preferences: &self.preferences,
                lens_db: self.state.lens_db().map(std::sync::Arc::as_ref),
                index_stats: self.index_stats.as_ref(),
                index_progress: &self.index_progress,
                map_cache_stats: self.map_cache_stats.as_ref(),
                map_cache_busy: self.map_cache_rx.is_some(),
                camera_defaults: &self.camera_defaults,
                storage_entries: &self.storage_entries,
            };
            let settings_res = settings::show(
                root_ui.ctx(),
                &mut self.settings_open,
                &mut self.settings_dialog,
                &inputs,
            );
            self.handle_settings_result(settings_res, root_ui.ctx());
        }

        self.handle_export_action(export_action, root_ui.ctx());

        self.show_presets_modal(root_ui.ctx());

        self.persist_preferences();

        if matches!(self.state.status(), LoadStatus::Loading { .. })
            || self.state.is_rendering()
            || self.wb_sample_in_flight
            || self.auto_wb_in_flight
            || self.auto_tone_in_flight
            || self.auto_wb_and_tone_in_flight
            || self.state.has_preset_thumbs_in_flight()
            || self.state.lens_db().is_none()
            || self.library.is_loading()
            || self
                .cull
                .as_ref()
                .is_some_and(CullWorkspace::is_loading_preview)
            || self.import.as_ref().is_some_and(ImportWorkspace::is_loading)
            || self.export.as_ref().is_some_and(ExportWorkspace::is_loading)
        {
            // Pending decodes, live slider renders, and active thumbnail/preview
            // streams need the loop to keep running.
            root_ui.ctx().request_repaint();
        } else if self.import_job.is_some()
            || self.export_job.is_some()
            || self.library.has_pending_deletes()
        {
            // Background import, export, and trash wake the UI via callback on
            // each update; a gentle fallback timer catches unexpected exits.
            root_ui
                .ctx()
                .request_repaint_after(Duration::from_millis(250));
        } else if self.import.is_some() || self.export.is_some() {
            // Fallback mount scan cadence while idle on Import or Export.
            root_ui
                .ctx()
                .request_repaint_after(Duration::from_secs(1));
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
        if let Some(worker) = self.index_worker.as_ref() {
            worker.files_imported(paths.clone());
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
            worker.remove_trashed_paths(deleted);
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
            .set_recent_imports_count(self.recent_import_files.len());
        if refresh_library_if_active && self.library.is_recent_imports() {
            self.library
                .request_recent_imports(self.recent_import_files.clone());
        }
    }

    fn handoff_recent_imports(&mut self, target: Workspace, ctx: &egui::Context) {
        self.sidebar.select_recent_imports();
        self.library.clear_filters();
        self.library
            .request_recent_imports(self.recent_import_files.clone());
        self.navigate_to(target, ctx);
    }

    fn poll_index(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.index_worker.as_ref() else {
            return;
        };
        let updates = worker.drain_updates();
        if updates.is_empty() {
            return;
        }
        let mut library_outcome = crate::ui::library::LibraryPollOutcome::default();
        for update in updates {
            match update {
                IndexUpdate::QueryResult {
                    generation,
                    rows,
                    non_image_files,
                    missing_files,
                    offline_paths,
                    readiness,
                    camera_choices,
                    lens_choices,
                    tag_choices,
                    total_indexed_count,
                    error,
                } => {
                    self.sidebar.set_total_indexed_count(total_indexed_count);
                    let res = self.library.apply_index_query(
                        generation,
                        rows,
                        non_image_files,
                        missing_files,
                        offline_paths,
                        readiness,
                        camera_choices,
                        lens_choices,
                        tag_choices,
                        error,
                    );
                    library_outcome.listing_changed |= res.listing_changed;
                    library_outcome.cull_flags_changed |= res.cull_flags_changed;
                    library_outcome.edits_changed |= res.edits_changed;
                    library_outcome.gps_changed |= res.gps_changed;
                }
                IndexUpdate::CatalogMetadata { timeline, all_tags } => {
                    self.sidebar.set_timeline(timeline);
                    self.all_tags = all_tags;
                }
                IndexUpdate::FingerprintMatches {
                    generation,
                    matches,
                } => {
                    if let Some(ws) = self.import.as_mut() {
                        ws.apply_fingerprint_matches(generation, matches);
                    }
                }
                IndexUpdate::AllFingerprints {
                    token,
                    fingerprints,
                } => {
                    if self
                        .pending_import_start
                        .as_ref()
                        .is_some_and(|(t, _)| *t == token)
                    {
                        if let Some((_, request)) = self.pending_import_start.take() {
                            self.launch_import(request, Some(fingerprints), ctx);
                        }
                    }
                }
                IndexUpdate::CollectionHealing {
                    relocations,
                    backfills,
                } => {
                    if let Some(worker) = self.settings_worker.as_ref() {
                        if !backfills.is_empty() {
                            worker.backfill_collection_fingerprints(backfills);
                        }
                        if !relocations.is_empty() {
                            let count = relocations.len();
                            worker.relocate_collection_paths(relocations);
                            self.footer_message = Some(format!(
                                "Relocated {count} moved {} in Collections",
                                if count == 1 { "file" } else { "files" }
                            ));
                        }
                    }
                }
                IndexUpdate::ThumbnailReady {
                    generation,
                    path,
                    image,
                    rendered_key,
                    needs_edit_render,
                } => {
                    self.library.apply_index_thumb(
                        ctx,
                        generation,
                        path.clone(),
                        image,
                        rendered_key,
                    );
                    if let Some((edit_id, hash)) = needs_edit_render {
                        if generation == self.library.current_generation() {
                            if let Some(worker) = self.edit_thumb_worker.as_ref() {
                                let in_memory = self.ready_saved_sidecar_for(&path);
                                worker.enqueue(generation, path, edit_id, hash, in_memory);
                            }
                        }
                    }
                }
                IndexUpdate::Progress(progress) => {
                    let became_idle = self.index_progress.is_active() && !progress.is_active();
                    if progress.is_active() {
                        if self.index_activity_started.is_none() {
                            self.index_activity_started = Some(Instant::now());
                        }
                    } else {
                        self.index_activity_started = None;
                        if let Some(added) = progress.completed_added {
                            self.footer_message = Some(format!(
                                "Indexed {added} {}",
                                if added == 1 { "photo" } else { "photos" }
                            ));
                        }
                    }
                    self.library.set_index_scanning(progress.is_active());
                    self.sidebar.set_index_status(
                        progress.total_indexed,
                        progress.scanning_roots.clone(),
                        progress.offline_roots.clone(),
                    );
                    self.index_progress = progress;
                    if became_idle {
                        self.trigger_collection_healing();
                    }
                    if self.settings_open {
                        if let Some(worker) = self.index_worker.as_ref() {
                            worker.request_stats();
                        }
                    }
                }
                IndexUpdate::IndexMutated {
                    affected_dirs,
                    total_indexed,
                } => {
                    self.sidebar.set_total_indexed_count(total_indexed);
                    self.library.on_index_mutated(&affected_dirs);
                }
                IndexUpdate::Stats(stats) => {
                    self.index_stats = Some(stats);
                }
                IndexUpdate::Error(msg) => {
                    eprintln!("[lowlab] index worker: {msg}");
                    self.footer_message = Some(msg);
                }
            }
        }
        if library_outcome.listing_changed
            || library_outcome.cull_flags_changed
            || library_outcome.edits_changed
            || library_outcome.gps_changed
        {
            if let Some(gps) = self.gps.as_mut() {
                gps.mark_data_changed();
            }
        }
        ctx.request_repaint();
    }

    fn poll_edit_thumbs(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.edit_thumb_worker.as_ref() else {
            return;
        };
        let updates = worker.drain_updates();
        if updates.is_empty() {
            return;
        }
        for update in updates {
            match update {
                EditThumbUpdate::Rendered {
                    generation,
                    path,
                    edit_id,
                    adjustments_hash,
                    thumb,
                } => {
                    if let Some(index) = self.index_worker.as_ref() {
                        index.store_edit_thumbnail(
                            path.clone(),
                            edit_id,
                            adjustments_hash,
                            thumb.clone(),
                        );
                    }
                    if generation == self.library.current_generation() {
                        self.library.apply_rendered_edit_thumb(
                            ctx,
                            &path,
                            edit_id,
                            adjustments_hash,
                            &thumb,
                        );
                    }
                }
            }
        }
    }

    fn handle_develop_rendered_thumb(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        adjustments: AdjustmentState,
        thumb: ThumbImage,
    ) {
        let edit_id = self
            .active_sidecar
            .as_ref()
            .filter(|active| active.path == path)
            .and_then(|active| match &active.state {
                ActiveSidecarState::Ready { sidecar, .. } => Some(sidecar.active_edit_id),
                _ => None,
            });
        let Some(edit_id) = edit_id else {
            return;
        };
        let cam_default = self.active_camera_default();
        let saved = adjustments.for_sidecar_save(cam_default);
        let hash = saved.fingerprint_hash();
        if hash == 0 {
            return;
        }

        // Flush any previous photo/edit's debounced thumbnail before replacing.
        let switching_target = self
            .pending_develop_thumb
            .as_ref()
            .is_some_and(|p| p.path != path || p.edit_id != edit_id);
        if switching_target {
            self.flush_pending_develop_thumb();
        }

        self.library
            .set_active_edit_key(&path, Some((edit_id, hash)));
        self.library
            .apply_rendered_edit_thumb(ctx, &path, edit_id, hash, &thumb);

        self.pending_develop_thumb = Some(PendingDevelopThumb {
            path,
            edit_id,
            adjustments_hash: hash,
            thumb,
            due: Instant::now() + DEVELOP_THUMB_PERSIST_DEBOUNCE,
        });
    }

    fn flush_pending_develop_thumb(&mut self) {
        if let Some(pending) = self.pending_develop_thumb.take() {
            if let Some(index) = self.index_worker.as_ref() {
                index.store_edit_thumbnail(
                    pending.path,
                    pending.edit_id,
                    pending.adjustments_hash,
                    pending.thumb,
                );
            }
        }
    }

    /// Returns a normalized clone of `active_sidecar` if it matches `path` and
    /// is loaded, so `EditThumbWorker` never reads stale disk edits while
    /// `SidecarWorker`'s 300 ms debounce is pending.
    fn ready_saved_sidecar_for(&self, path: &Path) -> Option<ImageSidecar> {
        let active = self.active_sidecar.as_ref().filter(|a| a.path == path)?;
        let ActiveSidecarState::Ready { sidecar, .. } = &active.state else {
            return None;
        };
        let mut cloned = sidecar.clone();
        if self.state.current().is_some_and(|c| c.path() == path) {
            let cam_default = self.active_camera_default();
            if let Some(edit) = cloned.active_edit_mut() {
                edit.adjustments = edit.adjustments.for_sidecar_save(cam_default);
            }
        }
        Some(cloned)
    }

    fn start_import(&mut self, request: ImportStartRequest, ctx: &egui::Context) {
        if self.import_job.is_some() || self.pending_import_start.is_some() {
            return;
        }
        if request.settings.skip_duplicates {
            if let Some(worker) = self.index_worker.as_ref() {
                self.import_fp_token = self.import_fp_token.wrapping_add(1);
                let token = self.import_fp_token;
                self.pending_import_start = Some((token, request));
                worker.request_all_fingerprints(token);
                ctx.request_repaint();
                return;
            }
        }
        self.launch_import(request, None, ctx);
    }

    fn launch_import(
        &mut self,
        request: ImportStartRequest,
        known_fingerprints: Option<HashSet<ContentFingerprint>>,
        ctx: &egui::Context,
    ) {
        if self.import_job.is_some() {
            return;
        }
        self.import_completion_dialog = None;
        self.preferences.import_mode = request.settings.mode;
        self.preferences.import_skip_duplicates = request.settings.skip_duplicates;
        let plan = plan_import(&request.files, &request.settings);
        let total = plan.jobs.len();
        if total == 0 {
            let destination = request.settings.destination_folder().ok();
            let summary =
                summarize_import(0, plan.skipped.len(), 0, destination.as_deref());
            self.footer_message = Some(summary.clone());
            let completion = ImportCompletion {
                imported: 0,
                skipped: plan.skipped.len(),
                failed: 0,
                destination,
                summary,
                imported_paths: Vec::new(),
            };
            self.import_completion_dialog = Some(completion.clone());
            if let Some(ws) = self.import.as_mut() {
                ws.on_import_finished(completion, request.settings.mode);
            }
            ctx.request_repaint();
            return;
        }

        let mode = request.settings.mode;
        let wake_ctx = ctx.clone();
        match run_import_with_wake_and_fingerprints(
            plan,
            request.settings,
            known_fingerprints,
            move || {
                wake_ctx.request_repaint();
            },
        ) {
            Ok(handle) => {
                self.import_job = Some(RunningImport {
                    done: 0,
                    total,
                    current_file: String::new(),
                    mode,
                    handle,
                });
                ctx.request_repaint();
            }
            Err(error) => {
                self.footer_message = Some(format!("Could not start import: {error}"));
            }
        }
    }

    fn trigger_collection_healing(&self) {
        let Some(worker) = self.index_worker.as_ref() else {
            return;
        };
        let mut items = Vec::new();
        for col in &self.collections {
            for path in &col.paths {
                items.push(CollectionHealItem {
                    collection_id: col.id,
                    path: path.clone(),
                    fingerprint: col.fingerprints.get(path).copied(),
                });
            }
        }
        if !items.is_empty() {
            worker.heal_collections(items);
        }
    }

    fn current_single_tags(&self, path: &Path) -> Vec<String> {
        if let Some(active) = self.active_sidecar.as_ref().filter(|a| a.path == path) {
            if let ActiveSidecarState::Ready { sidecar, .. } = &active.state {
                return sidecar.metadata.tags.clone();
            }
        }
        self.library.sidecar_tags(path).to_vec()
    }

    fn apply_single_tag_action(&mut self, path: &Path, action: TagEditorAction) {
        match action {
            TagEditorAction::AddTag(tag) => {
                if let Some(active) = self.active_sidecar.as_mut().filter(|a| a.path == path) {
                    if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                        if let Err(err) = sidecar.add_tag(&tag) {
                            self.footer_message = Some(err.to_string());
                            return;
                        }
                        self.library
                            .apply_sidecar_tags(path, sidecar.metadata.tags.clone());
                    }
                } else {
                    let mut tags = self.library.sidecar_tags(path).to_vec();
                    let lower = tag.to_lowercase();
                    if !tags.iter().any(|t| t.to_lowercase() == lower) {
                        tags.push(tag.clone());
                        self.library.apply_sidecar_tags(path, tags);
                    }
                }
                if let Some(worker) = self.sidecar_worker.as_ref() {
                    worker.add_tag(path.to_path_buf(), tag);
                }
            }
            TagEditorAction::RemoveTag(tag) => {
                if let Some(active) = self.active_sidecar.as_mut().filter(|a| a.path == path) {
                    if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                        sidecar.remove_tag(&tag);
                        self.library
                            .apply_sidecar_tags(path, sidecar.metadata.tags.clone());
                    }
                } else {
                    let lower = tag.to_lowercase();
                    let mut tags = self.library.sidecar_tags(path).to_vec();
                    tags.retain(|t| t.to_lowercase() != lower);
                    self.library.apply_sidecar_tags(path, tags);
                }
                if let Some(worker) = self.sidecar_worker.as_ref() {
                    worker.remove_tag(path.to_path_buf(), tag);
                }
            }
        }
    }

    fn apply_batch_tag_action(&mut self, paths: &[PathBuf], action: TagEditorAction) {
        for path in paths {
            if loader::is_importable_image(path) {
                self.apply_single_tag_action(path, action.clone());
            }
        }
    }

    fn open_stack_dialog(&mut self, mode: StackMode, paths: Vec<PathBuf>, ctx: &egui::Context) {
        if self.stack_job.is_some() {
            self.footer_message =
                Some("A stack merge is already running in the background.".to_string());
            return;
        }
        let total = paths.len();
        let raw_paths: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| loader::is_raw_path(p))
            .collect();
        let skipped_non_raw = total.saturating_sub(raw_paths.len());
        if raw_paths.len() < 2 {
            self.footer_message =
                Some("Select at least 2 RAW/DNG images to stack.".to_string());
            return;
        }
        self.stack_dialog.open(mode, raw_paths, skipped_non_raw, ctx);
        ctx.request_repaint();
    }

    fn start_stack_job(&mut self, request: StackJobRequest, ctx: &egui::Context) {
        if self.stack_job.is_some() {
            self.footer_message =
                Some("A stack merge is already running in the background.".to_string());
            return;
        }
        let mode = request.mode;
        let total = request.source_paths.len() * 2 + 1;
        let wake_ctx = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());
        match StackJobHandle::spawn(request, Some(wake)) {
            Ok(handle) => {
                self.stack_job = Some(RunningStackJob {
                    mode,
                    stage: "Starting…".to_string(),
                    done: 0,
                    total,
                    handle,
                });
                self.footer_message = Some(format!("{} started in background…", mode.title()));
                ctx.request_repaint();
            }
            Err(err) => {
                self.footer_message = Some(format!("Could not start {}: {err}", mode.title()));
            }
        }
    }

    fn poll_stack_job(&mut self, ctx: &egui::Context) {
        let Some(job) = self.stack_job.as_mut() else {
            return;
        };
        let mut finished: Option<StackJobUpdate> = None;
        for update in job.handle.drain_updates() {
            match update {
                StackJobUpdate::Progress { stage, done, total } => {
                    job.stage = stage;
                    job.done = done;
                    job.total = total;
                    ctx.request_repaint();
                }
                terminal @ (StackJobUpdate::Completed { .. }
                | StackJobUpdate::Cancelled
                | StackJobUpdate::Failed(_)) => {
                    finished = Some(terminal);
                }
            }
        }
        let Some(terminal) = finished else {
            return;
        };
        self.stack_job = None;
        match terminal {
            StackJobUpdate::Completed {
                mode,
                output_path,
                source_paths,
                group_with_sources,
                open_in_develop,
                elapsed,
            } => {
                let name = file_label(&output_path).to_string();
                if group_with_sources {
                    let mut group_targets = Vec::with_capacity(source_paths.len() + 1);
                    group_targets.push(output_path.clone());
                    group_targets.extend(source_paths);
                    let empty_collapsed = HashSet::new();
                    let mutations = library_groups::plan_group_selection(
                        &group_targets,
                        Some(&output_path),
                        &empty_collapsed,
                        self.library.all_groups(),
                    );
                    self.apply_group_mutations(mutations);
                }
                self.library.refresh_listing();
                self.footer_message = Some(format!(
                    "{} saved {} ({:.1}s)",
                    mode.title(),
                    name,
                    elapsed.as_secs_f32()
                ));
                if open_in_develop && self.workspace == Workspace::Library {
                    self.open_file(output_path);
                }
                ctx.request_repaint();
            }
            StackJobUpdate::Cancelled => {
                self.footer_message = Some("Stack merge cancelled".to_string());
                ctx.request_repaint();
            }
            StackJobUpdate::Failed(err) => {
                self.footer_message = Some(format!("Stack merge failed: {err}"));
                ctx.request_repaint();
            }
            StackJobUpdate::Progress { .. } => {}
        }
    }

    fn poll_import_job(&mut self, ctx: &egui::Context) {
        let Some(job) = self.import_job.as_mut() else {
            return;
        };
        let mut finished: Option<ImportCompletion> = None;
        for update in job.handle.drain_updates() {
            match update {
                ImportUpdate::Progress { done, total, file } => {
                    job.done = done;
                    job.total = total;
                    job.current_file = file;
                    ctx.request_repaint();
                }
                ImportUpdate::Finished {
                    imported,
                    skipped,
                    failed,
                    destination,
                    imported_paths,
                } => {
                    let summary = summarize_import(
                        imported,
                        skipped,
                        failed,
                        destination.as_deref(),
                    );
                    finished = Some(ImportCompletion {
                        imported,
                        skipped,
                        failed,
                        destination,
                        summary,
                        imported_paths,
                    });
                }
            }
        }
        let job_mode = job.mode;
        if let Some(completion) = finished {
            self.import_job = None;
            self.footer_message = Some(completion.summary.clone());
            if !completion.imported_paths.is_empty() {
                self.record_completed_import(completion.imported_paths.clone(), ctx);
            }
            self.import_completion_dialog = Some(completion.clone());
            if let Some(ws) = self.import.as_mut() {
                ws.on_import_finished(completion, job_mode);
            }
            ctx.request_repaint();
        } else if job.handle.is_finished() {
            self.import_job = None;
            let summary = "Import stopped unexpectedly".to_string();
            self.footer_message = Some(summary.clone());
            let completion = ImportCompletion {
                imported: 0,
                skipped: 0,
                failed: 0,
                destination: None,
                summary,
                imported_paths: Vec::new(),
            };
            self.import_completion_dialog = Some(completion.clone());
            if let Some(ws) = self.import.as_mut() {
                ws.on_import_finished(completion, job_mode);
            }
            ctx.request_repaint();
        }
    }

    fn open_export_workspace(&mut self, ctx: &egui::Context) -> ExportWorkspace {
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
        let working_set_files = self.library.working_set_images();
        let edited_paths = self.library.working_set_edited_paths();
        let photo_edits = self.library.snapshot_virtual_edits();
        let current_photo = self
            .file_info
            .as_ref()
            .map(|info| info.path.clone())
            .or_else(|| self.state.current().map(|c| c.path().to_path_buf()))
            .filter(|path| loader::is_importable_image(path));
        let library_selection = self.library.selected_importable_paths();
        let mut ws = ExportWorkspace::open(
            self.sidebar.roots(),
            initial_folder,
            working_set_files,
            edited_paths,
            photo_edits,
            current_photo,
            ExportInitialSettings {
                dest_dir: self.preferences.export_dir.clone(),
                same_as_original: self.preferences.export_same_as_original,
                formats: self.preferences.export_formats,
                jpeg_quality: self.preferences.export_quality,
                tiff_bit_depth: self.preferences.export_tiff_bit_depth,
                tiff_compression: self.preferences.export_tiff_compression,
                png_bit_depth: self.preferences.export_png_bit_depth,
                webp_lossless: self.preferences.export_webp_lossless,
                webp_quality: self.preferences.export_webp_quality,
                max_long_edge: self.preferences.export_max_long_edge,
                dpi: self.preferences.export_dpi,
                remove_metadata: self.preferences.export_remove_metadata,
                remove_gps: self.preferences.export_remove_gps,
                collision: self.preferences.export_collision,
            },
            ctx.clone(),
        );
        ws.set_library_selection(library_selection);
        ws
    }

    fn sync_export_working_set(&mut self, reset_selection: bool) {
        if self.export.is_none() {
            return;
        }
        let working_set_files = self.library.working_set_images();
        let edited_paths = self.library.working_set_edited_paths();
        let photo_edits = self.library.snapshot_virtual_edits();
        let library_selection = self.library.selected_importable_paths();
        if let Some(ws) = self.export.as_mut() {
            ws.sync_working_set(working_set_files, edited_paths, photo_edits, reset_selection);
            ws.set_library_selection(library_selection);
        }
    }

    fn sync_export_preferences_from_workspace(&mut self) {
        let Some(ws) = self.export.as_ref() else {
            return;
        };
        let snapshot = ws.to_initial_settings(self.preferences.export_dir.clone());
        self.preferences.export_dir = snapshot.dest_dir;
        self.preferences.export_same_as_original = snapshot.same_as_original;
        self.preferences.export_formats = snapshot.formats;
        self.preferences.export_quality = snapshot.jpeg_quality;
        self.preferences.export_tiff_bit_depth = snapshot.tiff_bit_depth;
        self.preferences.export_tiff_compression = snapshot.tiff_compression;
        self.preferences.export_png_bit_depth = snapshot.png_bit_depth;
        self.preferences.export_webp_lossless = snapshot.webp_lossless;
        self.preferences.export_webp_quality = snapshot.webp_quality;
        self.preferences.export_max_long_edge = snapshot.max_long_edge;
        self.preferences.export_dpi = snapshot.dpi;
        self.preferences.export_remove_metadata = snapshot.remove_metadata;
        self.preferences.export_remove_gps = snapshot.remove_gps;
        self.preferences.export_collision = snapshot.collision;
    }

    fn handle_export_action(&mut self, action: ExportAction, ctx: &egui::Context) {
        if action.show_left_sidebar {
            self.left_sidebar_open = true;
        }
        if action.clear_working_set_filters {
            self.library.clear_filters();
            self.sync_export_working_set(true);
        }
        if let Some(request) = action.save_preset {
            if let Some(worker) = self.preset_worker.as_ref() {
                worker.save_export_preset(request.name, request.values, request.existing);
            } else if let Some(ws) = self.export.as_mut() {
                ws.set_preset_error("Preset worker unavailable".to_string());
            }
        }
        if let Some((id, path)) = action.delete_preset {
            if let Some(worker) = self.preset_worker.as_ref() {
                worker.delete_export_preset(id, path);
            } else if let Some(ws) = self.export.as_mut() {
                ws.set_preset_error("Preset worker unavailable".to_string());
            }
        }
        if let Some(folder) = action.open_destination_folder {
            open_in_file_manager(&folder);
        }
        if let Some(request) = action.start_export {
            self.start_export(request, ctx);
        } else if action.go_to_library {
            self.navigate_to(Workspace::Library, ctx);
        }
    }

    fn start_export(&mut self, request: ExportStartRequest, ctx: &egui::Context) {
        if self.export_job.is_some() {
            return;
        }
        let (next_dir, next_same_as_original) = match &request.settings.destination {
            ExportDestination::Folder { path } => (Some(path.clone()), false),
            ExportDestination::SameAsOriginal => (self.preferences.export_dir.clone(), true),
        };
        let next_formats = request.settings.formats;
        let next_quality = request.settings.clamped_quality();
        let next_tiff_bit_depth = request.settings.tiff_bit_depth;
        let next_tiff_compression = request.settings.tiff_compression;
        let next_png_bit_depth = request.settings.png_bit_depth;
        let next_webp_lossless = request.settings.webp_lossless;
        let next_webp_quality = request.settings.clamped_webp_quality();
        let next_max_long_edge = request.settings.clamped_max_long_edge();
        let next_dpi = request.settings.clamped_dpi();
        let next_remove_metadata = request.settings.remove_metadata;
        let next_remove_gps = request.settings.remove_gps;
        let next_collision = request.settings.collision;
        if self.preferences.export_dir != next_dir
            || self.preferences.export_same_as_original != next_same_as_original
            || self.preferences.export_formats != next_formats
            || self.preferences.export_quality != next_quality
            || self.preferences.export_tiff_bit_depth != next_tiff_bit_depth
            || self.preferences.export_tiff_compression != next_tiff_compression
            || self.preferences.export_png_bit_depth != next_png_bit_depth
            || self.preferences.export_webp_lossless != next_webp_lossless
            || self.preferences.export_webp_quality != next_webp_quality
            || self.preferences.export_max_long_edge != next_max_long_edge
            || self.preferences.export_dpi != next_dpi
            || self.preferences.export_remove_metadata != next_remove_metadata
            || self.preferences.export_remove_gps != next_remove_gps
            || self.preferences.export_collision != next_collision
        {
            self.preferences.export_dir = next_dir;
            self.preferences.export_same_as_original = next_same_as_original;
            self.preferences.export_formats = next_formats;
            self.preferences.export_quality = next_quality;
            self.preferences.export_tiff_bit_depth = next_tiff_bit_depth;
            self.preferences.export_tiff_compression = next_tiff_compression;
            self.preferences.export_png_bit_depth = next_png_bit_depth;
            self.preferences.export_webp_lossless = next_webp_lossless;
            self.preferences.export_webp_quality = next_webp_quality;
            self.preferences.export_max_long_edge = next_max_long_edge;
            self.preferences.export_dpi = next_dpi;
            self.preferences.export_remove_metadata = next_remove_metadata;
            self.preferences.export_remove_gps = next_remove_gps;
            self.preferences.export_collision = next_collision;
            if let Some(worker) = self.settings_worker.as_ref() {
                worker.save(self.preferences.clone());
            }
        }

        let plan = plan_export_targets(&request.targets, &request.settings);
        let total = plan.total_outputs();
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
            let summary = summarize_export(0, plan.skipped.len(), 0, summary_dest.as_ref());
            self.footer_message = Some(summary.clone());
            if let Some(ws) = self.export.as_mut() {
                ws.on_export_finished(ExportCompletion {
                    exported: 0,
                    skipped: plan.skipped.len(),
                    failed: 0,
                    destination: summary_dest,
                    summary,
                });
            }
            ctx.request_repaint();
            return;
        }

        let target_paths: Vec<PathBuf> = request
            .targets
            .iter()
            .map(|target| target.source.clone())
            .collect();
        let mut in_memory_sidecars = HashMap::new();
        let mut in_memory_gps = self.library.snapshot_gps_overrides_for(&target_paths);
        let cam_default = self.active_camera_default();
        if let Some(active) = self.active_sidecar.as_ref() {
            if let ActiveSidecarState::Ready { sidecar, .. } = &active.state {
                let mut snapshot = sidecar.clone();
                if let Some(edit) = snapshot.active_edit_mut() {
                    edit.adjustments = edit.adjustments.for_sidecar_save(cam_default);
                }
                in_memory_gps.insert(active.path.clone(), snapshot.metadata.gps_override.clone());
                in_memory_sidecars.insert(active.path.clone(), snapshot);
            }
        }
        let context = ExportContext {
            lens_db: self.state.lens_db().cloned(),
            lensfun_extra_dir: self.preferences.lensfun_dir.clone(),
            in_memory_sidecars,
            in_memory_gps,
            camera_defaults: self.camera_defaults.clone(),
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
        let mut finished: Option<ExportCompletion> = None;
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
                    let summary =
                        summarize_export(exported, skipped, failed, destination.as_ref());
                    finished = Some(ExportCompletion {
                        exported,
                        skipped,
                        failed,
                        destination,
                        summary,
                    });
                }
            }
        }
        if let Some(completion) = finished {
            self.export_job = None;
            self.footer_message = Some(completion.summary.clone());
            if let Some(ws) = self.export.as_mut() {
                ws.on_export_finished(completion);
            }
            ctx.request_repaint();
        } else if job.handle.is_finished() {
            self.export_job = None;
            let summary = "Export stopped unexpectedly".to_string();
            self.footer_message = Some(summary.clone());
            if let Some(ws) = self.export.as_mut() {
                ws.on_export_finished(ExportCompletion {
                    exported: 0,
                    skipped: 0,
                    failed: 0,
                    destination: None,
                    summary,
                });
            }
            ctx.request_repaint();
        }
    }

    fn persist_preferences(&mut self) {
        let (
            include_subfolders,
            separate_by_folder,
            show_only_images,
            library_sort,
            library_sort_asc,
        ) = self.library.persistent_settings();
        let preferences = AppPreferences {
            library_roots: self.sidebar.roots().to_vec(),
            folders_only: self.sidebar.folders_only(),
            include_subfolders,
            separate_by_folder,
            show_only_images,
            import_mode: self.preferences.import_mode,
            import_include_subfolders: self.preferences.import_include_subfolders,
            import_raw_only: self.preferences.import_raw_only,
            import_skip_duplicates: self.preferences.import_skip_duplicates,
            library_sort,
            library_sort_asc,
            lensfun_dir: self.preferences.lensfun_dir.clone(),
            export_dir: self.preferences.export_dir.clone(),
            export_same_as_original: self.preferences.export_same_as_original,
            export_formats: self.preferences.export_formats,
            export_quality: self.preferences.export_quality,
            export_tiff_bit_depth: self.preferences.export_tiff_bit_depth,
            export_tiff_compression: self.preferences.export_tiff_compression,
            export_png_bit_depth: self.preferences.export_png_bit_depth,
            export_webp_lossless: self.preferences.export_webp_lossless,
            export_webp_quality: self.preferences.export_webp_quality,
            export_max_long_edge: self.preferences.export_max_long_edge,
            export_dpi: self.preferences.export_dpi,
            export_remove_metadata: self.preferences.export_remove_metadata,
            export_remove_gps: self.preferences.export_remove_gps,
            export_collision: self.preferences.export_collision,
            develop_landing_step: self.preferences.develop_landing_step,
            last_develop_step: self.preferences.last_develop_step,
            preview_max_long_edge: self.preferences.preview_max_long_edge,
            thumb_cache_max_mib: self.preferences.thumb_cache_max_mib,
            map_tile_provider: self.preferences.map_tile_provider,
            map_offline_mode: self.preferences.map_offline_mode,
            map_tile_ttl_days: self.preferences.map_tile_ttl_days,
        };
        if preferences != self.preferences {
            let roots_changed = preferences.library_roots != self.preferences.library_roots;
            self.preferences = preferences.clone();
            if roots_changed {
                if let Some(worker) = self.index_worker.as_ref() {
                    worker.sync_roots(preferences.library_roots.clone(), true);
                }
            }
            if let Some(worker) = self.settings_worker.as_ref() {
                worker.save(preferences);
            } else if self.settings_error.is_none() {
                self.settings_error = Some("Settings database is unavailable".to_string());
                self.footer_message = self.settings_error.clone();
            }
        }
    }

    fn on_settings_opened(&mut self, ctx: &egui::Context) {
        if let Some(worker) = self.index_worker.as_ref() {
            worker.request_stats();
        }
        self.settings_dialog.refresh_lensfun_search_paths();
        self.start_map_tile_cache_scan(ctx);
    }

    fn start_map_tile_cache_scan(&mut self, ctx: &egui::Context) {
        let wake_ctx = ctx.clone();
        self.map_cache_rx = Some(map_tiles::spawn_tile_cache_scan(move || {
            wake_ctx.request_repaint();
        }));
    }

    fn start_map_tile_cache_clear(&mut self, ctx: &egui::Context) {
        let wake_ctx = ctx.clone();
        self.map_cache_rx = Some(map_tiles::spawn_tile_cache_clear(move || {
            wake_ctx.request_repaint();
        }));
    }

    fn poll_map_cache_task(&mut self) {
        let Some(rx) = self.map_cache_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(stats)) => {
                self.map_cache_stats = Some(stats);
                self.map_cache_rx = None;
            }
            Ok(Err(error)) => {
                self.footer_message = Some(format!("Map tile cache error: {error}"));
                self.map_cache_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.map_cache_rx = None;
            }
        }
    }

    /// Keeps `preferences.map_tile_provider` synced two-way when the user
    /// toggles providers directly inside the GPS stage or Library Map toolbar.
    fn sync_map_provider_from_workspaces(&mut self) {
        let gps_provider = self.gps.as_ref().map(GpsWorkspace::map_provider);
        let lib_provider = self.library.map_provider();
        let changed = if let Some(p) = gps_provider.filter(|&p| p != self.preferences.map_tile_provider) {
            Some(p)
        } else if lib_provider != self.preferences.map_tile_provider {
            Some(lib_provider)
        } else {
            None
        };
        if let Some(next_provider) = changed {
            self.preferences.map_tile_provider = next_provider;
            self.library.set_map_provider(next_provider);
            if let Some(ws) = self.gps.as_mut() {
                ws.set_map_provider(next_provider);
            }
            if let Some(worker) = self.settings_worker.as_ref() {
                worker.save(self.preferences.clone());
            }
        }
    }

    fn apply_preferences_live(&mut self, next: AppPreferences) {
        let previous = self.preferences.clone();
        self.preferences = next.clone();

        // Sync Library & Sidebar browsing toggles
        if previous.include_subfolders != next.include_subfolders
            || previous.separate_by_folder != next.separate_by_folder
            || previous.show_only_images != next.show_only_images
        {
            self.library.apply_browsing_preferences(
                next.include_subfolders,
                next.separate_by_folder,
                next.show_only_images,
            );
        }
        if previous.folders_only != next.folders_only {
            self.sidebar.set_folders_only(next.folders_only);
        }

        // Sync active Import workspace defaults if currently open
        if previous.import_mode != next.import_mode
            || previous.import_include_subfolders != next.import_include_subfolders
            || previous.import_raw_only != next.import_raw_only
            || previous.import_skip_duplicates != next.import_skip_duplicates
        {
            if let Some(ws) = self.import.as_mut() {
                ws.apply_default_preferences(
                    next.import_mode,
                    next.import_include_subfolders,
                    next.import_raw_only,
                    next.import_skip_duplicates,
                );
            }
        }

        // Sync Library Index thumbnail cache cap (evicts excess LRU immediately)
        if previous.thumb_cache_max_mib != next.thumb_cache_max_mib {
            if let Some(worker) = self.index_worker.as_ref() {
                worker.set_thumb_cap_bytes(next.thumb_cache_max_bytes());
            }
        }

        // Sync Map provider & offline/TTL policy to GPS & Library Map views
        if previous.map_tile_provider != next.map_tile_provider {
            self.library.set_map_provider(next.map_tile_provider);
            if let Some(ws) = self.gps.as_mut() {
                ws.set_map_provider(next.map_tile_provider);
            }
        }
        let next_policy = next.map_tile_policy();
        if previous.map_tile_policy() != next_policy {
            self.library.set_map_policy(next_policy);
            if let Some(ws) = self.gps.as_mut() {
                ws.set_map_policy(next_policy);
            }
        }

        // Sync Develop preview resolution cap (re-decodes open RAW live)
        if previous.preview_max_long_edge != next.preview_max_long_edge {
            self.state
                .set_preview_max_long_edge(next.preview_max_long_edge as usize);
            self.reopen_active_develop_raw_for_preview_cap();
        }

        if let Some(worker) = self.settings_worker.as_ref() {
            worker.save(next);
        }
    }

    fn reopen_active_develop_raw_for_preview_cap(&mut self) {
        if self.workspace != Workspace::Stage(Stage::Develop) {
            return;
        }
        let active_raw_path = self.state.current().and_then(|current| match &current.content {
            LoadedContent::Raw { path, .. } => Some(path.clone()),
            LoadedContent::Display(_) => None,
        });
        let Some(path) = active_raw_path else {
            return;
        };
        let adjustments = self
            .active_sidecar
            .as_ref()
            .filter(|sc| sc.path == path)
            .and_then(|sc| match &sc.state {
                ActiveSidecarState::Ready { sidecar, .. } => {
                    sidecar.active_edit().map(|edit| edit.adjustments.clone())
                }
                _ => None,
            })
            .unwrap_or_default();
        self.state.open_file_with_adjustments(path, adjustments);
        self.footer_message = Some(format!(
            "Updating Develop preview to {} px…",
            self.preferences.preview_max_long_edge
        ));
    }

    fn handle_settings_result(&mut self, res: SettingsDialogResult, ctx: &egui::Context) {
        if res.reset_preferences {
            let reset = self.preferences.reset_to_defaults_preserving_paths();
            self.apply_preferences_live(reset);
            self.footer_message = Some("Preferences reset to defaults".to_string());
        } else if let Some(updated) = res.updated_preferences {
            self.apply_preferences_live(updated);
        }

        if let Some(paused) = res.set_index_paused {
            if let Some(worker) = self.index_worker.as_ref() {
                worker.set_paused(paused);
            }
        }
        if res.clear_thumbnails {
            if let Some(worker) = self.index_worker.as_ref() {
                worker.clear_thumbnails();
            }
            self.library.clear_thumbnail_textures();
            self.footer_message = Some("Cleared cached Library thumbnails".to_string());
        }
        if res.rebuild_index {
            if let Some(worker) = self.index_worker.as_ref() {
                worker.rebuild_all();
                self.footer_message = Some("Rebuilding Library Index…".to_string());
            }
        }
        if res.clear_map_tile_cache {
            self.library.clear_map_tile_textures();
            if let Some(ws) = self.gps.as_mut() {
                ws.clear_map_tile_textures();
            }
            self.start_map_tile_cache_clear(ctx);
            self.footer_message = Some("Cleared map tile cache".to_string());
        }
        if let Some(next_dir) = res.lensfun_dir_changed {
            self.preferences.lensfun_dir = next_dir.clone();
            if let Some(worker) = self.settings_worker.as_ref() {
                worker.save(self.preferences.clone());
            }
            self.state.reload_lens_db(next_dir);
            self.settings_dialog.refresh_lensfun_search_paths();
            if self.workspace == Workspace::Stage(Stage::Develop) {
                let mode = self.active_render_mode();
                self.dispatch_active_render(mode);
            }
        } else if res.reload_lensfun {
            self.state
                .reload_lens_db(self.preferences.lensfun_dir.clone());
            self.settings_dialog.refresh_lensfun_search_paths();
            if self.workspace == Workspace::Stage(Stage::Develop) {
                let mode = self.active_render_mode();
                self.dispatch_active_render(mode);
            }
            self.footer_message = Some("Reloading Lensfun profiles…".to_string());
        }
        if let Some(record) = res.update_camera_default {
            if let Some(worker) = self.settings_worker.as_ref() {
                let label = record.display_name();
                worker.set_camera_default(record);
                self.footer_message = Some(format!("Updated camera default for {label}"));
            }
        }
        if let Some((make, model)) = res.remove_camera_default {
            if let Some(worker) = self.settings_worker.as_ref() {
                worker.remove_camera_default(make, model.clone());
                self.footer_message = Some(format!("Cleared camera default for {model}"));
            }
        }
        if let Some((target, create_if_missing)) = res.open_storage_path {
            if create_if_missing && !target.exists() {
                if let Err(error) = fs::create_dir_all(&target) {
                    self.footer_message = Some(format!(
                        "Could not create {}: {error}",
                        target.display()
                    ));
                    return;
                }
            }
            if target.exists() {
                open_in_file_manager(&target);
            } else {
                self.footer_message = Some(format!(
                    "Folder does not exist yet: {}",
                    target.display()
                ));
            }
        }
        if res.reload_user_presets {
            if let Some(worker) = self.preset_worker.as_ref() {
                worker.reload();
                self.footer_message = Some("Reloaded user presets and profiles".to_string());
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

    fn current_effective_gps(&self) -> Option<(GpsCoordinates, bool)> {
        let info = self.file_info.as_ref()?;
        let embedded = self
            .current_raw_metadata()
            .and_then(|r| r.gps)
            .and_then(|g| GpsCoordinates::from_libraw(&g))
            .or_else(|| self.current_image_metadata().and_then(|m| m.gps));
        let active_override = self
            .active_sidecar
            .as_ref()
            .filter(|a| a.path == info.path)
            .and_then(|a| match &a.state {
                ActiveSidecarState::Ready { sidecar, .. } => Some(&sidecar.metadata.gps_override),
                _ => None,
            });
        if let Some(override_opt) = active_override {
            let coords = sidecar::resolve_effective_gps(embedded, override_opt.as_ref())?;
            let is_override = matches!(override_opt, Some(sidecar::GpsOverride::Set { .. }));
            return Some((coords, is_override));
        }
        self.library
            .effective_gps(&info.path)
            .or_else(|| embedded.map(|c| (c, false)))
    }

    fn leave_develop_cleanup(&mut self) {
        if self.workspace == Workspace::Stage(Stage::Develop) {
            self.flush_pending_develop_thumb();
            self.exit_technical_tools(true);
            self.wb_ui.wb_pipette_active = false;
            self.exit_masks_overlay();
            self.cancel_presets_dialog_if_open();
        }
    }

    fn leave_stage_cleanup(&mut self, next: Workspace) {
        if self.workspace == next {
            return;
        }
        match self.workspace {
            Workspace::Stage(Stage::Develop) => self.leave_develop_cleanup(),
            Workspace::Stage(Stage::Cull) => {
                // Immediately release preview worker thread and GPU texture;
                // untrashed Red flags stay silently preserved in sidecars.
                self.cull = None;
                self.cull_emptied_by_trash = false;
            }
            Workspace::Stage(Stage::Import) => {
                // Immediately release ThumbWorker, MountWatcher, and session
                // textures; any running `self.import_job` finishes in background.
                self.import = None;
            }
            Workspace::Stage(Stage::Export) => {
                // Preserve configured export defaults, then immediately release
                // any lazily spawned ThumbWorker, MountWatcher, and extra-folder
                // textures; any running `self.export_job` finishes in background.
                self.sync_export_preferences_from_workspace();
                self.export = None;
            }
            Workspace::Stage(Stage::Gps) => {
                // Immediately release MapTileWorker threads and tile GPU textures.
                self.gps = None;
            }
            Workspace::Library => {
                // Release Library Map's MapTileWorker and tile GPU textures on exit.
                self.library.teardown_map();
            }
        }
    }

    /// Centralized shell navigation for header rail clicks, `Ctrl+0..5`
    /// shortcuts, Readiness Strip actions, stage handoffs, and empty-Working-Set
    /// recovery.
    fn navigate_to(&mut self, target: Workspace, ctx: &egui::Context) {
        match target {
            Workspace::Library => {
                self.leave_stage_cleanup(target);
                self.workspace = Workspace::Library;
                self.left_sidebar_open = true;
                self.develop_empty_working_set = false;
            }
            Workspace::Stage(Stage::Import) => {
                self.leave_stage_cleanup(target);
                let entering = self.workspace != target;
                self.workspace = target;
                if entering {
                    self.left_sidebar_open = true;
                }
                if self.import.is_none() {
                    self.import = Some(ImportWorkspace::open(
                        self.sidebar.roots(),
                        self.preferences.import_mode,
                        self.preferences.import_include_subfolders,
                        self.preferences.import_raw_only,
                        self.preferences.import_skip_duplicates,
                        self.index_worker.as_ref().map(IndexWorker::handle),
                        ctx.clone(),
                    ));
                }
            }
            Workspace::Stage(Stage::Cull) => {
                let entering = self.workspace != target;
                self.leave_stage_cleanup(target);
                self.workspace = target;
                if entering {
                    self.left_sidebar_open = true;
                    self.cull_emptied_by_trash = false;
                }
                if self.cull.is_none() && !self.cull_emptied_by_trash {
                    self.try_open_cull_workspace(ctx);
                }
            }
            Workspace::Stage(Stage::Gps) => {
                let entering = self.workspace != target;
                self.leave_stage_cleanup(target);
                self.workspace = target;
                if entering {
                    self.left_sidebar_open = false;
                }
                if self.gps.is_none() {
                    let initial_selection = self
                        .file_info
                        .as_ref()
                        .map(|info| info.path.clone())
                        .or_else(|| self.state.current().map(|c| c.path().to_path_buf()))
                        .filter(|path| loader::is_importable_image(path));
                    let browse_dir = self.library.folder().map(Path::to_path_buf);
                    self.gps = Some(GpsWorkspace::open(
                        initial_selection,
                        browse_dir,
                        self.preferences.map_tile_provider,
                        self.preferences.map_tile_policy(),
                        ctx.clone(),
                    ));
                }
            }
            Workspace::Stage(Stage::Develop) => {
                let entering = self.workspace != target;
                self.leave_stage_cleanup(target);
                self.workspace = target;
                if entering {
                    self.left_sidebar_open = false;
                    self.develop_step = resolve_develop_landing_step(&self.preferences);
                    self.exit_technical_tools(false);
                    self.wb_ui.wb_pipette_active = false;
                    self.exit_masks_overlay();
                }
                self.ensure_develop_working_set_file_opened();
            }
            Workspace::Stage(Stage::Export) => {
                let entering = self.workspace != target;
                self.leave_stage_cleanup(target);
                self.workspace = target;
                if entering {
                    self.left_sidebar_open = true;
                }
                if self.export.is_none() {
                    self.export = Some(self.open_export_workspace(ctx));
                }
            }
        }
    }

    fn try_open_cull_workspace(&mut self, ctx: &egui::Context) -> bool {
        let cullable = self.library.working_set_images();
        if cullable.is_empty() {
            return false;
        }
        let mut flags = HashMap::with_capacity(cullable.len());
        for path in &cullable {
            flags.insert(path.clone(), self.library.cull_flag(path));
        }
        let pending_deletes = self.library.pending_deletes_snapshot();
        self.cull = Some(CullWorkspace::new(
            cullable,
            flags,
            pending_deletes,
            ctx.clone(),
        ));
        true
    }

    fn ensure_develop_working_set_file_opened(&mut self) {
        let working_set = self.library.working_set_images();
        let selected_candidate = self
            .file_info
            .as_ref()
            .map(|info| info.path.clone())
            .or_else(|| self.state.current().map(|c| c.path().to_path_buf()))
            .filter(|path| loader::is_importable_image(path));

        let needs_open = |state: &AppState, path: &Path| {
            state.requested_path() != Some(path)
                || (state.current().is_none() && matches!(state.status(), LoadStatus::Idle))
        };

        if !working_set.is_empty() {
            self.develop_empty_working_set = false;
            let target = selected_candidate
                .filter(|path| working_set.contains(path))
                .unwrap_or_else(|| working_set[0].clone());
            if needs_open(&self.state, &target) {
                self.open_file(target);
            }
            return;
        }

        if !self.library.has_source() {
            if let Some(path) = selected_candidate {
                self.develop_empty_working_set = false;
                if needs_open(&self.state, &path) {
                    self.open_file(path);
                }
                return;
            }
        }

        // Active Library Source (or no source) produced an empty Working Set.
        self.develop_empty_working_set = true;
    }

    fn handle_cull_outcome(&mut self, cull: CullOutcome, ctx: &egui::Context) {
        for (path, flag) in cull.flagged {
            self.library.apply_sidecar_cull(&path, flag);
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

        let mut unique_trash = Vec::new();
        for path in cull.trash_requested {
            if self.library.mark_pending_delete(path.clone()) {
                unique_trash.push(path);
            }
        }
        if !unique_trash.is_empty() {
            if let Some(worker) = self.sidecar_worker.as_ref() {
                worker.trash_images(unique_trash);
                ctx.request_repaint();
            } else {
                let error = "Sidecar worker unavailable".to_string();
                for path in unique_trash {
                    let result = Err(error.clone());
                    self.library.apply_trashed_file(&path, &result);
                    if let Some(ws) = self.cull.as_mut() {
                        ws.on_trash_result(&path, &result);
                    }
                }
                self.footer_message = Some(format!("Could not move to trash: {error}"));
            }
        }

        if cull.clear_filters {
            self.library.clear_filters();
            let refreshed = self.library.working_set_images();
            let mut flags = HashMap::with_capacity(refreshed.len());
            for path in &refreshed {
                flags.insert(path.clone(), self.library.cull_flag(path));
            }
            if let Some(ws) = self.cull.as_mut() {
                ws.replace_working_set(refreshed, flags);
            }
        }

        if cull.handoff_to_gps {
            // If the user entered Cull under `Flag: Unflagged` (e.g. from the
            // Readiness Strip) and flagged every photo, clear only the
            // completed Unflagged filter so surviving photos enter GPS cleanly
            // without auto-filtering to Green.
            if self.library.cull_filter() == CullFlagFilter::Unflagged
                && self.library.working_set_images().is_empty()
                && self.library.has_any_images()
            {
                self.library.clear_cull_filter();
            }
            self.navigate_to(Workspace::Stage(Stage::Gps), ctx);
        }
    }

    fn handle_gps_outcome(&mut self, outcome: GpsOutcome, ctx: &egui::Context) {
        for (path, gps_override) in outcome.gps_updates {
            self.library.apply_sidecar_gps(&path, gps_override.clone());
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    let _ = sidecar.set_gps_override(gps_override.clone());
                }
            }
            if let Some(worker) = self.sidecar_worker.as_ref() {
                worker.set_gps_override(path, gps_override);
            } else {
                self.footer_message =
                    Some("GPS was not saved: sidecar worker unavailable".to_string());
            }
        }
        if let Some(message) = outcome.status_message {
            self.footer_message = Some(message);
        }
        if outcome.clear_filters {
            self.library.clear_filters();
            if let Some(ws) = self.gps.as_mut() {
                ws.mark_data_changed();
            }
        }
        if outcome.handoff_to_develop {
            self.navigate_to(Workspace::Stage(Stage::Develop), ctx);
        }
    }

    fn handle_empty_recovery(
        &mut self,
        stage: Stage,
        action: EmptyRecoveryAction,
        ctx: &egui::Context,
    ) {
        match action {
            EmptyRecoveryAction::ClearFilters => {
                self.library.clear_filters();
                self.cull_emptied_by_trash = false;
                self.navigate_to(Workspace::Stage(stage), ctx);
            }
            EmptyRecoveryAction::GoToLibrary => {
                self.navigate_to(Workspace::Library, ctx);
            }
            EmptyRecoveryAction::OpenImport => {
                self.navigate_to(Workspace::Stage(Stage::Import), ctx);
            }
            EmptyRecoveryAction::BrowseOtherFolders => {
                self.left_sidebar_open = true;
                if let Some(ws) = self.export.as_mut() {
                    ws.expand_other_folders();
                }
            }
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

    fn cached_multi_selection_bytes(&mut self) -> Option<u64> {
        let paths = self.library.selected_paths();
        if let Some((cached_paths, total)) = self.multi_selection_bytes.as_ref() {
            if *cached_paths == paths {
                return Some(*total);
            }
        }
        let mut total = 0u64;
        for path in &paths {
            if let Ok(meta) = std::fs::metadata(path) {
                total = total.saturating_add(meta.len());
            }
        }
        self.multi_selection_bytes = Some((paths, total));
        Some(total)
    }

    fn handle_library_action(&mut self, action: LibraryAction, ctx: &egui::Context) {
        match action {
            LibraryAction::SelectionChanged(primary) => {
                self.multi_selection_bytes = None;
                if let Some(path) = primary {
                    self.select_library_file(path);
                } else {
                    self.file_info = None;
                    self.active_sidecar = None;
                }
            }
            LibraryAction::OpenFile(path) => self.open_file(path),
            LibraryAction::SetRating { paths, rating } => self.apply_batch_rating(paths, rating),
            LibraryAction::SetCullFlag { paths, flag } => self.apply_batch_cull_flag(paths, flag),
            LibraryAction::CopyAdjustments(path) => self.request_copy_adjustments(&path),
            LibraryAction::PasteAdjustments { paths, open_picker } => {
                if self.adjustment_clipboard.is_none() {
                    self.footer_message = Some("No copied adjustments to paste".to_string());
                    return;
                }
                if open_picker {
                    self.library_dialog = LibraryDialogState::PasteAdjustments { targets: paths };
                } else {
                    let mask = self.paste_mask;
                    self.apply_batch_paste(paths, mask);
                }
            }
            LibraryAction::OpenBatchPresetPicker(paths) => {
                self.library_dialog = LibraryDialogState::BatchPreset {
                    targets: paths,
                    search: String::new(),
                };
            }
            LibraryAction::RequestResetEdits(paths) => {
                if paths.len() > 1 {
                    self.library_dialog =
                        LibraryDialogState::ConfirmResetEdits { targets: paths };
                } else {
                    self.apply_batch_reset_edits(paths);
                }
            }
            LibraryAction::SelectVirtualEdit { path, edit_id } => {
                self.select_virtual_edit_for_path(&path, edit_id);
            }
            LibraryAction::OpenVirtualEditInDevelop { path, edit_id } => {
                self.select_virtual_edit_for_path(&path, edit_id);
                self.open_file(path);
            }
            LibraryAction::CreateVirtualEdit { paths, duplicate } => {
                let raw_targets: Vec<PathBuf> = paths
                    .into_iter()
                    .filter(|p| loader::is_raw_path(p))
                    .collect();
                if raw_targets.is_empty() {
                    self.footer_message =
                        Some("Virtual Edits are only supported on RAW photos".to_string());
                    return;
                }
                if raw_targets.len() == 1 {
                    let path = &raw_targets[0];
                    let is_active_ready = self.active_sidecar.as_ref().is_some_and(|active| {
                        active.path == *path
                            && matches!(active.state, ActiveSidecarState::Ready { .. })
                    });
                    if is_active_ready {
                        if let Some(ActiveSidecarState::Ready { sidecar, .. }) =
                            self.active_sidecar.as_ref().map(|active| &active.state)
                        {
                            let (target, default_name) = if duplicate {
                                (
                                    InlineEditTarget::DuplicateActive,
                                    sidecar.next_duplicate_edit_name(sidecar.active_edit_name()),
                                )
                            } else {
                                (
                                    InlineEditTarget::CreateBlank,
                                    sidecar.next_blank_edit_name(),
                                )
                            };
                            self.virtual_edit_ui.begin_create(target, default_name);
                        }
                    } else {
                        self.apply_batch_create_virtual_edit(raw_targets, duplicate, None);
                    }
                } else {
                    self.library_dialog = LibraryDialogState::BatchVirtualEdit {
                        targets: raw_targets,
                        duplicate,
                        name_input: String::new(),
                        error: None,
                        focus_input: true,
                    };
                }
            }
            LibraryAction::OpenStackDialog { mode, paths } => {
                self.open_stack_dialog(mode, paths, ctx);
            }
            LibraryAction::GroupPaths {
                paths,
                primary,
                collapsed_groups,
            } => {
                let collapsed_set: HashSet<Uuid> = collapsed_groups.into_iter().collect();
                let mutations = library_groups::plan_group_selection(
                    &paths,
                    primary.as_deref(),
                    &collapsed_set,
                    self.library.all_groups(),
                );
                let count = mutations.len();
                self.apply_group_mutations(mutations);
                if count >= 2 {
                    self.footer_message = Some(format!("Grouped {count} photos"));
                }
            }
            LibraryAction::UngroupPaths(paths) => {
                let mutations =
                    library_groups::plan_ungroup(&paths, self.library.all_groups());
                let count = mutations.len();
                self.apply_group_mutations(mutations);
                if count > 0 {
                    self.footer_message = Some(format!("Ungrouped {count} photos"));
                }
            }
            LibraryAction::SetGroupCover(path) => {
                let mutations = library_groups::plan_set_cover(&path, self.library.all_groups());
                if !mutations.is_empty() {
                    self.apply_group_mutations(mutations);
                    self.footer_message =
                        Some(format!("Set {} as Group Cover", file_label(&path)));
                }
            }
            LibraryAction::AddToCollection {
                collection_id,
                paths,
            } => {
                let name = self
                    .collections
                    .iter()
                    .find(|c| c.id == collection_id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "Collection".to_string());
                let count = paths.len();
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.add_to_collection(collection_id, paths);
                    self.footer_message = Some(format!(
                        "Added {count} {} to \"{name}\"",
                        if count == 1 { "photo" } else { "photos" }
                    ));
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
            LibraryAction::OpenNewCollectionFromSelection(paths) => {
                self.library_dialog = LibraryDialogState::NewCollectionFromSelection {
                    paths,
                    name_input: String::new(),
                    error: None,
                    focus_input: true,
                };
            }
            LibraryAction::RemoveFromCollection {
                collection_id,
                paths,
            } => {
                let count = paths.len();
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.remove_from_collection(collection_id, paths);
                    self.footer_message = Some(format!(
                        "Removed {count} {} from Collection",
                        if count == 1 { "photo" } else { "photos" }
                    ));
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
            LibraryAction::RemoveMissingFromCollection {
                collection_id,
                paths,
            } => {
                let count = paths.len();
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.remove_from_collection(collection_id, paths);
                    self.footer_message = Some(format!(
                        "Removed {count} unavailable {} from Collection",
                        if count == 1 { "entry" } else { "entries" }
                    ));
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
            LibraryAction::CreateSmartCollection { name, query } => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.create_smart_collection(name, query);
                    ctx.request_repaint_after(Duration::from_millis(40));
                } else {
                    self.footer_message = Some(
                        "Could not save Smart Collection: settings database unavailable"
                            .to_string(),
                    );
                }
            }
            LibraryAction::UpdateSmartCollection { id, query } => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.update_smart_collection(id, query);
                    self.footer_message = Some("Updated Smart Collection".to_string());
                    ctx.request_repaint_after(Duration::from_millis(40));
                } else {
                    self.footer_message = Some(
                        "Could not update Smart Collection: settings database unavailable"
                            .to_string(),
                    );
                }
            }
            LibraryAction::ShowInFileManager(path) => open_in_file_manager(&path),
            LibraryAction::FocusTagEditor => {
                self.tag_editor.request_focus();
            }
            LibraryAction::RequestTrash {
                paths,
                collapsed_groups,
            } => {
                self.library_dialog = LibraryDialogState::ConfirmTrash {
                    selected_paths: paths,
                    collapsed_groups,
                };
            }
            LibraryAction::EnterCullUnflagged => {
                self.library.apply_unflagged_cull_filter();
                self.navigate_to(Workspace::Stage(Stage::Cull), ctx);
            }
            LibraryAction::EnterDevelop => {
                self.navigate_to(Workspace::Stage(Stage::Develop), ctx);
            }
            LibraryAction::EnterExport => {
                self.navigate_to(Workspace::Stage(Stage::Export), ctx);
            }
        }
    }

    fn handle_multi_selection_action(
        &mut self,
        action: MultiSelectionAction,
        ctx: &egui::Context,
    ) {
        let paths = self.library.selected_paths();
        if paths.is_empty() {
            return;
        }
        let lib_action = match action {
            MultiSelectionAction::SetRating(rating) => LibraryAction::SetRating { paths, rating },
            MultiSelectionAction::SetCullFlag(flag) => LibraryAction::SetCullFlag { paths, flag },
            MultiSelectionAction::AddTag(tag) => {
                self.apply_batch_tag_action(&paths, TagEditorAction::AddTag(tag));
                return;
            }
            MultiSelectionAction::RemoveTag(tag) => {
                self.apply_batch_tag_action(&paths, TagEditorAction::RemoveTag(tag));
                return;
            }
            MultiSelectionAction::PasteAdjustments { open_picker } => {
                LibraryAction::PasteAdjustments { paths, open_picker }
            }
            MultiSelectionAction::OpenBatchPresetPicker => {
                LibraryAction::OpenBatchPresetPicker(paths)
            }
            MultiSelectionAction::RequestResetEdits => LibraryAction::RequestResetEdits(paths),
            MultiSelectionAction::BatchVirtualEdit { duplicate } => {
                LibraryAction::CreateVirtualEdit { paths, duplicate }
            }
            MultiSelectionAction::OpenStackDialog(mode) => {
                LibraryAction::OpenStackDialog { mode, paths }
            }
            MultiSelectionAction::GroupSelected => {
                let collapsed_groups = self
                    .library
                    .collapsed_groups_in_paths(&paths)
                    .into_iter()
                    .map(|g| g.group_id)
                    .collect();
                LibraryAction::GroupPaths {
                    paths,
                    primary: self.library.primary_selected().map(Path::to_path_buf),
                    collapsed_groups,
                }
            }
            MultiSelectionAction::UngroupSelected => LibraryAction::UngroupPaths(paths),
            MultiSelectionAction::AddToCollection(collection_id) => {
                LibraryAction::AddToCollection {
                    collection_id,
                    paths,
                }
            }
            MultiSelectionAction::NewCollectionFromSelection => {
                LibraryAction::OpenNewCollectionFromSelection(paths)
            }
            MultiSelectionAction::RemoveFromCollection(collection_id) => {
                LibraryAction::RemoveFromCollection {
                    collection_id,
                    paths,
                }
            }
            MultiSelectionAction::RequestTrash => {
                let collapsed_groups = self.library.collapsed_groups_in_paths(&paths);
                LibraryAction::RequestTrash {
                    paths,
                    collapsed_groups,
                }
            }
        };
        self.handle_library_action(lib_action, ctx);
    }

    fn handle_library_dialog_action(&mut self, action: LibraryDialogAction, ctx: &egui::Context) {
        match action {
            LibraryDialogAction::Paste { targets, mask } => self.apply_batch_paste(targets, mask),
            LibraryDialogAction::ApplyPreset {
                targets,
                preset,
                label,
            } => self.apply_batch_preset(targets, preset.map(|p| *p), &label),
            LibraryDialogAction::ResetEdits(targets) => self.apply_batch_reset_edits(targets),
            LibraryDialogAction::Trash(paths) => self.dispatch_trash_paths(paths, ctx),
            LibraryDialogAction::CreateCollectionWithPaths { name, paths } => {
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.create_collection(name, paths);
                    ctx.request_repaint_after(Duration::from_millis(40));
                }
            }
            LibraryDialogAction::BatchVirtualEdit {
                targets,
                duplicate,
                preferred_name,
            } => self.apply_batch_create_virtual_edit(targets, duplicate, preferred_name),
        }
    }

    fn apply_batch_rating(&mut self, paths: Vec<PathBuf>, rating: u8) {
        let mut applied = 0usize;
        for path in paths {
            if !loader::is_importable_image(&path) {
                continue;
            }
            self.library.apply_sidecar_rating(&path, Some(rating));
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    let _ = sidecar.set_rating_override(Some(rating));
                }
            }
            if let Some(worker) = self.sidecar_worker.as_ref() {
                worker.set_rating(path, Some(rating));
            }
            applied += 1;
        }
        if applied > 1 {
            let label = if rating == 0 {
                "Cleared rating".to_string()
            } else {
                format!("Set {rating}★ rating")
            };
            self.footer_message = Some(format!("{label} on {applied} photos"));
        }
    }

    fn apply_batch_cull_flag(&mut self, paths: Vec<PathBuf>, flag: CullFlag) {
        let mut applied = 0usize;
        for path in paths {
            if !loader::is_importable_image(&path) {
                continue;
            }
            self.library.apply_sidecar_cull(&path, flag);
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
            }
            applied += 1;
        }
        if applied > 0 {
            let flag_name = match flag {
                CullFlag::Green => "Green",
                CullFlag::Yellow => "Yellow",
                CullFlag::Red => "Red",
                CullFlag::None => "Clear",
            };
            self.footer_message = Some(format!(
                "Set Cull Flag ({flag_name}) on {applied} {}",
                if applied == 1 { "photo" } else { "photos" }
            ));
        }
    }

    fn request_copy_adjustments(&mut self, path: &Path) {
        if !loader::is_raw_path(path) {
            self.footer_message =
                Some("Copy Adjustments is only supported on RAW photos".to_string());
            return;
        }
        if let Some(active) = self
            .active_sidecar
            .as_ref()
            .filter(|active| active.path == path)
        {
            if let ActiveSidecarState::Ready { sidecar, .. } = &active.state {
                let cam_default = self
                    .state
                    .current()
                    .is_some_and(|c| c.path() == path)
                    .then(|| self.active_camera_default())
                    .flatten();
                let snapshot = sidecar
                    .active_edit()
                    .map(|e| e.adjustments.for_sidecar_save(cam_default))
                    .unwrap_or_default();
                self.adjustment_clipboard = Some(snapshot);
                self.footer_message = Some(format!(
                    "Copied adjustments from {}",
                    file_label(path)
                ));
                return;
            }
        }
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.copy_adjustments(path.to_path_buf());
        } else {
            self.footer_message =
                Some("Could not copy adjustments: sidecar worker unavailable".to_string());
        }
    }

    fn apply_batch_paste(&mut self, paths: Vec<PathBuf>, mask: AdjustmentPasteMask) {
        let Some(source) = self.adjustment_clipboard.clone() else {
            return;
        };
        let mut applied = 0usize;
        let mut skipped = 0usize;
        let mut last_applied_path: Option<PathBuf> = None;
        for path in paths {
            if !loader::is_raw_path(&path) {
                skipped += 1;
                continue;
            }
            let mut active_ready = false;
            let mut active_loading = false;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == path)
            {
                match &mut active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => {
                        if let Some(edit) = sidecar.active_edit_mut() {
                            edit.adjustments.apply_paste(&source, mask);
                        }
                        active_ready = true;
                    }
                    ActiveSidecarState::Loading => {
                        active_loading = true;
                    }
                    ActiveSidecarState::Failed(_) => {}
                }
            }
            if active_ready {
                // Persist via save_active_sidecar so per-camera defaults and
                // Virtual Edit summaries stay identical between memory and
                // disk (avoiding worker-side divergence on partial pastes).
                self.save_active_sidecar();
                if self.workspace == Workspace::Stage(Stage::Develop)
                    && self.state.requested_path() == Some(path.as_path())
                {
                    self.cleanup_develop_tools_after_paste(mask);
                    self.dispatch_active_render(self.active_render_mode());
                }
            } else {
                let optimistic_edited = self.library.is_edited(&path) || !source.is_neutral();
                self.library.apply_sidecar_edited(&path, optimistic_edited);
                if let Some(worker) = self.sidecar_worker.as_ref() {
                    worker.paste_adjustments(path.clone(), source.clone(), mask);
                }
                if active_loading {
                    self.load_sidecar(&path);
                }
            }
            last_applied_path = Some(path);
            applied += 1;
        }
        self.footer_message = Some(format_paste_status(
            applied,
            skipped,
            last_applied_path.as_deref(),
        ));
    }

    /// Resets ephemeral Develop tool state invalidated by pasting adjustment
    /// sections onto the currently open photo.
    fn cleanup_develop_tools_after_paste(&mut self, mask: AdjustmentPasteMask) {
        if mask.spots {
            self.tech_ui.selected_spot = None;
            self.spot_overlay.reset();
        }
        if mask.crop {
            self.tech_ui.horizon_drawing = false;
        }
        if mask.masks {
            self.masks_ui.reset_selection();
            self.exit_masks_overlay();
        }
        if mask.wb_and_profile {
            self.footer_undo = None;
            self.wb_sample_in_flight = false;
            self.auto_wb_in_flight = false;
            self.auto_wb_and_tone_in_flight = false;
        }
        if mask.exposure_and_tone {
            self.auto_tone_in_flight = false;
            self.auto_wb_and_tone_in_flight = false;
        }
    }

    fn apply_batch_preset(
        &mut self,
        paths: Vec<PathBuf>,
        preset: Option<AppliedPreset>,
        label: &str,
    ) {
        let mut applied = 0usize;
        let mut skipped = 0usize;
        for path in paths {
            if !loader::is_raw_path(&path) {
                skipped += 1;
                continue;
            }
            let mut active_has_edits: Option<bool> = None;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        edit.adjustments.apply_preset_snapshot(preset.clone());
                    }
                    active_has_edits = Some(sidecar.has_edits());
                }
            }
            let optimistic_edited =
                active_has_edits.unwrap_or_else(|| self.library.is_edited(&path) || preset.is_some());
            self.library.apply_sidecar_edited(&path, optimistic_edited);
            if let Some(worker) = self.sidecar_worker.as_ref() {
                worker.apply_preset(path, preset.clone());
            }
            applied += 1;
        }
        let verb = if preset.is_some() {
            format!("Applied preset \"{label}\" to")
        } else {
            "Cleared preset on".to_string()
        };
        self.footer_message = Some(format_raw_batch_status(&verb, applied, skipped));
    }

    fn apply_batch_reset_edits(&mut self, paths: Vec<PathBuf>) {
        let mut applied = 0usize;
        let mut skipped = 0usize;
        for path in paths {
            if !loader::is_raw_path(&path) {
                skipped += 1;
                continue;
            }
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    sidecar.reset_active_edits();
                    self.library.apply_sidecar_edits(
                        &path,
                        sidecar.edit_summaries(),
                        sidecar.has_edits(),
                    );
                } else {
                    self.library.apply_sidecar_edited(&path, false);
                }
            } else if let Some(edits) = self.library.virtual_edits(&path).map(|e| e.to_vec()) {
                let mut updated = edits;
                for edit in &mut updated {
                    if edit.is_active {
                        edit.is_edited = false;
                    }
                }
                let still_edited = updated.iter().any(|e| e.is_edited);
                self.library
                    .apply_sidecar_edits(&path, updated, still_edited);
            } else {
                self.library.apply_sidecar_edited(&path, false);
            }
            if let Some(worker) = self.sidecar_worker.as_ref() {
                worker.reset_edits(path);
            }
            applied += 1;
        }
        self.footer_message = Some(format_raw_batch_status("Reset edits on", applied, skipped));
    }

    fn apply_group_mutations(&mut self, mutations: Vec<GroupMutation>) {
        for m in mutations {
            self.library
                .apply_sidecar_group(&m.path, m.group_id, m.group_cover);
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == m.path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    sidecar.set_group(m.group_id, m.group_cover);
                }
            }
            if let Some(worker) = self.sidecar_worker.as_ref() {
                worker.set_group(m.path, m.group_id, m.group_cover);
            }
        }
    }

    fn dispatch_trash_paths(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let mut unique = Vec::new();
        for path in paths {
            if self.library.mark_pending_delete(path.clone()) {
                unique.push(path);
            }
        }
        if unique.is_empty() {
            return;
        }
        if let Some(worker) = self.sidecar_worker.as_ref() {
            let count = unique.len();
            worker.trash_images(unique);
            self.footer_message = Some(format!(
                "Moving {count} {} to Trash…",
                if count == 1 { "photo" } else { "photos" }
            ));
            ctx.request_repaint();
        } else {
            let error = "Sidecar worker unavailable".to_string();
            for path in unique {
                let result = Err(error.clone());
                self.library.apply_trashed_file(&path, &result);
            }
            self.footer_message = Some(format!("Could not move to trash: {error}"));
        }
    }

    fn open_file(&mut self, path: PathBuf) {
        if self.library.is_path_offline(&path) || !path.is_file() {
            self.footer_message = Some(format!(
                "Original file is offline — reconnect its drive to open {} in Develop.",
                file_label(&path)
            ));
            return;
        }
        let entering_develop = self.workspace != Workspace::Stage(Stage::Develop);
        self.flush_pending_develop_thumb();
        self.leave_stage_cleanup(Workspace::Stage(Stage::Develop));
        self.workspace = Workspace::Stage(Stage::Develop);
        self.develop_empty_working_set = false;
        if entering_develop {
            self.develop_step = resolve_develop_landing_step(&self.preferences);
            self.left_sidebar_open = false;
        }
        self.exit_technical_tools(false);
        self.wb_ui.reset_for_new_photo();
        self.wb_sample_in_flight = false;
        self.auto_wb_in_flight = false;
        self.auto_tone_in_flight = false;
        self.auto_wb_and_tone_in_flight = false;
        self.footer_undo = None;
        self.masks_ui.reset_selection();
        self.virtual_edit_ui.reset_for_new_photo();
        self.exit_masks_overlay();
        self.cancel_presets_dialog_if_open();
        self.file_info = FileInfo::from_path(&path);
        self.sidebar.select_file(path.clone());
        self.library.ensure_folder_for_file(&path);
        self.library.sync_external_selection(Some(&path));
        self.last_develop_working_set_index = self.library.working_set_index(&path);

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
        self.virtual_edit_ui.reset_for_new_photo();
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
                            self.library.apply_sidecar_edits(
                                &image,
                                sidecar.edit_summaries(),
                                sidecar.has_edits(),
                            );
                            self.library.apply_sidecar_group(
                                &image,
                                sidecar.metadata.group_id,
                                sidecar.metadata.group_cover,
                            );
                            self.library
                                .apply_sidecar_gps(&image, sidecar.metadata.gps_override.clone());
                            self.library
                                .apply_sidecar_tags(&image, sidecar.metadata.tags.clone());
                            let adjustments = sidecar
                                .active_edit()
                                .map(|edit| edit.adjustments.clone())
                                .unwrap_or_default();
                            active.state = ActiveSidecarState::Ready {
                                sidecar,
                                exists,
                                save_error: None,
                            };
                            self.apply_camera_default_to_active_sidecar();
                            let effective_adjustments = self
                                .active_sidecar
                                .as_ref()
                                .filter(|a| a.path == image)
                                .and_then(|a| match &a.state {
                                    ActiveSidecarState::Ready { sidecar, .. } => {
                                        sidecar.active_edit().map(|e| e.adjustments.clone())
                                    }
                                    _ => None,
                                })
                                .unwrap_or(adjustments);
                            if self.workspace == Workspace::Stage(Stage::Develop)
                                && self.state.requested_path() == Some(image.as_path())
                                && loader::is_raw_path(&image)
                                && !self.state.request_matches(&image, &effective_adjustments)
                            {
                                // Render via cached preview (or fold into an
                                // in-flight OpenFile) without re-decoding.
                                self.state.render_adjustments(image, effective_adjustments);
                            }
                        }
                        Err(error) => active.state = ActiveSidecarState::Failed(error),
                    }
                    ctx.request_repaint();
                }
                SidecarUpdate::Saved {
                    image,
                    summary,
                    result,
                } => {
                    if result.is_ok() {
                        if let Some(summary) = summary {
                            let desired_key = match (
                                summary.active_edit_id,
                                summary.active_edit_is_edited,
                                summary.active_edit_hash,
                            ) {
                                (Some(edit_id), true, hash) if hash != 0 => Some((edit_id, hash)),
                                _ => None,
                            };
                            if desired_key.is_none()
                                && self
                                    .pending_develop_thumb
                                    .as_ref()
                                    .is_some_and(|p| p.path == image)
                            {
                                self.pending_develop_thumb = None;
                            }
                            self.library.apply_sidecar_edits(
                                &image,
                                summary.edits.clone(),
                                summary.has_edits,
                            );
                            self.library
                                .apply_sidecar_tags(&image, summary.tags.clone());
                            let thumb_needs_refresh =
                                self.library.set_active_edit_key(&image, desired_key);
                            if let Some(worker) = self.index_worker.as_ref() {
                                worker.sidecar_saved(image.clone(), summary);
                            }
                            if thumb_needs_refresh {
                                self.library
                                    .request_thumb_refresh_for_paths(vec![image.clone()]);
                            }
                        }
                    }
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
                SidecarUpdate::CopiedAdjustments { image, result } => {
                    match result {
                        Ok(adjustments) => {
                            self.adjustment_clipboard = Some(*adjustments);
                            self.footer_message = Some(format!(
                                "Copied adjustments from {}",
                                file_label(&image)
                            ));
                        }
                        Err(error) => {
                            self.footer_message =
                                Some(format!("Could not copy adjustments: {error}"));
                        }
                    }
                    ctx.request_repaint();
                }
                SidecarUpdate::Trashed { image, result } => {
                    self.library.apply_trashed_file(&image, &result);
                    self.multi_selection_bytes = None;
                    if let Some(ws) = self.cull.as_mut() {
                        ws.on_trash_result(&image, &result);
                        if ws.is_empty() && !ws.has_pending_deletes() {
                            self.cull = None;
                            self.cull_emptied_by_trash = true;
                        }
                    }
                    match result {
                        Ok(()) => {
                            if let Some(worker) = self.index_worker.as_ref() {
                                worker.paths_trashed(vec![image.clone()]);
                            }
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
                            let cleanup =
                                library_groups::plan_single_member_cleanup(self.library.all_groups());
                            if !cleanup.is_empty() {
                                self.apply_group_mutations(cleanup);
                            }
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
        if self.workspace == Workspace::Stage(Stage::Develop)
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
        self.preferences.last_develop_step = self.develop_step.to_persisted();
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
        if self.workspace == Workspace::Stage(Stage::Develop)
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

    fn active_raw_metadata(&self) -> Option<&RawMetadata> {
        let active_path = self.active_sidecar.as_ref().map(|a| a.path.as_path());
        let current = self.state.current()?;
        match &current.content {
            LoadedContent::Raw {
                path: raw_path,
                metadata,
                ..
            } if active_path.is_none_or(|p| p == raw_path.as_path()) => Some(metadata),
            _ => None,
        }
    }

    fn active_camera_default(&self) -> Option<(ColorProfile, WbRange)> {
        let meta = self.active_raw_metadata()?;
        find_camera_default(&self.camera_defaults, &meta.image.make, &meta.image.model)
            .map(|r| (r.color_profile, r.wb_range))
    }

    /// Dynamically applies the configured per-camera `(ColorProfile, WbRange)`
    /// default in memory to an unedited / culled-only RAW in Develop without
    /// writing a sidecar or marking the photo as `"Edited"` in Library.
    fn apply_camera_default_to_active_sidecar(&mut self) {
        if self.workspace != Workspace::Stage(Stage::Develop) {
            return;
        }
        let Some((def_profile, def_range)) = self.active_camera_default() else {
            return;
        };
        let Some(current_path) = self.state.current().map(|c| c.path().to_path_buf()) else {
            return;
        };
        let mut applied_adjustments = None;
        if let Some(active) = self
            .active_sidecar
            .as_mut()
            .filter(|a| a.path == current_path)
        {
            if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                if !sidecar.has_active_edits() {
                    if let Some(edit) = sidecar.active_edit_mut() {
                        if !edit.adjustments.normalization.color_profile_explicit
                            && (edit.adjustments.normalization.color_profile != def_profile
                                || edit.adjustments.normalization.wb_range != def_range)
                        {
                            edit.adjustments.normalization.color_profile = def_profile;
                            edit.adjustments.normalization.wb_range = def_range;
                            applied_adjustments = Some(edit.adjustments.clone());
                        }
                    }
                }
            }
        }
        if let Some(adjustments) = applied_adjustments {
            if !self.state.request_matches(&current_path, &adjustments) {
                self.state.render_adjustments(current_path, adjustments);
            }
        }
    }

    fn save_active_sidecar(&mut self) {
        let cam_default = self.active_camera_default();
        let Some(active) = self.active_sidecar.as_ref() else {
            return;
        };
        let ActiveSidecarState::Ready { sidecar, .. } = &active.state else {
            return;
        };
        let path = active.path.clone();
        let mut sidecar = sidecar.clone();
        if let Some(edit) = sidecar.active_edit_mut() {
            edit.adjustments = edit.adjustments.for_sidecar_save(cam_default);
        }
        let has_edits = sidecar.has_edits();
        let summaries = sidecar.edit_summaries();
        self.library.apply_sidecar_edits(&path, summaries, has_edits);
        if self.workspace != Workspace::Stage(Stage::Develop) {
            let index_summary = SidecarIndexSummary::from_sidecar(&sidecar);
            let desired_key = match (
                index_summary.active_edit_id,
                index_summary.active_edit_is_edited,
                index_summary.active_edit_hash,
            ) {
                (Some(edit_id), true, hash) if hash != 0 => Some((edit_id, hash)),
                _ => None,
            };
            let thumb_needs_refresh = self.library.set_active_edit_key(&path, desired_key);
            if let Some(worker) = self.index_worker.as_ref() {
                worker.sidecar_saved(path.clone(), index_summary);
            }
            if thumb_needs_refresh {
                self.library
                    .request_thumb_refresh_for_paths(vec![path.clone()]);
            }
        }
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.save(path, sidecar);
        }
    }

    fn show_develop_virtual_edit_bar(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
    ) -> Option<VirtualEditAction> {
        let Some(active) = self
            .active_sidecar
            .as_ref()
            .filter(|active| active.path == path)
        else {
            return virtual_edits::show_develop_bar(
                ui,
                None,
                true,
                None,
                &mut self.virtual_edit_ui,
            );
        };
        match &active.state {
            ActiveSidecarState::Loading => virtual_edits::show_develop_bar(
                ui,
                None,
                true,
                None,
                &mut self.virtual_edit_ui,
            ),
            ActiveSidecarState::Failed(error) => virtual_edits::show_develop_bar(
                ui,
                None,
                false,
                Some(error.as_str()),
                &mut self.virtual_edit_ui,
            ),
            ActiveSidecarState::Ready { sidecar, .. } => virtual_edits::show_develop_bar(
                ui,
                Some(sidecar),
                false,
                None,
                &mut self.virtual_edit_ui,
            ),
        }
    }

    fn show_library_virtual_edits(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
    ) -> Option<VirtualEditAction> {
        let Some(active) = self
            .active_sidecar
            .as_ref()
            .filter(|active| active.path == path)
        else {
            return virtual_edits::show_library_inspector_section(
                ui,
                None,
                true,
                None,
                &mut self.virtual_edit_ui,
            );
        };
        match &active.state {
            ActiveSidecarState::Loading => virtual_edits::show_library_inspector_section(
                ui,
                None,
                true,
                None,
                &mut self.virtual_edit_ui,
            ),
            ActiveSidecarState::Failed(error) => virtual_edits::show_library_inspector_section(
                ui,
                None,
                false,
                Some(error.as_str()),
                &mut self.virtual_edit_ui,
            ),
            ActiveSidecarState::Ready { sidecar, .. } => {
                virtual_edits::show_library_inspector_section(
                    ui,
                    Some(sidecar),
                    false,
                    None,
                    &mut self.virtual_edit_ui,
                )
            }
        }
    }

    /// Resets ephemeral Develop viewport tool state when switching Virtual
    /// Edits while keeping the current Develop Step and viewport zoom/pan.
    fn reset_ephemeral_tools_for_edit_switch(&mut self) {
        self.exit_technical_tools(false);
        self.wb_ui.reset_for_new_photo();
        self.wb_sample_in_flight = false;
        self.auto_wb_in_flight = false;
        self.auto_tone_in_flight = false;
        self.auto_wb_and_tone_in_flight = false;
        self.footer_undo = None;
        self.masks_ui.reset_selection();
        self.exit_masks_overlay();
        self.cancel_presets_dialog_if_open();
    }

    fn handle_virtual_edit_action(&mut self, action: VirtualEditAction, ctx: &egui::Context) {
        self.flush_pending_develop_thumb();
        let in_develop = self.workspace == Workspace::Stage(Stage::Develop);
        let cam_default = if in_develop {
            self.active_camera_default()
        } else {
            None
        };

        let mut switched_edit = false;
        let mut open_after: Option<PathBuf> = None;
        let mut status_msg: Option<String> = None;
        let mut mutated = false;

        if let Some(active) = self.active_sidecar.as_mut() {
            let active_path = active.path.clone();
            if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                match action {
                    VirtualEditAction::CreateBlank { name } => {
                        if let Some(prev) = sidecar.active_edit_mut() {
                            prev.adjustments = prev.adjustments.for_sidecar_save(cam_default);
                        }
                        match sidecar.create_edit(name) {
                            Ok(_) => {
                                switched_edit = true;
                                mutated = true;
                            }
                            Err(err) => {
                                status_msg = Some(format!("Could not create edit: {err}"));
                            }
                        }
                    }
                    VirtualEditAction::DuplicateActive { name } => {
                        match sidecar.duplicate_active_with_name(name) {
                            Ok(_) => {
                                switched_edit = true;
                                mutated = true;
                            }
                            Err(err) => {
                                status_msg = Some(format!("Could not duplicate edit: {err}"));
                            }
                        }
                    }
                    VirtualEditAction::Select(id) => {
                        if sidecar.active_edit_id != id {
                            if let Some(prev) = sidecar.active_edit_mut() {
                                prev.adjustments = prev.adjustments.for_sidecar_save(cam_default);
                            }
                            match sidecar.select_edit(id) {
                                Ok(()) => {
                                    switched_edit = true;
                                    mutated = true;
                                }
                                Err(err) => {
                                    status_msg = Some(format!("Could not switch edit: {err}"));
                                }
                            }
                        }
                    }
                    VirtualEditAction::Cycle(delta) => {
                        if let Some(prev) = sidecar.active_edit_mut() {
                            prev.adjustments = prev.adjustments.for_sidecar_save(cam_default);
                        }
                        if sidecar.cycle_edit(delta).is_some() {
                            switched_edit = true;
                            mutated = true;
                        }
                    }
                    VirtualEditAction::Rename { id, name } => match sidecar.rename_edit(id, name) {
                        Ok(()) => {
                            mutated = true;
                        }
                        Err(err) => {
                            status_msg = Some(format!("Could not rename edit: {err}"));
                        }
                    },
                    VirtualEditAction::Delete(id) => {
                        let deleting_active = sidecar.active_edit_id == id;
                        match sidecar.delete_edit(id) {
                            Ok(()) => {
                                if deleting_active {
                                    switched_edit = true;
                                }
                                mutated = true;
                            }
                            Err(err) => {
                                status_msg = Some(format!("Could not delete edit: {err}"));
                            }
                        }
                    }
                    VirtualEditAction::OpenInDevelop(id) => {
                        if sidecar.active_edit_id != id {
                            if let Some(prev) = sidecar.active_edit_mut() {
                                prev.adjustments = prev.adjustments.for_sidecar_save(cam_default);
                            }
                            if sidecar.select_edit(id).is_ok() {
                                mutated = true;
                            }
                        }
                        open_after = Some(active_path);
                    }
                }
            }
        }

        if let Some(msg) = status_msg {
            self.footer_message = Some(msg);
        }
        if mutated {
            self.save_active_sidecar();
        }
        if switched_edit && in_develop {
            self.reset_ephemeral_tools_for_edit_switch();
            self.apply_camera_default_to_active_sidecar();
            self.dispatch_active_render(RenderMode::Final);
            ctx.request_repaint();
        }
        if let Some(path) = open_after {
            self.open_file(path);
        }
    }

    fn select_virtual_edit_for_path(&mut self, path: &Path, edit_id: Uuid) {
        if !loader::is_raw_path(path) {
            return;
        }
        if let Some(edits) = self.library.virtual_edits(path).map(|e| e.to_vec()) {
            let mut updated = edits;
            for edit in &mut updated {
                edit.is_active = edit.id == edit_id;
            }
            let has_edits = updated.iter().any(|e| e.is_edited);
            self.library.apply_sidecar_edits(path, updated, has_edits);
        }
        if let Some(active) = self
            .active_sidecar
            .as_mut()
            .filter(|active| active.path == path)
        {
            if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                if sidecar.select_edit(edit_id).is_ok() {
                    self.save_active_sidecar();
                    return;
                }
            }
        }
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.select_edit(path.to_path_buf(), edit_id);
        }
    }

    fn apply_batch_create_virtual_edit(
        &mut self,
        paths: Vec<PathBuf>,
        duplicate: bool,
        preferred_name: Option<String>,
    ) {
        let mut applied = 0usize;
        let trimmed_name = preferred_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        for path in paths {
            if !loader::is_raw_path(&path) {
                continue;
            }
            let mut handled_in_memory = false;
            if let Some(active) = self
                .active_sidecar
                .as_mut()
                .filter(|active| active.path == path)
            {
                if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                    let res = match (duplicate, trimmed_name.as_deref()) {
                        (false, Some(pref)) => sidecar
                            .unique_edit_name(pref)
                            .and_then(|name| sidecar.create_edit(name)),
                        (false, None) => {
                            let name = sidecar.next_blank_edit_name();
                            sidecar.create_edit(name)
                        }
                        (true, Some(pref)) => sidecar
                            .unique_edit_name(pref)
                            .and_then(|name| sidecar.duplicate_active_with_name(name)),
                        (true, None) => sidecar.duplicate_active(),
                    };
                    if res.is_ok() {
                        handled_in_memory = true;
                    }
                }
            }
            if handled_in_memory {
                self.save_active_sidecar();
            } else if let Some(worker) = self.sidecar_worker.as_ref() {
                if duplicate {
                    worker.duplicate_active_edit(path, trimmed_name.clone());
                } else {
                    worker.create_edit(path, trimmed_name.clone());
                }
            }
            applied += 1;
        }
        if applied > 0 {
            let verb = if duplicate {
                "Duplicated active Virtual Edit"
            } else {
                "Created new Virtual Edit"
            };
            let noun = if applied == 1 { "photo" } else { "photos" };
            self.footer_message = Some(format!("{verb} on {applied} {noun}"));
        }
    }

    fn active_develop_camera_default(
        &self,
        path: Option<&Path>,
    ) -> Option<(ColorProfile, WbRange)> {
        let raw_metadata = self
            .state
            .current()
            .and_then(|current| match &current.content {
                LoadedContent::Raw {
                    path: raw_path,
                    metadata,
                    ..
                } if path.is_none_or(|p| p == raw_path.as_path()) => Some(metadata),
                _ => None,
            });
        raw_metadata.and_then(|m| {
            find_camera_default(&self.camera_defaults, &m.image.make, &m.image.model)
                .map(|r| (r.color_profile, r.wb_range))
        })
    }

    fn reset_all_develop_adjustments(&mut self, camera_default: Option<(ColorProfile, WbRange)>) {
        let mut reset = false;
        if let Some(active) = self.active_sidecar.as_mut() {
            if let ActiveSidecarState::Ready { sidecar, .. } = &mut active.state {
                if let Some(edit) = sidecar.active_edit_mut() {
                    edit.adjustments = AdjustmentState {
                        normalization: sidecar::NormalizationState::from_camera_default_opt(
                            camera_default,
                        ),
                        ..AdjustmentState::default()
                    };
                    reset = true;
                }
            }
        }
        if reset {
            self.tech_ui.selected_spot = None;
            self.masks_ui.reset_selection();
            self.footer_undo = None;
            self.dispatch_active_render(RenderMode::Final);
            self.save_active_sidecar();
        }
    }

    fn show_develop_controls(
        &mut self,
        ui: &mut egui::Ui,
        path: Option<&Path>,
    ) -> DevelopUiResult {
        let step = self.develop_step;
        let raw_metadata = self
            .state
            .current()
            .and_then(|current| match &current.content {
                LoadedContent::Raw {
                    path: raw_path,
                    metadata,
                    ..
                } if path.is_none_or(|p| p == raw_path.as_path()) => Some(metadata),
                _ => None,
            });
        let camera_default = self.active_develop_camera_default(path);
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
            camera_default,
            ir_profiles: &self.ir_profiles,
            auto_wb_in_flight: self.auto_wb_in_flight,
            auto_tone_in_flight: self.auto_tone_in_flight,
            auto_wb_and_tone_in_flight: self.auto_wb_and_tone_in_flight,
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
        if result.profile_manually_changed {
            self.footer_undo = None;
        }
        if let Some((color_profile, wb_range)) = result.set_camera_default {
            if let Some(meta) = self.active_raw_metadata() {
                let record = CameraDefaultRecord {
                    make: meta.image.make.trim().to_string(),
                    model: meta.image.model.trim().to_string(),
                    color_profile,
                    wb_range,
                };
                let label = record.display_name();
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.set_camera_default(record);
                }
                self.footer_message = Some(format!(
                    "Saved {} ({} WB) as default for {label}",
                    color_profile.short_label(),
                    wb_range.label()
                ));
            }
        }
        if result.clear_camera_default {
            if let Some(meta) = self.active_raw_metadata() {
                let make = meta.image.make.trim().to_string();
                let model = meta.image.model.trim().to_string();
                if let Some(worker) = self.settings_worker.as_ref() {
                    worker.remove_camera_default(make, model.clone());
                }
                self.footer_message = Some(format!("Cleared camera default for {model}"));
            }
        }
        if let Some(input) = result.save_ir_profile {
            if let Some(worker) = self.preset_worker.as_ref() {
                worker.save_ir_profile(input);
            }
        }
        if let Some((id, path)) = result.delete_ir_profile {
            if let Some(worker) = self.preset_worker.as_ref() {
                worker.delete_ir_profile(id, path);
            }
        }
        if result.auto_wb {
            let info = self
                .active_sidecar
                .as_ref()
                .and_then(|active| match &active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => sidecar
                        .active_edit()
                        .map(|e| (active.path.clone(), e.adjustments.technical.clone())),
                    _ => None,
                });
            if let Some((path, technical)) = info {
                self.auto_wb_in_flight = true;
                self.state.request_auto_white_balance(path, technical);
            }
        }
        if result.auto_tone {
            let info = self
                .active_sidecar
                .as_ref()
                .and_then(|active| match &active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => sidecar.active_edit().map(|e| {
                        (
                            active.path.clone(),
                            e.adjustments.technical.clone(),
                            e.adjustments.normalization.clone(),
                        )
                    }),
                    _ => None,
                });
            if let Some((path, technical, normalization)) = info {
                self.auto_tone_in_flight = true;
                self.state
                    .request_auto_exposure_tone(path, technical, normalization);
            }
        }
        if result.auto_wb_and_tone {
            let info = self
                .active_sidecar
                .as_ref()
                .and_then(|active| match &active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => sidecar.active_edit().map(|e| {
                        (
                            active.path.clone(),
                            e.adjustments.technical.clone(),
                            e.adjustments.normalization.clone(),
                        )
                    }),
                    _ => None,
                });
            if let Some((path, technical, normalization)) = info {
                self.auto_wb_and_tone_in_flight = true;
                self.state
                    .request_auto_wb_and_tone(path, technical, normalization);
            }
        }
        if result.analyze_negative {
            let info = self
                .active_sidecar
                .as_ref()
                .and_then(|active| match &active.state {
                    ActiveSidecarState::Ready { sidecar, .. } => sidecar
                        .active_edit()
                        .map(|e| (active.path.clone(), e.adjustments.technical.clone())),
                    _ => None,
                });
            if let Some((path, technical)) = info {
                let mode = self.active_render_mode();
                self.state.analyze_negative(path, technical, mode);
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
                    if let Some(ws) = self.export.as_mut() {
                        ws.on_preset_saved(id);
                    }
                    self.footer_message = Some(format!("Saved export preset '{name}'"));
                    ctx.request_repaint();
                }
                PresetUpdate::ExportPresetSaved(Err(error)) => {
                    if let Some(ws) = self.export.as_mut() {
                        ws.set_preset_error(error.clone());
                    }
                    self.footer_message = Some(format!("Could not save export preset: {error}"));
                    ctx.request_repaint();
                }
                PresetUpdate::ExportPresetDeleted { id, result } => {
                    match result {
                        Ok(()) => {
                            self.export_presets.retain(|p| p.id != id);
                            if let Some(ws) = self.export.as_mut() {
                                ws.on_preset_deleted(&id);
                            }
                            self.footer_message = Some("Deleted export preset".to_string());
                        }
                        Err(error) => {
                            if let Some(ws) = self.export.as_mut() {
                                ws.set_preset_error(error.clone());
                            }
                            self.footer_message =
                                Some(format!("Could not delete export preset: {error}"));
                        }
                    }
                    ctx.request_repaint();
                }
                PresetUpdate::IrProfilesLoaded { profiles, warning } => {
                    self.ir_profiles = profiles;
                    if let Some(msg) = warning {
                        self.footer_message = Some(format!("IR filter presets: {msg}"));
                    }
                    ctx.request_repaint();
                }
                PresetUpdate::IrProfileSaved(Ok(def)) => {
                    let def = *def;
                    let id = def.id.clone();
                    let name = def.name.clone();
                    self.ir_profiles.retain(|p| p.id != id);
                    self.ir_profiles.push(def);
                    self.ir_profiles.sort_by(|a, b| {
                        b.builtin
                            .cmp(&a.builtin)
                            .then_with(|| {
                                a.name
                                    .to_ascii_lowercase()
                                    .cmp(&b.name.to_ascii_lowercase())
                            })
                            .then_with(|| a.id.cmp(&b.id))
                    });
                    self.footer_message = Some(format!("Saved filter preset '{name}'"));
                    ctx.request_repaint();
                }
                PresetUpdate::IrProfileSaved(Err(error)) => {
                    self.footer_message = Some(format!("Could not save filter preset: {error}"));
                    ctx.request_repaint();
                }
                PresetUpdate::IrProfileDeleted { id, result } => {
                    match result {
                        Ok(()) => {
                            self.ir_profiles.retain(|p| p.id != id);
                            self.footer_message = Some("Deleted filter preset".to_string());
                        }
                        Err(error) => {
                            self.footer_message =
                                Some(format!("Could not delete filter preset: {error}"));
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

    fn show_develop_rating_bar(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
        embedded_rating: Option<u8>,
        modal_open: bool,
    ) -> SidecarUiResult {
        let zoom = self.state.current().map(|_| {
            sidecar_controls::DevelopZoomState {
                zoom_percent: self.viewport.zoom_percent(),
                is_fitted: self.viewport.is_fitted(),
                is_one_to_one: self.viewport.is_one_to_one(),
            }
        });
        let Some(active) = self
            .active_sidecar
            .as_mut()
            .filter(|active| active.path == path)
        else {
            return sidecar_controls::show_compact_bar(
                ui,
                None,
                true,
                None,
                None,
                embedded_rating,
                zoom,
            );
        };
        match &mut active.state {
            ActiveSidecarState::Loading => sidecar_controls::show_compact_bar(
                ui,
                None,
                true,
                None,
                None,
                embedded_rating,
                zoom,
            ),
            ActiveSidecarState::Failed(error) => sidecar_controls::show_compact_bar(
                ui,
                None,
                false,
                Some(error),
                None,
                embedded_rating,
                zoom,
            ),
            ActiveSidecarState::Ready {
                sidecar,
                save_error,
                ..
            } => {
                let mut shortcut_changed = false;
                if let Some(stars) = sidecar_controls::rating_shortcut_from_ctx(ui.ctx(), modal_open)
                {
                    let _ = sidecar.set_rating_override(Some(stars));
                    shortcut_changed = true;
                }
                let mut result = sidecar_controls::show_compact_bar(
                    ui,
                    Some(sidecar),
                    false,
                    None,
                    save_error.as_deref(),
                    embedded_rating,
                    zoom,
                );
                result.changed |= shortcut_changed;
                result
            }
        }
    }

    fn handle_sidecar_ui_result(&mut self, result: SidecarUiResult) {
        match result.zoom_action {
            Some(sidecar_controls::DevelopZoomAction::Fit) => self.viewport.zoom_to_fit(),
            Some(sidecar_controls::DevelopZoomAction::OneToOne) => self.viewport.zoom_to_100(),
            None => {}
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
        let sidecar = sidecar.clone();
        self.library
            .apply_sidecar_rating(&path, sidecar.metadata.rating_override);
        if let Some(worker) = self.sidecar_worker.as_ref() {
            worker.save(path.clone(), sidecar);
        }
    }

    fn dispatch_initial_file(&mut self) {
        if let Some(path) = self.initial_file.take() {
            self.open_file(resolve_cli_path(path));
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

    /// Main content: Library grid in Library workspace, Source Grid in Import,
    /// Review/Summary in Cull, viewport + filmstrip in Develop, Preview Grid in
    /// Export, or Working Set recovery views when a stage's Working Set is empty.
    fn main_area(
        &mut self,
        ui: &mut egui::Ui,
        modal_open: bool,
        export_action: &mut ExportAction,
        gps_working_set_files: &[PathBuf],
        gps_outcome: &mut GpsOutcome,
    ) -> Option<LibraryAction> {
        match self.workspace {
            Workspace::Library => {
                return self.library.show(
                    ui,
                    &self.collections,
                    &self.smart_collections,
                    self.adjustment_clipboard.is_some(),
                    modal_open,
                    self.export_job.is_some(),
                );
            }
            Workspace::Stage(Stage::Import) => {
                if let Some(ws) = self.import.as_mut() {
                    import::show_grid(ui, ws);
                }
                return None;
            }
            Workspace::Stage(Stage::Cull) => {
                let summary = self.library.working_set_summary();
                let ready_for_cull =
                    !self.library.has_active_filters() || self.library.is_metadata_complete();
                if self.cull.is_none()
                    && !self.cull_emptied_by_trash
                    && !summary.is_loading
                    && ready_for_cull
                    && summary.visible_count > 0
                {
                    self.try_open_cull_workspace(ui.ctx());
                }
                if let Some(ws) = self.cull.as_mut() {
                    let has_gps = |path: &Path| self.library.has_effective_gps(path);
                    let outcome = ws.show(ui, self.library.thumbs(), &summary, modal_open, has_gps);
                    self.handle_cull_outcome(outcome, ui.ctx());
                    return None;
                }
                if summary.source_label.is_some() {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Cull").strong());
                        ui.add_space(6.0);
                        if matches!(
                            working_set_chip::show_chip(ui, &summary),
                            Some(WorkingSetChipAction::ClearFilters)
                        ) {
                            self.library.clear_filters();
                            self.cull_emptied_by_trash = false;
                            self.navigate_to(Workspace::Stage(Stage::Cull), ui.ctx());
                        }
                    });
                    ui.separator();
                }
                let mut recovery_summary = summary;
                if !ready_for_cull {
                    recovery_summary.is_loading = true;
                }
                if let Some(action) =
                    working_set_chip::show_empty_recovery(ui, Stage::Cull, &recovery_summary)
                {
                    self.handle_empty_recovery(Stage::Cull, action, ui.ctx());
                }
                return None;
            }
            Workspace::Stage(Stage::Export) => {
                let summary = self.library.working_set_summary();
                if let Some(ws) = self.export.as_mut() {
                    export_action.merge(export::show_grid(
                        ui,
                        ws,
                        self.library.thumbs(),
                        &summary,
                    ));
                }
                return None;
            }
            Workspace::Stage(Stage::Gps) => {
                let summary = self.library.working_set_summary();
                if !gps_working_set_files.is_empty() {
                    if let Some(ws) = self.gps.as_mut() {
                        let data_view = GpsDataView {
                            files: gps_working_set_files,
                            thumbs: self.library.thumbs(),
                            metadata: self.library.all_metadata(),
                            gps_overrides: self.library.all_gps_overrides(),
                        };
                        ws.show_center(
                            ui,
                            &data_view,
                            &summary,
                            self.library.folder(),
                            gps_outcome,
                        );
                    }
                    return None;
                }
                if summary.source_label.is_some() {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("GPS").strong());
                        ui.add_space(6.0);
                        if matches!(
                            working_set_chip::show_chip(ui, &summary),
                            Some(WorkingSetChipAction::ClearFilters)
                        ) {
                            self.library.clear_filters();
                            if let Some(ws) = self.gps.as_mut() {
                                ws.mark_data_changed();
                            }
                        }
                    });
                    ui.separator();
                }
                if let Some(action) =
                    working_set_chip::show_empty_recovery(ui, Stage::Gps, &summary)
                {
                    self.handle_empty_recovery(Stage::Gps, action, ui.ctx());
                }
                return None;
            }
            Workspace::Stage(Stage::Develop) => {}
        }

        let summary = self.library.working_set_summary();
        if self.develop_empty_working_set && !summary.is_loading && summary.visible_count > 0 {
            self.ensure_develop_working_set_file_opened();
        }
        if self.develop_empty_working_set {
            if summary.source_label.is_some() {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Develop").strong());
                    ui.add_space(6.0);
                    if matches!(
                        working_set_chip::show_chip(ui, &summary),
                        Some(WorkingSetChipAction::ClearFilters)
                    ) {
                        self.library.clear_filters();
                        self.ensure_develop_working_set_file_opened();
                    }
                });
                ui.separator();
            }
            if let Some(action) =
                working_set_chip::show_empty_recovery(ui, Stage::Develop, &summary)
            {
                self.handle_empty_recovery(Stage::Develop, action, ui.ctx());
            }
            return None;
        }

        if self.info_line(ui, &summary) {
            self.library.clear_filters();
        }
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

        // Reserve space at the bottom for the compact rating row + separators +
        // scrollable filmstrip so the viewport fills the rest cleanly without
        // clipping them.
        let show_rating_bar = active_path
            .as_deref()
            .is_some_and(loader::is_importable_image);
        let rating_bar_reserve = if show_rating_bar {
            sidecar_controls::DEVELOP_RATING_BAR_HEIGHT + 14.0
        } else {
            0.0
        };
        let filmstrip_reserve = rating_bar_reserve + filmstrip::FILMSTRIP_HEIGHT + 12.0;
        let viewport_height = (ui.available_height() - filmstrip_reserve).max(80.0);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), viewport_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                self.image_view(ui);
            },
        );

        if show_rating_bar {
            if let Some(path) = active_path.as_deref() {
                ui.separator();
                let embedded_rating = self
                    .current_image_metadata()
                    .and_then(|metadata| metadata.rating);
                let rating_result =
                    self.show_develop_rating_bar(ui, path, embedded_rating, modal_open);
                self.handle_sidecar_ui_result(rating_result);
            }
        }

        ui.separator();
        let has_clipboard = self.adjustment_clipboard.is_some();
        let filmstrip_items = self.library.filmstrip_items();
        if let Some(filmstrip_action) = self.filmstrip.show(
            ui,
            filmstrip_items.files,
            filmstrip_items.thumbs,
            active_path.as_deref(),
            has_clipboard,
            |path| filmstrip_items.has_gps.get(path).copied().unwrap_or(false),
            |path| filmstrip_items.display_rating(path),
        ) {
            match filmstrip_action {
                DevelopFilmstripAction::Open(clicked) => {
                    let needs_reopen = self.state.current().is_none()
                        && !matches!(self.state.status(), LoadStatus::Loading { .. });
                    if active_path.as_deref() != Some(clicked.as_path()) || needs_reopen {
                        return Some(LibraryAction::OpenFile(clicked));
                    }
                }
                DevelopFilmstripAction::CopyAdjustments(path) => {
                    return Some(LibraryAction::CopyAdjustments(path));
                }
                DevelopFilmstripAction::PasteAdjustments { path, open_picker } => {
                    return Some(LibraryAction::PasteAdjustments {
                        paths: vec![path],
                        open_picker,
                    });
                }
            }
        }
        None
    }

    /// Renders the Develop info line and right-aligned Working Set chip +
    /// calculation spinner. Returns `true` if the user clicked `[× Clear]` on
    /// the Working Set chip.
    fn info_line(
        &self,
        ui: &mut egui::Ui,
        working_set: &working_set_chip::WorkingSetSummary,
    ) -> bool {
        let mut clear_filters = false;
        ui.horizontal(|ui| {
            ui.set_min_height(20.0);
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

            // Right-aligned live calculation spinner + Working Set chip.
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
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(tooltip) = busy_tooltip {
                    ui.add(egui::Spinner::new().size(13.0))
                        .on_hover_text(tooltip);
                }
                if matches!(
                    working_set_chip::show_chip(ui, working_set),
                    Some(WorkingSetChipAction::ClearFilters)
                ) {
                    clear_filters = true;
                }
            });
        });
        clear_filters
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
                    let is_raw_sensor = self
                        .active_sidecar
                        .as_ref()
                        .filter(|active| active.path == current_path)
                        .and_then(|active| match &active.state {
                            ActiveSidecarState::Ready { sidecar, .. } => sidecar
                                .active_edit()
                                .map(|e| {
                                    e.adjustments.normalization.color_profile
                                        == ColorProfile::RawSensorIdentity
                                }),
                            _ => None,
                        })
                        .unwrap_or(false);
                    let wb_res = if is_raw_sensor {
                        wb_overlay::show_with_hint(
                            ui,
                            &frame,
                            "IR / Full-Spectrum WB · Click gray/clouds (590nm, IR Chrome) or sunlit foliage (720nm) · W / Esc or Right-click to exit",
                        )
                    } else {
                        wb_overlay::show(ui, &frame)
                    };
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
                    TechnicalTool::NegativeBasePipette => {
                        let neg_res = wb_overlay::show_with_hint(
                            ui,
                            &frame,
                            "Film Base Pipette · Click clear film border (5×5 linear sample) · Esc or Right-click to exit",
                        );
                        if neg_res.exit_requested {
                            self.tech_ui.active_tool = TechnicalTool::None;
                        }
                        if let Some((norm_x, norm_y)) = neg_res.sample_point {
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
                            let mode = self.active_render_mode();
                            self.state.sample_negative_base(
                                current_path.clone(),
                                norm_x,
                                norm_y,
                                technical,
                                mode,
                            );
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

/// Normalizes a CLI file path so bare/relative arguments like `lowlab photo.NEF`
/// resolve to an absolute path with a real parent folder (needed for Library
/// sibling discovery and `SameAsOriginal` export).
fn resolve_cli_path(path: PathBuf) -> PathBuf {
    if !path.is_relative() {
        return path;
    }
    std::fs::canonicalize(&path).unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    })
}

fn format_paste_status(applied: usize, skipped: usize, single_target: Option<&Path>) -> String {
    if applied == 1 && skipped == 0 {
        if let Some(path) = single_target {
            return format!("Pasted adjustments to {}", file_label(path));
        }
    }
    format_raw_batch_status("Pasted adjustments to", applied, skipped)
}

/// Formats footer status for RAW-only batch operations (paste, preset, reset),
/// reporting skipped non-RAW files explicitly when mixed selections are edited.
fn format_raw_batch_status(verb: &str, applied: usize, skipped: usize) -> String {
    let raw_noun = if applied == 1 { "RAW photo" } else { "RAW photos" };
    match (applied, skipped) {
        (0, s) if s > 0 => format!("Skipped {s} non-RAW {} (RAW only)", if s == 1 { "file" } else { "files" }),
        (a, 0) => format!("{verb} {a} {raw_noun}"),
        (a, s) => format!("{verb} {a} {raw_noun} ({s} non-RAW skipped)"),
    }
}

/// File name for the info line; the full path when there is no name.
fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn resolve_develop_landing_step(prefs: &AppPreferences) -> DevelopStep {
    match prefs.develop_landing_step {
        DevelopLandingStep::Technical => DevelopStep::Technical,
        DevelopLandingStep::ExposureWb => DevelopStep::ExposureWb,
        DevelopLandingStep::RememberLast => DevelopStep::from_persisted(prefs.last_develop_step),
    }
}

fn build_storage_entries() -> Vec<StorageEntry> {
    vec![
        StorageEntry {
            label: "Preferences & Collections",
            description: "Global preferences, library roots, static & smart collections, and camera defaults (SQLite).",
            path: settings_core::database_path().ok(),
            is_file: true,
            create_dir_on_open: true,
        },
        StorageEntry {
            label: "Creative Presets (Steps 3 & 5)",
            description: "User-saved Color Grading & Effects .toml presets.",
            path: presets::user_presets_dir().ok(),
            is_file: false,
            create_dir_on_open: true,
        },
        StorageEntry {
            label: "IR / Filter Profiles (Step 2)",
            description: "User-saved Full-Spectrum & Infrared Step 2 .toml profiles.",
            path: ir_profiles::user_ir_profiles_dir().ok(),
            is_file: false,
            create_dir_on_open: true,
        },
        StorageEntry {
            label: "Export Presets",
            description: "User-saved multi-format Export .toml presets.",
            path: export_presets::user_export_presets_dir().ok(),
            is_file: false,
            create_dir_on_open: true,
        },
        StorageEntry {
            label: "Library Index & Thumbnails",
            description: "Disposable local SQLite metadata and 256 px LRU thumbnail cache.",
            path: library_index::default_index_path(),
            is_file: true,
            create_dir_on_open: true,
        },
        StorageEntry {
            label: "Map Tile Cache",
            description: "Disposable local disk cache of OpenStreetMap / OpenTopoMap PNG tiles.",
            path: map_tiles::default_tile_cache_dir(),
            is_file: false,
            create_dir_on_open: true,
        },
    ]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_cli_path_turns_relative_filename_into_absolute_path() {
        let resolved = resolve_cli_path(PathBuf::from("sample_cli_photo.nef"));
        assert!(resolved.is_absolute());
        assert!(resolved.parent().is_some_and(|p| !p.as_os_str().is_empty()));
        assert_eq!(
            resolved.file_name().and_then(|n| n.to_str()),
            Some("sample_cli_photo.nef")
        );
    }

    #[test]
    fn format_paste_status_names_single_target_and_summarizes_batches() {
        let path = PathBuf::from("/photos/DSC_2026.NEF");
        assert_eq!(
            format_paste_status(1, 0, Some(path.as_path())),
            "Pasted adjustments to DSC_2026.NEF"
        );
        assert_eq!(
            format_paste_status(3, 0, Some(path.as_path())),
            "Pasted adjustments to 3 RAW photos"
        );
        assert_eq!(
            format_paste_status(1, 2, Some(path.as_path())),
            "Pasted adjustments to 1 RAW photo (2 non-RAW skipped)"
        );
        assert_eq!(
            format_paste_status(0, 1, None),
            "Skipped 1 non-RAW file (RAW only)"
        );
    }
}
