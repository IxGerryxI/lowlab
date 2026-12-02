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
        ui.label(egui::RichText::new("Adjustments").small().strong());
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Adjustments are available for RAW files only.")
                .weak()
                .small(),
        );
        return DevelopUiResult::default();
    }

    if loading {
        ui.label(egui::RichText::new("Adjustments").small().strong());
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Loading sidecar…");
        });
        return DevelopUiResult::default();
    }

    if let Some(error) = error {
        ui.label(egui::RichText::new("Adjustments").small().strong());
        ui.add_space(4.0);
        ui.colored_label(egui::Color32::LIGHT_RED, "Sidecar is read-only");
        ui.label(egui::RichText::new(error).weak().small());
        return DevelopUiResult::default();
    }

    let Some(adjustments) = sidecar
        .and_then(ImageSidecar::active_edit_mut)
        .map(|edit| &mut edit.adjustments)
    else {
        ui.label(egui::RichText::new("Adjustments").small().strong());
        ui.add_space(4.0);
        ui.label(egui::RichText::new("Open a RAW image to develop.").weak());
        return DevelopUiResult::default();
    };

    let mut changed = false;

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Adjustments").small().strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
            let reset_enabled = !adjustments.is_neutral();
            if ui
                .add_enabled(
                    reset_enabled,
                    egui::Button::new(egui::RichText::new("Reset all").small()),
                )
                .on_hover_text("Reset all adjustments to neutral")
                .clicked()
            {
                *adjustments = AdjustmentState::default();
                changed = true;
            }
        });
    });

    ui.add_space(6.0);
    ui.label(egui::RichText::new("Light").small().weak().strong());
    ui.add_space(2.0);
    changed |= adjustment_slider(
        ui,
        "Exposure",
        &mut adjustments.exposure_ev,
        EXPOSURE_MIN..=EXPOSURE_MAX,
        0.05,
        SliderFormat::ExposureEv,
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
    ui.label(egui::RichText::new("Color").small().weak().strong());
    ui.add_space(2.0);
    changed |= adjustment_slider(
        ui,
        "Temperature",
        &mut adjustments.wb_temperature,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Tint",
        &mut adjustments.wb_tint,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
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

fn adjustment_slider(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f64,
    format: SliderFormat,
) -> bool {
    let mut changed = false;

    ui.horizontal(|ui| {
        let label_response = ui
            .add(egui::Label::new(egui::RichText::new(label).small()).sense(egui::Sense::click()))
            .on_hover_text("Double-click to reset");
        if label_response.double_clicked() && *value != 0.0 {
            *value = 0.0;
            changed = true;
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let value_text = format_slider_value(*value, format);
            let value_response = ui
                .add(
                    egui::Label::new(egui::RichText::new(value_text).small().monospace().weak())
                        .sense(egui::Sense::click()),
                )
                .on_hover_text("Double-click to reset");
            if value_response.double_clicked() && *value != 0.0 {
                *value = 0.0;
                changed = true;
            }
        });
    });

    ui.scope(|ui| {
        ui.spacing_mut().slider_width = ui.available_width();
        let slider = egui::Slider::new(value, range)
            .step_by(step)
            .clamping(egui::SliderClamping::Always)
            .show_value(false);
        if ui.add(slider).changed() {
            // Normalize -0.0 to 0.0 so neutral checks stay exact.
            if *value == 0.0 {
                *value = 0.0;
            }
            changed = true;
        }
    });
    ui.add_space(4.0);

    changed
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
}
