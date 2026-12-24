//! Right-sidebar Multi-Selection Inspector shown in Library when more than one
//! image is highlighted in the active `Selection`.
//!
//! Pure presentation (AGENTS.md): emits `MultiSelectionAction` commands for
//! `LowLabApp` to dispatch onto background workers.

use eframe::egui;

use crate::core::collections::CollectionRecord;
use crate::core::library_query::TagChoice;
use crate::core::sidecar::CullFlag;
use crate::core::stack_worker::StackMode;
use crate::ui::tag_editor::{self, TagEditorAction, TagEditorState};

const STAR_ACTIVE_COLOR: egui::Color32 = egui::Color32::from_rgb(0xE0, 0xB4, 0x00);

/// Aggregated read-only summary of the active Library multi-selection.
pub struct MultiSelectionSummary<'a> {
    pub count: usize,
    pub raw_count: usize,
    pub total_bytes: Option<u64>,
    /// `Some(r)` when all selected images share the same effective rating `r`
    /// (`0..=5`); `None` when ratings are mixed.
    pub shared_rating: Option<u8>,
    /// `Some(f)` when all selected images share the same `CullFlag`; `None`
    /// when flags are mixed.
    pub shared_cull: Option<CullFlag>,
    pub has_clipboard: bool,
    pub any_in_group: bool,
    pub tag_counts: &'a [(String, usize)],
    pub all_tags: &'a [TagChoice],
    pub collections: &'a [CollectionRecord],
    pub active_collection: Option<(i64, &'a str)>,
}

/// Batch command emitted from the Multi-Selection Inspector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MultiSelectionAction {
    SetRating(u8),
    SetCullFlag(CullFlag),
    AddTag(String),
    RemoveTag(String),
    PasteAdjustments { open_picker: bool },
    OpenBatchPresetPicker,
    RequestResetEdits,
    BatchVirtualEdit { duplicate: bool },
    OpenStackDialog(StackMode),
    GroupSelected,
    UngroupSelected,
    AddToCollection(i64),
    NewCollectionFromSelection,
    RemoveFromCollection(i64),
    RequestTrash,
}

