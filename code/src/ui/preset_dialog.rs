//! Step 3 Modal Presets Gallery (floating window with live thumbnail previews
//! of the current photo + full-size live preview on the main viewport).
//!
//! Pure presentation (AGENTS.md): thumbnails are rendered off the UI thread by
//! the decode worker from a shared `<=220 px` post-Step-2 linear base, uploaded
//! once per preset into `thumbs`, and dropped immediately when the modal closes.

use std::collections::HashMap;
use std::path::PathBuf;

use eframe::egui;

use crate::core::presets::{PresetCategory, PresetDefinition};
use crate::core::sidecar::AppliedPreset;
use crate::ui::icons;

const MIN_CARD_WIDTH: f32 = 240.0;
const CARD_GAP: f32 = 10.0;
const CARD_THUMB_HEIGHT: f32 = 175.0;
const CARD_FOOTER_HEIGHT: f32 = 28.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PresetFilter {
    #[default]
    All,
    Color,
    BlackAndWhite,
    User,
}

impl PresetFilter {
    const ALL: [Self; 4] = [Self::All, Self::Color, Self::BlackAndWhite, Self::User];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Color => "Color",
            Self::BlackAndWhite => "B&W",
            Self::User => "User",
        }
    }

    fn matches(self, preset: &PresetDefinition) -> bool {
        match self {
            Self::All => true,
            Self::Color => preset.category == PresetCategory::Color,
            Self::BlackAndWhite => preset.category == PresetCategory::BlackAndWhite,
            Self::User => preset.category == PresetCategory::User,
        }
    }
}

pub struct PresetDialogState {
    pub open: bool,
    /// Snapshot captured when the modal opens so Cancel reverts cleanly.
    pub initial_preset: Option<AppliedPreset>,
    /// Active RAW path for which `thumbs` were generated.
    pub image_path: Option<PathBuf>,
    /// One-time uploaded gallery preview textures keyed by preset ID (`None` = Neutral).
    thumbs: HashMap<Option<String>, egui::TextureHandle>,
    pub filter: PresetFilter,
    pub search: String,
    pub new_preset_name: String,
    pub status_error: Option<String>,
    pub confirm_delete_id: Option<String>,
}

impl Default for PresetDialogState {
    fn default() -> Self {
        Self {
            open: false,
            initial_preset: None,
            image_path: None,
            thumbs: HashMap::new(),
            filter: PresetFilter::All,
            search: String::new(),
            new_preset_name: String::new(),
            status_error: None,
            confirm_delete_id: None,
        }
    }
}

impl PresetDialogState {
    pub fn open_with(&mut self, current_preset: Option<AppliedPreset>, image_path: Option<PathBuf>) {
        self.open = true;
        self.initial_preset = current_preset;
        self.image_path = image_path;
        self.thumbs.clear();
        self.status_error = None;
        self.confirm_delete_id = None;
    }

    /// Closes the modal and drops all preset thumbnail GPU textures immediately
    /// (AGENTS.md memory rules).
    pub fn close_and_clear(&mut self) {
        self.open = false;
        self.thumbs.clear();
        self.image_path = None;
        self.confirm_delete_id = None;
    }

    /// Uploads a rendered preset gallery thumbnail once into an egui texture.
    pub fn insert_thumb(
        &mut self,
        ctx: &egui::Context,
        preset_id: Option<String>,
        rgb8: &[u8],
        size: [usize; 2],
    ) {
        if !self.open || size[0] == 0 || size[1] == 0 || rgb8.len() != size[0] * size[1] * 3 {
            return;
        }
        let color_image = egui::ColorImage::from_rgb(size, rgb8);
        let tex_name = match preset_id.as_deref() {
            Some(id) => format!("lowlab-preset-thumb-{id}"),
            None => "lowlab-preset-thumb-none".to_string(),
        };
        let handle = ctx.load_texture(tex_name, color_image, egui::TextureOptions::LINEAR);
        self.thumbs.insert(preset_id, handle);
    }

    pub fn remove_thumb(&mut self, preset_id: &str) {
        self.thumbs.remove(&Some(preset_id.to_string()));
    }
}

#[derive(Default)]
pub struct PresetDialogResult {
    /// Preview selection changed (`Some(Some(preset))` or `Some(None)` to clear).
    pub preview_preset: Option<Option<AppliedPreset>>,
    /// User clicked Apply (commit previewed preset + save sidecar).
    pub applied: bool,
    /// User clicked Cancel / closed window (revert to `initial_preset`).
    pub cancelled: bool,
    /// User requested saving current composed Steps 3 & 5 look under this name.
    pub save_new_name: Option<String>,
    /// User confirmed deleting a user preset `(id, path)`.
    pub delete_preset: Option<(String, PathBuf)>,
}

