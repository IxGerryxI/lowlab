//! Modal dialogs for Library batch workflows: Paste Adjustments step picker,
//! Batch Apply Preset picker, Reset Edits confirmation, Trash confirmation
//! (with collapsed-group cover vs. whole-group choice), and New Collection from
//! Selection.
//!
//! Pure presentation (AGENTS.md): emits `LibraryDialogAction` for `LowLabApp`
//! to dispatch onto background workers.

use std::collections::HashSet;
use std::path::PathBuf;

use eframe::egui;
use uuid::Uuid;

use crate::core::collections::{self, CollectionRecord};
use crate::core::presets::{PresetCategory, PresetDefinition};
use crate::core::sidecar::{AdjustmentPasteMask, AppliedPreset};

/// Collapsed Image Group entry included in a Trash confirmation prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollapsedTrashGroup {
    pub group_id: Uuid,
    pub cover: PathBuf,
    pub members: Vec<PathBuf>,
}

/// Active Library modal dialog owned by `LowLabApp`.
#[derive(Clone, Debug, Default)]
pub enum LibraryDialogState {
    #[default]
    None,
    PasteAdjustments {
        targets: Vec<PathBuf>,
    },
    BatchPreset {
        targets: Vec<PathBuf>,
        search: String,
    },
    ConfirmResetEdits {
        targets: Vec<PathBuf>,
    },
    ConfirmTrash {
        selected_paths: Vec<PathBuf>,
        collapsed_groups: Vec<CollapsedTrashGroup>,
    },
    NewCollectionFromSelection {
        paths: Vec<PathBuf>,
        name_input: String,
        error: Option<String>,
        focus_input: bool,
    },
    BatchVirtualEdit {
        targets: Vec<PathBuf>,
        duplicate: bool,
        name_input: String,
        error: Option<String>,
        focus_input: bool,
    },
}

