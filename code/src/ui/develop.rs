//! Step-aware Develop adjustment controls (right sidebar in the Develop tab).
//!
//! Pure presentation (AGENTS.md): mutates only the active edit's
//! `AdjustmentState` parameters and returns `DevelopUiResult` so `ui::app` can
//! dispatch latest-wins worker renders, debounced sidecar auto-saves, and step
//! changes. Never touches image buffers or performs image processing.

use std::ops::RangeInclusive;

use eframe::egui;

use crate::core::sidecar::{
    AdjustmentState, ColorGradingState, ImageSidecar, NormalizationState, EXPOSURE_MAX,
    EXPOSURE_MIN, SLIDER_MAX, SLIDER_MIN,
};
use crate::ui::icons::{self, Chevron};
use crate::ui::workflow_bar::DevelopStep;

/// Height reserved for the fixed Back / Next step navigation bar at the bottom
/// of the Develop right sidebar.
pub const STEP_NAV_BAR_HEIGHT: f32 = 44.0;

const SECTION_HEADER_SIZE: f32 = 15.0;
const GROUP_HEADER_SIZE: f32 = 13.5;
const SLIDER_LABEL_SIZE: f32 = 13.5;
const VALUE_FONT_SIZE: f32 = 13.0;
const HEADER_ROW_MIN_HEIGHT: f32 = 24.0;

const GRADIENT_TRACK_HEIGHT: f32 = 8.0;
const GRADIENT_INTERACT_HEIGHT: f32 = 18.0;
const GRADIENT_THUMB_RADIUS: f32 = 6.5;

const EXPOSURE_GRADIENT_STOPS: [egui::Color32; 3] = [
    egui::Color32::from_rgb(0x1E, 0x1E, 0x24),
    egui::Color32::from_rgb(0x7C, 0x7C, 0x84),
    egui::Color32::from_rgb(0xF2, 0xF2, 0xF6),
];

#[derive(Default)]
pub struct DevelopUiResult {
    pub changed: bool,
}

pub fn show(
    ui: &mut egui::Ui,
    active_step: DevelopStep,
    is_raw: bool,
    sidecar: Option<&mut ImageSidecar>,
    loading: bool,
    error: Option<&str>,
) -> DevelopUiResult {
    if !is_raw {
        ui.label(
            egui::RichText::new("Adjustments")
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Adjustments are available for RAW files only.")
                .size(12.5)
                .weak(),
        );
        return DevelopUiResult::default();
    }

    if loading {
        ui.label(
            egui::RichText::new(active_step.heading())
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(egui::RichText::new("Loading sidecar…").size(13.0));
        });
        return DevelopUiResult::default();
    }

    if let Some(error) = error {
        ui.label(
            egui::RichText::new(active_step.heading())
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        ui.add_space(4.0);
        ui.colored_label(egui::Color32::LIGHT_RED, "Sidecar is read-only");
        ui.label(egui::RichText::new(error).size(12.5).weak());
        return DevelopUiResult::default();
    }

    let Some(adjustments) = sidecar
        .and_then(ImageSidecar::active_edit_mut)
        .map(|edit| &mut edit.adjustments)
    else {
        ui.label(
            egui::RichText::new(active_step.heading())
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Open a RAW image to develop.")
                .size(13.0)
                .weak(),
        );
        return DevelopUiResult::default();
    };

    let mut changed = false;

    ui.horizontal(|ui| {
        ui.set_min_height(HEADER_ROW_MIN_HEIGHT);
        ui.label(
            egui::RichText::new(active_step.heading())
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        if active_step.has_edits(adjustments) {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                if ui
                    .add(egui::Button::new(
                        egui::RichText::new("Reset step").size(12.0),
                    ))
                    .on_hover_text("Reset this step's adjustments to neutral")
                    .clicked()
                {
                    reset_step(active_step, adjustments);
                    changed = true;
                }
            });
        }
    });

    ui.add_space(6.0);
    match active_step {
        DevelopStep::Technical => {
            changed |= show_technical_step(ui, &mut adjustments.normalization);
        }
        DevelopStep::ExposureWb => {
            changed |= show_normalization_step(ui, &mut adjustments.normalization);
        }
        DevelopStep::ColorGrading => {
            changed |= show_color_grading_step(ui, &mut adjustments.color);
        }
        DevelopStep::Masks | DevelopStep::Effects => {}
    }

    if !adjustments.is_neutral() {
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                if ui
                    .button(egui::RichText::new("Reset all").size(12.0))
                    .on_hover_text("Reset all steps to neutral")
                    .clicked()
                {
                    *adjustments = AdjustmentState::default();
                    changed = true;
                }
            });
        });
    }

    DevelopUiResult { changed }
}

