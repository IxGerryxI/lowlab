//! Modal culling dialog: single-image review with red/yellow/green flags,
//! a clickable filmstrip, wheel zoom, keyboard shortcuts, and a final
//! grouped-by-flag screen with drag'n'drop re-flagging and trash delete.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

use eframe::egui;

use crate::core::loader::{self};
use crate::core::pipeline_bridge::render_cull_preview;
use crate::core::sidecar::CullFlag;
use crate::ui::icons;

const CULL_WINDOW_ID: &str = "lowlab-cull-dialog";
const MIN_ZOOM: f32 = 1.0;
const MAX_ZOOM: f32 = 8.0;
const FILM_EDGE: f32 = 72.0;
const SUMMARY_THUMB_EDGE: f32 = 156.0;
const SUMMARY_LABEL_HEIGHT: f32 = 18.0;
const SUMMARY_CARD_SPACING: f32 = 10.0;
const SUMMARY_EMPTY_DROP_HEIGHT: f32 = 48.0;
const SUMMARY_DRAG_PREVIEW_EDGE: f32 = 104.0;
const TRASH_BUTTON_SIZE: f32 = 26.0;
const TRASH_BUTTON_INSET: f32 = 4.0;
/// Width of the chevron buttons flanking the image (see `icons::chevron_button`).
const CHEVRON_WIDTH: f32 = 40.0;
/// Vertical space below the image row: separators, flag row, filmstrip
/// (thumbnails plus scrollbar), and item spacing.
const REVIEW_CHROME_HEIGHT: f32 = FILM_EDGE + 12.0 + 8.0 + 32.0 + 2.0 * 10.0 + 4.0 * 8.0;
const MIN_IMAGE_HEIGHT: f32 = 100.0;

struct PreviewRequest {
    generation: u64,
    path: PathBuf,
}

struct PreviewResult {
    generation: u64,
    path: PathBuf,
    image: Option<PreviewImage>,
}

struct PreviewImage {
    rgb8: Vec<u8>,
    size: [usize; 2],
}

pub struct CullDialog {
    files: Vec<PathBuf>,
    index: usize,
    flags: HashMap<PathBuf, CullFlag>,
    selected: HashSet<PathBuf>,
    pending_deletes: HashSet<PathBuf>,
    summary: bool,
    zoom: f32,
    offset: egui::Vec2,
    preview_generation: u64,
    preview_path: Option<PathBuf>,
    preview_texture: Option<egui::TextureHandle>,
    preview_failed: bool,
    preview_requests: Option<mpsc::Sender<PreviewRequest>>,
    preview_results: mpsc::Receiver<PreviewResult>,
    last_filmstrip_index: Option<usize>,
}

impl CullDialog {
    pub fn new(
        files: Vec<PathBuf>,
        flags: HashMap<PathBuf, CullFlag>,
        pending_deletes: HashSet<PathBuf>,
    ) -> Self {
        let (requests_tx, requests_rx) = mpsc::channel();
        let (results_tx, results_rx) = mpsc::channel();
        thread::Builder::new()
            .name("lowlab-cull-preview".to_string())
            .spawn(move || cull_preview_loop(requests_rx, results_tx))
            .ok();
        let file_set: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
        let pending_deletes = pending_deletes
            .into_iter()
            .filter(|path| file_set.contains(path.as_path()))
            .collect();
        Self {
            files,
            index: 0,
            flags,
            selected: HashSet::new(),
            pending_deletes,
            summary: false,
            zoom: MIN_ZOOM,
            offset: egui::Vec2::ZERO,
            preview_generation: 0,
            preview_path: None,
            preview_texture: None,
            preview_failed: false,
            preview_requests: Some(requests_tx),
            preview_results: results_rx,
            last_filmstrip_index: None,
        }
    }

    #[allow(dead_code)]
    pub fn set_flag(&mut self, path: &Path, flag: CullFlag) {
        self.flags.insert(path.to_path_buf(), flag);
    }

