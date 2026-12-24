//! Embedded GPS workspace: interactive slippy map with filmstrip drag-and-drop
//! geotagging, draggable map pins, GPX track import with live time-offset
//! adjustment, and non-destructive `.lowlab` sidecar overrides.
//!
//! Dropping `GpsWorkspace` on stage switch immediately shuts down its
//! `MapTileWorker` and releases all cached map tile GPU textures (AGENTS.md).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::gps::{
    self, GeoBounds, GpsCoordinates, GpxMatchStatus, GpxTrack,
};
use crate::core::loader::ImageMetadata;
use crate::core::map_tiles::{MapTilePolicy, TileProvider};
use crate::core::sidecar::GpsOverride;
use crate::ui::filmstrip::{self, FilmstripPinState, FilmstripState};
use crate::ui::gps_map::{GpsMapState, MapMarker};
use crate::ui::icons::{self, Chevron};
use crate::ui::working_set_chip::{self, WorkingSetChipAction, WorkingSetSummary};

/// Height of the pinned bottom handoff bar inside the GPS right sidebar.
pub const HANDOFF_BAR_HEIGHT: f32 = 44.0;

const SECTION_HEADER_SIZE: f32 = 15.0;
const GROUP_HEADER_SIZE: f32 = 13.5;
const LABEL_SIZE: f32 = 13.0;
const DETAIL_SIZE: f32 = 12.5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MaxGapChoice {
    OneMin,
    FiveMin,
    #[default]
    FifteenMin,
    OneHour,
    Unlimited,
}

impl MaxGapChoice {
    const ALL: [Self; 5] = [
        Self::OneMin,
        Self::FiveMin,
        Self::FifteenMin,
        Self::OneHour,
        Self::Unlimited,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::OneMin => "1 min",
            Self::FiveMin => "5 min",
            Self::FifteenMin => "15 min",
            Self::OneHour => "1 hour",
            Self::Unlimited => "No limit",
        }
    }

    const fn secs(self) -> Option<i64> {
        match self {
            Self::OneMin => Some(60),
            Self::FiveMin => Some(300),
            Self::FifteenMin => Some(900),
            Self::OneHour => Some(3_600),
            Self::Unlimited => None,
        }
    }
}

struct LoadedGpx {
    path: PathBuf,
    file_name: String,
    track: GpxTrack,
}

struct DirBrowserEntry {
    path: PathBuf,
    name: String,
    is_dir: bool,
}

struct GpxPickerModal {
    open: bool,
    current_dir: PathBuf,
    path_input: String,
    entries: Vec<DirBrowserEntry>,
    error: Option<String>,
}

impl GpxPickerModal {
    fn new(start_dir: PathBuf) -> Self {
        Self {
            open: false,
            current_dir: start_dir,
            path_input: String::new(),
            entries: Vec::new(),
            error: None,
        }
    }

    fn open_at(&mut self, dir: PathBuf) {
        self.open = true;
        self.error = None;
        self.navigate(dir);
    }

    fn navigate(&mut self, dir: PathBuf) {
        let target = if dir.is_dir() {
            dir
        } else {
            default_browse_dir()
        };
        self.current_dir = target;
        self.entries = list_gpx_dir(&self.current_dir);
    }
}

/// Commands emitted by the embedded GPS workspace on a frame.
#[derive(Default, Debug)]
pub struct GpsOutcome {
    pub gps_updates: Vec<(PathBuf, Option<GpsOverride>)>,
    pub clear_filters: bool,
    pub handoff_to_develop: bool,
    pub status_message: Option<String>,
}

/// Read-only view of Library metadata & sidecar GPS state supplied per frame.
pub struct GpsDataView<'a> {
    pub files: &'a [PathBuf],
    pub thumbs: &'a HashMap<PathBuf, Option<egui::TextureHandle>>,
    pub metadata: &'a HashMap<PathBuf, ImageMetadata>,
    pub gps_overrides: &'a HashMap<PathBuf, Option<GpsOverride>>,
}

impl<'a> GpsDataView<'a> {
    fn embedded_gps(&self, path: &Path) -> Option<GpsCoordinates> {
        self.metadata.get(path).and_then(|m| m.gps)
    }

    fn gps_override(&self, path: &Path) -> Option<&GpsOverride> {
        self.gps_overrides.get(path).and_then(Option::as_ref)
    }

    fn effective_gps(&self, path: &Path) -> Option<GpsCoordinates> {
        crate::core::sidecar::resolve_effective_gps(
            self.embedded_gps(path),
            self.gps_override(path),
        )
    }

    fn base_timestamp_secs(&self, path: &Path) -> Option<i64> {
        self.metadata
            .get(path)
            .and_then(ImageMetadata::gpx_base_timestamp_secs)
    }
}

pub struct GpsWorkspace {
    map: GpsMapState,
    filmstrip: FilmstripState,
    selected: HashSet<PathBuf>,
    primary: Option<PathBuf>,
    anchor_index: Option<usize>,
    initial_fit_done: bool,

    // Manual coordinate inspector inputs for the primary photo.
    lat_input: String,
    lon_input: String,
    alt_input: String,
    coord_error: Option<String>,
    synced_inspector: Option<(PathBuf, Option<GpsCoordinates>)>,

