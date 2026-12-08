//! Step 4 interactive Local Adjustments / Masks viewport overlay.
//!
//! Pure presentation & pointer interaction (AGENTS.md):
//! - Paints the worker-evaluated translucent red mask overlay texture (never
//!   computing mask weights on the UI thread).
//! - Renders and drags Linear Gradient, Radial Gradient, and Brush handles in
//!   post-crop normalized `[0.0, 1.0]` coordinates, mutating only `MasksState`.

use std::f32::consts::TAU;

use eframe::egui;
use uuid::Uuid;

use crate::core::sidecar::{
    BrushMask, BrushStroke, LinearGradientMask, MaskShape, MasksState, RadialGradientMask,
    MASK_BRUSH_RADIUS_MAX, MASK_BRUSH_RADIUS_MIN, MASK_COORD_MAX, MASK_COORD_MIN,
    MASK_RADIAL_RADIUS_MAX, MASK_RADIAL_RADIUS_MIN, MAX_BRUSH_POINTS_PER_STROKE,
    MAX_BRUSH_STROKES,
};
use crate::ui::viewport::ViewportFrame;

const HANDLE_RADIUS: f32 = 5.5;
const HANDLE_HIT_RADIUS: f32 = 12.0;
const ROTATE_KNOB_OFFSET: f32 = 24.0;
const ELLIPSE_SEGMENTS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinearHandle {
    Start,
    Mid,
    End,
    DrawNew,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RadialHandle {
    Center,
    AxisXPos,
    AxisXNeg,
    AxisYPos,
    AxisYNeg,
    Rotate,
}

#[derive(Clone, Debug)]
enum MaskDrag {
    Linear {
        handle: LinearHandle,
        last_norm: [f32; 2],
    },
    Radial {
        handle: RadialHandle,
        last_norm: [f32; 2],
    },
    Brush {
        stroke_index: usize,
        last_pt: [f32; 2],
    },
}

/// Ephemeral pointer drag state for the Step 4 viewport overlay.
#[derive(Default)]
pub struct MaskOverlayState {
    drag: Option<MaskDrag>,
}

impl MaskOverlayState {
    pub fn reset(&mut self) {
        self.drag = None;
    }

    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Subset of `MasksUiState` needed by the viewport overlay.
pub struct MaskOverlaySettings {
    pub selected_mask_id: Option<Uuid>,
    pub selected_component_id: Option<Uuid>,
    pub show_overlay: bool,
    pub auto_show_overlay: bool,
    pub sidebar_editing_active: bool,
    pub brush_erase: bool,
    pub brush_radius: f32,
    pub brush_feather: f32,
    pub brush_flow: f32,
}

#[derive(Default)]
pub struct MaskOverlayResult {
    /// Mask parameters or strokes changed (triggers render + debounced save).
    pub changed: bool,
    /// User toggled the red overlay shortcut (`O`).
    pub overlay_toggled: bool,
    /// True while actively dragging a handle or painting a stroke.
    pub interacting: bool,
}

/// True when the selected component captures primary pointer clicks/drags on
/// the viewport (Linear, Radial, Brush). Luminance Range and empty selections
/// yield primary drag back to normal viewport pan/zoom.
pub fn component_uses_viewport_pointer(
    masks: &MasksState,
    selected_mask_id: Option<Uuid>,
    selected_component_id: Option<Uuid>,
) -> bool {
    let Some(mask_id) = selected_mask_id else {
        return false;
    };
    let Some(mask) = masks.items.iter().find(|m| m.id == mask_id) else {
        return false;
    };
    let comp = selected_component_id
        .and_then(|cid| mask.components.iter().find(|c| c.id == cid))
        .or_else(|| mask.components.first());
    matches!(
        comp.map(|c| &c.shape),
        Some(MaskShape::LinearGradient(_) | MaskShape::RadialGradient(_) | MaskShape::Brush(_))
    )
}

/// True when the active Step 4 component is a Brush (so `Shift+Scroll` resizes
/// the brush instead of zooming the viewport).
pub fn is_brush_active(
    masks: &MasksState,
    selected_mask_id: Option<Uuid>,
    selected_component_id: Option<Uuid>,
) -> bool {
    let Some(mask_id) = selected_mask_id else {
        return false;
    };
    let Some(mask) = masks.items.iter().find(|m| m.id == mask_id) else {
        return false;
    };
    let comp = selected_component_id
        .and_then(|cid| mask.components.iter().find(|c| c.id == cid))
        .or_else(|| mask.components.first());
    matches!(comp.map(|c| &c.shape), Some(MaskShape::Brush(_)))
}

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    frame: &ViewportFrame,
    masks: &mut MasksState,
    settings: &mut MaskOverlaySettings,
    state: &mut MaskOverlayState,
    overlay_texture: Option<(Uuid, egui::TextureId)>,
) -> MaskOverlayResult {
    let mut result = MaskOverlayResult::default();
    let img_rect = frame.image_rect;
    if img_rect.width() <= 1.0 || img_rect.height() <= 1.0 {
        return result;
    }

    let wants_kb = ui.ctx().egui_wants_keyboard_input();
    let (space_down, shift_down, ctrl_z, o_pressed, bracket_delta, scroll_y) = ui.input(|input| {
        let dec = !wants_kb && input.key_pressed(egui::Key::OpenBracket);
        let inc = !wants_kb && input.key_pressed(egui::Key::CloseBracket);
        let delta = match (dec, inc) {
            (true, false) => -1,
            (false, true) => 1,
            _ => 0,
        };
        (
            input.key_down(egui::Key::Space),
            input.modifiers.shift,
            !wants_kb && input.modifiers.command && input.key_pressed(egui::Key::Z),
            !wants_kb && !input.modifiers.command && input.key_pressed(egui::Key::O),
            delta,
            input.smooth_scroll_delta.y,
        )
    });

    if o_pressed {
        settings.show_overlay = !settings.show_overlay;
        result.overlay_toggled = true;
    }

    let Some(mask_id) = settings.selected_mask_id else {
        state.reset();
        return result;
    };
    let Some(mask) = masks.items.iter_mut().find(|m| m.id == mask_id) else {
        state.reset();
        return result;
    };

    let comp_index = settings
        .selected_component_id
        .and_then(|cid| mask.components.iter().position(|c| c.id == cid))
        .or_else(|| (!mask.components.is_empty()).then_some(0));

    // Paint the worker-evaluated translucent ruby-lith mask overlay first so
    // interactive handles remain crisp on top.
    let show_red_overlay = settings.show_overlay
        || (settings.auto_show_overlay && (state.is_dragging() || settings.sidebar_editing_active));
    if show_red_overlay {
        if let Some((tex_mask_id, tex_id)) = overlay_texture {
            if tex_mask_id == mask_id {
                let full_uv =
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                ui.painter_at(frame.viewport_rect).image(
                    tex_id,
                    img_rect,
                    full_uv,
                    egui::Color32::WHITE,
                );
            }
        }
    }

    let Some(comp_idx) = comp_index else {
        state.reset();
        return result;
    };

    let shape = &mut mask.components[comp_idx].shape;
    match shape {
        MaskShape::LinearGradient(grad) => {
            interact_linear_gradient(ui, frame, grad, state, space_down, shift_down, &mut result);
        }
        MaskShape::RadialGradient(radial) => {
            interact_radial_gradient(ui, frame, radial, state, space_down, shift_down, &mut result);
        }
        MaskShape::Brush(brush) => {
            if bracket_delta != 0 {
                let factor = if bracket_delta > 0 { 1.2 } else { 1.0 / 1.2 };
                settings.brush_radius =
                    (settings.brush_radius * factor).clamp(MASK_BRUSH_RADIUS_MIN, MASK_BRUSH_RADIUS_MAX);
            } else if shift_down && scroll_y.abs() > f32::EPSILON {
                let factor = (scroll_y * 0.0025).exp();
                settings.brush_radius =
                    (settings.brush_radius * factor).clamp(MASK_BRUSH_RADIUS_MIN, MASK_BRUSH_RADIUS_MAX);
            }
            if ctrl_z && !brush.strokes.is_empty() {
                brush.strokes.pop();
                state.reset();
                result.changed = true;
            }
            interact_brush(ui, frame, brush, settings, state, space_down, &mut result);
        }
        MaskShape::LuminanceRange(_) => {
            // Luminance range has no viewport handles; viewport pan/zoom stays active.
            state.reset();
        }
    }

    result.interacting = state.is_dragging();
    result
}

fn norm_to_screen(img_rect: egui::Rect, p: [f32; 2]) -> egui::Pos2 {
    egui::pos2(
        img_rect.left() + p[0] * img_rect.width(),
        img_rect.top() + p[1] * img_rect.height(),
    )
}

fn screen_to_norm(img_rect: egui::Rect, pos: egui::Pos2) -> [f32; 2] {
    [
        ((pos.x - img_rect.left()) / img_rect.width()).clamp(MASK_COORD_MIN, MASK_COORD_MAX),
        ((pos.y - img_rect.top()) / img_rect.height()).clamp(MASK_COORD_MIN, MASK_COORD_MAX),
    ]
}

fn snap_angle_rad(angle_rad: f32) -> f32 {
    let step = 15.0_f32.to_radians();
    (angle_rad / step).round() * step
}

fn interact_linear_gradient(
    ui: &mut egui::Ui,
    frame: &ViewportFrame,
    grad: &mut LinearGradientMask,
    state: &mut MaskOverlayState,
    space_down: bool,
    shift_down: bool,
    result: &mut MaskOverlayResult,
) {
    let img_rect = frame.image_rect;
    let response = ui.interact(
        frame.viewport_rect,
        ui.id().with("lowlab-mask-linear-overlay"),
        egui::Sense::click_and_drag(),
    );

    let start_s = norm_to_screen(img_rect, [grad.start_x, grad.start_y]);
    let end_s = norm_to_screen(img_rect, [grad.end_x, grad.end_y]);
    let mid_s = egui::pos2((start_s.x + end_s.x) * 0.5, (start_s.y + end_s.y) * 0.5);

    let hit_handle = |pos: egui::Pos2| -> Option<LinearHandle> {
        if pos.distance(mid_s) <= HANDLE_HIT_RADIUS {
            Some(LinearHandle::Mid)
        } else if pos.distance(start_s) <= HANDLE_HIT_RADIUS {
            Some(LinearHandle::Start)
        } else if pos.distance(end_s) <= HANDLE_HIT_RADIUS {
            Some(LinearHandle::End)
        } else {
            None
        }
    };

    if !space_down {
        if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                let norm = screen_to_norm(img_rect, pos);
                if let Some(handle) = hit_handle(pos) {
                    state.drag = Some(MaskDrag::Linear {
                        handle,
                        last_norm: norm,
                    });
                } else if img_rect.contains(pos) {
                    grad.start_x = norm[0];
                    grad.start_y = norm[1];
                    grad.end_x = norm[0];
                    grad.end_y = norm[1];
                    state.drag = Some(MaskDrag::Linear {
                        handle: LinearHandle::DrawNew,
                        last_norm: norm,
                    });
                    result.changed = true;
                }
            }
        } else if response.dragged_by(egui::PointerButton::Primary) {
            if let (
                Some(MaskDrag::Linear { handle, last_norm }),
                Some(pos),
            ) = (state.drag.as_mut(), response.interact_pointer_pos())
            {
                let norm = screen_to_norm(img_rect, pos);
                match *handle {
                    LinearHandle::Mid => {
                        let dx = norm[0] - last_norm[0];
                        let dy = norm[1] - last_norm[1];
                        if dx.abs() > 1e-5 || dy.abs() > 1e-5 {
                            grad.start_x = (grad.start_x + dx).clamp(MASK_COORD_MIN, MASK_COORD_MAX);
                            grad.start_y = (grad.start_y + dy).clamp(MASK_COORD_MIN, MASK_COORD_MAX);
                            grad.end_x = (grad.end_x + dx).clamp(MASK_COORD_MIN, MASK_COORD_MAX);
                            grad.end_y = (grad.end_y + dy).clamp(MASK_COORD_MIN, MASK_COORD_MAX);
                            *last_norm = norm;
                            result.changed = true;
                        }
                    }
                    LinearHandle::Start => {
                        let target = if shift_down {
                            snap_endpoint_screen(img_rect, [grad.end_x, grad.end_y], pos)
                        } else {
                            norm
                        };
                        grad.start_x = target[0];
                        grad.start_y = target[1];
                        *last_norm = target;
                        result.changed = true;
                    }
                    LinearHandle::End | LinearHandle::DrawNew => {
                        let target = if shift_down {
                            snap_endpoint_screen(img_rect, [grad.start_x, grad.start_y], pos)
                        } else {
                            norm
                        };
                        grad.end_x = target[0];
                        grad.end_y = target[1];
                        *last_norm = target;
                        result.changed = true;
                    }
                }
            }
        } else if response.drag_stopped() {
            state.drag = None;
        }
    } else if response.drag_stopped() {
        state.drag = None;
    }

    let hovered_handle = response.hover_pos().and_then(hit_handle);
    if space_down {
        response.on_hover_cursor(egui::CursorIcon::Grab);
    } else if state.is_dragging() || hovered_handle.is_some() {
        response.on_hover_cursor(egui::CursorIcon::Move);
    } else if response.hover_pos().is_some_and(|p| img_rect.contains(p)) {
        response.on_hover_cursor(egui::CursorIcon::Crosshair);
    }

    // Recompute screen coordinates after any drag mutation and paint guides.
    let start_s = norm_to_screen(img_rect, [grad.start_x, grad.start_y]);
    let end_s = norm_to_screen(img_rect, [grad.end_x, grad.end_y]);
    let mid_s = egui::pos2((start_s.x + end_s.x) * 0.5, (start_s.y + end_s.y) * 0.5);
    let painter = ui.painter_at(frame.viewport_rect);

    let dir = end_s - start_s;
    let len = dir.length();
    if len > 2.0 {
        let perp = egui::vec2(-dir.y / len, dir.x / len);
        let span = frame.viewport_rect.width().max(frame.viewport_rect.height()) * 1.5;

        // Start isoline (solid, full effect boundary).
        paint_contrast_line(
            &painter,
            start_s - perp * span,
            start_s + perp * span,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 210),
            1.4,
        );
        // Midpoint guide (subtle).
        paint_contrast_line(
            &painter,
            mid_s - perp * span,
            mid_s + perp * span,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 110),
            1.0,
        );
        // End isoline (dashed, zero effect boundary).
        paint_dashed_line(
            &painter,
            end_s - perp * span,
            end_s + perp * span,
            8.0,
            6.0,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 185),
            1.3,
        );
        // Spine connecting start -> end.
        paint_contrast_line(
            &painter,
            start_s,
            end_s,
            egui::Color32::from_rgba_unmultiplied(245, 200, 91, 210),
            1.5,
        );
    }

    let active_handle = match state.drag {
        Some(MaskDrag::Linear { handle, .. }) => Some(handle),
        _ => hovered_handle,
    };
    paint_handle(&painter, start_s, active_handle == Some(LinearHandle::Start), false);
    paint_handle(&painter, mid_s, active_handle == Some(LinearHandle::Mid), true);
    paint_handle(&painter, end_s, active_handle == Some(LinearHandle::End), false);
}

