//! Modal culling dialog: single-image review with red/yellow/green flags,
//! a clickable filmstrip, wheel zoom, keyboard shortcuts, and a final
//! grouped-by-flag screen with drag'n'drop re-flagging and trash delete.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

use eframe::egui;

use crate::core::loader::{self};
use crate::core::pipeline_bridge::render_cull_preview;
use crate::core::sidecar::{self, CullFlag};
use crate::ui::icons;

const MIN_ZOOM: f32 = 1.0;
const MAX_ZOOM: f32 = 8.0;
const FILM_EDGE: f32 = 72.0;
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
    summary: bool,
    zoom: f32,
    offset: egui::Vec2,
    preview_generation: u64,
    preview_path: Option<PathBuf>,
    preview_texture: Option<egui::TextureHandle>,
    preview_failed: bool,
    preview_requests: Option<mpsc::Sender<PreviewRequest>>,
    preview_results: mpsc::Receiver<PreviewResult>,
    drag_flag: Option<CullFlag>,
    last_filmstrip_index: Option<usize>,
}

impl CullDialog {
    pub fn new(files: Vec<PathBuf>, flags: HashMap<PathBuf, CullFlag>) -> Self {
        let (requests_tx, requests_rx) = mpsc::channel();
        let (results_tx, results_rx) = mpsc::channel();
        thread::Builder::new()
            .name("lowlab-cull-preview".to_string())
            .spawn(move || cull_preview_loop(requests_rx, results_tx))
            .ok();
        Self {
            files,
            index: 0,
            flags,
            summary: false,
            zoom: MIN_ZOOM,
            offset: egui::Vec2::ZERO,
            preview_generation: 0,
            preview_path: None,
            preview_texture: None,
            preview_failed: false,
            preview_requests: Some(requests_tx),
            preview_results: results_rx,
            drag_flag: None,
            last_filmstrip_index: None,
        }
    }

