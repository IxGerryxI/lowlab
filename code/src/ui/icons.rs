//! SVG icons used by the UI.

use eframe::egui;

const MORE_VERTICAL: &[u8] = include_bytes!("../../assets/icons/more-vertical.svg");
const BROOM: &[u8] = include_bytes!("../../assets/icons/broom.svg");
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
    ui.add_sized(button_size, image).on_hover_text(tooltip)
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

pub fn broom_button(ui: &mut egui::Ui) -> egui::Response {
    svg_button(
        ui,
        "bytes://broom.svg",
        BROOM,
        egui::vec2(22.0, 22.0),
        egui::vec2(30.0, 30.0),
        "Cull images",
    )
}

pub enum Chevron {
    Left,
    Right,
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
