//! Step-aware Develop adjustment controls (right sidebar in the Develop tab).
//!
//! Pure presentation (AGENTS.md): mutates only the active edit's
//! `AdjustmentState` parameters and returns `DevelopUiResult` so `ui::app` can
//! dispatch latest-wins worker renders, debounced sidecar auto-saves, and step
//! changes. Never touches image buffers or performs image processing.

use std::ops::RangeInclusive;
use std::path::PathBuf;

use eframe::egui;
use uuid::Uuid;

use crate::core::ir_profiles::{
    IrChannelSwap, IrProfileDefinition, IrProfileSaveInput, IrWbMode,
};
use crate::core::lens_db::LensDatabase;
use crate::core::loader::RawMetadata;
use crate::core::sidecar::{
    AdjustmentState, AppliedPreset, BlemishMode, BlemishSpot, BrushMask, ChannelMixerState,
    ColorGradingState, ColorProfile, CropAspectRatio, CropState, EffectsState, FilmType, HslState,
    ImageSidecar, LensCorrectionState, LinearGradientMask, LocalAdjustments, LocalMask,
    LuminanceRangeMask, MaskCombineOp, MaskComponent, MaskShape, MasksState,
    NegativeInversionState, NormalizationState, RadialGradientMask, SplitToningState,
    TechnicalState, ToneTint, WbRange, BRUSH_FLOW_MAX, BRUSH_FLOW_MIN, CUSTOM_ASPECT_MAX,
    CUSTOM_ASPECT_MIN, DEFAULT_BRUSH_FLOW, DEFAULT_GRAIN_ROUGHNESS, DEFAULT_GRAIN_SIZE,
    DEFAULT_LUMA_FEATHER, DEFAULT_MASK_BRUSH_RADIUS, DEFAULT_MASK_FEATHER, DEFAULT_MASK_OPACITY,
    DEFAULT_NEGATIVE_D_MAX, DEFAULT_NEGATIVE_D_MIN, DEFAULT_NEGATIVE_GAMMA, DEFAULT_SHARP_RADIUS,
    DEFAULT_SPOT_FEATHER, DEFAULT_SPOT_OPACITY, DEFAULT_VIGNETTE_FEATHER,
    DEFAULT_VIGNETTE_MIDPOINT, EXPOSURE_MAX, EXPOSURE_MIN, GRAIN_AMOUNT_MAX, GRAIN_AMOUNT_MIN,
    GRAIN_ROUGHNESS_MAX, GRAIN_ROUGHNESS_MIN, GRAIN_SIZE_MAX, GRAIN_SIZE_MIN,
    MASK_BRUSH_RADIUS_MAX, MASK_BRUSH_RADIUS_MIN, MASK_FEATHER_MAX, MASK_FEATHER_MIN,
    MASK_OPACITY_MAX, MASK_OPACITY_MIN, MAX_MASKS, MAX_MASK_COMPONENTS, MIXER_MAX, MIXER_MIN,
    NEGATIVE_D_MAX_MAX, NEGATIVE_D_MAX_MIN, NEGATIVE_D_MIN_MAX, NEGATIVE_D_MIN_MIN,
    NEGATIVE_GAMMA_MAX, NEGATIVE_GAMMA_MIN, SHARP_AMOUNT_MAX, SHARP_AMOUNT_MIN, SHARP_MASKING_MAX,
    SHARP_MASKING_MIN, SHARP_RADIUS_MAX, SHARP_RADIUS_MIN, SLIDER_MAX, SLIDER_MIN,
    SPOT_RADIUS_MAX, SPOT_RADIUS_MIN, STRAIGHTEN_MAX, STRAIGHTEN_MIN, TONE_HUE_MAX, TONE_HUE_MIN,
    TONE_SAT_MAX, TONE_SAT_MIN, VIGNETTE_FEATHER_MAX, VIGNETTE_FEATHER_MIN, VIGNETTE_MIDPOINT_MAX,
    VIGNETTE_MIDPOINT_MIN, WB_MUL_MAX, WB_MUL_MIN,
};
use crate::pipeline;
use crate::ui::curve_widget::{self, CurveWidgetState};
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
/// Left indent applied to content beneath every section headline so the visual
/// hierarchy is clear while keeping sliders flush with the right edge.
const SECTION_CONTENT_INDENT: f32 = 10.0;

const SLIDER_TRACK_HEIGHT: f32 = 8.0;
const SLIDER_INTERACT_HEIGHT: f32 = 18.0;
const SLIDER_THUMB_RADIUS: f32 = 6.5;
const DEFAULT_SPOT_RADIUS: f32 = 0.012;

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
    NegativeBasePipette,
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
            spot_radius: DEFAULT_SPOT_RADIUS,
            spot_feather: DEFAULT_SPOT_FEATHER,
            spot_opacity: DEFAULT_SPOT_OPACITY,
            show_spot_pins: true,
            selected_spot: None,
        }
    }
}

/// Ephemeral UI-only state for Step 2 (WB Pipette, Full-Spectrum drawer & IR preset save modal).
#[derive(Clone, Debug, Default)]
pub struct ExposureWbUiState {
    pub wb_pipette_active: bool,
    /// Last seen `ColorProfile` for the active photo so switching into
    /// `RawSensorIdentity` (or opening a photo inheriting a `Raw Sensor`
    /// camera default) auto-expands `Full-Spectrum & Advanced WB` once without
    /// fighting manual collapse.
    pub last_seen_profile: Option<ColorProfile>,
    /// One-shot open override passed to `egui::CollapsingHeader::open(...)`
    /// and consumed on the next render frame.
    pub pending_full_spectrum_open: Option<bool>,
    pub save_ir_profile_open: bool,
    pub save_ir_profile_name: String,
    pub save_ir_profile_use_auto_wb: bool,
    pub save_ir_profile_error: Option<String>,
}

impl ExposureWbUiState {
    pub fn request_full_spectrum_open(&mut self, open: bool) {
        self.pending_full_spectrum_open = Some(open);
    }

    pub fn reset_for_new_photo(&mut self) {
        self.wb_pipette_active = false;
        self.last_seen_profile = None;
        self.pending_full_spectrum_open = Some(false);
        self.save_ir_profile_open = false;
        self.save_ir_profile_error = None;
    }

    pub fn is_modal_open(&self) -> bool {
        self.save_ir_profile_open
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MixerChannelTab {
    #[default]
    Red,
    Green,
    Blue,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HslTab {
    #[default]
    Hue,
    Saturation,
    Luminance,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SplitZoneTab {
    #[default]
    Shadows,
    Midtones,
    Highlights,
}

/// Ephemeral UI-only state for Step 3 (Color Grading tabs & curve widget).
#[derive(Clone, Debug, Default)]
pub struct ColorGradingUiState {
    pub mixer_channel: MixerChannelTab,
    pub hsl_tab: HslTab,
    pub split_zone: SplitZoneTab,
    pub curve_state: CurveWidgetState,
}

/// Ephemeral UI-only state for Step 4 (Local Adjustments / Masks).
#[derive(Clone, Debug)]
pub struct MasksUiState {
    pub selected_mask_id: Option<Uuid>,
    pub selected_component_id: Option<Uuid>,
    /// Whether the selected mask's accordion (Opacity, Components, Local
    /// Adjustments) is currently expanded.
    pub mask_accordion_open: bool,
    /// Whether the selected component's accordion (shape settings) is
    /// currently expanded inside the mask accordion.
    pub component_accordion_open: bool,
    pub show_overlay: bool,
    pub auto_show_overlay: bool,
    /// True during the current frame while dragging radial feather or luminance
    /// range controls in the sidebar (drives `auto_show_overlay`).
    pub sidebar_editing_active: bool,
    pub brush_erase: bool,
    pub brush_radius: f32,
    pub brush_feather: f32,
    pub brush_flow: f32,
    pub renaming_mask_id: Option<Uuid>,
    pub rename_buffer: String,
    rename_focus_pending: bool,
}

impl Default for MasksUiState {
    fn default() -> Self {
        Self {
            selected_mask_id: None,
            selected_component_id: None,
            mask_accordion_open: true,
            component_accordion_open: true,
            show_overlay: false,
            auto_show_overlay: true,
            sidebar_editing_active: false,
            brush_erase: false,
            brush_radius: DEFAULT_MASK_BRUSH_RADIUS,
            brush_feather: DEFAULT_MASK_FEATHER,
            brush_flow: DEFAULT_BRUSH_FLOW,
            renaming_mask_id: None,
            rename_buffer: String::new(),
            rename_focus_pending: false,
        }
    }
}

impl MasksUiState {
    pub fn reset_selection(&mut self) {
        self.selected_mask_id = None;
        self.selected_component_id = None;
        self.mask_accordion_open = true;
        self.component_accordion_open = true;
        self.sidebar_editing_active = false;
        self.renaming_mask_id = None;
        self.rename_buffer.clear();
        self.rename_focus_pending = false;
    }
}

/// Read-only context supplied by `ui::app` for Step 1 & Step 2 UI labels and bounds.
#[derive(Default)]
pub struct TechnicalContext<'a> {
    pub lens_db: Option<&'a LensDatabase>,
    pub raw_metadata: Option<&'a RawMetadata>,
    pub applied_lens_label: Option<&'a str>,
    pub pre_crop_size: Option<[usize; 2]>,
    pub camera_default: Option<(ColorProfile, WbRange)>,
    pub ir_profiles: &'a [IrProfileDefinition],
    pub auto_wb_in_flight: bool,
    pub auto_tone_in_flight: bool,
    pub auto_wb_and_tone_in_flight: bool,
}

#[derive(Default)]
pub struct DevelopUiResult {
    /// Sidecar adjustments changed (triggers debounced auto-save).
    pub changed: bool,
    /// Preview pixels need a worker re-render.
    pub needs_render: bool,
    /// Active Step 1 tool mode changed (e.g. entering/exiting CropPreview).
    pub tool_changed: bool,
    /// User clicked the Step 3 "Presets…" button to open the modal dialog.
    pub open_presets_modal: bool,
    /// Request an off-UI-thread Film Negative Auto-Analyze pass (on first enable
    /// or clicking "Auto").
    pub analyze_negative: bool,
    /// Request an off-UI-thread Step 2 Auto WB pass (from the `Auto` button or
    /// applying an IR Filter Preset with `IrWbMode::Auto`).
    pub auto_wb: bool,
    /// Request an off-UI-thread Step 2 Auto Exposure & Tone pass.
    pub auto_tone: bool,
    /// Request a sequential off-UI-thread Step 2 Auto WB + Exposure & Tone pass.
    pub auto_wb_and_tone: bool,
    /// User manually changed Step 2 Color Profile (clears any footer auto-switch Undo).
    pub profile_manually_changed: bool,
    /// User clicked "Set as default for [Camera]" in Step 2.
    pub set_camera_default: Option<(ColorProfile, WbRange)>,
    /// User clicked "Clear default for [Camera]" in Step 2.
    pub clear_camera_default: bool,
    /// User confirmed saving a custom Step 2 IR / Filter Preset.
    pub save_ir_profile: Option<IrProfileSaveInput>,
    /// User deleted a custom Step 2 IR / Filter Preset.
    pub delete_ir_profile: Option<(String, PathBuf)>,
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
    wb_ui: &mut ExposureWbUiState,
    color_ui: &mut ColorGradingUiState,
    masks_ui: &mut MasksUiState,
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
    ui.spacing_mut().indent = SECTION_CONTENT_INDENT;

    ui.horizontal(|ui| {
        ui.set_min_height(HEADER_ROW_MIN_HEIGHT);
        ui.label(
            egui::RichText::new(active_step.heading())
                .size(SECTION_HEADER_SIZE)
                .strong(),
        );
        if has_user_edits_for_step(active_step, adjustments, tech_ctx.camera_default) {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                let tooltip = if active_step == DevelopStep::ExposureWb
                    && tech_ctx.camera_default.is_some()
                {
                    "Reset this step's adjustments back to the camera default"
                } else {
                    "Reset this step's user adjustments to neutral"
                };
                if ui
                    .add(egui::Button::new(
                        egui::RichText::new("Reset step").size(12.0),
                    ))
                    .on_hover_text(tooltip)
                    .clicked()
                {
                    reset_step(active_step, adjustments, tech_ctx.camera_default);
                    tech_ui.selected_spot = None;
                    if active_step == DevelopStep::Masks {
                        masks_ui.reset_selection();
                    }
                    if active_step == DevelopStep::ExposureWb {
                        result.profile_manually_changed = true;
                    }
                    result.changed = true;
                    result.needs_render = true;
                }
            });
        }
    });

    ui.add_space(6.0);
    masks_ui.sidebar_editing_active = false;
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
            result.analyze_negative |= step_res.analyze_negative;
        }
        DevelopStep::ExposureWb => {
            let step_res = show_normalization_step(ui, adjustments, wb_ui, tech_ctx);
            result.changed |= step_res.changed;
            result.needs_render |= step_res.needs_render;
            result.auto_wb |= step_res.auto_wb;
            result.auto_tone |= step_res.auto_tone;
            result.auto_wb_and_tone |= step_res.auto_wb_and_tone;
            result.profile_manually_changed |= step_res.profile_manually_changed;
            if step_res.set_camera_default.is_some() {
                result.set_camera_default = step_res.set_camera_default;
            }
            result.clear_camera_default |= step_res.clear_camera_default;
            if step_res.save_ir_profile.is_some() {
                result.save_ir_profile = step_res.save_ir_profile;
            }
            if step_res.delete_ir_profile.is_some() {
                result.delete_ir_profile = step_res.delete_ir_profile;
            }
        }
        DevelopStep::ColorGrading => {
            let effective_mono = adjustments.effective_monochrome();
            let color_res = show_color_grading_step(
                ui,
                &mut adjustments.color,
                &mut adjustments.preset,
                effective_mono,
                color_ui,
            );
            result.changed |= color_res.changed;
            result.needs_render |= color_res.changed;
            result.open_presets_modal |= color_res.open_presets_modal;
        }
        DevelopStep::Masks => {
            let effective_mono = adjustments.effective_monochrome();
            let mask_res = show_masks_step(ui, &mut adjustments.masks, effective_mono, masks_ui);
            result.changed |= mask_res.changed;
            result.needs_render |= mask_res.needs_render;
        }
        DevelopStep::Effects => {
            let changed = show_effects_step(ui, &mut adjustments.effects);
            result.changed |= changed;
            result.needs_render |= changed;
        }
    }

    result
}

/// Action emitted by the fixed bottom navigation bar in the Develop right sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepNavAction {
    GoToStep(DevelopStep),
    NextPhoto,
    GoToExport,
}

#[derive(Debug, PartialEq, Eq)]
struct RightStepButton {
    label: &'static str,
    tooltip: String,
    action: StepNavAction,
}

fn right_step_button(
    active_step: DevelopStep,
    next_photo_name: Option<&str>,
) -> RightStepButton {
    if let Some(next_step) = active_step.next_enabled() {
        RightStepButton {
            label: "Next",
            tooltip: next_step.heading().to_string(),
            action: StepNavAction::GoToStep(next_step),
        }
    } else if let Some(name) = next_photo_name {
        RightStepButton {
            label: "Next photo",
            tooltip: format!("Open {name} at 1. Technical"),
            action: StepNavAction::NextPhoto,
        }
    } else {
        RightStepButton {
            label: "Export",
            tooltip: "Open Export for the current Working Set".to_string(),
            action: StepNavAction::GoToExport,
        }
    }
}

/// Fixed bottom bar for the Develop right sidebar: highlighted Back and Next
/// buttons with bundled SVG chevron icons, anchored in equal-width slots.
/// On Step 5 (`Effects`), the right button becomes `[ Next photo › ]` to advance
/// through the Working Set (resetting to Step 1 `Technical`), or `[ Export › ]`
/// on the last photo in the Working Set.
pub fn show_step_nav_bar(
    ui: &mut egui::Ui,
    active_step: DevelopStep,
    next_photo_name: Option<&str>,
) -> Option<StepNavAction> {
    let mut selected = None;
    let prev = active_step.prev_enabled();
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
            selected = prev.map(StepNavAction::GoToStep);
        }

        let right = right_step_button(active_step, next_photo_name);
        if highlight_step_button(
            ui,
            button_size,
            right.label,
            Chevron::Right,
            true,
            &right.tooltip,
        ) {
            selected = Some(right.action);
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

/// Full-width primary highlighted action button (matches `highlight_step_button`
/// styling for the Step 3 Presets entry point).
fn highlight_action_button(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    label: &str,
    tooltip: &str,
) -> bool {
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);

    let visuals = ui.visuals();
    let (fill, stroke, text_color) = if response.is_pointer_button_down_on() {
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

    let inner_clip = rect.shrink2(egui::vec2(8.0, 2.0));
    let clipped = painter.with_clip_rect(inner_clip);
    let galley = clipped.layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(13.0),
        text_color,
    );
    let text_x = if galley.size().x <= inner_clip.width() {
        rect.center().x - galley.size().x * 0.5
    } else {
        inner_clip.left()
    };
    let text_pos = egui::pos2(text_x, rect.center().y - galley.size().y * 0.5);
    clipped.galley(text_pos, galley, text_color);

    response.clicked()
}

fn has_user_edits_for_step(
    step: DevelopStep,
    adjustments: &AdjustmentState,
    camera_default: Option<(ColorProfile, WbRange)>,
) -> bool {
    match step {
        DevelopStep::Technical => !adjustments.technical.is_neutral(),
        DevelopStep::ExposureWb => {
            adjustments.normalization
                != NormalizationState::from_camera_default_opt(camera_default)
        }
        DevelopStep::ColorGrading => !adjustments.color.is_neutral(),
        DevelopStep::Masks => !adjustments.masks.is_neutral(),
        DevelopStep::Effects => !adjustments.effects.is_neutral(),
    }
}

