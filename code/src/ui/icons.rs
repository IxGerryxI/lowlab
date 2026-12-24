//! SVG icons used by the UI.

use eframe::egui;

const MORE_VERTICAL: &[u8] = include_bytes!("../../assets/icons/more-vertical.svg");
const SIDEBAR_LEFT: &[u8] = include_bytes!("../../assets/icons/sidebar-left.svg");
const CHECK: &[u8] = include_bytes!("../../assets/icons/check.svg");
const CLOSE: &[u8] = include_bytes!("../../assets/icons/close.svg");
const TRASH: &[u8] = include_bytes!("../../assets/icons/trash.svg");
const CHEVRON_LEFT: &[u8] = include_bytes!("../../assets/icons/chevron-left.svg");
const CHEVRON_RIGHT: &[u8] = include_bytes!("../../assets/icons/chevron-right.svg");
const ZOOM_RESET: &[u8] = include_bytes!("../../assets/icons/zoom-reset.svg");
const ADD_FOLDER: &[u8] = include_bytes!("../../assets/icons/add-folder.svg");
const CROP: &[u8] = include_bytes!("../../assets/icons/crop.svg");
const RULER: &[u8] = include_bytes!("../../assets/icons/ruler.svg");
const ORIENTATION_LANDSCAPE: &[u8] =
    include_bytes!("../../assets/icons/orientation-landscape.svg");
const ORIENTATION_PORTRAIT: &[u8] =
    include_bytes!("../../assets/icons/orientation-portrait.svg");
const ROTATE_CCW: &[u8] = include_bytes!("../../assets/icons/rotate-ccw.svg");
const ROTATE_CW: &[u8] = include_bytes!("../../assets/icons/rotate-cw.svg");
const FLIP_HORIZONTAL: &[u8] = include_bytes!("../../assets/icons/flip-horizontal.svg");
const FLIP_VERTICAL: &[u8] = include_bytes!("../../assets/icons/flip-vertical.svg");
const PIPETTE: &[u8] = include_bytes!("../../assets/icons/pipette.svg");
const MASK_LINEAR: &[u8] = include_bytes!("../../assets/icons/mask-linear.svg");
const MASK_RADIAL: &[u8] = include_bytes!("../../assets/icons/mask-radial.svg");
const MASK_BRUSH: &[u8] = include_bytes!("../../assets/icons/mask-brush.svg");
const MASK_LUMA: &[u8] = include_bytes!("../../assets/icons/mask-luma.svg");
const EYE: &[u8] = include_bytes!("../../assets/icons/eye.svg");
const EYE_OFF: &[u8] = include_bytes!("../../assets/icons/eye-off.svg");
const MASK_OP_ADD: &[u8] = include_bytes!("../../assets/icons/mask-op-add.svg");
const MASK_OP_SUBTRACT: &[u8] = include_bytes!("../../assets/icons/mask-op-subtract.svg");
const MASK_OP_INTERSECT: &[u8] = include_bytes!("../../assets/icons/mask-op-intersect.svg");
const MAP_PIN: &[u8] = include_bytes!("../../assets/icons/map-pin.svg");
const EDITED: &[u8] = include_bytes!("../../assets/icons/edited.svg");
const TAG: &[u8] = include_bytes!("../../assets/icons/tag.svg");
const ARROW_UP: &[u8] = include_bytes!("../../assets/icons/arrow-up.svg");
const ARROW_DOWN: &[u8] = include_bytes!("../../assets/icons/arrow-down.svg");

fn svg_image(
    uri: &'static str,
    bytes: &'static [u8],
    size: egui::Vec2,
    tint: egui::Color32,
) -> egui::Image<'static> {
    egui::Image::from_bytes(uri, bytes)
        .fit_to_exact_size(size)
        .tint(tint)
}

