//! Shared pure-UI Virtual Edit controls for Develop (pinned bar directly under
//! the Histogram) and Library (single-selection right-sidebar inspector).
//!
//! Pure presentation (AGENTS.md): emits `VirtualEditAction` commands for
//! `LowLabApp` to mutate `ImageSidecar`, dispatch debounced saves, and trigger
//! fast background re-renders without touching disk or image buffers directly.

use eframe::egui;
use uuid::Uuid;

use crate::core::sidecar::ImageSidecar;
use crate::ui::icons;

/// Ephemeral UI state for inline rename & non-neutral delete confirmation.
#[derive(Clone, Debug, Default)]
pub struct VirtualEditUiState {
    pub renaming_edit_id: Option<Uuid>,
    pub rename_buffer: String,
    pub rename_focus_pending: bool,
    pub rename_error: Option<String>,
    pub confirm_delete: Option<(Uuid, String)>,
}

impl VirtualEditUiState {
    pub fn begin_rename(&mut self, id: Uuid, current_name: impl Into<String>) {
        self.renaming_edit_id = Some(id);
        self.rename_buffer = current_name.into();
        self.rename_focus_pending = true;
        self.rename_error = None;
        self.confirm_delete = None;
    }

    pub fn cancel_rename(&mut self) {
        self.renaming_edit_id = None;
        self.rename_buffer.clear();
        self.rename_focus_pending = false;
        self.rename_error = None;
    }

    pub fn reset_for_new_photo(&mut self) {
        self.cancel_rename();
        self.confirm_delete = None;
    }

    pub fn is_editing_text(&self) -> bool {
        self.renaming_edit_id.is_some()
    }
}

/// Command emitted by Develop's Virtual Edit bar or Library's right-sidebar
/// Virtual Edits section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualEditAction {
    Select(Uuid),
    CreateBlank,
    DuplicateActive,
    Rename { id: Uuid, name: String },
    Delete(Uuid),
    Cycle(isize),
    OpenInDevelop(Uuid),
}

/// Validates a candidate Virtual Edit rename against `sidecar` (trimmed,
/// 1..=128 chars, unique case-insensitively across sibling edits).
pub fn validate_rename(
    sidecar: &ImageSidecar,
    edit_id: Uuid,
    raw: &str,
) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Edit name cannot be empty".to_string());
    }
    if trimmed.chars().count() > 128 {
        return Err("Edit name must be 128 characters or fewer".to_string());
    }
    if sidecar.has_edit_name(trimmed, Some(edit_id)) {
        return Err("An edit with this name already exists".to_string());
    }
    Ok(trimmed.to_string())
}

/// Handles `Alt+[` (previous edit) and `Alt+]` (next edit) in Develop when no
/// modal or text input owns keyboard focus and the photo has `>1` Virtual Edit.
pub fn handle_develop_shortcuts(
    ctx: &egui::Context,
    edit_count: usize,
    modal_open: bool,
) -> Option<VirtualEditAction> {
    if edit_count <= 1 || modal_open || ctx.egui_wants_keyboard_input() {
        return None;
    }
    ctx.input(|input| {
        for event in &input.events {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
            {
                if modifiers.alt && !modifiers.ctrl && !modifiers.command {
                    if *key == egui::Key::OpenBracket {
                        return Some(VirtualEditAction::Cycle(-1));
                    }
                    if *key == egui::Key::CloseBracket {
                        return Some(VirtualEditAction::Cycle(1));
                    }
                }
            }
        }
        None
    })
}

