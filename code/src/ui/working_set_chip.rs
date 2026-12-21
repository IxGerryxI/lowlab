//! Reusable Working Set chip (`source · filter · X/Y [× Clear]`) and
//! empty-Working-Set recovery screens shared across `Cull`, `Develop`, and
//! `Export`.
//!
//! Pure presentation (AGENTS.md): consumes a `WorkingSetSummary` snapshot and
//! emits UI commands for the shell to dispatch.

use eframe::egui;

use crate::ui::header::Stage;

/// Snapshot of the active Library Source, active filters, and resulting
/// Working Set counts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkingSetSummary {
    /// Short label for the active Library Source (folder basename or
    /// `"Recently Imported"`), or `None` when no source is selected.
    pub source_label: Option<String>,
    /// Full path tooltip when the source is a folder.
    pub source_tooltip: Option<String>,
    /// Compact summary of active Library filters (e.g. `"Unflagged · Edited"`),
    /// or `None` when unfiltered.
    pub filter_summary: Option<String>,
    /// Number of importable images currently in the Working Set (after filters).
    pub visible_count: usize,
    /// Total importable images in the active Library Source (before filters).
    pub total_count: usize,
    /// True while the Library source is still scanning or reading metadata.
    pub is_loading: bool,
    /// True when the active Library Source is the Recent Import Session.
    pub is_recent_imports: bool,
    /// True when the active Library Source is a user Collection.
    pub is_collection: bool,
}

impl WorkingSetSummary {
    pub fn has_filters(&self) -> bool {
        self.filter_summary.is_some()
    }

    /// Formats the chip body (`source · filter · X/Y` when filtered, or
    /// `source · Y photos` when unfiltered).
    pub fn chip_text(&self) -> Option<String> {
        let source = self.source_label.as_deref()?;
        if let Some(filter) = self.filter_summary.as_deref() {
            Some(format!(
                "{source} · {filter} · {}/{}",
                self.visible_count, self.total_count
            ))
        } else {
            let noun = if self.total_count == 1 {
                "photo"
            } else {
                "photos"
            };
            Some(format!("{source} · {} {noun}", self.total_count))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkingSetChipAction {
    ClearFilters,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyRecoveryAction {
    ClearFilters,
    GoToLibrary,
    OpenImport,
    BrowseOtherFolders,
}

/// Renders a compact inline Working Set chip (`source · filter · X/Y [× Clear]`).
/// Returns `Some(WorkingSetChipAction::ClearFilters)` if `[× Clear]` is clicked.
pub fn show_chip(
    ui: &mut egui::Ui,
    summary: &WorkingSetSummary,
) -> Option<WorkingSetChipAction> {
    let text = summary.chip_text()?;
    let mut action = None;

    let visuals = ui.visuals().clone();
    let (fill, stroke) = if summary.has_filters() {
        (
            visuals.selection.bg_fill.gamma_multiply(0.45),
            egui::Stroke::new(1.0, visuals.selection.stroke.color.gamma_multiply(0.7)),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.noninteractive.bg_stroke,
        )
    };

    egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let mut label = ui.add(
                    egui::Label::new(egui::RichText::new(&text).small())
                        .truncate(),
                );
                if let Some(tooltip) = summary.source_tooltip.as_deref() {
                    label = label.on_hover_text(format!("{tooltip}\n{text}"));
                } else {
                    label = label.on_hover_text(&text);
                }
                let _ = label;

                if summary.has_filters() {
                    let prev_pad = ui.spacing().button_padding;
                    ui.spacing_mut().button_padding = egui::vec2(5.0, 1.0);
                    let clear = ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("× Clear")
                                    .small()
                                    .color(visuals.strong_text_color()),
                            )
                            .frame(false),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Clear active Working Set filters");
                    ui.spacing_mut().button_padding = prev_pad;
                    if clear.clicked() {
                        action = Some(WorkingSetChipAction::ClearFilters);
                    }
                }
            });
        });

    action
}