/// Fixed bottom bar for the Develop right sidebar: highlighted Back and Next
/// buttons with bundled SVG chevron icons, anchored in equal-width slots.
pub fn show_step_nav_bar(ui: &mut egui::Ui, active_step: DevelopStep) -> Option<DevelopStep> {
    let mut selected = None;
    let prev = active_step.prev_enabled();
    let next = active_step.next_enabled();
    let gap = 8.0;

    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let button_width = ((ui.available_width() - gap) * 0.5).max(72.0);
        let button_size = egui::vec2(button_width, 28.0);

        let back_tooltip = prev
            .map(DevelopStep::heading)
            .unwrap_or("Already at the first step");
        if highlight_step_button(
            ui,
            button_size,
            "Back",
            Chevron::Left,
            prev.is_some(),
            back_tooltip,
        ) {
            selected = prev;
        }

        let next_tooltip = next
            .map(DevelopStep::heading)
            .unwrap_or("Later steps are not yet enabled");
        if highlight_step_button(
            ui,
            button_size,
            "Next",
            Chevron::Right,
            next.is_some(),
            next_tooltip,
        ) {
            selected = next;
        }
    });

    selected
}

fn highlight_step_button(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    label: &str,
    direction: Chevron,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(size, sense);
    if enabled {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response = response.on_hover_text(tooltip);

    let visuals = ui.visuals();
    let (fill, stroke, text_color) = if !enabled {
        (
            visuals.widgets.noninteractive.bg_fill,
            visuals.widgets.noninteractive.bg_stroke,
            visuals.weak_text_color(),
        )
    } else if response.is_pointer_button_down_on() {
        (
            darken_color(visuals.selection.bg_fill, 12),
            egui::Stroke::new(1.25, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else if response.hovered() {
        (
            brighten_color(visuals.selection.bg_fill, 18),
            egui::Stroke::new(1.25, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    };

    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, fill);
    painter.rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Inside);

    let icon_size = 14.0;
    let icon_gap = 4.0;
    let galley = painter.layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(12.5),
        text_color,
    );
    let content_w = icon_size + icon_gap + galley.size().x;
    let start_x = rect.center().x - content_w * 0.5;
    let center_y = rect.center().y;

    let (icon_x, text_x) = match direction {
        Chevron::Left => (start_x, start_x + icon_size + icon_gap),
        Chevron::Right => (start_x + galley.size().x + icon_gap, start_x),
    };
    let icon_rect = egui::Rect::from_min_size(
        egui::pos2(icon_x, center_y - icon_size * 0.5),
        egui::vec2(icon_size, icon_size),
    );
    let text_pos = egui::pos2(text_x, center_y - galley.size().y * 0.5);

    icons::chevron_icon(direction, icon_size, text_color).paint_at(ui, icon_rect);
    painter.galley(text_pos, galley, text_color);

    enabled && response.clicked()
}

fn brighten_color(color: egui::Color32, delta: u8) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        color.r().saturating_add(delta),
        color.g().saturating_add(delta),
        color.b().saturating_add(delta),
        color.a(),
    )
}

fn darken_color(color: egui::Color32, delta: u8) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        color.r().saturating_sub(delta),
        color.g().saturating_sub(delta),
        color.b().saturating_sub(delta),
        color.a(),
    )
}

