//! 5-step Develop workflow model and horizontal chevron bar (above the Develop
//! viewport).
//!
//! Pure presentation (AGENTS.md): tracks step metadata and renders clickable
//! interlocking chevrons using `egui::Painter` meshes; never touches image
//! buffers or worker state.

use eframe::egui;

use crate::core::settings::PersistedDevelopStep;
use crate::core::sidecar::AdjustmentState;

/// Vertical height reserved for the 5-chevron workflow bar.
pub const WORKFLOW_BAR_HEIGHT: f32 = 30.0;

const CHEVRON_TIP_WIDTH: f32 = 10.0;
const CHEVRON_GAP: f32 = 3.0;
/// Below this per-chevron width, switch from full labels to compact labels so
/// text stays legible without clipping.
const COMPACT_LABEL_THRESHOLD: f32 = 152.0;

/// The five ordered Develop workflow stages.
/// Navigation is non-linear; the pipeline always executes in strict `1 -> 5`
/// order regardless of which step is currently viewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevelopStep {
    Technical,
    ExposureWb,
    ColorGrading,
    Masks,
    Effects,
}

impl DevelopStep {
    pub const ALL: [Self; 5] = [
        Self::Technical,
        Self::ExposureWb,
        Self::ColorGrading,
        Self::Masks,
        Self::Effects,
    ];

    /// Default landing step in Develop (Step 1: Technical Corrections).
    #[allow(dead_code)]
    pub const DEFAULT_ACTIVE: Self = Self::Technical;

    pub const fn from_persisted(step: PersistedDevelopStep) -> Self {
        match step {
            PersistedDevelopStep::Technical => Self::Technical,
            PersistedDevelopStep::ExposureWb => Self::ExposureWb,
            PersistedDevelopStep::ColorGrading => Self::ColorGrading,
            PersistedDevelopStep::Masks => Self::Masks,
            PersistedDevelopStep::Effects => Self::Effects,
        }
    }

    pub const fn to_persisted(self) -> PersistedDevelopStep {
        match self {
            Self::Technical => PersistedDevelopStep::Technical,
            Self::ExposureWb => PersistedDevelopStep::ExposureWb,
            Self::ColorGrading => PersistedDevelopStep::ColorGrading,
            Self::Masks => PersistedDevelopStep::Masks,
            Self::Effects => PersistedDevelopStep::Effects,
        }
    }

    pub const fn number(self) -> u8 {
        match self {
            Self::Technical => 1,
            Self::ExposureWb => 2,
            Self::ColorGrading => 3,
            Self::Masks => 4,
            Self::Effects => 5,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Technical => "1. Technical",
            Self::ExposureWb => "2. Exposure & WB",
            Self::ColorGrading => "3. Color Grading",
            Self::Masks => "4. Masks",
            Self::Effects => "5. Effects",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Technical => "1. Tech",
            Self::ExposureWb => "2. Exposure",
            Self::ColorGrading => "3. Color",
            Self::Masks => "4. Masks",
            Self::Effects => "5. Effects",
        }
    }

    pub const fn heading(self) -> &'static str {
        match self {
            Self::Technical => "1. Technical Corrections",
            Self::ExposureWb => "2. Exposure & White Balance",
            Self::ColorGrading => "3. Color Grading",
            Self::Masks => "4. Local Adjustments",
            Self::Effects => "5. Output Effects",
        }
    }

    pub const fn is_enabled(self) -> bool {
        match self {
            Self::Technical
            | Self::ExposureWb
            | Self::ColorGrading
            | Self::Masks
            | Self::Effects => true,
        }
    }

    pub const fn tooltip(self) -> &'static str {
        match self {
            Self::Technical => "Lens Corrections, Crop & Straighten, and Sensor Dust Removal",
            Self::ExposureWb => "Global Exposure, White Balance, Full-Spectrum Profile & Presence",
            Self::ColorGrading => "Presets, Channel Mixer, HSL, Split Toning & Tone Curves",
            Self::Masks => "Local Adjustments — Linear/Radial Gradients, Brush & Luminance Masks",
            Self::Effects => "Sharpening & Masking, Film Grain, and Creative Vignette",
        }
    }

    /// True when the step itself owns non-neutral parameters (including frozen
    /// preset contributions for Steps 3 and 5).
    /// Step 1's linked Exposure aid belongs to Step 2 (`normalization`), so
    /// Step 1 tracks `adjustments.technical` exclusively.
    pub fn has_edits(self, adjustments: &AdjustmentState) -> bool {
        match self {
            Self::Technical => !adjustments.technical.is_neutral(),
            Self::ExposureWb => !adjustments.normalization.is_neutral(),
            Self::ColorGrading => {
                !adjustments.color.is_neutral()
                    || adjustments
                        .preset
                        .as_ref()
                        .is_some_and(|p| !p.color.is_neutral())
            }
            Self::Masks => !adjustments.masks.is_neutral(),
            Self::Effects => {
                !adjustments.effects.is_neutral()
                    || adjustments
                        .preset
                        .as_ref()
                        .is_some_and(|p| !p.effects.is_neutral())
            }
        }
    }

    pub fn prev_enabled(self) -> Option<Self> {
        let index = Self::ALL.iter().position(|&step| step == self)?;
        Self::ALL[..index]
            .iter()
            .rev()
            .copied()
            .find(|step| step.is_enabled())
    }

    pub fn next_enabled(self) -> Option<Self> {
        let index = Self::ALL.iter().position(|&step| step == self)?;
        Self::ALL[index + 1..]
            .iter()
            .copied()
            .find(|step| step.is_enabled())
    }
}

