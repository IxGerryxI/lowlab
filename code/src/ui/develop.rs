//! Step-aware Develop adjustment controls (right sidebar in the Develop tab).
//!
//! Pure presentation (AGENTS.md): mutates only the active edit's
//! `AdjustmentState` parameters and returns `DevelopUiResult` so `ui::app` can
//! dispatch latest-wins worker renders, debounced sidecar auto-saves, and step
//! changes. Never touches image buffers or performs image processing.

use std::ops::RangeInclusive;

use eframe::egui;

use crate::core::lens_db::LensDatabase;
use crate::core::loader::RawMetadata;
use crate::core::sidecar::{
    AdjustmentState, BlemishMode, BlemishSpot, ColorGradingState, CropAspectRatio, CropState,
    ImageSidecar, LensCorrectionState, NormalizationState, TechnicalState, CUSTOM_ASPECT_MAX,
    CUSTOM_ASPECT_MIN, DEFAULT_SPOT_FEATHER, DEFAULT_SPOT_OPACITY, EXPOSURE_MAX, EXPOSURE_MIN,
    SLIDER_MAX, SLIDER_MIN, SPOT_RADIUS_MAX, SPOT_RADIUS_MIN, STRAIGHTEN_MAX, STRAIGHTEN_MIN,
};
use crate::pipeline;
use crate::ui::icons::{self, Chevron, StepIcon};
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

/// Active interactive viewport tool in Step 1 (Technical Corrections).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TechnicalTool {
    #[default]
    None,
    Crop,
    SpotRemoval,
}

/// Ephemeral UI-only state for Step 1 tools (never persisted in sidecars).
#[derive(Clone, Debug)]
pub struct TechnicalUiState {
    pub active_tool: TechnicalTool,
    pub lens_search: String,
    pub custom_aspect_w_input: String,
    pub custom_aspect_h_input: String,
    pub custom_aspect_synced: Option<(f32, f32)>,
    pub horizon_drawing: bool,
    pub straightening_drag: bool,
    pub spot_mode: BlemishMode,
    pub spot_radius: f32,
    pub spot_feather: f32,
    pub spot_opacity: f32,
    pub show_spot_pins: bool,
    pub selected_spot: Option<usize>,
}

impl Default for TechnicalUiState {
    fn default() -> Self {
        Self {
            active_tool: TechnicalTool::None,
            lens_search: String::new(),
            custom_aspect_w_input: String::new(),
            custom_aspect_h_input: String::new(),
            custom_aspect_synced: None,
            horizon_drawing: false,
            straightening_drag: false,
            spot_mode: BlemishMode::Heal,
            spot_radius: 0.012,
            spot_feather: DEFAULT_SPOT_FEATHER,
            spot_opacity: DEFAULT_SPOT_OPACITY,
            show_spot_pins: true,
            selected_spot: None,
        }
    }
}

/// Read-only context supplied by `ui::app` for Step 1 UI labels and bounds.
#[derive(Default)]
pub struct TechnicalContext<'a> {
    pub lens_db: Option<&'a LensDatabase>,
    pub raw_metadata: Option<&'a RawMetadata>,
    pub applied_lens_label: Option<&'a str>,
    pub pre_crop_size: Option<[usize; 2]>,
}

#[derive(Default)]
pub struct DevelopUiResult {
    /// Sidecar adjustments changed (triggers debounced auto-save).
    pub changed: bool,
    /// Preview pixels need a worker re-render.
    pub needs_render: bool,
    /// Active Step 1 tool mode changed (e.g. entering/exiting CropPreview).
    pub tool_changed: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    active_step: DevelopStep,
    is_raw: bool,
    sidecar: Option<&mut ImageSidecar>,
    loading: bool,
    error: Option<&str>,
    tech_ui: &mut TechnicalUiState,
    tech_ctx: &TechnicalContext<'_>,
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