    // GPX track & time correlation state.
    gpx: Option<LoadedGpx>,
    gpx_error: Option<String>,
    offset_secs: i64,
    offset_input: String,
    offset_error: Option<String>,
    max_gap: MaxGapChoice,
    overwrite_existing: bool,
    matches: HashMap<PathBuf, GpxMatchStatus>,
    matches_dirty: bool,
    gpx_picker: GpxPickerModal,
}

impl GpsWorkspace {
    pub fn open(
        initial_selection: Option<PathBuf>,
        browse_dir: Option<PathBuf>,
        map_provider: TileProvider,
        map_policy: MapTilePolicy,
        ctx: egui::Context,
    ) -> Self {
        let mut selected = HashSet::new();
        if let Some(ref path) = initial_selection {
            selected.insert(path.clone());
        }
        let start_dir = browse_dir
            .filter(|d| d.is_dir())
            .unwrap_or_else(default_browse_dir);
        Self {
            map: GpsMapState::new_with_config(ctx, map_provider, map_policy),
            filmstrip: FilmstripState::new(),
            selected,
            primary: initial_selection,
            anchor_index: None,
            initial_fit_done: false,
            lat_input: String::new(),
            lon_input: String::new(),
            alt_input: String::new(),
            coord_error: None,
            synced_inspector: None,
            gpx: None,
            gpx_error: None,
            offset_secs: 0,
            offset_input: gps::format_offset_hms(0),
            offset_error: None,
            max_gap: MaxGapChoice::default(),
            overwrite_existing: false,
            matches: HashMap::new(),
            matches_dirty: false,
            gpx_picker: GpxPickerModal::new(start_dir),
        }
    }

    pub fn is_modal_open(&self) -> bool {
        self.gpx_picker.open
    }

    pub fn mark_data_changed(&mut self) {
        self.matches_dirty = true;
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        self.map.poll(ctx)
    }

    pub fn map_provider(&self) -> TileProvider {
        self.map.provider()
    }

    pub fn set_map_provider(&mut self, provider: TileProvider) {
        self.map.set_provider(provider);
    }

    pub fn set_map_policy(&mut self, policy: MapTilePolicy) {
        self.map.set_policy(policy);
    }

    pub fn clear_map_tile_textures(&mut self) {
        self.map.clear_tile_textures();
    }

    /// Loads a `.gpx` track from disk (called from OS file drop or picker modal).
    pub fn load_gpx_path(&mut self, path: PathBuf, outcome: &mut GpsOutcome) {
        match gps::load_gpx_file(&path) {
            Ok(track) => {
                let file_name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                if let Some(bounds) = track.bounds {
                    self.map.fit_bounds(bounds);
                    self.initial_fit_done = true;
                }
                let summary = format!(
                    "Loaded GPX {file_name} ({} points, {} segments)",
                    track.total_points,
                    track.segments.len()
                );
                self.gpx = Some(LoadedGpx {
                    path,
                    file_name,
                    track,
                });
                self.gpx_error = None;
                self.matches_dirty = true;
                outcome.status_message = Some(summary);
            }
            Err(err) => {
                let msg = err.to_string();
                self.gpx_error = Some(msg.clone());
                outcome.status_message = Some(msg);
            }
        }
    }

    fn ensure_selection_valid(&mut self, files: &[PathBuf]) {
        let valid: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
        self.selected.retain(|p| valid.contains(p.as_path()));
        if self
            .primary
            .as_deref()
            .is_some_and(|p| !valid.contains(p))
        {
            self.primary = None;
        }
        if self.primary.is_none() {
            if let Some(first) = files.first() {
                self.primary = Some(first.clone());
                self.selected.insert(first.clone());
                self.anchor_index = Some(0);
            }
        }
    }

    fn recompute_gpx_matches_if_needed(&mut self, data: &GpsDataView<'_>) {
        if !self.matches_dirty {
            return;
        }
        self.matches.clear();
        if let Some(loaded) = self.gpx.as_ref() {
            for path in data.files {
                let base_t = data.base_timestamp_secs(path);
                let status =
                    gps::correlate_photo(base_t, self.offset_secs, self.max_gap.secs(), &loaded.track);
                self.matches.insert(path.clone(), status);
            }
        }
        self.matches_dirty = false;
    }

    fn maybe_initial_fit(&mut self, data: &GpsDataView<'_>) {
        if self.initial_fit_done {
            return;
        }
        let coords = data
            .files
            .iter()
            .filter_map(|p| data.effective_gps(p))
            .map(|c| (c.latitude, c.longitude));
        if let Some(bounds) = GeoBounds::from_iter(coords) {
            self.map.fit_bounds(bounds);
            self.initial_fit_done = true;
        }
    }

    fn fit_all(&mut self, data: &GpsDataView<'_>) {
        let mut combined: Option<GeoBounds> = self.gpx.as_ref().and_then(|g| g.track.bounds);
        for path in data.files {
            if let Some(c) = data.effective_gps(path) {
                match combined.as_mut() {
                    Some(b) => b.extend(c.latitude, c.longitude),
                    None => combined = Some(GeoBounds::from_point(c.latitude, c.longitude)),
                }
            }
            if let Some(c) = self.matches.get(path).and_then(|m| m.matched_coords()) {
                match combined.as_mut() {
                    Some(b) => b.extend(c.latitude, c.longitude),
                    None => combined = Some(GeoBounds::from_point(c.latitude, c.longitude)),
                }
            }
        }
        if let Some(bounds) = combined {
            self.map.fit_bounds(bounds);
            self.initial_fit_done = true;
        }
    }