fn reset_step(
    step: DevelopStep,
    adjustments: &mut AdjustmentState,
    camera_default: Option<(ColorProfile, WbRange)>,
) {
    match step {
        DevelopStep::Technical => adjustments.technical = TechnicalState::default(),
        DevelopStep::ExposureWb => {
            adjustments.normalization = NormalizationState::from_camera_default_opt(camera_default);
        }
        DevelopStep::ColorGrading => adjustments.color = ColorGradingState::default(),
        DevelopStep::Masks => adjustments.masks = MasksState::default(),
        DevelopStep::Effects => adjustments.effects = EffectsState::default(),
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

    // 2. Scanned Film Negative Inversion.
    let neg_res = show_negative_section(
        ui,
        &mut technical.negative,
        !technical.crop.is_neutral(),
        tech_ui,
    );
    res.changed |= neg_res.changed;
    res.needs_render |= neg_res.needs_render;
    res.tool_changed |= neg_res.tool_changed;
    res.analyze_negative |= neg_res.analyze_negative;

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);

    // 3. Lens Profile Corrections (Pure-Rust Lensfun XML).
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

fn indented_section<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: SECTION_CONTENT_INDENT as i8,
            right: 0,
            top: 0,
            bottom: 0,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui)
        })
        .inner
}

fn show_negative_section(
    ui: &mut egui::Ui,
    negative: &mut NegativeInversionState,
    has_crop: bool,
    tech_ui: &mut TechnicalUiState,
) -> DevelopUiResult {
    let mut res = DevelopUiResult::default();

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Film Negative")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        if !negative.is_neutral() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                if ui
                    .button(egui::RichText::new("Reset").size(11.5))
                    .on_hover_text("Reset film negative inversion to neutral")
                    .clicked()
                {
                    *negative = NegativeInversionState::default();
                    if tech_ui.active_tool == TechnicalTool::NegativeBasePipette {
                        tech_ui.active_tool = TechnicalTool::None;
                        res.tool_changed = true;
                    }
                    res.changed = true;
                    res.needs_render = true;
                }
            });
        }
    });
    ui.add_space(4.0);

    indented_section(ui, |ui| {
        if ui
            .checkbox(&mut negative.enabled, "Invert film negative")
            .on_hover_text(
                "Non-destructive optical-density inversion for scanned color (C-41) and B&W film negatives",
            )
            .changed()
        {
            res.changed = true;
            res.needs_render = true;
            if negative.enabled && negative.film_base_rgb.is_none() {
                res.analyze_negative = true;
            }
            if !negative.enabled && tech_ui.active_tool == TechnicalTool::NegativeBasePipette {
                tech_ui.active_tool = TechnicalTool::None;
                res.tool_changed = true;
            }
        }

        if !negative.enabled {
            return;
        }

        ui.add_space(6.0);

        // Film type segmented toggle.
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Film type").size(12.0).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for ft in [FilmType::BlackAndWhite, FilmType::ColorNegative] {
                    let selected = negative.film_type == ft;
                    if ui
                        .selectable_label(selected, egui::RichText::new(ft.label()).size(12.0))
                        .clicked()
                        && !selected
                    {
                        negative.film_type = ft;
                        res.changed = true;
                        res.needs_render = true;
                    }
                }
            });
        });

        ui.add_space(6.0);

        // Film base swatch + Pick base pipette + Auto-analyze.
        let pipette_active = tech_ui.active_tool == TechnicalTool::NegativeBasePipette;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(egui::RichText::new("Film base").size(12.0).weak());

            let swatch_color = negative_base_swatch(negative.film_base_rgb);
            let (swatch_rect, swatch_resp) =
                ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
            ui.painter().rect_filled(swatch_rect, 3.0, swatch_color);
            ui.painter().rect_stroke(
                swatch_rect,
                3.0,
                ui.visuals().widgets.noninteractive.bg_stroke,
                egui::StrokeKind::Inside,
            );
            if let Some(base) = negative.film_base_rgb {
                swatch_resp.on_hover_text(format!(
                    "Sampled camera-linear film base: R {:.3} · G {:.3} · B {:.3}",
                    base[0], base[1], base[2]
                ));
            } else {
                swatch_resp.on_hover_text("Film base not sampled yet (default neutral)");
            }

            if icons::icon_toggle_button(
                ui,
                StepIcon::Pipette,
                pipette_active,
                true,
                "Pick film base / orange mask from the clear film border",
            )
            .clicked()
            {
                tech_ui.active_tool = if pipette_active {
                    TechnicalTool::None
                } else {
                    TechnicalTool::NegativeBasePipette
                };
                tech_ui.horizon_drawing = false;
                res.tool_changed = true;
            }

            if ui
                .button(egui::RichText::new("Auto").size(11.5))
                .on_hover_text("Auto-estimate film base and dynamic range from frame")
                .clicked()
            {
                res.analyze_negative = true;
            }
        });

        if has_crop {
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(
                    "Tip: sample clear film border before cropping, or click Auto.",
                )
                .size(11.0)
                .weak(),
            );
        }

        ui.add_space(6.0);

        // Density controls: D-min (Black point), D-max (Dynamic range), Gamma.
        if adjustment_slider_default(
            ui,
            "Black point (D-min)",
            &mut negative.d_min,
            DEFAULT_NEGATIVE_D_MIN,
            NEGATIVE_D_MIN_MIN..=NEGATIVE_D_MIN_MAX,
            0.01,
            SliderFormat::Decimal2,
        ) {
            if negative.d_max <= negative.d_min + 0.05 {
                negative.d_max = (negative.d_min + 0.05).min(NEGATIVE_D_MAX_MAX);
            }
            res.changed = true;
            res.needs_render = true;
        }
        ui.add_space(4.0);
        if adjustment_slider_default(
            ui,
            "Dynamic range (D-max)",
            &mut negative.d_max,
            DEFAULT_NEGATIVE_D_MAX,
            NEGATIVE_D_MAX_MIN..=NEGATIVE_D_MAX_MAX,
            0.02,
            SliderFormat::Decimal2,
        ) {
            if negative.d_max <= negative.d_min + 0.05 {
                negative.d_min = (negative.d_max - 0.05).max(NEGATIVE_D_MIN_MIN);
            }
            res.changed = true;
            res.needs_render = true;
        }
        ui.add_space(4.0);
        if adjustment_slider_default(
            ui,
            "Gamma",
            &mut negative.gamma,
            DEFAULT_NEGATIVE_GAMMA,
            NEGATIVE_GAMMA_MIN..=NEGATIVE_GAMMA_MAX,
            0.02,
            SliderFormat::Decimal2,
        ) {
            res.changed = true;
            res.needs_render = true;
        }
    });

    res
}