struct GalleryEntry<'a> {
    id: Option<&'a str>,
    name: &'a str,
    badge: &'a str,
    is_user: bool,
    preset: Option<&'a PresetDefinition>,
}

pub fn show(
    ctx: &egui::Context,
    state: &mut PresetDialogState,
    presets: &[PresetDefinition],
    active_preset: Option<&AppliedPreset>,
) -> PresetDialogResult {
    let mut result = PresetDialogResult::default();
    if !state.open {
        return result;
    }

    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        state.close_and_clear();
        result.cancelled = true;
        return result;
    }

    let mut window_open = true;
    let viewport = ctx.viewport_rect();
    let dialog_rect = viewport.shrink2(viewport.size() * 0.10);
    egui::Window::new("Presets — Color & Effects (Steps 3 & 5)")
        .title_bar(false)
        .collapsible(false)
        .movable(false)
        .fixed_rect(dialog_rect)
        .show(ctx, |ui| {
            let content_size = ui.available_size();
            ui.set_min_size(content_size);
            ui.set_max_size(content_size);

            ui.horizontal(|ui| {
                ui.heading("Presets — Color & Effects (Steps 3 & 5)");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icons::close_button(ui).clicked() {
                        window_open = false;
                    }
                });
            });
            ui.separator();
            ui.add_space(4.0);

            ui.label(
                egui::RichText::new(
                    "Presets adjust Steps 3 & 5 only; sliders stay neutral for your corrections.",
                )
                .size(11.5)
                .weak(),
            );
            ui.add_space(6.0);

            // Category filter chips + search box on one compact row.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for filter in PresetFilter::ALL {
                    let selected = state.filter == filter;
                    let visuals = ui.visuals();
                    let fill = if selected {
                        visuals.selection.bg_fill
                    } else {
                        visuals.widgets.inactive.bg_fill
                    };
                    let btn = egui::Button::new(
                        egui::RichText::new(filter.label())
                            .size(11.5)
                            .color(if selected {
                                visuals.strong_text_color()
                            } else {
                                visuals.text_color()
                            }),
                    )
                    .fill(fill)
                    .corner_radius(egui::CornerRadius::same(10));
                    let resp = ui
                        .scope(|ui| {
                            ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
                            ui.add(btn)
                        })
                        .inner;
                    if resp.clicked() {
                        state.filter = filter;
                    }
                }
                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::singleline(&mut state.search)
                        .hint_text("Filter presets…")
                        .desired_width(ui.available_width().max(90.0)),
                );
            });

            ui.add_space(6.0);

            let query = state.search.trim().to_lowercase();
            let active_id = active_preset.map(|p| p.id.as_str());

            // Assemble visible gallery cards (Neutral "None" first when matching).
            let mut entries: Vec<GalleryEntry<'_>> = Vec::with_capacity(presets.len() + 1);
            let show_none = state.filter == PresetFilter::All
                && (query.is_empty()
                    || "none (no preset)".contains(&query)
                    || "neutral".contains(&query));
            if show_none {
                entries.push(GalleryEntry {
                    id: None,
                    name: "None (No Preset)",
                    badge: "Neutral",
                    is_user: false,
                    preset: None,
                });
            }
            for preset in presets {
                if !state.filter.matches(preset) {
                    continue;
                }
                if !query.is_empty() && !preset.name.to_lowercase().contains(&query) {
                    continue;
                }
                entries.push(GalleryEntry {
                    id: Some(preset.id.as_str()),
                    name: preset.name.as_str(),
                    badge: preset.category.label(),
                    is_user: !preset.builtin,
                    preset: Some(preset),
                });
            }

            // Scrollable responsive preview gallery grid.
            let list_height = (ui.available_height() - 122.0).max(160.0);
            egui::ScrollArea::vertical()
                .max_height(list_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if entries.is_empty() {
                        ui.add_space(12.0);
                        ui.label(
                            egui::RichText::new("No matching presets.")
                                .size(12.5)
                                .weak(),
                        );
                        return;
                    }

                    let avail_w = (ui.available_width() - 6.0).max(MIN_CARD_WIDTH);
                    let cols = (((avail_w + CARD_GAP) / (MIN_CARD_WIDTH + CARD_GAP)).floor()
                        as usize)
                        .clamp(1, 5);
                    let card_w = ((avail_w - CARD_GAP * (cols.saturating_sub(1) as f32))
                        / cols as f32)
                        .floor()
                        .max(160.0);

                    for chunk in entries.chunks(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = CARD_GAP;
                            for entry in chunk {
                                let selected = active_id == entry.id;
                                let thumb_key = entry.id.map(str::to_string);
                                let texture = state.thumbs.get(&thumb_key);
                                let card_action = show_preset_card(
                                    ui,
                                    card_w,
                                    entry,
                                    selected,
                                    texture,
                                    &mut state.confirm_delete_id,
                                );
                                if card_action.selected && !selected {
                                    let next = entry.preset.map(PresetDefinition::to_applied_preset);
                                    result.preview_preset = Some(next);
                                }
                                if let Some(del) = card_action.delete {
                                    result.delete_preset = Some(del);
                                }
                            }
                        });
                        ui.add_space(CARD_GAP);
                    }
                });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            // Save current composed look as user preset.
            ui.label(
                egui::RichText::new("Save current look as user preset")
                    .size(12.0)
                    .weak()
                    .strong(),
            );
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let edit_w = (ui.available_width() - 78.0).max(120.0);
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut state.new_preset_name)
                        .hint_text("Preset name…")
                        .desired_width(edit_w),
                );
                let submit_enter =
                    resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.spacing_mut().button_padding = egui::vec2(10.0, 4.0);
                let can_save = !state.new_preset_name.trim().is_empty();
                let save_clicked = ui
                    .add_enabled(
                        can_save,
                        egui::Button::new(egui::RichText::new("Save").size(12.0)),
                    )
                    .on_hover_text(
                        "Snapshots the effective Steps 3 & 5 look to your user presets folder",
                    )
                    .clicked();
                if can_save && (save_clicked || submit_enter) {
                    result.save_new_name = Some(state.new_preset_name.trim().to_string());
                    state.new_preset_name.clear();
                    state.status_error = None;
                }
            });

            if let Some(error) = state.status_error.as_deref() {
                ui.colored_label(egui::Color32::LIGHT_RED, error);
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            // Apply / Cancel footer.
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().button_padding = egui::vec2(14.0, 5.0);
                    let visuals = ui.visuals();
                    let apply_btn = egui::Button::new(
                        egui::RichText::new("Apply")
                            .size(12.5)
                            .color(visuals.strong_text_color()),
                    )
                    .fill(visuals.selection.bg_fill);
                    if ui.add(apply_btn).clicked() {
                        state.close_and_clear();
                        result.applied = true;
                    }
                    if ui.button(egui::RichText::new("Cancel").size(12.5)).clicked() {
                        state.close_and_clear();
                        result.cancelled = true;
                    }
                });
            });
        });

    if !window_open && !result.applied && !result.cancelled {
        state.close_and_clear();
        result.cancelled = true;
    }

    result
}