    let mut result = DevelopUiResult::default();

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
                    tech_ui.selected_spot = None;
                    result.changed = true;
                    result.needs_render = true;
                }
            });
        }
    });

    ui.add_space(6.0);
    match active_step {
        DevelopStep::Technical => {
            let step_res = show_technical_step(
                ui,
                &mut adjustments.technical,
                &mut adjustments.normalization,
                tech_ui,
                tech_ctx,
            );
            result.changed |= step_res.changed;
            result.needs_render |= step_res.needs_render;
            result.tool_changed |= step_res.tool_changed;
        }
        DevelopStep::ExposureWb => {
            let changed = show_normalization_step(ui, &mut adjustments.normalization);
            result.changed |= changed;
            result.needs_render |= changed;
        }
        DevelopStep::ColorGrading => {
            let changed = show_color_grading_step(ui, &mut adjustments.color);
            result.changed |= changed;
            result.needs_render |= changed;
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
                    tech_ui.selected_spot = None;
                    result.changed = true;
                    result.needs_render = true;
                }
            });
        });
    }

    result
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
        DevelopStep::Technical => adjustments.technical = TechnicalState::default(),
        DevelopStep::ExposureWb => adjustments.normalization = NormalizationState::default(),
        DevelopStep::ColorGrading => adjustments.color = ColorGradingState::default(),
        DevelopStep::Masks | DevelopStep::Effects => {}
    }
}

fn show_technical_step(
    ui: &mut egui::Ui,
    technical: &mut TechnicalState,
    normalization: &mut NormalizationState,
    tech_ui: &mut TechnicalUiState,
    tech_ctx: &TechnicalContext<'_>,
) -> DevelopUiResult {
    let mut res = DevelopUiResult::default();

    // 1. Exposure (linked with Step 2's exposure_ev).
    if gradient_slider_with_title(
        ui,
        "Exposure",
        &mut normalization.exposure_ev,
        EXPOSURE_MIN..=EXPOSURE_MAX,
        0.05,
        SliderFormat::ExposureEv,
        EXPOSURE_GRADIENT_STOPS,
        true,
    ) {
        res.changed = true;
        res.needs_render = true;
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);

    // 2. Lens Profile Corrections (Pure-Rust Lensfun XML).
    let lens_changed = show_lens_section(ui, &mut technical.lens, tech_ui, tech_ctx);
    res.changed |= lens_changed;
    res.needs_render |= lens_changed;

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);

    // 3. Crop & Straighten.
    let crop_res = show_crop_section(ui, &mut technical.crop, tech_ui, tech_ctx);
    res.changed |= crop_res.changed;
    res.needs_render |= crop_res.needs_render;
    res.tool_changed |= crop_res.tool_changed;

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);

    // 4. Sensor Dust & Blemish Removal.
    let spot_res = show_spot_section(ui, &mut technical.spots, tech_ui);
    res.changed |= spot_res.changed;
    res.needs_render |= spot_res.needs_render;
    res.tool_changed |= spot_res.tool_changed;

    res
}