fn svg_button(
    ui: &mut egui::Ui,
    uri: &'static str,
    bytes: &'static [u8],
    icon_size: egui::Vec2,
    button_size: egui::Vec2,
    tooltip: &str,
) -> egui::Response {
    let image =
        svg_image(uri, bytes, icon_size, ui.visuals().text_color()).sense(egui::Sense::click());
    ui.add_sized(button_size, image)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

pub fn vertical_dots_menu<R>(
    ui: &mut egui::Ui,
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<egui::InnerResponse<R>> {
    let original_padding = ui.spacing().button_padding;
    ui.spacing_mut().button_padding = egui::Vec2::ZERO;
    let button = egui::Button::image(svg_image(
        "bytes://more-vertical.svg",
        MORE_VERTICAL,
        egui::vec2(16.0, 16.0),
        ui.visuals().text_color(),
    ))
    .frame(false)
    .min_size(egui::vec2(20.0, 20.0));
    let (response, menu) =
        egui::containers::menu::MenuButton::from_button(button).ui(ui, |menu_ui| {
            menu_ui.style_mut().spacing.button_padding = original_padding;
            content(menu_ui)
        });
    ui.spacing_mut().button_padding = original_padding;
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("More options");
    menu
}

/// Compact vertical three-dots (`⋮`) menu button with explicit enabled state,
/// active accent highlight (e.g., when a per-camera default matches the active
/// profile), pointer cursor, and custom tooltip.
pub fn more_menu_button<R>(
    ui: &mut egui::Ui,
    enabled: bool,
    active: bool,
    tooltip: &str,
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<egui::InnerResponse<R>> {
    let tint = if !enabled {
        ui.visuals().weak_text_color()
    } else if active {
        ui.visuals().selection.stroke.color
    } else {
        ui.visuals().text_color()
    };
    let icon = svg_image(
        "bytes://more-vertical.svg",
        MORE_VERTICAL,
        egui::vec2(15.0, 15.0),
        tint,
    );
    let original_padding = ui.spacing().button_padding;
    ui.spacing_mut().button_padding = egui::Vec2::ZERO;
    let button = egui::Button::image(icon)
        .frame(false)
        .min_size(egui::vec2(22.0, 22.0));
    let menu = if enabled {
        let (response, inner) =
            egui::containers::menu::MenuButton::from_button(button).ui(ui, |menu_ui| {
                menu_ui.style_mut().spacing.button_padding = original_padding;
                content(menu_ui)
            });
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tooltip);
        inner
    } else {
        ui.add_enabled(false, button)
            .on_disabled_hover_text(tooltip);
        None
    };
    ui.spacing_mut().button_padding = original_padding;
    menu
}

pub fn sidebar_toggle_button(ui: &mut egui::Ui, open: bool, tooltip: &str) -> egui::Response {
    let size = egui::vec2(28.0, 26.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);

    let visuals = ui.visuals();
    let (fill, stroke, tint) = if open {
        (
            visuals.selection.bg_fill.gamma_multiply(0.55),
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.hovered.bg_stroke,
            visuals.strong_text_color(),
        )
    } else {
        (
            egui::Color32::TRANSPARENT,
            egui::Stroke::NONE,
            visuals.text_color(),
        )
    };

    let painter = ui.painter();
    if fill != egui::Color32::TRANSPARENT {
        painter.rect_filled(rect, 4.0, fill);
    }
    if stroke != egui::Stroke::NONE {
        painter.rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Inside);
    }
    let icon_size = egui::vec2(17.0, 17.0);
    let icon_rect = egui::Rect::from_center_size(rect.center(), icon_size);
    svg_image("bytes://sidebar-left.svg", SIDEBAR_LEFT, icon_size, tint).paint_at(ui, icon_rect);
    response
}

pub fn close_button(ui: &mut egui::Ui) -> egui::Response {
    svg_button(
        ui,
        "bytes://close.svg",
        CLOSE,
        egui::vec2(16.0, 16.0),
        egui::vec2(26.0, 26.0),
        "Close",
    )
}

/// Highlighted forward stage-handoff button (`[ Cull → ]`, `[ Develop → ]`)
/// shared across embedded stage bottom bars.
pub fn handoff_button(ui: &mut egui::Ui, label: &str, enabled: bool, tooltip: &str) -> bool {
    handoff_button_sized(ui, label, enabled, tooltip, 30.0, 15.0, 6.0, 14.0, 112.0)
}

/// Compact `24 px`-tall stage-handoff button with a crisp SVG right-chevron
/// for the Library Readiness Strip (aligned with readiness pills and 3-dot menu).
pub fn readiness_handoff_button(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    tooltip: &str,
) -> bool {
    handoff_button_sized(ui, label, enabled, tooltip, 24.0, 13.0, 5.0, 10.0, 0.0)
}

#[allow(clippy::too_many_arguments)]
fn handoff_button_sized(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    tooltip: &str,
    height: f32,
    icon_size: f32,
    gap: f32,
    pad_x: f32,
    min_width: f32,
) -> bool {
    let font_id = egui::TextStyle::Button.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font_id, egui::Color32::WHITE);
    let size = egui::vec2(
        (galley.size().x + gap + icon_size + pad_x * 2.0).max(min_width),
        height,
    );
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
    } else if response.hovered() {
        (
            visuals.selection.bg_fill.gamma_multiply(1.15),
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

    let radius = visuals.widgets.inactive.corner_radius;
    ui.painter().rect_filled(rect, radius, fill);
    ui.painter()
        .rect_stroke(rect, radius, stroke, egui::StrokeKind::Inside);

    let text_size = galley.size();
    let content_width = text_size.x + gap + icon_size;
    let start_x = rect.center().x - content_width * 0.5;
    let text_pos = egui::pos2(start_x, rect.center().y - text_size.y * 0.5);
    ui.painter().galley(text_pos, galley, text_color);

    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(
            start_x + text_size.x + gap + icon_size * 0.5,
            rect.center().y,
        ),
        egui::vec2(icon_size, icon_size),
    );
    chevron_icon(Chevron::Right, icon_size, text_color).paint_at(ui, icon_rect);

    enabled && response.clicked()
}

