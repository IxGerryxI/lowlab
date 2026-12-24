//! Interactive Web Mercator slippy-map widget for the GPS workspace.
//!
//! Renders OSM / OpenTopoMap XYZ tiles decoded off the UI thread by
//! `MapTileWorker`, overlays GPX track polylines and clustered photo pins,
//! accepts drag-and-drop photo drops from the filmstrip, and supports dragging
//! existing pins directly on the map.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use eframe::egui;

use crate::core::gps::{
    self, GeoBounds, GpsCoordinates, GpxTrack, MAX_MERCATOR_LAT, MIN_MAP_ZOOM, TILE_SIZE,
};
use crate::core::map_tiles::{MapTilePolicy, MapTileWorker, TileKey, TileProvider, TileResponse};
use crate::ui::filmstrip::GpsDragPayload;
use crate::ui::icons;

const MAX_CACHED_TEXTURES: usize = 96;
const CLUSTER_RADIUS_PX: f32 = 20.0;
const PIN_HIT_RADIUS_PX: f32 = 14.0;
const DEFAULT_CENTER_LAT: f64 = 47.5;
const DEFAULT_CENTER_LON: f64 = 13.0;
const DEFAULT_ZOOM: f64 = 4.0;

/// One photo marker supplied to the map widget for rendering.
#[derive(Clone, Debug)]
pub struct MapMarker {
    pub path: PathBuf,
    pub coords: GpsCoordinates,
    pub is_selected: bool,
    pub is_primary: bool,
    pub is_preview: bool,
}

/// Commands emitted by the slippy map widget on a frame.
#[derive(Default, Debug)]
pub struct MapOutcome {
    pub dropped_photos: Option<(Vec<PathBuf>, GpsCoordinates)>,
    pub moved_pin: Option<(Vec<PathBuf>, GpsCoordinates)>,
    pub clicked_paths: Option<Vec<PathBuf>>,
    pub double_clicked_paths: Option<Vec<PathBuf>>,
}

struct DraggingPin {
    paths: Vec<PathBuf>,
    coords: GpsCoordinates,
}

struct ScreenCluster {
    screen_pos: egui::Pos2,
    coords: GpsCoordinates,
    paths: Vec<PathBuf>,
    any_selected: bool,
    any_primary: bool,
    is_preview: bool,
}

pub struct GpsMapState {
    center_lat: f64,
    center_lon: f64,
    zoom: f64,
    provider: TileProvider,
    policy: MapTilePolicy,
    worker: Option<MapTileWorker>,
    textures: HashMap<TileKey, (u64, egui::TextureHandle)>,
    failed_tiles: HashSet<TileKey>,
    lru_clock: u64,
    tile_generation: u64,
    last_viewport_tiles: Vec<TileKey>,
    dragging_pin: Option<DraggingPin>,
    pending_fit: Option<GeoBounds>,
    last_map_size: egui::Vec2,
    tile_error: Option<String>,
}

impl GpsMapState {
    #[allow(dead_code)]
    pub fn new(ctx: egui::Context) -> Self {
        Self::new_with_config(ctx, TileProvider::default(), MapTilePolicy::default())
    }

    pub fn new_with_config(
        ctx: egui::Context,
        provider: TileProvider,
        policy: MapTilePolicy,
    ) -> Self {
        let wake_ctx = ctx;
        let worker = match MapTileWorker::spawn_with_wake_and_policy(policy, move || {
            wake_ctx.request_repaint();
        }) {
            Ok(worker) => Some(worker),
            Err(err) => {
                eprintln!("[lowlab] map tile worker unavailable: {err}");
                None
            }
        };
        Self {
            center_lat: DEFAULT_CENTER_LAT,
            center_lon: DEFAULT_CENTER_LON,
            zoom: DEFAULT_ZOOM,
            provider,
            policy,
            worker,
            textures: HashMap::new(),
            failed_tiles: HashSet::new(),
            lru_clock: 0,
            tile_generation: 0,
            last_viewport_tiles: Vec::new(),
            dragging_pin: None,
            pending_fit: None,
            last_map_size: egui::Vec2::ZERO,
            tile_error: None,
        }
    }

    pub fn provider(&self) -> TileProvider {
        self.provider
    }

    pub fn set_provider(&mut self, provider: TileProvider) {
        if self.provider != provider {
            self.provider = provider;
            self.failed_tiles.clear();
            self.last_viewport_tiles.clear();
            self.tile_error = None;
            let max_z = f64::from(provider.max_zoom());
            if self.zoom > max_z {
                self.zoom = max_z;
            }
        }
    }

    pub fn set_policy(&mut self, policy: MapTilePolicy) {
        if self.policy != policy {
            self.policy = policy;
            if let Some(worker) = self.worker.as_ref() {
                worker.update_policy(policy);
            }
            self.failed_tiles.clear();
            self.last_viewport_tiles.clear();
            self.tile_error = None;
        }
    }