fn show_lens_section(
    ui: &mut egui::Ui,
    lens: &mut LensCorrectionState,
    tech_ui: &mut TechnicalUiState,
    tech_ctx: &TechnicalContext<'_>,
) -> bool {
    let mut changed = false;

    ui.label(
        egui::RichText::new("Lens Corrections")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(4.0);

    if ui
        .checkbox(&mut lens.enabled, "Enable Lensfun profile corrections")
        .changed()
    {
        changed = true;
    }

    let resolved = tech_ctx.lens_db.zip(tech_ctx.raw_metadata).and_then(|(db, meta)| {
        db.resolve_for_shot(meta, lens.profile_override.as_ref())
    });

    if let Some(db) = tech_ctx.lens_db {
        if db.is_empty() {
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(
                    "No Lensfun XML profiles available. Configure an additional Lensfun folder in Settings.",
                )
                .size(11.5)
                .weak(),
            );
        } else {
            ui.add_space(2.0);
            let status_text = if let Some(label) = tech_ctx
                .applied_lens_label
                .or_else(|| resolved.as_ref().map(|r| r.label.as_str()))
            {
                if lens.profile_override.is_some() {
                    format!("Manual: {label}")
                } else {
                    format!("Matched: {label}")
                }
            } else {
                "No auto-match for this lens — pick manually below".to_string()
            };
            ui.label(egui::RichText::new(status_text).size(12.0).weak());

            if let Some(meta) = tech_ctx.raw_metadata {
                if meta.focal_len > 0.0 || meta.aperture > 0.0 {
                    let focal_str = if meta.focal_len > 0.0 {
                        format!("{:.0} mm", meta.focal_len)
                    } else {
                        "—".to_string()
                    };
                    let ap_str = if meta.aperture > 0.0 {
                        format!("f/{:.1}", meta.aperture)
                    } else {
                        "—".to_string()
                    };
                    ui.label(
                        egui::RichText::new(format!(
                            "Shot: {focal_str} · {ap_str} ({} profiles loaded)",
                            db.lens_count()
                        ))
                        .size(11.5)
                        .weak(),
                    );
                }
            }

            // Manual profile override selector.
            ui.add_space(4.0);
            let selected_label = lens
                .profile_override
                .as_ref()
                .map(|id| format!("{} · {}", id.maker, id.model))
                .unwrap_or_else(|| "Auto-detect from EXIF".to_string());
            ui.horizontal(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
                egui::ComboBox::from_id_salt("lens-profile-picker")
                    .width((ui.available_width() - 56.0).max(120.0))
                    .selected_text(egui::RichText::new(selected_label).size(12.0))
                    .show_ui(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut tech_ui.lens_search)
                                .hint_text("Filter lenses…")
                                .desired_width(220.0),
                        );
                        ui.separator();
                        if ui
                            .selectable_label(lens.profile_override.is_none(), "Auto-detect from EXIF")
                            .clicked()
                            && lens.profile_override.is_some()
                        {
                            lens.profile_override = None;
                            changed = true;
                        }
                        let needle = tech_ui.lens_search.trim().to_ascii_lowercase();
                        let mut shown = 0usize;
                        for summary in db.summaries() {
                            if !needle.is_empty()
                                && !summary.label.to_ascii_lowercase().contains(&needle)
                            {
                                continue;
                            }
                            let is_sel = lens.profile_override.as_ref() == Some(&summary.id);
                            if ui.selectable_label(is_sel, &summary.label).clicked() {
                                lens.profile_override = Some(summary.id.clone());
                                lens.enabled = true;
                                changed = true;
                            }
                            shown += 1;
                            if shown >= 40 {
                                ui.label(
                                    egui::RichText::new("Type to narrow results…")
                                        .size(11.0)
                                        .weak(),
                                );
                                break;
                            }
                        }
                    });
                if lens.profile_override.is_some()
                    && ui
                        .button(egui::RichText::new("Auto").size(11.5))
                        .on_hover_text("Return to automatic EXIF lens matching")
                        .clicked()
                {
                    lens.profile_override = None;
                    changed = true;
                }
            });
        }
    } else {
        ui.label(egui::RichText::new("Loading Lensfun profiles…").size(11.5).weak());
    }

    ui.add_space(4.0);
    let has_dist = resolved.as_ref().is_none_or(|r| r.distortion.is_some());
    let has_tca = resolved.as_ref().is_none_or(|r| r.tca.is_some());
    let has_vig = resolved.as_ref().is_none_or(|r| r.vignetting.is_some());

    ui.add_enabled_ui(lens.enabled, |ui| {
        ui.horizontal(|ui| {
            let label = if has_dist {
                "Distortion"
            } else {
                "Distortion (n/a)"
            };
            if ui.checkbox(&mut lens.distortion, label).changed() {
                changed = true;
            }
            ui.add_enabled_ui(lens.distortion, |ui| {
                if ui.checkbox(&mut lens.auto_scale, "Auto-scale").changed() {
                    changed = true;
                }
            });
        });
        let tca_label = if has_tca {
            "Chromatic Aberration (TCA)"
        } else {
            "Chromatic Aberration (n/a)"
        };
        if ui.checkbox(&mut lens.tca, tca_label).changed() {
            changed = true;
        }
        let vig_label = if has_vig {
            "Vignetting"
        } else {
            "Vignetting (n/a)"
        };
        if ui.checkbox(&mut lens.vignetting, vig_label).changed() {
            changed = true;
        }
    });

    changed
}