impl LibraryDialogState {
    pub fn is_open(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Command emitted when the user confirms a Library modal dialog.
#[derive(Clone, Debug)]
pub enum LibraryDialogAction {
    Paste {
        targets: Vec<PathBuf>,
        mask: AdjustmentPasteMask,
    },
    ApplyPreset {
        targets: Vec<PathBuf>,
        preset: Option<Box<AppliedPreset>>,
        label: String,
    },
    ResetEdits(Vec<PathBuf>),
    Trash(Vec<PathBuf>),
    CreateCollectionWithPaths {
        name: String,
        paths: Vec<PathBuf>,
    },
    BatchVirtualEdit {
        targets: Vec<PathBuf>,
        duplicate: bool,
        preferred_name: Option<String>,
    },
}

/// Renders the currently open Library dialog, if any.
pub fn show(
    ctx: &egui::Context,
    state: &mut LibraryDialogState,
    paste_mask: &mut AdjustmentPasteMask,
    presets: &[PresetDefinition],
    collections: &[CollectionRecord],
) -> Option<LibraryDialogAction> {
    match state {
        LibraryDialogState::None => None,
        LibraryDialogState::PasteAdjustments { .. } => {
            show_paste_dialog(ctx, state, paste_mask)
        }
        LibraryDialogState::BatchPreset { .. } => show_batch_preset_dialog(ctx, state, presets),
        LibraryDialogState::ConfirmResetEdits { .. } => show_reset_confirm_dialog(ctx, state),
        LibraryDialogState::ConfirmTrash { .. } => show_trash_confirm_dialog(ctx, state),
        LibraryDialogState::NewCollectionFromSelection { .. } => {
            show_new_collection_dialog(ctx, state, collections)
        }
        LibraryDialogState::BatchVirtualEdit { .. } => {
            show_batch_virtual_edit_dialog(ctx, state)
        }
    }
}

fn paste_dialog_subtitle(targets: &[PathBuf]) -> String {
    if let [single] = targets {
        let name = single
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| single.display().to_string());
        format!("Choose which Develop steps to paste onto {name}.")
    } else {
        format!(
            "Choose which Develop steps to paste onto {} selected photos.",
            targets.len()
        )
    }
}

fn show_paste_dialog(
    ctx: &egui::Context,
    state: &mut LibraryDialogState,
    mask: &mut AdjustmentPasteMask,
) -> Option<LibraryDialogAction> {
    let subtitle = match state {
        LibraryDialogState::PasteAdjustments { targets } => paste_dialog_subtitle(targets),
        _ => return None,
    };
    let mut confirmed = false;
    let modal = egui::Modal::new(egui::Id::new("lowlab-library-paste-dialog")).show(ctx, |ui| {
        ui.set_min_width(380.0);
        ui.heading("Paste Adjustments");
        ui.label(egui::RichText::new(subtitle).weak().small());
        ui.add_space(8.0);

        ui.label(egui::RichText::new("Step 1 · Technical Corrections").strong());
        ui.indent("paste-step-1", |ui| {
            ui.checkbox(&mut mask.negative, "Film Negative Inversion");
            ui.checkbox(&mut mask.lens, "Lens Corrections");
            ui.checkbox(&mut mask.crop, "Crop & Straighten");
            ui.checkbox(&mut mask.spots, "Dust / Blemish Spots");
        });
        ui.add_space(4.0);
        ui.label(egui::RichText::new("Step 2 · Exposure & White Balance").strong());
        ui.indent("paste-step-2", |ui| {
            ui.checkbox(
                &mut mask.wb_and_profile,
                "White Balance, Color Profile & Monochrome",
            );
            ui.checkbox(&mut mask.exposure_and_tone, "Exposure, Tone & Presence");
        });
        ui.add_space(4.0);
        ui.checkbox(&mut mask.color_and_preset, "Step 3 · Color Grading & Preset");
        ui.checkbox(&mut mask.masks, "Step 4 · Local Masks");
        ui.checkbox(&mut mask.effects, "Step 5 · Output Effects");

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.small_button("Defaults").clicked() {
                *mask = AdjustmentPasteMask::default();
            }
            if ui.small_button("Select all").clicked() {
                *mask = AdjustmentPasteMask::all();
            }
        });

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let can_paste = mask.any_selected();
            if ui
                .add_enabled(can_paste, egui::Button::new("Paste"))
                .clicked()
            {
                confirmed = true;
                ui.close();
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });
    });

    if confirmed {
        if let LibraryDialogState::PasteAdjustments { targets } =
            std::mem::replace(state, LibraryDialogState::None)
        {
            return Some(LibraryDialogAction::Paste {
                targets,
                mask: *mask,
            });
        }
    } else if modal.should_close() {
        *state = LibraryDialogState::None;
    }
    None
}