    pub fn clear_tile_textures(&mut self) {
        self.textures.clear();
        self.failed_tiles.clear();
        self.last_viewport_tiles.clear();
        self.tile_error = None;
    }

    pub fn tile_error(&self) -> Option<&str> {
        self.tile_error.as_deref()
    }

    pub fn retry_failed_tiles(&mut self) {
        self.failed_tiles.clear();
        self.last_viewport_tiles.clear();
        self.tile_error = None;
    }

    pub fn center_on(&mut self, coords: GpsCoordinates, min_zoom: Option<f64>) {
        self.center_lat = coords.latitude.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT);
        self.center_lon = gps::wrap_longitude(coords.longitude);
        if let Some(min_z) = min_zoom {
            let max_z = f64::from(self.provider.max_zoom());
            self.zoom = self.zoom.max(min_z).min(max_z);
        }
        self.pending_fit = None;
    }

    pub fn fit_bounds(&mut self, bounds: GeoBounds) {
        if self.last_map_size.x > 64.0 && self.last_map_size.y > 64.0 {
            let (lat, lon, zoom) = gps::fit_bounds_viewport(
                bounds,
                f64::from(self.last_map_size.x),
                f64::from(self.last_map_size.y),
                48.0,
                f64::from(self.provider.max_zoom()),
            );
            self.center_lat = lat;
            self.center_lon = lon;
            self.zoom = zoom;
            self.pending_fit = None;
        } else {
            self.pending_fit = Some(bounds);
        }
    }

    /// Drains decoded map tiles from the background worker and uploads new GPU
    /// textures (capped at `MAX_CACHED_TEXTURES`).
    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        let Some(worker) = self.worker.as_ref() else {
            return false;
        };
        let responses = worker.drain_responses();
        if responses.is_empty() {
            return false;
        }
        for response in responses {
            match response {
                TileResponse::Loaded { key, image } => {
                    self.lru_clock = self.lru_clock.wrapping_add(1);
                    let handle = ctx.load_texture(
                        format!(
                            "lowlab-map-tile:{}:{}/{}/{}",
                            key.provider.id(),
                            key.z,
                            key.x,
                            key.y
                        ),
                        egui::ColorImage::from_rgb(image.size, &image.rgb8),
                        egui::TextureOptions::LINEAR,
                    );
                    self.textures.insert(key, (self.lru_clock, handle));
                    self.failed_tiles.remove(&key);
                    self.tile_error = None;
                }
                TileResponse::OfflineMiss { key } => {
                    self.failed_tiles.insert(key);
                }
                TileResponse::Failed { key, message } => {
                    self.failed_tiles.insert(key);
                    self.tile_error = Some(message);
                }
            }
        }
        self.evict_lru_textures();
        ctx.request_repaint();
        true
    }

    fn evict_lru_textures(&mut self) {
        if self.textures.len() <= MAX_CACHED_TEXTURES {
            return;
        }
        let mut entries: Vec<(TileKey, u64)> = self
            .textures
            .iter()
            .map(|(&k, (stamp, _))| (k, *stamp))
            .collect();
        entries.sort_by_key(|&(_, stamp)| stamp);
        let remove_count = self.textures.len().saturating_sub(MAX_CACHED_TEXTURES);
        for (key, _) in entries.into_iter().take(remove_count) {
            self.textures.remove(&key);
        }
    }

    /// Returns the geographic bounding box currently visible on the map, or
    /// `None` before the first rendered frame.
    pub fn visible_bounds(&self) -> Option<GeoBounds> {
        if self.last_map_size.x <= 1.0 || self.last_map_size.y <= 1.0 {
            return None;
        }
        let map_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, self.last_map_size);
        let (max_lat, min_lon) = self.screen_to_lat_lon(map_rect, map_rect.left_top());
        let (min_lat, max_lon) = self.screen_to_lat_lon(map_rect, map_rect.right_bottom());
        Some(GeoBounds {
            min_lat: min_lat.min(max_lat),
            max_lat: min_lat.max(max_lat),
            min_lon: min_lon.min(max_lon),
            max_lon: min_lon.max(max_lon),
        })
    }

    /// Renders the interactive slippy map inside `rect` (allocating the
    /// remaining available area of `ui`).
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        markers: &[MapMarker],
        gpx_track: Option<&GpxTrack>,
    ) -> MapOutcome {
        self.show_with_options(ui, markers, gpx_track, false)
    }

    /// Renders the interactive slippy map. When `read_only` is `true`, pin
    /// dragging and filmstrip drops are disabled while click/double-click
    /// inspection, zooming, and panning remain active.
    pub fn show_with_options(
        &mut self,
        ui: &mut egui::Ui,
        markers: &[MapMarker],
        gpx_track: Option<&GpxTrack>,
        read_only: bool,
    ) -> MapOutcome {
        let mut outcome = MapOutcome::default();
        let ctx = ui.ctx().clone();

        let size = ui.available_size().max(egui::vec2(100.0, 100.0));
        let (map_rect, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
        self.last_map_size = map_rect.size();

        if let Some(bounds) = self.pending_fit.take() {
            let (lat, lon, zoom) = gps::fit_bounds_viewport(
                bounds,
                f64::from(map_rect.width()),
                f64::from(map_rect.height()),
                48.0,
                f64::from(self.provider.max_zoom()),
            );
            self.center_lat = lat;
            self.center_lon = lon;
            self.zoom = zoom;
        }

        let active_filmstrip_drag: Option<GpsDragPayload> = if read_only {
            None
        } else {
            egui::DragAndDrop::payload::<GpsDragPayload>(&ctx).map(|p| (*p).clone())
        };
        if read_only {
            self.dragging_pin = None;
        }

        // Handle cursor-anchored mouse wheel zoom when hovering the map.
        if response.hovered() {
            let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll_y.abs() > 0.0 {
                let pointer_pos = ui.input(|i| i.pointer.hover_pos()).unwrap_or(map_rect.center());
                let (anchor_lat, anchor_lon) = self.screen_to_lat_lon(map_rect, pointer_pos);
                let max_z = f64::from(self.provider.max_zoom());
                let next_zoom = (self.zoom + f64::from(scroll_y) * 0.004).clamp(MIN_MAP_ZOOM, max_z);
                if (next_zoom - self.zoom).abs() > 1e-5 {
                    self.zoom = next_zoom;
                    // Re-center so `anchor_lat/lon` stays pinned under `pointer_pos`.
                    let (ax, ay) = gps::lat_lon_to_world_px(anchor_lat, anchor_lon, self.zoom);
                    let dx = f64::from(pointer_pos.x - map_rect.center().x);
                    let dy = f64::from(pointer_pos.y - map_rect.center().y);
                    let (new_lat, new_lon) =
                        gps::world_px_to_lat_lon(ax - dx, ay - dy, self.zoom);
                    self.center_lat = new_lat;
                    self.center_lon = new_lon;
                }
            }
        }

        // Paint clipped map background, XYZ tiles, GPX track, and photo pins.
        let map_painter = ui.painter().with_clip_rect(map_rect);
        map_painter.rect_filled(map_rect, 4.0, egui::Color32::from_rgb(24, 30, 38));

        self.paint_tiles(&map_painter, map_rect);

        if let Some(track) = gpx_track {
            self.paint_gpx_track(&map_painter, map_rect, track);
        }

        // Build screen-space clusters for pins, overriding position for any pin
        // currently being dragged on the map.
        let clusters = self.cluster_markers(map_rect, markers);
        let mut pin_consumed_drag = false;
        let mut pin_hovered = false;

        // First render preview pins behind saved pins, then saved pins on top.
        for cluster in clusters.iter().filter(|c| c.is_preview) {
            paint_cluster_pin(ui, &map_painter, cluster, false);
        }

        let pointer_pos = ui.input(|i| i.pointer.interact_pos());
        let primary_down = ui.input(|i| i.pointer.primary_down());
        let primary_released = ui.input(|i| i.pointer.primary_released());

        // Continue an active map-pin drag if one is in progress.
        let dragged_lat_lon = if self.dragging_pin.is_some() {
            pointer_pos.map(|pos| {
                let clamped = egui::pos2(
                    pos.x.clamp(map_rect.left(), map_rect.right()),
                    pos.y.clamp(map_rect.top(), map_rect.bottom()),
                );
                self.screen_to_lat_lon(map_rect, clamped)
            })
        } else {
            None
        };
        if let Some(ref mut dragging) = self.dragging_pin {
            pin_consumed_drag = true;
            if let Some((lat, lon)) = dragged_lat_lon {
                dragging.coords = GpsCoordinates::new(lat, lon, dragging.coords.altitude);
            }
            if primary_released || !primary_down {
                if let Some(finished) = self.dragging_pin.take() {
                    outcome.moved_pin = Some((finished.paths, finished.coords));
                }
            }
        }

        for (idx, cluster) in clusters.iter().enumerate().filter(|(_, c)| !c.is_preview) {
            let hit_rect = egui::Rect::from_center_size(
                cluster.screen_pos,
                egui::vec2(PIN_HIT_RADIUS_PX * 2.0, PIN_HIT_RADIUS_PX * 2.0),
            );
            let pin_id = ui.make_persistent_id(("gps-map-pin", idx, cluster.paths.first()));
            let sense = if read_only {
                egui::Sense::click()
            } else {
                egui::Sense::click_and_drag()
            };
            let pin_resp = ui.interact(hit_rect, pin_id, sense);
            let hovered = pin_resp.hovered() && active_filmstrip_drag.is_none();
            if hovered {
                pin_hovered = true;
            }
            let tip = format_cluster_tooltip(cluster, read_only);
            let hover_cursor = if read_only {
                egui::CursorIcon::PointingHand
            } else {
                egui::CursorIcon::Grab
            };
            let pin_resp = if active_filmstrip_drag.is_none() {
                pin_resp.on_hover_cursor(hover_cursor).on_hover_text(tip)
            } else {
                pin_resp
            };

            paint_cluster_pin(ui, &map_painter, cluster, hovered);

            if active_filmstrip_drag.is_none() && self.dragging_pin.is_none() {
                if !read_only && pin_resp.drag_started() {
                    self.dragging_pin = Some(DraggingPin {
                        paths: cluster.paths.clone(),
                        coords: cluster.coords,
                    });
                    pin_consumed_drag = true;
                } else if pin_resp.double_clicked() {
                    outcome.double_clicked_paths = Some(cluster.paths.clone());
                } else if pin_resp.clicked() {
                    outcome.clicked_paths = Some(cluster.paths.clone());
                }
            }
        }

        // Paint live dragged pin & readout on top of everything.
        if let Some(dragging) = self.dragging_pin.as_ref() {
            let pos = self.lat_lon_to_screen(map_rect, dragging.coords.latitude, dragging.coords.longitude);
            paint_drop_crosshair(&map_painter, pos, &dragging.coords, dragging.paths.len(), "Move");
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        }

        // Pan the map when dragging the empty canvas (not a pin or filmstrip drop).
        if !pin_consumed_drag
            && active_filmstrip_drag.is_none()
            && self.dragging_pin.is_none()
            && response.dragged_by(egui::PointerButton::Primary)
        {
            let delta = response.drag_delta();
            if delta != egui::Vec2::ZERO {
                let (cx, cy) =
                    gps::lat_lon_to_world_px(self.center_lat, self.center_lon, self.zoom);
                let (new_lat, new_lon) = gps::world_px_to_lat_lon(
                    cx - f64::from(delta.x),
                    cy - f64::from(delta.y),
                    self.zoom,
                );
                self.center_lat = new_lat;
                self.center_lon = new_lon;
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            }
        } else if !pin_hovered && active_filmstrip_drag.is_none() && response.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::Grab);
        }

        // Filmstrip drag-and-drop drop target.
        if let Some(payload) = active_filmstrip_drag {
            if let Some(pos) = ctx.pointer_hover_pos().filter(|p| map_rect.contains(*p)) {
                let (lat, lon) = self.screen_to_lat_lon(map_rect, pos);
                let coords = GpsCoordinates::new(lat, lon, None);
                map_painter.rect_stroke(
                    map_rect.shrink(1.0),
                    4.0,
                    egui::Stroke::new(2.5, ui.visuals().selection.stroke.color),
                    egui::StrokeKind::Inside,
                );
                paint_drop_crosshair(&map_painter, pos, &coords, payload.paths.len(), "Drop");

                if ui.input(|i| i.pointer.any_released()) {
                    if let Some(taken) = egui::DragAndDrop::take_payload::<GpsDragPayload>(&ctx) {
                        outcome.dropped_photos = Some((taken.paths.clone(), coords));
                    }
                }
            }
        }

        // Overlay zoom buttons (top-left), live cursor coords (bottom-left),
        // and OSM attribution (bottom-right).
        self.show_zoom_buttons(ui, map_rect);
        self.paint_status_overlays(ui, &map_painter, map_rect);

        map_painter.rect_stroke(
            map_rect,
            4.0,
            ui.visuals().widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        );

        outcome
    }

    fn paint_tiles(&mut self, painter: &egui::Painter, map_rect: egui::Rect) {
        let max_z = self.provider.max_zoom();
        let tile_z = (self.zoom.floor() as i32).clamp(2, i32::from(max_z)) as u8;
        let tiles_per_axis = 1u32 << tile_z;
        let tile_scale = 2f64.powf(self.zoom - f64::from(tile_z));
        let tile_screen_size = TILE_SIZE * tile_scale;

        let (center_wx, center_wy) =
            gps::lat_lon_to_world_px(self.center_lat, self.center_lon, self.zoom);
        let top_left_wx = center_wx - f64::from(map_rect.width()) * 0.5;
        let top_left_wy = center_wy - f64::from(map_rect.height()) * 0.5;

        let min_tx = (top_left_wx / tile_screen_size).floor() as i64;
        let max_tx = ((top_left_wx + f64::from(map_rect.width())) / tile_screen_size).floor() as i64;
        let min_ty = ((top_left_wy / tile_screen_size).floor() as i64).clamp(0, i64::from(tiles_per_axis) - 1);
        let max_ty = (((top_left_wy + f64::from(map_rect.height())) / tile_screen_size).floor() as i64)
            .clamp(0, i64::from(tiles_per_axis) - 1);

        let mut missing: Vec<(f64, TileKey)> = Vec::new();
        let center_tx = center_wx / tile_screen_size;
        let center_ty = center_wy / tile_screen_size;

        for ty_i in min_ty..=max_ty {
            let ty = ty_i as u32;
            for tx_i in min_tx..=max_tx {
                let wrapped_tx = tx_i.rem_euclid(i64::from(tiles_per_axis)) as u32;
                let key = TileKey {
                    provider: self.provider,
                    z: tile_z,
                    x: wrapped_tx,
                    y: ty,
                };
                let sx = map_rect.left() + ((tx_i as f64) * tile_screen_size - top_left_wx) as f32;
                let sy = map_rect.top() + ((ty_i as f64) * tile_screen_size - top_left_wy) as f32;
                let dst = egui::Rect::from_min_size(
                    egui::pos2(sx, sy),
                    egui::vec2(tile_screen_size as f32 + 0.5, tile_screen_size as f32 + 0.5),
                );

                if let Some((stamp, tex)) = self.textures.get_mut(&key) {
                    self.lru_clock = self.lru_clock.wrapping_add(1);
                    *stamp = self.lru_clock;
                    painter.image(
                        tex.id(),
                        dst,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                } else {
                    // Fallback to an already-loaded ancestor tile while zooming in.
                    self.paint_ancestor_tile(painter, dst, key);
                    if !self.failed_tiles.contains(&key) {
                        let dist_sq = ((tx_i as f64 + 0.5) - center_tx).powi(2)
                            + ((ty_i as f64 + 0.5) - center_ty).powi(2);
                        missing.push((dist_sq, key));
                    }
                }
            }
        }

        if !missing.is_empty() {
            missing.sort_by(|a, b| a.0.total_cmp(&b.0));
            let request_keys: Vec<TileKey> = missing.into_iter().map(|(_, k)| k).collect();
            if request_keys != self.last_viewport_tiles {
                self.tile_generation = self.tile_generation.wrapping_add(1);
                self.last_viewport_tiles = request_keys.clone();
                if let Some(worker) = self.worker.as_ref() {
                    worker.request_viewport_tiles(self.tile_generation, request_keys);
                }
            }
        }
    }

    fn paint_ancestor_tile(&self, painter: &egui::Painter, dst: egui::Rect, key: TileKey) {
        let mut shift = 1u8;
        while shift <= 3 && key.z >= shift {
            let parent_z = key.z - shift;
            let parent_x = key.x >> shift;
            let parent_y = key.y >> shift;
            let parent_key = TileKey {
                provider: key.provider,
                z: parent_z,
                x: parent_x,
                y: parent_y,
            };
            if let Some((_, tex)) = self.textures.get(&parent_key) {
                let div = f32::from(1u16 << shift);
                let sub_x = (key.x & ((1 << shift) - 1)) as f32 / div;
                let sub_y = (key.y & ((1 << shift) - 1)) as f32 / div;
                let uv = egui::Rect::from_min_max(
                    egui::pos2(sub_x, sub_y),
                    egui::pos2(sub_x + 1.0 / div, sub_y + 1.0 / div),
                );
                painter.image(tex.id(), dst, uv, egui::Color32::WHITE);
                return;
            }
            shift += 1;
        }
        // Subtle placeholder grid tile before any ancestor is cached.
        painter.rect_stroke(
            dst,
            0.0,
            egui::Stroke::new(0.5, egui::Color32::from_rgb(38, 46, 58)),
            egui::StrokeKind::Inside,
        );
    }

    fn paint_gpx_track(&self, painter: &egui::Painter, map_rect: egui::Rect, track: &GpxTrack) {
        let casing = egui::Stroke::new(5.0, egui::Color32::from_rgba_unmultiplied(15, 23, 35, 190));
        let core = egui::Stroke::new(2.5, egui::Color32::from_rgb(56, 189, 248));
        let padded = map_rect.expand(64.0);

        for segment in &track.segments {
            if segment.points.is_empty() {
                continue;
            }
            let mut screen_pts: Vec<egui::Pos2> = Vec::with_capacity(segment.points.len().min(512));
            let mut last_kept: Option<egui::Pos2> = None;
            for pt in &segment.points {
                let pos = self.lat_lon_to_screen(map_rect, pt.latitude, pt.longitude);
                if let Some(prev) = last_kept {
                    if prev.distance_sq(pos) < 2.25 {
                        continue;
                    }
                }
                screen_pts.push(pos);
                last_kept = Some(pos);
            }
            // Always preserve exact segment endpoint.
            if let Some(last) = segment.points.last() {
                let end_pos = self.lat_lon_to_screen(map_rect, last.latitude, last.longitude);
                if screen_pts.last() != Some(&end_pos) {
                    screen_pts.push(end_pos);
                }
            }

            if screen_pts.len() >= 2 {
                // Draw visible chunks to avoid painting thousands of off-screen vertices.
                let mut chunk: Vec<egui::Pos2> = Vec::new();
                for pair in screen_pts.windows(2) {
                    let a = pair[0];
                    let b = pair[1];
                    if padded.contains(a) || padded.contains(b) {
                        if chunk.last() != Some(&a) {
                            if chunk.len() >= 2 {
                                painter.add(egui::Shape::line(chunk.clone(), casing));
                                painter.add(egui::Shape::line(std::mem::take(&mut chunk), core));
                            } else {
                                chunk.clear();
                            }
                            chunk.push(a);
                        }
                        chunk.push(b);
                    } else if chunk.len() >= 2 {
                        painter.add(egui::Shape::line(chunk.clone(), casing));
                        painter.add(egui::Shape::line(std::mem::take(&mut chunk), core));
                    } else {
                        chunk.clear();
                    }
                }
                if chunk.len() >= 2 {
                    painter.add(egui::Shape::line(chunk.clone(), casing));
                    painter.add(egui::Shape::line(chunk, core));
                }
            }

            if let Some(&first) = screen_pts.first() {
                if padded.contains(first) {
                    painter.circle_filled(first, 5.0, egui::Color32::from_rgb(34, 197, 94));
                    painter.circle_stroke(first, 5.0, egui::Stroke::new(1.5, egui::Color32::WHITE));
                }
            }
            if let Some(&last) = screen_pts.last() {
                if screen_pts.len() > 1 && padded.contains(last) {
                    painter.circle_filled(last, 5.0, egui::Color32::from_rgb(239, 68, 68));
                    painter.circle_stroke(last, 5.0, egui::Stroke::new(1.5, egui::Color32::WHITE));
                }
            }
        }
    }

    fn cluster_markers(&self, map_rect: egui::Rect, markers: &[MapMarker]) -> Vec<ScreenCluster> {
        let dragging_paths = self.dragging_pin.as_ref().map(|d| d.paths.as_slice());
        cluster_markers_spatial(
            map_rect,
            markers,
            dragging_paths,
            |lat, lon| self.lat_lon_to_screen(map_rect, lat, lon),
        )
    }

    fn show_zoom_buttons(&mut self, ui: &mut egui::Ui, map_rect: egui::Rect) {
        let max_z = f64::from(self.provider.max_zoom());
        let btn_size = egui::vec2(28.0, 28.0);
        let top_left = map_rect.left_top() + egui::vec2(10.0, 10.0);

        let plus_rect = egui::Rect::from_min_size(top_left, btn_size);
        let minus_rect =
            egui::Rect::from_min_size(top_left + egui::vec2(0.0, btn_size.y + 4.0), btn_size);

        if map_overlay_button(ui, plus_rect, "gps-zoom-in", "+", self.zoom < max_z, "Zoom in") {
            self.zoom = (self.zoom + 1.0).min(max_z);
        }
        if map_overlay_button(
            ui,
            minus_rect,
            "gps-zoom-out",
            "-",
            self.zoom > MIN_MAP_ZOOM,
            "Zoom out",
        ) {
            self.zoom = (self.zoom - 1.0).max(MIN_MAP_ZOOM);
        }
    }

    fn paint_status_overlays(
        &self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        map_rect: egui::Rect,
    ) {
        let font = egui::FontId::proportional(12.5);
        let bg = egui::Color32::from_rgba_unmultiplied(16, 20, 26, 200);
        let text_color = egui::Color32::from_gray(225);

        // Bottom-right attribution (required by OSM / OpenTopoMap).
        let attr_text = if self.policy.offline_only {
            format!("{}  ·  Offline", self.provider.attribution())
        } else {
            self.provider.attribution().to_string()
        };
        let attr_galley = painter.layout_no_wrap(attr_text, font.clone(), text_color);
        let attr_size = attr_galley.size() + egui::vec2(12.0, 6.0);
        let attr_rect = egui::Rect::from_min_size(
            egui::pos2(
                map_rect.right() - attr_size.x - 8.0,
                map_rect.bottom() - attr_size.y - 8.0,
            ),
            attr_size,
        );
        painter.rect_filled(attr_rect, 4.0, bg);
        painter.galley(
            attr_rect.min + egui::vec2(6.0, 3.0),
            attr_galley,
            text_color,
        );

        // Bottom-left cursor coordinates readout.
        if let Some(pos) = ui.input(|i| i.pointer.hover_pos()).filter(|p| map_rect.contains(*p)) {
            let (lat, lon) = self.screen_to_lat_lon(map_rect, pos);
            let readout = format!(
                "{}  ·  z{:.1}",
                GpsCoordinates::new(lat, lon, None).format_short(),
                self.zoom
            );
            let galley = painter.layout_no_wrap(readout, font, text_color);
            let size = galley.size() + egui::vec2(12.0, 6.0);
            let rect = egui::Rect::from_min_size(
                egui::pos2(map_rect.left() + 8.0, map_rect.bottom() - size.y - 8.0),
                size,
            );
            painter.rect_filled(rect, 4.0, bg);
            painter.galley(rect.min + egui::vec2(6.0, 3.0), galley, text_color);
        }
    }

    pub fn lat_lon_to_screen(&self, map_rect: egui::Rect, lat: f64, lon: f64) -> egui::Pos2 {
        let (cx, cy) = gps::lat_lon_to_world_px(self.center_lat, self.center_lon, self.zoom);
        let (px, py) = gps::lat_lon_to_world_px(lat, lon, self.zoom);
        let world_width = TILE_SIZE * 2f64.powf(self.zoom);
        let mut dx = px - cx;
        if dx > world_width * 0.5 {
            dx -= world_width;
        } else if dx < -world_width * 0.5 {
            dx += world_width;
        }
        let dy = py - cy;
        egui::pos2(
            map_rect.center().x + dx as f32,
            map_rect.center().y + dy as f32,
        )
    }

    pub fn screen_to_lat_lon(&self, map_rect: egui::Rect, pos: egui::Pos2) -> (f64, f64) {
        let (cx, cy) = gps::lat_lon_to_world_px(self.center_lat, self.center_lon, self.zoom);
        let dx = f64::from(pos.x - map_rect.center().x);
        let dy = f64::from(pos.y - map_rect.center().y);
        gps::world_px_to_lat_lon(cx + dx, cy + dy, self.zoom)
    }
}

