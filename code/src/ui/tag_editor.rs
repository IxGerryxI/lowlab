//! Reusable right-sidebar Keywords / Tags editor shared by Library's
//! single-selection and multi-selection inspectors.
//!
//! Pure presentation (AGENTS.md): emits `TagEditorAction` commands for
//! `LowLabApp` to dispatch onto `SidecarWorker` (which writes `.lowlab`
//! sidecars and mirrors tags into `index.sqlite3`).

use eframe::egui;

use crate::core::library_query::TagChoice;
use crate::core::sidecar;
use crate::ui::icons;

const MAX_AUTOCOMPLETE_SUGGESTIONS: usize = 6;

/// Persistent UI state for the right-sidebar inline tag input.
#[derive(Default)]
pub struct TagEditorState {
    input: String,
    focus_requested: bool,
    error: Option<String>,
}

impl TagEditorState {
    /// Requests keyboard focus on the tag input on the next rendered frame
    /// (used by the Library `"Tags…"` context-menu shortcut).
    pub fn request_focus(&mut self) {
        self.focus_requested = true;
    }

    pub fn clear_error(&mut self) {
        self.error = None;
    }
}

/// Command emitted when the user adds or removes a tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagEditorAction {
    AddTag(String),
    RemoveTag(String),
}

/// Renders the Tags section for a single selected image.
pub fn show_single(
    ui: &mut egui::Ui,
    state: &mut TagEditorState,
    tags: &[String],
    all_tags: &[TagChoice],
) -> Option<TagEditorAction> {
    let mut action = None;
    ui.add_space(6.0);
    ui.separator();
    ui.label(egui::RichText::new("Tags").small().strong());
    ui.add_space(3.0);

    if tags.is_empty() {
        ui.label(egui::RichText::new("No tags").weak().small());
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            for tag in tags {
                if removable_tag_chip(ui, tag, None, false) == ChipClick::Remove {
                    action = Some(TagEditorAction::RemoveTag(tag.clone()));
                }
            }
        });
    }

    ui.add_space(4.0);
    let existing_lower: Vec<String> = tags.iter().map(|t| t.to_lowercase()).collect();
    if let Some(input_action) = show_add_input(ui, state, &existing_lower, all_tags) {
        action = Some(input_action);
    }
    action
}

/// Renders the Tags section for a multi-selection (`selected_count >= 2`).
/// `tag_counts` holds `(display_tag, count_in_selection)` pairs.
pub fn show_multi(
    ui: &mut egui::Ui,
    state: &mut TagEditorState,
    selected_count: usize,
    tag_counts: &[(String, usize)],
    all_tags: &[TagChoice],
) -> Option<TagEditorAction> {
    let mut action = None;
    ui.add_space(6.0);
    ui.separator();
    ui.label(egui::RichText::new("Tags").size(14.0).strong());
    ui.add_space(3.0);

    if tag_counts.is_empty() {
        ui.label(egui::RichText::new("No tags on selected images").weak().small());
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
            for (tag, count) in tag_counts {
                let is_partial = *count < selected_count;
                let suffix = is_partial.then(|| format!(" ({count}/{selected_count})"));
                match removable_tag_chip(ui, tag, suffix.as_deref(), is_partial) {
                    ChipClick::None => {}
                    ChipClick::ApplyAll => {
                        action = Some(TagEditorAction::AddTag(tag.clone()));
                    }
                    ChipClick::Remove => {
                        action = Some(TagEditorAction::RemoveTag(tag.clone()));
                    }
                }
            }
        });
    }

    ui.add_space(4.0);
    let shared_lower: Vec<String> = tag_counts
        .iter()
        .filter(|(_, count)| *count == selected_count)
        .map(|(tag, _)| tag.to_lowercase())
        .collect();
    if let Some(input_action) = show_add_input(ui, state, &shared_lower, all_tags) {
        action = Some(input_action);
    }
    action
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChipClick {
    None,
    ApplyAll,
    Remove,
}

fn removable_tag_chip(
    ui: &mut egui::Ui,
    tag: &str,
    partial_suffix: Option<&str>,
    is_partial: bool,
) -> ChipClick {
    let mut click = ChipClick::None;
    let visuals = ui.visuals().clone();
    let fill = if is_partial {
        visuals.widgets.noninteractive.weak_bg_fill
    } else {
        visuals.widgets.inactive.bg_fill
    };
    let stroke = if is_partial {
        egui::Stroke::new(1.0, visuals.widgets.inactive.bg_stroke.color)
    } else {
        visuals.widgets.inactive.bg_stroke
    };
    egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                let text = match partial_suffix {
                    Some(suffix) => format!("{tag}{suffix}"),
                    None => tag.to_string(),
                };
                if is_partial {
                    let lbl = ui
                        .add(
                            egui::Button::new(egui::RichText::new(text).small().weak())
                                .frame(false),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format!("Apply \"{tag}\" to all selected images"));
                    if lbl.clicked() {
                        click = ChipClick::ApplyAll;
                    }
                } else {
                    ui.label(egui::RichText::new(text).small());
                }
                let rm = ui
                    .add(
                        egui::Button::new(egui::RichText::new("×").small().weak())
                            .frame(false),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Remove \"{tag}\""));
                if rm.clicked() {
                    click = ChipClick::Remove;
                }
            });
        });
    click
}