fn negative_base_swatch(film_base: Option<[f32; 3]>) -> egui::Color32 {
    let Some([r, g, b]) = film_base else {
        return egui::Color32::from_rgb(0x88, 0x88, 0x88);
    };
    let max_c = r.max(g).max(b).max(1e-5);
    let to_u8 = |v: f32| -> u8 {
        let norm = (v / max_c).clamp(0.0, 1.0);
        let srgb = norm.powf(1.0 / 2.2);
        (srgb * 255.0 + 0.5) as u8
    };
    egui::Color32::from_rgb(to_u8(r), to_u8(g), to_u8(b))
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

    indented_section(ui, |ui| {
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

    indented_section(ui, |ui| {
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

    indented_section(ui, |ui| {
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
    if adjustment_slider_default(
        ui,
        "Size",
        &mut radius_pct,
        DEFAULT_SPOT_RADIUS * 100.0,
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
    if adjustment_slider_default(
        ui,
        "Feather",
        &mut feather_pct,
        DEFAULT_SPOT_FEATHER * 100.0,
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
    if adjustment_slider_default(
        ui,
        "Opacity",
        &mut opacity_pct,
        DEFAULT_SPOT_OPACITY * 100.0,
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
    });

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
        let outcome = slider_track(
            ui,
            value,
            STRAIGHTEN_MIN..=STRAIGHTEN_MAX,
            TrackConfig {
                default_value: 0.0,
                step: 0.1,
                logarithmic: false,
                background: TrackBackground::Neutral {
                    anchor_fraction: value_to_fraction(0.0, STRAIGHTEN_MIN, STRAIGHTEN_MAX),
                },
                tick_value: Some(0.0),
            },
        );
        dragging = outcome.dragging;
        changed |= outcome.changed;
    });
    ui.add_space(3.0);
    (changed, dragging)
}

fn show_normalization_step(
    ui: &mut egui::Ui,
    adjustments: &mut AdjustmentState,
    wb_ui: &mut ExposureWbUiState,
    tech_ctx: &TechnicalContext<'_>,
) -> DevelopUiResult {
    let mut res = DevelopUiResult::default();
    let camera_wb = tech_ctx
        .raw_metadata
        .map(|m| m.camera_wb)
        .unwrap_or([1.0, 1.0, 1.0]);
    let has_camera_matrix = tech_ctx
        .raw_metadata
        .map(|m| m.camera_to_srgb != pipeline::ColorMatrix::IDENTITY)
        .unwrap_or(true);
    let negative_inverted = adjustments.technical.negative.is_active();
    let camera_model_label = tech_ctx.raw_metadata.and_then(|m| {
        let model = m.image.model.trim();
        if model.is_empty() {
            return None;
        }
        let make = m.image.make.trim();
        if make.is_empty()
            || model
                .to_ascii_lowercase()
                .starts_with(&make.to_ascii_lowercase())
        {
            Some(model.to_string())
        } else {
            Some(format!("{make} {model}"))
        }
    });

    // Auto-expand Full-Spectrum & Advanced WB once when entering Raw Sensor
    // (including opening a photo inheriting a Raw Sensor camera default), while
    // respecting manual collapse afterwards.
    let current_profile = adjustments.normalization.color_profile;
    if wb_ui.last_seen_profile != Some(current_profile) {
        if current_profile == ColorProfile::RawSensorIdentity {
            wb_ui.request_full_spectrum_open(true);
        }
        wb_ui.last_seen_profile = Some(current_profile);
    }

    // 0. Dedicated Color / Monochrome select at the top of Step 2.
    const STEP2_SELECT_WIDTH: f32 = 128.0;
    let preset_mono_name = adjustments
        .preset
        .as_ref()
        .filter(|p| p.color.monochrome)
        .map(|p| p.name.clone());
    let effective_mono = adjustments.effective_monochrome();
    let treatment_locked_by_preset =
        preset_mono_name.is_some() && !adjustments.normalization.monochrome;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Treatment")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let selected_label = if effective_mono {
                "Monochrome"
            } else {
                "Color"
            };
            let combo_resp = ui
                .add_enabled_ui(!treatment_locked_by_preset, |ui| {
                    egui::ComboBox::from_id_salt("step2-treatment-select")
                        .width(STEP2_SELECT_WIDTH)
                        .selected_text(egui::RichText::new(selected_label).size(12.0))
                        .show_ui(ui, |ui| {
                            let color_tooltip = if let Some(ref name) = preset_mono_name {
                                format!(
                                    "Clear Step 2 Monochrome toggle (preset \"{name}\" will still keep the image Monochrome)"
                                )
                            } else {
                                "Full color development".to_string()
                            };
                            if ui
                                .selectable_label(!effective_mono, "Color")
                                .on_hover_text(color_tooltip)
                                .clicked()
                                && adjustments.normalization.monochrome
                            {
                                adjustments.normalization.monochrome = false;
                                res.changed = true;
                                res.needs_render = true;
                            }
                            let mono_tooltip = "Convert to Rec.709 monochrome (Step 2 WB, Channel Mixer & Step 3 B&W Mix still shape tonal contrast).";
                            if ui
                                .selectable_label(effective_mono, "Monochrome")
                                .on_hover_text(mono_tooltip)
                                .clicked()
                                && !adjustments.normalization.monochrome
                            {
                                adjustments.normalization.monochrome = true;
                                res.changed = true;
                                res.needs_render = true;
                            }
                        })
                })
                .inner
                .response;
            if let Some(ref name) = preset_mono_name {
                if treatment_locked_by_preset {
                    combo_resp.on_disabled_hover_text(format!(
                        "Active preset \"{name}\" enforces Monochrome — clear or switch preset in Step 3 to return to Color"
                    ));
                }
            }
        });
    });
    if let Some(ref name) = preset_mono_name {
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(format!("Monochrome active via preset \"{name}\"."))
                .size(11.5)
                .weak(),
        );
    }
    ui.add_space(6.0);

    // 1. Promoted 1-line Color Profile select above White Balance.
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Color Profile")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;

            // Compact SVG camera-default menu button (`⋮`).
            let has_model = camera_model_label.is_some();
            let current_pair = (
                adjustments.normalization.color_profile,
                adjustments.normalization.wb_range,
            );
            let matches_default = tech_ctx.camera_default == Some(current_pair);
            let menu_tooltip = match (&camera_model_label, tech_ctx.camera_default) {
                (Some(name), Some((p, r))) => format!(
                    "Camera default for {name}: {} · {} WB (click to change or clear)",
                    p.short_label(),
                    r.label()
                ),
                (Some(name), None) => format!("Save current Color Profile as default for {name}"),
                (None, _) => "Camera model unavailable in EXIF".to_string(),
            };
            icons::more_menu_button(ui, has_model, matches_default, &menu_tooltip, |menu_ui| {
                menu_ui.set_min_width(210.0);
                if let Some(name) = camera_model_label.as_deref() {
                    let set_label = format!(
                        "Set {} ({} WB) as default for {name}",
                        current_pair.0.short_label(),
                        current_pair.1.label()
                    );
                    if menu_ui.button(set_label).clicked() {
                        res.set_camera_default = Some(current_pair);
                        menu_ui.close();
                    }
                    if let Some((def_p, def_r)) = tech_ctx.camera_default {
                        let clear_label = format!(
                            "Clear default for {name} ({} · {})",
                            def_p.short_label(),
                            def_r.label()
                        );
                        if menu_ui.button(clear_label).clicked() {
                            res.clear_camera_default = true;
                            menu_ui.close();
                        }
                    }
                }
            });

            let mut picked_profile: Option<ColorProfile> = None;
            let profile_resp = ui
                .add_enabled_ui(!negative_inverted, |ui| {
                    egui::ComboBox::from_id_salt("step2-color-profile-select")
                        .width(STEP2_SELECT_WIDTH)
                        .selected_text(
                            egui::RichText::new(adjustments.normalization.color_profile.short_label())
                                .size(12.0),
                        )
                        .show_ui(ui, |ui| {
                            for profile in [
                                ColorProfile::CameraDefault,
                                ColorProfile::RawSensorIdentity,
                            ] {
                                let tooltip = match profile {
                                    ColorProfile::CameraDefault if !has_camera_matrix => {
                                        "Standard visible-light color matrix from camera metadata. Note: LibRaw has no color matrix for this camera, so Camera already uses identity."
                                    }
                                    ColorProfile::CameraDefault => {
                                        "Standard visible-light color matrix from camera metadata (for unmodified cameras or full-spectrum bodies with a UV/IR-cut hot-mirror filter)."
                                    }
                                    ColorProfile::RawSensorIdentity => {
                                        "Bypasses the standard IR-cut color matrix so infrared, UV, and full-spectrum channels keep full separation without clipping. Automatically enables Wide WB range."
                                    }
                                };
                                let selected = adjustments.normalization.color_profile == profile;
                                if ui
                                    .selectable_label(selected, profile.short_label())
                                    .on_hover_text(tooltip)
                                    .clicked()
                                    && !selected
                                {
                                    picked_profile = Some(profile);
                                }
                            }
                        })
                })
                .inner
                .response;
            if negative_inverted {
                profile_resp.on_disabled_hover_text(
                    "Film Negative inversion active — sensor matrix is bypassed",
                );
            }

            if let Some(profile) = picked_profile {
                let norm = &mut adjustments.normalization;
                norm.color_profile = profile;
                match profile {
                    ColorProfile::RawSensorIdentity => {
                        norm.color_profile_explicit = false;
                        if norm.wb_range != WbRange::Wide {
                            let (next_t, next_ti) = pipeline::rescale_wb_sliders_for_range(
                                norm.wb_temperature,
                                norm.wb_tint,
                                norm.wb_range,
                                WbRange::Wide,
                            );
                            norm.wb_temperature = next_t;
                            norm.wb_tint = next_ti;
                            norm.wb_range = WbRange::Wide;
                        }
                        wb_ui.request_full_spectrum_open(true);
                        wb_ui.last_seen_profile = Some(ColorProfile::RawSensorIdentity);
                    }
                    ColorProfile::CameraDefault => {
                        // Persist explicit Camera choice when overriding a RawSensor camera default.
                        norm.color_profile_explicit = matches!(
                            tech_ctx.camera_default,
                            Some((ColorProfile::RawSensorIdentity, _))
                        );
                        if norm.wb_range == WbRange::Wide
                            && pipeline::wb_sliders_fit_standard(
                                norm.wb_temperature,
                                norm.wb_tint,
                            )
                        {
                            let (next_t, next_ti) = pipeline::rescale_wb_sliders_for_range(
                                norm.wb_temperature,
                                norm.wb_tint,
                                WbRange::Wide,
                                WbRange::Standard,
                            );
                            norm.wb_temperature = next_t;
                            norm.wb_tint = next_ti;
                            norm.wb_range = WbRange::Standard;
                        }
                        wb_ui.last_seen_profile = Some(ColorProfile::CameraDefault);
                    }
                }
                res.profile_manually_changed = true;
                res.changed = true;
                res.needs_render = true;
            }
        });
    });

    if negative_inverted {
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new("Film Negative inversion active — sensor matrix bypassed.")
                .size(11.5)
                .weak(),
        );
    } else if !has_camera_matrix {
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new("Camera matrix unavailable in LibRaw (identity fallback).")
                .size(11.5)
                .weak(),
        );
    }

    // 1b. Combined 1-click Auto WB & Tone button (sequential WB -> Tone pass).
    let any_auto_in_flight = tech_ctx.auto_wb_and_tone_in_flight
        || tech_ctx.auto_wb_in_flight
        || tech_ctx.auto_tone_in_flight;
    ui.add_space(8.0);
    let combined_label = if tech_ctx.auto_wb_and_tone_in_flight {
        "Auto WB & Tone…"
    } else {
        "Auto WB & Tone"
    };
    if ui
        .add_enabled(
            !any_auto_in_flight,
            egui::Button::new(egui::RichText::new(combined_label).size(12.5))
                .min_size(egui::vec2(ui.available_width(), 26.0)),
        )
        .on_hover_text(
            "Automatically neutralize White Balance first, then tune Exposure, Contrast, Highlights, Shadows, Whites, and Blacks in one pass",
        )
        .clicked()
    {
        res.auto_wb_and_tone = true;
    }

    ui.add_space(8.0);

    // 2. White Balance section (Reset WB, Auto, Pipette (W), Temp & Tint).
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("White Balance")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let pipette_tooltip = if wb_ui.wb_pipette_active {
                "Exit White Balance Pipette (W / Esc)"
            } else {
                "Pick White Balance from a neutral area in the image (W)"
            };
            if icons::icon_toggle_button(
                ui,
                StepIcon::Pipette,
                wb_ui.wb_pipette_active,
                true,
                pipette_tooltip,
            )
            .clicked()
            {
                wb_ui.wb_pipette_active = !wb_ui.wb_pipette_active;
            }

            ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
            let auto_label = if tech_ctx.auto_wb_in_flight {
                "Auto…"
            } else {
                "Auto"
            };
            if ui
                .add_enabled(
                    !any_auto_in_flight,
                    egui::Button::new(egui::RichText::new(auto_label).size(11.0)),
                )
                .on_hover_text(
                    "Automatically neutralize color cast in camera-linear RGB (works for both visible light and full-spectrum/IR)",
                )
                .clicked()
            {
                res.auto_wb = true;
            }

            let wb_modified = adjustments.normalization.wb_custom_mul.is_some()
                || adjustments.normalization.wb_temperature != 0.0
                || adjustments.normalization.wb_tint != 0.0;
            if wb_modified
                && ui
                    .button(egui::RichText::new("Reset WB").size(11.0))
                    .on_hover_text(
                        "Reset white balance multipliers, Temperature, and Tint back to As Shot",
                    )
                    .clicked()
            {
                adjustments.normalization.wb_custom_mul = None;
                adjustments.normalization.wb_temperature = 0.0;
                adjustments.normalization.wb_tint = 0.0;
                changed = true;
            }
        });
    });
    ui.add_space(3.0);
    indented_section(ui, |ui| {
        changed |= gradient_slider(
            ui,
            "Temperature",
            &mut adjustments.normalization.wb_temperature,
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
            &mut adjustments.normalization.wb_tint,
            SLIDER_MIN..=SLIDER_MAX,
            1.0,
            SliderFormat::Integer,
            [
                egui::Color32::from_rgb(0x3C, 0xA8, 0x5A),
                egui::Color32::from_rgb(0x80, 0x7C, 0x84),
                egui::Color32::from_rgb(0xC9, 0x4B, 0xB8),
            ],
        );

        // 3. Collapsible Full-Spectrum & Advanced WB drawer.
        // Active dot reflects actual Full-Spectrum/Wide configuration (not an
        // ordinary visible-light WB pipette click).
        let fs_active = adjustments.normalization.color_profile != ColorProfile::CameraDefault
            || adjustments.normalization.wb_range != WbRange::Standard;
        let fs_header = if fs_active {
            "Full-Spectrum & Advanced WB •"
        } else {
            "Full-Spectrum & Advanced WB"
        };
        ui.add_space(2.0);
        let forced_open = wb_ui.pending_full_spectrum_open.take();
        let collapsing = egui::CollapsingHeader::new(
            egui::RichText::new(fs_header).size(12.5).weak().strong(),
        )
        .id_salt("step2-full-spectrum-advanced")
        .default_open(false)
        .open(forced_open)
        .show(ui, |ui| {
                ui.add_space(3.0);

                // 3a. Decoupled Step 2 IR / Filter Presets.
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("IR / Filter Preset").size(12.0).weak())
                        .on_hover_text(
                            "Optical filter starting points (Profile, WB Range, WB, and Channel Swap). Completely independent from Step 3 creative look presets.",
                        );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().button_padding = egui::vec2(6.0, 1.0);
                        if ui
                            .button(egui::RichText::new("Save…").size(11.0))
                            .on_hover_text(
                                "Save current Color Profile, WB Range, WB, and Channel Swap as a reusable Filter Preset",
                            )
                            .clicked()
                        {
                            wb_ui.save_ir_profile_open = true;
                            wb_ui.save_ir_profile_name.clear();
                            wb_ui.save_ir_profile_use_auto_wb = false;
                            wb_ui.save_ir_profile_error = None;
                        }
                    });
                });
                ui.add_space(2.0);
                let mut applied_profile: Option<&IrProfileDefinition> = None;
                let mut delete_target: Option<(String, PathBuf)> = None;
                egui::ComboBox::from_id_salt("step2-ir-profile-combo")
                    .width(ui.available_width())
                    .selected_text("Apply IR / filter preset…")
                    .show_ui(ui, |ui| {
                        let builtins: Vec<&IrProfileDefinition> = tech_ctx
                            .ir_profiles
                            .iter()
                            .filter(|p| p.builtin)
                            .collect();
                        let user_profiles: Vec<&IrProfileDefinition> = tech_ctx
                            .ir_profiles
                            .iter()
                            .filter(|p| !p.builtin)
                            .collect();

                        for profile in builtins {
                            let subtitle = match (&profile.wb, &profile.channel_swap) {
                                (IrWbMode::Auto, IrChannelSwap::RedBlue) => "Auto WB · R↔B",
                                (IrWbMode::Auto, _) => "Auto WB",
                                (IrWbMode::AsShot, _) => "As Shot",
                                (IrWbMode::Custom { .. }, _) => "Custom WB",
                            };
                            if ui
                                .selectable_label(
                                    false,
                                    format!("{}  ({})", profile.name, subtitle),
                                )
                                .clicked()
                            {
                                applied_profile = Some(profile);
                            }
                        }

                        if !user_profiles.is_empty() {
                            ui.separator();
                            for profile in user_profiles {
                                ui.horizontal(|ui| {
                                    if ui.selectable_label(false, &profile.name).clicked() {
                                        applied_profile = Some(profile);
                                    }
                                    if let Some(path) = profile.path.as_ref() {
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().button_padding =
                                                    egui::vec2(4.0, 0.0);
                                                if ui
                                                    .small_button("×")
                                                    .on_hover_text("Delete saved filter preset")
                                                    .clicked()
                                                {
                                                    delete_target =
                                                        Some((profile.id.clone(), path.clone()));
                                                }
                                            },
                                        );
                                    }
                                });
                            }
                        }
                    });

                if let Some(profile) = applied_profile {
                    let needs_auto = profile.apply_to(adjustments, tech_ctx.camera_default);
                    wb_ui.last_seen_profile = Some(adjustments.normalization.color_profile);
                    if adjustments.normalization.color_profile == ColorProfile::RawSensorIdentity {
                        wb_ui.request_full_spectrum_open(true);
                    }
                    res.profile_manually_changed = true;
                    res.auto_wb |= needs_auto;
                    changed = true;
                }
                if let Some(target) = delete_target {
                    res.delete_ir_profile = Some(target);
                }

                // 3b. WB Slider Range (with seamless rescaling — zero visual jump).
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("WB Slider Range").size(12.0).weak())
                        .on_hover_text(
                            "Standard (±0.6 EV Temp / ±0.25 EV Tint) for normal light; Wide (±2.0 EV / ±1.0 EV) for strong infrared/UV casts. Switching rescales sliders seamlessly.",
                        );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for range in [WbRange::Wide, WbRange::Standard] {
                            let tooltip = match range {
                                WbRange::Standard => {
                                    "Fine precision (±0.6 EV Temp / ±0.25 EV Tint) for visible light"
                                }
                                WbRange::Wide => {
                                    "Extended range (±2.0 EV Temp / ±1.0 EV Tint) for full-spectrum, IR, and UV casts"
                                }
                            };
                            let selected = adjustments.normalization.wb_range == range;
                            if aspect_ratio_chip_with_tooltip(
                                ui,
                                range.label(),
                                selected,
                                true,
                                tooltip,
                            ) && !selected
                            {
                                let prev = adjustments.normalization.wb_range;
                                let (next_t, next_ti) = pipeline::rescale_wb_sliders_for_range(
                                    adjustments.normalization.wb_temperature,
                                    adjustments.normalization.wb_tint,
                                    prev,
                                    range,
                                );
                                adjustments.normalization.wb_temperature = next_t;
                                adjustments.normalization.wb_tint = next_ti;
                                adjustments.normalization.wb_range = range;
                                changed = true;
                            }
                        }
                    });
                });

                // 3c. Direct R / G / B Channel Multipliers (0.01..=64.0) + Effective readout.
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Channel Multipliers (R / G / B)")
                        .size(12.0)
                        .weak(),
                )
                .on_hover_text(
                    "Direct camera-linear RGB base gains (0.01–64.0). Temperature and Tint remain applied as a relative offset on top.",
                );
                ui.add_space(2.0);
                let default_mul = pipeline::green_normalized_multipliers(camera_wb);
                let mut mul = adjustments
                    .normalization
                    .wb_custom_mul
                    .unwrap_or(default_mul);
                let mut mul_changed = false;
                mul_changed |= wb_gain_slider(ui, "Red Gain", &mut mul[0], default_mul[0]);
                mul_changed |= wb_gain_slider(ui, "Green Gain", &mut mul[1], default_mul[1]);
                mul_changed |= wb_gain_slider(ui, "Blue Gain", &mut mul[2], default_mul[2]);
                if mul_changed {
                    adjustments.normalization.wb_custom_mul = Some([
                        mul[0].clamp(WB_MUL_MIN, WB_MUL_MAX),
                        mul[1].clamp(WB_MUL_MIN, WB_MUL_MAX),
                        mul[2].clamp(WB_MUL_MIN, WB_MUL_MAX),
                    ]);
                    changed = true;
                }

                let effective = pipeline::effective_green_normalized_multipliers(
                    camera_wb,
                    adjustments.normalization.wb_custom_mul,
                    adjustments.normalization.wb_temperature,
                    adjustments.normalization.wb_tint,
                    adjustments.normalization.wb_range,
                );
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(format!(
                        "Effective: R {:.2} · G {:.2} · B {:.2}",
                        effective[0], effective[1], effective[2]
                    ))
                    .size(11.5)
                    .weak(),
                )
                .on_hover_text("Green-normalized effective WB multipliers after Temperature & Tint");
            });
        collapsing
            .header_response
            .on_hover_cursor(egui::CursorIcon::PointingHand);
    });

    // Save IR / Filter Preset modal dialog (when open).
    if wb_ui.save_ir_profile_open {
        let mut close_modal = false;
        let mut do_save = false;
        egui::Modal::new(egui::Id::new("lowlab-save-ir-profile-modal")).show(ui.ctx(), |ui| {
            ui.set_min_width(320.0);
            ui.heading("Save Filter Preset");
            ui.label(
                egui::RichText::new(
                    "Saves Color Profile, WB Range, White Balance, and Channel Swap into $XDG_CONFIG_HOME/lowlab/ir_profiles/.",
                )
                .weak()
                .small(),
            );
            ui.add_space(8.0);
            ui.label(egui::RichText::new("Name").strong());
            let name_resp = ui.add(
                egui::TextEdit::singleline(&mut wb_ui.save_ir_profile_name)
                    .hint_text("e.g. Sony A6000 · Kolari 590nm")
                    .desired_width(f32::INFINITY),
            );
            if name_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                do_save = true;
            }
            ui.add_space(6.0);
            ui.checkbox(
                &mut wb_ui.save_ir_profile_use_auto_wb,
                "Use Auto WB instead of fixed channel gains",
            )
            .on_hover_text(
                "Leave unchecked to save this photo's exact calibrated WB gains, Temperature, and Tint.",
            );
            if let Some(err) = wb_ui.save_ir_profile_error.as_deref() {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::LIGHT_RED, err);
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Save").clicked() {
                    do_save = true;
                }
                if ui.button("Cancel").clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    close_modal = true;
                }
            });
        });

        if do_save {
            let trimmed = wb_ui.save_ir_profile_name.trim();
            if trimmed.is_empty() {
                wb_ui.save_ir_profile_error = Some("Please enter a name.".to_string());
            } else {
                let wb = if wb_ui.save_ir_profile_use_auto_wb {
                    IrWbMode::Auto
                } else {
                    let base_mul = adjustments
                        .normalization
                        .wb_custom_mul
                        .unwrap_or_else(|| pipeline::green_normalized_multipliers(camera_wb));
                    IrWbMode::Custom {
                        multipliers: base_mul,
                        temperature: adjustments.normalization.wb_temperature,
                        tint: adjustments.normalization.wb_tint,
                    }
                };
                res.save_ir_profile = Some(IrProfileSaveInput {
                    name: trimmed.to_string(),
                    color_profile: adjustments.normalization.color_profile,
                    wb_range: adjustments.normalization.wb_range,
                    wb,
                    channel_swap: IrChannelSwap::from_mixer(&adjustments.color.channel_mixer),
                });
                close_modal = true;
            }
        }
        if close_modal {
            wb_ui.save_ir_profile_open = false;
            wb_ui.save_ir_profile_error = None;
        }
    }

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Exposure & Tone")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
            let auto_label = if tech_ctx.auto_tone_in_flight {
                "Auto…"
            } else {
                "Auto"
            };
            if ui
                .add_enabled(
                    !any_auto_in_flight,
                    egui::Button::new(egui::RichText::new(auto_label).size(11.0)),
                )
                .on_hover_text(
                    "Automatically tune Exposure, Contrast, Highlights, Shadows, Whites, and Blacks in working linear RGB",
                )
                .clicked()
            {
                res.auto_tone = true;
            }
        });
    });
    ui.add_space(3.0);
    let normalization = &mut adjustments.normalization;
    indented_section(ui, |ui| {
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
    });

    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("Presence")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    indented_section(ui, |ui| {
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
    });

    res.changed |= changed;
    res.needs_render |= changed;
    res
}

fn aspect_ratio_chip_with_tooltip(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    enabled: bool,
    tooltip: &str,
) -> bool {
    let visuals = ui.visuals();
    let (fill, stroke, text_color) = if selected {
        (
            visuals.selection.bg_fill,
            visuals.selection.stroke,
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    };
    let original_padding = ui.spacing().button_padding;
    ui.spacing_mut().button_padding = egui::vec2(7.0, 2.5);
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(egui::RichText::new(label).size(11.5).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(3.0),
    );
    ui.spacing_mut().button_padding = original_padding;
    let response = if enabled {
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tooltip)
    } else {
        response.on_disabled_hover_text(tooltip)
    };
    enabled && response.clicked()
}

/// Logarithmic channel-multiplier slider (`WB_MUL_MIN..=WB_MUL_MAX`, `0.01..=64.0`)
/// for full-spectrum WB.
fn wb_gain_slider(ui: &mut egui::Ui, label: &str, value: &mut f32, default_val: f32) -> bool {
    let mut changed = false;
    let min = WB_MUL_MIN;
    let max = WB_MUL_MAX;
    let clamped_default = default_val.clamp(min, max);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        changed |= slider_header_with_default(
            ui,
            label,
            value,
            clamped_default,
            min..=max,
            0.01,
            SliderFormat::Decimal2,
            false,
        );
        let outcome = slider_track(
            ui,
            value,
            min..=max,
            TrackConfig {
                default_value: clamped_default,
                step: 0.01,
                logarithmic: true,
                background: TrackBackground::Neutral {
                    anchor_fraction: value_to_log_fraction(clamped_default, min, max),
                },
                tick_value: neutral_tick_value(min, max, clamped_default),
            },
        );
        changed |= outcome.changed;
    });
    ui.add_space(2.0);
    changed
}

#[derive(Default)]
struct ColorStepResult {
    changed: bool,
    open_presets_modal: bool,
}