/// Renders the horizontal 5-chevron Develop workflow bar.
/// Mutates `active_step` when an enabled chevron is clicked.
pub fn show(
    ui: &mut egui::Ui,
    active_step: &mut DevelopStep,
    adjustments: Option<&AdjustmentState>,
    is_raw: bool,
) {
    let total_width = ui.available_width().max(260.0);
    let (bar_rect, _) = ui.allocate_exact_size(
        egui::vec2(total_width, WORKFLOW_BAR_HEIGHT),
        egui::Sense::hover(),
    );

    let count = DevelopStep::ALL.len() as f32;
    let tip = CHEVRON_TIP_WIDTH.min((total_width / count) * 0.25);
    let slot_w = (total_width - tip) / count;
    let use_compact = slot_w < COMPACT_LABEL_THRESHOLD;

    let painter = ui.painter();
    let visuals = ui.visuals().clone();

    for (index, &step) in DevelopStep::ALL.iter().enumerate() {
        let x0 = bar_rect.left() + index as f32 * slot_w;
        let is_first = index == 0;
        let is_last = index + 1 == DevelopStep::ALL.len();
        let x1 = if is_last {
            bar_rect.right() - tip
        } else {
            x0 + slot_w - CHEVRON_GAP
        };

        let interactive = is_raw && step.is_enabled();
        let is_active = is_raw && *active_step == step;
        let has_edits = interactive && adjustments.is_some_and(|adj| step.has_edits(adj));

        // Non-overlapping hit rectangle aligned to each chevron's body.
        let hit_left = if is_first { x0 } else { x0 + tip * 0.5 };
        let hit_right = x1 + tip * 0.5;
        let hit_rect = egui::Rect::from_min_max(
            egui::pos2(hit_left, bar_rect.top()),
            egui::pos2(hit_right, bar_rect.bottom()),
        );
        let sense = if interactive {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let mut response = ui.interact(
            hit_rect,
            ui.id().with(("workflow-step", step.number())),
            sense,
        );
        if interactive {
            response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        let tooltip = if !is_raw {
            "Develop workflow is available for RAW files only"
        } else {
            step.tooltip()
        };
        response = response.on_hover_text(tooltip);

        if interactive && response.clicked() {
            *active_step = step;
        }

        let (fill, stroke, text_color) = chevron_colors(
            &visuals,
            is_active,
            interactive,
            response.hovered(),
        );
        paint_chevron(
            painter,
            x0,
            x1,
            bar_rect.top(),
            bar_rect.bottom(),
            tip,
            is_first,
            fill,
            stroke,
        );

        let label = if use_compact {
            step.short_label()
        } else {
            step.label()
        };
        let center_x = if is_first {
            (x0 + x1) * 0.5 + tip * 0.25
        } else {
            (x0 + x1) * 0.5 + tip * 0.65
        };
        let center = egui::pos2(center_x, bar_rect.center().y);
        let font = egui::FontId::proportional(if is_active { 12.5 } else { 12.0 });
        let galley = painter.layout_no_wrap(label.to_string(), font, text_color);
        let text_pos = egui::pos2(
            center.x - galley.size().x * 0.5,
            center.y - galley.size().y * 0.5,
        );
        if has_edits {
            let dot_center = egui::pos2(
                text_pos.x + galley.size().x + 6.0,
                center.y,
            );
            let dot_color = if is_active {
                egui::Color32::from_rgb(0xF5, 0xC8, 0x5B)
            } else {
                egui::Color32::from_rgb(0x6D, 0xB3, 0xF2)
            };
            painter.circle_filled(dot_center, 2.75, dot_color);
        }
        painter.galley(text_pos, galley, text_color);
    }
}

fn chevron_colors(
    visuals: &egui::Visuals,
    is_active: bool,
    interactive: bool,
    hovered: bool,
) -> (egui::Color32, egui::Stroke, egui::Color32) {
    if is_active {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.25, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else if interactive && hovered {
        (
            visuals.widgets.hovered.bg_fill,
            egui::Stroke::new(1.0, visuals.widgets.hovered.bg_stroke.color),
            visuals.strong_text_color(),
        )
    } else if interactive {
        (
            visuals.widgets.inactive.bg_fill,
            egui::Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color),
            visuals.text_color(),
        )
    } else {
        (
            egui::Color32::from_rgb(0x1C, 0x1D, 0x21),
            egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
            visuals.weak_text_color(),
        )
    }
}

/// Paints a single chevron with a 2-quad `Mesh` (avoids concave polygon
/// triangulation issues on notched left edges) plus a crisp perimeter outline.
#[allow(clippy::too_many_arguments)]
fn paint_chevron(
    painter: &egui::Painter,
    x0: f32,
    x1: f32,
    top: f32,
    bottom: f32,
    tip: f32,
    is_first: bool,
    fill: egui::Color32,
    stroke: egui::Stroke,
) {
    let mid_y = (top + bottom) * 0.5;
    let left_top = egui::pos2(x0, top);
    let right_top = egui::pos2(x1, top);
    let tip_right = egui::pos2(x1 + tip, mid_y);
    let right_bottom = egui::pos2(x1, bottom);
    let left_bottom = egui::pos2(x0, bottom);
    let notch_mid = egui::pos2(if is_first { x0 } else { x0 + tip }, mid_y);

    let mut mesh = egui::epaint::Mesh::default();
    for pos in [
        left_top,     // 0
        right_top,    // 1
        tip_right,    // 2
        right_bottom, // 3
        left_bottom,  // 4
        notch_mid,    // 5
    ] {
        mesh.vertices.push(egui::epaint::Vertex {
            pos,
            uv: egui::epaint::WHITE_UV,
            color: fill,
        });
    }
    // Top quad (0, 1, 2, 5) + bottom quad (5, 2, 3, 4).
    mesh.indices
        .extend_from_slice(&[0, 1, 2, 0, 2, 5, 5, 2, 3, 5, 3, 4]);
    painter.add(egui::Shape::mesh(mesh));

    let outline = if is_first {
        vec![left_top, right_top, tip_right, right_bottom, left_bottom]
    } else {
        vec![
            left_top,
            right_top,
            tip_right,
            right_bottom,
            left_bottom,
            notch_mid,
        ]
    };
    painter.add(egui::Shape::closed_line(outline, stroke));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::sidecar::{ColorGradingState, NormalizationState};

    #[test]
    fn workflow_steps_are_ordered_one_through_five() {
        let numbers: Vec<u8> = DevelopStep::ALL.iter().map(|s| s.number()).collect();
        assert_eq!(numbers, vec![1, 2, 3, 4, 5]);
        assert_eq!(DevelopStep::DEFAULT_ACTIVE, DevelopStep::Technical);
    }

    #[test]
    fn enabled_state_and_navigation_traverse_all_five_steps() {
        for step in DevelopStep::ALL {
            assert!(step.is_enabled());
        }

        assert_eq!(DevelopStep::Technical.prev_enabled(), None);
        assert_eq!(
            DevelopStep::Technical.next_enabled(),
            Some(DevelopStep::ExposureWb)
        );
        assert_eq!(
            DevelopStep::ExposureWb.prev_enabled(),
            Some(DevelopStep::Technical)
        );
        assert_eq!(
            DevelopStep::ExposureWb.next_enabled(),
            Some(DevelopStep::ColorGrading)
        );
        assert_eq!(
            DevelopStep::ColorGrading.prev_enabled(),
            Some(DevelopStep::ExposureWb)
        );
        assert_eq!(
            DevelopStep::ColorGrading.next_enabled(),
            Some(DevelopStep::Masks)
        );
        assert_eq!(
            DevelopStep::Masks.prev_enabled(),
            Some(DevelopStep::ColorGrading)
        );
        assert_eq!(
            DevelopStep::Masks.next_enabled(),
            Some(DevelopStep::Effects)
        );
        assert_eq!(
            DevelopStep::Effects.prev_enabled(),
            Some(DevelopStep::Masks)
        );
        assert_eq!(DevelopStep::Effects.next_enabled(), None);
    }

    #[test]
    fn has_edits_tracks_step_ownership_cleanly() {
        let neutral = AdjustmentState::default();
        for step in DevelopStep::ALL {
            assert!(!step.has_edits(&neutral));
        }

        let norm_only = AdjustmentState {
            normalization: NormalizationState {
                exposure_ev: 0.75,
                ..NormalizationState::default()
            },
            ..AdjustmentState::default()
        };
        assert!(!DevelopStep::Technical.has_edits(&norm_only));
        assert!(DevelopStep::ExposureWb.has_edits(&norm_only));
        assert!(!DevelopStep::ColorGrading.has_edits(&norm_only));

        let color_only = AdjustmentState {
            color: ColorGradingState {
                vibrance: 25.0,
                ..ColorGradingState::default()
            },
            ..AdjustmentState::default()
        };
        assert!(!DevelopStep::ExposureWb.has_edits(&color_only));
        assert!(DevelopStep::ColorGrading.has_edits(&color_only));
    }
}