fn show_crop_section(
    ui: &mut egui::Ui,
    crop: &mut CropState,
    tech_ui: &mut TechnicalUiState,
    tech_ctx: &TechnicalContext<'_>,
) -> DevelopUiResult {
    let mut res = DevelopUiResult::default();
    let in_crop = tech_ui.active_tool == TechnicalTool::Crop;

    let pre_dims = tech_ctx.pre_crop_size.unwrap_or([3, 2]);
    let (wo, ho) = pipeline::oriented_dimensions(pre_dims[0], pre_dims[1], crop.quarter_turns);
    let oriented_aspect = (wo.max(1) as f32) / (ho.max(1) as f32);

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Crop & Straighten")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        if !crop.is_neutral() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                if ui
                    .button(egui::RichText::new("Reset").size(11.5))
                    .on_hover_text("Reset crop, straighten angle, rotation, and flips")
                    .clicked()
                {
                    *crop = CropState::default();
                    tech_ui.horizon_drawing = false;
                    res.changed = true;
                    res.needs_render = true;
                }
            });
        }
    });
    ui.add_space(4.0);

    // Row 1: Crop icon, Ruler (horizon) icon, and Portrait/Landscape icon.
    let can_swap = crop.can_toggle_orientation();
    let is_portrait = crop.is_portrait_orientation();
    let mut aspect_changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        let crop_tooltip = if in_crop {
            "Finish cropping and apply (Enter)"
        } else {
            "Crop & Straighten"
        };
        if icons::icon_toggle_button(ui, StepIcon::Crop, in_crop, true, crop_tooltip).clicked() {
            tech_ui.active_tool = if in_crop {
                TechnicalTool::None
            } else {
                TechnicalTool::Crop
            };
            tech_ui.horizon_drawing = false;
            res.tool_changed = true;
            res.needs_render = true;
        }

        if icons::icon_toggle_button(
            ui,
            StepIcon::Ruler,
            tech_ui.horizon_drawing,
            true,
            "Straighten by drawing a horizon or vertical line",
        )
        .clicked()
        {
            if tech_ui.active_tool != TechnicalTool::Crop {
                tech_ui.active_tool = TechnicalTool::Crop;
                res.tool_changed = true;
                res.needs_render = true;
            }
            tech_ui.horizon_drawing = !tech_ui.horizon_drawing;
        }

        let orient_icon = if is_portrait && can_swap {
            StepIcon::Portrait
        } else {
            StepIcon::Landscape
        };
        let orient_tooltip = if !can_swap {
            "Orientation toggle unavailable for Free or square aspect"
        } else if is_portrait {
            "Portrait aspect (click for landscape)"
        } else {
            "Landscape aspect (click for portrait)"
        };
        if icons::icon_toggle_button(
            ui,
            orient_icon,
            is_portrait && can_swap,
            can_swap,
            orient_tooltip,
        )
        .clicked()
        {
            if crop.aspect_ratio == CropAspectRatio::Custom {
                std::mem::swap(&mut crop.custom_aspect_w, &mut crop.custom_aspect_h);
            } else {
                crop.aspect_portrait = !crop.aspect_portrait;
            }
            aspect_changed = true;
        }
    });

    ui.add_space(6.0);

    // Row 2: Selectable aspect-ratio chips (including inline editable Custom chip).
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
        for ratio in CropAspectRatio::ALL {
            if ratio == CropAspectRatio::Custom {
                if custom_aspect_chip(ui, crop, tech_ui) {
                    aspect_changed = true;
                }
            } else {
                let selected = crop.aspect_ratio == ratio;
                if aspect_ratio_chip(ui, ratio.label(), selected) && !selected {
                    crop.aspect_ratio = ratio;
                    aspect_changed = true;
                }
            }
        }
    });

    if aspect_changed {
        if let Some(target) = crop.target_aspect_ratio(oriented_aspect) {
            let rect = pipeline::max_inscribed_crop(oriented_aspect, crop.angle_deg, Some(target));
            crop.left = rect[0];
            crop.top = rect[1];
            crop.right = rect[2];
            crop.bottom = rect[3];
        }
        res.changed = true;
        // In CropPreview mode the overlay redraws at 60 FPS without worker render.
        res.needs_render |= !in_crop;
    }

    ui.add_space(6.0);

    // Fine Straighten slider (-45°..+45°).
    let (angle_changed, dragging) = straighten_slider(ui, &mut crop.angle_deg);
    tech_ui.straightening_drag = dragging;
    if angle_changed {
        pipeline::clamp_crop_to_rotated_bounds(crop, oriented_aspect);
        res.changed = true;
        res.needs_render = true;
    }

    // 90° Rotation & Flip icon actions.
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if icons::icon_toggle_button(
            ui,
            StepIcon::RotateCcw,
            false,
            true,
            "Rotate 90° counter-clockwise",
        )
        .clicked()
        {
            crop.quarter_turns = (crop.quarter_turns + 3) % 4;
            let (nwo, nho) =
                pipeline::oriented_dimensions(pre_dims[0], pre_dims[1], crop.quarter_turns);
            pipeline::clamp_crop_to_rotated_bounds(
                crop,
                (nwo.max(1) as f32) / (nho.max(1) as f32),
            );
            res.changed = true;
            res.needs_render = true;
        }
        if icons::icon_toggle_button(
            ui,
            StepIcon::RotateCw,
            false,
            true,
            "Rotate 90° clockwise",
        )
        .clicked()
        {
            crop.quarter_turns = (crop.quarter_turns + 1) % 4;
            let (nwo, nho) =
                pipeline::oriented_dimensions(pre_dims[0], pre_dims[1], crop.quarter_turns);
            pipeline::clamp_crop_to_rotated_bounds(
                crop,
                (nwo.max(1) as f32) / (nho.max(1) as f32),
            );
            res.changed = true;
            res.needs_render = true;
        }
        if icons::icon_toggle_button(
            ui,
            StepIcon::FlipHorizontal,
            crop.flip_horizontal,
            true,
            "Flip horizontally",
        )
        .clicked()
        {
            crop.flip_horizontal = !crop.flip_horizontal;
            res.changed = true;
            res.needs_render = true;
        }
        if icons::icon_toggle_button(
            ui,
            StepIcon::FlipVertical,
            crop.flip_vertical,
            true,
            "Flip vertically",
        )
        .clicked()
        {
            crop.flip_vertical = !crop.flip_vertical;
            res.changed = true;
            res.needs_render = true;
        }
    });

    res
}