fn show_color_grading_step(
    ui: &mut egui::Ui,
    color: &mut ColorGradingState,
    preset: &mut Option<AppliedPreset>,
    effective_monochrome: bool,
    color_ui: &mut ColorGradingUiState,
) -> ColorStepResult {
    let mut res = ColorStepResult::default();

    // 1. Presets bar (full-width highlighted button opening Step 3 modal gallery).
    ui.horizontal(|ui| {
        let has_preset = preset.is_some();
        let clear_w = if has_preset { 30.0 } else { 0.0 };
        let gap = if has_preset { 6.0 } else { 0.0 };
        ui.spacing_mut().item_spacing.x = gap;
        let btn_w = (ui.available_width() - clear_w - gap).max(96.0);
        let label = match preset.as_ref() {
            Some(p) => format!("Preset: {}", p.name),
            None => "Presets…".to_string(),
        };
        if highlight_action_button(
            ui,
            egui::vec2(btn_w, 30.0),
            &label,
            "Choose or save a Step 3 & 5 look preset (sliders stay neutral)",
        ) {
            res.open_presets_modal = true;
        }

        if has_preset {
            ui.spacing_mut().button_padding = egui::vec2(0.0, 0.0);
            if ui
                .add_sized(
                    egui::vec2(clear_w, 30.0),
                    egui::Button::new(egui::RichText::new("×").size(14.0)),
                )
                .on_hover_text("Clear active preset (keeps user slider corrections)")
                .clicked()
            {
                *preset = None;
                res.changed = true;
            }
        }
    });

    ui.add_space(8.0);
    if effective_monochrome {
        ui.label(
            egui::RichText::new(
                "Monochrome mode — shape tones with B&W Mix, Channel Mixer & Split Toning.",
            )
            .size(11.5)
            .weak(),
        );
    } else {
        ui.label(
            egui::RichText::new("Color")
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        ui.add_space(3.0);
        indented_section(ui, |ui| {
            res.changed |= adjustment_slider(
                ui,
                "Vibrance",
                &mut color.vibrance,
                SLIDER_MIN..=SLIDER_MAX,
                1.0,
                SliderFormat::Integer,
            );
            res.changed |= adjustment_slider(
                ui,
                "Saturation",
                &mut color.saturation,
                SLIDER_MIN..=SLIDER_MAX,
                1.0,
                SliderFormat::Integer,
            );
        });
    }

    // 2. Channel Mixer (with 1-click Full-Spectrum R↔B Swap).
    ui.add_space(4.0);
    let mixer_title = if color.channel_mixer.is_neutral() {
        "Channel Mixer"
    } else {
        "Channel Mixer •"
    };
    egui::CollapsingHeader::new(egui::RichText::new(mixer_title).size(13.0).weak().strong())
        .id_salt("step3-channel-mixer")
        .default_open(false)
        .show(ui, |ui| {
            res.changed |= show_channel_mixer_section(ui, &mut color.channel_mixer, color_ui);
        });

    // 3. HSL / Color Mixer (or 8-band Luminance-only B&W Mix in Monochrome mode).
    ui.add_space(2.0);
    if effective_monochrome {
        let bw_edited = color.hsl.bands().iter().any(|b| b.luminance != 0.0);
        let bw_title = if bw_edited { "B&W Mix •" } else { "B&W Mix" };
        egui::CollapsingHeader::new(egui::RichText::new(bw_title).size(13.0).weak().strong())
            .id_salt("step3-bw-mix")
            .default_open(true)
            .show(ui, |ui| {
                res.changed |= show_bw_mix_section(ui, &mut color.hsl);
            });
    } else {
        let hsl_title = if color.hsl.is_neutral() {
            "HSL / Color Mixer"
        } else {
            "HSL / Color Mixer •"
        };
        egui::CollapsingHeader::new(egui::RichText::new(hsl_title).size(13.0).weak().strong())
            .id_salt("step3-hsl")
            .default_open(false)
            .show(ui, |ui| {
                res.changed |= show_hsl_section(ui, &mut color.hsl, color_ui);
            });
    }

    // 4. Split Toning / Color Grading (Shadows / Midtones / Highlights + Balance).
    ui.add_space(2.0);
    let split_title = if color.split_toning.is_neutral() {
        "Split Toning"
    } else {
        "Split Toning •"
    };
    egui::CollapsingHeader::new(egui::RichText::new(split_title).size(13.0).weak().strong())
        .id_salt("step3-split-toning")
        .default_open(false)
        .show(ui, |ui| {
            res.changed |= show_split_toning_section(ui, &mut color.split_toning, color_ui);
        });

    // 5. RGB & Channel Tone Curves.
    ui.add_space(2.0);
    let curves_title = if color.curves.is_neutral() {
        "Tone Curves"
    } else {
        "Tone Curves •"
    };
    egui::CollapsingHeader::new(egui::RichText::new(curves_title).size(13.0).weak().strong())
        .id_salt("step3-curves")
        .default_open(false)
        .show(ui, |ui| {
            let preset_curves = preset.as_ref().map(|p| &p.color.curves);
            res.changed |= curve_widget::show(
                ui,
                &mut color.curves,
                preset_curves,
                &mut color_ui.curve_state,
            );
        });

    res
}

fn show_channel_mixer_section(
    ui: &mut egui::Ui,
    mixer: &mut ChannelMixerState,
    color_ui: &mut ColorGradingUiState,
) -> bool {
    let mut changed = false;

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let is_rb = *mixer == ChannelMixerState::rb_swap();
        if aspect_ratio_chip(ui, "R ↔ B Swap", is_rb) {
            *mixer = if is_rb {
                ChannelMixerState::default()
            } else {
                ChannelMixerState::rb_swap()
            };
            changed = true;
        }
        let is_rg = *mixer == ChannelMixerState::rg_swap();
        if aspect_ratio_chip(ui, "R ↔ G", is_rg) {
            *mixer = if is_rg {
                ChannelMixerState::default()
            } else {
                ChannelMixerState::rg_swap()
            };
            changed = true;
        }
        let is_gb = *mixer == ChannelMixerState::gb_swap();
        if aspect_ratio_chip(ui, "G ↔ B", is_gb) {
            *mixer = if is_gb {
                ChannelMixerState::default()
            } else {
                ChannelMixerState::gb_swap()
            };
            changed = true;
        }
        if !mixer.is_neutral() && aspect_ratio_chip(ui, "Reset", false) {
            *mixer = ChannelMixerState::default();
            changed = true;
        }
    });

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (tab, label) in [
            (MixerChannelTab::Red, "Output R"),
            (MixerChannelTab::Green, "Output G"),
            (MixerChannelTab::Blue, "Output B"),
        ] {
            if aspect_ratio_chip(ui, label, color_ui.mixer_channel == tab) {
                color_ui.mixer_channel = tab;
            }
        }
    });
    ui.add_space(4.0);

    let row = match color_ui.mixer_channel {
        MixerChannelTab::Red => &mut mixer.red,
        MixerChannelTab::Green => &mut mixer.green,
        MixerChannelTab::Blue => &mut mixer.blue,
    };
    changed |= adjustment_slider(
        ui,
        "Red",
        &mut row[0],
        MIXER_MIN..=MIXER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Green",
        &mut row[1],
        MIXER_MIN..=MIXER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Blue",
        &mut row[2],
        MIXER_MIN..=MIXER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    changed
}

/// Hue anchor angles (degrees) matching `pipeline::grade::HSL_ANCHORS`.
const HSL_BAND_ANCHORS: [f32; 8] = [0.0, 30.0, 60.0, 120.0, 180.0, 240.0, 280.0, 320.0];

const HSL_DOT_COLORS: [egui::Color32; 8] = [
    egui::Color32::from_rgb(0xE0, 0x4A, 0x4A), // Red
    egui::Color32::from_rgb(0xE8, 0x8A, 0x35), // Orange
    egui::Color32::from_rgb(0xDF, 0xC8, 0x3A), // Yellow
    egui::Color32::from_rgb(0x4E, 0xB8, 0x5A), // Green
    egui::Color32::from_rgb(0x42, 0xB8, 0xC4), // Aqua
    egui::Color32::from_rgb(0x4B, 0x84, 0xE6), // Blue
    egui::Color32::from_rgb(0x96, 0x5C, 0xE0), // Purple
    egui::Color32::from_rgb(0xD8, 0x52, 0xA8), // Magenta
];

/// Computes the 3-stop gradient `[left (-100), center (0), right (+100)]`
/// visually representing an HSL slider for `band_index` and `tab`.
fn hsl_gradient_stops(band_index: usize, tab: HslTab) -> [egui::Color32; 3] {
    let hue = HSL_BAND_ANCHORS.get(band_index).copied().unwrap_or(0.0);
    match tab {
        HslTab::Hue => [
            hsl_to_color32(hue - 30.0, 0.72, 0.54),
            hsl_to_color32(hue, 0.72, 0.54),
            hsl_to_color32(hue + 30.0, 0.72, 0.54),
        ],
        HslTab::Saturation => [
            hsl_to_color32(hue, 0.0, 0.48),
            hsl_to_color32(hue, 0.46, 0.50),
            hsl_to_color32(hue, 0.92, 0.54),
        ],
        HslTab::Luminance => [
            hsl_to_color32(hue, 0.55, 0.16),
            hsl_to_color32(hue, 0.68, 0.50),
            hsl_to_color32(hue, 0.65, 0.86),
        ],
    }
}

fn hsl_to_color32(h_deg: f32, s: f32, l: f32) -> egui::Color32 {
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let h_prime = h_deg.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (h_prime.rem_euclid(2.0) - 1.0).abs());
    let (r1, g1, b1) = if h_prime < 1.0 {
        (c, x, 0.0)
    } else if h_prime < 2.0 {
        (x, c, 0.0)
    } else if h_prime < 3.0 {
        (0.0, c, x)
    } else if h_prime < 4.0 {
        (0.0, x, c)
    } else if h_prime < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let m = l - 0.5 * c;
    let to_u8 = |v: f32| -> u8 { ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8 };
    egui::Color32::from_rgb(to_u8(r1), to_u8(g1), to_u8(b1))
}

fn show_bw_mix_section(ui: &mut egui::Ui, hsl: &mut HslState) -> bool {
    let mut changed = false;
    let has_luma_edits = hsl.bands().iter().any(|b| b.luminance != 0.0);
    if has_luma_edits {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Luminance by source hue").size(11.5).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                if ui
                    .button(egui::RichText::new("Reset").size(11.0))
                    .on_hover_text("Reset all 8 B&W Mix luminance sliders to 0")
                    .clicked()
                {
                    for idx in 0..8 {
                        if let Some(band) = hsl.band_mut(idx) {
                            band.luminance = 0.0;
                        }
                    }
                    changed = true;
                }
            });
        });
        ui.add_space(4.0);
    }

    for (idx, &band_name) in HslState::BAND_NAMES.iter().enumerate() {
        let Some(band) = hsl.band_mut(idx) else {
            continue;
        };
        let stops = hsl_gradient_stops(idx, HslTab::Luminance);
        changed |= color_dot_gradient_slider(
            ui,
            band_name,
            HSL_DOT_COLORS[idx],
            &mut band.luminance,
            SLIDER_MIN..=SLIDER_MAX,
            stops,
        );
    }

    changed
}

fn show_hsl_section(
    ui: &mut egui::Ui,
    hsl: &mut HslState,
    color_ui: &mut ColorGradingUiState,
) -> bool {
    let mut changed = false;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (tab, label) in [
            (HslTab::Hue, "Hue"),
            (HslTab::Saturation, "Saturation"),
            (HslTab::Luminance, "Luminance"),
        ] {
            if aspect_ratio_chip(ui, label, color_ui.hsl_tab == tab) {
                color_ui.hsl_tab = tab;
            }
        }
        if !hsl.is_neutral() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                if ui.button(egui::RichText::new("Reset").size(11.0)).clicked() {
                    *hsl = HslState::default();
                    changed = true;
                }
            });
        }
    });

    ui.add_space(4.0);
    for (idx, &band_name) in HslState::BAND_NAMES.iter().enumerate() {
        let Some(band) = hsl.band_mut(idx) else {
            continue;
        };
        let value = match color_ui.hsl_tab {
            HslTab::Hue => &mut band.hue,
            HslTab::Saturation => &mut band.saturation,
            HslTab::Luminance => &mut band.luminance,
        };
        let stops = hsl_gradient_stops(idx, color_ui.hsl_tab);
        changed |= color_dot_gradient_slider(
            ui,
            band_name,
            HSL_DOT_COLORS[idx],
            value,
            SLIDER_MIN..=SLIDER_MAX,
            stops,
        );
    }

    changed
}

fn color_dot_gradient_slider(
    ui: &mut egui::Ui,
    label: &str,
    dot_color: egui::Color32,
    value: &mut f32,
    range: RangeInclusive<f32>,
    stops: [egui::Color32; 3],
) -> bool {
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.horizontal(|ui| {
            let (dot_rect, _) =
                ui.allocate_exact_size(egui::vec2(10.0, 14.0), egui::Sense::hover());
            ui.painter()
                .circle_filled(dot_rect.center(), 4.0, dot_color);
            changed |= slider_header(ui, label, value, range.clone(), 1.0, SliderFormat::Integer);
        });
        changed |= gradient_track(ui, value, range, 1.0, stops);
    });
    ui.add_space(2.0);
    changed
}

fn split_zone_tint(toning: &SplitToningState, zone: SplitZoneTab) -> &ToneTint {
    match zone {
        SplitZoneTab::Shadows => &toning.shadows,
        SplitZoneTab::Midtones => &toning.midtones,
        SplitZoneTab::Highlights => &toning.highlights,
    }
}

fn split_zone_tint_mut(toning: &mut SplitToningState, zone: SplitZoneTab) -> &mut ToneTint {
    match zone {
        SplitZoneTab::Shadows => &mut toning.shadows,
        SplitZoneTab::Midtones => &mut toning.midtones,
        SplitZoneTab::Highlights => &mut toning.highlights,
    }
}

fn show_split_toning_section(
    ui: &mut egui::Ui,
    toning: &mut SplitToningState,
    color_ui: &mut ColorGradingUiState,
) -> bool {
    let mut changed = false;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (zone, label) in [
            (SplitZoneTab::Shadows, "Shadows"),
            (SplitZoneTab::Midtones, "Midtones"),
            (SplitZoneTab::Highlights, "Highlights"),
        ] {
            let edited = !split_zone_tint(toning, zone).is_neutral();
            let chip_label = if edited {
                format!("{label} •")
            } else {
                label.to_string()
            };
            let resp = chip_button(ui, &chip_label, color_ui.split_zone == zone)
                .on_hover_text("Click to edit · Double-click to reset this zone");
            if resp.double_clicked() {
                color_ui.split_zone = zone;
                let target = split_zone_tint_mut(toning, zone);
                if !target.is_neutral() {
                    *target = ToneTint::default();
                    changed = true;
                }
            } else if resp.clicked() {
                color_ui.split_zone = zone;
            }
        }
    });

    let active_tint = split_zone_tint_mut(toning, color_ui.split_zone);

    ui.add_space(4.0);
    changed |= tint_wheel(ui, active_tint);
    ui.add_space(4.0);
    changed |= adjustment_slider_default(
        ui,
        "Hue",
        &mut active_tint.hue,
        0.0,
        TONE_HUE_MIN..=TONE_HUE_MAX,
        1.0,
        SliderFormat::HueDegrees,
    );
    changed |= adjustment_slider_default(
        ui,
        "Saturation",
        &mut active_tint.saturation,
        0.0,
        TONE_SAT_MIN..=TONE_SAT_MAX,
        1.0,
        SliderFormat::UnsignedInt,
    );
    changed |= adjustment_slider(
        ui,
        "Balance",
        &mut toning.balance,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    changed
}

/// Interactive 2D circular hue/saturation tint wheel (center = neutral `(0, 0)`).
fn tint_wheel(ui: &mut egui::Ui, tint: &mut ToneTint) -> bool {
    let mut changed = false;
    let diameter = 128.0_f32.min(ui.available_width().max(96.0));
    let radius = diameter * 0.5 - 4.0;

    let mut wheel_rect = egui::Rect::NOTHING;
    ui.horizontal(|ui| {
        let pad_left = ((ui.available_width() - diameter) * 0.5).max(0.0);
        if pad_left > 0.0 {
            ui.add_space(pad_left);
        }
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(diameter, diameter), egui::Sense::click_and_drag());
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        wheel_rect = rect;

        let center = rect.center();
        if response.double_clicked() {
            if !tint.is_neutral() {
                *tint = ToneTint::default();
                changed = true;
            }
        } else if response.dragged() || response.clicked() {
            if let Some(pos) = response.interact_pointer_pos() {
                let dx = pos.x - center.x;
                let dy = -(pos.y - center.y);
                let dist = (dx * dx + dy * dy).sqrt();
                let sat = ((dist / radius.max(1.0)) * 100.0).clamp(0.0, 100.0);
                let hue = dy.atan2(dx).to_degrees().rem_euclid(360.0);
                tint.hue = hue.round().rem_euclid(360.0);
                tint.saturation = sat.round();
                changed = true;
            }
        }

        let painter = ui.painter();
        // Paint smooth radial hue wheel mesh (neutral dark center -> saturated hue rim).
        let segments = 48usize;
        let mut mesh = egui::epaint::Mesh::default();
        let center_color = egui::Color32::from_rgb(0x2B, 0x2D, 0x33);
        mesh.vertices.push(egui::epaint::Vertex {
            pos: center,
            uv: egui::epaint::WHITE_UV,
            color: center_color,
        });
        for i in 0..=segments {
            let deg = (i as f32 / segments as f32) * 360.0;
            let rad = deg.to_radians();
            let pos = egui::pos2(center.x + radius * rad.cos(), center.y - radius * rad.sin());
            let rim_color = hue_deg_to_color32(deg);
            mesh.vertices.push(egui::epaint::Vertex {
                pos,
                uv: egui::epaint::WHITE_UV,
                color: rim_color,
            });
            if i > 0 {
                mesh.indices.extend_from_slice(&[0, i as u32, (i + 1) as u32]);
            }
        }
        painter.add(egui::Shape::mesh(mesh));
        painter.circle_stroke(
            center,
            radius,
            egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 50)),
        );
        // Subtle neutral center crosshair.
        let cross = egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 80));
        painter.line_segment(
            [egui::pos2(center.x - 4.0, center.y), egui::pos2(center.x + 4.0, center.y)],
            cross,
        );
        painter.line_segment(
            [egui::pos2(center.x, center.y - 4.0), egui::pos2(center.x, center.y + 4.0)],
            cross,
        );

        // Current puck.
        let puck_r = (tint.saturation.clamp(0.0, 100.0) / 100.0) * radius;
        let puck_rad = tint.hue.to_radians();
        let puck = egui::pos2(
            center.x + puck_r * puck_rad.cos(),
            center.y - puck_r * puck_rad.sin(),
        );
        painter.circle(
            puck,
            5.5,
            egui::Color32::WHITE,
            egui::Stroke::new(1.5, egui::Color32::from_rgb(0x14, 0x16, 0x1A)),
        );
        response.on_hover_text("Drag to tint · Double-click to reset");
    });

    let _ = wheel_rect;
    changed
}