fn snap_endpoint_screen(img_rect: egui::Rect, anchor_norm: [f32; 2], pointer: egui::Pos2) -> [f32; 2] {
    let anchor_s = norm_to_screen(img_rect, anchor_norm);
    let delta = pointer - anchor_s;
    let dist = delta.length();
    if dist < 1.0 {
        return anchor_norm;
    }
    let snapped = snap_angle_rad(delta.y.atan2(delta.x));
    let snapped_pos = anchor_s + egui::vec2(snapped.cos() * dist, snapped.sin() * dist);
    screen_to_norm(img_rect, snapped_pos)
}

fn interact_radial_gradient(
    ui: &mut egui::Ui,
    frame: &ViewportFrame,
    radial: &mut RadialGradientMask,
    state: &mut MaskOverlayState,
    space_down: bool,
    shift_down: bool,
    result: &mut MaskOverlayResult,
) {
    let img_rect = frame.image_rect;
    let long_px = img_rect.width().max(img_rect.height()).max(1.0);
    let response = ui.interact(
        frame.viewport_rect,
        ui.id().with("lowlab-mask-radial-overlay"),
        egui::Sense::click_and_drag(),
    );

    let handles = radial_handle_positions(img_rect, long_px, radial);
    let hit_handle = |pos: egui::Pos2| -> Option<RadialHandle> {
        let candidates = [
            (RadialHandle::Center, handles.center),
            (RadialHandle::AxisXPos, handles.x_pos),
            (RadialHandle::AxisXNeg, handles.x_neg),
            (RadialHandle::AxisYPos, handles.y_pos),
            (RadialHandle::AxisYNeg, handles.y_neg),
            (RadialHandle::Rotate, handles.rotate),
        ];
        candidates
            .into_iter()
            .find(|(_, p)| pos.distance(*p) <= HANDLE_HIT_RADIUS)
            .map(|(h, _)| h)
    };

    if !space_down {
        if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                if let Some(handle) = hit_handle(pos) {
                    state.drag = Some(MaskDrag::Radial {
                        handle,
                        last_norm: screen_to_norm(img_rect, pos),
                    });
                }
            }
        } else if response.dragged_by(egui::PointerButton::Primary) {
            if let (Some(MaskDrag::Radial { handle, last_norm }), Some(pos)) =
                (state.drag.as_mut(), response.interact_pointer_pos())
            {
                let norm = screen_to_norm(img_rect, pos);
                match *handle {
                    RadialHandle::Center => {
                        let dx = norm[0] - last_norm[0];
                        let dy = norm[1] - last_norm[1];
                        if dx.abs() > 1e-5 || dy.abs() > 1e-5 {
                            radial.center_x =
                                (radial.center_x + dx).clamp(MASK_COORD_MIN, MASK_COORD_MAX);
                            radial.center_y =
                                (radial.center_y + dy).clamp(MASK_COORD_MIN, MASK_COORD_MAX);
                            *last_norm = norm;
                            result.changed = true;
                        }
                    }
                    RadialHandle::AxisXPos | RadialHandle::AxisXNeg => {
                        let c_s = norm_to_screen(img_rect, [radial.center_x, radial.center_y]);
                        let delta = pos - c_s;
                        let theta = radial.angle_deg.to_radians();
                        let ux = (delta.x * theta.cos() + delta.y * theta.sin()).abs();
                        let new_rx = (ux / long_px)
                            .clamp(MASK_RADIAL_RADIUS_MIN, MASK_RADIAL_RADIUS_MAX);
                        radial.radius_x = new_rx;
                        if shift_down {
                            radial.radius_y = new_rx;
                        }
                        *last_norm = norm;
                        result.changed = true;
                    }
                    RadialHandle::AxisYPos | RadialHandle::AxisYNeg => {
                        let c_s = norm_to_screen(img_rect, [radial.center_x, radial.center_y]);
                        let delta = pos - c_s;
                        let theta = radial.angle_deg.to_radians();
                        let uy = (-delta.x * theta.sin() + delta.y * theta.cos()).abs();
                        let new_ry = (uy / long_px)
                            .clamp(MASK_RADIAL_RADIUS_MIN, MASK_RADIAL_RADIUS_MAX);
                        radial.radius_y = new_ry;
                        if shift_down {
                            radial.radius_x = new_ry;
                        }
                        *last_norm = norm;
                        result.changed = true;
                    }
                    RadialHandle::Rotate => {
                        let c_s = norm_to_screen(img_rect, [radial.center_x, radial.center_y]);
                        let delta = pos - c_s;
                        if delta.length() > 4.0 {
                            // Rotate knob sits at local -Y (angle_rad - PI/2).
                            let mut angle_rad = delta.y.atan2(delta.x) + std::f32::consts::FRAC_PI_2;
                            if shift_down {
                                angle_rad = snap_angle_rad(angle_rad);
                            }
                            let mut deg = angle_rad.to_degrees();
                            while deg > 180.0 {
                                deg -= 360.0;
                            }
                            while deg < -180.0 {
                                deg += 360.0;
                            }
                            radial.angle_deg = deg;
                            *last_norm = norm;
                            result.changed = true;
                        }
                    }
                }
            }
        } else if response.drag_stopped() {
            state.drag = None;
        }
    } else if response.drag_stopped() {
        state.drag = None;
    }

    let hovered_handle = response.hover_pos().and_then(hit_handle);
    if space_down {
        response.on_hover_cursor(egui::CursorIcon::Grab);
    } else if state.is_dragging() || hovered_handle.is_some() {
        response.on_hover_cursor(egui::CursorIcon::Move);
    }

    // Repaint updated ellipse & handles.
    let handles = radial_handle_positions(img_rect, long_px, radial);
    let painter = ui.painter_at(frame.viewport_rect);
    let rx_px = radial.radius_x * long_px;
    let ry_px = radial.radius_y * long_px;
    let theta = radial.angle_deg.to_radians();

    // Outer boundary ellipse.
    paint_ellipse(
        &painter,
        handles.center,
        rx_px,
        ry_px,
        theta,
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 220),
        1.4,
        false,
    );

    // Inner solid feather ellipse.
    let inner = (1.0 - (radial.feather / 100.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);
    if inner > 0.03 && inner < 0.98 {
        paint_ellipse(
            &painter,
            handles.center,
            rx_px * inner,
            ry_px * inner,
            theta,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 130),
            1.0,
            true,
        );
    }

    // Rotation stem from -Y axis handle to rotation knob.
    paint_contrast_line(
        &painter,
        handles.y_neg,
        handles.rotate,
        egui::Color32::from_rgba_unmultiplied(245, 200, 91, 200),
        1.2,
    );

    let active_handle = match state.drag {
        Some(MaskDrag::Radial { handle, .. }) => Some(handle),
        _ => hovered_handle,
    };
    paint_handle(&painter, handles.center, active_handle == Some(RadialHandle::Center), true);
    paint_handle(&painter, handles.x_pos, active_handle == Some(RadialHandle::AxisXPos), false);
    paint_handle(&painter, handles.x_neg, active_handle == Some(RadialHandle::AxisXNeg), false);
    paint_handle(&painter, handles.y_pos, active_handle == Some(RadialHandle::AxisYPos), false);
    paint_handle(&painter, handles.y_neg, active_handle == Some(RadialHandle::AxisYNeg), false);
    paint_handle(&painter, handles.rotate, active_handle == Some(RadialHandle::Rotate), true);
}

