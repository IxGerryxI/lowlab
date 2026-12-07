//! Step 1 interactive Crop & Straighten viewport overlay.
//!
//! Pure presentation & pointer interaction (AGENTS.md): manipulates only
//! `CropState` normalized coordinates on top of the `CropPreview` texture at
//! 60+ FPS; never touches image buffers.

use eframe::egui;

use crate::core::sidecar::{CropState, MIN_CROP_SPAN, STRAIGHTEN_MAX, STRAIGHTEN_MIN};
use crate::pipeline;
use crate::ui::viewport::ViewportFrame;

const HANDLE_HIT_RADIUS: f32 = 12.0;
const CORNER_ARM_LEN: f32 = 16.0;
const EDGE_BAR_HALF_LEN: f32 = 12.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragKind {
    Move,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Left,
    Right,
    Top,
    Bottom,
    Horizon,
}

#[derive(Default)]
pub struct CropOverlayState {
    drag: Option<DragKind>,
    drag_start_pointer: egui::Pos2,
    drag_start_crop: [f32; 4],
    horizon_start: Option<egui::Pos2>,
    horizon_end: Option<egui::Pos2>,
}

impl CropOverlayState {
    pub fn reset(&mut self) {
        self.drag = None;
        self.horizon_start = None;
        self.horizon_end = None;
    }
}

#[derive(Default)]
pub struct CropOverlayResult {
    /// Crop rectangle changed (sidecar auto-save only; 60 FPS overlay update).
    pub crop_changed: bool,
    /// Straighten angle changed via Draw Horizon (triggers `CropPreview` render).
    pub angle_changed: bool,
    /// User pressed Enter / Escape to commit & exit Crop mode.
    pub commit_requested: bool,
}