fn show_spot_section(
    ui: &mut egui::Ui,
    spots: &mut Vec<BlemishSpot>,
    tech_ui: &mut TechnicalUiState,
) -> DevelopUiResult {
    let mut res = DevelopUiResult::default();
    let in_spot = tech_ui.active_tool == TechnicalTool::SpotRemoval;

    if tech_ui.selected_spot.is_some_and(|idx| idx >= spots.len()) {
        tech_ui.selected_spot = None;
    }

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Dust & Blemish Removal")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        if !spots.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} {}",
                        spots.len(),
                        if spots.len() == 1 { "spot" } else { "spots" }
                    ))
                    .size(11.5)
                    .weak(),
                );
            });
        }
    });
    ui.add_space(4.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().button_padding = egui::vec2(10.0, 5.0);
        let label = if in_spot {
            "Done Spotting"
        } else {
            "Spot Removal"
        };
        if ui
            .add(egui::Button::new(egui::RichText::new(label).size(12.5)).selected(in_spot))
            .on_hover_text("Click sensor dust or blemishes in the viewport to heal or clone them")
            .clicked()
        {
            tech_ui.active_tool = if in_spot {
                TechnicalTool::None
            } else {
                TechnicalTool::SpotRemoval
            };
            tech_ui.horizon_drawing = false;
            res.tool_changed = true;
            // Transitioning out of Crop into SpotRemoval needs Final render.
            res.needs_render = true;
        }
    });

    ui.add_space(6.0);

    // Sync sliders with the currently selected spot if one is selected.
    let selected_idx = tech_ui.selected_spot.filter(|&i| i < spots.len());
    let mut mode = selected_idx
        .map(|i| spots[i].mode)
        .unwrap_or(tech_ui.spot_mode);
    let mut radius_pct = selected_idx
        .map(|i| spots[i].radius * 100.0)
        .unwrap_or(tech_ui.spot_radius * 100.0);
    let mut feather_pct = selected_idx
        .map(|i| spots[i].feather * 100.0)
        .unwrap_or(tech_ui.spot_feather * 100.0);
    let mut opacity_pct = selected_idx
        .map(|i| spots[i].opacity * 100.0)
        .unwrap_or(tech_ui.spot_opacity * 100.0);

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Mode").size(12.5));
        ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
        if ui
            .selectable_label(mode == BlemishMode::Heal, "Heal")
            .on_hover_text("Seamless illumination & color-matched patch healing")
            .clicked()
            && mode != BlemishMode::Heal
        {
            mode = BlemishMode::Heal;
            tech_ui.spot_mode = mode;
            if let Some(i) = selected_idx {
                spots[i].mode = mode;
                res.changed = true;
                res.needs_render = true;
            }
        }
        if ui
            .selectable_label(mode == BlemishMode::Clone, "Clone")
            .on_hover_text("Direct feathered copy from donor patch")
            .clicked()
            && mode != BlemishMode::Clone
        {
            mode = BlemishMode::Clone;
            tech_ui.spot_mode = mode;
            if let Some(i) = selected_idx {
                spots[i].mode = mode;
                res.changed = true;
                res.needs_render = true;
            }
        }
    });

    ui.add_space(3.0);
    if adjustment_slider(
        ui,
        "Size",
        &mut radius_pct,
        (SPOT_RADIUS_MIN * 100.0)..=(SPOT_RADIUS_MAX * 100.0),
        0.1,
        SliderFormat::Percent1,
    ) {
        let norm = (radius_pct / 100.0).clamp(SPOT_RADIUS_MIN, SPOT_RADIUS_MAX);
        tech_ui.spot_radius = norm;
        if let Some(i) = selected_idx {
            spots[i].radius = norm;
            res.changed = true;
            res.needs_render = true;
        }
    }
    if adjustment_slider(
        ui,
        "Feather",
        &mut feather_pct,
        0.0..=100.0,
        1.0,
        SliderFormat::Percent0,
    ) {
        let norm = (feather_pct / 100.0).clamp(0.0, 1.0);
        tech_ui.spot_feather = norm;
        if let Some(i) = selected_idx {
            spots[i].feather = norm;
            res.changed = true;
            res.needs_render = true;
        }
    }
    if adjustment_slider(
        ui,
        "Opacity",
        &mut opacity_pct,
        0.0..=100.0,
        1.0,
        SliderFormat::Percent0,
    ) {
        let norm = (opacity_pct / 100.0).clamp(0.0, 1.0);
        tech_ui.spot_opacity = norm;
        if let Some(i) = selected_idx {
            spots[i].opacity = norm;
            res.changed = true;
            res.needs_render = true;
        }
    }

    ui.checkbox(&mut tech_ui.show_spot_pins, "Show spot pins");

    if !spots.is_empty() {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(7.0, 3.0);
            if let Some(idx) = selected_idx {
                if ui
                    .button(egui::RichText::new("Delete").size(11.5))
                    .on_hover_text("Delete selected spot (Del)")
                    .clicked()
                {
                    spots.remove(idx);
                    tech_ui.selected_spot = None;
                    res.changed = true;
                    res.needs_render = true;
                }
                if spots
                    .get(idx)
                    .is_some_and(|s| s.source_x.is_some())
                    && ui
                        .button(egui::RichText::new("Auto source").size(11.5))
                        .on_hover_text("Clear manual donor override and auto-pick clean patch")
                        .clicked()
                {
                    spots[idx].source_x = None;
                    spots[idx].source_y = None;
                    res.changed = true;
                    res.needs_render = true;
                }
            }
            if ui
                .button(egui::RichText::new("Undo last").size(11.5))
                .on_hover_text("Remove the most recently added spot")
                .clicked()
            {
                spots.pop();
                if tech_ui.selected_spot.is_some_and(|i| i >= spots.len()) {
                    tech_ui.selected_spot = None;
                }
                res.changed = true;
                res.needs_render = true;
            }
            if ui
                .button(egui::RichText::new("Clear all").size(11.5))
                .on_hover_text("Remove all dust/blemish spots")
                .clicked()
            {
                spots.clear();
                tech_ui.selected_spot = None;
                res.changed = true;
                res.needs_render = true;
            }
        });
    }

    res
}