/// Renders a centered stage-aware recovery screen when the Working Set has no
/// photos to work on.
pub fn show_empty_recovery(
    ui: &mut egui::Ui,
    stage: Stage,
    summary: &WorkingSetSummary,
) -> Option<EmptyRecoveryAction> {
    let mut action = None;

    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.28).max(32.0));

        if summary.is_loading {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading Working Set…");
            });
            return;
        }

        let (heading, detail, show_clear) = if summary.total_count > 0 && summary.has_filters() {
            let filters = summary.filter_summary.as_deref().unwrap_or("active filters");
            let source = summary.source_label.as_deref().unwrap_or("the active source");
            (
                "No photos match the active filters".to_string(),
                format!(
                    "Filters ({filters}) hide all {} photos in {source}.",
                    summary.total_count
                ),
                true,
            )
        } else if summary.source_label.is_none() {
            let title = match stage {
                Stage::Cull => "No photos to cull",
                Stage::Gps => "No photos to geotag",
                Stage::Develop => "No photo open in Develop",
                Stage::Export => "No photos selected for Export",
                Stage::Import => "No photos in Working Set",
            };
            let hint = if stage == Stage::Cull {
                "Select a folder in the sidebar or import photos to build a Working Set."
            } else {
                "Select a folder in Library or import photos to build a Working Set."
            };
            (title.to_string(), hint.to_string(), false)
        } else if summary.is_recent_imports {
            let hint = if stage == Stage::Cull {
                "Import photos from a drive or select a folder in the sidebar."
            } else {
                "Import photos from a drive or select a folder in Library."
            };
            ("No recently imported photos".to_string(), hint.to_string(), false)
        } else if summary.is_collection {
            let source = summary.source_label.as_deref().unwrap_or("This Collection");
            (
                format!("{source} has no images"),
                "Add photos to this Collection from Library.".to_string(),
                false,
            )
        } else {
            let source = summary.source_label.as_deref().unwrap_or("This folder");
            let hint = if stage == Stage::Cull {
                "Choose another folder in the sidebar or import photos."
            } else {
                "Choose another folder in Library or import photos."
            };
            (format!("{source} has no images"), hint.to_string(), false)
        };

        ui.label(egui::RichText::new(heading).strong().size(18.0));
        ui.add_space(6.0);
        ui.label(egui::RichText::new(detail).weak());
        ui.add_space(16.0);

        ui.horizontal(|ui| {
            // Estimate button row width to keep buttons visually centered.
            let button_count = if show_clear {
                2 + usize::from(stage == Stage::Export)
            } else {
                2
            };
            let est_width = button_count as f32 * 145.0;
            let pad = ((ui.available_width() - est_width) * 0.5).max(0.0);
            ui.add_space(pad);

            if show_clear
                && ui
                    .button("Clear filters")
                    .on_hover_text("Reset all Library filters to restore the full folder")
                    .clicked()
            {
                action = Some(EmptyRecoveryAction::ClearFilters);
            }
            if ui
                .button("Go to Library")
                .on_hover_text("Switch to Library to select a folder or adjust filters")
                .clicked()
            {
                action = Some(EmptyRecoveryAction::GoToLibrary);
            }
            if stage == Stage::Export {
                if ui
                    .button("Browse other folders…")
                    .on_hover_text("Open the multi-folder Export picker directly")
                    .clicked()
                {
                    action = Some(EmptyRecoveryAction::BrowseOtherFolders);
                }
            } else if !show_clear
                && ui
                    .button("Import photos")
                    .on_hover_text("Import photos from a mounted drive")
                    .clicked()
            {
                action = Some(EmptyRecoveryAction::OpenImport);
            }
        });
    });

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chip_text_formats_filtered_unfiltered_and_empty_source_cases() {
        let none = WorkingSetSummary::default();
        assert_eq!(none.chip_text(), None);

        let single = WorkingSetSummary {
            source_label: Some("Iceland".to_string()),
            visible_count: 1,
            total_count: 1,
            ..WorkingSetSummary::default()
        };
        assert_eq!(single.chip_text().as_deref(), Some("Iceland · 1 photo"));

        let unfiltered = WorkingSetSummary {
            source_label: Some("Iceland".to_string()),
            visible_count: 48,
            total_count: 48,
            ..WorkingSetSummary::default()
        };
        assert_eq!(
            unfiltered.chip_text().as_deref(),
            Some("Iceland · 48 photos")
        );

        let filtered = WorkingSetSummary {
            source_label: Some("Iceland".to_string()),
            filter_summary: Some("Unflagged".to_string()),
            visible_count: 12,
            total_count: 48,
            ..WorkingSetSummary::default()
        };
        assert_eq!(
            filtered.chip_text().as_deref(),
            Some("Iceland · Unflagged · 12/48")
        );
    }
}