fn reset_step(step: DevelopStep, adjustments: &mut AdjustmentState) {
    match step {
        DevelopStep::ExposureWb => adjustments.normalization = NormalizationState::default(),
        DevelopStep::ColorGrading => adjustments.color = ColorGradingState::default(),
        DevelopStep::Technical | DevelopStep::Masks | DevelopStep::Effects => {}
    }
}

fn show_technical_step(ui: &mut egui::Ui, normalization: &mut NormalizationState) -> bool {
    ui.label(
        egui::RichText::new("Exposure Aid")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(2.0);
    ui.label(
        egui::RichText::new(
            "Shared with Step 2 — adjust temporarily to spot blemishes and sensor dust.",
        )
        .size(12.0)
        .weak(),
    );
    ui.add_space(6.0);
    gradient_slider(
        ui,
        "Exposure",
        &mut normalization.exposure_ev,
        EXPOSURE_MIN..=EXPOSURE_MAX,
        0.05,
        SliderFormat::ExposureEv,
        EXPOSURE_GRADIENT_STOPS,
    )
}

fn show_normalization_step(ui: &mut egui::Ui, normalization: &mut NormalizationState) -> bool {
    let mut changed = false;

    ui.label(
        egui::RichText::new("White Balance")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    changed |= gradient_slider(
        ui,
        "Temperature",
        &mut normalization.wb_temperature,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
        [
            egui::Color32::from_rgb(0x3B, 0x82, 0xD6),
            egui::Color32::from_rgb(0x7D, 0x80, 0x86),
            egui::Color32::from_rgb(0xE2, 0x9B, 0x38),
        ],
    );
    changed |= gradient_slider(
        ui,
        "Tint",
        &mut normalization.wb_tint,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
        [
            egui::Color32::from_rgb(0x3C, 0xA8, 0x5A),
            egui::Color32::from_rgb(0x80, 0x7C, 0x84),
            egui::Color32::from_rgb(0xC9, 0x4B, 0xB8),
        ],
    );

    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("Exposure & Tone")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    changed |= gradient_slider(
        ui,
        "Exposure",
        &mut normalization.exposure_ev,
        EXPOSURE_MIN..=EXPOSURE_MAX,
        0.05,
        SliderFormat::ExposureEv,
        EXPOSURE_GRADIENT_STOPS,
    );
    changed |= adjustment_slider(
        ui,
        "Contrast",
        &mut normalization.contrast,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Highlights",
        &mut normalization.highlights,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Shadows",
        &mut normalization.shadows,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Whites",
        &mut normalization.whites,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Blacks",
        &mut normalization.blacks,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("Presence")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    changed |= adjustment_slider(
        ui,
        "Texture",
        &mut normalization.texture,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Clarity",
        &mut normalization.clarity,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Dehaze",
        &mut normalization.dehaze,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    changed
}

fn show_color_grading_step(ui: &mut egui::Ui, color: &mut ColorGradingState) -> bool {
    let mut changed = false;

    ui.label(
        egui::RichText::new("Color")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    changed |= adjustment_slider(
        ui,
        "Vibrance",
        &mut color.vibrance,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Saturation",
        &mut color.saturation,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    changed
}

#[derive(Clone, Copy)]
enum SliderFormat {
    ExposureEv,
    Integer,
}

fn format_slider_value(value: f32, format: SliderFormat) -> String {
    match format {
        SliderFormat::ExposureEv => {
            if value.abs() < 0.005 {
                "0.00 EV".to_string()
            } else {
                format!("{value:+.2} EV")
            }
        }
        SliderFormat::Integer => {
            let rounded = value.round() as i32;
            if rounded == 0 {
                "0".to_string()
            } else {
                format!("{rounded:+}")
            }
        }
    }
}

fn parse_slider_input(text: &str, format: SliderFormat) -> Option<f64> {
    let trimmed = text.trim();
    let numeric = match format {
        SliderFormat::ExposureEv => trimmed
            .strip_suffix("EV")
            .or_else(|| trimmed.strip_suffix("ev"))
            .unwrap_or(trimmed)
            .trim(),
        SliderFormat::Integer => trimmed,
    };
    let parsed = numeric.parse::<f64>().ok()?;
    parsed.is_finite().then_some(parsed)
}

fn slider_header(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
) -> bool {
    let mut changed = false;
    let min = *range.start();
    let max = *range.end();

    ui.horizontal(|ui| {
        let label_response = ui
            .add(
                egui::Label::new(egui::RichText::new(label).size(SLIDER_LABEL_SIZE))
                    .sense(egui::Sense::click()),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Double-click to reset");
        if label_response.double_clicked() && *value != 0.0 {
            *value = 0.0;
            changed = true;
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let style = ui.style_mut();
            style.override_font_id = Some(egui::FontId::monospace(VALUE_FONT_SIZE));
            // Compact borderless numeric display; overrides the app-wide
            // button_padding so each header row stays tight and frameless.
            style.spacing.button_padding = egui::vec2(3.0, 0.0);
            style.spacing.interact_size = egui::vec2(36.0, 16.0);
            style.visuals.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
            style.visuals.widgets.inactive.bg_fill = egui::Color32::TRANSPARENT;
            style.visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
            style.visuals.widgets.hovered.bg_stroke = egui::Stroke::NONE;
            style.visuals.widgets.active.bg_stroke = egui::Stroke::NONE;
            let hover_tint = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 18);
            style.visuals.widgets.hovered.weak_bg_fill = hover_tint;
            style.visuals.widgets.hovered.bg_fill = hover_tint;

            let drag = egui::DragValue::new(value)
                .range(min..=max)
                .speed(f64::from(step))
                .update_while_editing(false)
                .custom_formatter(move |v, _| format_slider_value(v as f32, format))
                .custom_parser(move |text| parse_slider_input(text, format));
            let response = ui
                .add(drag)
                .on_hover_text("Click to type a value, or drag horizontally");
            if response.changed() {
                *value = snap_and_clamp(*value, min, max, step);
                changed = true;
            }
        });
    });
    changed
}

fn adjustment_slider(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
) -> bool {
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        changed |= slider_header(ui, label, value, range.clone(), step, format);
        ui.spacing_mut().slider_width = ui.available_width();
        let slider = egui::Slider::new(value, range)
            .step_by(f64::from(step))
            .clamping(egui::SliderClamping::Always)
            .show_value(false);
        if ui.add(slider).changed() {
            if *value == 0.0 {
                *value = 0.0;
            }
            changed = true;
        }
    });
    ui.add_space(3.0);

    changed
}

/// Custom slider with a 3-stop GPU-interpolated color gradient track
/// (left -> neutral center -> right) showing visually what the slider does.
fn gradient_slider(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
    stops: [egui::Color32; 3],
) -> bool {
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        changed |= slider_header(ui, label, value, range.clone(), step, format);

        let min = *range.start();
        let max = *range.end();
        let width = ui.available_width().max(48.0);
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(width, GRADIENT_INTERACT_HEIGHT),
            egui::Sense::click_and_drag(),
        );
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

        let track_left = rect.left() + GRADIENT_THUMB_RADIUS;
        let track_right = (rect.right() - GRADIENT_THUMB_RADIUS).max(track_left + 1.0);
        let track_rect = egui::Rect::from_min_max(
            egui::pos2(track_left, rect.center().y - GRADIENT_TRACK_HEIGHT * 0.5),
            egui::pos2(track_right, rect.center().y + GRADIENT_TRACK_HEIGHT * 0.5),
        );

        if response.double_clicked() {
            if *value != 0.0 {
                *value = 0.0;
                changed = true;
            }
        } else if response.dragged() || response.clicked() {
            if let Some(pointer) = response.interact_pointer_pos() {
                let fraction =
                    ((pointer.x - track_left) / (track_right - track_left)).clamp(0.0, 1.0);
                let snapped = fraction_to_value(fraction, min, max, step);
                if (snapped - *value).abs() > f32::EPSILON {
                    *value = snapped;
                    changed = true;
                }
            }
        }

        if response.has_focus() {
            let delta = ui.input(|input| {
                let left = input.key_pressed(egui::Key::ArrowLeft);
                let right = input.key_pressed(egui::Key::ArrowRight);
                match (left, right) {
                    (true, false) => -step,
                    (false, true) => step,
                    _ => 0.0,
                }
            });
            if delta != 0.0 {
                let next = snap_and_clamp(*value + delta, min, max, step);
                if (next - *value).abs() > f32::EPSILON {
                    *value = next;
                    changed = true;
                }
            }
        }

        let painter = ui.painter();
        paint_horizontal_gradient(painter, track_rect, stops);
        painter.rect_stroke(
            track_rect,
            2.0,
            egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 120)),
            egui::StrokeKind::Inside,
        );

        // Subtle neutral tick at 0.0.
        let zero_t = value_to_fraction(0.0, min, max);
        let zero_x = track_left + (track_right - track_left) * zero_t;
        painter.line_segment(
            [
                egui::pos2(zero_x, track_rect.top() - 2.0),
                egui::pos2(zero_x, track_rect.bottom() + 2.0),
            ],
            egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
        );

        // Draggable thumb.
        let t = value_to_fraction(*value, min, max);
        let thumb_center = egui::pos2(track_left + (track_right - track_left) * t, rect.center().y);
        let thumb_fill = if response.dragged() {
            egui::Color32::WHITE
        } else if response.hovered() {
            egui::Color32::from_rgb(0xEC, 0xEE, 0xF2)
        } else {
            egui::Color32::from_rgb(0xD4, 0xD7, 0xDE)
        };
        painter.circle(
            thumb_center,
            GRADIENT_THUMB_RADIUS,
            thumb_fill,
            egui::Stroke::new(1.5, egui::Color32::from_rgb(0x18, 0x1A, 0x1E)),
        );
    });

    ui.add_space(3.0);
    changed
}