/// Renders and handles pointer interaction for the interactive Crop &
/// Straighten overlay on top of `frame` (which displays the uncropped rotated
/// `CropPreview` image).
pub fn show(
    ui: &mut egui::Ui,
    frame: &ViewportFrame,
    crop: &mut CropState,
    state: &mut CropOverlayState,
    horizon_drawing: &mut bool,
    dense_grid: bool,
) -> CropOverlayResult {
    let mut result = CropOverlayResult::default();
    let img_rect = frame.image_rect;
    if img_rect.width() <= 1.0 || img_rect.height() <= 1.0 {
        return result;
    }
    let image_aspect = (frame.image_size[0].max(1) as f32) / (frame.image_size[1].max(1) as f32);

    // Keyboard shortcuts: Enter commits crop, Escape cancels horizon or commits.
    let (enter_pressed, esc_pressed, space_down) = ui.input(|input| {
        (
            input.key_pressed(egui::Key::Enter),
            input.key_pressed(egui::Key::Escape),
            input.key_down(egui::Key::Space),
        )
    });
    if enter_pressed {
        state.reset();
        *horizon_drawing = false;
        result.commit_requested = true;
    } else if esc_pressed {
        if *horizon_drawing {
            *horizon_drawing = false;
            state.reset();
        } else {
            state.reset();
            result.commit_requested = true;
        }
    }

    let crop_rect = crop_screen_rect(img_rect, crop);

    // Interactive layer covering the viewport rect.
    let response = ui.interact(
        frame.viewport_rect,
        ui.id().with("lowlab-crop-overlay"),
        egui::Sense::click_and_drag(),
    );

    if !space_down {
        if *horizon_drawing {
            if response.drag_started_by(egui::PointerButton::Primary) {
                if let Some(pos) = response.interact_pointer_pos() {
                    state.drag = Some(DragKind::Horizon);
                    state.horizon_start = Some(pos);
                    state.horizon_end = Some(pos);
                }
            } else if state.drag == Some(DragKind::Horizon) && response.dragged() {
                if let Some(pos) = response.interact_pointer_pos() {
                    state.horizon_end = Some(pos);
                }
            } else if state.drag == Some(DragKind::Horizon) && response.drag_stopped() {
                if let (Some(p0), Some(p1)) = (state.horizon_start, state.horizon_end) {
                    let delta = p1 - p0;
                    if delta.length() >= 8.0 {
                        let angle = horizon_correction_degrees(delta.x, delta.y);
                        let next = (crop.angle_deg + angle).clamp(STRAIGHTEN_MIN, STRAIGHTEN_MAX);
                        let snapped = (next * 10.0).round() / 10.0;
                        crop.angle_deg = if snapped == 0.0 { 0.0 } else { snapped };
                        pipeline::clamp_crop_to_rotated_bounds(crop, image_aspect);
                        result.crop_changed = true;
                        result.angle_changed = true;
                    }
                }
                *horizon_drawing = false;
                state.reset();
            }
        } else {
            if response.drag_started_by(egui::PointerButton::Primary) {
                if let Some(pos) = response.interact_pointer_pos() {
                    if let Some(kind) = hit_test_crop(pos, crop_rect) {
                        state.drag = Some(kind);
                        state.drag_start_pointer = pos;
                        state.drag_start_crop = [crop.left, crop.top, crop.right, crop.bottom];
                    }
                }
            } else if response.dragged_by(egui::PointerButton::Primary) {
                if let (Some(kind), Some(pos)) = (state.drag, response.interact_pointer_pos()) {
                    let dx = (pos.x - state.drag_start_pointer.x) / img_rect.width();
                    let dy = (pos.y - state.drag_start_pointer.y) / img_rect.height();
                    let before = [crop.left, crop.top, crop.right, crop.bottom];
                    apply_crop_drag(crop, kind, state.drag_start_crop, dx, dy, image_aspect);
                    if [crop.left, crop.top, crop.right, crop.bottom] != before {
                        result.crop_changed = true;
                    }
                }
            } else if response.drag_stopped() {
                state.drag = None;
            }
        }
    } else if response.drag_stopped() {
        state.drag = None;
    }

    // Cursor feedback.
    if space_down {
        response.on_hover_cursor(egui::CursorIcon::Grab);
    } else if *horizon_drawing {
        response.on_hover_cursor(egui::CursorIcon::Crosshair);
    } else if let Some(hover) = response.hover_pos() {
        let cursor = match state.drag.or_else(|| hit_test_crop(hover, crop_rect)) {
            Some(DragKind::TopLeft | DragKind::BottomRight) => egui::CursorIcon::ResizeNwSe,
            Some(DragKind::TopRight | DragKind::BottomLeft) => egui::CursorIcon::ResizeNeSw,
            Some(DragKind::Left | DragKind::Right) => egui::CursorIcon::ResizeHorizontal,
            Some(DragKind::Top | DragKind::Bottom) => egui::CursorIcon::ResizeVertical,
            Some(DragKind::Move) => egui::CursorIcon::Move,
            _ => egui::CursorIcon::Default,
        };
        response.on_hover_cursor(cursor);
    }

    // Paint dark outside scrim, grid, crop frame, and handles (clipped to viewport).
    let painter = ui.painter_at(frame.viewport_rect);
    let active_crop_rect = crop_screen_rect(img_rect, crop);
    paint_crop_scrim(&painter, img_rect, active_crop_rect);
    paint_crop_grid(
        &painter,
        active_crop_rect,
        dense_grid || *horizon_drawing || state.drag.is_some(),
    );
    paint_crop_frame_and_handles(&painter, active_crop_rect);

    if let (Some(p0), Some(p1)) = (state.horizon_start, state.horizon_end) {
        let stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(0xF5, 0xC8, 0x5B));
        painter.line_segment([p0, p1], stroke);
        painter.circle_filled(p0, 4.0, egui::Color32::from_rgb(0xF5, 0xC8, 0x5B));
        painter.circle_filled(p1, 4.0, egui::Color32::from_rgb(0xF5, 0xC8, 0x5B));
    }

    // Compact bottom-center hint pill.
    let hint = if *horizon_drawing {
        "Drag along a horizon or vertical edge to straighten · Esc to cancel"
    } else {
        "Drag handles to crop · Space+drag to pan · Enter to apply"
    };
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

/// Computes the clockwise straighten angle correction (in `[-45°, 45°]`) needed
/// to make a drawn line `(dx, dy)` level with the nearest horizontal or
/// vertical axis.
pub fn horizon_correction_degrees(dx: f32, dy: f32) -> f32 {
    let raw_deg = dy.atan2(dx).to_degrees();
    // Wrap deviation from nearest 90° multiple into (-45, 45].
    let mut rem = raw_deg % 90.0;
    if rem > 45.0 {
        rem -= 90.0;
    } else if rem < -45.0 {
        rem += 90.0;
    }
    -rem
}