fn map_overlay_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: &str,
    label: &str,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let mut resp = ui.interact(rect, ui.make_persistent_id(id), sense);
    if enabled {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    resp = resp.on_hover_text(tooltip);

    let bg = if !enabled {
        egui::Color32::from_rgba_unmultiplied(24, 28, 34, 150)
    } else if resp.hovered() {
        egui::Color32::from_rgba_unmultiplied(48, 56, 68, 235)
    } else {
        egui::Color32::from_rgba_unmultiplied(24, 28, 34, 215)
    };
    let fg = if enabled {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_gray(120)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, bg);
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, egui::Color32::from_gray(85)),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(16.0),
        fg,
    );
    enabled && resp.clicked()
}

fn paint_cluster_pin(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    cluster: &ScreenCluster,
    hovered: bool,
) {
    let center = cluster.screen_pos;
    let radius = if cluster.any_primary {
        13.0
    } else if cluster.any_selected || hovered {
        11.5
    } else {
        10.0
    };

    let (fill, stroke, icon_tint) = if cluster.is_preview {
        (
            egui::Color32::from_rgba_unmultiplied(245, 180, 50, 215),
            egui::Stroke::new(2.0, egui::Color32::from_rgb(45, 32, 8)),
            egui::Color32::from_rgb(35, 24, 6),
        )
    } else if cluster.any_primary || cluster.any_selected {
        (
            ui.visuals().selection.bg_fill,
            egui::Stroke::new(2.2, egui::Color32::WHITE),
            egui::Color32::WHITE,
        )
    } else {
        (
            egui::Color32::from_rgb(28, 158, 106),
            egui::Stroke::new(2.0, egui::Color32::WHITE),
            egui::Color32::WHITE,
        )
    };

    // Subtle ground shadow for contrast on bright map tiles.
    painter.circle_filled(
        center + egui::vec2(0.0, 2.0),
        radius + 1.0,
        egui::Color32::from_black_alpha(110),
    );
    painter.circle_filled(center, radius, fill);
    painter.circle_stroke(center, radius, stroke);

    if cluster.paths.len() > 1 {
        painter.text(
            center,
            egui::Align2::CENTER_CENTER,
            cluster.paths.len().to_string(),
            egui::FontId::proportional(12.5),
            icon_tint,
        );
    } else {
        let icon_rect = egui::Rect::from_center_size(center, egui::vec2(13.0, 13.0));
        icons::map_pin_icon(13.0, icon_tint).paint_at(ui, icon_rect);
    }
}