pub fn trash_overlay_button(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: egui::Id,
    tooltip: &str,
) -> egui::Response {
    let response = ui
        .interact(rect, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let fill = if response.hovered() {
        egui::Color32::from_rgba_unmultiplied(190, 45, 45, 225)
    } else {
        egui::Color32::from_black_alpha(170)
    };
    ui.painter().rect_filled(rect, 4.0, fill);
    let icon_size = egui::vec2(16.0, 16.0);
    let icon_rect = egui::Rect::from_center_size(rect.center(), icon_size);
    svg_image("bytes://trash.svg", TRASH, icon_size, egui::Color32::WHITE).paint_at(ui, icon_rect);
    response
}

pub enum Chevron {
    Left,
    Right,
}

pub fn chevron_icon(direction: Chevron, size: f32, tint: egui::Color32) -> egui::Image<'static> {
    let (uri, bytes) = match direction {
        Chevron::Left => ("bytes://chevron-left.svg", CHEVRON_LEFT),
        Chevron::Right => ("bytes://chevron-right.svg", CHEVRON_RIGHT),
    };
    svg_image(uri, bytes, egui::vec2(size, size), tint)
}

pub fn chevron_button(ui: &mut egui::Ui, direction: Chevron, tooltip: &str) -> egui::Response {
    let (uri, bytes) = match direction {
        Chevron::Left => ("bytes://chevron-left.svg", CHEVRON_LEFT),
        Chevron::Right => ("bytes://chevron-right.svg", CHEVRON_RIGHT),
    };
    svg_button(
        ui,
        uri,
        bytes,
        egui::vec2(24.0, 24.0),
        egui::vec2(40.0, 120.0),
        tooltip,
    )
}

pub fn zoom_reset_button(ui: &mut egui::Ui) -> egui::Response {
    svg_button(
        ui,
        "bytes://zoom-reset.svg",
        ZOOM_RESET,
        egui::vec2(22.0, 22.0),
        egui::vec2(30.0, 30.0),
        "Reset zoom to fit",
    )
}

pub fn add_folder_button(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    let image = svg_image(
        "bytes://add-folder.svg",
        ADD_FOLDER,
        egui::vec2(18.0, 18.0),
        ui.visuals().text_color(),
    );
    ui.add_enabled(enabled, egui::Button::image(image).frame(false))
        .on_hover_text("Add folder")
}

/// Monochrome toolbar icons used in the Develop right sidebar.
#[derive(Clone, Copy)]
pub enum StepIcon {
    Crop,
    Ruler,
    Landscape,
    Portrait,
    RotateCcw,
    RotateCw,
    FlipHorizontal,
    FlipVertical,
    Pipette,
    MaskLinear,
    MaskRadial,
    MaskBrush,
    MaskLuma,
}