    /// Renders the central GPS workspace: top toolbar, interactive slippy map,
    /// bottom draggable filmstrip, and optional GPX picker modal.
    pub fn show_center(
        &mut self,
        ui: &mut egui::Ui,
        data: &GpsDataView<'_>,
        working_set: &WorkingSetSummary,
        default_browse_folder: Option<&Path>,
        outcome: &mut GpsOutcome,
    ) {
        self.ensure_selection_valid(data.files);
        self.recompute_gpx_matches_if_needed(data);
        self.maybe_initial_fit(data);

        // Handle OS file drag-and-drop of `.gpx` files onto the GPS stage.
        let dropped_gpx: Option<PathBuf> = ui.ctx().input(|input| {
            input.raw.dropped_files.iter().find_map(|file| {
                let path = file.path();
                is_gpx_path(path).then(|| path.to_path_buf())
            })
        });
        if let Some(gpx_path) = dropped_gpx {
            self.load_gpx_path(gpx_path, outcome);
            self.recompute_gpx_matches_if_needed(data);
        }

        // Top bar: title, Working Set chip, geotagged count, provider switcher, Fit all.
        let tagged_count = data
            .files
            .iter()
            .filter(|p| data.effective_gps(p).is_some())
            .count();
        ui.horizontal(|ui| {
            ui.set_min_height(26.0);
            ui.label(egui::RichText::new("GPS").strong());
            ui.add_space(6.0);
            if matches!(
                working_set_chip::show_chip(ui, working_set),
                Some(WorkingSetChipAction::ClearFilters)
            ) {
                outcome.clear_filters = true;
            }
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(format!("{tagged_count}/{} geotagged", data.files.len()))
                    .size(LABEL_SIZE)
                    .weak(),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let prev_pad = ui.spacing().button_padding;
                ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                if ui
                    .button("Fit all")
                    .on_hover_text("Fit map viewport to all geotagged photos and loaded GPX track")
                    .clicked()
                {
                    self.fit_all(data);
                }

                let mut provider = self.map.provider();
                egui::ComboBox::from_id_salt("gps-tile-provider")
                    .selected_text(provider.label())
                    .width(128.0)
                    .show_ui(ui, |ui| {
                        for option in TileProvider::ALL {
                            ui.selectable_value(&mut provider, option, option.label());
                        }
                    });
                self.map.set_provider(provider);

                if self.map.tile_error().is_some()
                    && ui
                        .button("Retry tiles")
                        .on_hover_text("Retry downloading map tiles")
                        .clicked()
                {
                    self.map.retry_failed_tiles();
                }
                ui.spacing_mut().button_padding = prev_pad;
            });
        });
        ui.separator();

        // Build map markers: saved/EXIF pins + unsaved GPX preview pins.
        let mut markers: Vec<MapMarker> = Vec::new();
        for path in data.files {
            let is_primary = self.primary.as_deref() == Some(path.as_path());
            let is_selected = is_primary || self.selected.contains(path);
            let effective = data.effective_gps(path);
            if let Some(coords) = effective {
                markers.push(MapMarker {
                    path: path.clone(),
                    coords,
                    is_selected,
                    is_primary,
                    is_preview: false,
                });
            }
            let show_preview = effective.is_none() || self.overwrite_existing;
            if show_preview {
                if let Some(preview_coords) =
                    self.matches.get(path).and_then(|m| m.matched_coords())
                {
                    markers.push(MapMarker {
                        path: path.clone(),
                        coords: preview_coords,
                        is_selected,
                        is_primary,
                        is_preview: true,
                    });
                }
            }
        }

        // Reserve bottom space for separator + draggable filmstrip.
        let filmstrip_reserve = filmstrip::FILMSTRIP_HEIGHT + 12.0;
        let map_height = (ui.available_height() - filmstrip_reserve).max(120.0);
        let map_outcome = ui
            .allocate_ui_with_layout(
                egui::vec2(ui.available_width(), map_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    let track = self.gpx.as_ref().map(|g| &g.track);
                    self.map.show(ui, &markers, track)
                },
            )
            .inner;

        if let Some((paths, coords)) = map_outcome.dropped_photos {
            let count = paths.len();
            for path in &paths {
                outcome
                    .gps_updates
                    .push((path.clone(), Some(GpsOverride::from_coords(coords))));
            }
            self.synced_inspector = None;
            let noun = if count == 1 { "photo" } else { "photos" };
            outcome.status_message = Some(format!(
                "Geotagged {count} {noun} at {}",
                coords.format_short()
            ));
        }

        if let Some((paths, coords)) = map_outcome.moved_pin {
            let count = paths.len();
            for path in &paths {
                let existing_alt = data.effective_gps(path).and_then(|c| c.altitude);
                let updated = GpsCoordinates::new(coords.latitude, coords.longitude, existing_alt);
                outcome
                    .gps_updates
                    .push((path.clone(), Some(GpsOverride::from_coords(updated))));
            }
            self.synced_inspector = None;
            let noun = if count == 1 { "pin" } else { "pins" };
            outcome.status_message = Some(format!(
                "Moved {count} {noun} to {}",
                coords.format_short()
            ));
        }

        if let Some(clicked_paths) = map_outcome.clicked_paths {
            if let Some(first) = clicked_paths.first().cloned() {
                self.selected.clear();
                for path in clicked_paths {
                    self.selected.insert(path);
                }
                self.anchor_index = data.files.iter().position(|p| p == &first);
                self.primary = Some(first);
                self.synced_inspector = None;
            }
        }

        ui.separator();

        // Draggable Working Set filmstrip with location pin badges.
        let click = self.filmstrip.show_gps(
            ui,
            data.files,
            data.thumbs,
            &self.selected,
            self.primary.as_deref(),
            |path| {
                if data.effective_gps(path).is_some() {
                    FilmstripPinState::Tagged
                } else if self
                    .matches
                    .get(path)
                    .is_some_and(|m| m.matched_coords().is_some())
                {
                    FilmstripPinState::GpxPreview
                } else {
                    FilmstripPinState::None
                }
            },
            |path| {
                if let Some(coords) = data.effective_gps(path) {
                    Some(format!("GPS: {}", coords.format_short()))
                } else {
                    self.matches
                        .get(path)
                        .and_then(|m| m.matched_coords())
                        .map(|coords| format!("GPX preview: {}", coords.format_short()))
                }
            },
        );

        if let Some(click) = click {
            self.apply_filmstrip_click(data, click);
        }

        // Render in-app GPX file picker modal when open.
        if self.gpx_picker.open {
            if let Some(chosen) = show_gpx_picker_modal(ui.ctx(), &mut self.gpx_picker) {
                self.load_gpx_path(chosen, outcome);
                self.recompute_gpx_matches_if_needed(data);
            }
        }
        let _ = default_browse_folder;
    }

    fn apply_filmstrip_click(
        &mut self,
        data: &GpsDataView<'_>,
        click: filmstrip::GpsFilmstripClick,
    ) {
        if click.range_select {
            let start = self.anchor_index.unwrap_or(click.index);
            let (lo, hi) = if start <= click.index {
                (start, click.index)
            } else {
                (click.index, start)
            };
            self.selected.clear();
            for path in data.files.iter().take(hi + 1).skip(lo) {
                self.selected.insert(path.clone());
            }
            self.primary = Some(click.path.clone());
        } else if click.toggle_multi {
            if self.selected.contains(&click.path) && self.selected.len() > 1 {
                self.selected.remove(&click.path);
                if self.primary.as_deref() == Some(click.path.as_path()) {
                    self.primary = self.selected.iter().next().cloned();
                }
            } else {
                self.selected.insert(click.path.clone());
                self.primary = Some(click.path.clone());
                self.anchor_index = Some(click.index);
            }
        } else {
            self.selected.clear();
            self.selected.insert(click.path.clone());
            self.primary = Some(click.path.clone());
            self.anchor_index = Some(click.index);
            if let Some(coords) = data.effective_gps(&click.path) {
                self.map.center_on(coords, Some(13.0));
            } else if let Some(coords) = self
                .matches
                .get(&click.path)
                .and_then(|m| m.matched_coords())
            {
                self.map.center_on(coords, Some(13.0));
            }
        }
        self.synced_inspector = None;
    }

    /// Renders the GPS right sidebar: Selected Photo GPS editor, GPX Track &
    /// Time Offset correlation controls, and pinned `[ Develop → ]` handoff.
    pub fn show_right_sidebar(
        &mut self,
        ui: &mut egui::Ui,
        data: &GpsDataView<'_>,
        default_browse_folder: Option<&Path>,
        outcome: &mut GpsOutcome,
    ) {
        self.ensure_selection_valid(data.files);
        self.recompute_gpx_matches_if_needed(data);

        // Pinned bottom forward handoff to Develop.
        egui::Panel::bottom("gps-handoff-footer")
            .exact_size(HANDOFF_BAR_HEIGHT)
            .resizable(false)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let enabled = !data.files.is_empty();
                        let tip = if enabled {
                            "Continue to Develop with current Working Set"
                        } else {
                            "No photos in Working Set"
                        };
                        if icons::handoff_button(ui, "Develop", enabled, tip) {
                            outcome.handoff_to_develop = true;
                        }
                    });
                });
            });

        ui.scope(|ui| {
            ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 0,
                            right: 6,
                            top: 2,
                            bottom: 8,
                        })
                        .show(ui, |ui| {
                            self.show_selected_photo_section(ui, data, outcome);
                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(8.0);
                            self.show_gpx_section(ui, data, default_browse_folder, outcome);
                        });
                });
        });
    }

    fn show_selected_photo_section(
        &mut self,
        ui: &mut egui::Ui,
        data: &GpsDataView<'_>,
        outcome: &mut GpsOutcome,
    ) {
        ui.label(
            egui::RichText::new("Selected Photo")
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        ui.add_space(4.0);

        let Some(primary_path) = self.primary.clone() else {
            ui.label(egui::RichText::new("Select a photo from the filmstrip.").weak());
            return;
        };

        let embedded = data.embedded_gps(&primary_path);
        let override_ = data.gps_override(&primary_path).cloned();
        let effective = data.effective_gps(&primary_path);
        let selected_count = self.selected.len().max(1);

        // Sync editable inputs when primary photo or its effective GPS changed.
        if self.synced_inspector.as_ref() != Some(&(primary_path.clone(), effective)) {
            match effective {
                Some(coords) => {
                    self.lat_input = format!("{:.6}", coords.latitude);
                    self.lon_input = format!("{:.6}", coords.longitude);
                    self.alt_input = coords
                        .altitude
                        .map(|a| format!("{a:.1}"))
                        .unwrap_or_default();
                }
                None => {
                    self.lat_input.clear();
                    self.lon_input.clear();
                    self.alt_input.clear();
                }
            }
            self.coord_error = None;
            self.synced_inspector = Some((primary_path.clone(), effective));
        }

        // Header row with small thumbnail + filename + capture time.
        ui.horizontal(|ui| {
            let (thumb_rect, _) = ui.allocate_exact_size(egui::vec2(52.0, 52.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(thumb_rect, 3.0, ui.visuals().widgets.inactive.bg_fill);
            if let Some(Some(tex)) = data.thumbs.get(&primary_path) {
                let sz = tex.size_vec2();
                if sz.x > 0.0 && sz.y > 0.0 {
                    let scale = (52.0 / sz.x).min(52.0 / sz.y);
                    let img_rect = egui::Rect::from_center_size(
                        thumb_rect.center(),
                        egui::vec2(sz.x * scale, sz.y * scale),
                    );
                    ui.painter().image(
                        tex.id(),
                        img_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
            }
            ui.vertical(|ui| {
                let name = primary_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| primary_path.display().to_string());
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(&name)
                            .size(GROUP_HEADER_SIZE)
                            .strong(),
                    )
                    .truncate(),
                )
                .on_hover_text(&name);
                if selected_count > 1 {
                    ui.label(
                        egui::RichText::new(format!("{selected_count} photos selected"))
                            .size(DETAIL_SIZE)
                            .color(ui.visuals().selection.stroke.color),
                    );
                }
                let captured = data
                    .metadata
                    .get(&primary_path)
                    .and_then(|m| m.captured_at.as_deref())
                    .unwrap_or("No capture time");
                ui.label(
                    egui::RichText::new(captured)
                        .size(DETAIL_SIZE)
                        .weak(),
                );

                let (badge_text, badge_color) = match (&override_, embedded.is_some()) {
                    (Some(GpsOverride::Set { .. }), _) => (
                        "Sidecar override",
                        egui::Color32::from_rgb(135, 240, 185),
                    ),
                    (Some(GpsOverride::Cleared), _) => (
                        "GPS cleared (override)",
                        egui::Color32::from_rgb(245, 195, 75),
                    ),
                    (None, true) => ("Embedded EXIF", egui::Color32::from_rgb(125, 211, 252)),
                    (None, false) => ("Untagged", ui.visuals().weak_text_color()),
                };
                ui.label(
                    egui::RichText::new(badge_text)
                        .size(DETAIL_SIZE)
                        .color(badge_color),
                );
            });
        });

        ui.add_space(6.0);

        let mut apply_manual = false;
        egui::Grid::new("gps-manual-coords")
            .num_columns(2)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                ui.label(egui::RichText::new("Latitude").size(LABEL_SIZE).weak());
                let r1 = ui.add(
                    egui::TextEdit::singleline(&mut self.lat_input)
                        .hint_text("e.g. 48.208200")
                        .desired_width(140.0),
                );
                if r1.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    apply_manual = true;
                }
                ui.end_row();

                ui.label(egui::RichText::new("Longitude").size(LABEL_SIZE).weak());
                let r2 = ui.add(
                    egui::TextEdit::singleline(&mut self.lon_input)
                        .hint_text("e.g. 16.373800")
                        .desired_width(140.0),
                );
                if r2.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    apply_manual = true;
                }
                ui.end_row();

                ui.label(egui::RichText::new("Altitude (m)").size(LABEL_SIZE).weak());
                let r3 = ui.add(
                    egui::TextEdit::singleline(&mut self.alt_input)
                        .hint_text("optional")
                        .desired_width(140.0),
                );
                if r3.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    apply_manual = true;
                }
                ui.end_row();
            });

        ui.add_space(4.0);
        let targets: Vec<PathBuf> = if self.selected.is_empty() {
            vec![primary_path.clone()]
        } else {
            data.files
                .iter()
                .filter(|p| self.selected.contains(*p))
                .cloned()
                .collect()
        };

        let prev_pad = ui.spacing().button_padding;
        ui.spacing_mut().button_padding = egui::vec2(8.0, 4.0);
        ui.horizontal_wrapped(|ui| {
            let apply_label = if targets.len() > 1 {
                format!("Set ({})", targets.len())
            } else {
                "Set".to_string()
            };
            if ui.button(apply_label).clicked() {
                apply_manual = true;
            }
            if ui
                .add_enabled(effective.is_some(), egui::Button::new("Center"))
                .on_hover_text("Center map on this photo's location")
                .clicked()
            {
                if let Some(coords) = effective {
                    self.map.center_on(coords, Some(14.0));
                }
            }
            let any_has_gps = targets.iter().any(|p| data.effective_gps(p).is_some());
            if ui
                .add_enabled(any_has_gps, egui::Button::new("Clear GPS"))
                .on_hover_text("Remove GPS non-destructively in sidecar")
                .clicked()
            {
                for path in &targets {
                    let next = if data.embedded_gps(path).is_some() {
                        Some(GpsOverride::Cleared)
                    } else {
                        None
                    };
                    outcome.gps_updates.push((path.clone(), next));
                }
                self.synced_inspector = None;
            }
            let any_overridden = targets.iter().any(|p| data.gps_override(p).is_some());
            if any_overridden
                && ui
                    .button("Revert")
                    .on_hover_text("Remove sidecar GPS override and restore original EXIF GPS")
                    .clicked()
            {
                for path in &targets {
                    outcome.gps_updates.push((path.clone(), None));
                }
                self.synced_inspector = None;
            }
        });
        ui.spacing_mut().button_padding = prev_pad;

        if apply_manual {
            match parse_manual_coords(&self.lat_input, &self.lon_input, &self.alt_input) {
                Ok(coords) => {
                    self.coord_error = None;
                    for path in &targets {
                        outcome
                            .gps_updates
                            .push((path.clone(), Some(GpsOverride::from_coords(coords))));
                    }
                    self.map.center_on(coords, Some(13.0));
                    self.synced_inspector = None;
                }
                Err(err) => self.coord_error = Some(err),
            }
        }

        if let Some(err) = self.coord_error.as_deref() {
            ui.add_space(2.0);
            ui.colored_label(
                egui::Color32::LIGHT_RED,
                egui::RichText::new(err).size(DETAIL_SIZE),
            );
        }
    }

    fn show_gpx_section(
        &mut self,
        ui: &mut egui::Ui,
        data: &GpsDataView<'_>,
        default_browse_folder: Option<&Path>,
        outcome: &mut GpsOutcome,
    ) {
        ui.label(
            egui::RichText::new("GPX Track Correlation")
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        ui.add_space(4.0);

        let prev_pad = ui.spacing().button_padding;
        ui.spacing_mut().button_padding = egui::vec2(10.0, 5.0);
        ui.horizontal(|ui| {
            if ui
                .button("Load GPX…")
                .on_hover_text("Browse for a .gpx file (or drag & drop a .gpx file onto the window)")
                .clicked()
            {
                let start = self
                    .gpx
                    .as_ref()
                    .and_then(|g| g.path.parent().map(Path::to_path_buf))
                    .or_else(|| default_browse_folder.map(Path::to_path_buf))
                    .unwrap_or_else(default_browse_dir);
                self.gpx_picker.open_at(start);
            }
            if self.gpx.is_some() {
                if ui
                    .button("Fit track")
                    .on_hover_text("Zoom map to the loaded GPX track")
                    .clicked()
                {
                    if let Some(bounds) = self.gpx.as_ref().and_then(|g| g.track.bounds) {
                        self.map.fit_bounds(bounds);
                    }
                }
                if ui
                    .button("Unload")
                    .on_hover_text("Clear loaded GPX track")
                    .clicked()
                {
                    self.gpx = None;
                    self.gpx_error = None;
                    self.matches.clear();
                    self.matches_dirty = false;
                }
            }
        });
        ui.spacing_mut().button_padding = prev_pad;

        if let Some(err) = self.gpx_error.as_deref() {
            ui.add_space(4.0);
            ui.colored_label(
                egui::Color32::LIGHT_RED,
                egui::RichText::new(err).size(DETAIL_SIZE),
            );
        }

        let Some(loaded) = self.gpx.as_ref() else {
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Drop a .gpx track file anywhere on this workspace or click Load GPX… to correlate photos by capture time.",
                )
                .size(DETAIL_SIZE)
                .weak(),
            );
            return;
        };

        // Track metadata summary.
        ui.add_space(6.0);
        egui::Frame::NONE
            .fill(ui.visuals().widgets.noninteractive.weak_bg_fill)
            .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let title = loaded.track.name.as_deref().unwrap_or(&loaded.file_name);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(title)
                            .size(GROUP_HEADER_SIZE)
                            .strong(),
                    )
                    .truncate(),
                )
                .on_hover_text(loaded.path.display().to_string());
                ui.label(
                    egui::RichText::new(format!(
                        "{} points · {} segments ({} timed)",
                        loaded.track.total_points,
                        loaded.track.segments.len(),
                        loaded.track.timed_points
                    ))
                    .size(DETAIL_SIZE)
                    .weak(),
                );
                if let Some((t0, t1)) = loaded.track.time_span_utc {
                    ui.label(
                        egui::RichText::new(format!(
                            "Start: {} UTC",
                            gps::format_utc_seconds(t0)
                        ))
                        .size(DETAIL_SIZE)
                        .weak(),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "End:   {} UTC",
                            gps::format_utc_seconds(t1)
                        ))
                        .size(DETAIL_SIZE)
                        .weak(),
                    );
                } else {
                    ui.colored_label(
                        egui::Color32::from_rgb(245, 195, 75),
                        egui::RichText::new("Track has no <time> tags; cannot correlate by time.")
                            .size(DETAIL_SIZE),
                    );
                }
            });

        if loaded.track.timed_points == 0 {
            return;
        }

        // Time offset controls (Camera time + Offset = Track UTC).
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new("Time Offset (Camera to Track UTC)")
                .size(GROUP_HEADER_SIZE)
                .strong(),
        );
        ui.add_space(2.0);

        let mut offset_changed = false;
        let prev_pad = ui.spacing().button_padding;
        ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.offset_input)
                    .desired_width(92.0)
                    .hint_text("+00:00:00"),
            );
            let commit =
                edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if commit || ui.button("Apply").clicked() {
                match gps::parse_offset_hms(&self.offset_input) {
                    Some(secs) => {
                        self.offset_secs = secs;
                        self.offset_input = gps::format_offset_hms(secs);
                        self.offset_error = None;
                        offset_changed = true;
                    }
                    None => {
                        self.offset_error =
                            Some("Use +/-HH:MM:SS (e.g. -02:00:00)".to_string());
                    }
                }
            }
            if ui
                .add_enabled(self.offset_secs != 0, egui::Button::new("Reset"))
                .on_hover_text("Reset offset to +00:00:00")
                .clicked()
            {
                self.offset_secs = 0;
                self.offset_input = gps::format_offset_hms(0);
                self.offset_error = None;
                offset_changed = true;
            }
        });

        ui.add_space(3.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (label, delta) in [
                ("-1h", -3_600),
                ("+1h", 3_600),
                ("-1m", -60),
                ("+1m", 60),
                ("-1s", -1),
                ("+1s", 1),
            ] {
                if ui.button(label).clicked() {
                    self.offset_secs = self.offset_secs.saturating_add(delta);
                    self.offset_input = gps::format_offset_hms(self.offset_secs);
                    self.offset_error = None;
                    offset_changed = true;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui
                .button("Auto-align timezone")
                .on_hover_text("Find the 30-minute timezone offset that matches the most photos")
                .clicked()
            {
                let times: Vec<i64> = data
                    .files
                    .iter()
                    .filter_map(|p| data.base_timestamp_secs(p))
                    .collect();
                if let Some(best) =
                    gps::suggest_timezone_offset(&times, self.max_gap.secs(), &loaded.track)
                {
                    self.offset_secs = best;
                    self.offset_input = gps::format_offset_hms(best);
                    self.offset_error = None;
                    offset_changed = true;
                    outcome.status_message = Some(format!(
                        "Auto-aligned GPX offset to {}",
                        gps::format_offset_hms(best)
                    ));
                } else {
                    outcome.status_message =
                        Some("No timezone offset matched any Working Set photo to this track".to_string());
                }
            }
        });
        ui.spacing_mut().button_padding = prev_pad;

        if let Some(err) = self.offset_error.as_deref() {
            ui.colored_label(
                egui::Color32::LIGHT_RED,
                egui::RichText::new(err).size(DETAIL_SIZE),
            );
        }

        // Max interpolation gap selector.
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Max gap").size(LABEL_SIZE).weak());
            let prev_gap = self.max_gap;
            egui::ComboBox::from_id_salt("gps-max-gap")
                .selected_text(self.max_gap.label())
                .width(100.0)
                .show_ui(ui, |ui| {
                    for option in MaxGapChoice::ALL {
                        ui.selectable_value(&mut self.max_gap, option, option.label());
                    }
                });
            if self.max_gap != prev_gap {
                offset_changed = true;
            }
        });

        if offset_changed {
            self.matches_dirty = true;
            self.recompute_gpx_matches_if_needed(data);
        }

        // Live comparison for the selected photo.
        if let Some(primary) = self.primary.as_deref() {
            if let Some(base_t) = data.base_timestamp_secs(primary) {
                let adj = base_t.saturating_add(self.offset_secs);
                let match_note = match self.matches.get(primary).copied() {
                    Some(GpxMatchStatus::Matched {
                        interpolated,
                        nearest_delta_secs,
                        ..
                    }) => {
                        if interpolated {
                            format!("Matched (interpolated, diff {nearest_delta_secs}s)")
                        } else {
                            format!("Matched (diff {nearest_delta_secs}s)")
                        }
                    }
                    Some(GpxMatchStatus::OutOfRange { nearest_delta_secs }) => {
                        format!("Out of range ({nearest_delta_secs}s from track)")
                    }
                    Some(GpxMatchStatus::NoTimestamp) | None => "No timestamp".to_string(),
                };
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Selected: {} UTC",
                        gps::format_utc_seconds(adj)
                    ))
                    .size(DETAIL_SIZE)
                    .weak(),
                );
                ui.label(
                    egui::RichText::new(match_note)
                        .size(DETAIL_SIZE)
                        .weak(),
                );
            }
        }

        // Live match counts across the Working Set.
        let mut matched_total = 0usize;
        let mut applicable_count = 0usize;
        let mut skipped_tagged = 0usize;
        let mut out_of_range = 0usize;
        let mut no_timestamp = 0usize;

        for path in data.files {
            match self.matches.get(path).copied() {
                Some(GpxMatchStatus::Matched { .. }) => {
                    matched_total += 1;
                    if data.effective_gps(path).is_some() && !self.overwrite_existing {
                        skipped_tagged += 1;
                    } else {
                        applicable_count += 1;
                    }
                }
                Some(GpxMatchStatus::OutOfRange { .. }) => out_of_range += 1,
                Some(GpxMatchStatus::NoTimestamp) | None => no_timestamp += 1,
            }
        }

        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(format!(
                "Preview: {matched_total} matched · {out_of_range} out of range · {no_timestamp} undated"
            ))
            .size(LABEL_SIZE),
        );
        if skipped_tagged > 0 {
            ui.label(
                egui::RichText::new(format!(
                    "{skipped_tagged} already tagged (skipped unless Overwrite is checked)"
                ))
                .size(DETAIL_SIZE)
                .weak(),
            );
        }

        ui.add_space(4.0);
        ui.checkbox(
            &mut self.overwrite_existing,
            "Overwrite photos that already have GPS",
        );

        ui.add_space(6.0);
        let apply_text = if applicable_count == 1 {
            "Apply GPX to 1 photo".to_string()
        } else {
            format!("Apply GPX to {applicable_count} photos")
        };
        let apply_btn = egui::Button::new(egui::RichText::new(apply_text).strong())
            .fill(if applicable_count > 0 {
                ui.visuals().selection.bg_fill
            } else {
                ui.visuals().widgets.noninteractive.bg_fill
            })
            .min_size(egui::vec2(ui.available_width(), 30.0));
        if ui.add_enabled(applicable_count > 0, apply_btn).clicked() {
            let mut applied = 0usize;
            for path in data.files {
                if data.effective_gps(path).is_some() && !self.overwrite_existing {
                    continue;
                }
                if let Some(coords) = self.matches.get(path).and_then(|m| m.matched_coords()) {
                    outcome
                        .gps_updates
                        .push((path.clone(), Some(GpsOverride::from_coords(coords))));
                    applied += 1;
                }
            }
            self.synced_inspector = None;
            let noun = if applied == 1 { "photo" } else { "photos" };
            outcome.status_message = Some(format!("Applied GPX coordinates to {applied} {noun}"));
        }
    }
}