    pub fn on_trash_result(&mut self, path: &Path, result: &Result<(), String>) {
        self.pending_deletes.remove(path);
        if result.is_ok() {
            self.apply_deleted_paths(&[path.to_path_buf()]);
        }
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
    ) -> CullDialogOutcome {
        self.drain_previews(ctx);
        let mut outcome = CullDialogOutcome::default();
        let mut request_path = None;
        if let Some(path) = self.current_path() {
            let path = path.clone();
            if self.preview_path.as_deref() != Some(path.as_path()) {
                request_path = Some(path);
            }
        }
        if let Some(path) = request_path {
            self.request_preview(path);
        }

        let viewport = ctx.viewport_rect();
        let dialog_rect = viewport.shrink2(viewport.size() * 0.05);
        egui::Window::new("Cull images")
            .id(egui::Id::new(CULL_WINDOW_ID))
            .title_bar(false)
            .collapsible(false)
            .movable(false)
            .fixed_rect(dialog_rect)
            .show(ctx, |ui| {
                let content_size = ui.available_size();
                ui.set_min_size(content_size);
                ui.set_max_size(content_size);

                ui.horizontal(|ui| {
                    ui.heading("Cull images");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::close_button(ui).clicked() {
                            outcome.closed = true;
                        }
                    });
                });
                ui.separator();

                if self.summary {
                    self.show_summary(ctx, ui, thumbs, &mut outcome);
                } else {
                    let was_summary = self.summary;
                    self.show_review(ctx, ui, thumbs, &mut outcome);
                    if self.summary && !was_summary {
                        ctx.request_repaint();
                    }
                }
            });
        outcome
    }

    fn current_path(&self) -> Option<&PathBuf> {
        self.files.get(self.index)
    }

    fn current_flag(&self) -> CullFlag {
        self.current_path()
            .and_then(|path| self.flags.get(path).copied())
            .unwrap_or(CullFlag::None)
    }

    fn navigate(&mut self, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        let len = self.files.len() as isize;
        let next = (self.index as isize + delta).clamp(0, len - 1);
        if next as usize != self.index {
            self.index = next as usize;
            self.reset_view();
        }
    }

    fn go_to(&mut self, index: usize) {
        if index < self.files.len() && index != self.index {
            self.index = index;
            self.reset_view();
        }
    }

    fn reset_zoom(&mut self) {
        self.zoom = MIN_ZOOM;
        self.offset = egui::Vec2::ZERO;
    }

    fn reset_view(&mut self) {
        self.reset_zoom();
        self.preview_path = None;
        self.preview_texture = None;
        self.preview_failed = false;
    }

    fn set_current_flag(&mut self, flag: CullFlag) -> Option<(PathBuf, CullFlag)> {
        let path = self.current_path()?.clone();
        if self.pending_deletes.contains(&path) {
            return None;
        }
        self.flags.insert(path.clone(), flag);
        if flag != CullFlag::None {
            if self.index + 1 >= self.files.len() {
                self.summary = true;
            } else {
                self.navigate(1);
            }
        }
        Some((path, flag))
    }

    fn request_preview(&mut self, path: PathBuf) {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview_path = Some(path.clone());
        self.preview_texture = None;
        self.preview_failed = false;
        if let Some(requests) = self.preview_requests.as_ref() {
            let _ = requests.send(PreviewRequest {
                generation: self.preview_generation,
                path,
            });
        }
    }

    fn drain_previews(&mut self, ctx: &egui::Context) {
        let mut repaint = false;
        loop {
            match self.preview_results.try_recv() {
                Ok(result) => {
                    repaint = true;
                    if result.generation != self.preview_generation {
                        continue;
                    }
                    if self.preview_path.as_deref() != Some(result.path.as_path()) {
                        continue;
                    }
                    match result.image {
                        Some(image) => {
                            let color = egui::ColorImage::from_rgb(image.size, &image.rgb8);
                            match self.preview_texture.as_mut() {
                                Some(handle) => {
                                    handle.set(color, egui::TextureOptions::LINEAR);
                                }
                                None => {
                                    self.preview_texture = Some(ctx.load_texture(
                                        format!("lowlab-cull:{}", result.path.display()),
                                        color,
                                        egui::TextureOptions::LINEAR,
                                    ));
                                }
                            }
                            self.preview_failed = false;
                        }
                        None => {
                            self.preview_texture = None;
                            self.preview_failed = true;
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.preview_requests = None;
                    break;
                }
            }
        }
        if repaint {
            ctx.request_repaint();
        }
    }

    fn show_review(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
        outcome: &mut CullDialogOutcome,
    ) {
        if self.files.is_empty() {
            ui.label("No images to review.");
            if !ctx.egui_wants_keyboard_input()
                && ctx.input(|input| input.key_pressed(egui::Key::Escape))
            {
                outcome.closed = true;
            }
            return;
        }
        let title = self
            .current_path()
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.heading(format!(
                "{} ({}/{})",
                title,
                self.index + 1,
                self.files.len()
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Finish review").clicked() {
                    self.summary = true;
                }
                if icons::zoom_reset_button(ui).clicked() {
                    self.reset_zoom();
                }
            });
        });

        self.handle_review_keys(ctx, outcome);

        // `ui.horizontal` only offers one line of height, so the image area
        // gets an explicit size derived from the space left in the dialog.
        let spacing = ui.spacing().item_spacing;
        let image_size = egui::vec2(
            (ui.available_width() - 2.0 * (CHEVRON_WIDTH + spacing.x)).max(1.0),
            (ui.available_height() - REVIEW_CHROME_HEIGHT).max(MIN_IMAGE_HEIGHT),
        );
        ui.horizontal(|ui| {
            let left = icons::chevron_button(ui, icons::Chevron::Left, "Previous image");
            let image_action = self.show_image(ui, image_size, thumbs);
            let right = icons::chevron_button(ui, icons::Chevron::Right, "Next image");
            if left.clicked() {
                self.navigate(-1);
            }
            if right.clicked() {
                self.navigate(1);
            }
            if let Some((path, flag)) = image_action.flag {
                outcome.flagged.push((path, flag));
            }
        });

        ui.separator();
        self.show_flags(ui, outcome);
        ui.separator();
        self.show_filmstrip(ui, thumbs);
    }

    fn handle_review_keys(&mut self, ctx: &egui::Context, outcome: &mut CullDialogOutcome) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        ctx.input(|input| {
            if input.key_pressed(egui::Key::Escape) {
                outcome.closed = true;
            }
            if input.key_pressed(egui::Key::ArrowLeft) {
                self.navigate(-1);
            }
            if input.key_pressed(egui::Key::ArrowRight) {
                self.navigate(1);
            }
            for (key, flag) in [
                (egui::Key::Num0, CullFlag::None),
                (egui::Key::Num1, CullFlag::Red),
                (egui::Key::Num2, CullFlag::Yellow),
                (egui::Key::Num3, CullFlag::Green),
            ] {
                if input.key_pressed(key) {
                    if let Some((path, flag)) = self.set_current_flag(flag) {
                        outcome.flagged.push((path, flag));
                    }
                }
            }
        });
    }

    fn show_image(
        &mut self,
        ui: &mut egui::Ui,
        size: egui::Vec2,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
    ) -> ImageAction {
        let result = ImageAction::default();
        let Some(path) = self.current_path().cloned() else {
            return result;
        };
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
        if response.double_clicked() {
            self.reset_zoom();
        }
        let painter = ui.painter();
        let image_painter = painter.with_clip_rect(rect.intersect(ui.clip_rect()));
        painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);

        let texture_size = self
            .preview_texture
            .as_ref()
            .map(|handle| handle.size_vec2())
            .or_else(|| {
                thumbs
                    .get(&path)
                    .and_then(Clone::clone)
                    .map(|handle| handle.size_vec2())
            });
        if let Some(size) = texture_size {
            if size.x > 0.0 && size.y > 0.0 {
                let fit = (rect.width() / size.x).min(rect.height() / size.y);
                let scaled = egui::vec2(size.x * fit * self.zoom, size.y * fit * self.zoom);
                let max_offset = egui::vec2(
                    ((scaled.x - rect.width()) / 2.0).max(0.0),
                    ((scaled.y - rect.height()) / 2.0).max(0.0),
                );
                self.offset.x = self.offset.x.clamp(-max_offset.x, max_offset.x);
                self.offset.y = self.offset.y.clamp(-max_offset.y, max_offset.y);
                let image_rect = egui::Rect::from_center_size(rect.center() + self.offset, scaled);
                let texture = self
                    .preview_texture
                    .as_ref()
                    .or_else(|| thumbs.get(&path).and_then(|thumb| thumb.as_ref()));
                if let Some(texture) = texture {
                    image_painter.image(
                        texture.id(),
                        image_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
                if response.hovered() {
                    let scroll =
                        ui.input_mut(|input| std::mem::take(&mut input.smooth_scroll_delta).y);
                    if scroll != 0.0 {
                        let factor = (1.0 + scroll * 0.0015).clamp(0.9, 1.1);
                        self.zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
                    }
                }
                if response.dragged() {
                    self.offset += response.drag_delta();
                }
            }
        } else if self.preview_failed {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "preview unavailable",
                egui::FontId::proportional(14.0),
                ui.visuals().weak_text_color(),
            );
        } else {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "loading full preview…",
                egui::FontId::proportional(14.0),
                ui.visuals().weak_text_color(),
            );
            ui.ctx().request_repaint();
        }
        result
    }

    fn show_flags(&mut self, ui: &mut egui::Ui, outcome: &mut CullDialogOutcome) {
        ui.horizontal(|ui| {
            ui.label("Flag:");
            for (label, flag) in [
                ("Red (1)", CullFlag::Red),
                ("Yellow (2)", CullFlag::Yellow),
                ("Green (3)", CullFlag::Green),
                ("Clear", CullFlag::None),
            ] {
                let selected = self.current_flag() == flag;
                let color = flag_color(flag);
                let text = if selected {
                    egui::RichText::new(format!("● {label}"))
                        .color(color)
                        .strong()
                } else {
                    egui::RichText::new(format!("○ {label}")).color(color)
                };
                if ui.selectable_label(selected, text).clicked() {
                    if let Some((path, flag)) = self.set_current_flag(flag) {
                        outcome.flagged.push((path, flag));
                    }
                }
            }
        });
    }

    fn show_filmstrip(
        &mut self,
        ui: &mut egui::Ui,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
    ) {
        let mut go_to = None;
        let previous_index = self.last_filmstrip_index.replace(self.index);
        let scroll_to_selected = previous_index != Some(self.index);
        ui.scope(|ui| {
            // Lets the plain vertical mouse wheel scroll the strip sideways.
            ui.style_mut().always_scroll_the_only_direction = true;
            egui::ScrollArea::horizontal()
                .id_salt("cull-filmstrip")
                .max_width(ui.available_width())
                .max_height(FILM_EDGE + 12.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (position, path) in self.files.iter().enumerate() {
                            let selected = position == self.index;
                            let flag = self.flags.get(path).copied().unwrap_or(CullFlag::None);
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(FILM_EDGE, FILM_EDGE),
                                egui::Sense::click(),
                            );
                            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
                            let painter = ui.painter();
                            painter.rect_filled(rect, 2.0, ui.visuals().widgets.inactive.bg_fill);
                            let has_thumb = matches!(thumbs.get(path), Some(Some(_)));
                            if let Some(Some(texture)) = thumbs.get(path) {
                                let size = texture.size_vec2();
                                if size.x > 0.0 && size.y > 0.0 {
                                    let scale = (FILM_EDGE / size.x).min(FILM_EDGE / size.y);
                                    let image_rect = egui::Rect::from_center_size(
                                        rect.center(),
                                        egui::vec2(size.x * scale, size.y * scale),
                                    );
                                    painter.image(
                                        texture.id(),
                                        image_rect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        egui::Color32::WHITE,
                                    );
                                }
                            }
                            if !has_thumb {
                                painter.text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "…",
                                    egui::FontId::proportional(16.0),
                                    ui.visuals().weak_text_color(),
                                );
                            }
                            if flag != CullFlag::None {
                                let center = rect.right_top() + egui::vec2(-11.0, 11.0);
                                painter.circle_filled(center, 9.0, egui::Color32::BLACK);
                                painter.circle_filled(center, 7.0, flag_color(flag));
                                painter.text(
                                    center,
                                    egui::Align2::CENTER_CENTER,
                                    match flag {
                                        CullFlag::Red => "R",
                                        CullFlag::Yellow => "Y",
                                        CullFlag::Green => "G",
                                        CullFlag::None => "",
                                    },
                                    egui::FontId::proportional(9.0),
                                    egui::Color32::WHITE,
                                );
                            }
                            let stroke = if selected {
                                egui::Stroke::new(2.5, ui.visuals().selection.stroke.color)
                            } else {
                                egui::Stroke::new(2.0, flag_color(flag))
                            };
                            painter.rect_stroke(rect, 2.0, stroke, egui::StrokeKind::Middle);
                            if response.clicked() {
                                go_to = Some(position);
                            }
                            if selected && scroll_to_selected {
                                ui.scroll_to_rect(rect, None);
                            }
                        }
                    });
                });
        });
        if let Some(position) = go_to {
            self.go_to(position);
        }
    }

    fn toggle_selected(&mut self, path: &Path) {
        if self.pending_deletes.contains(path) {
            return;
        }
        if !self.selected.remove(path) {
            self.selected.insert(path.to_path_buf());
        }
    }

    fn queue_deletes(&mut self, targets: Vec<PathBuf>, outcome: &mut CullDialogOutcome) {
        for path in targets {
            if self.pending_deletes.insert(path.clone()) {
                self.selected.remove(&path);
                outcome.trash_requested.push(path);
            }
        }
    }

    fn apply_deleted_paths(&mut self, deleted: &[PathBuf]) {
        if deleted.is_empty() {
            return;
        }
        let current_before = self.files.get(self.index).cloned();
        let deleted_set: HashSet<&Path> = deleted.iter().map(PathBuf::as_path).collect();
        self.files
            .retain(|file| !deleted_set.contains(file.as_path()));
        for path in deleted {
            self.flags.remove(path);
            self.selected.remove(path);
            self.pending_deletes.remove(path);
        }
        if let Some(previous) = current_before {
            if let Some(pos) = self.files.iter().position(|file| file == &previous) {
                self.index = pos;
            } else if self.index >= self.files.len() {
                self.index = self.files.len().saturating_sub(1);
            }
        } else {
            self.index = 0;
        }
        if self.current_path() != self.preview_path.as_ref() {
            self.reset_view();
        }
    }

    fn show_summary(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
        outcome: &mut CullDialogOutcome,
    ) {
        if !ctx.egui_wants_keyboard_input()
            && ctx.input(|input| input.key_pressed(egui::Key::Escape))
        {
            outcome.closed = true;
        }
        let mut delete_targets: Vec<PathBuf> = Vec::new();
        ui.horizontal(|ui| {
            if icons::back_button(ui, "Back to review").clicked() {
                self.summary = false;
                ctx.request_repaint();
            }
            if !self.pending_deletes.is_empty() {
                ui.add_space(12.0);
                ui.spinner();
                ui.label(
                    egui::RichText::new(format!(
                        "Moving {} to trash…",
                        self.pending_deletes.len()
                    ))
                    .weak(),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let selected_count = self
                    .selected
                    .iter()
                    .filter(|path| !self.pending_deletes.contains(*path))
                    .count();
                let label = if selected_count > 0 {
                    format!("Delete selected ({selected_count})")
                } else {
                    "Delete selected".to_string()
                };
                if ui
                    .add_enabled(selected_count > 0, egui::Button::new(label))
                    .clicked()
                {
                    delete_targets.extend(
                        self.files
                            .iter()
                            .filter(|path| {
                                self.selected.contains(*path)
                                    && !self.pending_deletes.contains(*path)
                            })
                            .cloned(),
                    );
                }
            });
        });

        let groups = [
            CullFlag::Red,
            CullFlag::Yellow,
            CullFlag::Green,
            CullFlag::None,
        ];
        let mut drop_target: Option<(PathBuf, CullFlag)> = None;
        let mut toggle_targets: Vec<PathBuf> = Vec::new();
        let mut open_review_target: Option<PathBuf> = None;
        let pointer_released = ui.input(|input| input.pointer.any_released());
        let bg_fill = ui.visuals().widgets.inactive.bg_fill;
        let weak_text = ui.visuals().weak_text_color();
        let selection_stroke = egui::Stroke::new(2.5, ui.visuals().selection.stroke.color);
        let hover_stroke = ui.visuals().widgets.hovered.bg_stroke;

        egui::ScrollArea::vertical()
            .id_salt("cull-summary-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let scroll_clip = ui.clip_rect();
                let full_width = ui.available_width().max(1.0);
                let active_drag: Option<PathBuf> =
                    egui::DragAndDrop::payload::<PathBuf>(ctx).map(|data| (*data).clone());
                for (group_index, flag) in groups.iter().copied().enumerate() {
                    let paths: Vec<PathBuf> = self
                        .files
                        .iter()
                        .filter(|path| {
                            self.flags.get(*path).copied().unwrap_or(CullFlag::None) == flag
                        })
                        .cloned()
                        .collect();
                    let deletable_in_group: Vec<PathBuf> = paths
                        .iter()
                        .filter(|path| !self.pending_deletes.contains(*path))
                        .cloned()
                        .collect();
                    let header = match flag {
                        CullFlag::Red => format!("Red ({})", paths.len()),
                        CullFlag::Yellow => format!("Yellow ({})", paths.len()),
                        CullFlag::Green => format!("Green ({})", paths.len()),
                        CullFlag::None => format!("Unflagged ({})", paths.len()),
                    };

                    let inner_width = (full_width - 12.0).max(1.0);
                    let group_response = egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(6, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(inner_width);
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(header)
                                        .color(flag_color(flag))
                                        .strong(),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add_enabled(
                                                !deletable_in_group.is_empty(),
                                                egui::Button::new("Delete all"),
                                            )
                                            .clicked()
                                        {
                                            delete_targets.extend(deletable_in_group.iter().cloned());
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0);

                            if paths.is_empty() {
                                ui.allocate_space(egui::vec2(
                                    inner_width,
                                    SUMMARY_EMPTY_DROP_HEIGHT,
                                ));
                            } else {
                                let columns = (((inner_width + SUMMARY_CARD_SPACING)
                                    / (SUMMARY_THUMB_EDGE + SUMMARY_CARD_SPACING))
                                    .floor()
                                    as usize)
                                    .max(1);
                                let card_height = SUMMARY_THUMB_EDGE
                                    + SUMMARY_LABEL_HEIGHT
                                    + ui.spacing().item_spacing.y;
                                for row in paths.chunks(columns) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = SUMMARY_CARD_SPACING;
                                        for path in row {
                                            ui.allocate_ui_with_layout(
                                                egui::vec2(SUMMARY_THUMB_EDGE, card_height),
                                                egui::Layout::top_down(egui::Align::Center),
                                                |ui| {
                                                    let is_deleting =
                                                        self.pending_deletes.contains(path);
                                                    let sense = if is_deleting {
                                                        egui::Sense::hover()
                                                    } else {
                                                        egui::Sense::click_and_drag()
                                                    };
                                                    let (rect, response) = ui.allocate_exact_size(
                                                        egui::vec2(
                                                            SUMMARY_THUMB_EDGE,
                                                            SUMMARY_THUMB_EDGE,
                                                        ),
                                                        sense,
                                                    );
                                                    let response = if is_deleting {
                                                        response.on_hover_text("Moving to trash…")
                                                    } else if active_drag.is_none() {
                                                        response.on_hover_cursor(
                                                            egui::CursorIcon::PointingHand,
                                                        )
                                                    } else {
                                                        response
                                                    };
                                                    let alpha = if is_deleting
                                                        || active_drag.as_deref()
                                                            == Some(path.as_path())
                                                    {
                                                        0.35
                                                    } else {
                                                        1.0
                                                    };
                                                    paint_thumbnail(
                                                        ui.painter(),
                                                        rect,
                                                        thumbs.get(path),
                                                        bg_fill,
                                                        weak_text,
                                                        alpha,
                                                    );
                                                    let is_selected =
                                                        !is_deleting && self.selected.contains(path);
                                                    if is_selected {
                                                        ui.painter().rect_stroke(
                                                            rect,
                                                            2.0,
                                                            selection_stroke,
                                                            egui::StrokeKind::Middle,
                                                        );
                                                    } else if !is_deleting
                                                        && response.hovered()
                                                        && active_drag.is_none()
                                                    {
                                                        ui.painter().rect_stroke(
                                                            rect,
                                                            2.0,
                                                            hover_stroke,
                                                            egui::StrokeKind::Middle,
                                                        );
                                                    }

                                                    if !is_deleting {
                                                        let trash_rect = egui::Rect::from_min_size(
                                                            egui::pos2(
                                                                rect.right()
                                                                    - TRASH_BUTTON_SIZE
                                                                    - TRASH_BUTTON_INSET,
                                                                rect.top() + TRASH_BUTTON_INSET,
                                                            ),
                                                            egui::vec2(
                                                                TRASH_BUTTON_SIZE,
                                                                TRASH_BUTTON_SIZE,
                                                            ),
                                                        );
                                                        let trash_response =
                                                            icons::trash_overlay_button(
                                                                ui,
                                                                trash_rect,
                                                                ui.make_persistent_id((
                                                                    "cull-summary-trash",
                                                                    path,
                                                                )),
                                                                "Move to trash",
                                                            );

                                                        if trash_response.clicked() {
                                                            delete_targets.push(path.clone());
                                                        } else if !trash_response.hovered() {
                                                            if response.drag_started() {
                                                                egui::DragAndDrop::set_payload(
                                                                    ctx,
                                                                    path.clone(),
                                                                );
                                                            }
                                                            if response.clicked() {
                                                                toggle_targets.push(path.clone());
                                                            }
                                                            if response.double_clicked() {
                                                                open_review_target =
                                                                    Some(path.clone());
                                                            }
                                                        }
                                                    }

                                                    let name = path
                                                        .file_name()
                                                        .map(|name| {
                                                            name.to_string_lossy().into_owned()
                                                        })
                                                        .unwrap_or_default();
                                                    ui.add_sized(
                                                        egui::vec2(
                                                            SUMMARY_THUMB_EDGE,
                                                            SUMMARY_LABEL_HEIGHT,
                                                        ),
                                                        egui::Label::new(
                                                            egui::RichText::new(&name).small(),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(name);
                                                },
                                            );
                                        }
                                    });
                                    ui.add_space(SUMMARY_CARD_SPACING);
                                }
                            }
                        });

                    let payload: Option<PathBuf> =
                        egui::DragAndDrop::payload::<PathBuf>(ctx).map(|data| (*data).clone());
                    let mut drop_rect = group_response.response.rect;
                    drop_rect.max.x = drop_rect.min.x + full_width;
                    let hit_rect = drop_rect.intersect(scroll_clip);
                    let pointer_in_group =
                        hit_rect.is_positive() && ui.rect_contains_pointer(hit_rect);
                    if payload.is_some() && pointer_in_group {
                        ui.painter().rect_filled(
                            drop_rect,
                            4.0,
                            flag_color(flag).gamma_multiply(0.12),
                        );
                        ui.painter().rect_stroke(
                            drop_rect,
                            4.0,
                            egui::Stroke::new(2.0, flag_color(flag)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if let Some(payload) = payload {
                        if pointer_released && pointer_in_group {
                            drop_target = Some((payload, flag));
                        }
                    }
                    if group_index + 1 < groups.len() {
                        ui.separator();
                    }
                }
            });

        for path in toggle_targets {
            self.toggle_selected(&path);
        }
        if let Some(path) = open_review_target {
            if let Some(position) = self.files.iter().position(|file| file == &path) {
                self.go_to(position);
                self.summary = false;
                ctx.request_repaint();
            }
        }

        if !pointer_released {
            if let Some(dragged_path) = egui::DragAndDrop::payload::<PathBuf>(ctx) {
                if let Some(pointer_pos) =
                    ctx.pointer_interact_pos().or_else(|| ctx.pointer_hover_pos())
                {
                    let layer_id = egui::LayerId::new(
                        egui::Order::Tooltip,
                        egui::Id::new("cull-dnd-preview"),
                    );
                    let preview_painter = ctx.layer_painter(layer_id);
                    let preview_rect = egui::Rect::from_center_size(
                        pointer_pos,
                        egui::vec2(SUMMARY_DRAG_PREVIEW_EDGE, SUMMARY_DRAG_PREVIEW_EDGE),
                    );
                    paint_thumbnail(
                        &preview_painter,
                        preview_rect,
                        thumbs.get(dragged_path.as_path()),
                        bg_fill,
                        weak_text,
                        0.85,
                    );
                }
            }
        }
        if egui::DragAndDrop::payload::<PathBuf>(ctx).is_some() && pointer_released {
            egui::DragAndDrop::clear_payload(ctx);
        }
        if let Some((path, flag)) = drop_target {
            egui::DragAndDrop::clear_payload(ctx);
            if !self.pending_deletes.contains(&path) {
                self.flags.insert(path.clone(), flag);
                outcome.flagged.push((path, flag));
            }
        }
        if !delete_targets.is_empty() {
            self.queue_deletes(delete_targets, outcome);
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CullDialogOutcome {
    pub closed: bool,
    pub flagged: Vec<(PathBuf, CullFlag)>,
    pub trash_requested: Vec<PathBuf>,
}

#[derive(Default)]
struct ImageAction {
    flag: Option<(PathBuf, CullFlag)>,
}

fn paint_thumbnail(
    painter: &egui::Painter,
    rect: egui::Rect,
    thumb: Option<&Option<egui::TextureHandle>>,
    bg_fill: egui::Color32,
    weak_text: egui::Color32,
    alpha: f32,
) {
    painter.rect_filled(rect, 2.0, bg_fill.gamma_multiply(alpha));
    if let Some(Some(texture)) = thumb {
        let size = texture.size_vec2();
        if size.x > 0.0 && size.y > 0.0 {
            let scale = (rect.width() / size.x).min(rect.height() / size.y);
            painter.image(
                texture.id(),
                egui::Rect::from_center_size(
                    rect.center(),
                    egui::vec2(size.x * scale, size.y * scale),
                ),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE.gamma_multiply(alpha),
            );
        }
    } else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "…",
            egui::FontId::proportional(16.0),
            weak_text.gamma_multiply(alpha),
        );
    }
}