struct RadialHandles {
    center: egui::Pos2,
    x_pos: egui::Pos2,
    x_neg: egui::Pos2,
    y_pos: egui::Pos2,
    y_neg: egui::Pos2,
    rotate: egui::Pos2,
}

fn radial_handle_positions(
    img_rect: egui::Rect,
    long_px: f32,
    radial: &RadialGradientMask,
) -> RadialHandles {
    let center = norm_to_screen(img_rect, [radial.center_x, radial.center_y]);
    let theta = radial.angle_deg.to_radians();
    let ux = egui::vec2(theta.cos(), theta.sin());
    let uy = egui::vec2(-theta.sin(), theta.cos());
    let rx_px = radial.radius_x * long_px;
    let ry_px = radial.radius_y * long_px;

    let y_neg = center - uy * ry_px;
    RadialHandles {
        center,
        x_pos: center + ux * rx_px,
        x_neg: center - ux * rx_px,
        y_pos: center + uy * ry_px,
        y_neg,
        rotate: y_neg - uy * ROTATE_KNOB_OFFSET,
    }
}

fn interact_brush(
    ui: &mut egui::Ui,
    frame: &ViewportFrame,
    brush: &mut BrushMask,
    settings: &MaskOverlaySettings,
    state: &mut MaskOverlayState,
    space_down: bool,
    result: &mut MaskOverlayResult,
) {
    let img_rect = frame.image_rect;
    let long_px = img_rect.width().max(img_rect.height()).max(1.0);
    let response = ui.interact(
        frame.viewport_rect,
        ui.id().with("lowlab-mask-brush-overlay"),
        egui::Sense::click_and_drag(),
    );

    let min_step_norm = (settings.brush_radius * 0.18).max(0.002);

    if !space_down {
        if response.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                if img_rect.contains(pos) && brush.strokes.len() < MAX_BRUSH_STROKES {
                    let pt = screen_to_norm(img_rect, pos);
                    brush.strokes.push(BrushStroke {
                        erase: settings.brush_erase,
                        radius: settings.brush_radius,
                        feather: settings.brush_feather,
                        flow: settings.brush_flow,
                        points: vec![pt],
                    });
                    state.drag = Some(MaskDrag::Brush {
                        stroke_index: brush.strokes.len() - 1,
                        last_pt: pt,
                    });
                    result.changed = true;
                }
            }
        } else if response.dragged_by(egui::PointerButton::Primary) {
            if let (
                Some(MaskDrag::Brush {
                    stroke_index,
                    last_pt,
                }),
                Some(pos),
            ) = (state.drag.as_mut(), response.interact_pointer_pos())
            {
                if let Some(stroke) = brush.strokes.get_mut(*stroke_index) {
                    if stroke.points.len() < MAX_BRUSH_POINTS_PER_STROKE {
                        let pt = screen_to_norm(img_rect, pos);
                        let dx = (pt[0] - last_pt[0]) * (img_rect.width() / long_px);
                        let dy = (pt[1] - last_pt[1]) * (img_rect.height() / long_px);
                        if (dx * dx + dy * dy).sqrt() >= min_step_norm {
                            stroke.points.push(pt);
                            *last_pt = pt;
                            result.changed = true;
                        }
                    }
                }
            }
        } else if response.drag_stopped() {
            state.drag = None;
        } else if response.clicked_by(egui::PointerButton::Primary) {
            if let Some(pos) = response.interact_pointer_pos() {
                if img_rect.contains(pos) && brush.strokes.len() < MAX_BRUSH_STROKES {
                    let pt = screen_to_norm(img_rect, pos);
                    brush.strokes.push(BrushStroke {
                        erase: settings.brush_erase,
                        radius: settings.brush_radius,
                        feather: settings.brush_feather,
                        flow: settings.brush_flow,
                        points: vec![pt],
                    });
                    result.changed = true;
                }
            }
        }
    } else if response.drag_stopped() {
        state.drag = None;
    }

    // Cursor feedback & live dual-ring brush preview.
    let hover_pos = response.hover_pos();
    if space_down {
        response.on_hover_cursor(egui::CursorIcon::Grab);
    } else if hover_pos.is_some_and(|p| img_rect.contains(p)) {
        response.on_hover_cursor(egui::CursorIcon::Crosshair);
    }

    if !space_down {
        if let Some(cursor) = hover_pos.filter(|p| frame.viewport_rect.contains(*p)) {
            let painter = ui.painter_at(frame.viewport_rect);
            let outer_r = (settings.brush_radius * long_px).max(4.0);
            let inner_frac = (1.0 - (settings.brush_feather / 100.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);
            let ring_color = if settings.brush_erase {
                egui::Color32::from_rgb(0xFF, 0x7A, 0x7A)
            } else {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 230)
            };
            painter.circle_stroke(
                cursor,
                outer_r + 1.0,
                egui::Stroke::new(1.5, egui::Color32::from_black_alpha(150)),
            );
            painter.circle_stroke(cursor, outer_r, egui::Stroke::new(1.4, ring_color));

            if inner_frac > 0.05 && inner_frac < 0.96 {
                paint_ellipse(
                    &painter,
                    cursor,
                    outer_r * inner_frac,
                    outer_r * inner_frac,
                    0.0,
                    egui::Color32::from_rgba_unmultiplied(
                        ring_color.r(),
                        ring_color.g(),
                        ring_color.b(),
                        140,
                    ),
                    1.0,
                    true,
                );
            }
        }
    }
}