/// Pinned Virtual Edit switcher & management bar rendered directly below the
/// Histogram in the Develop right sidebar (RAW photos only).
pub fn show_develop_bar(
    ui: &mut egui::Ui,
    sidecar: Option<&ImageSidecar>,
    loading: bool,
    error: Option<&str>,
    ui_state: &mut VirtualEditUiState,
) -> Option<VirtualEditAction> {
    let mut action = None;

    if loading {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(12.0));
            ui.label(egui::RichText::new("Loading edits…").small().weak());
        });
        return None;
    }
    if let Some(error) = error {
        ui.label(egui::RichText::new("Virtual Edits (read-only)").small().weak())
            .on_hover_text(error);
        return None;
    }
    let sidecar = sidecar?;

    prune_stale_ui_state(sidecar, ui_state);

    let active_id = sidecar.active_edit_id;
    let active_edit = sidecar.active_edit();
    let active_name = active_edit
        .map(|edit| edit.name.as_str())
        .unwrap_or("Default");
    let active_is_edited = active_edit.is_some_and(|edit| !edit.adjustments.is_neutral());
    let edit_count = sidecar.edits.len();
    let active_index = sidecar
        .edits
        .iter()
        .position(|edit| edit.id == active_id)
        .unwrap_or(0);

    if ui_state.renaming_edit_id == Some(active_id) {
        if let Some(rename_action) = show_inline_rename_row(ui, sidecar, active_id, ui_state) {
            action = Some(rename_action);
        }
    } else {
        let row_width = ui.available_width();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let label_resp = ui.label(egui::RichText::new("Edit").small().strong().weak());

            // Exact right-controls footprint:
            // - single edit: plus (22) + gap (2) + more (22) = 46
            // - multi edit: chevrons (20 + 2 + 20 + 2) + plus (22) + gap (2) + more (22) = 90
            let right_controls_width = if edit_count > 1 { 96.0 } else { 52.0 };
            let combo_width =
                (row_width - label_resp.rect.width() - right_controls_width - 12.0).max(60.0);

            let selected_label = if edit_count > 1 {
                format!("{active_name} ({}/{edit_count})", active_index + 1)
            } else {
                active_name.to_string()
            };

            egui::ComboBox::from_id_salt("lowlab-develop-virtual-edit")
                .width(combo_width)
                .truncate()
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    for edit in &sidecar.edits {
                        let is_active = edit.id == active_id;
                        let is_edited = !edit.adjustments.is_neutral();
                        let label = if is_edited {
                            format!("{}  •", edit.name)
                        } else {
                            edit.name.clone()
                        };
                        if ui.selectable_label(is_active, label).clicked() && !is_active {
                            ui_state.confirm_delete = None;
                            action = Some(VirtualEditAction::Select(edit.id));
                        }
                    }
                });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                icons::more_menu_button(ui, true, false, "Manage Virtual Edit", |menu_ui| {
                    if menu_ui.button("Rename").clicked() {
                        ui_state.begin_rename(active_id, active_name);
                        menu_ui.close();
                    }
                    let can_delete = edit_count > 1;
                    let delete_resp = menu_ui.add_enabled(
                        can_delete,
                        egui::Button::new(
                            egui::RichText::new("Delete").color(if can_delete {
                                egui::Color32::LIGHT_RED
                            } else {
                                menu_ui.visuals().weak_text_color()
                            }),
                        ),
                    );
                    if delete_resp
                        .on_disabled_hover_text("The last Virtual Edit cannot be deleted")
                        .clicked()
                    {
                        if active_is_edited {
                            ui_state.confirm_delete = Some((active_id, active_name.to_string()));
                        } else {
                            action = Some(VirtualEditAction::Delete(active_id));
                        }
                        menu_ui.close();
                    }
                });

                icons::plus_menu_button(ui, true, "Create or duplicate Virtual Edit", |menu_ui| {
                    if menu_ui.button("New Blank Edit").clicked() {
                        ui_state.confirm_delete = None;
                        action = Some(VirtualEditAction::CreateBlank);
                        menu_ui.close();
                    }
                    if menu_ui.button("Duplicate Current").clicked() {
                        ui_state.confirm_delete = None;
                        action = Some(VirtualEditAction::DuplicateActive);
                        menu_ui.close();
                    }
                });

                if edit_count > 1 {
                    if icons::inline_chevron_button(
                        ui,
                        icons::Chevron::Right,
                        "Next Virtual Edit (Alt+])",
                    )
                    .clicked()
                    {
                        ui_state.confirm_delete = None;
                        action = Some(VirtualEditAction::Cycle(1));
                    }
                    if icons::inline_chevron_button(
                        ui,
                        icons::Chevron::Left,
                        "Previous Virtual Edit (Alt+[)",
                    )
                    .clicked()
                    {
                        ui_state.confirm_delete = None;
                        action = Some(VirtualEditAction::Cycle(-1));
                    }
                }
            });
        });
    }

    if let Some(delete_action) = show_delete_confirm_strip(ui, ui_state) {
        action = Some(delete_action);
    }

    action
}

