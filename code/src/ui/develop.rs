//! Develop adjustment sliders panel (right sidebar in the Develop tab).
//!
//! Pure presentation (AGENTS.md): mutates only the active edit's
//! `AdjustmentState` parameters and returns `DevelopUiResult::changed` so
//! `ui::app` can dispatch latest-wins worker renders and debounced sidecar
//! auto-saves. Never touches image buffers or performs image processing.

use std::ops::RangeInclusive;

use eframe::egui;

use crate::core::sidecar::{
    AdjustmentState, ImageSidecar, EXPOSURE_MAX, EXPOSURE_MIN, SLIDER_MAX, SLIDER_MIN,
};

const SECTION_HEADER_SIZE: f32 = 15.0;
const GROUP_HEADER_SIZE: f32 = 13.5;
const SLIDER_LABEL_SIZE: f32 = 13.5;
const VALUE_FONT_SIZE: f32 = 13.0;
const HEADER_ROW_MIN_HEIGHT: f32 = 24.0;

const GRADIENT_TRACK_HEIGHT: f32 = 8.0;
const GRADIENT_INTERACT_HEIGHT: f32 = 18.0;
const GRADIENT_THUMB_RADIUS: f32 = 6.5;

#[derive(Default)]
pub struct DevelopUiResult {
    pub changed: bool,
}

pub fn show(
    ui: &mut egui::Ui,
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
            egui::RichText::new("Adjustments")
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
            egui::RichText::new("Adjustments")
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
            egui::RichText::new("Adjustments")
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
            egui::RichText::new("Adjustments")
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        if !adjustments.is_neutral() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                if ui
                    .add(egui::Button::new(
                        egui::RichText::new("Reset all").size(12.5),
                    ))
                    .on_hover_text("Reset all adjustments to neutral")
                    .clicked()
                {
                    *adjustments = AdjustmentState::default();
                    changed = true;
                }
            });
        }
    });

    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("Light")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    changed |= gradient_slider(
        ui,
        "Exposure",
        &mut adjustments.exposure_ev,
        EXPOSURE_MIN..=EXPOSURE_MAX,
        0.05,
        SliderFormat::ExposureEv,
        [
            egui::Color32::from_rgb(0x1E, 0x1E, 0x24),
            egui::Color32::from_rgb(0x7C, 0x7C, 0x84),
            egui::Color32::from_rgb(0xF2, 0xF2, 0xF6),
        ],
    );
    changed |= adjustment_slider(
        ui,
        "Contrast",
        &mut adjustments.contrast,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Highlights",
        &mut adjustments.highlights,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Shadows",
        &mut adjustments.shadows,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Whites",
        &mut adjustments.whites,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Blacks",
        &mut adjustments.blacks,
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
        &mut adjustments.texture,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Clarity",
        &mut adjustments.clarity,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Dehaze",
        &mut adjustments.dehaze,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("Color")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    changed |= gradient_slider(
        ui,
        "Temperature",
        &mut adjustments.wb_temperature,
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
        &mut adjustments.wb_tint,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
        [
            egui::Color32::from_rgb(0x3C, 0xA8, 0x5A),
            egui::Color32::from_rgb(0x80, 0x7C, 0x84),
            egui::Color32::from_rgb(0xC9, 0x4B, 0xB8),
        ],
    );
    changed |= adjustment_slider(
        ui,
        "Vibrance",
        &mut adjustments.vibrance,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Saturation",
        &mut adjustments.saturation,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    DevelopUiResult { changed }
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
}