fn paint_contrast_line(
    painter: &egui::Painter,
    a: egui::Pos2,
    b: egui::Pos2,
    color: egui::Color32,
    width: f32,
) {
    painter.line_segment(
        [a, b],
        egui::Stroke::new(width + 1.4, egui::Color32::from_black_alpha(130)),
    );
    painter.line_segment([a, b], egui::Stroke::new(width, color));
}

fn paint_dashed_line(
    painter: &egui::Painter,
    a: egui::Pos2,
    b: egui::Pos2,
    dash: f32,
    gap: f32,
    color: egui::Color32,
    width: f32,
) {
    let delta = b - a;
    let total = delta.length();
    if total < 1.0 {
        return;
    }
    let dir = delta / total;
    let step = dash + gap;
    let mut t = 0.0;
    while t < total {
        let end_t = (t + dash).min(total);
        let p0 = a + dir * t;
        let p1 = a + dir * end_t;
        painter.line_segment(
            [p0, p1],
            egui::Stroke::new(width + 1.2, egui::Color32::from_black_alpha(120)),
        );
        painter.line_segment([p0, p1], egui::Stroke::new(width, color));
        t += step;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_ellipse(
    painter: &egui::Painter,
    center: egui::Pos2,
    rx: f32,
    ry: f32,
    theta: f32,
    color: egui::Color32,
    width: f32,
    dashed: bool,
) {
    let cos_t = theta.cos();
    let sin_t = theta.sin();
    let mut pts = Vec::with_capacity(ELLIPSE_SEGMENTS + 1);
    for i in 0..=ELLIPSE_SEGMENTS {
        let a = (i as f32 / ELLIPSE_SEGMENTS as f32) * TAU;
        let lx = a.cos() * rx;
        let ly = a.sin() * ry;
        pts.push(egui::pos2(
            center.x + lx * cos_t - ly * sin_t,
            center.y + lx * sin_t + ly * cos_t,
        ));
    }

    if dashed {
        for i in (0..ELLIPSE_SEGMENTS).step_by(2) {
            painter.line_segment(
                [pts[i], pts[i + 1]],
                egui::Stroke::new(width + 1.0, egui::Color32::from_black_alpha(110)),
            );
            painter.line_segment([pts[i], pts[i + 1]], egui::Stroke::new(width, color));
        }
    } else {
        for i in 0..ELLIPSE_SEGMENTS {
            painter.line_segment(
                [pts[i], pts[i + 1]],
                egui::Stroke::new(width + 1.4, egui::Color32::from_black_alpha(130)),
            );
            painter.line_segment([pts[i], pts[i + 1]], egui::Stroke::new(width, color));
        }
    }
}

fn paint_handle(painter: &egui::Painter, center: egui::Pos2, highlighted: bool, accent: bool) {
    let r = if highlighted {
        HANDLE_RADIUS + 1.5
    } else {
        HANDLE_RADIUS
    };
    let fill = if highlighted || accent {
        egui::Color32::from_rgb(0xF5, 0xC8, 0x5B)
    } else {
        egui::Color32::from_rgb(0x22, 0x24, 0x29)
    };
    let stroke = if highlighted {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 230)
    };
    painter.circle_filled(center, r + 1.4, egui::Color32::from_black_alpha(160));
    painter.circle_filled(center, r, fill);
    painter.circle_stroke(center, r, egui::Stroke::new(1.5, stroke));
}
