//! Interactive Master (RGB) + R/G/B monotone cubic spline tone-curve editor.
//!
//! Pure presentation (AGENTS.md): mutates only `CurvesState` control points and
//! renders using `pipeline::evaluate_curve_at` so the curve drawn in the widget
//! matches the pipeline LUT bit-for-bit.

use eframe::egui;

use crate::core::sidecar::{CurvesState, ToneCurve, MAX_CURVE_POINTS};
use crate::pipeline;

const CURVE_SAMPLE_SEGMENTS: usize = 96;
const POINT_HIT_RADIUS: f32 = 9.0;
const POINT_DRAW_RADIUS: f32 = 4.5;
const MIN_X_GAP: f32 = 0.015;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CurveChannel {
    #[default]
    Master,
    Red,
    Green,
    Blue,
}

impl CurveChannel {
    pub const ALL: [Self; 4] = [Self::Master, Self::Red, Self::Green, Self::Blue];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Master => "RGB",
            Self::Red => "R",
            Self::Green => "G",
            Self::Blue => "B",
        }
    }

    pub fn stroke_color(self) -> egui::Color32 {
        match self {
            Self::Master => egui::Color32::from_rgb(0xE8, 0xE8, 0xEE),
            Self::Red => egui::Color32::from_rgb(0xEE, 0x5E, 0x5E),
            Self::Green => egui::Color32::from_rgb(0x55, 0xC8, 0x6E),
            Self::Blue => egui::Color32::from_rgb(0x5B, 0x9C, 0xF5),
        }
    }

    fn get(self, curves: &CurvesState) -> &ToneCurve {
        match self {
            Self::Master => &curves.master,
            Self::Red => &curves.red,
            Self::Green => &curves.green,
            Self::Blue => &curves.blue,
        }
    }

    fn get_mut(self, curves: &mut CurvesState) -> &mut ToneCurve {
        match self {
            Self::Master => &mut curves.master,
            Self::Red => &mut curves.red,
            Self::Green => &mut curves.green,
            Self::Blue => &mut curves.blue,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CurveWidgetState {
    pub channel: CurveChannel,
    dragging_point: Option<usize>,
}

/// Renders channel tabs, the interactive square spline canvas (with optional
/// faint preset ghost curve), and a per-channel reset button. Returns `true`
/// when `curves` changed.
pub fn show(
    ui: &mut egui::Ui,
    curves: &mut CurvesState,
    preset_curves: Option<&CurvesState>,
    state: &mut CurveWidgetState,
) -> bool {
    let mut changed = false;

    // Channel selector row + reset button.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for ch in CurveChannel::ALL {
            let selected = state.channel == ch;
            let edited = !ch.get(curves).is_identity();
            let text = if edited {
                format!("{} •", ch.label())
            } else {
                ch.label().to_string()
            };
            let visuals = ui.visuals();
            let fill = if selected {
                visuals.selection.bg_fill
            } else {
                visuals.widgets.inactive.bg_fill
            };
            let btn = egui::Button::new(
                egui::RichText::new(text)
                    .size(11.5)
                    .color(if selected {
                        visuals.strong_text_color()
                    } else {
                        ch.stroke_color()
                    }),
            )
            .fill(fill)
            .corner_radius(egui::CornerRadius::same(6));
            let resp = ui
                .scope(|ui| {
                    ui.spacing_mut().button_padding = egui::vec2(7.0, 2.0);
                    ui.add(btn)
                })
                .inner;
            if resp.clicked() {
                state.channel = ch;
                state.dragging_point = None;
            }
        }

        let active_curve = state.channel.get(curves);
        if !active_curve.is_identity() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                if ui
                    .button(egui::RichText::new("Reset").size(11.0))
                    .on_hover_text("Reset active channel curve to linear")
                    .clicked()
                {
                    *state.channel.get_mut(curves) = ToneCurve::identity();
                    state.dragging_point = None;
                    changed = true;
                }
            });
        }
    });

    ui.add_space(4.0);

    let side = ui.available_width().clamp(160.0, 240.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(side, side),
        egui::Sense::click_and_drag(),
    );
    let painter = ui.painter_at(rect);

    // Background + 4x4 grid + diagonal identity guide.
    painter.rect_filled(rect, 4.0, egui::Color32::from_rgb(0x18, 0x1A, 0x1E));
    let grid_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 18));
    for i in 1..4 {
        let frac = i as f32 / 4.0;
        let x = rect.left() + frac * rect.width();
        let y = rect.top() + frac * rect.height();
        painter.line_segment([egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())], grid_stroke);
        painter.line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], grid_stroke);
    }
    painter.line_segment(
        [rect.left_bottom(), rect.right_top()],
        egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
    );

    let to_screen = |pt: [f32; 2]| -> egui::Pos2 {
        egui::pos2(
            rect.left() + pt[0].clamp(0.0, 1.0) * rect.width(),
            rect.bottom() - pt[1].clamp(0.0, 1.0) * rect.height(),
        )
    };
    let to_norm = |pos: egui::Pos2| -> [f32; 2] {
        [
            ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0),
            ((rect.bottom() - pos.y) / rect.height()).clamp(0.0, 1.0),
        ]
    };

    // Optional faint preset ghost curve behind user curve.
    if let Some(preset_curve) = preset_curves.map(|c| state.channel.get(c)) {
        if !preset_curve.is_identity() {
            let p_pts = preset_curve.effective_points();
            let ghost_line: Vec<egui::Pos2> = (0..=CURVE_SAMPLE_SEGMENTS)
                .map(|i| {
                    let x = i as f32 / CURVE_SAMPLE_SEGMENTS as f32;
                    let y = pipeline::evaluate_curve_at(&p_pts, x);
                    to_screen([x, y])
                })
                .collect();
            painter.add(egui::Shape::line(
                ghost_line,
                egui::Stroke::new(
                    1.25,
                    state.channel.stroke_color().gamma_multiply(0.32),
                ),
            ));
        }
    }

    let curve = state.channel.get_mut(curves);
    let mut pts = curve.effective_points();

    // Handle pointer interactions (insert / drag / delete / reset endpoint).
    let pointer_pos = response.interact_pointer_pos();
    let hit_index = |pos: egui::Pos2, points: &[[f32; 2]]| -> Option<usize> {
        let mut best: Option<(usize, f32)> = None;
        for (idx, &pt) in points.iter().enumerate() {
            let d = to_screen(pt).distance(pos);
            if d <= POINT_HIT_RADIUS && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((idx, d));
            }
        }
        best.map(|(idx, _)| idx)
    };

    if response.secondary_clicked() {
        if let Some(pos) = pointer_pos {
            if let Some(idx) = hit_index(pos, &pts) {
                if idx > 0 && idx + 1 < pts.len() {
                    pts.remove(idx);
                    state.dragging_point = None;
                    changed = true;
                }
            }
        }
    } else if response.double_clicked() {
        if let Some(pos) = pointer_pos {
            if let Some(idx) = hit_index(pos, &pts) {
                if idx == 0 {
                    pts[0][1] = 0.0;
                    changed = true;
                } else if idx + 1 == pts.len() {
                    pts[idx][1] = 1.0;
                    changed = true;
                } else {
                    pts.remove(idx);
                    changed = true;
                }
                state.dragging_point = None;
            }
        }
    } else if response.drag_started() {
        if let Some(pos) = pointer_pos {
            if let Some(idx) = hit_index(pos, &pts) {
                state.dragging_point = Some(idx);
            } else if pts.len() < MAX_CURVE_POINTS {
                let norm = to_norm(pos);
                let insert_x = norm[0].clamp(MIN_X_GAP, 1.0 - MIN_X_GAP);
                let insert_idx = pts.partition_point(|p| p[0] < insert_x);
                if insert_idx > 0
                    && insert_idx < pts.len()
                    && (insert_x - pts[insert_idx - 1][0]) >= MIN_X_GAP * 0.5
                    && (pts[insert_idx][0] - insert_x) >= MIN_X_GAP * 0.5
                {
                    pts.insert(insert_idx, [insert_x, norm[1]]);
                    state.dragging_point = Some(insert_idx);
                    changed = true;
                }
            }
        }
    } else if response.dragged() {
        if let (Some(idx), Some(pos)) = (state.dragging_point, pointer_pos) {
            if idx < pts.len() {
                let norm = to_norm(pos);
                if idx == 0 {
                    pts[0] = [0.0, norm[1]];
                } else if idx + 1 == pts.len() {
                    pts[idx] = [1.0, norm[1]];
                } else {
                    let min_x = pts[idx - 1][0] + MIN_X_GAP;
                    let max_x = pts[idx + 1][0] - MIN_X_GAP;
                    pts[idx] = [norm[0].clamp(min_x, max_x), norm[1]];
                }
                changed = true;
            }
        }
    } else if response.drag_stopped() {
        state.dragging_point = None;
    }

    if changed {
        curve.points = pts.clone();
        curve.normalize_if_identity();
    }

    // Paint smooth spline polyline.
    let spline_points: Vec<egui::Pos2> = (0..=CURVE_SAMPLE_SEGMENTS)
        .map(|i| {
            let x = i as f32 / CURVE_SAMPLE_SEGMENTS as f32;
            let y = pipeline::evaluate_curve_at(&pts, x);
            to_screen([x, y])
        })
        .collect();
    painter.add(egui::Shape::line(
        spline_points,
        egui::Stroke::new(2.0, state.channel.stroke_color()),
    ));

    // Paint control points.
    let hover_pos = ui.input(|i| i.pointer.hover_pos());
    let hovered_idx = hover_pos.and_then(|pos| hit_index(pos, &pts));
    for (idx, &pt) in pts.iter().enumerate() {
        let center = to_screen(pt);
        let active = state.dragging_point == Some(idx) || hovered_idx == Some(idx);
        let radius = if active {
            POINT_DRAW_RADIUS + 1.5
        } else {
            POINT_DRAW_RADIUS
        };
        painter.circle_filled(center, radius, egui::Color32::from_rgb(0x18, 0x1A, 0x1E));
        painter.circle_stroke(
            center,
            radius,
            egui::Stroke::new(1.75, state.channel.stroke_color()),
        );
    }

    // Crisp outer border.
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
        egui::StrokeKind::Inside,
    );

    ui.label(
        egui::RichText::new("Click/drag to add points · Right-click or double-click to remove")
            .size(10.5)
            .weak(),
    );

    changed
}