fn crop_screen_rect(img_rect: egui::Rect, crop: &CropState) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(
            img_rect.left() + crop.left * img_rect.width(),
            img_rect.top() + crop.top * img_rect.height(),
        ),
        egui::pos2(
            img_rect.left() + crop.right * img_rect.width(),
            img_rect.top() + crop.bottom * img_rect.height(),
        ),
    )
}

fn hit_test_crop(pos: egui::Pos2, rect: egui::Rect) -> Option<DragKind> {
    let r = HANDLE_HIT_RADIUS;
    if pos.distance(rect.left_top()) <= r {
        return Some(DragKind::TopLeft);
    }
    if pos.distance(rect.right_top()) <= r {
        return Some(DragKind::TopRight);
    }
    if pos.distance(rect.left_bottom()) <= r {
        return Some(DragKind::BottomLeft);
    }
    if pos.distance(rect.right_bottom()) <= r {
        return Some(DragKind::BottomRight);
    }
    if (pos.x - rect.left()).abs() <= r && pos.y >= rect.top() && pos.y <= rect.bottom() {
        return Some(DragKind::Left);
    }
    if (pos.x - rect.right()).abs() <= r && pos.y >= rect.top() && pos.y <= rect.bottom() {
        return Some(DragKind::Right);
    }
    if (pos.y - rect.top()).abs() <= r && pos.x >= rect.left() && pos.x <= rect.right() {
        return Some(DragKind::Top);
    }
    if (pos.y - rect.bottom()).abs() <= r && pos.x >= rect.left() && pos.x <= rect.right() {
        return Some(DragKind::Bottom);
    }
    if rect.contains(pos) {
        return Some(DragKind::Move);
    }
    None
}