fn straighten_slider(ui: &mut egui::Ui, value: &mut f32) -> (bool, bool) {
    let mut changed = false;
    let mut dragging = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        changed |= slider_header(
            ui,
            "Straighten",
            value,
            STRAIGHTEN_MIN..=STRAIGHTEN_MAX,
            0.1,
            SliderFormat::Degrees,
        );
        ui.spacing_mut().slider_width = ui.available_width();
        let slider = egui::Slider::new(value, STRAIGHTEN_MIN..=STRAIGHTEN_MAX)
            .step_by(0.1)
            .clamping(egui::SliderClamping::Always)
            .show_value(false);
        let response = ui.add(slider);
        dragging = response.dragged();
        if response.changed() {
            if *value == 0.0 {
                *value = 0.0;
            }
            changed = true;
        }
    });
    ui.add_space(3.0);
    (changed, dragging)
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
    Degrees,
    Percent0,
    Percent1,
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
        SliderFormat::Degrees => {
            if value.abs() < 0.05 {
                "0.0°".to_string()
            } else {
                format!("{value:+.1}°")
            }
        }
        SliderFormat::Percent0 => format!("{:.0}%", value.round()),
        SliderFormat::Percent1 => format!("{value:.1}%"),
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
        SliderFormat::Degrees => trimmed
            .strip_suffix('°')
            .or_else(|| trimmed.strip_suffix("deg"))
            .unwrap_or(trimmed)
            .trim(),
        SliderFormat::Percent0 | SliderFormat::Percent1 => {
            trimmed.strip_suffix('%').unwrap_or(trimmed).trim()
        }
    };
    let parsed = numeric.parse::<f64>().ok()?;
    parsed.is_finite().then_some(parsed)
}