impl StepIcon {
    fn asset(self) -> (&'static str, &'static [u8]) {
        match self {
            Self::Crop => ("bytes://crop.svg", CROP),
            Self::Ruler => ("bytes://ruler.svg", RULER),
            Self::Landscape => ("bytes://orientation-landscape.svg", ORIENTATION_LANDSCAPE),
            Self::Portrait => ("bytes://orientation-portrait.svg", ORIENTATION_PORTRAIT),
            Self::RotateCcw => ("bytes://rotate-ccw.svg", ROTATE_CCW),
            Self::RotateCw => ("bytes://rotate-cw.svg", ROTATE_CW),
            Self::FlipHorizontal => ("bytes://flip-horizontal.svg", FLIP_HORIZONTAL),
            Self::FlipVertical => ("bytes://flip-vertical.svg", FLIP_VERTICAL),
            Self::Pipette => ("bytes://pipette.svg", PIPETTE),
            Self::MaskLinear => ("bytes://mask-linear.svg", MASK_LINEAR),
            Self::MaskRadial => ("bytes://mask-radial.svg", MASK_RADIAL),
            Self::MaskBrush => ("bytes://mask-brush.svg", MASK_BRUSH),
            Self::MaskLuma => ("bytes://mask-luma.svg", MASK_LUMA),
        }
    }
}

/// Monochrome SVG image for a `StepIcon` (used in tool buttons and menus).
pub fn step_icon_image(
    icon: StepIcon,
    size: f32,
    tint: egui::Color32,
) -> egui::Image<'static> {
    let (uri, bytes) = icon.asset();
    svg_image(uri, bytes, egui::vec2(size, size), tint)
}

/// Compact inline visibility (eye / eye-off) toggle button for Step 4 mask rows.
pub fn eye_toggle_button(ui: &mut egui::Ui, visible: bool, tooltip: &str) -> egui::Response {
    let (uri, bytes, tint) = if visible {
        ("bytes://eye.svg", EYE, ui.visuals().text_color())
    } else {
        ("bytes://eye-off.svg", EYE_OFF, ui.visuals().weak_text_color())
    };
    let image = svg_image(uri, bytes, egui::vec2(14.0, 14.0), tint).sense(egui::Sense::click());
    ui.add_sized(egui::vec2(20.0, 20.0), image)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Monochrome SVG icon for a Step 4 boolean mask combine operation
/// (`Add`, `Subtract`, `Intersect`).
pub fn mask_op_icon(
    op: crate::core::sidecar::MaskCombineOp,
    size: f32,
    tint: egui::Color32,
) -> egui::Image<'static> {
    let (uri, bytes) = match op {
        crate::core::sidecar::MaskCombineOp::Add => ("bytes://mask-op-add.svg", MASK_OP_ADD),
        crate::core::sidecar::MaskCombineOp::Subtract => {
            ("bytes://mask-op-subtract.svg", MASK_OP_SUBTRACT)
        }
        crate::core::sidecar::MaskCombineOp::Intersect => {
            ("bytes://mask-op-intersect.svg", MASK_OP_INTERSECT)
        }
    };
    svg_image(uri, bytes, egui::vec2(size, size), tint)
}

