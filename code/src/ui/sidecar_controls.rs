//! Per-image rating controls (Library right sidebar & Develop compact bar)
//! and Develop `0`–`5` keyboard shortcuts.

use eframe::egui;

use crate::core::sidecar::ImageSidecar;

/// Height reserved for the compact rating strip between the Develop viewport
/// and the filmstrip.
pub const DEVELOP_RATING_BAR_HEIGHT: f32 = 26.0;

const STAR_ACTIVE_COLOR: egui::Color32 = egui::Color32::from_rgb(0xE0, 0xB4, 0x00);

/// Live Develop viewport zoom summary shown on the right side of the compact
/// rating bar.
#[derive(Clone, Copy, Debug)]
pub struct DevelopZoomState {
    pub zoom_percent: f32,
    pub is_fitted: bool,
    pub is_one_to_one: bool,
}

/// Zoom action emitted by the Develop compact rating bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevelopZoomAction {
    Fit,
    OneToOne,
}

#[derive(Default)]
pub struct SidecarUiResult {
    pub changed: bool,
    pub zoom_action: Option<DevelopZoomAction>,
}

/// Library right-sidebar rating section.
pub fn show(
    ui: &mut egui::Ui,
    sidecar: Option<&mut ImageSidecar>,
    loading: bool,
    error: Option<&str>,
    embedded_rating: Option<u8>,
) -> SidecarUiResult {
    ui.separator();
    ui.label(egui::RichText::new("Rating").size(15.0).strong());
    if loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Loading sidecar…");
        });
        return SidecarUiResult::default();
    }
    if let Some(error) = error {
        ui.colored_label(egui::Color32::LIGHT_RED, "Sidecar is read-only");
        ui.label(egui::RichText::new(error).weak().small());
        return SidecarUiResult::default();
    }
    let Some(sidecar) = sidecar else {
        ui.label(egui::RichText::new("Select an image to edit its rating.").weak());
        return SidecarUiResult::default();
    };

    let mut result = SidecarUiResult::default();
    ui.horizontal(|ui| {
        if show_star_row(ui, sidecar, embedded_rating, false) {
            result.changed = true;
        }
    });

    result
}

/// Compact rating & zoom bar rendered between the Develop viewport and the
/// filmstrip. Rating stars stay centered while zoom controls (`Fit`, `100%`,
/// live `%`) sit cleanly on the right.
#[allow(clippy::too_many_arguments)]
pub fn show_compact_bar(
    ui: &mut egui::Ui,
    sidecar: Option<&mut ImageSidecar>,
    loading: bool,
    error: Option<&str>,
    save_error: Option<&str>,
    embedded_rating: Option<u8>,
    zoom: Option<DevelopZoomState>,
) -> SidecarUiResult {
    let mut result = SidecarUiResult::default();
    let (bar_rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), DEVELOP_RATING_BAR_HEIGHT),
        egui::Sense::hover(),
    );

    // Reserve space on the right for zoom controls when narrow so stars never collide.
    let zoom_reserve = if zoom.is_some() { 150.0 } else { 0.0 };
    let rating_rect = if zoom.is_some() && bar_rect.width() < 380.0 {
        egui::Rect::from_min_max(
            bar_rect.min,
            egui::pos2(
                (bar_rect.right() - zoom_reserve).max(bar_rect.left()),
                bar_rect.bottom(),
            ),
        )
    } else {
        bar_rect
    };

    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rating_rect)
            .layout(egui::Layout::centered_and_justified(
                egui::Direction::LeftToRight,
            )),
        |ui| {
            ui.horizontal(|ui| {
                if loading {
                    ui.add(egui::Spinner::new().size(13.0));
                    ui.label(egui::RichText::new("Loading sidecar…").small().weak());
                    return;
                }
                if let Some(error) = error {
                    ui.colored_label(egui::Color32::LIGHT_RED, "Sidecar is read-only")
                        .on_hover_text(error);
                    return;
                }
                let Some(sidecar) = sidecar else {
                    return;
                };
                if show_star_row(ui, sidecar, embedded_rating, true) {
                    result.changed = true;
                }
                if let Some(save_error) = save_error {
                    ui.add_space(10.0);
                    ui.colored_label(egui::Color32::LIGHT_RED, "Save failed")
                        .on_hover_text(save_error);
                }
            });
        },
    );

    if let Some(zoom) = zoom {
        let zoom_rect = egui::Rect::from_min_max(
            egui::pos2(bar_rect.left(), bar_rect.top()),
            egui::pos2((bar_rect.right() - 4.0).max(bar_rect.left()), bar_rect.bottom()),
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(zoom_rect)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.add_sized(
                    egui::vec2(42.0, 20.0),
                    egui::Label::new(
                        egui::RichText::new(format!("{:.0}%", zoom.zoom_percent.round()))
                            .monospace()
                            .size(11.5)
                            .weak(),
                    ),
                );
                if compact_zoom_button(
                    ui,
                    "100%",
                    zoom.is_one_to_one,
                    "Zoom to 100% (1:1 preview pixels)",
                ) {
                    result.zoom_action = Some(DevelopZoomAction::OneToOne);
                }
                if compact_zoom_button(
                    ui,
                    "Fit",
                    zoom.is_fitted,
                    "Fit and recenter image in viewport (or double-click viewport)",
                ) {
                    result.zoom_action = Some(DevelopZoomAction::Fit);
                }
            },
        );
    }

    result
}

