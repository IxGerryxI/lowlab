//! SVG icons used by the UI.

use eframe::egui;

const MORE_VERTICAL: &[u8] = include_bytes!("../../assets/icons/more-vertical.svg");
const CULL: &[u8] = include_bytes!("../../assets/icons/cull.svg");
const CLOSE: &[u8] = include_bytes!("../../assets/icons/close.svg");
const ARROW_LEFT: &[u8] = include_bytes!("../../assets/icons/arrow-left.svg");
const TRASH: &[u8] = include_bytes!("../../assets/icons/trash.svg");
const CHEVRON_LEFT: &[u8] = include_bytes!("../../assets/icons/chevron-left.svg");
const CHEVRON_RIGHT: &[u8] = include_bytes!("../../assets/icons/chevron-right.svg");
const ZOOM_RESET: &[u8] = include_bytes!("../../assets/icons/zoom-reset.svg");
const ADD_FOLDER: &[u8] = include_bytes!("../../assets/icons/add-folder.svg");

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
    response.on_hover_text("More options");
    menu
}

pub fn cull_button(ui: &mut egui::Ui) -> egui::Response {
    svg_button(
        ui,
        "bytes://cull.svg",
        CULL,
        egui::vec2(22.0, 22.0),
        egui::vec2(30.0, 30.0),
        "Cull images",
    )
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

pub fn back_button(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    svg_button(
        ui,
        "bytes://arrow-left.svg",
        ARROW_LEFT,
        egui::vec2(20.0, 20.0),
        egui::vec2(28.0, 28.0),
        tooltip,
    )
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
