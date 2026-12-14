//! The app header: sidebar toggle + application name (left), directional
//! workflow rail (`[ Library ] │ Import › Cull › GPS › Develop › Export`),
//! live background job progress on stage tabs, and the settings cog (right).
//!
//! Pure presentation (AGENTS.md): emits `HeaderOutcome` commands and never
//! touches image buffers or worker state.

use eframe::egui;

use crate::ui::icons;

/// One of the five top-level workflow workspaces arranged in natural order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Import,
    Cull,
    Gps,
    Develop,
    Export,
}

impl Stage {
    pub const ALL: [Self; 5] = [
        Self::Import,
        Self::Cull,
        Self::Gps,
        Self::Develop,
        Self::Export,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Import => "Import",
            Self::Cull => "Cull",
            Self::Gps => "GPS",
            Self::Develop => "Develop",
            Self::Export => "Export",
        }
    }

    pub const fn is_enabled(self) -> bool {
        let _ = self;
        true
    }

    pub const fn tooltip(self) -> &'static str {
        match self {
            Self::Import => "Import photos from mounted drives (Ctrl+1)",
            Self::Cull => "Cull Working Set with flags & trash review (Ctrl+2)",
            Self::Gps => "Geotag photos on map or with GPX track (Ctrl+3)",
            Self::Develop => "Develop RAW photos in 5 steps (Ctrl+4)",
            Self::Export => "Export sRGB JPEGs (Ctrl+5)",
        }
    }

    const fn running_verb(self) -> &'static str {
        match self {
            Self::Import => "Importing",
            Self::Export => "Exporting",
            Self::Cull | Self::Gps | Self::Develop => "Working",
        }
    }
}

/// Top-level shell location: either the Library workbench or one of the five
/// workflow stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workspace {
    Library,
    Stage(Stage),
}

/// Live background job progress rendered inside a stage header tab (`Export`
/// or a background-switched `Import`).
#[derive(Clone, Copy, Debug)]
pub struct HeaderJobProgress<'a> {
    pub done: usize,
    pub total: usize,
    pub current_file: &'a str,
}

/// Commands emitted by the header bar on a frame.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeaderOutcome {
    pub select_workspace: Option<Workspace>,
    pub toggle_left_sidebar: bool,
    pub toggle_settings: bool,
}

/// Maps `Ctrl+0..5` keys to their target workspace.
pub fn workspace_for_shortcut(key: egui::Key) -> Option<Workspace> {
    match key {
        egui::Key::Num0 => Some(Workspace::Library),
        egui::Key::Num1 => Some(Workspace::Stage(Stage::Import)),
        egui::Key::Num2 => Some(Workspace::Stage(Stage::Cull)),
        egui::Key::Num3 => Some(Workspace::Stage(Stage::Gps)),
        egui::Key::Num4 => Some(Workspace::Stage(Stage::Develop)),
        egui::Key::Num5 => Some(Workspace::Stage(Stage::Export)),
        _ => None,
    }
}

/// Evaluates `Ctrl+0..5` global navigation shortcuts, suppressed while a modal
/// is open or a text widget holds keyboard focus.
pub fn shortcut_workspace(ctx: &egui::Context, modal_open: bool) -> Option<Workspace> {
    if modal_open || ctx.egui_wants_keyboard_input() {
        return None;
    }
    ctx.input(|input| {
        if !input.modifiers.command || input.modifiers.shift || input.modifiers.alt {
            return None;
        }
        for key in [
            egui::Key::Num0,
            egui::Key::Num1,
            egui::Key::Num2,
            egui::Key::Num3,
            egui::Key::Num4,
            egui::Key::Num5,
        ] {
            if input.key_pressed(key) {
                return workspace_for_shortcut(key);
            }
        }
        None
    })
}

/// Renders the header row:
/// `[ ◧ ] LowLab │ [ Library ] │ Import › Cull › GPS › Develop › Export ... [ ⚙ ]`
pub fn show(
    ui: &mut egui::Ui,
    active_workspace: Workspace,
    left_sidebar_open: bool,
    import_progress: Option<HeaderJobProgress<'_>>,
    export_progress: Option<HeaderJobProgress<'_>>,
) -> HeaderOutcome {
    let mut outcome = HeaderOutcome::default();

    ui.horizontal_centered(|ui| {
        ui.add_space(4.0);
        let sidebar_tooltip = match (active_workspace, left_sidebar_open) {
            (Workspace::Stage(Stage::Import), true) => "Hide Mounted Drives",
            (Workspace::Stage(Stage::Import), false) => "Show Mounted Drives",
            (Workspace::Stage(Stage::Export), true) => "Hide Export scope",
            (Workspace::Stage(Stage::Export), false) => "Show Export scope",
            (_, true) => "Hide Folders sidebar",
            (_, false) => "Show Folders sidebar",
        };
        if icons::sidebar_toggle_button(ui, left_sidebar_open, sidebar_tooltip).clicked() {
            outcome.toggle_left_sidebar = true;
        }
        ui.add_space(2.0);
        ui.label(egui::RichText::new("LowLab").strong().size(16.0));
        ui.separator();

        // Anchored Library workbench tab.
        let library_active = active_workspace == Workspace::Library;
        if header_tab(
            ui,
            "Library",
            library_active,
            true,
            None,
            None,
            "Library workbench (Ctrl+0)",
        ) {
            outcome.select_workspace = Some(Workspace::Library);
        }

        // Distinct divider separating Library from the directional stage rail.
        ui.add_space(2.0);
        ui.separator();
        ui.add_space(2.0);

        for (index, &stage) in Stage::ALL.iter().enumerate() {
            if index > 0 {
                ui.label(
                    egui::RichText::new("›")
                        .size(15.0)
                        .color(ui.visuals().weak_text_color()),
                );
            }
            let is_active = active_workspace == Workspace::Stage(stage);
            let progress = match stage {
                Stage::Import => import_progress,
                Stage::Export => export_progress,
                Stage::Cull | Stage::Gps | Stage::Develop => None,
            };
            if header_tab(
                ui,
                stage.label(),
                is_active,
                stage.is_enabled(),
                progress,
                Some(stage.running_verb()),
                stage.tooltip(),
            ) {
                outcome.select_workspace = Some(Workspace::Stage(stage));
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("⚙").on_hover_text("Settings").clicked() {
                outcome.toggle_settings = true;
            }
            ui.add_space(4.0);
        });
    });

    outcome
}