/// Compact `+` icon menu button used on Step 4 `Masks` and `Components` headers.
pub fn plus_menu_button<R>(
    ui: &mut egui::Ui,
    enabled: bool,
    tooltip: &str,
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<egui::InnerResponse<R>> {
    let tint = if enabled {
        ui.visuals().text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    let icon = svg_image("bytes://mask-op-add.svg", MASK_OP_ADD, egui::vec2(14.0, 14.0), tint);
    let original_padding = ui.spacing().button_padding;
    ui.spacing_mut().button_padding = egui::Vec2::ZERO;
    let button = egui::Button::image(icon)
        .frame(false)
        .min_size(egui::vec2(22.0, 22.0));
    let menu = if enabled {
        let (response, inner) =
            egui::containers::menu::MenuButton::from_button(button).ui(ui, |menu_ui| {
                menu_ui.style_mut().spacing.button_padding = original_padding;
                content(menu_ui)
            });
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tooltip);
        inner
    } else {
        ui.add_enabled(false, button)
            .on_disabled_hover_text(tooltip);
        None
    };
    ui.spacing_mut().button_padding = original_padding;
    menu
}

/// Compact frameless menu button showing a component's boolean combine icon
/// (`Add` / `Subtract` / `Intersect`), opening a mode picker on click.
pub fn mask_op_menu_button<R>(
    ui: &mut egui::Ui,
    op: crate::core::sidecar::MaskCombineOp,
    tint: egui::Color32,
    tooltip: &str,
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> Option<egui::InnerResponse<R>> {
    let original_padding = ui.spacing().button_padding;
    ui.spacing_mut().button_padding = egui::Vec2::ZERO;
    let button = egui::Button::image(mask_op_icon(op, 12.0, tint))
        .frame(false)
        .min_size(egui::vec2(20.0, 20.0));
    let (response, menu) =
        egui::containers::menu::MenuButton::from_button(button).ui(ui, |menu_ui| {
            menu_ui.style_mut().spacing.button_padding = original_padding;
            content(menu_ui)
        });
    ui.spacing_mut().button_padding = original_padding;
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    menu
}

/// Compact square icon toggle/action button (`30×28 px`, 18px SVG) for tool
/// rows in the Develop right sidebar.
pub fn icon_toggle_button(
    ui: &mut egui::Ui,
    icon: StepIcon,
    selected: bool,
    enabled: bool,
    tooltip: &str,
) -> egui::Response {
    let size = egui::vec2(32.0, 28.0);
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
    let (fill, stroke, tint) = if !enabled {
        (
            visuals.widgets.noninteractive.bg_fill,
            visuals.widgets.noninteractive.bg_stroke,
            visuals.weak_text_color(),
        )
    } else if selected {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.25, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.hovered.bg_stroke,
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    };

    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, fill);
    painter.rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Inside);

    let (uri, bytes) = icon.asset();
    let icon_size = egui::vec2(17.0, 17.0);
    let icon_rect = egui::Rect::from_center_size(rect.center(), icon_size);
    svg_image(uri, bytes, icon_size, tint).paint_at(ui, icon_rect);

    response
}

/// Monochrome location pin SVG image (used in filmstrip badges and GPS UI).
pub fn map_pin_icon(size: f32, tint: egui::Color32) -> egui::Image<'static> {
    svg_image("bytes://map-pin.svg", MAP_PIN, egui::vec2(size, size), tint)
}

/// Paints a compact, high-contrast location pin badge in the bottom-right
/// corner of a thumbnail rect (avoiding Cull's top-right flag indicator).
pub fn paint_gps_pin_badge(ui: &mut egui::Ui, thumb_rect: egui::Rect, preview_only: bool) {
    let badge_size = 18.0;
    let inset = 3.0;
    let badge_rect = egui::Rect::from_min_size(
        egui::pos2(
            thumb_rect.right() - badge_size - inset,
            thumb_rect.bottom() - badge_size - inset,
        ),
        egui::vec2(badge_size, badge_size),
    );
    let (fill, stroke, tint) = if preview_only {
        (
            egui::Color32::from_rgba_unmultiplied(40, 32, 12, 210),
            egui::Stroke::new(1.0, egui::Color32::from_rgb(245, 195, 75)),
            egui::Color32::from_rgb(255, 210, 95),
        )
    } else {
        (
            egui::Color32::from_rgba_unmultiplied(15, 28, 22, 205),
            egui::Stroke::new(1.0, egui::Color32::from_rgb(95, 210, 155)),
            egui::Color32::from_rgb(135, 240, 185),
        )
    };
    let painter = ui.painter();
    painter.rect_filled(badge_rect, 4.0, fill);
    painter.rect_stroke(badge_rect, 4.0, stroke, egui::StrokeKind::Inside);
    let icon_rect = egui::Rect::from_center_size(badge_rect.center(), egui::vec2(12.0, 12.0));
    map_pin_icon(12.0, tint).paint_at(ui, icon_rect);
}

/// Compact sort-direction toggle button (up/down SVG arrow) matching the
/// height of adjacent `ComboBox` controls in the Library toolbar.
pub fn sort_direction_button(ui: &mut egui::Ui, ascending: bool) -> egui::Response {
    let tooltip = if ascending {
        "Ascending (click for Descending)"
    } else {
        "Descending (click for Ascending)"
    };
    let size = egui::vec2(24.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);

    let visuals = ui.visuals();
    let (fill, stroke, tint) = if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.hovered.bg_stroke,
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    };
    let painter = ui.painter();
    painter.rect_filled(rect, visuals.widgets.inactive.corner_radius, fill);
    painter.rect_stroke(
        rect,
        visuals.widgets.inactive.corner_radius,
        stroke,
        egui::StrokeKind::Inside,
    );

    let (uri, bytes) = if ascending {
        ("bytes://arrow-up.svg", ARROW_UP)
    } else {
        ("bytes://arrow-down.svg", ARROW_DOWN)
    };
    let icon_size = egui::vec2(13.0, 13.0);
    let icon_rect = egui::Rect::from_center_size(rect.center(), icon_size);
    svg_image(uri, bytes, icon_size, tint).paint_at(ui, icon_rect);
    response
}