fn paint_horizontal_gradient(
    painter: &egui::Painter,
    rect: egui::Rect,
    stops: [egui::Color32; 3],
) {
    let mut mesh = egui::epaint::Mesh::default();
    let mid_x = rect.center().x;
    let top = rect.top();
    let bottom = rect.bottom();
    let xs = [rect.left(), mid_x, rect.right()];

    for (&x, &color) in xs.iter().zip(stops.iter()) {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: egui::pos2(x, top),
            uv: egui::epaint::WHITE_UV,
            color,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: egui::pos2(x, bottom),
            uv: egui::epaint::WHITE_UV,
            color,
        });
    }
    // Two horizontal quads: [left..mid] and [mid..right].
    mesh.indices
        .extend_from_slice(&[0, 1, 2, 2, 1, 3, 2, 3, 4, 4, 3, 5]);
    painter.add(egui::Shape::mesh(mesh));
}

fn value_to_fraction(value: f32, min: f32, max: f32) -> f32 {
    let span = max - min;
    if span <= 0.0 {
        return 0.5;
    }
    ((value - min) / span).clamp(0.0, 1.0)
}

fn fraction_to_value(fraction: f32, min: f32, max: f32, step: f32) -> f32 {
    let raw = min + fraction.clamp(0.0, 1.0) * (max - min);
    snap_and_clamp(raw, min, max, step)
}