/// Renders one header tab button, optionally displaying an integrated live
/// progress bar when a background job (`Import` or `Export`) is active.
fn header_tab(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    enabled: bool,
    progress: Option<HeaderJobProgress<'_>>,
    running_verb: Option<&str>,
    default_tooltip: &str,
) -> bool {
    let display_text = match progress {
        Some(job) => format!("{label} {}/{}", job.done, job.total),
        None => label.to_string(),
    };
    let font_id = egui::TextStyle::Button.resolve(ui.style());
    let text_galley = ui
        .painter()
        .layout_no_wrap(display_text, font_id, egui::Color32::WHITE);
    let pad_x = 12.0;
    let height = 28.0;
    let size = egui::vec2((text_galley.size().x + pad_x * 2.0).max(58.0), height);

    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(size, sense);
    if enabled {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }

    let tooltip = match progress {
        Some(job) => {
            let verb = running_verb.unwrap_or("Running");
            if job.current_file.is_empty() {
                format!("{verb} {}/{}", job.done, job.total)
            } else {
                format!("{verb} {}/{} — {}", job.done, job.total, job.current_file)
            }
        }
        None => default_tooltip.to_string(),
    };
    response = response.on_hover_text(tooltip);

    let visuals = ui.visuals();
    let corner_radius = visuals.widgets.inactive.corner_radius;
    let (bg_fill, stroke, text_color) = if !enabled {
        (
            egui::Color32::TRANSPARENT,
            egui::Stroke::NONE,
            visuals.weak_text_color().gamma_multiply(0.75),
        )
    } else if active {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.hovered.bg_stroke,
            visuals.strong_text_color(),
        )
    } else if progress.is_some() {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    } else {
        (
            egui::Color32::TRANSPARENT,
            egui::Stroke::NONE,
            visuals.text_color(),
        )
    };

    let painter = ui.painter();
    if bg_fill != egui::Color32::TRANSPARENT {
        painter.rect_filled(rect, corner_radius, bg_fill);
    }

    if let Some(job) = progress {
        let fraction = (job.done as f32 / job.total.max(1) as f32).clamp(0.0, 1.0);
        let inner = rect.shrink(1.0);
        if fraction > 0.0 && inner.width() > 0.0 && inner.height() > 0.0 {
            let fill_rect = egui::Rect::from_min_max(
                inner.min,
                egui::pos2(inner.min.x + inner.width() * fraction, inner.max.y),
            );
            let progress_color = if active {
                visuals.selection.stroke.color.gamma_multiply(0.35)
            } else {
                visuals.selection.bg_fill.gamma_multiply(0.85)
            };
            painter
                .with_clip_rect(inner)
                .rect_filled(fill_rect, corner_radius, progress_color);
        }
    }

    if stroke != egui::Stroke::NONE {
        painter.rect_stroke(rect, corner_radius, stroke, egui::StrokeKind::Inside);
    }

    let text_pos = egui::pos2(
        rect.center().x - text_galley.size().x * 0.5,
        rect.center().y - text_galley.size().y * 0.5,
    );
    painter.galley(text_pos, text_galley, text_color);

    enabled && response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_follow_natural_workflow_order_with_all_stages_enabled() {
        let labels: Vec<&str> = Stage::ALL.iter().map(|stage| stage.label()).collect();
        assert_eq!(labels, vec!["Import", "Cull", "GPS", "Develop", "Export"]);
        assert!(Stage::Import.is_enabled());
        assert!(Stage::Cull.is_enabled());
        assert!(Stage::Gps.is_enabled());
        assert!(Stage::Gps.tooltip().contains("Ctrl+3"));
        assert!(Stage::Develop.is_enabled());
        assert!(Stage::Export.is_enabled());
    }

    #[test]
    fn shortcuts_map_ctrl_0_through_5() {
        assert_eq!(
            workspace_for_shortcut(egui::Key::Num0),
            Some(Workspace::Library)
        );
        assert_eq!(
            workspace_for_shortcut(egui::Key::Num1),
            Some(Workspace::Stage(Stage::Import))
        );
        assert_eq!(
            workspace_for_shortcut(egui::Key::Num2),
            Some(Workspace::Stage(Stage::Cull))
        );
        assert_eq!(
            workspace_for_shortcut(egui::Key::Num3),
            Some(Workspace::Stage(Stage::Gps))
        );
        assert_eq!(
            workspace_for_shortcut(egui::Key::Num4),
            Some(Workspace::Stage(Stage::Develop))
        );
        assert_eq!(
            workspace_for_shortcut(egui::Key::Num5),
            Some(Workspace::Stage(Stage::Export))
        );
        assert_eq!(workspace_for_shortcut(egui::Key::Num6), None);
    }
}