fn paint_drop_crosshair(
    painter: &egui::Painter,
    pos: egui::Pos2,
    coords: &GpsCoordinates,
    count: usize,
    verb: &str,
) {
    let accent = egui::Color32::from_rgb(96, 190, 255);
    painter.circle_stroke(pos, 16.0, egui::Stroke::new(2.0, accent));
    painter.line_segment(
        [pos - egui::vec2(22.0, 0.0), pos - egui::vec2(6.0, 0.0)],
        egui::Stroke::new(1.5, accent),
    );
    painter.line_segment(
        [pos + egui::vec2(6.0, 0.0), pos + egui::vec2(22.0, 0.0)],
        egui::Stroke::new(1.5, accent),
    );
    painter.line_segment(
        [pos - egui::vec2(0.0, 22.0), pos - egui::vec2(0.0, 6.0)],
        egui::Stroke::new(1.5, accent),
    );
    painter.line_segment(
        [pos + egui::vec2(0.0, 6.0), pos + egui::vec2(0.0, 22.0)],
        egui::Stroke::new(1.5, accent),
    );

    let noun = if count == 1 { "photo" } else { "photos" };
    let label = format!("{verb} {count} {noun} · {}", coords.format_short());
    let font = egui::FontId::proportional(13.0);
    let galley = painter.layout_no_wrap(label, font, egui::Color32::WHITE);
    let box_size = galley.size() + egui::vec2(14.0, 8.0);
    let box_rect = egui::Rect::from_center_size(pos + egui::vec2(0.0, -32.0), box_size);
    painter.rect_filled(box_rect, 5.0, egui::Color32::from_rgba_unmultiplied(15, 23, 35, 230));
    painter.rect_stroke(
        box_rect,
        5.0,
        egui::Stroke::new(1.0, accent),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        box_rect.center() - galley.size() * 0.5,
        galley,
        egui::Color32::WHITE,
    );
}