fn compact_zoom_button(ui: &mut egui::Ui, label: &str, active: bool, tooltip: &str) -> bool {
    let visuals = ui.visuals();
    let (fill, stroke, text_color) = if active {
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
    ui.spacing_mut().button_padding = egui::vec2(6.0, 1.5);
    let response = ui
        .add(
            egui::Button::new(egui::RichText::new(label).size(11.0).color(text_color))
                .fill(fill)
                .stroke(stroke)
                .corner_radius(3.0),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    ui.spacing_mut().button_padding = original_padding;
    response.clicked()
}

/// Returns `Some(0..=5)` when an unmodified digit key `0`–`5` is pressed while
/// no modal dialog or text/numeric input holds keyboard focus.
/// Never intercepts `Ctrl`/`Cmd`/`Alt` shortcuts (e.g. `Ctrl+0..5` stage rail).
pub fn rating_shortcut_from_ctx(ctx: &egui::Context, modal_open: bool) -> Option<u8> {
    if modal_open || ctx.egui_wants_keyboard_input() {
        return None;
    }
    ctx.input(rating_shortcut_from_input)
}

fn rating_shortcut_from_input(input: &egui::InputState) -> Option<u8> {
    if input.modifiers.command || input.modifiers.ctrl || input.modifiers.alt {
        return None;
    }
    for (key, rating) in [
        (egui::Key::Num0, 0u8),
        (egui::Key::Num1, 1),
        (egui::Key::Num2, 2),
        (egui::Key::Num3, 3),
        (egui::Key::Num4, 4),
        (egui::Key::Num5, 5),
    ] {
        if key_pressed_unmodified(input, key) {
            return Some(rating);
        }
    }
    None
}

fn key_pressed_unmodified(input: &egui::InputState, key: egui::Key) -> bool {
    input.events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Key {
                key: event_key,
                pressed: true,
                modifiers,
                ..
            } if *event_key == key && !modifiers.command && !modifiers.ctrl && !modifiers.alt
        )
    })
}