/// Paints a compact, icon-only edited badge (sliders glyph, no text) in the
/// bottom-left corner of a thumbnail rect.
pub fn paint_edited_badge(ui: &mut egui::Ui, thumb_rect: egui::Rect) {
    let badge_size = 18.0;
    let inset = 4.0;
    let badge_rect = egui::Rect::from_min_size(
        egui::pos2(
            thumb_rect.left() + inset,
            thumb_rect.bottom() - badge_size - inset,
        ),
        egui::vec2(badge_size, badge_size),
    );
    let fill = egui::Color32::from_rgba_unmultiplied(15, 24, 34, 210);
    let stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(110, 175, 235));
    let tint = egui::Color32::from_rgb(155, 210, 255);
    let painter = ui.painter();
    painter.rect_filled(badge_rect, 4.0, fill);
    painter.rect_stroke(badge_rect, 4.0, stroke, egui::StrokeKind::Inside);
    let icon_rect = egui::Rect::from_center_size(badge_rect.center(), egui::vec2(12.0, 12.0));
    svg_image("bytes://edited.svg", EDITED, egui::vec2(12.0, 12.0), tint).paint_at(ui, icon_rect);
}

/// Paints a compact, icon-only tag badge in the bottom-left badge cluster of a
/// thumbnail rect at `left_x`, returning its `Rect` for optional hover tooltips.
pub fn paint_tag_badge(ui: &mut egui::Ui, thumb_rect: egui::Rect, left_x: f32) -> egui::Rect {
    let badge_size = 18.0;
    let inset = 4.0;
    let badge_rect = egui::Rect::from_min_size(
        egui::pos2(left_x, thumb_rect.bottom() - badge_size - inset),
        egui::vec2(badge_size, badge_size),
    );
    let fill = egui::Color32::from_rgba_unmultiplied(26, 18, 36, 210);
    let stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(175, 135, 235));
    let tint = egui::Color32::from_rgb(205, 175, 250);
    let painter = ui.painter();
    painter.rect_filled(badge_rect, 4.0, fill);
    painter.rect_stroke(badge_rect, 4.0, stroke, egui::StrokeKind::Inside);
    let icon_rect = egui::Rect::from_center_size(badge_rect.center(), egui::vec2(12.0, 12.0));
    svg_image("bytes://tag.svg", TAG, egui::vec2(12.0, 12.0), tint).paint_at(ui, icon_rect);
    badge_rect
}

/// Paints a compact star-rating badge (`"4★"`) in the bottom-left corner of a
/// thumbnail rect (opposite the bottom-right GPS pin badge). No-op for `0` or
/// out-of-range ratings.
pub fn paint_rating_badge(ui: &mut egui::Ui, thumb_rect: egui::Rect, rating: u8) {
    if !(1..=5).contains(&rating) {
        return;
    }
    let gold = egui::Color32::from_rgb(0xE0, 0xB4, 0x00);
    let fill = egui::Color32::from_rgba_unmultiplied(18, 16, 12, 210);
    let stroke = egui::Stroke::new(1.0, gold.gamma_multiply(0.85));
    let painter = ui.painter();
    let galley = painter.layout_no_wrap(
        format!("{rating}★"),
        egui::FontId::proportional(10.5),
        gold,
    );
    let inset = 3.0;
    let badge_w = (galley.size().x + 6.0).max(20.0);
    let badge_h = 16.0;
    let badge_rect = egui::Rect::from_min_size(
        egui::pos2(thumb_rect.left() + inset, thumb_rect.bottom() - badge_h - inset),
        egui::vec2(badge_w, badge_h),
    );
    painter.rect_filled(badge_rect, 4.0, fill);
    painter.rect_stroke(badge_rect, 4.0, stroke, egui::StrokeKind::Inside);
    let text_pos = egui::pos2(
        badge_rect.center().x - galley.size().x * 0.5,
        badge_rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, gold);
}