fn format_cluster_tooltip(cluster: &ScreenCluster, read_only: bool) -> String {
    let mut lines = Vec::new();
    if cluster.paths.len() == 1 {
        let name = cluster.paths[0]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| cluster.paths[0].display().to_string());
        lines.push(name);
    } else {
        lines.push(format!("{} photos at this location", cluster.paths.len()));
        for path in cluster.paths.iter().take(5) {
            if let Some(name) = path.file_name() {
                lines.push(format!("• {}", name.to_string_lossy()));
            }
        }
        if cluster.paths.len() > 5 {
            lines.push(format!("… and {} more", cluster.paths.len() - 5));
        }
    }
    lines.push(cluster.coords.format_short());
    if let Some(alt) = cluster.coords.altitude {
        lines.push(format!("Altitude: {}", gps::format_altitude(alt)));
    }
    if read_only {
        if cluster.paths.len() == 1 {
            lines.push("Click to select · Double-click to Develop".to_string());
        } else {
            lines.push("Click to browse cluster · Double-click to zoom in".to_string());
        }
    } else {
        lines.push("Click to select · Drag pin to move".to_string());
    }
    lines.join("\n")
}

/// O(N) 2D screen-grid spatial clustering for smooth 60 FPS global map rendering
/// across tens of thousands of geotagged photos.
fn cluster_markers_spatial<F>(
    map_rect: egui::Rect,
    markers: &[MapMarker],
    dragging_paths: Option<&[PathBuf]>,
    project: F,
) -> Vec<ScreenCluster>
where
    F: Fn(f64, f64) -> egui::Pos2,
{
    let mut clusters: Vec<ScreenCluster> = Vec::new();
    let mut grid: HashMap<(bool, i32, i32), Vec<usize>> = HashMap::new();
    let radius_sq = CLUSTER_RADIUS_PX * CLUSTER_RADIUS_PX;
    let inv_cell = 1.0 / CLUSTER_RADIUS_PX;
    let visible = map_rect.expand(32.0);

    for marker in markers {
        if let Some(dragging) = dragging_paths {
            if !marker.is_preview && dragging.contains(&marker.path) {
                continue;
            }
        }
        let pos = project(marker.coords.latitude, marker.coords.longitude);
        if !visible.contains(pos) {
            continue;
        }
        let cx = ((pos.x - map_rect.left()) * inv_cell).floor() as i32;
        let cy = ((pos.y - map_rect.top()) * inv_cell).floor() as i32;

        let mut matched_idx = None;
        'search: for dy in -1..=1 {
            for dx in -1..=1 {
                if let Some(bucket) = grid.get(&(marker.is_preview, cx + dx, cy + dy)) {
                    for &idx in bucket {
                        if clusters[idx].screen_pos.distance_sq(pos) <= radius_sq {
                            matched_idx = Some(idx);
                            break 'search;
                        }
                    }
                }
            }
        }

        if let Some(idx) = matched_idx {
            let existing = &mut clusters[idx];
            existing.paths.push(marker.path.clone());
            existing.any_selected |= marker.is_selected;
            existing.any_primary |= marker.is_primary;
        } else {
            let idx = clusters.len();
            clusters.push(ScreenCluster {
                screen_pos: pos,
                coords: marker.coords,
                paths: vec![marker.path.clone()],
                any_selected: marker.is_selected,
                any_primary: marker.is_primary,
                is_preview: marker.is_preview,
            });
            grid.entry((marker.is_preview, cx, cy))
                .or_default()
                .push(idx);
        }
    }
    clusters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_clustering_merges_nearby_and_separates_distant_markers() {
        let map_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let markers = vec![
            MapMarker {
                path: PathBuf::from("/a.nef"),
                coords: GpsCoordinates::new(48.2082, 16.3738, None),
                is_selected: false,
                is_primary: false,
                is_preview: false,
            },
            MapMarker {
                path: PathBuf::from("/b.nef"),
                coords: GpsCoordinates::new(48.2083, 16.3739, None),
                is_selected: true,
                is_primary: false,
                is_preview: false,
            },
            MapMarker {
                path: PathBuf::from("/c.nef"),
                coords: GpsCoordinates::new(47.2692, 11.4041, None),
                is_selected: false,
                is_primary: true,
                is_preview: false,
            },
        ];
        // Project directly into deterministic screen coordinates.
        let clusters = cluster_markers_spatial(map_rect, &markers, None, |lat, _lon| {
            if lat > 48.0 {
                egui::pos2(200.0 + ((lat - 48.2082) * 10000.0) as f32, 200.0)
            } else {
                egui::pos2(500.0, 300.0)
            }
        });
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0].paths.len(), 2);
        assert!(clusters[0].any_selected);
        assert_eq!(clusters[1].paths.len(), 1);
        assert!(clusters[1].any_primary);
    }
}