fn show_batch_preset_dialog(
    ctx: &egui::Context,
    state: &mut LibraryDialogState,
    presets: &[PresetDefinition],
) -> Option<LibraryDialogAction> {
    let (target_count, search_text) = match state {
        LibraryDialogState::BatchPreset { targets, search } => (targets.len(), search),
        _ => return None,
    };

    let mut chosen: Option<(Option<AppliedPreset>, String)> = None;
    let modal = egui::Modal::new(egui::Id::new("lowlab-library-batch-preset")).show(ctx, |ui| {
        ui.set_min_width(360.0);
        ui.heading("Apply Preset");
        ui.label(
            egui::RichText::new(format!(
                "Replaces Steps 3 & 5 preset on {} selected {}. Steps 1, 2, 4 and user sliders are preserved.",
                target_count,
                if target_count == 1 { "photo" } else { "photos" }
            ))
            .weak()
            .small(),
        );
        ui.add_space(6.0);
        ui.add(
            egui::TextEdit::singleline(search_text)
                .hint_text("Filter presets…")
                .desired_width(ui.available_width()),
        );
        ui.add_space(6.0);

        let needle = search_text.trim().to_ascii_lowercase();
        egui::ScrollArea::vertical()
            .max_height(280.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if ui
                    .selectable_label(false, "None (Clear preset)")
                    .clicked()
                {
                    chosen = Some((None, "None".to_string()));
                    ui.close();
                }
                ui.separator();
                for category in [
                    PresetCategory::Color,
                    PresetCategory::BlackAndWhite,
                    PresetCategory::User,
                ] {
                    let matching: Vec<&PresetDefinition> = presets
                        .iter()
                        .filter(|p| {
                            p.category == category
                                && (needle.is_empty()
                                    || p.name.to_ascii_lowercase().contains(&needle))
                        })
                        .collect();
                    if matching.is_empty() {
                        continue;
                    }
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(category.label()).weak().small().strong());
                    for preset in matching {
                        if ui.selectable_label(false, &preset.name).clicked() {
                            chosen = Some((
                                Some(preset.to_applied_preset()),
                                preset.name.clone(),
                            ));
                            ui.close();
                        }
                    }
                }
            });

        ui.add_space(8.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });
    });

    if let Some((preset, label)) = chosen {
        if let LibraryDialogState::BatchPreset { targets, .. } =
            std::mem::replace(state, LibraryDialogState::None)
        {
            return Some(LibraryDialogAction::ApplyPreset {
                targets,
                preset: preset.map(Box::new),
                label,
            });
        }
    } else if modal.should_close() {
        *state = LibraryDialogState::None;
    }
    None
}

fn show_reset_confirm_dialog(
    ctx: &egui::Context,
    state: &mut LibraryDialogState,
) -> Option<LibraryDialogAction> {
    let count = match state {
        LibraryDialogState::ConfirmResetEdits { targets } => targets.len(),
        _ => return None,
    };
    let mut confirmed = false;
    let modal = egui::Modal::new(egui::Id::new("lowlab-library-confirm-reset")).show(ctx, |ui| {
        ui.set_min_width(340.0);
        ui.heading("Reset Develop Edits");
        ui.add_space(4.0);
        ui.label(format!(
            "Reset all Develop adjustments on {count} selected photos?"
        ));
        ui.label(
            egui::RichText::new("Ratings, Cull Flags, GPS overrides, and Image Groups are kept.")
                .weak()
                .small(),
        );
        ui.add_space(10.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Reset edits").clicked() {
                confirmed = true;
                ui.close();
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });
    });

    if confirmed {
        if let LibraryDialogState::ConfirmResetEdits { targets } =
            std::mem::replace(state, LibraryDialogState::None)
        {
            return Some(LibraryDialogAction::ResetEdits(targets));
        }
    } else if modal.should_close() {
        *state = LibraryDialogState::None;
    }
    None
}