fn show_star_row(
    ui: &mut egui::Ui,
    sidecar: &mut ImageSidecar,
    embedded_rating: Option<u8>,
    include_shortcut_hint: bool,
) -> bool {
    let mut changed = false;
    let rating = sidecar
        .metadata
        .rating_override
        .unwrap_or_else(|| embedded_rating.unwrap_or(0));

    // Compact, frameless stars: the app-wide button padding would
    // otherwise spread them out and draw button frames.
    ui.spacing_mut().button_padding = egui::vec2(2.0, 0.0);
    ui.spacing_mut().item_spacing.x = 0.0;

    let label_tooltip = if include_shortcut_hint {
        "Double-click or press 0 to clear rating"
    } else {
        "Double-click to clear rating"
    };
    let label_response = ui
        .add(
            egui::Label::new(egui::RichText::new("Rating").size(13.5))
                .sense(egui::Sense::click()),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(label_tooltip);
    if label_response.double_clicked() {
        let _ = sidecar.set_rating_override(Some(0));
        changed = true;
    }
    ui.add_space(6.0);
    for star in 1..=5 {
        let set = star <= rating;
        let color = if set {
            STAR_ACTIVE_COLOR
        } else {
            ui.visuals().weak_text_color()
        };
        let text = if set { "★" } else { "☆" };
        let tooltip = star_tooltip(star, include_shortcut_hint);
        let response = ui
            .add(
                egui::Button::new(egui::RichText::new(text).size(18.0).color(color))
                    .frame(false),
            )
            .on_hover_text(tooltip);
        if apply_star_interaction(
            sidecar,
            star,
            response.clicked(),
            response.double_clicked(),
        ) {
            changed = true;
        }
    }
    changed
}

fn star_tooltip(star: u8, include_shortcut_hint: bool) -> String {
    let noun = if star == 1 { "star" } else { "stars" };
    if include_shortcut_hint {
        format!("Set {star} {noun} (key {star} · double-click or 0 to clear)")
    } else {
        format!("Set {star} {noun} (double-click to clear)")
    }
}

fn apply_star_interaction(
    sidecar: &mut ImageSidecar,
    star: u8,
    clicked: bool,
    double_clicked: bool,
) -> bool {
    if double_clicked {
        let _ = sidecar.set_rating_override(Some(0));
        return true;
    }
    if clicked {
        let _ = sidecar.set_rating_override(Some(star));
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn single_click_sets_star_and_double_click_clears_rating() {
        let mut sidecar = ImageSidecar::new();
        assert!(!apply_star_interaction(&mut sidecar, 4, false, false));
        assert_eq!(sidecar.metadata.rating_override, None);

        assert!(apply_star_interaction(&mut sidecar, 4, true, false));
        assert_eq!(sidecar.metadata.rating_override, Some(4));

        // On the second click of a double-click egui reports both clicked and double_clicked.
        assert!(apply_star_interaction(&mut sidecar, 4, true, true));
        assert_eq!(sidecar.metadata.rating_override, Some(0));
    }

    #[test]
    fn rating_shortcut_handles_unmodified_digits_and_ignores_modifiers_and_modals() {
        let ctx = egui::Context::default();
        let run_key = |key: egui::Key, modifiers: egui::Modifiers, modal_open: bool| -> Option<u8> {
            let input = egui::RawInput {
                events: vec![key_event(key, modifiers)],
                ..egui::RawInput::default()
            };
            let mut got = None;
            let mut output = ctx.run_ui(input, |ui| {
                got = rating_shortcut_from_ctx(ui.ctx(), modal_open);
            });
            output.textures_delta.clear();
            got
        };

        // Unmodified 0..=5 map to ratings 0..=5.
        for (key, expected) in [
            (egui::Key::Num0, 0),
            (egui::Key::Num1, 1),
            (egui::Key::Num2, 2),
            (egui::Key::Num3, 3),
            (egui::Key::Num4, 4),
            (egui::Key::Num5, 5),
        ] {
            assert_eq!(
                run_key(key, egui::Modifiers::NONE, false),
                Some(expected),
                "expected rating {expected} for {key:?}"
            );
        }

        // Ctrl/Cmd/Alt modifiers must never trigger ratings (preserves Ctrl+0..5 stage rail).
        for modifiers in [
            egui::Modifiers::COMMAND,
            egui::Modifiers::CTRL,
            egui::Modifiers::ALT,
        ] {
            assert_eq!(run_key(egui::Key::Num4, modifiers, false), None);
        }

        // Modal dialogs suppress rating shortcuts.
        assert_eq!(run_key(egui::Key::Num3, egui::Modifiers::NONE, true), None);

        // Digit 6 is outside 0..=5 and ignored.
        assert_eq!(run_key(egui::Key::Num6, egui::Modifiers::NONE, false), None);
    }

    #[test]
    fn compact_bar_emits_fit_and_100_zoom_actions() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 40.0));
        let mut sidecar = ImageSidecar::new();
        let zoom = DevelopZoomState {
            zoom_percent: 142.0,
            is_fitted: false,
            is_one_to_one: false,
        };

        let find_text = |shapes: &[egui::epaint::ClippedShape], needle: &str| -> Option<egui::Rect> {
            for clipped in shapes {
                if let egui::Shape::Text(text_shape) = &clipped.shape {
                    if text_shape.galley.text().trim() == needle {
                        return Some(text_shape.visual_bounding_rect());
                    }
                }
            }
            None
        };

        let run = |events: Vec<egui::Event>, sidecar: &mut ImageSidecar| -> (egui::FullOutput, SidecarUiResult) {
            let mut res = SidecarUiResult::default();
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        res = show_compact_bar(
                            ui,
                            Some(sidecar),
                            false,
                            None,
                            None,
                            None,
                            Some(zoom),
                        );
                    });
                },
            );
            out.textures_delta.clear();
            (out, res)
        };

        let (out1, _) = run(Vec::new(), &mut sidecar);
        assert!(find_text(&out1.shapes, "142%").is_some());
        let fit_pos = find_text(&out1.shapes, "Fit").expect("Fit button").center();
        let one_to_one_pos = find_text(&out1.shapes, "100%")
            .expect("100% button")
            .center();

        let mut got_fit = None;
        for pressed in [true, false] {
            let (_, res) = run(
                vec![
                    egui::Event::PointerMoved(fit_pos),
                    egui::Event::PointerButton {
                        pos: fit_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut sidecar,
            );
            if res.zoom_action.is_some() {
                got_fit = res.zoom_action;
            }
        }
        assert_eq!(got_fit, Some(DevelopZoomAction::Fit));

        let mut got_100 = None;
        for pressed in [true, false] {
            let (_, res) = run(
                vec![
                    egui::Event::PointerMoved(one_to_one_pos),
                    egui::Event::PointerButton {
                        pos: one_to_one_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut sidecar,
            );
            if res.zoom_action.is_some() {
                got_100 = res.zoom_action;
            }
        }
        assert_eq!(got_100, Some(DevelopZoomAction::OneToOne));
    }
}