fn hue_deg_to_color32(h_deg: f32) -> egui::Color32 {
    let h = h_deg.rem_euclid(360.0) / 60.0;
    let x = 1.0 - (h.rem_euclid(2.0) - 1.0).abs();
    let (r, g, b) = if h < 1.0 {
        (1.0, x, 0.0)
    } else if h < 2.0 {
        (x, 1.0, 0.0)
    } else if h < 3.0 {
        (0.0, 1.0, x)
    } else if h < 4.0 {
        (0.0, x, 1.0)
    } else if h < 5.0 {
        (x, 0.0, 1.0)
    } else {
        (1.0, 0.0, x)
    };
    // Keep wheel pleasant on dark UI without garish neon clipping.
    let mix = |c: f32| -> u8 { ((0.22 + 0.65 * c) * 255.0).round().clamp(0.0, 255.0) as u8 };
    egui::Color32::from_rgb(mix(r), mix(g), mix(b))
}

#[derive(Default)]
struct MasksStepResult {
    changed: bool,
    needs_render: bool,
}

enum MaskAction {
    Duplicate { idx: usize, invert: bool },
    Delete { idx: usize },
}

enum ComponentAction {
    Duplicate { idx: usize, invert: bool },
    Delete { idx: usize },
}

fn show_masks_step(
    ui: &mut egui::Ui,
    masks: &mut MasksState,
    effective_monochrome: bool,
    masks_ui: &mut MasksUiState,
) -> MasksStepResult {
    let mut res = MasksStepResult::default();

    // Reconcile selection against current mask list (e.g., after Reset or file switch).
    if masks_ui
        .selected_mask_id
        .is_some_and(|id| !masks.items.iter().any(|m| m.id == id))
    {
        masks_ui.selected_mask_id = masks.items.first().map(|m| m.id);
        masks_ui.selected_component_id = None;
    } else if masks_ui.selected_mask_id.is_none() && !masks.items.is_empty() {
        masks_ui.selected_mask_id = masks.items.first().map(|m| m.id);
    }

    // 1. Masks headline + "+" creation menu.
    let can_add_mask = masks.items.len() < MAX_MASKS;
    let heading = if masks.items.is_empty() {
        "Masks".to_string()
    } else {
        format!("Masks ({})", masks.items.len())
    };
    let add_tooltip = if can_add_mask {
        "Add mask"
    } else {
        "Maximum number of masks reached"
    };
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(heading)
                .size(GROUP_HEADER_SIZE)
                .weak()
                .strong(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            icons::plus_menu_button(ui, can_add_mask, add_tooltip, |menu_ui| {
                if let Some(shape) = show_mask_shape_menu(menu_ui) {
                    let name = masks.next_mask_name();
                    let new_mask = LocalMask::new(name, shape);
                    let mask_id = new_mask.id;
                    let comp_id = new_mask.components.first().map(|c| c.id);
                    masks.items.push(new_mask);
                    masks_ui.selected_mask_id = Some(mask_id);
                    masks_ui.selected_component_id = comp_id;
                    masks_ui.mask_accordion_open = true;
                    masks_ui.component_accordion_open = true;
                    res.changed = true;
                    res.needs_render = true;
                }
            });
        });
    });

    if masks.items.is_empty() {
        ui.add_space(6.0);
        indented_section(ui, |ui| {
            ui.label(
                egui::RichText::new(
                    "Click + to create a Linear Gradient, Radial Gradient, Brush, or Luminance Range mask.",
                )
                .size(12.0)
                .weak(),
            );
        });
        return res;
    }

    // 2. Overlay visualization controls (kept above the mask list so they stay
    // reachable even when a mask's Local Adjustments accordion is expanded).
    ui.add_space(4.0);
    indented_section(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if aspect_ratio_chip(ui, "Overlay (O)", masks_ui.show_overlay) {
                masks_ui.show_overlay = !masks_ui.show_overlay;
                res.needs_render = true;
            }
            if ui
                .checkbox(&mut masks_ui.auto_show_overlay, "Auto while editing")
                .on_hover_text("Automatically display red mask overlay while dragging handles, painting, or adjusting luminance range")
                .changed()
            {
                res.needs_render = true;
            }
        });
    });

    ui.add_space(6.0);

    // 3. Mask list (with inline accordion for Opacity, Components & Local Adjustments).
    let can_duplicate_mask = masks.items.len() < MAX_MASKS;
    let mut pending_mask_action: Option<MaskAction> = None;

    indented_section(ui, |ui| {
        for (idx, mask) in masks.items.iter_mut().enumerate() {
            ui.push_id(mask.id, |ui| {
                let is_selected = masks_ui.selected_mask_id == Some(mask.id);
                let is_expanded = is_selected && masks_ui.mask_accordion_open;

                let row_fill = if is_selected {
                    ui.visuals().selection.bg_fill.gamma_multiply(0.45)
                } else {
                    egui::Color32::TRANSPARENT
                };
                let row_stroke = if is_selected {
                    egui::Stroke::new(1.0, ui.visuals().selection.stroke.color)
                } else {
                    egui::Stroke::NONE
                };

                egui::Frame::NONE
                    .fill(row_fill)
                    .stroke(row_stroke)
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(4, 3))
                    .show(ui, |ui| {
                        // Header row: chevron + eye + full-width clickable/right-clickable label.
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;

                            let chevron_tooltip = if is_expanded {
                                "Collapse mask details"
                            } else {
                                "Expand mask details"
                            };
                            if accordion_chevron(ui, is_expanded, chevron_tooltip).clicked() {
                                if is_selected {
                                    masks_ui.mask_accordion_open = !masks_ui.mask_accordion_open;
                                } else {
                                    masks_ui.selected_mask_id = Some(mask.id);
                                    masks_ui.selected_component_id =
                                        mask.components.first().map(|c| c.id);
                                    masks_ui.mask_accordion_open = true;
                                    res.needs_render = true;
                                }
                            }

                            if icons::eye_toggle_button(
                                ui,
                                mask.enabled,
                                if mask.enabled {
                                    "Hide mask effect"
                                } else {
                                    "Enable mask effect"
                                },
                            )
                            .clicked()
                            {
                                mask.enabled = !mask.enabled;
                                res.changed = true;
                                res.needs_render = true;
                            }

                            if masks_ui.renaming_mask_id == Some(mask.id) {
                                let edit_resp = ui.add(
                                    egui::TextEdit::singleline(&mut masks_ui.rename_buffer)
                                        .desired_width(ui.available_width().max(60.0))
                                        .font(egui::FontId::proportional(12.5)),
                                );
                                if masks_ui.rename_focus_pending {
                                    edit_resp.request_focus();
                                    masks_ui.rename_focus_pending = false;
                                }
                                let cancel = ui.input(|i| i.key_pressed(egui::Key::Escape));
                                let commit = edit_resp.lost_focus()
                                    || ui.input(|i| i.key_pressed(egui::Key::Enter));
                                if cancel {
                                    masks_ui.renaming_mask_id = None;
                                } else if commit {
                                    let trimmed = masks_ui.rename_buffer.trim();
                                    if !trimmed.is_empty() && trimmed != mask.name {
                                        mask.name = trimmed.to_string();
                                        res.changed = true;
                                    }
                                    masks_ui.renaming_mask_id = None;
                                }
                            } else {
                                let mut label_text = mask.name.clone();
                                if mask.invert {
                                    label_text.push_str(" (inv)");
                                }
                                if !mask.adjustments.is_neutral() {
                                    label_text.push_str(" •");
                                }
                                let text_color = if !mask.enabled {
                                    ui.visuals().weak_text_color()
                                } else if is_selected {
                                    ui.visuals().strong_text_color()
                                } else {
                                    ui.visuals().text_color()
                                };
                                let label_resp = row_clickable_label(
                                    ui,
                                    &label_text,
                                    12.5,
                                    text_color,
                                    "Click to select · Double-click to rename · Right-click for options",
                                );
                                if label_resp.double_clicked() {
                                    masks_ui.selected_mask_id = Some(mask.id);
                                    masks_ui.renaming_mask_id = Some(mask.id);
                                    masks_ui.rename_buffer = mask.name.clone();
                                    masks_ui.rename_focus_pending = true;
                                } else if label_resp.clicked() && !is_selected {
                                    masks_ui.selected_mask_id = Some(mask.id);
                                    masks_ui.selected_component_id =
                                        mask.components.first().map(|c| c.id);
                                    res.needs_render = true;
                                }
                                label_resp.context_menu(|menu_ui| {
                                    show_mask_context_menu(
                                        menu_ui,
                                        idx,
                                        mask,
                                        can_duplicate_mask,
                                        &mut pending_mask_action,
                                        &mut res,
                                    );
                                });
                            }
                        });

                        // Accordion body: Opacity, Components (with nested component
                        // accordions) & Local Adjustments.
                        if is_expanded {
                            show_mask_accordion_body(
                                ui,
                                mask,
                                effective_monochrome,
                                masks_ui,
                                &mut res,
                            );
                        }
                    });
            });
            ui.add_space(2.0);
        }
    });

    if let Some(action) = pending_mask_action {
        match action {
            MaskAction::Duplicate { idx, invert } => {
                if idx < masks.items.len() && masks.items.len() < MAX_MASKS {
                    let name = masks.next_duplicate_name(&masks.items[idx].name, invert);
                    let dup = masks.items[idx].duplicate(name, invert);
                    let new_id = dup.id;
                    let new_comp_id = dup.components.first().map(|c| c.id);
                    masks.items.insert(idx + 1, dup);
                    masks_ui.selected_mask_id = Some(new_id);
                    masks_ui.selected_component_id = new_comp_id;
                    masks_ui.mask_accordion_open = true;
                    masks_ui.component_accordion_open = true;
                    res.changed = true;
                    res.needs_render = true;
                }
            }
            MaskAction::Delete { idx } => {
                if idx < masks.items.len() {
                    let removed_id = masks.items[idx].id;
                    masks.items.remove(idx);
                    if masks_ui.selected_mask_id == Some(removed_id) {
                        masks_ui.selected_mask_id = masks
                            .items
                            .get(idx.saturating_sub(1))
                            .or_else(|| masks.items.first())
                            .map(|m| m.id);
                        masks_ui.selected_component_id = None;
                    }
                    if masks_ui.renaming_mask_id == Some(removed_id) {
                        masks_ui.renaming_mask_id = None;
                        masks_ui.rename_focus_pending = false;
                    }
                    res.changed = true;
                    res.needs_render = true;
                }
            }
        }
    }

    // Keep selected_component_id valid even when the accordion is collapsed
    // (viewport overlay relies on it).
    if let Some(mask) = masks_ui
        .selected_mask_id
        .and_then(|id| masks.items.iter().find(|m| m.id == id))
    {
        if masks_ui
            .selected_component_id
            .is_some_and(|cid| !mask.components.iter().any(|c| c.id == cid))
        {
            masks_ui.selected_component_id = mask.components.first().map(|c| c.id);
        } else if masks_ui.selected_component_id.is_none() {
            masks_ui.selected_component_id = mask.components.first().map(|c| c.id);
        }
    }

    res
}

fn show_mask_shape_menu(menu_ui: &mut egui::Ui) -> Option<MaskShape> {
    type ShapeFactory = fn() -> MaskShape;
    let choices: [(StepIcon, &str, ShapeFactory); 4] = [
        (StepIcon::MaskLinear, "Linear Gradient", || {
            MaskShape::LinearGradient(LinearGradientMask::default())
        }),
        (StepIcon::MaskRadial, "Radial Gradient", || {
            MaskShape::RadialGradient(RadialGradientMask::default())
        }),
        (StepIcon::MaskBrush, "Brush", || {
            MaskShape::Brush(BrushMask::default())
        }),
        (StepIcon::MaskLuma, "Luminance Range", || {
            MaskShape::LuminanceRange(LuminanceRangeMask::default())
        }),
    ];
    let tint = menu_ui.visuals().text_color();
    let mut picked = None;
    for (icon, label, make_shape) in choices {
        let btn = egui::Button::image_and_text(
            icons::step_icon_image(icon, 14.0, tint),
            egui::RichText::new(label).size(12.5),
        );
        if menu_ui.add(btn).clicked() {
            picked = Some(make_shape());
            menu_ui.close();
        }
    }
    picked
}

fn show_combine_op_menu_items(menu_ui: &mut egui::Ui, current: &mut MaskCombineOp) -> bool {
    let mut changed = false;
    for op in [
        MaskCombineOp::Add,
        MaskCombineOp::Subtract,
        MaskCombineOp::Intersect,
    ] {
        let is_active = *current == op;
        let tint = if is_active {
            menu_ui.visuals().strong_text_color()
        } else {
            menu_ui.visuals().text_color()
        };
        let label = if is_active {
            format!("{} ✓", op.label())
        } else {
            op.label().to_string()
        };
        let btn = egui::Button::image_and_text(
            icons::mask_op_icon(op, 12.0, tint),
            egui::RichText::new(label).size(12.5),
        );
        if menu_ui.add(btn).clicked() {
            if *current != op {
                *current = op;
                changed = true;
            }
            menu_ui.close();
        }
    }
    changed
}

fn accordion_chevron(ui: &mut egui::Ui, open: bool, tooltip: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(16.0, 20.0), egui::Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let icon_rect = egui::Rect::from_center_size(rect.center(), egui::vec2(12.0, 12.0));
    let mut icon_resp = response.clone();
    icon_resp.rect = icon_rect;
    egui::containers::collapsing_header::paint_default_icon(
        ui,
        if open { 1.0 } else { 0.0 },
        &icon_resp,
    );
    response
}

fn row_clickable_label(
    ui: &mut egui::Ui,
    text: &str,
    font_size: f32,
    color: egui::Color32,
    tooltip: &str,
) -> egui::Response {
    let width = ui.available_width().max(40.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 20.0), egui::Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);

    let inner_clip = rect.shrink2(egui::vec2(2.0, 0.0));
    let mut job = egui::text::LayoutJob::single_section(
        text.to_string(),
        egui::TextFormat::simple(egui::FontId::proportional(font_size), color),
    );
    job.wrap = egui::text::TextWrapping {
        max_width: inner_clip.width().max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    let text_pos = egui::pos2(inner_clip.left(), rect.center().y - galley.size().y * 0.5);
    ui.painter()
        .with_clip_rect(inner_clip)
        .galley(text_pos, galley, color);

    response
}

fn show_mask_context_menu(
    menu_ui: &mut egui::Ui,
    idx: usize,
    mask: &mut LocalMask,
    can_duplicate: bool,
    pending_action: &mut Option<MaskAction>,
    res: &mut MasksStepResult,
) {
    let invert_label = if mask.invert { "✓ Invert" } else { "Invert" };
    if menu_ui.button(invert_label).clicked() {
        mask.invert = !mask.invert;
        res.changed = true;
        res.needs_render = true;
        menu_ui.close();
    }
    let dup_resp = menu_ui
        .add_enabled(can_duplicate, egui::Button::new("Duplicate"))
        .on_disabled_hover_text("Maximum number of masks reached");
    if dup_resp.clicked() {
        *pending_action = Some(MaskAction::Duplicate { idx, invert: false });
        menu_ui.close();
    }
    let dup_inv_resp = menu_ui
        .add_enabled(can_duplicate, egui::Button::new("Duplicate & Invert"))
        .on_disabled_hover_text("Maximum number of masks reached");
    if dup_inv_resp.clicked() {
        *pending_action = Some(MaskAction::Duplicate { idx, invert: true });
        menu_ui.close();
    }
    menu_ui.separator();
    if menu_ui.button("Delete").clicked() {
        *pending_action = Some(MaskAction::Delete { idx });
        menu_ui.close();
    }
}

fn show_component_context_menu(
    menu_ui: &mut egui::Ui,
    c_idx: usize,
    comp: &mut MaskComponent,
    can_duplicate: bool,
    can_delete: bool,
    pending_action: &mut Option<ComponentAction>,
    res: &mut MasksStepResult,
) {
    if show_combine_op_menu_items(menu_ui, &mut comp.op) {
        res.changed = true;
        res.needs_render = true;
    }
    menu_ui.separator();
    let invert_label = if comp.invert { "✓ Invert" } else { "Invert" };
    if menu_ui.button(invert_label).clicked() {
        comp.invert = !comp.invert;
        res.changed = true;
        res.needs_render = true;
        menu_ui.close();
    }
    let dup_resp = menu_ui
        .add_enabled(can_duplicate, egui::Button::new("Duplicate"))
        .on_disabled_hover_text("Maximum number of components reached");
    if dup_resp.clicked() {
        *pending_action = Some(ComponentAction::Duplicate {
            idx: c_idx,
            invert: false,
        });
        menu_ui.close();
    }
    let dup_inv_resp = menu_ui
        .add_enabled(can_duplicate, egui::Button::new("Duplicate & Invert"))
        .on_disabled_hover_text("Maximum number of components reached");
    if dup_inv_resp.clicked() {
        *pending_action = Some(ComponentAction::Duplicate {
            idx: c_idx,
            invert: true,
        });
        menu_ui.close();
    }
    menu_ui.separator();
    let del_resp = menu_ui
        .add_enabled(can_delete, egui::Button::new("Delete"))
        .on_disabled_hover_text("A mask must keep at least one component");
    if del_resp.clicked() {
        *pending_action = Some(ComponentAction::Delete { idx: c_idx });
        menu_ui.close();
    }
}