/// Compact fixed-size icon button unaffected by global `style.spacing.button_padding`.
fn compact_icon_button(
    ui: &mut egui::Ui,
    uri: &'static str,
    bytes: &'static [u8],
    icon_size: f32,
    button_size: egui::Vec2,
    tint: egui::Color32,
    tooltip: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(button_size, egui::Sense::click());
    let response = response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    let visuals = ui.visuals();
    let (fill, stroke, resolved_tint) = if response.is_pointer_button_down_on() {
        (
            visuals.widgets.active.bg_fill,
            visuals.widgets.active.bg_stroke,
            visuals.strong_text_color(),
        )
    } else if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.hovered.bg_stroke,
            tint,
        )
    } else {
        (egui::Color32::TRANSPARENT, egui::Stroke::NONE, tint)
    };
    if fill != egui::Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, fill);
    }
    if stroke != egui::Stroke::NONE {
        ui.painter()
            .rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Inside);
    }
    let icon_rect = egui::Rect::from_center_size(rect.center(), egui::vec2(icon_size, icon_size));
    svg_image(uri, bytes, egui::vec2(icon_size, icon_size), resolved_tint)
        .paint_at(ui, icon_rect);
    response
}

/// Compact `24×24` SVG checkmark button for inline confirm actions.
pub fn check_button(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    let tint = ui.visuals().selection.stroke.color;
    compact_icon_button(
        ui,
        "bytes://check.svg",
        CHECK,
        14.0,
        egui::vec2(24.0, 24.0),
        tint,
        tooltip,
    )
}

/// Compact `24×24` SVG close button for inline cancel actions.
pub fn inline_close_button(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    let tint = ui.visuals().text_color();
    compact_icon_button(
        ui,
        "bytes://close.svg",
        CLOSE,
        13.0,
        egui::vec2(24.0, 24.0),
        tint,
        tooltip,
    )
}

/// Compact `24×24` SVG plus button for inline add actions (zero `button_padding`
/// inflation so sidebar rows never push resizable panels wider).
pub fn inline_add_button(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    let tint = ui.visuals().text_color();
    compact_icon_button(
        ui,
        "bytes://mask-op-add.svg",
        MASK_OP_ADD,
        13.0,
        egui::vec2(24.0, 24.0),
        tint,
        tooltip,
    )
}

/// Compact `20×22` SVG chevron button for inline prev/next cycling.
pub fn inline_chevron_button(
    ui: &mut egui::Ui,
    direction: Chevron,
    tooltip: &str,
) -> egui::Response {
    let (uri, bytes) = match direction {
        Chevron::Left => ("bytes://chevron-left.svg", CHEVRON_LEFT),
        Chevron::Right => ("bytes://chevron-right.svg", CHEVRON_RIGHT),
    };
    let tint = ui.visuals().text_color();
    compact_icon_button(ui, uri, bytes, 13.0, egui::vec2(20.0, 22.0), tint, tooltip)
}

/// Paints a crisp vector disclosure triangle (down-pointing when `down == true`,
/// right-pointing when `false`) without relying on Unicode font glyphs.
pub fn paint_disclosure_triangle(
    painter: &egui::Painter,
    center: egui::Pos2,
    down: bool,
    color: egui::Color32,
) {
    let pts = if down {
        vec![
            egui::pos2(center.x - 3.0, center.y - 1.5),
            egui::pos2(center.x + 3.0, center.y - 1.5),
            egui::pos2(center.x, center.y + 2.5),
        ]
    } else {
        vec![
            egui::pos2(center.x - 1.5, center.y - 3.0),
            egui::pos2(center.x + 2.5, center.y),
            egui::pos2(center.x - 1.5, center.y + 3.0),
        ]
    };
    painter.add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
}

/// Paints a crisp vector radio indicator (filled circle when `active`, subtle
/// stroked ring when inactive) without relying on `●`/`○` font glyphs.
pub fn paint_radio_dot(
    painter: &egui::Painter,
    center: egui::Pos2,
    active: bool,
    active_color: egui::Color32,
    inactive_color: egui::Color32,
) {
    if active {
        painter.circle_filled(center, 3.5, active_color);
    } else {
        painter.circle_stroke(center, 3.2, egui::Stroke::new(1.2, inactive_color));
    }
}