/// Library single-selection right-sidebar `Virtual Edits` section (RAW photos
/// only, placed below `Rating`).
pub fn show_library_inspector_section(
    ui: &mut egui::Ui,
    sidecar: Option<&ImageSidecar>,
    loading: bool,
    error: Option<&str>,
    ui_state: &mut VirtualEditUiState,
) -> Option<VirtualEditAction> {
    let mut action = None;

    ui.separator();
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Virtual Edits").size(15.0).strong());
        if let Some(sidecar) = sidecar {
            if sidecar.edits.len() > 1 {
                ui.label(
                    egui::RichText::new(format!("({})", sidecar.edits.len()))
                        .small()
                        .weak(),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                if ui
                    .small_button("Duplicate")
                    .on_hover_text("Duplicate active Virtual Edit")
                    .clicked()
                {
                    ui_state.confirm_delete = None;
                    action = Some(VirtualEditAction::DuplicateActive);
                }
                if ui
                    .small_button("+ New")
                    .on_hover_text("Create a new blank Virtual Edit")
                    .clicked()
                {
                    ui_state.confirm_delete = None;
                    action = Some(VirtualEditAction::CreateBlank);
                }
            });
        }
    });

    if loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Loading edits…");
        });
        return None;
    }
    if let Some(error) = error {
        ui.colored_label(egui::Color32::LIGHT_RED, "Sidecar is read-only");
        ui.label(egui::RichText::new(error).weak().small());
        return None;
    }
    let sidecar = sidecar?;

    prune_stale_ui_state(sidecar, ui_state);

    let edit_count = sidecar.edits.len();
    let active_id = sidecar.active_edit_id;

    ui.add_space(2.0);
    for edit in &sidecar.edits {
        let is_active = edit.id == active_id;
        let is_edited = !edit.adjustments.is_neutral();

        if ui_state.renaming_edit_id == Some(edit.id) {
            if let Some(rename_action) = show_inline_rename_row(ui, sidecar, edit.id, ui_state) {
                action = Some(rename_action);
            }
            continue;
        }

        ui.push_id(("lib-virtual-edit", edit.id), |ui| {
            let row_avail = ui.available_width();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let row_width = (row_avail - 28.0).max(60.0);
                let resp = paint_selectable_edit_row(
                    ui,
                    row_width,
                    22.0,
                    &edit.name,
                    is_active,
                    is_edited,
                )
                .on_hover_text(if is_active {
                    "Active Virtual Edit · Double-click to open in Develop"
                } else {
                    "Click to set active · Double-click to open in Develop"
                });
                if resp.double_clicked() {
                    ui_state.confirm_delete = None;
                    action = Some(VirtualEditAction::OpenInDevelop(edit.id));
                } else if resp.clicked() && !is_active {
                    ui_state.confirm_delete = None;
                    action = Some(VirtualEditAction::Select(edit.id));
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    icons::more_menu_button(ui, true, false, "Virtual Edit options", |menu_ui| {
                        if menu_ui.button("Open in Develop").clicked() {
                            action = Some(VirtualEditAction::OpenInDevelop(edit.id));
                            menu_ui.close();
                        }
                        if menu_ui.button("Rename").clicked() {
                            ui_state.begin_rename(edit.id, &edit.name);
                            menu_ui.close();
                        }
                        let can_delete = edit_count > 1;
                        let delete_btn = menu_ui.add_enabled(
                            can_delete,
                            egui::Button::new(
                                egui::RichText::new("Delete").color(if can_delete {
                                    egui::Color32::LIGHT_RED
                                } else {
                                    menu_ui.visuals().weak_text_color()
                                }),
                            ),
                        );
                        if delete_btn
                            .on_disabled_hover_text("The last Virtual Edit cannot be deleted")
                            .clicked()
                        {
                            if is_edited {
                                ui_state.confirm_delete = Some((edit.id, edit.name.clone()));
                            } else {
                                action = Some(VirtualEditAction::Delete(edit.id));
                            }
                            menu_ui.close();
                        }
                    });
                });
            });
        });
    }

    if let Some(delete_action) = show_delete_confirm_strip(ui, ui_state) {
        action = Some(delete_action);
    }

    action
}