#[derive(Default)]
struct CardAction {
    selected: bool,
    delete: Option<(String, PathBuf)>,
}

fn show_preset_card(
    ui: &mut egui::Ui,
    card_w: f32,
    entry: &GalleryEntry<'_>,
    selected: bool,
    texture: Option<&egui::TextureHandle>,
    confirm_delete_id: &mut Option<String>,
) -> CardAction {
    let mut action = CardAction::default();
    let card_h = CARD_THUMB_HEIGHT + CARD_FOOTER_HEIGHT;
    let card_size = egui::vec2(card_w, card_h);

    let (card_rect, card_resp) = ui.allocate_exact_size(card_size, egui::Sense::click());
    let hovered = card_resp.hovered();
    let visuals = ui.visuals().clone();

    let (fill, stroke) = if selected {
        (
            visuals.selection.bg_fill.gamma_multiply(0.75),
            egui::Stroke::new(1.5, visuals.selection.stroke.color),
        )
    } else if hovered {
        (
            visuals.widgets.hovered.bg_fill,
            egui::Stroke::new(1.0, visuals.widgets.hovered.bg_stroke.color),
        )
    } else {
        (
            egui::Color32::from_rgb(0x20, 0x22, 0x27),
            egui::Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color),
        )
    };

    let painter = ui.painter();
    painter.rect_filled(card_rect, 6.0, fill);

    // Top thumbnail slot.
    let thumb_slot = egui::Rect::from_min_max(
        card_rect.min + egui::vec2(5.0, 5.0),
        egui::pos2(card_rect.right() - 5.0, card_rect.top() + CARD_THUMB_HEIGHT),
    );
    painter.rect_filled(thumb_slot, 4.0, egui::Color32::from_rgb(0x14, 0x16, 0x1A));

    let chip_anchor_rect = if let Some(tex) = texture {
        let tex_size = tex.size_vec2();
        let aspect = (tex_size.x / tex_size.y.max(1.0)).max(0.1);
        let slot_aspect = thumb_slot.width() / thumb_slot.height().max(1.0);
        let fitted = if aspect > slot_aspect {
            let w = thumb_slot.width();
            egui::vec2(w, w / aspect)
        } else {
            let h = thumb_slot.height();
            egui::vec2(h * aspect, h)
        };
        let img_rect = egui::Rect::from_center_size(thumb_slot.center(), fitted);
        let full_uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        painter.image(tex.id(), img_rect, full_uv, egui::Color32::WHITE);
        img_rect
    } else {
        painter.text(
            thumb_slot.center(),
            egui::Align2::CENTER_CENTER,
            "…",
            egui::FontId::proportional(14.0),
            visuals.weak_text_color(),
        );
        thumb_slot
    };

    // Category pill chip anchored in the upper-right corner of the image.
    let chip_text_color = if entry.is_user {
        egui::Color32::from_rgb(0x7C, 0xC2, 0xFF)
    } else {
        egui::Color32::from_gray(238)
    };
    let chip_border_color = if entry.is_user {
        egui::Color32::from_rgba_unmultiplied(0x7C, 0xC2, 0xFF, 110)
    } else {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 55)
    };
    let chip_galley = painter.layout_no_wrap(
        entry.badge.to_string(),
        egui::FontId::proportional(10.5),
        chip_text_color,
    );
    let chip_pad = egui::vec2(7.0, 2.5);
    let chip_size = chip_galley.size() + chip_pad * 2.0;
    let chip_rect = egui::Rect::from_min_size(
        egui::pos2(
            (chip_anchor_rect.right() - chip_size.x - 6.0).max(chip_anchor_rect.left() + 4.0),
            chip_anchor_rect.top() + 6.0,
        ),
        chip_size,
    );
    painter.rect_filled(
        chip_rect,
        chip_size.y * 0.5,
        egui::Color32::from_rgba_unmultiplied(18, 20, 24, 205),
    );
    painter.rect_stroke(
        chip_rect,
        chip_size.y * 0.5,
        egui::Stroke::new(1.0, chip_border_color),
        egui::StrokeKind::Inside,
    );
    painter.galley(chip_rect.min + chip_pad, chip_galley, chip_text_color);

    // Compact single-line footer: preset name + optional delete control for user presets.
    let footer_rect = egui::Rect::from_min_max(
        egui::pos2(card_rect.left() + 8.0, card_rect.top() + CARD_THUMB_HEIGHT + 2.0),
        card_rect.max - egui::vec2(8.0, 4.0),
    );
    let mut delete_clicked = false;
    let mut title_right = footer_rect.right();
    if entry.is_user {
        if let Some(preset) = entry.preset {
            if let Some(path) = preset.path.as_ref() {
                let confirming = confirm_delete_id.as_deref() == Some(preset.id.as_str());
                let btn_w = if confirming { 52.0 } else { 20.0 };
                let btn_rect = egui::Rect::from_min_max(
                    egui::pos2(footer_rect.right() - btn_w, footer_rect.top()),
                    footer_rect.max,
                );
                title_right = (btn_rect.left() - 4.0).max(footer_rect.left());
                let btn_resp = ui
                    .interact(
                        btn_rect,
                        ui.id().with(("preset-del", preset.id.as_str())),
                        egui::Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(if confirming {
                        "Click again to confirm deleting this user preset"
                    } else {
                        "Delete user preset"
                    });
                let del_color = if confirming || btn_resp.hovered() {
                    egui::Color32::LIGHT_RED
                } else {
                    visuals.weak_text_color()
                };
                painter.text(
                    btn_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    if confirming { "Delete?" } else { "×" },
                    egui::FontId::proportional(if confirming { 11.0 } else { 13.5 }),
                    del_color,
                );
                if btn_resp.clicked() {
                    delete_clicked = true;
                    if confirming {
                        action.delete = Some((preset.id.clone(), path.clone()));
                        *confirm_delete_id = None;
                    } else {
                        *confirm_delete_id = Some(preset.id.clone());
                    }
                }
            }
        }
    }

    let title_clip = egui::Rect::from_min_max(
        footer_rect.min,
        egui::pos2(title_right, footer_rect.bottom()),
    );
    let title_color = if selected {
        visuals.strong_text_color()
    } else {
        visuals.text_color()
    };
    let clipped = painter.with_clip_rect(title_clip);
    clipped.text(
        egui::pos2(title_clip.left(), title_clip.center().y),
        egui::Align2::LEFT_CENTER,
        entry.name,
        egui::FontId::proportional(12.5),
        title_color,
    );

    painter.rect_stroke(card_rect, 6.0, stroke, egui::StrokeKind::Inside);

    if card_resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(entry.name)
        .clicked()
        && !delete_clicked
    {
        action.selected = true;
    }

    action
}