    #[allow(dead_code)]
    pub fn set_flag(&mut self, path: &Path, flag: CullFlag) {
        self.flags.insert(path.to_path_buf(), flag);
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
    ) -> CullDialogAction {
        self.drain_previews(ctx);
        let mut action = CullDialogAction::Open;
        let mut close = false;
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

        let viewport = ctx.content_rect();
        let dialog_rect =
            egui::Rect::from_min_size(viewport.min + viewport.size() * 0.05, viewport.size() * 0.9);
        egui::Window::new("Cull images")
            .collapsible(false)
            .fixed_rect(dialog_rect)
            .show(ctx, |ui| {
                if self.summary {
                    action = self.show_summary(ui, thumbs);
                } else {
                    let review = self.show_review(ctx, ui, thumbs);
                    action = review;
                }
                if action == CullDialogAction::Close {
                    close = true;
                }
            });
        if close {
            CullDialogAction::Close
        } else {
            action
        }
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
        self.flags.insert(path.clone(), flag);
        persist_flag(&path, flag);
        if flag != CullFlag::None {
            self.navigate(1);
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
    ) -> CullDialogAction {
        let mut action = CullDialogAction::Open;
        if self.files.is_empty() {
            ui.label("No images to review.");
            if ui.button("Close").clicked() {
                return CullDialogAction::Close;
            }
            return action;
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
                if ui.button("Close").clicked() {
                    action = CullDialogAction::Close;
                }
                if ui.button("Finish review").clicked() {
                    self.summary = true;
                }
                if icons::zoom_reset_button(ui).clicked() {
                    self.reset_zoom();
                }
            });
        });

        self.handle_review_keys(ctx, &mut action);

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
                action = CullDialogAction::Flagged(path, flag);
            }
        });

        ui.separator();
        self.show_flags(ui, &mut action);
        ui.separator();
        self.show_filmstrip(ui, thumbs);
        action
    }

    fn handle_review_keys(&mut self, ctx: &egui::Context, action: &mut CullDialogAction) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        ctx.input(|input| {
            if input.key_pressed(egui::Key::Escape) {
                *action = CullDialogAction::Close;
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
                        *action = CullDialogAction::Flagged(path, flag);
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

    fn show_flags(&mut self, ui: &mut egui::Ui, action: &mut CullDialogAction) {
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
                        *action = CullDialogAction::Flagged(path, flag);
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

    fn show_summary(
        &mut self,
        ui: &mut egui::Ui,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
    ) -> CullDialogAction {
        let mut action = CullDialogAction::Open;
        ui.horizontal(|ui| {
            ui.heading("Grouped by flag");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close").clicked() {
                    action = CullDialogAction::Close;
                }
                if ui.button("Back to review").clicked() {
                    self.summary = false;
                }
            });
        });
        ui.label("Drag a thumbnail onto a group header to re-flag it, or delete it to move the file to the trash.");
        let groups = [
            CullFlag::Red,
            CullFlag::Yellow,
            CullFlag::Green,
            CullFlag::None,
        ];
        let mut drop_target: Option<(PathBuf, CullFlag)> = None;
        let mut delete_target: Option<PathBuf> = None;
        for flag in groups {
            let paths: Vec<PathBuf> = self
                .files
                .iter()
                .filter(|path| self.flags.get(*path).copied().unwrap_or(CullFlag::None) == flag)
                .cloned()
                .collect();
            let header = match flag {
                CullFlag::Red => format!("Red ({}) — drop here to flag red", paths.len()),
                CullFlag::Yellow => {
                    format!("Yellow ({}) — drop here to flag yellow", paths.len())
                }
                CullFlag::Green => {
                    format!("Green ({}) — drop here to flag green", paths.len())
                }
                CullFlag::None => {
                    format!("Unflagged ({}) — drop here to clear", paths.len())
                }
            };
            let header_response = ui.colored_label(flag_color(flag), header);
            let group_rect = ui
                .horizontal_wrapped(|ui| {
                    for path in &paths {
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(FILM_EDGE, FILM_EDGE),
                            egui::Sense::click_and_drag(),
                        );
                        let painter = ui.painter();
                        painter.rect_filled(rect, 2.0, ui.visuals().widgets.inactive.bg_fill);
                        if let Some(Some(texture)) = thumbs.get(path) {
                            let size = texture.size_vec2();
                            if size.x > 0.0 && size.y > 0.0 {
                                let scale = (FILM_EDGE / size.x).min(FILM_EDGE / size.y);
                                painter.image(
                                    texture.id(),
                                    egui::Rect::from_center_size(
                                        rect.center(),
                                        egui::vec2(size.x * scale, size.y * scale),
                                    ),
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    egui::Color32::WHITE,
                                );
                            }
                        }
                        painter.rect_stroke(
                            rect,
                            2.0,
                            egui::Stroke::new(2.0, flag_color(flag)),
                            egui::StrokeKind::Middle,
                        );
                        if response.drag_started() {
                            self.drag_flag = Some(flag);
                            egui::DragAndDrop::set_payload(ui.ctx(), path.clone());
                        }
                        if response.clicked() {
                            if let Some(position) = self.files.iter().position(|file| file == path)
                            {
                                self.go_to(position);
                                self.summary = false;
                            }
                        }
                        ui.vertical(|ui| {
                            let name = path
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            ui.label(egui::RichText::new(name).small());
                            if ui.small_button("Delete").clicked() {
                                delete_target = Some(path.clone());
                            }
                        });
                    }
                })
                .response
                .rect;
            let payload: Option<PathBuf> =
                egui::DragAndDrop::payload::<PathBuf>(ui.ctx()).map(|data| (*data).clone());
            let hovered = payload.is_some()
                && (header_response.hovered() || ui.rect_contains_pointer(group_rect));
            if hovered {
                ui.painter().rect_stroke(
                    group_rect.expand(4.0),
                    4.0,
                    egui::Stroke::new(2.0, flag_color(flag)),
                    egui::StrokeKind::Middle,
                );
            }
            if let Some(payload) = payload {
                if ui.input(|input| input.pointer.any_released())
                    && (header_response.hovered() || ui.rect_contains_pointer(group_rect))
                {
                    drop_target = Some((payload, flag));
                }
            }
        }
        if egui::DragAndDrop::payload::<PathBuf>(ui.ctx()).is_some()
            && ui.input(|input| input.pointer.any_released())
        {
            egui::DragAndDrop::clear_payload(ui.ctx());
            self.drag_flag = None;
        }
        if let Some((path, flag)) = drop_target {
            self.flags.insert(path.clone(), flag);
            persist_flag(&path, flag);
            egui::DragAndDrop::clear_payload(ui.ctx());
            self.drag_flag = None;
            action = CullDialogAction::Flagged(path, flag);
        }
        if let Some(path) = delete_target {
            match trash::delete(&path) {
                Ok(()) => {
                    self.files.retain(|file| file != &path);
                    self.flags.remove(&path);
                    if self.index >= self.files.len() {
                        self.index = self.files.len().saturating_sub(1);
                    }
                    self.reset_view();
                    action = CullDialogAction::Deleted(path);
                }
                Err(error) => {
                    action = CullDialogAction::DeleteFailed(error.to_string());
                }
            }
        }
        action
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CullDialogAction {
    Open,
    Flagged(PathBuf, CullFlag),
    Deleted(PathBuf),
    DeleteFailed(String),
    Close,
}

#[derive(Default)]
struct ImageAction {
    flag: Option<(PathBuf, CullFlag)>,
}

fn flag_color(flag: CullFlag) -> egui::Color32 {
    match flag {
        CullFlag::Red => egui::Color32::from_rgb(220, 60, 60),
        CullFlag::Yellow => egui::Color32::from_rgb(220, 180, 40),
        CullFlag::Green => egui::Color32::from_rgb(70, 170, 80),
        CullFlag::None => egui::Color32::GRAY,
    }
}

fn persist_flag(path: &Path, flag: CullFlag) {
    let (mut sidecar, _) =
        sidecar::read_for_image(path).unwrap_or((sidecar::ImageSidecar::new(), false));
    sidecar.set_cull_flag(flag);
    if let Err(error) = sidecar::write_sidecar(&sidecar::sidecar_path(path), &sidecar) {
        eprintln!(
            "[lowlab] cull flag not saved for {}: {error}",
            path.display()
        );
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
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn setting_a_flag_advances_but_clearing_stays_on_the_image() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let folder = std::env::temp_dir().join(format!("lowlab-cull-advance-{suffix}"));
        if let Err(error) = std::fs::create_dir_all(&folder) {
            panic!("test setup failed: {error}");
        }
        let first = folder.join("first.jpg");
        let second = folder.join("second.jpg");
        let mut dialog = CullDialog::new(vec![first.clone(), second.clone()], HashMap::new());

        assert_eq!(
            dialog.set_current_flag(CullFlag::Red),
            Some((first, CullFlag::Red))
        );
        assert_eq!(dialog.current_path(), Some(&second));
        assert_eq!(
            dialog.set_current_flag(CullFlag::None),
            Some((second.clone(), CullFlag::None))
        );
        assert_eq!(dialog.current_path(), Some(&second));

        drop(dialog);
        if let Err(error) = std::fs::remove_dir_all(&folder) {
            panic!("test cleanup failed: {error}");
        }
    }
}
