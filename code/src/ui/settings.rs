//! The settings dialog, opened from the header cog.
//!
//! Stretches over the whole screen with a 5% margin on each side,
//! recomputed every frame so it tracks window resizes.

use std::path::{Path, PathBuf};

use eframe::egui;

use crate::core::lens_db::LensDatabase;
use crate::core::library_index::IndexStats;
use crate::core::settings::CameraDefaultRecord;

/// Transient UI editing state for the Settings window.
#[derive(Default)]
pub struct SettingsDialogState {
    lensfun_dir_input: String,
    lensfun_dir_error: Option<String>,
    synced_value: Option<Option<PathBuf>>,
}

#[derive(Default)]
pub struct SettingsDialogResult {
    /// `Some(next_dir)` when the user applied or cleared the extra Lensfun XML
    /// directory.
    pub lensfun_dir_changed: Option<Option<PathBuf>>,
    /// `true` when the user clicked "Rebuild Index".
    pub rebuild_index: bool,
    /// `(make, model)` when the user removed a configured per-camera default.
    pub remove_camera_default: Option<(String, String)>,
}

pub fn show(
    ctx: &egui::Context,
    open: &mut bool,
    state: &mut SettingsDialogState,
    current_lensfun_dir: Option<&Path>,
    lens_db: Option<&LensDatabase>,
    index_stats: Option<&IndexStats>,
    camera_defaults: &[CameraDefaultRecord],
) -> SettingsDialogResult {
    let mut result = SettingsDialogResult::default();
    let current_owned = current_lensfun_dir.map(Path::to_path_buf);
    if state.synced_value.as_ref() != Some(&current_owned) {
        state.lensfun_dir_input = current_owned
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        state.lensfun_dir_error = None;
        state.synced_value = Some(current_owned.clone());
    }

    let screen = ctx.viewport_rect();
    let margin = egui::vec2(screen.width() * 0.05, screen.height() * 0.05);
    let rect = screen.shrink2(margin);

    egui::Window::new("Settings")
        .open(open)
        .current_pos(rect.left_top())
        .fixed_size(rect.size())
        .movable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Lens Corrections (Lensfun XML)").size(16.0).strong());
            ui.add_space(4.0);

            if let Some(db) = lens_db {
                let summary = if db.extra_dir_files_loaded() > 0 {
                    format!(
                        "{} lens profiles loaded ({} bundled · +{} XML {} from additional directory)",
                        db.lens_count(),
                        db.bundled_lens_count(),
                        db.extra_dir_files_loaded(),
                        if db.extra_dir_files_loaded() == 1 {
                            "file"
                        } else {
                            "files"
                        },
                    )
                } else {
                    format!(
                        "{} lens profiles loaded ({} bundled)",
                        db.lens_count(),
                        db.bundled_lens_count(),
                    )
                };
                ui.label(egui::RichText::new(summary).size(13.0).weak());
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("Loading Lensfun database…").size(13.0).weak());
                });
            }

            ui.add_space(10.0);
            ui.label(
                egui::RichText::new("Additional Lensfun XML directory")
                    .size(13.5)
                    .strong(),
            );
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(
                    "Optional folder containing extra .xml Lensfun profile files. Files here extend or override the bundled database.",
                )
                .size(12.5)
                .weak(),
            );
            ui.add_space(6.0);

            let mut commit = false;
            ui.horizontal(|ui| {
                let input_width = (ui.available_width() - 180.0).clamp(220.0, 560.0);
                let response = ui.add(
                    egui::TextEdit::singleline(&mut state.lensfun_dir_input)
                        .hint_text("/path/to/lensfun-xml-directory")
                        .desired_width(input_width),
                );
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    commit = true;
                }
                ui.spacing_mut().button_padding = egui::vec2(12.0, 5.0);
                if ui.button("Apply").clicked() {
                    commit = true;
                }
                let can_clear =
                    current_lensfun_dir.is_some() || !state.lensfun_dir_input.trim().is_empty();
                if ui
                    .add_enabled(can_clear, egui::Button::new("Clear"))
                    .on_hover_text("Use only the bundled and standard Lensfun profiles")
                    .clicked()
                {
                    state.lensfun_dir_input.clear();
                    state.lensfun_dir_error = None;
                    if current_lensfun_dir.is_some() {
                        result.lensfun_dir_changed = Some(None);
                        state.synced_value = Some(None);
                    }
                }
            });

            if commit {
                let trimmed = state.lensfun_dir_input.trim();
                if trimmed.is_empty() {
                    state.lensfun_dir_error = None;
                    if current_lensfun_dir.is_some() {
                        result.lensfun_dir_changed = Some(None);
                        state.synced_value = Some(None);
                    }
                } else {
                    let candidate = PathBuf::from(trimmed);
                    if candidate.is_dir() {
                        state.lensfun_dir_error = None;
                        if current_lensfun_dir != Some(candidate.as_path()) {
                            result.lensfun_dir_changed = Some(Some(candidate.clone()));
                            state.synced_value = Some(Some(candidate));
                        }
                    } else {
                        state.lensfun_dir_error = Some(
                            "Directory does not exist or is not readable.".to_string(),
                        );
                    }
                }
            }

            if let Some(error) = state.lensfun_dir_error.as_deref() {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::LIGHT_RED, error);
            }

            ui.add_space(18.0);
            ui.separator();
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new("Library Index & Cache")
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Disposable local cache storing EXIF metadata, sidecar summaries, and 256 px thumbnails. Deleting or rebuilding it never loses edits, ratings, flags, GPS overrides, groups, or collections.",
                )
                .size(12.5)
                .weak(),
            );
            ui.add_space(6.0);
            if let Some(stats) = index_stats {
                let thumb_mb = stats.thumb_bytes as f64 / (1024.0 * 1024.0);
                let cap_mb = stats.thumb_cap_bytes as f64 / (1024.0 * 1024.0);
                let db_mb = stats.db_bytes as f64 / (1024.0 * 1024.0);
                ui.label(
                    egui::RichText::new(format!(
                        "{} indexed photos · {} cached thumbnails ({thumb_mb:.1} / {cap_mb:.0} MiB) · index file {db_mb:.1} MiB",
                        stats.indexed_photos, stats.cached_thumbnails
                    ))
                    .size(13.0)
                    .weak(),
                );
                if let Some(path) = stats.db_path.as_ref() {
                    ui.label(
                        egui::RichText::new(format!("Location: {}", path.display()))
                            .size(12.0)
                            .weak(),
                    );
                } else if stats.in_memory_fallback {
                    ui.label(
                        egui::RichText::new("Location: in-memory fallback (cache folder unavailable)")
                            .size(12.0)
                            .weak(),
                    );
                }
            } else {
                ui.label(
                    egui::RichText::new("Loading index statistics…")
                        .size(13.0)
                        .weak(),
                );
            }
            ui.add_space(8.0);
            if ui
                .button("Rebuild Index")
                .on_hover_text("Clear cached metadata and thumbnails, then re-scan all library roots")
                .clicked()
            {
                result.rebuild_index = true;
            }

            ui.add_space(18.0);
            ui.separator();
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new("Camera Defaults (Color Profile & WB)")
                    .size(16.0)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(
                    "Per-camera Step 2 defaults applied automatically to unedited RAWs in Develop and Export. Ideal for dedicated full-spectrum / infrared converted camera bodies.",
                )
                .size(12.5)
                .weak(),
            );
            ui.add_space(8.0);
            if camera_defaults.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "No per-camera defaults configured. Set one from Develop → Step 2 → Color Profile.",
                    )
                    .size(13.0)
                    .weak(),
                );
            } else {
                for record in camera_defaults {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(record.display_name()).size(13.5).strong());
                        ui.label(
                            egui::RichText::new(format!(
                                "· {} · {} WB",
                                record.color_profile.label(),
                                record.wb_range.label()
                            ))
                            .size(12.5)
                            .weak(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().button_padding = egui::vec2(10.0, 3.0);
                            if ui
                                .button("Remove")
                                .on_hover_text(
                                    "Clear default for this camera (previously edited photos keep their saved sidecar profile)",
                                )
                                .clicked()
                            {
                                result.remove_camera_default =
                                    Some((record.make.clone(), record.model.clone()));
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
            }
            ui.add_space(8.0);
                });
        });

    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        *open = false;
    }

    result
}