/// Selectable menu/popover row for choosing a Virtual Edit, with a painted
/// vector radio dot instead of missing `●`/`○` Unicode glyphs.
pub fn show_edit_menu_row(
    ui: &mut egui::Ui,
    name: &str,
    is_active: bool,
    is_edited: bool,
) -> egui::Response {
    let width = ui.available_width().max(130.0);
    paint_selectable_edit_row(ui, width, 22.0, name, is_active, is_edited)
}

fn paint_selectable_edit_row(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    name: &str,
    is_active: bool,
    is_edited: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let visuals = ui.visuals();
    let (bg, text_color) = if is_active {
        (visuals.selection.bg_fill, visuals.strong_text_color())
    } else if response.hovered() {
        (visuals.widgets.hovered.bg_fill, visuals.strong_text_color())
    } else {
        (egui::Color32::TRANSPARENT, visuals.text_color())
    };

    let painter = ui.painter();
    if bg != egui::Color32::TRANSPARENT {
        painter.rect_filled(rect, 4.0, bg);
    }

    let dot_center = egui::pos2(rect.left() + 10.0, rect.center().y);
    icons::paint_radio_dot(
        painter,
        dot_center,
        is_active,
        visuals.selection.stroke.color,
        visuals.weak_text_color(),
    );

    let text_left = rect.left() + 20.0;
    let text_right = (rect.right() - 6.0).max(text_left + 8.0);
    let display = if is_edited {
        format!("{name}  •")
    } else {
        name.to_string()
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let galley = painter.layout_no_wrap(display, font, text_color);
    let clip_rect = egui::Rect::from_min_max(
        egui::pos2(text_left, rect.top()),
        egui::pos2(text_right, rect.bottom()),
    );
    painter.with_clip_rect(clip_rect).galley(
        egui::pos2(text_left, rect.center().y - galley.size().y * 0.5),
        galley,
        text_color,
    );
    response
}

fn prune_stale_ui_state(sidecar: &ImageSidecar, ui_state: &mut VirtualEditUiState) {
    if let Some(renaming) = ui_state.renaming_edit_id {
        if !sidecar.edits.iter().any(|edit| edit.id == renaming) {
            ui_state.cancel_rename();
        }
    }
    if let Some((del_id, _)) = ui_state.confirm_delete {
        if sidecar.edits.len() <= 1 || !sidecar.edits.iter().any(|edit| edit.id == del_id) {
            ui_state.confirm_delete = None;
        }
    }
}

fn show_inline_rename_row(
    ui: &mut egui::Ui,
    sidecar: &ImageSidecar,
    edit_id: Uuid,
    ui_state: &mut VirtualEditUiState,
) -> Option<VirtualEditAction> {
    const ACTION_BTN_SIZE: f32 = 24.0;
    const GAP: f32 = 4.0;
    // Two fixed 24×24 SVG icon buttons + two gaps + small safety buffer so the
    // row never exceeds `available_width` or pushes the resizable sidebar wider.
    const RESERVED_WIDTH: f32 = ACTION_BTN_SIZE * 2.0 + GAP * 2.0 + 4.0;

    let mut action = None;
    let mut try_commit = false;
    let mut cancel = false;
    let mut outside_blur = false;

    let row_width = ui.available_width();
    let input_width = (row_width - RESERVED_WIDTH).max(40.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        let resp = ui.add(
            egui::TextEdit::singleline(&mut ui_state.rename_buffer)
                .desired_width(input_width)
                .margin(egui::Margin::symmetric(8, 5))
                .hint_text("Edit name"),
        );
        if ui_state.rename_focus_pending {
            resp.request_focus();
            ui_state.rename_focus_pending = false;
        }

        let save_resp = icons::check_button(ui, "Save name (Enter)");
        let cancel_resp = icons::inline_close_button(ui, "Cancel (Esc)");

        let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
        let esc_pressed = ui.input(|i| i.key_pressed(egui::Key::Escape));

        let save_triggered = save_resp.clicked() || save_resp.is_pointer_button_down_on();
        let cancel_triggered = cancel_resp.clicked() || cancel_resp.is_pointer_button_down_on();

        // Priority: Cancel > Save/Enter > Outside blur (prevents pointer-down
        // on Save/Cancel from triggering blur-unmount before the click registers).
        if esc_pressed || cancel_triggered {
            cancel = true;
        } else if save_triggered || (resp.lost_focus() && enter_pressed) {
            try_commit = true;
        } else if resp.lost_focus() {
            outside_blur = true;
        }
    });

    if cancel {
        ui_state.cancel_rename();
        return None;
    }

    if outside_blur {
        match validate_rename(sidecar, edit_id, &ui_state.rename_buffer) {
            Ok(valid) => {
                let unchanged = sidecar
                    .edits
                    .iter()
                    .find(|e| e.id == edit_id)
                    .is_some_and(|e| e.name == valid);
                ui_state.cancel_rename();
                if !unchanged {
                    action = Some(VirtualEditAction::Rename {
                        id: edit_id,
                        name: valid,
                    });
                }
            }
            Err(_) => {
                ui_state.cancel_rename();
            }
        }
        return action;
    }

    if try_commit {
        match validate_rename(sidecar, edit_id, &ui_state.rename_buffer) {
            Ok(valid) => {
                let unchanged = sidecar
                    .edits
                    .iter()
                    .find(|e| e.id == edit_id)
                    .is_some_and(|e| e.name == valid);
                ui_state.cancel_rename();
                if !unchanged {
                    action = Some(VirtualEditAction::Rename {
                        id: edit_id,
                        name: valid,
                    });
                }
            }
            Err(err) => {
                ui_state.rename_error = Some(err);
                ui_state.rename_focus_pending = true;
            }
        }
    }

    if let Some(err) = ui_state.rename_error.as_deref() {
        ui.label(
            egui::RichText::new(err)
                .small()
                .color(egui::Color32::LIGHT_RED),
        );
    }

    action
}

