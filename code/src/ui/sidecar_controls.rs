//! Per-image rating controls.

use eframe::egui;

use crate::core::sidecar::ImageSidecar;

#[derive(Default)]
pub struct SidecarUiResult {
    pub changed: bool,
}

pub fn show(
    ui: &mut egui::Ui,
    sidecar: Option<&mut ImageSidecar>,
    loading: bool,
    error: Option<&str>,
    embedded_rating: Option<u8>,
) -> SidecarUiResult {
    ui.separator();
    ui.label(egui::RichText::new("Rating").small().strong());
    if loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Loading sidecar…");
        });
        return SidecarUiResult::default();
    }
    if let Some(error) = error {
        ui.colored_label(egui::Color32::LIGHT_RED, "Sidecar is read-only");
        ui.label(egui::RichText::new(error).weak().small());
        return SidecarUiResult::default();
    }
    let Some(sidecar) = sidecar else {
        ui.label(egui::RichText::new("Select an image to edit its rating.").weak());
        return SidecarUiResult::default();
    };

    let mut result = SidecarUiResult::default();
    let rating = sidecar
        .metadata
        .rating_override
        .unwrap_or_else(|| embedded_rating.unwrap_or(0));
    ui.horizontal(|ui| {
        // Compact, frameless stars: the app-wide button padding would
        // otherwise spread them out and draw button frames.
        ui.spacing_mut().button_padding = egui::vec2(2.0, 0.0);
        ui.spacing_mut().item_spacing.x = 0.0;

        ui.label("Rating");
        ui.add_space(6.0);
        for star in 1..=5 {
            let set = star <= rating;
            let color = if set {
                egui::Color32::from_rgb(0xE0, 0xB4, 0x00)
            } else {
                ui.visuals().weak_text_color()
            };
            let text = if set { "★" } else { "☆" };
            if ui
                .add(
                    egui::Button::new(egui::RichText::new(text).size(18.0).color(color))
                        .frame(false),
                )
                .on_hover_text(format!("Set {star} stars"))
                .clicked()
            {
                let _ = sidecar.set_rating_override(Some(star));
                result.changed = true;
            }
        }

        ui.add_space(6.0);
        let zero_color = if rating == 0 {
            ui.visuals().strong_text_color()
        } else {
            ui.visuals().weak_text_color()
        };
        if ui
            .add(
                egui::Button::new(egui::RichText::new("0").size(15.0).color(zero_color))
                    .frame(false),
            )
            .on_hover_text("Unrated")
            .clicked()
        {
            let _ = sidecar.set_rating_override(Some(0));
            result.changed = true;
        }
    });

    result
}
