//! The app header: application name (left), main-content tabs, and the
//! settings cog (right).
//!
//! Pure presentation: it renders from and mutates only the tab selection
//! and the settings-open flag; it never touches image or worker state.

use eframe::egui;

/// Which main-content mode the user selected: Library (thumbnail browser +
/// file metadata) or Develop (viewport + non-destructive RAW adjustments).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainTab {
    Library,
    Develop,
}

/// Renders the header row.
pub fn show(ui: &mut egui::Ui, active_tab: &mut MainTab, settings_open: &mut bool) {
    ui.horizontal_centered(|ui| {
        ui.add_space(4.0);
        ui.label(egui::RichText::new("LowLab").strong().size(16.0));
        ui.separator();

        let mut library = *active_tab == MainTab::Library;
        if ui.toggle_value(&mut library, "Library").changed() && library {
            *active_tab = MainTab::Library;
        }

        let mut develop = *active_tab == MainTab::Develop;
        if ui.toggle_value(&mut develop, "Develop").changed() && develop {
            *active_tab = MainTab::Develop;
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("⚙").on_hover_text("Settings").clicked() {
                *settings_open = !*settings_open;
            }
            ui.add_space(4.0);
        });
    });
}