pub fn show(
    ui: &mut egui::Ui,
    summary: &MultiSelectionSummary<'_>,
    tag_editor_state: &mut TagEditorState,
) -> Option<MultiSelectionAction> {
    let mut action = None;

    ui.label(
        egui::RichText::new(format!("{} images selected", summary.count))
            .size(16.0)
            .strong(),
    );
    let mut sub = Vec::new();
    if let Some(bytes) = summary.total_bytes {
        sub.push(format_bytes(bytes));
    }
    if summary.raw_count > 0 && summary.raw_count < summary.count {
        sub.push(format!(
            "{} RAW · {} other",
            summary.raw_count,
            summary.count - summary.raw_count
        ));
    }
    if !sub.is_empty() {
        ui.label(egui::RichText::new(sub.join(" · ")).weak().small());
    }

    ui.add_space(6.0);
    ui.separator();

    // Batch Star Rating
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Rating").size(14.0).strong());
        if summary.shared_rating.is_none() {
            ui.label(egui::RichText::new("(mixed)").weak().small());
        }
    });
    ui.horizontal(|ui| {
        let current = summary.shared_rating.unwrap_or(0);
        for star in 1u8..=5 {
            let filled = summary.shared_rating.is_some() && star <= current;
            let glyph = if filled { "★" } else { "☆" };
            let color = if filled {
                STAR_ACTIVE_COLOR
            } else {
                ui.visuals().weak_text_color()
            };
            let btn = egui::Button::new(egui::RichText::new(glyph).size(18.0).color(color))
                .frame(false);
            if ui
                .add(btn)
                .on_hover_text(format!("Set {star}★ on {} images", summary.count))
                .clicked()
            {
                let next = if summary.shared_rating == Some(star) {
                    0
                } else {
                    star
                };
                action = Some(MultiSelectionAction::SetRating(next));
            }
        }
        if ui
            .small_button("Clear")
            .on_hover_text("Clear rating on all selected images")
            .clicked()
        {
            action = Some(MultiSelectionAction::SetRating(0));
        }
    });

    ui.add_space(6.0);
    ui.separator();

    // Batch Cull Flag
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Cull Flag").size(14.0).strong());
        if summary.shared_cull.is_none() {
            ui.label(egui::RichText::new("(mixed)").weak().small());
        }
    });
    ui.horizontal_wrapped(|ui| {
        for (flag, label, dot_color) in [
            (CullFlag::Green, "Green", Some(egui::Color32::from_rgb(70, 170, 80))),
            (CullFlag::Yellow, "Yellow", Some(egui::Color32::from_rgb(220, 180, 40))),
            (CullFlag::Red, "Red", Some(egui::Color32::from_rgb(220, 60, 60))),
            (CullFlag::None, "Clear", None),
        ] {
            let selected = summary.shared_cull == Some(flag);
            if cull_flag_pill(ui, label, dot_color, selected) {
                action = Some(MultiSelectionAction::SetCullFlag(flag));
            }
        }
    });

    if let Some(tag_action) = tag_editor::show_multi(
        ui,
        tag_editor_state,
        summary.count,
        summary.tag_counts,
        summary.all_tags,
    ) {
        action = Some(match tag_action {
            TagEditorAction::AddTag(tag) => MultiSelectionAction::AddTag(tag),
            TagEditorAction::RemoveTag(tag) => MultiSelectionAction::RemoveTag(tag),
        });
    }

    ui.add_space(6.0);
    ui.separator();

    // Batch Develop Adjustments
    ui.label(egui::RichText::new("Adjustments").size(14.0).strong());
    let has_raw = summary.raw_count > 0;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                summary.has_clipboard && has_raw,
                egui::Button::new("Paste"),
            )
            .on_hover_text("Paste copied adjustments using last step selection (Ctrl+V)")
            .clicked()
        {
            action = Some(MultiSelectionAction::PasteAdjustments { open_picker: false });
        }
        if ui
            .add_enabled(
                summary.has_clipboard && has_raw,
                egui::Button::new("Choose Adjustments"),
            )
            .on_hover_text("Choose Develop steps to paste (Ctrl+Shift+V)")
            .clicked()
        {
            action = Some(MultiSelectionAction::PasteAdjustments { open_picker: true });
        }
    });
    ui.horizontal(|ui| {
        if ui
            .add_enabled(has_raw, egui::Button::new("Apply Preset"))
            .on_hover_text("Apply a Step 3/5 preset to selected RAW photos")
            .clicked()
        {
            action = Some(MultiSelectionAction::OpenBatchPresetPicker);
        }
        if ui
            .add_enabled(has_raw, egui::Button::new("Reset Edits"))
            .on_hover_text("Reset active Virtual Edit on selected photos")
            .clicked()
        {
            action = Some(MultiSelectionAction::RequestResetEdits);
        }
    });
    ui.horizontal(|ui| {
        if ui
            .add_enabled(has_raw, egui::Button::new("New Virtual Edit"))
            .on_hover_text("Create a new blank Virtual Edit on selected RAW photos and set it active")
            .clicked()
        {
            action = Some(MultiSelectionAction::BatchVirtualEdit { duplicate: false });
        }
        if ui
            .add_enabled(has_raw, egui::Button::new("Duplicate Edit"))
            .on_hover_text("Duplicate the active Virtual Edit on selected RAW photos and set it active")
            .clicked()
        {
            action = Some(MultiSelectionAction::BatchVirtualEdit { duplicate: true });
        }
    });

    ui.add_space(6.0);
    ui.separator();

    // Computational Image Stacking (HDR / Focus -> Linear DNG)
    ui.label(egui::RichText::new("Stack").size(14.0).strong());
    let can_stack = summary.raw_count >= 2;
    ui.horizontal(|ui| {
        if ui
            .add_enabled(can_stack, egui::Button::new("HDR Stack"))
            .on_hover_text("Merge selected RAW/DNG exposure brackets into a floating-point Linear DNG")
            .clicked()
        {
            action = Some(MultiSelectionAction::OpenStackDialog(StackMode::Hdr));
        }
        if ui
            .add_enabled(can_stack, egui::Button::new("Focus Stack"))
            .on_hover_text("Fuse selected RAW/DNG focus slices into a floating-point Linear DNG")
            .clicked()
        {
            action = Some(MultiSelectionAction::OpenStackDialog(StackMode::Focus));
        }
    });

    ui.add_space(6.0);
    ui.separator();

    // Batch Organization (Groups & Collections)
    ui.label(egui::RichText::new("Organize").size(14.0).strong());
    ui.horizontal(|ui| {
        if ui
            .button("Group")
            .on_hover_text("Group selected images (Ctrl+G)")
            .clicked()
        {
            action = Some(MultiSelectionAction::GroupSelected);
        }
        if ui
            .add_enabled(summary.any_in_group, egui::Button::new("Ungroup"))
            .on_hover_text("Dissolve selected group(s) (Ctrl+Shift+G)")
            .clicked()
        {
            action = Some(MultiSelectionAction::UngroupSelected);
        }
    });

    ui.menu_button("Add to Collection", |ui| {
        for col in summary.collections {
            if ui.button(&col.name).clicked() {
                action = Some(MultiSelectionAction::AddToCollection(col.id));
                ui.close();
            }
        }
        if !summary.collections.is_empty() {
            ui.separator();
        }
        if ui.button("New Collection from Selection").clicked() {
            action = Some(MultiSelectionAction::NewCollectionFromSelection);
            ui.close();
        }
    });

    if let Some((col_id, col_name)) = summary.active_collection {
        if ui
            .button(format!("Remove from \"{col_name}\""))
            .clicked()
        {
            action = Some(MultiSelectionAction::RemoveFromCollection(col_id));
        }
    }

    ui.add_space(8.0);
    ui.separator();
    let trash_btn = egui::Button::new(
        egui::RichText::new("Move to Trash").color(egui::Color32::LIGHT_RED),
    );
    if ui.add(trash_btn).clicked() {
        action = Some(MultiSelectionAction::RequestTrash);
    }

    action
}

fn cull_flag_pill(
    ui: &mut egui::Ui,
    label: &str,
    dot_color: Option<egui::Color32>,
    selected: bool,
) -> bool {
    let font_id = egui::TextStyle::Body.resolve(ui.style());
    let text_color = if selected {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().text_color()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font_id, text_color);
    let dot_space = if dot_color.is_some() { 13.0 } else { 0.0 };
    let size = egui::vec2(galley.size().x + dot_space + 14.0, 24.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);

    let visuals = ui.visuals();
    let (fill, stroke) = if selected {
        (
            visuals.selection.bg_fill.gamma_multiply(0.65),
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
        )
    } else if response.hovered() {
        (visuals.widgets.hovered.bg_fill, visuals.widgets.hovered.bg_stroke)
    } else {
        (visuals.widgets.inactive.weak_bg_fill, visuals.widgets.noninteractive.bg_stroke)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, fill);
    painter.rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Inside);

    let mut x = rect.left() + 7.0;
    if let Some(color) = dot_color {
        painter.circle_filled(egui::pos2(x + 4.0, rect.center().y), 4.0, color);
        x += 13.0;
    }
    painter.galley(
        egui::pos2(x, rect.center().y - galley.size().y * 0.5),
        galley,
        text_color,
    );
    response.clicked()
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}