fn format_aspect_number(value: f32) -> String {
    if (value - value.round()).abs() < 0.005 {
        format!("{}", value.round() as i32)
    } else if ((value * 10.0) - (value * 10.0).round()).abs() < 0.05 {
        format!("{value:.1}")
    } else {
        format!("{value:.2}")
    }
}

/// Parses a single positive custom aspect-ratio dimension (`0.1..=1000.0`).
fn parse_custom_aspect_number(text: &str) -> Option<f32> {
    let parsed = text.trim().parse::<f32>().ok()?;
    let range = CUSTOM_ASPECT_MIN..=CUSTOM_ASPECT_MAX;
    (parsed.is_finite() && range.contains(&parsed)).then_some(parsed)
}

/// Inline editable custom aspect-ratio chip rendered directly inside the
/// aspect-ratio chip row as two underlined numeric inputs separated by `:`
/// (`[ 3̲ : 2̲ ]`).
fn custom_aspect_chip(
    ui: &mut egui::Ui,
    crop: &mut CropState,
    tech_ui: &mut TechnicalUiState,
) -> bool {
    let w_id = ui.id().with("crop-custom-aspect-w");
    let h_id = ui.id().with("crop-custom-aspect-h");
    let (w_focused, h_focused) = ui
        .ctx()
        .memory(|mem| (mem.has_focus(w_id), mem.has_focus(h_id)));
    let current_pair = (crop.custom_aspect_w, crop.custom_aspect_h);
    if !w_focused && !h_focused && tech_ui.custom_aspect_synced != Some(current_pair) {
        tech_ui.custom_aspect_w_input = format_aspect_number(current_pair.0);
        tech_ui.custom_aspect_h_input = format_aspect_number(current_pair.1);
        tech_ui.custom_aspect_synced = Some(current_pair);
    }

    let selected = crop.aspect_ratio == CropAspectRatio::Custom;
    let w_invalid = w_focused && parse_custom_aspect_number(&tech_ui.custom_aspect_w_input).is_none();
    let h_invalid = h_focused && parse_custom_aspect_number(&tech_ui.custom_aspect_h_input).is_none();

    let visuals = ui.visuals();
    let (fill, mut stroke, text_color) = if selected {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    };
    if w_invalid || h_invalid {
        stroke = egui::Stroke::new(1.0, egui::Color32::LIGHT_RED);
    }

    let mut changed = false;

    egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                ui.spacing_mut().interact_size.y = 14.0;

                if custom_aspect_number_field(
                    ui,
                    w_id,
                    &mut tech_ui.custom_aspect_w_input,
                    &mut crop.custom_aspect_w,
                    &mut crop.aspect_ratio,
                    selected,
                    w_invalid,
                    text_color,
                    "W",
                    "Custom aspect width (click to type)",
                ) {
                    changed = true;
                }

                ui.label(egui::RichText::new(":").size(11.5).color(text_color));

                if custom_aspect_number_field(
                    ui,
                    h_id,
                    &mut tech_ui.custom_aspect_h_input,
                    &mut crop.custom_aspect_h,
                    &mut crop.aspect_ratio,
                    selected,
                    h_invalid,
                    text_color,
                    "H",
                    "Custom aspect height (click to type)",
                ) {
                    changed = true;
                }
            });
        });

    if changed {
        tech_ui.custom_aspect_synced = Some((crop.custom_aspect_w, crop.custom_aspect_h));
    }

    changed
}

