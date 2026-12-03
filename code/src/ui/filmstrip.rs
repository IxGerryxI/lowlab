//! Horizontal scrollable folder filmstrip for the bottom of the Develop view.
//!
//! Pure presentation (AGENTS.md): reuses thumbnail textures owned by
//! `LibraryState` (no duplicate decoding or GPU textures) and returns the
//! clicked image path so `ui::app` can open it in Develop mode.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::loader;

const THUMB_EDGE: f32 = 64.0;
const SCROLL_BAR_PADDING: f32 = 14.0;
/// Total vertical height reserved for the filmstrip strip (thumbs + scrollbar).
pub const FILMSTRIP_HEIGHT: f32 = THUMB_EDGE + SCROLL_BAR_PADDING + 6.0;

#[derive(Default)]
pub struct FilmstripState {
    last_active: Option<PathBuf>,
}

impl FilmstripState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Renders all image files in `files` as a horizontal scrollable strip.
    /// Returns `Some(path)` when the user clicks a thumbnail.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        files: &[PathBuf],
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
        active_path: Option<&Path>,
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
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(THUMB_EDGE, THUMB_EDGE),
                                egui::Sense::click(),
                            );
                            let response = response
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(file_tooltip(path));

                            let painter = ui.painter();
                            painter.rect_filled(rect, 3.0, ui.visuals().widgets.inactive.bg_fill);

                            if let Some(Some(texture)) = thumbs.get(path) {
                                let size = texture.size_vec2();
                                if size.x > 0.0 && size.y > 0.0 {
                                    let scale = (THUMB_EDGE / size.x).min(THUMB_EDGE / size.y);
                                    let image_rect = egui::Rect::from_center_size(
                                        rect.center(),
                                        egui::vec2(size.x * scale, size.y * scale),
                                    );
                                    painter.image(
                                        texture.id(),
                                        image_rect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        egui::Color32::WHITE,
                                    );
                                }
                            } else {
                                painter.text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "…",
                                    egui::FontId::proportional(14.0),
                                    ui.visuals().weak_text_color(),
                                );
                            }

                            let stroke = if is_active {
                                egui::Stroke::new(2.0, ui.visuals().selection.stroke.color)
                            } else if response.hovered() {
                                egui::Stroke::new(1.5, ui.visuals().widgets.hovered.fg_stroke.color)
                            } else {
                                egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color)
                            };
                            painter.rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);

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
}

fn file_tooltip(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}