fn show_trash_confirm_dialog(
    ctx: &egui::Context,
    state: &mut LibraryDialogState,
) -> Option<LibraryDialogAction> {
    let (cover_only_count, entire_group_count, has_collapsed) = match state {
        LibraryDialogState::ConfirmTrash {
            selected_paths,
            collapsed_groups,
        } => {
            let mut all_paths: HashSet<&PathBuf> = selected_paths.iter().collect();
            for group in collapsed_groups.iter() {
                for member in &group.members {
                    all_paths.insert(member);
                }
            }
            (
                selected_paths.len(),
                all_paths.len(),
                !collapsed_groups.is_empty(),
            )
        }
        _ => return None,
    };

    #[derive(Clone, Copy)]
    enum Choice {
        None,
        CoversOnly,
        EntireGroups,
    }
    let mut choice = Choice::None;

    let modal = egui::Modal::new(egui::Id::new("lowlab-library-confirm-trash")).show(ctx, |ui| {
        ui.set_min_width(380.0);
        ui.heading("Move to Trash");
        ui.add_space(4.0);
        if has_collapsed {
            ui.label(format!(
                "Selection includes collapsed Image Group(s). Move {cover_only_count} visible {} or all {entire_group_count} photos (including hidden group members) to the OS Trash?",
                if cover_only_count == 1 { "cover" } else { "items" }
            ));
        } else {
            ui.label(format!(
                "Move {cover_only_count} {} (and paired .lowlab sidecars) to the OS Trash?",
                if cover_only_count == 1 { "photo" } else { "photos" }
            ));
        }
        ui.add_space(10.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if has_collapsed {
                let danger = egui::Button::new(
                    egui::RichText::new(format!("Trash entire group(s) ({entire_group_count})"))
                        .color(egui::Color32::LIGHT_RED),
                );
                if ui.add(danger).clicked() {
                    choice = Choice::EntireGroups;
                    ui.close();
                }
                if ui
                    .button(format!("Trash cover(s) only ({cover_only_count})"))
                    .clicked()
                {
                    choice = Choice::CoversOnly;
                    ui.close();
                }
            } else {
                let danger = egui::Button::new(
                    egui::RichText::new(format!("Move {cover_only_count} to Trash"))
                        .color(egui::Color32::LIGHT_RED),
                );
                if ui.add(danger).clicked() {
                    choice = Choice::CoversOnly;
                    ui.close();
                }
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });
    });

    match choice {
        Choice::CoversOnly => {
            if let LibraryDialogState::ConfirmTrash { selected_paths, .. } =
                std::mem::replace(state, LibraryDialogState::None)
            {
                return Some(LibraryDialogAction::Trash(selected_paths));
            }
        }
        Choice::EntireGroups => {
            if let LibraryDialogState::ConfirmTrash {
                selected_paths,
                collapsed_groups,
            } = std::mem::replace(state, LibraryDialogState::None)
            {
                let mut seen = HashSet::new();
                let mut expanded = Vec::new();
                for path in selected_paths {
                    if seen.insert(path.clone()) {
                        expanded.push(path);
                    }
                }
                for group in collapsed_groups {
                    for member in group.members {
                        if seen.insert(member.clone()) {
                            expanded.push(member);
                        }
                    }
                }
                return Some(LibraryDialogAction::Trash(expanded));
            }
        }
        Choice::None => {
            if modal.should_close() {
                *state = LibraryDialogState::None;
            }
        }
    }
    None
}

fn show_new_collection_dialog(
    ctx: &egui::Context,
    state: &mut LibraryDialogState,
    collections: &[CollectionRecord],
) -> Option<LibraryDialogAction> {
    let mut created_name: Option<String> = None;
    let modal = egui::Modal::new(egui::Id::new("lowlab-library-new-collection")).show(ctx, |ui| {
        let LibraryDialogState::NewCollectionFromSelection {
            paths,
            name_input,
            error,
            focus_input,
        } = state
        else {
            return;
        };
        ui.set_min_width(340.0);
        ui.heading("New Collection");
        ui.label(
            egui::RichText::new(format!(
                "Create a Collection containing {} selected {}.",
                paths.len(),
                if paths.len() == 1 { "photo" } else { "photos" }
            ))
            .weak()
            .small(),
        );
        ui.add_space(6.0);

        let mut commit = false;
        let response = ui.add(
            egui::TextEdit::singleline(name_input)
                .hint_text("Collection name")
                .desired_width(ui.available_width()),
        );
        if *focus_input {
            response.request_focus();
            *focus_input = false;
        }
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            commit = true;
        }
        if let Some(err) = error.as_deref() {
            ui.colored_label(egui::Color32::LIGHT_RED, err);
        }
        ui.add_space(8.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Create").clicked() {
                commit = true;
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });

        if commit {
            match collections::validate_collection_name(name_input, collections, None) {
                Ok(valid) => {
                    created_name = Some(valid);
                    ui.close();
                }
                Err(msg) => {
                    *error = Some(msg);
                }
            }
        }
    });

    if let Some(name) = created_name {
        if let LibraryDialogState::NewCollectionFromSelection { paths, .. } =
            std::mem::replace(state, LibraryDialogState::None)
        {
            return Some(LibraryDialogAction::CreateCollectionWithPaths { name, paths });
        }
    } else if modal.should_close() {
        *state = LibraryDialogState::None;
    }
    None
}