fn show_mask_accordion_body(
    ui: &mut egui::Ui,
    mask: &mut LocalMask,
    effective_monochrome: bool,
    masks_ui: &mut MasksUiState,
    res: &mut MasksStepResult,
) {
    if masks_ui
        .selected_component_id
        .is_some_and(|cid| !mask.components.iter().any(|c| c.id == cid))
    {
        masks_ui.selected_component_id = mask.components.first().map(|c| c.id);
    } else if masks_ui.selected_component_id.is_none() {
        masks_ui.selected_component_id = mask.components.first().map(|c| c.id);
    }

    ui.add_space(4.0);
    ui.separator();
    ui.add_space(4.0);

    // Mask Opacity
    if adjustment_slider_default(
        ui,
        "Opacity",
        &mut mask.opacity,
        DEFAULT_MASK_OPACITY,
        MASK_OPACITY_MIN..=MASK_OPACITY_MAX,
        1.0,
        SliderFormat::Percent0,
    ) {
        res.changed = true;
        res.needs_render = true;
    }

    ui.add_space(4.0);

    // Components header + "+" button
    let can_add_comp = mask.components.len() < MAX_MASK_COMPONENTS;
    let add_comp_tooltip = if can_add_comp {
        "Add component"
    } else {
        "Maximum number of components reached"
    };
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Components")
                .size(12.5)
                .weak()
                .strong(),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            icons::plus_menu_button(ui, can_add_comp, add_comp_tooltip, |menu_ui| {
                if let Some(shape) = show_mask_shape_menu(menu_ui) {
                    let comp = MaskComponent::new(MaskCombineOp::Add, shape);
                    let cid = comp.id;
                    mask.components.push(comp);
                    masks_ui.selected_component_id = Some(cid);
                    masks_ui.component_accordion_open = true;
                    res.changed = true;
                    res.needs_render = true;
                }
            });
        });
    });
    ui.add_space(2.0);

    // Component accordion cards
    let can_duplicate_comp = mask.components.len() < MAX_MASK_COMPONENTS;
    let can_delete_comp = mask.components.len() > 1;
    let mut pending_comp_action: Option<ComponentAction> = None;

    for (c_idx, comp) in mask.components.iter_mut().enumerate() {
        ui.push_id(comp.id, |ui| {
            let is_sel = masks_ui.selected_component_id == Some(comp.id);
            let is_comp_expanded = is_sel && masks_ui.component_accordion_open;
            let fill = if is_sel {
                ui.visuals().selection.bg_fill.gamma_multiply(0.35)
            } else {
                egui::Color32::TRANSPARENT
            };
            let stroke = if is_sel {
                egui::Stroke::new(
                    1.0,
                    ui.visuals().selection.stroke.color.gamma_multiply(0.7),
                )
            } else {
                egui::Stroke::NONE
            };
            egui::Frame::NONE
                .fill(fill)
                .stroke(stroke)
                .corner_radius(egui::CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(4, 2))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let chevron_tooltip = if is_comp_expanded {
                            "Collapse component settings"
                        } else {
                            "Expand component settings"
                        };
                        if accordion_chevron(ui, is_comp_expanded, chevron_tooltip).clicked() {
                            if is_sel {
                                masks_ui.component_accordion_open =
                                    !masks_ui.component_accordion_open;
                            } else {
                                masks_ui.selected_component_id = Some(comp.id);
                                masks_ui.component_accordion_open = true;
                            }
                        }

                        if icons::eye_toggle_button(
                            ui,
                            comp.enabled,
                            if comp.enabled {
                                "Disable component"
                            } else {
                                "Enable component"
                            },
                        )
                        .clicked()
                        {
                            comp.enabled = !comp.enabled;
                            res.changed = true;
                            res.needs_render = true;
                        }

                        let op_tint = if !comp.enabled {
                            ui.visuals().weak_text_color()
                        } else if is_sel {
                            ui.visuals().strong_text_color()
                        } else {
                            ui.visuals().text_color()
                        };
                        let op_tooltip = format!("Combine mode: {} — click to change", comp.op.label());
                        icons::mask_op_menu_button(ui, comp.op, op_tint, &op_tooltip, |menu_ui| {
                            if show_combine_op_menu_items(menu_ui, &mut comp.op) {
                                res.changed = true;
                                res.needs_render = true;
                            }
                        });

                        let summary = comp.shape.summary();
                        let label_str = if comp.invert {
                            format!("{summary} (inv)")
                        } else {
                            summary
                        };
                        let text_color = if !comp.enabled {
                            ui.visuals().weak_text_color()
                        } else if is_sel {
                            ui.visuals().strong_text_color()
                        } else {
                            ui.visuals().text_color()
                        };
                        let comp_resp = row_clickable_label(
                            ui,
                            &label_str,
                            12.0,
                            text_color,
                            "Click to edit · Right-click for options",
                        );
                        if comp_resp.clicked() {
                            masks_ui.selected_component_id = Some(comp.id);
                        }
                        comp_resp.context_menu(|menu_ui| {
                            show_component_context_menu(
                                menu_ui,
                                c_idx,
                                comp,
                                can_duplicate_comp,
                                can_delete_comp,
                                &mut pending_comp_action,
                                res,
                            );
                        });
                    });

                    // Component settings accordion body.
                    if is_comp_expanded {
                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);
                        show_component_settings(ui, comp, masks_ui, res);
                    }
                });
        });
        ui.add_space(2.0);
    }

    if let Some(action) = pending_comp_action {
        match action {
            ComponentAction::Duplicate { idx, invert } => {
                if idx < mask.components.len() && mask.components.len() < MAX_MASK_COMPONENTS {
                    let dup = mask.components[idx].duplicate(invert);
                    let new_cid = dup.id;
                    mask.components.insert(idx + 1, dup);
                    masks_ui.selected_component_id = Some(new_cid);
                    masks_ui.component_accordion_open = true;
                    res.changed = true;
                    res.needs_render = true;
                }
            }
            ComponentAction::Delete { idx } => {
                if idx < mask.components.len() && mask.components.len() > 1 {
                    let removed_cid = mask.components[idx].id;
                    mask.components.remove(idx);
                    if masks_ui.selected_component_id == Some(removed_cid) {
                        masks_ui.selected_component_id = mask
                            .components
                            .get(idx.saturating_sub(1))
                            .or_else(|| mask.components.first())
                            .map(|c| c.id);
                    }
                    res.changed = true;
                    res.needs_render = true;
                }
            }
        }
    }

    // Per-mask Local Adjustments inside the mask accordion.
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    let local_changed =
        show_local_adjustments_section(ui, &mut mask.adjustments, effective_monochrome);
    res.changed |= local_changed;
    res.needs_render |= local_changed;
}

fn show_component_settings(
    ui: &mut egui::Ui,
    comp: &mut MaskComponent,
    masks_ui: &mut MasksUiState,
    res: &mut MasksStepResult,
) {
    match &mut comp.shape {
        MaskShape::LinearGradient(grad) => {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Drag handles on image · Shift snaps 15°")
                        .size(11.5)
                        .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                    if ui
                        .button(egui::RichText::new("Reset").size(11.0))
                        .on_hover_text("Reset gradient endpoints")
                        .clicked()
                    {
                        *grad = LinearGradientMask::default();
                        res.changed = true;
                        res.needs_render = true;
                    }
                });
            });
        }
        MaskShape::RadialGradient(radial) => {
            let (feather_changed, feather_dragging) = slider_with_dragging(
                ui,
                "Feather",
                &mut radial.feather,
                DEFAULT_MASK_FEATHER,
                MASK_FEATHER_MIN..=MASK_FEATHER_MAX,
                1.0,
                SliderFormat::Percent0,
            );
            if feather_dragging {
                masks_ui.sidebar_editing_active = true;
            }
            if feather_changed {
                res.changed = true;
                res.needs_render = true;
            }
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Drag handles · Shift locks circle / 15°")
                        .size(11.5)
                        .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                    if ui
                        .button(egui::RichText::new("Reset").size(11.0))
                        .on_hover_text("Reset radial ellipse")
                        .clicked()
                    {
                        *radial = RadialGradientMask::default();
                        res.changed = true;
                        res.needs_render = true;
                    }
                });
            });
        }
        MaskShape::Brush(brush) => {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if aspect_ratio_chip(ui, "Paint", !masks_ui.brush_erase) {
                    masks_ui.brush_erase = false;
                }
                if aspect_ratio_chip(ui, "Erase", masks_ui.brush_erase) {
                    masks_ui.brush_erase = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                    if !brush.strokes.is_empty() {
                        if ui
                            .button(egui::RichText::new("Clear").size(11.0))
                            .on_hover_text("Clear all strokes in this brush component")
                            .clicked()
                        {
                            brush.strokes.clear();
                            res.changed = true;
                            res.needs_render = true;
                        }
                        if ui
                            .button(egui::RichText::new("Undo").size(11.0))
                            .on_hover_text("Undo last brush stroke (Ctrl+Z)")
                            .clicked()
                        {
                            brush.strokes.pop();
                            res.changed = true;
                            res.needs_render = true;
                        }
                    }
                });
            });
            ui.add_space(4.0);
            let mut size_pct = masks_ui.brush_radius * 100.0;
            if adjustment_slider_default(
                ui,
                "Size",
                &mut size_pct,
                DEFAULT_MASK_BRUSH_RADIUS * 100.0,
                (MASK_BRUSH_RADIUS_MIN * 100.0)..=(MASK_BRUSH_RADIUS_MAX * 100.0),
                0.2,
                SliderFormat::Percent1,
            ) {
                masks_ui.brush_radius =
                    (size_pct / 100.0).clamp(MASK_BRUSH_RADIUS_MIN, MASK_BRUSH_RADIUS_MAX);
            }
            adjustment_slider_default(
                ui,
                "Feather",
                &mut masks_ui.brush_feather,
                DEFAULT_MASK_FEATHER,
                MASK_FEATHER_MIN..=MASK_FEATHER_MAX,
                1.0,
                SliderFormat::Percent0,
            );
            adjustment_slider_default(
                ui,
                "Flow",
                &mut masks_ui.brush_flow,
                DEFAULT_BRUSH_FLOW,
                BRUSH_FLOW_MIN..=BRUSH_FLOW_MAX,
                1.0,
                SliderFormat::Percent0,
            );
            ui.label(
                egui::RichText::new("Paint on image · [ / ] or Shift+Scroll resizes")
                    .size(11.5)
                    .weak(),
            );
        }
        MaskShape::LuminanceRange(luma) => {
            let (bar_changed, bar_dragging) = show_luminance_range_bar(ui, luma);
            if bar_dragging {
                masks_ui.sidebar_editing_active = true;
            }
            if bar_changed {
                res.changed = true;
                res.needs_render = true;
            }
            ui.add_space(4.0);
            let mut min_pct = luma.min * 100.0;
            let (min_ch, min_drag) = slider_with_dragging(
                ui,
                "Min Luma",
                &mut min_pct,
                50.0,
                0.0..=100.0,
                1.0,
                SliderFormat::Percent0,
            );
            if min_drag {
                masks_ui.sidebar_editing_active = true;
            }
            if min_ch {
                luma.min = (min_pct / 100.0).clamp(0.0, 1.0);
                if luma.max < luma.min {
                    luma.max = luma.min;
                }
                res.changed = true;
                res.needs_render = true;
            }

            let mut max_pct = luma.max * 100.0;
            let (max_ch, max_drag) = slider_with_dragging(
                ui,
                "Max Luma",
                &mut max_pct,
                100.0,
                0.0..=100.0,
                1.0,
                SliderFormat::Percent0,
            );
            if max_drag {
                masks_ui.sidebar_editing_active = true;
            }
            if max_ch {
                luma.max = (max_pct / 100.0).clamp(0.0, 1.0);
                if luma.min > luma.max {
                    luma.min = luma.max;
                }
                res.changed = true;
                res.needs_render = true;
            }

            let (f_ch, f_drag) = slider_with_dragging(
                ui,
                "Feather",
                &mut luma.feather,
                DEFAULT_LUMA_FEATHER,
                MASK_FEATHER_MIN..=MASK_FEATHER_MAX,
                1.0,
                SliderFormat::Percent0,
            );
            if f_drag {
                masks_ui.sidebar_editing_active = true;
            }
            if f_ch {
                res.changed = true;
                res.needs_render = true;
            }
        }
    }
}

fn slider_with_dragging(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    default_value: f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
) -> (bool, bool) {
    let mut changed = false;
    let mut dragging = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        changed |= slider_header_with_default(
            ui,
            label,
            value,
            default_value,
            range.clone(),
            step,
            format,
            false,
        );
        let min = *range.start();
        let max = *range.end();
        let outcome = slider_track(
            ui,
            value,
            range,
            TrackConfig {
                default_value,
                step,
                logarithmic: false,
                background: TrackBackground::Neutral {
                    anchor_fraction: value_to_fraction(default_value, min, max),
                },
                tick_value: neutral_tick_value(min, max, default_value),
            },
        );
        dragging = outcome.dragging;
        changed |= outcome.changed;
    });
    ui.add_space(3.0);
    (changed, dragging)
}

/// Interactive perceptual luminance range bar (black → white) with draggable
/// `Min` and `Max` handles and shaded feather wings.
fn show_luminance_range_bar(ui: &mut egui::Ui, luma: &mut LuminanceRangeMask) -> (bool, bool) {
    let width = ui.available_width().max(120.0);
    let height = 22.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
    let response = response.on_hover_cursor(egui::CursorIcon::ResizeHorizontal);

    let mut changed = false;
    let dragging = response.dragged();
    let drag_id = ui.id().with("luma-range-active-handle");

    if response.drag_started() || response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let t = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            let d_min = (t - luma.min).abs();
            let d_max = (t - luma.max).abs();
            let handle: u8 = if d_min <= d_max { 0 } else { 1 };
            ui.ctx().memory_mut(|mem| mem.data.insert_temp(drag_id, handle));
            if handle == 0 {
                luma.min = t.min(luma.max);
            } else {
                luma.max = t.max(luma.min);
            }
            changed = true;
        }
    } else if dragging {
        if let Some(pos) = response.interact_pointer_pos() {
            let t = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            let handle: u8 = ui
                .ctx()
                .memory(|mem| mem.data.get_temp(drag_id).unwrap_or(0));
            if handle == 0 {
                let next = t.min(luma.max);
                if (next - luma.min).abs() > 1e-4 {
                    luma.min = next;
                    changed = true;
                }
            } else {
                let next = t.max(luma.min);
                if (next - luma.max).abs() > 1e-4 {
                    luma.max = next;
                    changed = true;
                }
            }
        }
    }

    let painter = ui.painter();
    let bar_rect = rect.shrink2(egui::vec2(0.0, 4.0));

    // Black -> mid-gray -> white ramp.
    paint_horizontal_gradient(
        painter,
        bar_rect,
        [
            egui::Color32::from_rgb(0x14, 0x14, 0x18),
            egui::Color32::from_rgb(0x7E, 0x7E, 0x84),
            egui::Color32::from_rgb(0xF2, 0xF2, 0xF6),
        ],
    );

    let min_x = bar_rect.left() + luma.min * bar_rect.width();
    let max_x = bar_rect.left() + luma.max * bar_rect.width();
    let feather_w = (luma.feather / 100.0).clamp(0.0, 1.0) * 0.35;

    // Shaded feather wings.
    if luma.min > 0.0 && feather_w > 0.0 {
        let f_left = bar_rect.left() + (luma.min - feather_w).max(0.0) * bar_rect.width();
        let wing = egui::Rect::from_min_max(
            egui::pos2(f_left, bar_rect.top()),
            egui::pos2(min_x, bar_rect.bottom()),
        );
        painter.rect_filled(wing, 0.0, egui::Color32::from_rgba_unmultiplied(230, 60, 60, 70));
    }
    if luma.max < 1.0 && feather_w > 0.0 {
        let f_right = bar_rect.left() + (luma.max + feather_w).min(1.0) * bar_rect.width();
        let wing = egui::Rect::from_min_max(
            egui::pos2(max_x, bar_rect.top()),
            egui::pos2(f_right, bar_rect.bottom()),
        );
        painter.rect_filled(wing, 0.0, egui::Color32::from_rgba_unmultiplied(230, 60, 60, 70));
    }

    // Active selected luminance band.
    let active_rect = egui::Rect::from_min_max(
        egui::pos2(min_x, bar_rect.top()),
        egui::pos2(max_x, bar_rect.bottom()),
    );
    painter.rect_filled(
        active_rect,
        0.0,
        egui::Color32::from_rgba_unmultiplied(230, 60, 60, 130),
    );
    painter.rect_stroke(
        bar_rect,
        3.0,
        egui::Stroke::new(1.0, ui.visuals().widgets.inactive.bg_stroke.color),
        egui::StrokeKind::Inside,
    );

    // Min & Max vertical handles.
    for x in [min_x, max_x] {
        painter.line_segment(
            [egui::pos2(x, rect.top() + 1.0), egui::pos2(x, rect.bottom() - 1.0)],
            egui::Stroke::new(2.0, egui::Color32::WHITE),
        );
        painter.circle_filled(
            egui::pos2(x, rect.center().y),
            4.5,
            egui::Color32::from_rgb(0xF5, 0xC8, 0x5B),
        );
        painter.circle_stroke(
            egui::pos2(x, rect.center().y),
            4.5,
            egui::Stroke::new(1.0, egui::Color32::BLACK),
        );
    }

    (changed, dragging)
}

