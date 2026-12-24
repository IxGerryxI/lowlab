//! Horizontal scrollable Working Set filmstrip shared by the Develop and GPS
//! stages.
//!
//! Pure presentation (AGENTS.md): reuses thumbnail textures owned by
//! `LibraryState` (no duplicate decoding or GPU textures), paints a compact
//! location pin badge on geotagged thumbnails, and emits click / drag actions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::loader;
use crate::ui::icons;

const THUMB_EDGE: f32 = 64.0;
const SCROLL_BAR_PADDING: f32 = 14.0;
/// Total vertical height reserved for the filmstrip strip (thumbs + scrollbar).
pub const FILMSTRIP_HEIGHT: f32 = THUMB_EDGE + SCROLL_BAR_PADDING + 6.0;
const DRAG_PREVIEW_EDGE: f32 = 60.0;

/// Location pin indicator state for one filmstrip thumbnail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilmstripPinState {
    #[default]
    None,
    /// Photo already has effective GPS (embedded EXIF or saved sidecar override).
    Tagged,
    /// Photo has an unsaved live GPX preview match.
    GpxPreview,
}

/// Payload carried by `egui::DragAndDrop` when dragging one or more thumbnails
/// from the GPS filmstrip onto the map.
#[derive(Clone, Debug)]
pub struct GpsDragPayload {
    pub paths: Vec<PathBuf>,
}

/// Click action emitted by the GPS multi-select draggable filmstrip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpsFilmstripClick {
    pub path: PathBuf,
    pub index: usize,
    pub toggle_multi: bool,
    pub range_select: bool,
}

#[derive(Default)]
pub struct FilmstripState {
    last_active: Option<PathBuf>,
}