fn show_batch_virtual_edit_dialog(
    ctx: &egui::Context,
    state: &mut LibraryDialogState,
) -> Option<LibraryDialogAction> {
    let mut confirmed_name: Option<Option<String>> = None;
    let modal = egui::Modal::new(egui::Id::new("lowlab-library-batch-virtual-edit")).show(ctx, |ui| {
        let LibraryDialogState::BatchVirtualEdit {
            targets,
            duplicate,
            name_input,
            error,
            focus_input,
        } = state
        else {
            return;
        };
        ui.set_min_width(360.0);
        let title = if *duplicate {
            "Duplicate Active Virtual Edit"
        } else {
            "New Virtual Edit"
        };
        ui.heading(title);
        let count = targets.len();
        let noun = if count == 1 { "RAW photo" } else { "RAW photos" };
        let desc = if *duplicate {
            format!(
                "Duplicate the active Virtual Edit on {count} selected {noun} and make it active. Colliding names are auto-suffixed per photo."
            )
        } else {
            format!(
                "Create a new blank Virtual Edit on {count} selected {noun} and make it active. Colliding names are auto-suffixed per photo."
            )
        };
        ui.add(egui::Label::new(egui::RichText::new(desc).weak().small()).wrap());
        ui.add_space(8.0);

        let mut commit = false;
        let response = ui.add(
            egui::TextEdit::singleline(name_input)
                .hint_text("Edit name (leave blank to auto-name, e.g. B&W)")
                .desired_width(ui.available_width()),
        );
        if *focus_input {
            response.request_focus();
            *focus_input = false;
        }
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            commit = true;
        }
        if let Some(err) = error.as_deref() {
            ui.colored_label(egui::Color32::LIGHT_RED, err);
        }
        ui.add_space(8.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let btn_label = if *duplicate { "Duplicate" } else { "Create" };
            if ui.button(btn_label).clicked() {
                commit = true;
            }
            if ui.button("Cancel").clicked() {
                ui.close();
            }
        });

        if commit {
            let trimmed = name_input.trim();
            if trimmed.chars().count() > 128 {
                *error = Some("Edit name must be 128 characters or fewer".to_string());
            } else {
                confirmed_name = Some((!trimmed.is_empty()).then(|| trimmed.to_string()));
                ui.close();
            }
        }
    });

    if let Some(preferred_name) = confirmed_name {
        if let LibraryDialogState::BatchVirtualEdit {
            targets, duplicate, ..
        } = std::mem::replace(state, LibraryDialogState::None)
        {
            return Some(LibraryDialogAction::BatchVirtualEdit {
                targets,
                duplicate,
                preferred_name,
            });
        }
    } else if modal.should_close() {
        *state = LibraryDialogState::None;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_dialog_subtitle_names_single_target_file() {
        let targets = vec![PathBuf::from("/photos/2026/DSC_1042.NEF")];
        assert_eq!(
            paste_dialog_subtitle(&targets),
            "Choose which Develop steps to paste onto DSC_1042.NEF."
        );
    }

    #[test]
    fn paste_dialog_subtitle_reports_count_for_multiple_targets() {
        let targets = vec![
            PathBuf::from("/photos/DSC_1042.NEF"),
            PathBuf::from("/photos/DSC_1043.NEF"),
            PathBuf::from("/photos/DSC_1044.NEF"),
        ];
        assert_eq!(
            paste_dialog_subtitle(&targets),
            "Choose which Develop steps to paste onto 3 selected photos."
        );
    }
}