fn show_local_adjustments_section(
    ui: &mut egui::Ui,
    adj: &mut LocalAdjustments,
    effective_monochrome: bool,
) -> bool {
    let mut changed = false;

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Local Adjustments")
                .size(12.5)
                .weak()
                .strong(),
        );
        if !adj.is_neutral() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                if ui
                    .button(egui::RichText::new("Reset local").size(11.0))
                    .on_hover_text("Reset this mask's local adjustments to neutral")
                    .clicked()
                {
                    *adj = LocalAdjustments::default();
                    changed = true;
                }
            });
        }
    });
    ui.add_space(4.0);

    // Tone
    changed |= gradient_slider(
        ui,
        "Exposure",
        &mut adj.exposure_ev,
        EXPOSURE_MIN..=EXPOSURE_MAX,
        0.05,
        SliderFormat::ExposureEv,
        EXPOSURE_GRADIENT_STOPS,
    );
    changed |= adjustment_slider(
        ui,
        "Contrast",
        &mut adj.contrast,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Highlights",
        &mut adj.highlights,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Shadows",
        &mut adj.shadows,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Whites",
        &mut adj.whites,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Blacks",
        &mut adj.blacks,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );

    if !effective_monochrome {
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new("White Balance")
                .size(12.0)
                .weak()
                .strong(),
        );
        ui.add_space(2.0);
        changed |= gradient_slider(
            ui,
            "Temperature",
            &mut adj.wb_temperature,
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
            &mut adj.wb_tint,
            SLIDER_MIN..=SLIDER_MAX,
            1.0,
            SliderFormat::Integer,
            [
                egui::Color32::from_rgb(0x3C, 0xA8, 0x5A),
                egui::Color32::from_rgb(0x80, 0x7C, 0x84),
                egui::Color32::from_rgb(0xC9, 0x4B, 0xB8),
            ],
        );
    }

    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("Presence & Detail")
            .size(12.0)
            .weak()
            .strong(),
    );
    ui.add_space(2.0);
    changed |= adjustment_slider(
        ui,
        "Texture",
        &mut adj.texture,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Clarity",
        &mut adj.clarity,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider(
        ui,
        "Dehaze",
        &mut adj.dehaze,
        SLIDER_MIN..=SLIDER_MAX,
        1.0,
        SliderFormat::Integer,
    );
    changed |= adjustment_slider_default(
        ui,
        "Sharpening",
        &mut adj.sharpening,
        0.0,
        SHARP_AMOUNT_MIN..=SHARP_AMOUNT_MAX,
        1.0,
        SliderFormat::UnsignedInt,
    );

    if !effective_monochrome {
        ui.add_space(6.0);
        ui.label(egui::RichText::new("Color").size(12.0).weak().strong());
        ui.add_space(2.0);
        changed |= adjustment_slider(
            ui,
            "Vibrance",
            &mut adj.vibrance,
            SLIDER_MIN..=SLIDER_MAX,
            1.0,
            SliderFormat::Integer,
        );
        changed |= adjustment_slider(
            ui,
            "Saturation",
            &mut adj.saturation,
            SLIDER_MIN..=SLIDER_MAX,
            1.0,
            SliderFormat::Integer,
        );
    }

    changed
}

fn show_effects_step(ui: &mut egui::Ui, effects: &mut EffectsState) -> bool {
    let mut changed = false;

    ui.label(
        egui::RichText::new("Sharpening")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    indented_section(ui, |ui| {
        changed |= adjustment_slider_default(
            ui,
            "Amount",
            &mut effects.sharpening.amount,
            0.0,
            SHARP_AMOUNT_MIN..=SHARP_AMOUNT_MAX,
            1.0,
            SliderFormat::UnsignedInt,
        );
        changed |= adjustment_slider_default(
            ui,
            "Radius",
            &mut effects.sharpening.radius,
            DEFAULT_SHARP_RADIUS,
            SHARP_RADIUS_MIN..=SHARP_RADIUS_MAX,
            0.1,
            SliderFormat::Decimal1,
        );
        changed |= adjustment_slider_default(
            ui,
            "Masking",
            &mut effects.sharpening.masking,
            0.0,
            SHARP_MASKING_MIN..=SHARP_MASKING_MAX,
            1.0,
            SliderFormat::UnsignedInt,
        );
    });

    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("Film Grain")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    indented_section(ui, |ui| {
        changed |= adjustment_slider_default(
            ui,
            "Amount",
            &mut effects.grain.amount,
            0.0,
            GRAIN_AMOUNT_MIN..=GRAIN_AMOUNT_MAX,
            1.0,
            SliderFormat::UnsignedInt,
        );
        changed |= adjustment_slider_default(
            ui,
            "Size",
            &mut effects.grain.size,
            DEFAULT_GRAIN_SIZE,
            GRAIN_SIZE_MIN..=GRAIN_SIZE_MAX,
            1.0,
            SliderFormat::UnsignedInt,
        );
        changed |= adjustment_slider_default(
            ui,
            "Roughness",
            &mut effects.grain.roughness,
            DEFAULT_GRAIN_ROUGHNESS,
            GRAIN_ROUGHNESS_MIN..=GRAIN_ROUGHNESS_MAX,
            1.0,
            SliderFormat::UnsignedInt,
        );
    });

    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("Vignette")
            .size(GROUP_HEADER_SIZE)
            .weak()
            .strong(),
    );
    ui.add_space(3.0);
    indented_section(ui, |ui| {
        changed |= adjustment_slider(
            ui,
            "Amount",
            &mut effects.vignette.amount,
            SLIDER_MIN..=SLIDER_MAX,
            1.0,
            SliderFormat::Integer,
        );
        changed |= adjustment_slider_default(
            ui,
            "Midpoint",
            &mut effects.vignette.midpoint,
            DEFAULT_VIGNETTE_MIDPOINT,
            VIGNETTE_MIDPOINT_MIN..=VIGNETTE_MIDPOINT_MAX,
            1.0,
            SliderFormat::UnsignedInt,
        );
        changed |= adjustment_slider(
            ui,
            "Roundness",
            &mut effects.vignette.roundness,
            SLIDER_MIN..=SLIDER_MAX,
            1.0,
            SliderFormat::Integer,
        );
        changed |= adjustment_slider_default(
            ui,
            "Feather",
            &mut effects.vignette.feather,
            DEFAULT_VIGNETTE_FEATHER,
            VIGNETTE_FEATHER_MIN..=VIGNETTE_FEATHER_MAX,
            1.0,
            SliderFormat::UnsignedInt,
        );
    });

    changed
}

#[derive(Clone, Copy)]
enum SliderFormat {
    ExposureEv,
    Integer,
    UnsignedInt,
    Decimal1,
    Decimal2,
    Degrees,
    HueDegrees,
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
        SliderFormat::UnsignedInt => format!("{}", value.round() as i32),
        SliderFormat::Decimal1 => format!("{value:.1}"),
        SliderFormat::Decimal2 => format!("{value:.2}"),
        SliderFormat::Degrees => {
            if value.abs() < 0.05 {
                "0.0°".to_string()
            } else {
                format!("{value:+.1}°")
            }
        }
        SliderFormat::HueDegrees => format!("{}°", value.round() as i32),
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
        SliderFormat::Integer
        | SliderFormat::UnsignedInt
        | SliderFormat::Decimal1
        | SliderFormat::Decimal2 => trimmed,
        SliderFormat::Degrees | SliderFormat::HueDegrees => trimmed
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

fn chip_button(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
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
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
        ui.add(button)
    })
    .inner
}

fn aspect_ratio_chip(ui: &mut egui::Ui, label: &str, selected: bool) -> bool {
    chip_button(ui, label, selected).clicked()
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
    slider_header_with_default(ui, label, value, 0.0, range, step, format, as_section_title)
}

#[allow(clippy::too_many_arguments)]
fn slider_header_with_default(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    default_value: f32,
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
        if label_response.double_clicked() && (*value - default_value).abs() > f32::EPSILON {
            *value = default_value;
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
    adjustment_slider_default(ui, label, value, 0.0, range, step, format)
}

fn adjustment_slider_default(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    default_value: f32,
    range: RangeInclusive<f32>,
    step: f32,
    format: SliderFormat,
) -> bool {
    let mut changed = false;
    let min = *range.start();
    let max = *range.end();
    let anchor_fraction = if min < 0.0 && max > 0.0 {
        value_to_fraction(0.0, min, max)
    } else {
        0.0
    };
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 1.0;
        changed |= slider_header_with_default(
            ui,
            label,
            value,
            default_value,
            range.clone(),
            step,
            format,
            false,
        );
        let outcome = slider_track(
            ui,
            value,
            range,
            TrackConfig {
                default_value,
                step,
                logarithmic: false,
                background: TrackBackground::Neutral { anchor_fraction },
                tick_value: neutral_tick_value(min, max, default_value),
            },
        );
        changed |= outcome.changed;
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
        if as_section_title {
            changed |= indented_section(ui, |ui| gradient_track(ui, value, range, step, stops));
        } else {
            changed |= gradient_track(ui, value, range, step, stops);
        }
    });

    ui.add_space(3.0);
    changed
}

enum TrackBackground {
    /// Neutral dark trough with a subtle accent fill from `anchor_fraction` to the thumb.
    Neutral { anchor_fraction: f32 },
    /// 3-stop GPU-interpolated color gradient (Exposure, Temperature, Tint, HSL).
    Gradient([egui::Color32; 3]),
}

struct TrackConfig {
    default_value: f32,
    step: f32,
    logarithmic: bool,
    background: TrackBackground,
    tick_value: Option<f32>,
}

struct TrackOutcome {
    changed: bool,
    dragging: bool,
}

/// Interactive 3-stop GPU-interpolated gradient track with neutral center tick,
/// double-click reset to `0.0`, and arrow-key nudging.
fn gradient_track(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: RangeInclusive<f32>,
    step: f32,
    stops: [egui::Color32; 3],
) -> bool {
    let min = *range.start();
    let max = *range.end();
    slider_track(
        ui,
        value,
        range,
        TrackConfig {
            default_value: 0.0,
            step,
            logarithmic: false,
            background: TrackBackground::Gradient(stops),
            tick_value: neutral_tick_value(min, max, 0.0),
        },
    )
    .changed
}

/// Unified Develop slider track used by every slider in the sidebar:
/// consistent pointing-hand cursor, circular thumb, optional center/neutral
/// tick mark, subtle bipolar/unipolar fill, track double-click reset, and
/// arrow-key nudging.
fn slider_track(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: RangeInclusive<f32>,
    config: TrackConfig,
) -> TrackOutcome {
    let mut changed = false;
    let min = *range.start();
    let max = *range.end();
    let width = ui.available_width().max(48.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, SLIDER_INTERACT_HEIGHT),
        egui::Sense::click_and_drag(),
    );
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

    let track_left = rect.left() + SLIDER_THUMB_RADIUS;
    let track_right = (rect.right() - SLIDER_THUMB_RADIUS).max(track_left + 1.0);
    let track_rect = egui::Rect::from_min_max(
        egui::pos2(track_left, rect.center().y - SLIDER_TRACK_HEIGHT * 0.5),
        egui::pos2(track_right, rect.center().y + SLIDER_TRACK_HEIGHT * 0.5),
    );

    if response.double_clicked() {
        let reset = snap_and_clamp(config.default_value, min, max, config.step);
        if (*value - reset).abs() > f32::EPSILON {
            *value = reset;
            changed = true;
        }
    } else if response.dragged() || response.clicked() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let fraction =
                ((pointer.x - track_left) / (track_right - track_left)).clamp(0.0, 1.0);
            let snapped = if config.logarithmic {
                log_fraction_to_value(fraction, min, max, config.step)
            } else {
                fraction_to_value(fraction, min, max, config.step)
            };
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
                (true, false) => -config.step,
                (false, true) => config.step,
                _ => 0.0,
            }
        });
        if delta != 0.0 {
            let next = snap_and_clamp(*value + delta, min, max, config.step);
            if (next - *value).abs() > f32::EPSILON {
                *value = next;
                changed = true;
            }
        }
    }

    let t = if config.logarithmic {
        value_to_log_fraction(*value, min, max)
    } else {
        value_to_fraction(*value, min, max)
    };
    let thumb_x = track_left + (track_right - track_left) * t;
    let fill_color = ui.visuals().selection.bg_fill;
    let painter = ui.painter();

    match config.background {
        TrackBackground::Gradient(stops) => {
            paint_horizontal_gradient(painter, track_rect, stops);
            painter.rect_stroke(
                track_rect,
                2.0,
                egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 120)),
                egui::StrokeKind::Inside,
            );
        }
        TrackBackground::Neutral { anchor_fraction } => {
            painter.rect_filled(track_rect, 3.0, egui::Color32::from_rgb(0x2A, 0x2D, 0x34));
            let anchor_x =
                track_left + (track_right - track_left) * anchor_fraction.clamp(0.0, 1.0);
            if (thumb_x - anchor_x).abs() > 0.5 {
                let active_rect = egui::Rect::from_min_max(
                    egui::pos2(anchor_x.min(thumb_x), track_rect.top()),
                    egui::pos2(anchor_x.max(thumb_x), track_rect.bottom()),
                );
                painter.rect_filled(active_rect, 3.0, fill_color);
            }
            painter.rect_stroke(
                track_rect,
                3.0,
                egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 120)),
                egui::StrokeKind::Inside,
            );
        }
    }

    // Subtle neutral/center tick mark when the neutral point sits inside `(min, max)`.
    if let Some(tick) = config.tick_value {
        let tick_t = if config.logarithmic {
            value_to_log_fraction(tick, min, max)
        } else {
            value_to_fraction(tick, min, max)
        };
        let tick_x = track_left + (track_right - track_left) * tick_t;
        painter.line_segment(
            [
                egui::pos2(tick_x, track_rect.top() - 2.0),
                egui::pos2(tick_x, track_rect.bottom() + 2.0),
            ],
            egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
        );
    }

    // Draggable circular thumb.
    let thumb_center = egui::pos2(thumb_x, rect.center().y);
    let thumb_fill = if response.dragged() {
        egui::Color32::WHITE
    } else if response.hovered() {
        egui::Color32::from_rgb(0xEC, 0xEE, 0xF2)
    } else {
        egui::Color32::from_rgb(0xD4, 0xD7, 0xDE)
    };
    painter.circle(
        thumb_center,
        SLIDER_THUMB_RADIUS,
        thumb_fill,
        egui::Stroke::new(1.5, egui::Color32::from_rgb(0x18, 0x1A, 0x1E)),
    );

    TrackOutcome {
        changed,
        dragging: response.dragged(),
    }
}

/// Returns the neutral/center tick value for a slider range:
/// - Bipolar ranges (`min < 0 < max`): always marks `0.0`.
/// - Unipolar/positive ranges: marks `default_value` when it sits strictly
///   inside `(min, max)` (e.g., Radius `1.0`, Midpoint `50`, or `As Shot` WB gain).
fn neutral_tick_value(min: f32, max: f32, default_value: f32) -> Option<f32> {
    if min < 0.0 && max > 0.0 {
        Some(0.0)
    } else if default_value > min + 1e-4 && default_value < max - 1e-4 {
        Some(default_value)
    } else {
        None
    }
}

fn value_to_log_fraction(value: f32, min: f32, max: f32) -> f32 {
    if min <= 0.0 || max <= min {
        return value_to_fraction(value, min, max);
    }
    let clamped = value.clamp(min, max);
    ((clamped / min).ln() / (max / min).ln()).clamp(0.0, 1.0)
}