impl FilmstripState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Renders all image files in `files` as a horizontal scrollable strip for
    /// Develop. Returns `Some(path)` when the user clicks a thumbnail.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        files: &[PathBuf],
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
        active_path: Option<&Path>,
        has_gps: impl Fn(&Path) -> bool,
        rating: impl Fn(&Path) -> Option<u8>,
    ) -> Option<PathBuf> {
        let mut clicked = None;

        let active_changed = self.last_active.as_deref() != active_path;
        if active_changed {
            self.last_active = active_path.map(Path::to_path_buf);
        }

        let image_files: Vec<&PathBuf> = files
            .iter()
            .filter(|path| loader::is_importable_image(path))
            .collect();

        if image_files.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new("Select a folder to browse images in the filmstrip.")
                        .weak()
                        .small(),
                );
            });
            return None;
        }

        ui.scope(|ui| {
            // Lets plain vertical mouse-wheel scrolling pan the strip sideways.
            ui.style_mut().always_scroll_the_only_direction = true;
            egui::ScrollArea::horizontal()
                .id_salt("develop-filmstrip")
                .max_width(ui.available_width())
                .max_height(THUMB_EDGE + SCROLL_BAR_PADDING)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for path in image_files {
                            let is_active = active_path == Some(path.as_path());
                            let tagged = has_gps(path);
                            let stars = rating(path).filter(|r| (1..=5).contains(r));
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(THUMB_EDGE, THUMB_EDGE),
                                egui::Sense::click(),
                            );
                            let tooltip = if tagged {
                                format!("{} (geotagged)", file_tooltip(path))
                            } else {
                                file_tooltip(path)
                            };
                            let response = response
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(tooltip);

                            paint_thumb_tile(ui, rect, thumbs.get(path), 1.0);
                            if let Some(stars) = stars {
                                icons::paint_rating_badge(ui, rect, stars);
                            }
                            if tagged {
                                icons::paint_gps_pin_badge(ui, rect, false);
                            }

                            let stroke = if is_active {
                                egui::Stroke::new(2.0, ui.visuals().selection.stroke.color)
                            } else if response.hovered() {
                                egui::Stroke::new(1.5, ui.visuals().widgets.hovered.fg_stroke.color)
                            } else {
                                egui::Stroke::new(
                                    1.0,
                                    ui.visuals().widgets.noninteractive.bg_stroke.color,
                                )
                            };
                            ui.painter()
                                .rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);

                            if is_active && active_changed {
                                response.scroll_to_me(Some(egui::Align::Center));
                            }
                            if response.clicked() {
                                clicked = Some(path.clone());
                            }
                        }
                    });
                });
        });

        clicked
    }

    /// Renders a read-only horizontal thumbnail strip for Library's Map view.
    /// Returns `(clicked_path, double_clicked_path)`.
    pub fn show_map_browser(
        &mut self,
        ui: &mut egui::Ui,
        files: &[PathBuf],
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
        selected: &HashSet<PathBuf>,
        primary: Option<&Path>,
        rating: impl Fn(&Path) -> Option<u8>,
    ) -> (Option<PathBuf>, Option<PathBuf>) {
        let mut clicked = None;
        let mut double_clicked = None;

        let primary_changed = self.last_active.as_deref() != primary;
        if primary_changed {
            self.last_active = primary.map(Path::to_path_buf);
        }

        if files.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new("No geotagged photos in the current map view.")
                        .weak()
                        .small(),
                );
            });
            return (None, None);
        }

        ui.scope(|ui| {
            ui.style_mut().always_scroll_the_only_direction = true;
            egui::ScrollArea::horizontal()
                .id_salt("library-map-filmstrip")
                .max_width(ui.available_width())
                .max_height(THUMB_EDGE + SCROLL_BAR_PADDING)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for path in files {
                            let is_primary = primary == Some(path.as_path());
                            let is_selected = selected.contains(path);
                            let stars = rating(path).filter(|r| (1..=5).contains(r));
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(THUMB_EDGE, THUMB_EDGE),
                                egui::Sense::click(),
                            );
                            let tooltip = format!(
                                "{}\nClick to select · Double-click to Develop",
                                file_tooltip(path)
                            );
                            let response = response
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(tooltip);

                            paint_thumb_tile(ui, rect, thumbs.get(path), 1.0);
                            if let Some(stars) = stars {
                                icons::paint_rating_badge(ui, rect, stars);
                            }

                            let stroke = if is_primary {
                                egui::Stroke::new(2.2, ui.visuals().selection.stroke.color)
                            } else if is_selected {
                                egui::Stroke::new(
                                    1.6,
                                    ui.visuals().selection.stroke.color.gamma_multiply(0.75),
                                )
                            } else if response.hovered() {
                                egui::Stroke::new(1.5, ui.visuals().widgets.hovered.fg_stroke.color)
                            } else {
                                egui::Stroke::new(
                                    1.0,
                                    ui.visuals().widgets.noninteractive.bg_stroke.color,
                                )
                            };
                            ui.painter()
                                .rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);

                            if is_primary && primary_changed {
                                response.scroll_to_me(Some(egui::Align::Center));
                            }
                            if response.double_clicked() {
                                double_clicked = Some(path.clone());
                            } else if response.clicked() {
                                clicked = Some(path.clone());
                            }
                        }
                    });
                });
        });

        (clicked, double_clicked)
    }

    /// Renders the GPS Space horizontal filmstrip with multi-select and
    /// drag-and-drop onto the map.
    #[allow(clippy::too_many_arguments)]
    pub fn show_gps(
        &mut self,
        ui: &mut egui::Ui,
        files: &[PathBuf],
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
        selected: &HashSet<PathBuf>,
        primary: Option<&Path>,
        pin_state: impl Fn(&Path) -> FilmstripPinState,
        tooltip_extra: impl Fn(&Path) -> Option<String>,
    ) -> Option<GpsFilmstripClick> {
        let mut clicked = None;
        let ctx = ui.ctx().clone();

        let primary_changed = self.last_active.as_deref() != primary;
        if primary_changed {
            self.last_active = primary.map(Path::to_path_buf);
        }

        if files.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new("No photos in the Working Set.")
                        .weak()
                        .small(),
                );
            });
            return None;
        }

        let active_drag: Option<GpsDragPayload> =
            egui::DragAndDrop::payload::<GpsDragPayload>(&ctx).map(|p| (*p).clone());

        ui.scope(|ui| {
            ui.style_mut().always_scroll_the_only_direction = true;
            egui::ScrollArea::horizontal()
                .id_salt("gps-filmstrip")
                .max_width(ui.available_width())
                .max_height(THUMB_EDGE + SCROLL_BAR_PADDING)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for (index, path) in files.iter().enumerate() {
                            let is_primary = primary == Some(path.as_path());
                            let is_selected = is_primary || selected.contains(path);
                            let pin = pin_state(path);
                            let is_being_dragged = active_drag
                                .as_ref()
                                .is_some_and(|payload| payload.paths.contains(path));

                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(THUMB_EDGE, THUMB_EDGE),
                                egui::Sense::click_and_drag(),
                            );
                            let mut tip = file_tooltip(path);
                            if let Some(extra) = tooltip_extra(path) {
                                tip.push('\n');
                                tip.push_str(&extra);
                            }
                            tip.push_str("\nDrag onto map to geotag (Ctrl/Shift-click for multi-select)");

                            let response = if active_drag.is_none() {
                                response
                                    .on_hover_cursor(egui::CursorIcon::Grab)
                                    .on_hover_text(tip)
                            } else {
                                response
                            };

                            let alpha = if is_being_dragged { 0.35 } else { 1.0 };
                            paint_thumb_tile(ui, rect, thumbs.get(path), alpha);

                            match pin {
                                FilmstripPinState::None => {}
                                FilmstripPinState::Tagged => {
                                    icons::paint_gps_pin_badge(ui, rect, false);
                                }
                                FilmstripPinState::GpxPreview => {
                                    icons::paint_gps_pin_badge(ui, rect, true);
                                }
                            }

                            let stroke = if is_primary {
                                egui::Stroke::new(2.5, ui.visuals().selection.stroke.color)
                            } else if is_selected {
                                egui::Stroke::new(
                                    2.0,
                                    ui.visuals().selection.stroke.color.gamma_multiply(0.85),
                                )
                            } else if response.hovered() && active_drag.is_none() {
                                egui::Stroke::new(1.5, ui.visuals().widgets.hovered.fg_stroke.color)
                            } else {
                                egui::Stroke::new(
                                    1.0,
                                    ui.visuals().widgets.noninteractive.bg_stroke.color,
                                )
                            };
                            ui.painter()
                                .rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);

                            if is_primary && primary_changed {
                                response.scroll_to_me(Some(egui::Align::Center));
                            }

                            if response.drag_started() {
                                let drag_paths = if is_selected && selected.len() > 1 {
                                    files
                                        .iter()
                                        .filter(|p| selected.contains(*p))
                                        .cloned()
                                        .collect()
                                } else {
                                    vec![path.clone()]
                                };
                                egui::DragAndDrop::set_payload(
                                    &ctx,
                                    GpsDragPayload { paths: drag_paths },
                                );
                            }

                            if response.clicked() {
                                let modifiers = ui.input(|i| i.modifiers);
                                clicked = Some(GpsFilmstripClick {
                                    path: path.clone(),
                                    index,
                                    toggle_multi: modifiers.command || modifiers.ctrl,
                                    range_select: modifiers.shift,
                                });
                            }
                        }
                    });
                });
        });

        // Paint a floating thumbnail preview near the pointer while dragging.
        if let Some(payload) = active_drag {
            if let Some(pointer_pos) = ctx.pointer_hover_pos() {
                egui::Area::new(egui::Id::new("gps-filmstrip-drag-preview"))
                    .interactable(false)
                    .order(egui::Order::Tooltip)
                    .fixed_pos(pointer_pos + egui::vec2(14.0, 14.0))
                    .show(&ctx, |ui| {
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(DRAG_PREVIEW_EDGE, DRAG_PREVIEW_EDGE),
                            egui::Sense::hover(),
                        );
                        if let Some(first) = payload.paths.first() {
                            paint_thumb_tile(ui, rect, thumbs.get(first), 0.92);
                        }
                        ui.painter().rect_stroke(
                            rect,
                            4.0,
                            egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                            egui::StrokeKind::Inside,
                        );
                        if payload.paths.len() > 1 {
                            let badge = format!("{} photos", payload.paths.len());
                            let pill_pos = rect.center_bottom() + egui::vec2(0.0, -10.0);
                            let font = egui::FontId::proportional(12.5);
                            let galley = ui.painter().layout_no_wrap(
                                badge,
                                font,
                                egui::Color32::WHITE,
                            );
                            let pill_rect = egui::Rect::from_center_size(
                                pill_pos,
                                galley.size() + egui::vec2(10.0, 4.0),
                            );
                            ui.painter().rect_filled(
                                pill_rect,
                                6.0,
                                ui.visuals().selection.bg_fill,
                            );
                            ui.painter().galley(
                                pill_rect.center() - galley.size() * 0.5,
                                galley,
                                egui::Color32::WHITE,
                            );
                        }
                    });
            }
        }

        clicked
    }
}

fn paint_thumb_tile(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    thumb: Option<&Option<egui::TextureHandle>>,
    alpha: f32,
) {
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, ui.visuals().widgets.inactive.bg_fill);
    let tint = egui::Color32::WHITE.gamma_multiply(alpha);

    if let Some(Some(texture)) = thumb {
        let size = texture.size_vec2();
        if size.x > 0.0 && size.y > 0.0 {
            let scale = (rect.width() / size.x).min(rect.height() / size.y);
            let image_rect = egui::Rect::from_center_size(
                rect.center(),
                egui::vec2(size.x * scale, size.y * scale),
            );
            painter.image(
                texture.id(),
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                tint,
            );
            return;
        }
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "…",
        egui::FontId::proportional(14.0),
        ui.visuals().weak_text_color(),
    );
}

fn file_tooltip(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}