fn snap_and_clamp(raw: f32, min: f32, max: f32, step: f32) -> f32 {
    let stepped = if step > 0.0 {
        (raw / step).round() * step
    } else {
        raw
    };
    let clamped = stepped.clamp(min, max);
    // Normalize -0.0 to +0.0 so neutral checks stay exact.
    if clamped == 0.0 {
        0.0
    } else {
        clamped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_exposure_and_integer_slider_labels_cleanly() {
        assert_eq!(format_slider_value(0.0, SliderFormat::ExposureEv), "0.00 EV");
        assert_eq!(
            format_slider_value(-0.001, SliderFormat::ExposureEv),
            "0.00 EV"
        );
        assert_eq!(
            format_slider_value(1.25, SliderFormat::ExposureEv),
            "+1.25 EV"
        );
        assert_eq!(
            format_slider_value(-0.5, SliderFormat::ExposureEv),
            "-0.50 EV"
        );
        assert_eq!(format_slider_value(0.0, SliderFormat::Integer), "0");
        assert_eq!(format_slider_value(24.6, SliderFormat::Integer), "+25");
        assert_eq!(format_slider_value(-12.2, SliderFormat::Integer), "-12");
    }

    #[test]
    fn parses_manual_slider_inputs_with_optional_sign_and_ev_suffix() {
        assert_eq!(parse_slider_input("1.25", SliderFormat::ExposureEv), Some(1.25));
        assert_eq!(
            parse_slider_input("+1.25 EV", SliderFormat::ExposureEv),
            Some(1.25)
        );
        assert_eq!(
            parse_slider_input(" -0.50 ev ", SliderFormat::ExposureEv),
            Some(-0.5)
        );
        assert_eq!(parse_slider_input("0", SliderFormat::Integer), Some(0.0));
        assert_eq!(parse_slider_input("+35", SliderFormat::Integer), Some(35.0));
        assert_eq!(
            parse_slider_input("-40", SliderFormat::Integer),
            Some(-40.0)
        );
        assert_eq!(parse_slider_input("abc", SliderFormat::Integer), None);
        assert_eq!(parse_slider_input("NaN", SliderFormat::ExposureEv), None);
    }

    #[test]
    fn gradient_slider_maps_fractions_and_snaps_to_steps() {
        assert_eq!(value_to_fraction(0.0, -5.0, 5.0), 0.5);
        assert_eq!(value_to_fraction(-5.0, -5.0, 5.0), 0.0);
        assert_eq!(value_to_fraction(5.0, -5.0, 5.0), 1.0);

        assert_eq!(fraction_to_value(0.5, -5.0, 5.0, 0.05), 0.0);
        assert!((fraction_to_value(0.625, -5.0, 5.0, 0.05) - 1.25).abs() < 1e-5);
        assert_eq!(fraction_to_value(0.0, -100.0, 100.0, 1.0), -100.0);
        assert_eq!(fraction_to_value(1.0, -100.0, 100.0, 1.0), 100.0);
        assert_eq!(fraction_to_value(-0.5, -100.0, 100.0, 1.0), -100.0);
        assert_eq!(fraction_to_value(1.5, -100.0, 100.0, 1.0), 100.0);
    }

    #[test]
    fn reset_step_only_clears_owned_step_state() {
        let mut adjustments = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 1.25,
                contrast: 20.0,
                ..NormalizationState::default()
            },
            color: ColorGradingState {
                vibrance: 30.0,
                saturation: -15.0,
            },
        };

        reset_step(DevelopStep::ColorGrading, &mut adjustments);
        assert!(adjustments.color.is_neutral());
        assert_eq!(adjustments.normalization.exposure_ev, 1.25);
        assert_eq!(adjustments.normalization.contrast, 20.0);

        reset_step(DevelopStep::Technical, &mut adjustments);
        assert_eq!(adjustments.normalization.exposure_ev, 1.25);

        reset_step(DevelopStep::ExposureWb, &mut adjustments);
        assert!(adjustments.normalization.is_neutral());
        assert!(adjustments.is_neutral());
    }
}