fn apply_crop_drag(
    crop: &mut CropState,
    kind: DragKind,
    start: [f32; 4],
    dx: f32,
    dy: f32,
    image_aspect: f32,
) {
    let [sl, st, sr, sb] = start;
    let target_aspect = crop.target_aspect_ratio(image_aspect);

    if kind == DragKind::Move {
        let w = sr - sl;
        let h = sb - st;
        let nl = (sl + dx).clamp(0.0, 1.0 - w);
        let nt = (st + dy).clamp(0.0, 1.0 - h);
        let mut candidate = crop.clone();
        candidate.left = nl;
        candidate.top = nt;
        candidate.right = nl + w;
        candidate.bottom = nt + h;
        // Keep moved box inside rotated bounds when straightened.
        if crop.angle_deg.abs() <= 1e-4 || corners_inside(&candidate, image_aspect) {
            crop.left = candidate.left;
            crop.top = candidate.top;
            crop.right = candidate.right;
            crop.bottom = candidate.bottom;
        }
        return;
    }

    let mut l = sl;
    let mut t = st;
    let mut r = sr;
    let mut b = sb;

    match kind {
        DragKind::Left => l = (sl + dx).clamp(0.0, sr - MIN_CROP_SPAN),
        DragKind::Right => r = (sr + dx).clamp(sl + MIN_CROP_SPAN, 1.0),
        DragKind::Top => t = (st + dy).clamp(0.0, sb - MIN_CROP_SPAN),
        DragKind::Bottom => b = (sb + dy).clamp(st + MIN_CROP_SPAN, 1.0),
        DragKind::TopLeft => {
            l = (sl + dx).clamp(0.0, sr - MIN_CROP_SPAN);
            t = (st + dy).clamp(0.0, sb - MIN_CROP_SPAN);
        }
        DragKind::TopRight => {
            r = (sr + dx).clamp(sl + MIN_CROP_SPAN, 1.0);
            t = (st + dy).clamp(0.0, sb - MIN_CROP_SPAN);
        }
        DragKind::BottomLeft => {
            l = (sl + dx).clamp(0.0, sr - MIN_CROP_SPAN);
            b = (sb + dy).clamp(st + MIN_CROP_SPAN, 1.0);
        }
        DragKind::BottomRight => {
            r = (sr + dx).clamp(sl + MIN_CROP_SPAN, 1.0);
            b = (sb + dy).clamp(st + MIN_CROP_SPAN, 1.0);
        }
        DragKind::Move | DragKind::Horizon => {}
    }

    // Enforce locked aspect ratio (`(w * image_aspect) / h == target_aspect`).
    if let Some(aspect) = target_aspect {
        let norm_ratio = aspect / image_aspect.max(1e-3);
        match kind {
            DragKind::Left | DragKind::Right => {
                let new_w = r - l;
                let new_h = (new_w / norm_ratio).clamp(MIN_CROP_SPAN, 1.0);
                let cy = 0.5 * (st + sb);
                t = (cy - new_h * 0.5).clamp(0.0, 1.0 - new_h);
                b = t + new_h;
                let clamped_w = (b - t) * norm_ratio;
                if kind == DragKind::Left {
                    l = (r - clamped_w).clamp(0.0, r - MIN_CROP_SPAN);
                } else {
                    r = (l + clamped_w).clamp(l + MIN_CROP_SPAN, 1.0);
                }
            }
            DragKind::Top | DragKind::Bottom => {
                let new_h = b - t;
                let new_w = (new_h * norm_ratio).clamp(MIN_CROP_SPAN, 1.0);
                let cx = 0.5 * (sl + sr);
                l = (cx - new_w * 0.5).clamp(0.0, 1.0 - new_w);
                r = l + new_w;
                let clamped_h = (r - l) / norm_ratio;
                if kind == DragKind::Top {
                    t = (b - clamped_h).clamp(0.0, b - MIN_CROP_SPAN);
                } else {
                    b = (t + clamped_h).clamp(t + MIN_CROP_SPAN, 1.0);
                }
            }
            DragKind::TopLeft
            | DragKind::TopRight
            | DragKind::BottomLeft
            | DragKind::BottomRight => {
                let anchor_x = if matches!(kind, DragKind::TopLeft | DragKind::BottomLeft) {
                    sr
                } else {
                    sl
                };
                let anchor_y = if matches!(kind, DragKind::TopLeft | DragKind::TopRight) {
                    sb
                } else {
                    st
                };
                let max_w = if matches!(kind, DragKind::TopLeft | DragKind::BottomLeft) {
                    anchor_x
                } else {
                    1.0 - anchor_x
                };
                let max_h = if matches!(kind, DragKind::TopLeft | DragKind::TopRight) {
                    anchor_y
                } else {
                    1.0 - anchor_y
                };
                let cand_w = (r - l).max(MIN_CROP_SPAN);
                let cand_h = (b - t).max(MIN_CROP_SPAN);
                // Fit locked aspect inside the dragged corner delta.
                let mut fit_w = cand_w.min(cand_h * norm_ratio);
                let mut fit_h = fit_w / norm_ratio;
                if fit_w > max_w {
                    fit_w = max_w;
                    fit_h = fit_w / norm_ratio;
                }
                if fit_h > max_h {
                    fit_h = max_h;
                    fit_w = fit_h * norm_ratio;
                }
                if fit_w >= MIN_CROP_SPAN && fit_h >= MIN_CROP_SPAN {
                    if matches!(kind, DragKind::TopLeft | DragKind::BottomLeft) {
                        l = anchor_x - fit_w;
                        r = anchor_x;
                    } else {
                        l = anchor_x;
                        r = anchor_x + fit_w;
                    }
                    if matches!(kind, DragKind::TopLeft | DragKind::TopRight) {
                        t = anchor_y - fit_h;
                        b = anchor_y;
                    } else {
                        t = anchor_y;
                        b = anchor_y + fit_h;
                    }
                }
            }
            DragKind::Move | DragKind::Horizon => {}
        }
    }

    crop.left = l;
    crop.top = t;
    crop.right = r;
    crop.bottom = b;
    pipeline::clamp_crop_to_rotated_bounds(crop, image_aspect);
}

fn corners_inside(crop: &CropState, aspect: f32) -> bool {
    [
        (crop.left, crop.top),
        (crop.right, crop.top),
        (crop.left, crop.bottom),
        (crop.right, crop.bottom),
    ]
    .iter()
    .all(|&(x, y)| pipeline::point_inside_rotated_image(x, y, aspect, crop.angle_deg))
}