fn flag_color(flag: CullFlag) -> egui::Color32 {
    match flag {
        CullFlag::Red => egui::Color32::from_rgb(220, 60, 60),
        CullFlag::Yellow => egui::Color32::from_rgb(220, 180, 40),
        CullFlag::Green => egui::Color32::from_rgb(70, 170, 80),
        CullFlag::None => egui::Color32::GRAY,
    }
}

fn cull_preview_loop(
    requests: mpsc::Receiver<PreviewRequest>,
    results: mpsc::Sender<PreviewResult>,
) {
    while let Ok(first) = requests.recv() {
        let mut pending = Some(first);
        while let Some(request) = pending.take() {
            match requests.try_recv() {
                Ok(newer) => {
                    pending = Some(newer);
                    continue;
                }
                Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }
            let image = load_cull_preview(&request.path);
            if results
                .send(PreviewResult {
                    generation: request.generation,
                    path: request.path,
                    image,
                })
                .is_err()
            {
                return;
            }
        }
    }
}

fn load_cull_preview(path: &Path) -> Option<PreviewImage> {
    if loader::is_raw_path(path) {
        let loaded = loader::load_preview(path).ok()?;
        let (rgb8, size) = render_cull_preview(&loaded);
        return Some(PreviewImage { rgb8, size });
    }
    if loader::is_display_image_path(path) {
        let decoded = loader::load_display_image(path).ok()?;
        let size = [decoded.width as usize, decoded.height as usize];
        return Some(PreviewImage {
            rgb8: decoded.rgb8,
            size,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_a_flag_advances_but_clearing_stays_on_the_image() {
        let first = PathBuf::from("first.jpg");
        let second = PathBuf::from("second.jpg");
        let mut dialog = CullDialog::new(
            vec![first.clone(), second.clone()],
            HashMap::new(),
            HashSet::new(),
        );

        assert_eq!(
            dialog.set_current_flag(CullFlag::Red),
            Some((first, CullFlag::Red))
        );
        assert!(!dialog.summary);
        assert_eq!(dialog.current_path(), Some(&second));
        assert_eq!(
            dialog.set_current_flag(CullFlag::None),
            Some((second.clone(), CullFlag::None))
        );
        assert!(!dialog.summary);
        assert_eq!(dialog.current_path(), Some(&second));
    }

    #[test]
    fn rating_last_image_switches_to_summary() {
        let first = PathBuf::from("first.jpg");
        let second = PathBuf::from("second.jpg");
        let mut dialog = CullDialog::new(
            vec![first.clone(), second.clone()],
            HashMap::new(),
            HashSet::new(),
        );

        assert_eq!(
            dialog.set_current_flag(CullFlag::Green),
            Some((first.clone(), CullFlag::Green))
        );
        assert!(!dialog.summary);
        assert_eq!(dialog.current_path(), Some(&second));

        assert_eq!(
            dialog.set_current_flag(CullFlag::Yellow),
            Some((second, CullFlag::Yellow))
        );
        assert!(dialog.summary);

        let mut single = CullDialog::new(vec![first.clone()], HashMap::new(), HashSet::new());
        assert_eq!(
            single.set_current_flag(CullFlag::Red),
            Some((first, CullFlag::Red))
        );
        assert!(single.summary);
    }

    #[test]
    fn cull_dialog_covers_ninety_percent_across_modes_and_resizes() {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let thumbs = HashMap::new();
        let mut dialog = CullDialog::new(
            vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")],
            HashMap::new(),
            HashSet::new(),
        );

        let window_id = egui::Id::new(CULL_WINDOW_ID);
        let run_and_measure = |dialog: &mut CullDialog, size: egui::Vec2| -> egui::Rect {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            // Run two frames so egui Area/Resize state settles on the requested size.
            for _ in 0..2 {
                let mut output = ctx.run_ui(input.clone(), |ui| {
                    let _ = dialog.show(ui.ctx(), &thumbs);
                });
                output.textures_delta.clear();
            }
            ctx.memory(|mem| mem.area_rect(window_id))
                .unwrap_or_else(|| panic!("cull dialog area rect missing"))
        };

        let assert_ninety_percent = |rect: egui::Rect, viewport: egui::Vec2, label: &str| {
            let expected_size = viewport * 0.9;
            let expected_min = egui::pos2(viewport.x * 0.05, viewport.y * 0.05);
            assert!(
                (rect.width() - expected_size.x).abs() <= 2.0
                    && (rect.height() - expected_size.y).abs() <= 2.0,
                "{label}: expected size ~{expected_size:?}, got {:?}",
                rect.size()
            );
            assert!(
                (rect.min.x - expected_min.x).abs() <= 2.0
                    && (rect.min.y - expected_min.y).abs() <= 2.0,
                "{label}: expected pos ~{expected_min:?}, got {:?}",
                rect.min
            );
        };

        let viewport = egui::vec2(1000.0, 800.0);
        let review_rect = run_and_measure(&mut dialog, viewport);
        assert_ninety_percent(review_rect, viewport, "review");

        dialog.summary = true;
        let summary_rect = run_and_measure(&mut dialog, viewport);
        assert_ninety_percent(summary_rect, viewport, "summary");

        let resized = egui::vec2(1400.0, 900.0);
        let resized_rect = run_and_measure(&mut dialog, resized);
        assert_ninety_percent(resized_rect, resized, "resized summary");

        let mut empty = CullDialog::new(Vec::new(), HashMap::new(), HashSet::new());
        let empty_rect = run_and_measure(&mut empty, viewport);
        assert_ninety_percent(empty_rect, viewport, "empty");
    }

    #[test]
    fn queue_deletes_deduplicates_and_handles_ok_and_error_results() {
        let a = PathBuf::from("a.jpg");
        let b = PathBuf::from("b.jpg");
        let c = PathBuf::from("c.jpg");
        let mut flags = HashMap::new();
        flags.insert(a.clone(), CullFlag::Red);
        flags.insert(b.clone(), CullFlag::Red);
        flags.insert(c.clone(), CullFlag::Green);

        let mut dialog = CullDialog::new(
            vec![a.clone(), b.clone(), c.clone()],
            flags,
            HashSet::new(),
        );
        dialog.index = 2;

        dialog.toggle_selected(&a);
        dialog.toggle_selected(&b);
        assert!(dialog.selected.contains(&a));
        assert!(dialog.selected.contains(&b));

        // Queueing b twice and c once only dispatches each unique path once
        // and clears b from selection while leaving a selected.
        let mut outcome = CullDialogOutcome::default();
        dialog.queue_deletes(vec![b.clone(), b.clone(), c.clone()], &mut outcome);
        assert_eq!(outcome.trash_requested, vec![b.clone(), c.clone()]);
        assert!(dialog.pending_deletes.contains(&b));
        assert!(dialog.pending_deletes.contains(&c));
        assert!(!dialog.selected.contains(&b));
        assert!(dialog.selected.contains(&a));

        // Trying to queue b again while still pending is a no-op.
        let mut second = CullDialogOutcome::default();
        dialog.queue_deletes(vec![b.clone()], &mut second);
        assert!(second.trash_requested.is_empty());

        // Successful trash removes b from files/flags/pending_deletes.
        dialog.on_trash_result(&b, &Ok(()));
        assert!(!dialog.pending_deletes.contains(&b));
        assert_eq!(dialog.files, vec![a.clone(), c.clone()]);
        assert!(!dialog.flags.contains_key(&b));
        assert_eq!(dialog.index, 1);

        // Failed trash leaves c in files/flags and clears pending_deletes so it
        // becomes interactive again.
        dialog.on_trash_result(&c, &Err("permission denied".to_string()));
        assert!(!dialog.pending_deletes.contains(&c));
        assert_eq!(dialog.files, vec![a.clone(), c.clone()]);
        assert_eq!(dialog.flags.get(&c), Some(&CullFlag::Green));
        assert_eq!(dialog.flags.get(&a), Some(&CullFlag::Red));
    }
}
