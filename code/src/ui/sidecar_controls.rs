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
    ui.label(egui::RichText::new("Rating").size(15.0).strong());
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

        let label_response = ui
            .add(
                egui::Label::new(egui::RichText::new("Rating").size(13.5))
                    .sense(egui::Sense::click()),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Double-click to clear rating");
        if label_response.double_clicked() {
            let _ = sidecar.set_rating_override(Some(0));
            result.changed = true;
        }
        ui.add_space(6.0);
        for star in 1..=5 {
            let set = star <= rating;
            let color = if set {
                egui::Color32::from_rgb(0xE0, 0xB4, 0x00)
            } else {
                ui.visuals().weak_text_color()
            };
            let text = if set { "★" } else { "☆" };
            let tooltip = if star == 1 {
                "Set 1 star (double-click to clear)".to_string()
            } else {
                format!("Set {star} stars (double-click to clear)")
            };
            let response = ui
                .add(
                    egui::Button::new(egui::RichText::new(text).size(18.0).color(color))
                        .frame(false),
                )
                .on_hover_text(tooltip);
            if apply_star_interaction(
                sidecar,
                star,
                response.clicked(),
                response.double_clicked(),
            ) {
                result.changed = true;
            }
        }
    });

    result
}

fn apply_star_interaction(
    sidecar: &mut ImageSidecar,
    star: u8,
    clicked: bool,
    double_clicked: bool,
) -> bool {
    if double_clicked {
        let _ = sidecar.set_rating_override(Some(0));
        return true;
    }
    if clicked {
        let _ = sidecar.set_rating_override(Some(star));
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_click_sets_star_and_double_click_clears_rating() {
        let mut sidecar = ImageSidecar::new();
        assert!(!apply_star_interaction(&mut sidecar, 4, false, false));
        assert_eq!(sidecar.metadata.rating_override, None);

        assert!(apply_star_interaction(&mut sidecar, 4, true, false));
        assert_eq!(sidecar.metadata.rating_override, Some(4));

        // On the second click of a double-click egui reports both clicked and double_clicked.
        assert!(apply_star_interaction(&mut sidecar, 4, true, true));
        assert_eq!(sidecar.metadata.rating_override, Some(0));
    }
}