fn parse_manual_coords(
    lat_str: &str,
    lon_str: &str,
    alt_str: &str,
) -> Result<GpsCoordinates, String> {
    let latitude = lat_str
        .trim()
        .parse::<f64>()
        .map_err(|_| "Latitude must be a decimal number (e.g. 48.2082)".to_string())?;
    let longitude = lon_str
        .trim()
        .parse::<f64>()
        .map_err(|_| "Longitude must be a decimal number (e.g. 16.3738)".to_string())?;
    let alt_trimmed = alt_str.trim();
    let altitude = if alt_trimmed.is_empty() {
        None
    } else {
        Some(
            alt_trimmed
                .parse::<f64>()
                .map_err(|_| "Altitude must be a decimal number in meters".to_string())?,
        )
    };
    let coords = GpsCoordinates::new(latitude, longitude, altitude);
    coords.validate()?;
    Ok(coords)
}

fn show_gpx_picker_modal(ctx: &egui::Context, picker: &mut GpxPickerModal) -> Option<PathBuf> {
    let mut chosen: Option<PathBuf> = None;
    let mut open = picker.open;
    let mut navigate_to: Option<PathBuf> = None;

    egui::Window::new("Load GPX Track")
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_width(520.0)
        .default_height(420.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(
                egui::RichText::new("Paste a .gpx file path or browse folders below:")
                    .size(LABEL_SIZE)
                    .weak(),
            );
            ui.add_space(4.0);

            let mut submit_path = false;
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 84.0).max(160.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut picker.path_input)
                        .hint_text("/path/to/track.gpx")
                        .desired_width(w),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit_path = true;
                }
                if ui.button("Open").clicked() {
                    submit_path = true;
                }
            });

            if submit_path {
                let candidate = PathBuf::from(picker.path_input.trim());
                if candidate.is_file() {
                    chosen = Some(candidate);
                } else if candidate.is_dir() {
                    picker.error = None;
                    navigate_to = Some(candidate);
                } else {
                    picker.error = Some("File does not exist or is not readable.".to_string());
                }
            }

            if let Some(err) = picker.error.as_deref() {
                ui.add_space(2.0);
                ui.colored_label(
                    egui::Color32::LIGHT_RED,
                    egui::RichText::new(err).size(DETAIL_SIZE),
                );
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            ui.horizontal(|ui| {
                let parent = picker.current_dir.parent().map(Path::to_path_buf);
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
                            .size(DETAIL_SIZE)
                            .weak(),
                    )
                    .truncate(),
                );
            });
            ui.add_space(4.0);

            egui::ScrollArea::vertical()
                .id_salt("gpx-picker-list")
                .max_height(260.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if picker.entries.is_empty() {
                        ui.label(
                            egui::RichText::new("No subfolders or .gpx files in this directory.")
                                .size(DETAIL_SIZE)
                                .weak(),
                        );
                        return;
                    }
                    let icon_tint = ui.visuals().text_color();
                    for entry in &picker.entries {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if entry.is_dir {
                                ui.add(icons::chevron_icon(Chevron::Right, 13.0, icon_tint));
                            } else {
                                ui.add(icons::map_pin_icon(13.0, icon_tint));
                            }
                            let display_name = if entry.is_dir {
                                format!("{}/", entry.name)
                            } else {
                                entry.name.clone()
                            };
                            let resp = ui
                                .add(
                                    egui::Button::selectable(
                                        false,
                                        egui::RichText::new(display_name).size(LABEL_SIZE),
                                    )
                                    .truncate(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if resp.clicked() {
                                if entry.is_dir {
                                    navigate_to = Some(entry.path.clone());
                                } else {
                                    picker.path_input = entry.path.display().to_string();
                                    chosen = Some(entry.path.clone());
                                }
                            }
                        });
                    }
                });
        });

    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        open = false;
    }
    if let Some(dir) = navigate_to {
        picker.navigate(dir);
    }
    if chosen.is_some() {
        open = false;
    }
    picker.open = open;
    chosen
}

fn list_gpx_dir(dir: &Path) -> Vec<DirBrowserEntry> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            dirs.push(DirBrowserEntry {
                path,
                name,
                is_dir: true,
            });
        } else if ft.is_file() && is_gpx_path(&path) {
            files.push(DirBrowserEntry {
                path,
                name,
                is_dir: false,
            });
        }
    }
    dirs.sort_by_key(|a| a.name.to_lowercase());
    files.sort_by_key(|a| a.name.to_lowercase());
    dirs.extend(files);
    dirs
}

pub fn is_gpx_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("gpx"))
}

fn default_browse_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("."))
}