fn paint_crop_scrim(painter: &egui::Painter, img_rect: egui::Rect, crop_rect: egui::Rect) {
    let scrim = egui::Color32::from_black_alpha(155);
    // Top strip
    if crop_rect.top() > img_rect.top() {
        painter.rect_filled(
            egui::Rect::from_min_max(img_rect.left_top(), egui::pos2(img_rect.right(), crop_rect.top())),
            0.0,
            scrim,
        );
    }
    // Bottom strip
    if crop_rect.bottom() < img_rect.bottom() {
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(img_rect.left(), crop_rect.bottom()),
                img_rect.right_bottom(),
            ),
            0.0,
            scrim,
        );
    }
    // Left strip
    if crop_rect.left() > img_rect.left() {
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(img_rect.left(), crop_rect.top()),
                egui::pos2(crop_rect.left(), crop_rect.bottom()),
            ),
            0.0,
            scrim,
        );
    }
    // Right strip
    if crop_rect.right() < img_rect.right() {
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(crop_rect.right(), crop_rect.top()),
                egui::pos2(img_rect.right(), crop_rect.bottom()),
            ),
            0.0,
            scrim,
        );
    }
}

fn paint_crop_grid(painter: &egui::Painter, rect: egui::Rect, dense: bool) {
    let divisions = if dense { 6 } else { 3 };
    let alpha = if dense { 95 } else { 85 };
    let stroke = egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, alpha));
    for i in 1..divisions {
        let t = i as f32 / divisions as f32;
        let x = rect.left() + t * rect.width();
        let y = rect.top() + t * rect.height();
        painter.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], stroke);
        painter.line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], stroke);
    }
}

fn paint_crop_frame_and_handles(painter: &egui::Painter, rect: egui::Rect) {
    // Subtle dark outer halo + crisp white border.
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(2.5, egui::Color32::from_black_alpha(150)),
        egui::StrokeKind::Middle,
    );
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(1.25, egui::Color32::WHITE),
        egui::StrokeKind::Middle,
    );

    let arm = CORNER_ARM_LEN
        .min(rect.width() * 0.25)
        .min(rect.height() * 0.25);
    let corner_stroke = egui::Stroke::new(3.0, egui::Color32::WHITE);

    // 4 L-shaped corner brackets.
    let corners = [
        (rect.left_top(), egui::vec2(arm, 0.0), egui::vec2(0.0, arm)),
        (rect.right_top(), egui::vec2(-arm, 0.0), egui::vec2(0.0, arm)),
        (rect.left_bottom(), egui::vec2(arm, 0.0), egui::vec2(0.0, -arm)),
        (rect.right_bottom(), egui::vec2(-arm, 0.0), egui::vec2(0.0, -arm)),
    ];
    for (c, dx, dy) in corners {
        painter.line_segment([c, c + dx], corner_stroke);
        painter.line_segment([c, c + dy], corner_stroke);
    }

    // 4 edge midpoint bars.
    let bar = EDGE_BAR_HALF_LEN
        .min(rect.width() * 0.18)
        .min(rect.height() * 0.18);
    let mid_x = rect.center().x;
    let mid_y = rect.center().y;
    painter.line_segment(
        [egui::pos2(mid_x - bar, rect.top()), egui::pos2(mid_x + bar, rect.top())],
        corner_stroke,
    );
    painter.line_segment(
        [egui::pos2(mid_x - bar, rect.bottom()), egui::pos2(mid_x + bar, rect.bottom())],
        corner_stroke,
    );
    painter.line_segment(
        [egui::pos2(rect.left(), mid_y - bar), egui::pos2(rect.left(), mid_y + bar)],
        corner_stroke,
    );
    painter.line_segment(
        [egui::pos2(rect.right(), mid_y - bar), egui::pos2(rect.right(), mid_y + bar)],
        corner_stroke,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizon_correction_levels_tilted_horizontal_and_vertical_lines() {
        // Line tilted +5° down to the right -> rotate -5° CCW to level it.
        let rad = 5.0f32.to_radians();
        let corr = horizon_correction_degrees(rad.cos(), rad.sin());
        assert!((corr - (-5.0)).abs() < 1e-3);

        // Nearly vertical line tilted 3° clockwise from vertical (93°).
        let vrad = 93.0f32.to_radians();
        let vcorr = horizon_correction_degrees(vrad.cos(), vrad.sin());
        assert!((vcorr - (-3.0)).abs() < 1e-3);
    }
}