fn show_add_input(
    ui: &mut egui::Ui,
    state: &mut TagEditorState,
    already_present_lower: &[String],
    all_tags: &[TagChoice],
) -> Option<TagEditorAction> {
    const ADD_BTN_SIZE: f32 = 24.0;
    const GAP: f32 = 4.0;
    const INPUT_MARGIN_X: i8 = 8;
    const INPUT_MARGIN_Y: i8 = 5;
    // Reserve exact space for the fixed 24×24 `+` icon button, gap, both sides
    // of TextEdit inner horizontal margin, and a small safety buffer so the row
    // stays strictly within `available_width` and never widens the right sidebar.
    const RESERVED_WIDTH: f32 = ADD_BTN_SIZE + GAP + (INPUT_MARGIN_X as f32) * 2.0 + 4.0;

    let mut action = None;
    let mut commit = false;

    let row_width = ui.available_width();
    let input_width = (row_width - RESERVED_WIDTH).max(40.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        let resp = ui.add(
            egui::TextEdit::singleline(&mut state.input)
                .id_salt("lowlab-tag-editor-input")
                .hint_text("Add tag…")
                .desired_width(input_width)
                .margin(egui::Margin::symmetric(INPUT_MARGIN_X, INPUT_MARGIN_Y)),
        );
        if state.focus_requested {
            resp.request_focus();
            resp.scroll_to_me(Some(egui::Align::Center));
            state.focus_requested = false;
        }
        if resp.changed() {
            state.clear_error();
            // Typing a comma commits the tag before the comma.
            if state.input.contains(',') {
                let first = state.input.split(',').next().unwrap_or("").to_string();
                state.input = first;
                commit = true;
            }
        }
        let add_resp = icons::inline_add_button(ui, "Add tag (Enter)");
        let add_triggered = add_resp.clicked() || add_resp.is_pointer_button_down_on();
        if add_triggered {
            commit = true;
        } else if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            commit = true;
            resp.request_focus();
        }

        if commit {
            let trimmed = state.input.trim();
            if !trimmed.is_empty() {
                match sidecar::normalize_tag(trimmed) {
                    Ok(normalized) => {
                        state.input.clear();
                        state.error = None;
                        action = Some(TagEditorAction::AddTag(normalized));
                    }
                    Err(err) => {
                        state.error = Some(err.to_string());
                    }
                }
            }
        }
    });

    if let Some(err) = state.error.as_deref() {
        ui.colored_label(egui::Color32::LIGHT_RED, egui::RichText::new(err).small());
    }

    // Frequency-sorted autocomplete suggestions from the global Library Index.
    let needle = state.input.trim().to_lowercase();
    if !needle.is_empty() && !all_tags.is_empty() {
        let suggestions: Vec<&TagChoice> = all_tags
            .iter()
            .filter(|choice| {
                !already_present_lower.contains(&choice.tag_lower)
                    && choice.tag_lower.contains(&needle)
            })
            .take(MAX_AUTOCOMPLETE_SUGGESTIONS)
            .collect();
        if !suggestions.is_empty() {
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                for choice in suggestions {
                    let btn = ui
                        .small_button(format!("+ {} ({})", choice.tag, choice.count))
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if btn.clicked() {
                        state.input.clear();
                        state.error = None;
                        action = Some(TagEditorAction::AddTag(choice.tag.clone()));
                    }
                }
            });
        }
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_input_never_grows_right_sidebar_and_stays_within_width() {
        let all_tags = vec![
            TagChoice {
                tag: "Infrared".to_string(),
                tag_lower: "infrared".to_string(),
                count: 12,
            },
            TagChoice {
                tag: "720nm".to_string(),
                tag_lower: "720nm".to_string(),
                count: 8,
            },
        ];

        for (is_multi, width) in [(false, 310.0f32), (false, 240.0), (true, 310.0), (true, 240.0)]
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

            let mut state = TagEditorState {
                input: "inf".to_string(),
                ..Default::default()
            };
            let mut width_after_frame_2 = 0.0f32;
            let mut last_row_max_x = 0.0f32;
            let mut last_panel_inner_max_x = 0.0f32;

            for frame in 0..12 {
                let mut output = ctx.run_ui(input.clone(), |ui| {
                    egui::Panel::right("sidebar-right")
                        .default_size(width)
                        .min_size(240.0)
                        .resizable(true)
                        .show(ui, |ui| {
                            ui.allocate_space(egui::vec2(ui.available_width(), 1.0));
                            last_panel_inner_max_x = ui.max_rect().max.x;
                            let resp = ui
                                .scope(|ui| {
                                    if is_multi {
                                        let _ = show_multi(
                                            ui,
                                            &mut state,
                                            3,
                                            &[("720nm".to_string(), 2)],
                                            &all_tags,
                                        );
                                    } else {
                                        let _ = show_single(
                                            ui,
                                            &mut state,
                                            &["720nm".to_string()],
                                            &all_tags,
                                        );
                                    }
                                })
                                .response;
                            last_row_max_x = resp.rect.max.x;
                        });
                    egui::CentralPanel::default().show(ui, |_| {});
                });
                output.textures_delta.clear();

                if frame == 1 {
                    width_after_frame_2 = egui::containers::panel::PanelState::load(
                        &ctx,
                        egui::Id::new("sidebar-right"),
                    )
                    .expect("sidebar panel state")
                    .outer_rect
                    .width();
                }
            }

            let final_width =
                egui::containers::panel::PanelState::load(&ctx, egui::Id::new("sidebar-right"))
                    .expect("final sidebar panel state")
                    .outer_rect
                    .width();
            assert!(
                final_width <= width_after_frame_2 + 1.0,
                "is_multi={is_multi}, width={width}: sidebar grew from {width_after_frame_2} to {final_width}"
            );
            assert!(
                last_row_max_x <= last_panel_inner_max_x + 1.0,
                "is_multi={is_multi}, width={width}: tag row overflowed ({last_row_max_x} > {last_panel_inner_max_x})"
            );
        }
    }
}