fn log_fraction_to_value(fraction: f32, min: f32, max: f32, step: f32) -> f32 {
    if min <= 0.0 || max <= min {
        return fraction_to_value(fraction, min, max, step);
    }
    let raw = min * (max / min).powf(fraction.clamp(0.0, 1.0));
    snap_and_clamp(raw, min, max, step)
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
    use crate::core::sidecar::VignetteState;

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
                ..ColorGradingState::default()
            },
            masks: MasksState {
                items: vec![LocalMask::new(
                    "Sky",
                    MaskShape::LinearGradient(LinearGradientMask::default()),
                )],
            },
            effects: EffectsState {
                vignette: VignetteState {
                    amount: -25.0,
                    ..VignetteState::default()
                },
                ..EffectsState::default()
            },
            preset: None,
        };

        reset_step(DevelopStep::ColorGrading, &mut adjustments, None);
        assert!(adjustments.color.is_neutral());
        assert_eq!(adjustments.normalization.exposure_ev, 1.25);
        assert_eq!(adjustments.normalization.contrast, 20.0);
        assert!(!adjustments.technical.is_neutral());
        assert!(!adjustments.masks.is_neutral());
        assert!(!adjustments.effects.is_neutral());

        reset_step(DevelopStep::Masks, &mut adjustments, None);
        assert!(adjustments.masks.is_neutral());

        reset_step(DevelopStep::Effects, &mut adjustments, None);
        assert!(adjustments.effects.is_neutral());

        reset_step(DevelopStep::Technical, &mut adjustments, None);
        assert!(adjustments.technical.is_neutral());
        assert_eq!(adjustments.normalization.exposure_ev, 1.25);

        reset_step(DevelopStep::ExposureWb, &mut adjustments, None);
        assert!(adjustments.normalization.is_neutral());
        assert!(adjustments.is_neutral());

        let cam_default = Some((ColorProfile::RawSensorIdentity, WbRange::Wide));
        adjustments.normalization.exposure_ev = 0.75;
        reset_step(DevelopStep::ExposureWb, &mut adjustments, cam_default);
        assert_eq!(adjustments.normalization.exposure_ev, 0.0);
        assert_eq!(
            adjustments.normalization.color_profile,
            ColorProfile::RawSensorIdentity
        );
        assert_eq!(adjustments.normalization.wb_range, WbRange::Wide);
        assert!(!has_user_edits_for_step(
            DevelopStep::ExposureWb,
            &adjustments,
            cam_default
        ));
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

    #[test]
    fn hsl_gradient_stops_reflect_hue_saturation_and_luminance_semantics() {
        for idx in 0..8 {
            // Hue shifts left and right away from the center anchor color.
            let hue_stops = hsl_gradient_stops(idx, HslTab::Hue);
            assert_ne!(hue_stops[0], hue_stops[1]);
            assert_ne!(hue_stops[1], hue_stops[2]);
            assert_ne!(hue_stops[0], hue_stops[2]);

            // Saturation goes from neutral gray (R == G == B) to vivid chroma.
            let sat_stops = hsl_gradient_stops(idx, HslTab::Saturation);
            assert_eq!(sat_stops[0].r(), sat_stops[0].g());
            assert_eq!(sat_stops[0].g(), sat_stops[0].b());
            let right_chroma = sat_stops[2]
                .r()
                .max(sat_stops[2].g())
                .max(sat_stops[2].b())
                - sat_stops[2]
                    .r()
                    .min(sat_stops[2].g())
                    .min(sat_stops[2].b());
            assert!(right_chroma > 100);

            // Luminance increases strictly from dark left -> mid -> bright right.
            let lum_stops = hsl_gradient_stops(idx, HslTab::Luminance);
            let luma = |c: egui::Color32| {
                u32::from(c.r()) * 2126 + u32::from(c.g()) * 7152 + u32::from(c.b()) * 722
            };
            assert!(luma(lum_stops[0]) < luma(lum_stops[1]));
            assert!(luma(lum_stops[1]) < luma(lum_stops[2]));
        }
    }

    #[test]
    fn log_slider_mapping_round_trips_and_snaps() {
        assert_eq!(value_to_log_fraction(0.05, 0.05, 16.0), 0.0);
        assert_eq!(value_to_log_fraction(16.0, 0.05, 16.0), 1.0);
        assert_eq!(log_fraction_to_value(0.0, 0.05, 16.0, 0.01), 0.05);
        assert_eq!(log_fraction_to_value(1.0, 0.05, 16.0, 0.01), 16.0);

        for target in [0.10_f32, 0.50, 1.00, 1.85, 4.25, 10.00] {
            let frac = value_to_log_fraction(target, 0.05, 16.0);
            let back = log_fraction_to_value(frac, 0.05, 16.0, 0.01);
            assert!(
                (back - target).abs() <= 0.01,
                "log roundtrip mismatch for {target}: got {back}"
            );
        }
    }

    #[test]
    fn neutral_tick_placement_for_bipolar_and_unipolar_ranges() {
        // Bipolar sliders always get a center mark at 0.0.
        assert_eq!(neutral_tick_value(-100.0, 100.0, 0.0), Some(0.0));
        assert_eq!(neutral_tick_value(-45.0, 45.0, 0.0), Some(0.0));
        assert_eq!(neutral_tick_value(-200.0, 200.0, 0.0), Some(0.0));

        // Unipolar sliders with interior defaults get a neutral tick at default.
        assert_eq!(neutral_tick_value(0.5, 3.0, 1.0), Some(1.0));
        assert_eq!(neutral_tick_value(0.0, 100.0, 50.0), Some(50.0));
        assert_eq!(neutral_tick_value(0.05, 16.0, 1.8), Some(1.8));

        // Endpoint-default unipolar sliders omit the interior tick.
        assert_eq!(neutral_tick_value(0.0, 150.0, 0.0), None);
        assert_eq!(neutral_tick_value(0.0, 100.0, 0.0), None);
        assert_eq!(neutral_tick_value(0.0, 100.0, 100.0), None);
    }

    #[test]
    fn right_step_button_offers_export_on_last_photo_at_final_step() {
        let mid = right_step_button(DevelopStep::Technical, Some("b.nef"));
        assert_eq!(mid.label, "Next");
        assert_eq!(mid.action, StepNavAction::GoToStep(DevelopStep::ExposureWb));

        let more_photos = right_step_button(DevelopStep::Effects, Some("b.nef"));
        assert_eq!(more_photos.label, "Next photo");
        assert_eq!(more_photos.action, StepNavAction::NextPhoto);
        assert!(more_photos.tooltip.contains("b.nef"));

        let last_photo = right_step_button(DevelopStep::Effects, None);
        assert_eq!(last_photo.label, "Export");
        assert_eq!(last_photo.action, StepNavAction::GoToExport);
    }

    #[test]
    fn step_nav_bar_emits_go_to_export_when_clicked_on_last_photo() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 60.0));
        // Warm up layout on frame 1 so widget rects are established.
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::Panel::bottom("step-nav-test")
                    .exact_size(STEP_NAV_BAR_HEIGHT)
                    .show(ui, |ui| {
                        assert_eq!(show_step_nav_bar(ui, DevelopStep::Effects, None), None);
                    });
            },
        );
        output.textures_delta.clear();

        // Click in the right-half button slot (`Export ›`).
        let click_pos = egui::pos2(225.0, 42.0);
        let mut emitted = None;
        for pressed in [true, false] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(click_pos),
                        egui::Event::PointerButton {
                            pos: click_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::Panel::bottom("step-nav-test")
                        .exact_size(STEP_NAV_BAR_HEIGHT)
                        .show(ui, |ui| {
                            if let Some(action) = show_step_nav_bar(ui, DevelopStep::Effects, None)
                            {
                                emitted = Some(action);
                            }
                        });
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(emitted, Some(StepNavAction::GoToExport));
    }

    fn find_text_rect(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Rect> {
        for clipped in shapes {
            if let egui::Shape::Text(text_shape) = &clipped.shape {
                if text_shape.galley.text().contains(needle) {
                    return Some(text_shape.visual_bounding_rect());
                }
            }
        }
        None
    }

    fn mock_raw_metadata(make: &str, model: &str) -> RawMetadata {
        RawMetadata {
            image: crate::core::loader::ImageMetadata {
                make: make.to_string(),
                model: model.to_string(),
                ..Default::default()
            },
            sensor_width: 6000,
            sensor_height: 4000,
            camera_wb: [2.0, 1.0, 1.5],
            camera_to_srgb: pipeline::ColorMatrix([
                [1.5, -0.3, -0.2],
                [-0.2, 1.3, -0.1],
                [0.0, -0.4, 1.4],
            ]),
            iso_speed: 100,
            shutter: 0.01,
            aperture: 2.8,
            focal_len: 35.0,
            focal_len_35mm_equiv: Some(35),
            focus_distance: None,
            is_hdr_float: false,
            sensor_clip: [1.0, 1.0, 1.0],
            gps: None,
        }
    }

    #[test]
    fn color_profile_more_menu_opens_and_emits_set_camera_default() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(310.0, 600.0));
        let meta = mock_raw_metadata("SONY", "ILCE-6000");
        let ir_profiles = crate::core::ir_profiles::builtin_ir_profiles();
        let mut adjustments = AdjustmentState::default();
        let mut wb_ui = ExposureWbUiState::default();
        let mut panel_right = 0.0_f32;

        let run_frame = |events: Vec<egui::Event>,
                         adjustments: &mut AdjustmentState,
                         wb_ui: &mut ExposureWbUiState,
                         panel_right: &mut f32|
         -> (egui::FullOutput, DevelopUiResult) {
            let mut step_res = DevelopUiResult::default();
            let tech_ctx = TechnicalContext {
                raw_metadata: Some(&meta),
                ir_profiles: &ir_profiles,
                ..TechnicalContext::default()
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        *panel_right = ui.max_rect().right();
                        step_res = show_normalization_step(ui, adjustments, wb_ui, &tech_ctx);
                    });
                },
            );
            output.textures_delta.clear();
            (output, step_res)
        };

        // Frame 1: warm up layout and locate the Color Profile row.
        let (out1, _) = run_frame(Vec::new(), &mut adjustments, &mut wb_ui, &mut panel_right);
        let cp_rect =
            find_text_rect(&out1.shapes, "Color Profile").expect("Color Profile heading");
        // The `⋮` icon menu button is the rightmost 22×22 control on the Color Profile row.
        let menu_btn_pos = egui::pos2(panel_right - 11.0, cp_rect.center().y);

        // Hover check: pointer cursor over the menu button.
        let (hover_out, _) = run_frame(
            vec![egui::Event::PointerMoved(menu_btn_pos)],
            &mut adjustments,
            &mut wb_ui,
            &mut panel_right,
        );
        assert_eq!(
            hover_out.platform_output.cursor_icon,
            egui::CursorIcon::PointingHand
        );

        // Click the `⋮` menu button to open the popup.
        for pressed in [true, false] {
            run_frame(
                vec![
                    egui::Event::PointerMoved(menu_btn_pos),
                    egui::Event::PointerButton {
                        pos: menu_btn_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut adjustments,
                &mut wb_ui,
                &mut panel_right,
            );
        }

        // Next frame: popup menu item must be visible.
        let (open_out, _) = run_frame(
            vec![egui::Event::PointerMoved(menu_btn_pos)],
            &mut adjustments,
            &mut wb_ui,
            &mut panel_right,
        );
        let item_rect = find_text_rect(
            &open_out.shapes,
            "Set Camera (Standard WB) as default for SONY ILCE-6000",
        )
        .expect("Camera default popup menu must open when clicking the right-side icon");

        // Click the menu item and verify `set_camera_default` is emitted.
        let item_pos = item_rect.center();
        let mut emitted = None;
        for pressed in [true, false] {
            let (_, res) = run_frame(
                vec![
                    egui::Event::PointerMoved(item_pos),
                    egui::Event::PointerButton {
                        pos: item_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut adjustments,
                &mut wb_ui,
                &mut panel_right,
            );
            if res.set_camera_default.is_some() {
                emitted = res.set_camera_default;
            }
        }
        assert_eq!(
            emitted,
            Some((ColorProfile::CameraDefault, WbRange::Standard))
        );
    }

    #[test]
    fn full_spectrum_header_toggles_when_clicking_label_text() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(310.0, 600.0));
        let meta = mock_raw_metadata("SONY", "ILCE-6000");
        let ir_profiles = crate::core::ir_profiles::builtin_ir_profiles();
        let mut adjustments = AdjustmentState::default();
        let mut wb_ui = ExposureWbUiState::default();

        let run_frame = |events: Vec<egui::Event>,
                         adjustments: &mut AdjustmentState,
                         wb_ui: &mut ExposureWbUiState|
         -> egui::FullOutput {
            let tech_ctx = TechnicalContext {
                raw_metadata: Some(&meta),
                ir_profiles: &ir_profiles,
                ..TechnicalContext::default()
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_normalization_step(ui, adjustments, wb_ui, &tech_ctx);
                    });
                },
            );
            output.textures_delta.clear();
            output
        };

        // Frame 1: collapsed by default on Camera profile.
        let out1 = run_frame(Vec::new(), &mut adjustments, &mut wb_ui);
        let header_text_rect = find_text_rect(&out1.shapes, "Full-Spectrum & Advanced WB")
            .expect("Full-Spectrum header text");
        assert!(
            find_text_rect(&out1.shapes, "IR / Filter Preset").is_none(),
            "drawer should start collapsed on Camera profile"
        );

        // Hover over the right portion of the title text (far from the triangle) -> pointer cursor.
        let text_click_pos = egui::pos2(
            header_text_rect.right() - 12.0,
            header_text_rect.center().y,
        );
        let hover_out = run_frame(
            vec![egui::Event::PointerMoved(text_click_pos)],
            &mut adjustments,
            &mut wb_ui,
        );
        assert_eq!(
            hover_out.platform_output.cursor_icon,
            egui::CursorIcon::PointingHand
        );

        // Click on the title text -> drawer expands.
        for pressed in [true, false] {
            run_frame(
                vec![
                    egui::Event::PointerMoved(text_click_pos),
                    egui::Event::PointerButton {
                        pos: text_click_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut adjustments,
                &mut wb_ui,
            );
        }
        let open_out = run_frame(Vec::new(), &mut adjustments, &mut wb_ui);
        assert!(
            find_text_rect(&open_out.shapes, "IR / Filter Preset").is_some(),
            "clicking the Full-Spectrum title text must expand the drawer"
        );

        // Click the title text again -> drawer collapses.
        for pressed in [true, false] {
            run_frame(
                vec![
                    egui::Event::PointerMoved(text_click_pos),
                    egui::Event::PointerButton {
                        pos: text_click_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut adjustments,
                &mut wb_ui,
            );
        }
        // Advance time slightly so collapse animation finishes.
        let mut closed_out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(1.0),
                ..Default::default()
            },
            |ui| {
                let tech_ctx = TechnicalContext {
                    raw_metadata: Some(&meta),
                    ir_profiles: &ir_profiles,
                    ..TechnicalContext::default()
                };
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_normalization_step(ui, &mut adjustments, &mut wb_ui, &tech_ctx);
                });
            },
        );
        closed_out.textures_delta.clear();
        assert!(
            find_text_rect(&closed_out.shapes, "IR / Filter Preset").is_none(),
            "clicking the Full-Spectrum title text again must collapse the drawer"
        );
    }

    #[test]
    fn step2_treatment_and_profile_selects_and_auto_wb_and_tone_button_work() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(310.0, 600.0));
        let meta = mock_raw_metadata("SONY", "ILCE-6000");
        let ir_profiles = crate::core::ir_profiles::builtin_ir_profiles();
        let mut adjustments = AdjustmentState::default();
        let mut wb_ui = ExposureWbUiState::default();

        let run_frame = |events: Vec<egui::Event>,
                         adjustments: &mut AdjustmentState,
                         wb_ui: &mut ExposureWbUiState|
         -> (egui::FullOutput, DevelopUiResult) {
            let mut step_res = DevelopUiResult::default();
            let tech_ctx = TechnicalContext {
                raw_metadata: Some(&meta),
                ir_profiles: &ir_profiles,
                ..TechnicalContext::default()
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        step_res = show_normalization_step(ui, adjustments, wb_ui, &tech_ctx);
                    });
                },
            );
            output.textures_delta.clear();
            (output, step_res)
        };

        let click = |pos: egui::Pos2,
                     adjustments: &mut AdjustmentState,
                     wb_ui: &mut ExposureWbUiState|
         -> DevelopUiResult {
            let mut combined = DevelopUiResult::default();
            for pressed in [true, false] {
                let (_, res) = run_frame(
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    adjustments,
                    wb_ui,
                );
                combined.changed |= res.changed;
                combined.needs_render |= res.needs_render;
                combined.auto_wb_and_tone |= res.auto_wb_and_tone;
                combined.profile_manually_changed |= res.profile_manually_changed;
            }
            combined
        };

        // 1. Click Treatment select ("Color") and pick "Monochrome".
        let (out1, _) = run_frame(Vec::new(), &mut adjustments, &mut wb_ui);
        let color_select = find_text_rect(&out1.shapes, "Color").expect("Treatment select");
        click(color_select.center(), &mut adjustments, &mut wb_ui);
        let (open_treat, _) = run_frame(Vec::new(), &mut adjustments, &mut wb_ui);
        let mono_opt =
            find_text_rect(&open_treat.shapes, "Monochrome").expect("Monochrome dropdown option");
        let res_mono = click(mono_opt.center(), &mut adjustments, &mut wb_ui);
        assert!(res_mono.changed);
        assert!(adjustments.normalization.monochrome);

        // 2. Click Color Profile select ("Camera") and pick "Raw Sensor".
        let (out2, _) = run_frame(Vec::new(), &mut adjustments, &mut wb_ui);
        let cam_select = find_text_rect(&out2.shapes, "Camera").expect("Color Profile select");
        click(cam_select.center(), &mut adjustments, &mut wb_ui);
        let (open_prof, _) = run_frame(Vec::new(), &mut adjustments, &mut wb_ui);
        let raw_opt =
            find_text_rect(&open_prof.shapes, "Raw Sensor").expect("Raw Sensor dropdown option");
        let res_prof = click(raw_opt.center(), &mut adjustments, &mut wb_ui);
        assert!(res_prof.changed && res_prof.profile_manually_changed);
        assert_eq!(
            adjustments.normalization.color_profile,
            ColorProfile::RawSensorIdentity
        );
        assert_eq!(adjustments.normalization.wb_range, WbRange::Wide);

        // 3. Click combined "Auto WB & Tone" button.
        let (out3, _) = run_frame(Vec::new(), &mut adjustments, &mut wb_ui);
        let auto_btn =
            find_text_rect(&out3.shapes, "Auto WB & Tone").expect("Auto WB & Tone button");
        let res_auto = click(auto_btn.center(), &mut adjustments, &mut wb_ui);
        assert!(res_auto.auto_wb_and_tone);
    }
}
