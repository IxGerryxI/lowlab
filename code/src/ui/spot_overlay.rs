//! Step 1 interactive Sensor Dust & Blemish Removal viewport overlay.
//!
//! Pure presentation & pointer interaction (AGENTS.md): projects pre-crop
//! `BlemishSpot` coordinates into the active viewport frame, renders brush
//! previews and spot/donor pins, and mutates only `Vec<BlemishSpot>`.

use eframe::egui;

use crate::core::sidecar::{
    BlemishMode, BlemishSpot, CropState, MAX_BLEMISH_SPOTS, MIN_CROP_SPAN, SPOT_RADIUS_MAX,
    SPOT_RADIUS_MIN,
};
use crate::pipeline;
use crate::ui::viewport::ViewportFrame;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpotDrag {
    Target(usize),
    Source(usize),
}

#[derive(Default)]
pub struct SpotOverlayState {
    drag: Option<SpotDrag>,
}

impl SpotOverlayState {
    pub fn reset(&mut self) {
        self.drag = None;
    }
}

pub struct SpotToolSettings {
    pub mode: BlemishMode,
    pub radius: f32,
    pub feather: f32,
    pub opacity: f32,
    pub show_pins: bool,
    pub selected_spot: Option<usize>,
}

#[derive(Default)]
pub struct SpotOverlayResult {
    /// Spots vector was mutated (place, drag, move donor, or delete).
    pub changed: bool,
    /// User pressed Escape to leave Spot Removal tool.
    pub exit_requested: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    frame: &ViewportFrame,
    pre_crop_size: [usize; 2],
    crop: &CropState,
    spots: &mut Vec<BlemishSpot>,
    settings: &mut SpotToolSettings,
    state: &mut SpotOverlayState,
) -> SpotOverlayResult {
    let mut result = SpotOverlayResult::default();
    let img_rect = frame.image_rect;
    if img_rect.width() <= 1.0 || img_rect.height() <= 1.0 {
        return result;
    }

    // Clamp selected index if spots changed externally (e.g., Undo / Reset).
    if settings.selected_spot.is_some_and(|idx| idx >= spots.len()) {
        settings.selected_spot = None;
    }

    let (space_down, shift_down, esc_pressed, delete_pressed, bracket_delta, scroll_y) =
        ui.input(|input| {
            let dec = input.key_pressed(egui::Key::OpenBracket);
            let inc = input.key_pressed(egui::Key::CloseBracket);
            let delta = match (dec, inc) {
                (true, false) => -1,
                (false, true) => 1,
                _ => 0,
            };
            (
                input.key_down(egui::Key::Space),
                input.modifiers.shift,
                input.key_pressed(egui::Key::Escape),
                input.key_pressed(egui::Key::Delete) || input.key_pressed(egui::Key::Backspace),
                delta,
                input.smooth_scroll_delta.y,
            )
        });

    if esc_pressed {
        state.reset();
        result.exit_requested = true;
    }

    // Brush size shortcuts: `[` / `]` or `Shift + Scroll`.
    if bracket_delta != 0 {
        let factor = if bracket_delta > 0 { 1.2 } else { 1.0 / 1.2 };
        settings.radius = (settings.radius * factor).clamp(SPOT_RADIUS_MIN, SPOT_RADIUS_MAX);
    } else if shift_down && scroll_y.abs() > f32::EPSILON {
        let factor = (scroll_y * 0.0025).exp();
        settings.radius = (settings.radius * factor).clamp(SPOT_RADIUS_MIN, SPOT_RADIUS_MAX);
    }

    // Delete selected spot via Delete / Backspace.
    if delete_pressed {
        if let Some(idx) = settings.selected_spot.take() {
            if idx < spots.len() {
                spots.remove(idx);
                state.reset();
                result.changed = true;
            }
        }
    }

    // Screen pixels per pre-crop normalized long-edge unit.
    let (wo, _ho) = pipeline::oriented_dimensions(
        pre_crop_size[0].max(1),
        pre_crop_size[1].max(1),
        crop.quarter_turns,
    );
    let pre_long_edge = pre_crop_size[0].max(pre_crop_size[1]).max(1) as f32;
    let crop_span_x = (crop.right - crop.left).max(MIN_CROP_SPAN);
    let screen_per_pre_px = img_rect.width() / (crop_span_x * wo as f32);
    let radius_to_screen = |norm_radius: f32| -> f32 {
        (norm_radius * pre_long_edge * screen_per_pre_px).max(4.0)
    };

    let response = ui.interact(
        frame.viewport_rect,
        ui.id().with("lowlab-spot-overlay"),
        egui::Sense::click_and_drag(),
    );

    let screen_to_pre = |pos: egui::Pos2| -> [f32; 2] {
        let post_norm = [
            (pos.x - img_rect.left()) / img_rect.width(),
            (pos.y - img_rect.top()) / img_rect.height(),
        ];
        pipeline::post_crop_to_pre_crop(post_norm, crop, pre_crop_size, true)
    };
    let pre_to_screen = |pre: [f32; 2]| -> egui::Pos2 {
        let post = pipeline::pre_crop_to_post_crop(pre, crop, pre_crop_size, true);
        egui::pos2(
            img_rect.left() + post[0] * img_rect.width(),
            img_rect.top() + post[1] * img_rect.height(),
        )
    };

    if !space_down {
        if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                if let Some(hit) = hit_test_spots(
                    pos,
                    spots,
                    settings.selected_spot,
                    &pre_to_screen,
                    &radius_to_screen,
                ) {
                    match hit {
                        SpotDrag::Target(idx) | SpotDrag::Source(idx) => {
                            settings.selected_spot = Some(idx);
                            state.drag = Some(hit);
                        }
                    }
                }
            }
        } else if response.dragged_by(egui::PointerButton::Primary) {
            if let (Some(drag), Some(pos)) = (state.drag, response.interact_pointer_pos()) {
                let pre = screen_to_pre(pos);
                let nx = pre[0].clamp(0.0, 1.0);
                let ny = pre[1].clamp(0.0, 1.0);
                match drag {
                    SpotDrag::Target(idx) if idx < spots.len() => {
                        if (spots[idx].x - nx).abs() > 1e-5 || (spots[idx].y - ny).abs() > 1e-5 {
                            spots[idx].x = nx;
                            spots[idx].y = ny;
                            result.changed = true;
                        }
                    }
                    SpotDrag::Source(idx) if idx < spots.len() => {
                        spots[idx].source_x = Some(nx);
                        spots[idx].source_y = Some(ny);
                        result.changed = true;
                    }
                    _ => {}
                }
            }
        } else if response.drag_stopped() {
            state.drag = None;
        } else if response.clicked_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                if let Some(hit) = hit_test_spots(
                    pos,
                    spots,
                    settings.selected_spot,
                    &pre_to_screen,
                    &radius_to_screen,
                ) {
                    match hit {
                        SpotDrag::Target(idx) | SpotDrag::Source(idx) => {
                            settings.selected_spot = Some(idx);
                        }
                    }
                } else if img_rect.contains(pos) && spots.len() < MAX_BLEMISH_SPOTS {
                    let pre = screen_to_pre(pos);
                    if (0.0..=1.0).contains(&pre[0]) && (0.0..=1.0).contains(&pre[1]) {
                        spots.push(BlemishSpot {
                            x: pre[0],
                            y: pre[1],
                            radius: settings.radius,
                            feather: settings.feather,
                            opacity: settings.opacity,
                            mode: settings.mode,
                            source_x: None,
                            source_y: None,
                        });
                        settings.selected_spot = Some(spots.len() - 1);
                        result.changed = true;
                    }
                }
            }
        }
    } else if response.drag_stopped() {
        state.drag = None;
    }

    // Cursor feedback.
    let hover_pos = response.hover_pos();
    if space_down {
        response.on_hover_cursor(egui::CursorIcon::Grab);
    } else if state.drag.is_some() {
        response.on_hover_cursor(egui::CursorIcon::Move);
    } else if hover_pos.is_some_and(|p| img_rect.contains(p)) {
        response.on_hover_cursor(egui::CursorIcon::Crosshair);
    }

    // Paint existing spot pins, selected donor pin, and live brush cursor.
    let painter = ui.painter_at(frame.viewport_rect);

    if settings.show_pins {
        for (idx, spot) in spots.iter().enumerate() {
            let center = pre_to_screen([spot.x, spot.y]);
            let r = radius_to_screen(spot.radius);
            let is_selected = settings.selected_spot == Some(idx);

            let stroke_color = if is_selected {
                egui::Color32::from_rgb(0xF5, 0xC8, 0x5B)
            } else {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 210)
            };
            painter.circle_stroke(
                center,
                r,
                egui::Stroke::new(2.5, egui::Color32::from_black_alpha(150)),
            );
            painter.circle_stroke(center, r, egui::Stroke::new(1.3, stroke_color));

            if is_selected {
                // Draw draggable donor pin (explicit source, or offset handle to drag).
                let donor_center = match (spot.source_x, spot.source_y) {
                    (Some(sx), Some(sy)) => pre_to_screen([sx, sy]),
                    _ => center + egui::vec2((r * 2.4).max(24.0), 0.0),
                };
                let donor_color = if spot.source_x.is_some() {
                    egui::Color32::from_rgb(0x6D, 0xB3, 0xF2)
                } else {
                    egui::Color32::from_rgba_unmultiplied(0x6D, 0xB3, 0xF2, 165)
                };
                painter.line_segment(
                    [center, donor_center],
                    egui::Stroke::new(1.25, donor_color),
                );
                painter.circle_stroke(
                    donor_center,
                    r,
                    egui::Stroke::new(2.2, egui::Color32::from_black_alpha(140)),
                );
                painter.circle_stroke(donor_center, r, egui::Stroke::new(1.25, donor_color));
                painter.circle_filled(donor_center, 3.0, donor_color);
            }
        }
    }

    // Live brush circle at pointer when hovering empty image space.
    if !space_down && state.drag.is_none() {
        if let Some(hover) = hover_pos {
            if img_rect.contains(hover) {
                let r = radius_to_screen(settings.radius);
                painter.circle_stroke(
                    hover,
                    r,
                    egui::Stroke::new(2.0, egui::Color32::from_black_alpha(130)),
                );
                painter.circle_stroke(
                    hover,
                    r,
                    egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 220)),
                );
            }
        }
    }

    // Bottom-center hint pill.
    let hint = "Click dust to heal · Drag selected pin or blue donor ring · [ / ] or Shift+Scroll size · Del remove · Space+drag pan";
    let pill_pos = egui::pos2(
        frame.viewport_rect.center().x,
        frame.viewport_rect.bottom() - 18.0,
    );
    let galley = painter.layout_no_wrap(
        hint.to_string(),
        egui::FontId::proportional(11.5),
        egui::Color32::from_rgb(0xEA, 0xEC, 0xF0),
    );
    let pill_rect = egui::Rect::from_center_size(pill_pos, galley.size() + egui::vec2(16.0, 8.0));
    painter.rect_filled(pill_rect, 4.0, egui::Color32::from_black_alpha(180));
    painter.galley(
        pill_rect.center() - galley.size() * 0.5,
        galley,
        egui::Color32::WHITE,
    );

    result
}

fn hit_test_spots(
    pos: egui::Pos2,
    spots: &[BlemishSpot],
    selected: Option<usize>,
    pre_to_screen: &impl Fn([f32; 2]) -> egui::Pos2,
    radius_to_screen: &impl Fn(f32) -> f32,
) -> Option<SpotDrag> {
    // Prioritize selected spot's donor handle first so dragging it always works.
    if let Some(idx) = selected {
        if let Some(spot) = spots.get(idx) {
            let center = pre_to_screen([spot.x, spot.y]);
            let r = radius_to_screen(spot.radius);
            let donor = match (spot.source_x, spot.source_y) {
                (Some(sx), Some(sy)) => pre_to_screen([sx, sy]),
                _ => center + egui::vec2((r * 2.4).max(24.0), 0.0),
            };
            if pos.distance(donor) <= r.max(10.0) {
                return Some(SpotDrag::Source(idx));
            }
        }
    }

    for (idx, spot) in spots.iter().enumerate().rev() {
        let center = pre_to_screen([spot.x, spot.y]);
        let hit_r = radius_to_screen(spot.radius).max(9.0);
        if pos.distance(center) <= hit_r {
            return Some(SpotDrag::Target(idx));
        }
    }

    None
}