fn show_delete_confirm_strip(
    ui: &mut egui::Ui,
    ui_state: &mut VirtualEditUiState,
) -> Option<VirtualEditAction> {
    let (id, name) = ui_state.confirm_delete.clone()?;
    let mut action = None;
    ui.add_space(2.0);
    egui::Frame::NONE
        .fill(ui.visuals().faint_bg_color)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                ui.spacing_mut().item_spacing.x = 4.0;
                let max_label = (ui.available_width() - 110.0).max(40.0);
                ui.add_sized(
                    egui::vec2(max_label, 18.0),
                    egui::Label::new(
                        egui::RichText::new(format!("Delete '{name}'?"))
                            .small()
                            .color(egui::Color32::LIGHT_RED),
                    )
                    .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Cancel").clicked() {
                        ui_state.confirm_delete = None;
                    }
                    if ui
                        .small_button(
                            egui::RichText::new("Delete").color(egui::Color32::LIGHT_RED),
                        )
                        .clicked()
                    {
                        ui_state.confirm_delete = None;
                        action = Some(VirtualEditAction::Delete(id));
                    }
                });
            });
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rename_enforces_non_empty_length_and_case_insensitive_uniqueness() {
        let mut sc = ImageSidecar::new();
        let default_id = sc.active_edit_id;
        let bw_id = sc.create_edit("B&W").unwrap();

        assert!(validate_rename(&sc, bw_id, "   ").is_err());
        assert!(validate_rename(&sc, bw_id, &"a".repeat(129)).is_err());
        assert!(validate_rename(&sc, bw_id, "default").is_err());
        assert_eq!(
            validate_rename(&sc, bw_id, "  b&w  "),
            Ok("b&w".to_string()),
            "renaming an edit to a different casing of itself is allowed"
        );
        assert_eq!(
            validate_rename(&sc, default_id, "Color Master"),
            Ok("Color Master".to_string())
        );
    }

    #[test]
    fn develop_alt_bracket_shortcuts_cycle_when_multi_edit_and_unblocked() {
        fn run_shortcut(
            key: egui::Key,
            modifiers: egui::Modifiers,
            edit_count: usize,
            modal_open: bool,
        ) -> Option<VirtualEditAction> {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let mut result = None;
            let mut output = ctx.run_ui(input, |ui| {
                result = handle_develop_shortcuts(ui.ctx(), edit_count, modal_open);
            });
            output.textures_delta.clear();
            result
        }

        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            run_shortcut(egui::Key::OpenBracket, alt, 2, false),
            Some(VirtualEditAction::Cycle(-1))
        );
        assert_eq!(
            run_shortcut(egui::Key::CloseBracket, alt, 2, false),
            Some(VirtualEditAction::Cycle(1))
        );
        assert_eq!(run_shortcut(egui::Key::OpenBracket, alt, 1, false), None);
        assert_eq!(run_shortcut(egui::Key::OpenBracket, alt, 2, true), None);
        assert_eq!(
            run_shortcut(egui::Key::OpenBracket, egui::Modifiers::NONE, 2, false),
            None
        );
    }

    #[test]
    fn inline_rename_never_grows_sidebar_and_keeps_both_buttons_visible() {
        let mut sc = ImageSidecar::new();
        let edit2 = sc.create_edit("Edit 2").unwrap();

        for (in_develop, width) in [(true, 310.0f32), (true, 240.0), (false, 310.0), (false, 240.0)]
        {
            let ctx = egui::Context::default();
            egui_extras::install_image_loaders(&ctx);
            ctx.all_styles_mut(|style| {
                style.spacing.button_padding = egui::vec2(16.0, 8.0);
            });
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };

            let mut last_row_max_x = 0.0f32;
            let mut last_panel_inner_max_x = 0.0f32;
            let mut width_before_rename = 0.0f32;
            let mut ui_state = VirtualEditUiState::default();

            for frame in 0..12 {
                if frame == 2 {
                    width_before_rename = egui::containers::panel::PanelState::load(
                        &ctx,
                        egui::Id::new("sidebar-right"),
                    )
                    .expect("sidebar panel state before rename")
                    .outer_rect
                    .width();
                    ui_state.begin_rename(edit2, "Edit 2");
                }
                let mut output = ctx.run_ui(input.clone(), |ui| {
                    egui::Panel::right("sidebar-right")
                        .default_size(width)
                        .min_size(240.0)
                        .resizable(true)
                        .show(ui, |ui| {
                            // Simulates existing full-width sidebar content (e.g. Histogram / FileInfo).
                            ui.allocate_space(egui::vec2(ui.available_width(), 1.0));
                            last_panel_inner_max_x = ui.max_rect().max.x;
                            let resp = if in_develop {
                                ui.scope(|ui| {
                                    let _ = show_develop_bar(
                                        ui,
                                        Some(&sc),
                                        false,
                                        None,
                                        &mut ui_state,
                                    );
                                })
                                .response
                            } else {
                                ui.scope(|ui| {
                                    let _ = show_library_inspector_section(
                                        ui,
                                        Some(&sc),
                                        false,
                                        None,
                                        &mut ui_state,
                                    );
                                })
                                .response
                            };
                            last_row_max_x = resp.rect.max.x;
                        });
                    egui::CentralPanel::default().show(ui, |_| {});
                });
                output.textures_delta.clear();
            }

            let panel =
                egui::containers::panel::PanelState::load(&ctx, egui::Id::new("sidebar-right"))
                    .expect("sidebar panel state");
            assert!(
                panel.outer_rect.width() <= width_before_rename + 1.0,
                "in_develop={in_develop}, width={width}: sidebar grew from {width_before_rename} to {}",
                panel.outer_rect.width()
            );
            assert!(
                last_row_max_x <= last_panel_inner_max_x + 1.0,
                "in_develop={in_develop}, width={width}: rename row overflowed ({last_row_max_x} > {last_panel_inner_max_x})"
            );
        }
    }

    #[test]
    fn inline_rename_save_and_cancel_buttons_work_without_blur_race() {
        let mut sc = ImageSidecar::new();
        let edit2 = sc.create_edit("Edit 2").unwrap();

        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        ctx.all_styles_mut(|style| {
            style.spacing.button_padding = egui::vec2(16.0, 8.0);
        });
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let mut ui_state = VirtualEditUiState::default();
        ui_state.begin_rename(edit2, "Warm Look");

        let run = |events: Vec<egui::Event>,
                   state: &mut VirtualEditUiState|
         -> (Option<VirtualEditAction>, egui::Rect, egui::Rect) {
            let mut got = None;
            let mut panel_rect = egui::Rect::NOTHING;
            let mut row_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::Panel::right("sidebar-right")
                        .default_size(310.0)
                        .min_size(240.0)
                        .resizable(true)
                        .show(ui, |ui| {
                            panel_rect = ui.max_rect();
                            let inner = ui.scope(|ui| {
                                got = show_develop_bar(ui, Some(&sc), false, None, state);
                            });
                            row_rect = inner.response.rect;
                        });
                    egui::CentralPanel::default().show(ui, |_| {});
                },
            );
            output.textures_delta.clear();
            (got, panel_rect, row_rect)
        };

        // Two frames so TextEdit acquires focus.
        assert_eq!(run(Vec::new(), &mut ui_state).0, None);
        let (got, panel_rect, row_rect) = run(Vec::new(), &mut ui_state);
        assert_eq!(got, None);
        assert_eq!(ui_state.renaming_edit_id, Some(edit2));

        // Rightmost 24×24 button is Cancel, immediately to its left (gap 4) is Save.
        let row_y = row_rect.center().y;
        let cancel_center = egui::pos2(row_rect.max.x - 12.0, row_y);
        let save_center = egui::pos2(row_rect.max.x - 24.0 - 4.0 - 12.0, row_y);
        assert!(cancel_center.x < panel_rect.max.x);

        // Click Save button -> must commit "Warm Look" (no blur race).
        let click = |pos: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let release = |pos: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let got_down = run(click(save_center), &mut ui_state).0;
        let got_up = run(release(save_center), &mut ui_state).0;
        assert_eq!(
            got_down.or(got_up),
            Some(VirtualEditAction::Rename {
                id: edit2,
                name: "Warm Look".to_string(),
            })
        );
        assert_eq!(ui_state.renaming_edit_id, None);

        // Now start rename again, change text, and click Cancel -> must discard without emitting Rename.
        ui_state.begin_rename(edit2, "Should Be Discarded");
        assert_eq!(run(Vec::new(), &mut ui_state).0, None);
        assert_eq!(run(Vec::new(), &mut ui_state).0, None);
        let cancel_down = run(click(cancel_center), &mut ui_state).0;
        let cancel_up = run(release(cancel_center), &mut ui_state).0;
        assert_eq!(cancel_down, None);
        assert_eq!(cancel_up, None);
        assert_eq!(ui_state.renaming_edit_id, None);
    }
}