#[allow(clippy::too_many_arguments)]
fn custom_aspect_number_field(
    ui: &mut egui::Ui,
    id: egui::Id,
    input: &mut String,
    target: &mut f32,
    active_ratio: &mut CropAspectRatio,
    selected: bool,
    invalid: bool,
    text_color: egui::Color32,
    hint: &str,
    tooltip: &str,
) -> bool {
    let mut changed = false;

    let resp = ui
        .add(
            egui::TextEdit::singleline(input)
                .id(id)
                .frame(egui::Frame::NONE)
                .margin(egui::Margin::ZERO)
                .horizontal_align(egui::Align::Center)
                .font(egui::FontId::proportional(11.5))
                .text_color(text_color)
                .hint_text(hint)
                .desired_width(24.0),
        )
        .on_hover_text(tooltip);

    // Draw a subtle underline directly beneath the number so editability is obvious.
    let underline_color = if invalid {
        egui::Color32::LIGHT_RED
    } else if resp.has_focus() || resp.hovered() {
        text_color
    } else {
        text_color.gamma_multiply(0.55)
    };
    let y = resp.rect.bottom() - 0.5;
    ui.painter().line_segment(
        [
            egui::pos2(resp.rect.left() + 1.0, y),
            egui::pos2(resp.rect.right() - 1.0, y),
        ],
        egui::Stroke::new(1.0, underline_color),
    );

    if (resp.gained_focus() || resp.clicked()) && !selected {
        *active_ratio = CropAspectRatio::Custom;
        changed = true;
    }

    let (enter_pressed, esc_pressed) = ui.input(|i| {
        (
            i.key_pressed(egui::Key::Enter),
            i.key_pressed(egui::Key::Escape),
        )
    });
    if resp.has_focus() && esc_pressed {
        *input = format_aspect_number(*target);
        resp.surrender_focus();
    } else if (resp.has_focus() && enter_pressed) || resp.lost_focus() {
        if let Some(value) = parse_custom_aspect_number(input) {
            let value_changed = (*target - value).abs() > 1e-4;
            *target = value;
            *input = format_aspect_number(value);
            if enter_pressed {
                if *active_ratio != CropAspectRatio::Custom || value_changed {
                    *active_ratio = CropAspectRatio::Custom;
                    changed = true;
                }
            } else if selected && value_changed {
                changed = true;
            }
        } else {
            *input = format_aspect_number(*target);
        }
        if enter_pressed {
            resp.surrender_focus();
        }
    }

    changed
}

fn aspect_ratio_chip(ui: &mut egui::Ui, label: &str, selected: bool) -> bool {
    let visuals = ui.visuals();
    let (fill, stroke, text_color) = if selected {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    };
    let button = egui::Button::new(egui::RichText::new(label).size(11.5).color(text_color))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(10));
    let response = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
            ui.add(button)
        })
        .inner;
    response.clicked()
}

fn slider_header(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
) -> bool {
    slider_header_styled(ui, label, value, range, step, format, false)
}

fn slider_header_styled(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
    as_section_title: bool,
) -> bool {
    let mut changed = false;
    let min = *range.start();
    let max = *range.end();

    ui.horizontal(|ui| {
        let mut rich = egui::RichText::new(label).size(if as_section_title {
            GROUP_HEADER_SIZE
        } else {
            SLIDER_LABEL_SIZE
        });
        if as_section_title {
            rich = rich.weak().strong();
        }
        let label_response = ui
            .add(egui::Label::new(rich).sense(egui::Sense::click()))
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
    gradient_slider_with_title(ui, label, value, range, step, format, stops, false)
}

#[allow(clippy::too_many_arguments)]
fn gradient_slider_with_title(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
    stops: [egui::Color32; 3],
    as_section_title: bool,
) -> bool {
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        changed |= slider_header_styled(
            ui,
            label,
            value,
            range.clone(),
            step,
            format,
            as_section_title,
        );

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
            technical: TechnicalState {
                crop: CropState {
                    angle_deg: 2.5,
                    ..CropState::default()
                },
                ..TechnicalState::default()
            },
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
        assert!(!adjustments.technical.is_neutral());

        reset_step(DevelopStep::Technical, &mut adjustments);
        assert!(adjustments.technical.is_neutral());
        assert_eq!(adjustments.normalization.exposure_ev, 1.25);

        reset_step(DevelopStep::ExposureWb, &mut adjustments);
        assert!(adjustments.normalization.is_neutral());
        assert!(adjustments.is_neutral());
    }

    #[test]
    fn parses_custom_aspect_number_inputs() {
        assert_eq!(parse_custom_aspect_number("5"), Some(5.0));
        assert_eq!(parse_custom_aspect_number(" 21 "), Some(21.0));
        assert_eq!(parse_custom_aspect_number("2.39"), Some(2.39));
        assert_eq!(parse_custom_aspect_number("8.5"), Some(8.5));
        assert_eq!(parse_custom_aspect_number("0"), None);
        assert_eq!(parse_custom_aspect_number("-3"), None);
        assert_eq!(parse_custom_aspect_number("1001"), None);
        assert_eq!(parse_custom_aspect_number("abc"), None);
        assert_eq!(parse_custom_aspect_number("NaN"), None);
        assert_eq!(parse_custom_aspect_number(""), None);
    }
}
