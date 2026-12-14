//! Embedded Cull workspace: single-image review with red/yellow/green flags,
//! clickable filmstrip, wheel zoom, keyboard shortcuts, and a grouped-by-flag
//! summary screen with drag-and-drop re-flagging, OS-trash deletion, and
//! forward handoff to Develop.
//!
//! Pure UI + stage-local preview worker (`lowlab-cull-preview`). Dropping
//! `CullWorkspace` on stage switch immediately stops the preview worker and
//! releases the preview GPU texture (AGENTS.md memory rules).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

use eframe::egui;

use crate::core::loader;
use crate::core::pipeline_bridge::render_cull_preview;
use crate::core::sidecar::CullFlag;
use crate::ui::icons::{self, Chevron};
use crate::ui::working_set_chip::{self, WorkingSetChipAction, WorkingSetSummary};

const MIN_ZOOM: f32 = 1.0;
const MAX_ZOOM: f32 = 8.0;
const FILM_EDGE: f32 = 72.0;
const SUMMARY_THUMB_EDGE: f32 = 156.0;
const SUMMARY_LABEL_HEIGHT: f32 = 18.0;
const SUMMARY_CARD_SPACING: f32 = 10.0;
const SUMMARY_EMPTY_DROP_HEIGHT: f32 = 48.0;
const SUMMARY_DRAG_PREVIEW_EDGE: f32 = 104.0;
const SUMMARY_FOOTER_HEIGHT: f32 = 44.0;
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

/// Commands emitted by the embedded Cull workspace on a frame.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CullOutcome {
    pub flagged: Vec<(PathBuf, CullFlag)>,
    pub trash_requested: Vec<PathBuf>,
    pub clear_filters: bool,
    pub handoff_to_gps: bool,
}

pub struct CullWorkspace {
    /// Session-frozen file list so flagging under `Flag: Unflagged` never
    /// removes photos mid-review or mid-summary.
    files: Vec<PathBuf>,
    index: usize,
    flags: HashMap<PathBuf, CullFlag>,
    /// Paths explicitly flagged by the user during this Cull pass so async
    /// `ThumbWorker` metadata scans never overwrite fresh user decisions.
    user_modified_flags: HashSet<PathBuf>,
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

impl CullWorkspace {
    pub fn new(
        files: Vec<PathBuf>,
        flags: HashMap<PathBuf, CullFlag>,
        pending_deletes: HashSet<PathBuf>,
        ctx: egui::Context,
    ) -> Self {
        let (requests_tx, requests_rx) = mpsc::channel();
        let (results_tx, results_rx) = mpsc::channel();
        let wake_ctx = ctx;
        thread::Builder::new()
            .name("lowlab-cull-preview".to_string())
            .spawn(move || {
                cull_preview_loop(requests_rx, results_tx, move || {
                    wake_ctx.request_repaint();
                });
            })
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
            user_modified_flags: HashSet::new(),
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

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Focuses `path` inside the active Cull pass (exiting Summary to Review
    /// when needed). Returns `false` when `path` is not part of this pass.
    pub fn select_path(&mut self, path: &Path) -> bool {
        let Some(pos) = self.files.iter().position(|file| file.as_path() == path) else {
            return false;
        };
        self.summary = false;
        self.go_to(pos);
        true
    }

    pub fn has_pending_deletes(&self) -> bool {
        !self.pending_deletes.is_empty()
    }

    pub fn is_loading_preview(&self) -> bool {
        !self.summary
            && self.current_path().is_some()
            && self.preview_texture.is_none()
            && !self.preview_failed
    }

    /// Populates initial flags discovered asynchronously by Library's
    /// `ThumbWorker` without overwriting flags the user changed in this pass.
    pub fn sync_scanned_flags(&mut self, lookup: impl Fn(&Path) -> Option<CullFlag>) {
        for path in &self.files {
            if self.user_modified_flags.contains(path) {
                continue;
            }
            if let Some(flag) = lookup(path) {
                self.flags.insert(path.clone(), flag);
            }
        }
    }

    /// Replaces the session file list when the user explicitly clicks
    /// `[× Clear]` on the Working Set chip inside Cull, keeping the active
    /// photo and `Review | Summary` mode intact.
    pub fn replace_working_set(
        &mut self,
        files: Vec<PathBuf>,
        flags: HashMap<PathBuf, CullFlag>,
    ) {
        let current_before = self.files.get(self.index).cloned();
        let file_set: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
        self.selected.retain(|path| file_set.contains(path.as_path()));
        self.pending_deletes
            .retain(|path| file_set.contains(path.as_path()));
        self.user_modified_flags
            .retain(|path| file_set.contains(path.as_path()));
        self.files = files;
        self.flags = flags;
        if let Some(previous) = current_before {
            if let Some(pos) = self.files.iter().position(|file| file == &previous) {
                self.index = pos;
            } else {
                self.index = self.index.min(self.files.len().saturating_sub(1));
            }
        } else {
            self.index = 0;
        }
        if self.current_path() != self.preview_path.as_ref() {
            self.reset_view();
        }
    }

    pub fn on_trash_result(&mut self, path: &Path, result: &Result<(), String>) {
        self.pending_deletes.remove(path);
        if result.is_ok() {
            self.apply_deleted_paths(&[path.to_path_buf()]);
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        thumbs: &HashMap<PathBuf, Option<egui::TextureHandle>>,
        working_set: &WorkingSetSummary,
        modal_open: bool,
        has_gps: impl Fn(&Path) -> bool,
    ) -> CullOutcome {
        let ctx = ui.ctx().clone();
        self.drain_previews(&ctx);
        let mut outcome = CullOutcome::default();

        if !self.summary {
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
        }

        self.show_top_bar(ui, working_set, &mut outcome);
        ui.separator();

        if self.summary {
            self.show_summary(&ctx, ui, thumbs, modal_open, &mut outcome);
        } else {
            let was_summary = self.summary;
            self.show_review(&ctx, ui, thumbs, modal_open, &has_gps, &mut outcome);
            if self.summary && !was_summary {
                ctx.request_repaint();
            }
        }
        outcome
    }

    fn show_top_bar(
        &mut self,
        ui: &mut egui::Ui,
        working_set: &WorkingSetSummary,
        outcome: &mut CullOutcome,
    ) {
        ui.horizontal(|ui| {
            ui.set_min_height(26.0);
            if mode_toggle_button(ui, "Review", !self.summary, "Single-photo review") {
                self.summary = false;
            }
            if mode_toggle_button(
                ui,
                "Summary",
                self.summary,
                "Grouped flag overview and trash review",
            ) {
                self.summary = true;
            }

            ui.separator();

            if self.summary {
                if !self.pending_deletes.is_empty() {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(format!(
                            "Moving {} to trash…",
                            self.pending_deletes.len()
                        ))
                        .weak(),
                    );
                } else {
                    let surviving = self
                        .files
                        .iter()
                        .filter(|path| !self.pending_deletes.contains(*path))
                        .count();
                    let noun = if surviving == 1 { "photo" } else { "photos" };
                    ui.label(egui::RichText::new(format!("{surviving} {noun} in pass")).weak());
                }
            } else if let Some(path) = self.current_path() {
                let title = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.label(
                    egui::RichText::new(format!(
                        "{title} ({}/{})",
                        self.index + 1,
                        self.files.len()
                    ))
                    .strong(),
                );
                if icons::zoom_reset_button(ui).clicked() {
                    self.reset_zoom();
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if matches!(
                    working_set_chip::show_chip(ui, working_set),
                    Some(WorkingSetChipAction::ClearFilters)
                ) {
                    outcome.clear_filters = true;
                }
            });
        });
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
        self.user_modified_flags.insert(path.clone());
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
        modal_open: bool,
        has_gps: &impl Fn(&Path) -> bool,
        outcome: &mut CullOutcome,
    ) {
        if self.files.is_empty() {
            ui.label(egui::RichText::new("No images to review.").weak());
            return;
        }

        self.handle_review_keys(ctx, modal_open, outcome);

        // `ui.horizontal` only offers one line of height, so the image area
        // gets an explicit size derived from the space left in the panel.
        let spacing = ui.spacing().item_spacing;
        let image_size = egui::vec2(
            (ui.available_width() - 2.0 * (CHEVRON_WIDTH + spacing.x)).max(1.0),
            (ui.available_height() - REVIEW_CHROME_HEIGHT).max(MIN_IMAGE_HEIGHT),
        );
        ui.horizontal(|ui| {
            let left = icons::chevron_button(ui, Chevron::Left, "Previous image");
            let image_action = self.show_image(ui, image_size, thumbs);
            let right = icons::chevron_button(ui, Chevron::Right, "Next image");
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
        self.show_filmstrip(ui, thumbs, has_gps);
    }

    fn handle_review_keys(
        &mut self,
        ctx: &egui::Context,
        modal_open: bool,
        outcome: &mut CullOutcome,
    ) {
        if modal_open || ctx.egui_wants_keyboard_input() {
            return;
        }
        ctx.input(|input| {
            // Never intercept Ctrl/Cmd/Alt shortcuts (e.g. Ctrl+0..5 stage rail).
            // `Esc` is intentionally a no-op in Review mode.
            if key_pressed_unmodified(input, egui::Key::ArrowLeft) {
                self.navigate(-1);
            }
            if key_pressed_unmodified(input, egui::Key::ArrowRight) {
                self.navigate(1);
            }
            for (key, flag) in [
                (egui::Key::Num0, CullFlag::None),
                (egui::Key::Num1, CullFlag::Red),
                (egui::Key::Num2, CullFlag::Yellow),
                (egui::Key::Num3, CullFlag::Green),
            ] {
                if key_pressed_unmodified(input, key) {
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

    fn show_flags(&mut self, ui: &mut egui::Ui, outcome: &mut CullOutcome) {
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
        has_gps: &impl Fn(&Path) -> bool,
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
                            if has_gps(path) {
                                icons::paint_gps_pin_badge(ui, rect, false);
                            }
                            let stroke = if selected {
                                egui::Stroke::new(2.5, ui.visuals().selection.stroke.color)
                            } else {
                                egui::Stroke::new(2.0, flag_color(flag))
                            };
                            ui.painter()
                                .rect_stroke(rect, 2.0, stroke, egui::StrokeKind::Middle);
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

    fn queue_deletes(&mut self, targets: Vec<PathBuf>, outcome: &mut CullOutcome) {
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
            self.user_modified_flags.remove(path);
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
        modal_open: bool,
        outcome: &mut CullOutcome,
    ) {
        if !modal_open
            && !ctx.egui_wants_keyboard_input()
            && ctx.input(|input| input.key_pressed(egui::Key::Escape))
        {
            self.summary = false;
            ctx.request_repaint();
            return;
        }

        let mut delete_targets: Vec<PathBuf> = Vec::new();
        let selected_count = self
            .selected
            .iter()
            .filter(|path| !self.pending_deletes.contains(*path))
            .count();
        let surviving_count = self
            .files
            .iter()
            .filter(|path| !self.pending_deletes.contains(*path))
            .count();

        // Pinned bottom action bar: Delete selected (left) + highlighted
        // [ GPS → ] handoff (right, per ADR-0001).
        egui::Panel::bottom("cull-summary-footer")
            .exact_size(SUMMARY_FOOTER_HEIGHT)
            .resizable(false)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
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
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Drag thumbnails between groups to re-flag")
                            .weak()
                            .small(),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let tooltip = if surviving_count > 0 {
                            "Continue to GPS with surviving Working Set"
                        } else {
                            "No surviving photos to geotag"
                        };
                        if icons::handoff_button(ui, "GPS", surviving_count > 0, tooltip) {
                            outcome.handoff_to_gps = true;
                        }
                    });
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
                                            delete_targets
                                                .extend(deletable_in_group.iter().cloned());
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
                                                    let is_selected = !is_deleting
                                                        && self.selected.contains(path);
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
                self.user_modified_flags.insert(path.clone());
                outcome.flagged.push((path, flag));
            }
        }
        if !delete_targets.is_empty() {
            self.queue_deletes(delete_targets, outcome);
        }
    }
}

#[derive(Default)]
struct ImageAction {
    flag: Option<(PathBuf, CullFlag)>,
}

fn key_pressed_unmodified(input: &egui::InputState, key: egui::Key) -> bool {
    if input.modifiers.command || input.modifiers.ctrl || input.modifiers.alt {
        return false;
    }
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

fn mode_toggle_button(ui: &mut egui::Ui, label: &str, active: bool, tooltip: &str) -> bool {
    let visuals = ui.visuals();
    let (fill, stroke, text_color) = if active {
        (
            visuals.selection.bg_fill,
            egui::Stroke::new(1.0, visuals.selection.stroke.color),
            visuals.strong_text_color(),
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke,
            visuals.text_color(),
        )
    };
    let prev_pad = ui.spacing().button_padding;
    ui.spacing_mut().button_padding = egui::vec2(10.0, 4.0);
    let resp = ui
        .add(
            egui::Button::new(egui::RichText::new(label).color(text_color).strong())
                .fill(fill)
                .stroke(stroke),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    ui.spacing_mut().button_padding = prev_pad;
    resp.clicked()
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

fn cull_preview_loop<F>(
    requests: mpsc::Receiver<PreviewRequest>,
    results: mpsc::Sender<PreviewResult>,
    on_result: F,
) where
    F: Fn(),
{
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
            on_result();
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

    fn test_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        ctx
    }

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
    fn setting_a_flag_advances_but_clearing_stays_on_the_image() {
        let first = PathBuf::from("first.jpg");
        let second = PathBuf::from("second.jpg");
        let mut ws = CullWorkspace::new(
            vec![first.clone(), second.clone()],
            HashMap::new(),
            HashSet::new(),
            test_ctx(),
        );

        assert_eq!(
            ws.set_current_flag(CullFlag::Red),
            Some((first, CullFlag::Red))
        );
        assert!(!ws.summary);
        assert_eq!(ws.current_path(), Some(&second));
        assert_eq!(
            ws.set_current_flag(CullFlag::None),
            Some((second.clone(), CullFlag::None))
        );
        assert!(!ws.summary);
        assert_eq!(ws.current_path(), Some(&second));
    }

    #[test]
    fn rating_last_image_switches_to_summary() {
        let first = PathBuf::from("first.jpg");
        let second = PathBuf::from("second.jpg");
        let mut ws = CullWorkspace::new(
            vec![first.clone(), second.clone()],
            HashMap::new(),
            HashSet::new(),
            test_ctx(),
        );

        assert_eq!(
            ws.set_current_flag(CullFlag::Green),
            Some((first.clone(), CullFlag::Green))
        );
        assert!(!ws.summary);
        assert_eq!(ws.current_path(), Some(&second));

        assert_eq!(
            ws.set_current_flag(CullFlag::Yellow),
            Some((second, CullFlag::Yellow))
        );
        assert!(ws.summary);

        let mut single = CullWorkspace::new(
            vec![first.clone()],
            HashMap::new(),
            HashSet::new(),
            test_ctx(),
        );
        assert_eq!(
            single.set_current_flag(CullFlag::Red),
            Some((first, CullFlag::Red))
        );
        assert!(single.summary);
    }

    #[test]
    fn embedded_cull_renders_in_central_panel_across_review_and_summary() {
        let ctx = test_ctx();
        let thumbs = HashMap::new();
        let summary_chip = WorkingSetSummary {
            source_label: Some("Iceland".to_string()),
            filter_summary: Some("Unflagged".to_string()),
            visible_count: 2,
            total_count: 10,
            ..WorkingSetSummary::default()
        };
        let mut ws = CullWorkspace::new(
            vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")],
            HashMap::new(),
            HashSet::new(),
            ctx.clone(),
        );

        for (size, in_summary) in [
            (egui::vec2(1000.0, 800.0), false),
            (egui::vec2(1000.0, 800.0), true),
            (egui::vec2(1400.0, 900.0), true),
        ] {
            ws.summary = in_summary;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = ws.show(ui, &thumbs, &summary_chip, false, |_| false);
                });
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn escape_is_noop_in_review_and_returns_to_review_from_summary() {
        let ctx = test_ctx();
        let thumbs = HashMap::new();
        let summary_chip = WorkingSetSummary::default();
        let mut ws = CullWorkspace::new(
            vec![PathBuf::from("a.jpg"), PathBuf::from("b.jpg")],
            HashMap::new(),
            HashSet::new(),
            ctx.clone(),
        );

        let esc_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 800.0),
            )),
            events: vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            ..Default::default()
        };

        // Esc in Review stays in Review with no side effects.
        let mut output = ctx.run_ui(esc_input.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let outcome = ws.show(ui, &thumbs, &summary_chip, false, |_| false);
                assert_eq!(outcome, CullOutcome::default());
            });
        });
        output.textures_delta.clear();
        assert!(!ws.summary);

        // Esc in Summary switches back to Review.
        ws.summary = true;
        let mut output = ctx.run_ui(esc_input.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = ws.show(ui, &thumbs, &summary_chip, false, |_| false);
            });
        });
        output.textures_delta.clear();
        assert!(!ws.summary);

        // Esc is suppressed while a modal is open on top of Summary.
        ws.summary = true;
        let mut output = ctx.run_ui(esc_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = ws.show(ui, &thumbs, &summary_chip, true, |_| false);
            });
        });
        output.textures_delta.clear();
        assert!(ws.summary);
    }

    #[test]
    fn ctrl_shortcuts_do_not_trigger_cull_flagging() {
        let ctx = test_ctx();
        let thumbs = HashMap::new();
        let summary_chip = WorkingSetSummary::default();
        let a = PathBuf::from("a.jpg");
        let b = PathBuf::from("b.jpg");
        let mut ws = CullWorkspace::new(
            vec![a.clone(), b.clone()],
            HashMap::new(),
            HashSet::new(),
            ctx.clone(),
        );

        let cmd_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 800.0),
            )),
            events: vec![key_event(egui::Key::Num1, egui::Modifiers::COMMAND)],
            ..Default::default()
        };

        let mut outcome = CullOutcome::default();
        let mut output = ctx.run_ui(cmd_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                outcome = ws.show(ui, &thumbs, &summary_chip, false, |_| false);
            });
        });
        output.textures_delta.clear();
        assert!(outcome.flagged.is_empty());
        assert_eq!(ws.current_path(), Some(&a));
        assert_eq!(ws.current_flag(), CullFlag::None);

        // Plain `1` without modifiers still flags Red and advances to `b`.
        let plain_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 800.0),
            )),
            events: vec![key_event(egui::Key::Num1, egui::Modifiers::NONE)],
            ..Default::default()
        };
        let mut output = ctx.run_ui(plain_input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                outcome = ws.show(ui, &thumbs, &summary_chip, false, |_| false);
            });
        });
        output.textures_delta.clear();
        assert_eq!(outcome.flagged, vec![(a, CullFlag::Red)]);
        assert_eq!(ws.current_path(), Some(&b));
    }

    #[test]
    fn session_frozen_files_and_scanned_flag_sync_preserve_user_edits() {
        let a = PathBuf::from("a.jpg");
        let b = PathBuf::from("b.jpg");
        let mut ws = CullWorkspace::new(
            vec![a.clone(), b.clone()],
            HashMap::new(),
            HashSet::new(),
            test_ctx(),
        );

        // User flags `a` Red; frozen file list still holds both files.
        assert_eq!(ws.set_current_flag(CullFlag::Red), Some((a.clone(), CullFlag::Red)));
        assert_eq!(ws.files, vec![a.clone(), b.clone()]);

        // Late metadata scan arrives with `a = None`, `b = Green`: `a` keeps
        // user's Red while untouched `b` picks up Green.
        ws.sync_scanned_flags(|path| {
            if path == a {
                Some(CullFlag::None)
            } else if path == b {
                Some(CullFlag::Green)
            } else {
                None
            }
        });
        assert_eq!(ws.flags.get(&a), Some(&CullFlag::Red));
        assert_eq!(ws.flags.get(&b), Some(&CullFlag::Green));
    }

    #[test]
    fn replace_working_set_keeps_active_file_when_present() {
        let a = PathBuf::from("a.jpg");
        let b = PathBuf::from("b.jpg");
        let c = PathBuf::from("c.jpg");
        let mut ws = CullWorkspace::new(
            vec![b.clone(), c.clone()],
            HashMap::new(),
            HashSet::new(),
            test_ctx(),
        );
        ws.index = 1; // currently on `c`
        ws.summary = true;

        let mut expanded_flags = HashMap::new();
        expanded_flags.insert(a.clone(), CullFlag::Green);
        expanded_flags.insert(b.clone(), CullFlag::None);
        expanded_flags.insert(c.clone(), CullFlag::Yellow);

        ws.replace_working_set(vec![a.clone(), b.clone(), c.clone()], expanded_flags);
        assert_eq!(ws.current_path(), Some(&c));
        assert_eq!(ws.index, 2);
        assert!(ws.summary);
        assert_eq!(ws.flags.get(&a), Some(&CullFlag::Green));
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

        let mut ws = CullWorkspace::new(
            vec![a.clone(), b.clone(), c.clone()],
            flags,
            HashSet::new(),
            test_ctx(),
        );
        ws.index = 2;

        ws.toggle_selected(&a);
        ws.toggle_selected(&b);
        assert!(ws.selected.contains(&a));
        assert!(ws.selected.contains(&b));

        let mut outcome = CullOutcome::default();
        ws.queue_deletes(vec![b.clone(), b.clone(), c.clone()], &mut outcome);
        assert_eq!(outcome.trash_requested, vec![b.clone(), c.clone()]);
        assert!(ws.pending_deletes.contains(&b));
        assert!(ws.pending_deletes.contains(&c));
        assert!(!ws.selected.contains(&b));
        assert!(ws.selected.contains(&a));

        let mut second = CullOutcome::default();
        ws.queue_deletes(vec![b.clone()], &mut second);
        assert!(second.trash_requested.is_empty());

        ws.on_trash_result(&b, &Ok(()));
        assert!(!ws.pending_deletes.contains(&b));
        assert_eq!(ws.files, vec![a.clone(), c.clone()]);
        assert!(!ws.flags.contains_key(&b));
        assert_eq!(ws.index, 1);

        ws.on_trash_result(&c, &Err("permission denied".to_string()));
        assert!(!ws.pending_deletes.contains(&c));
        assert_eq!(ws.files, vec![a.clone(), c.clone()]);
        assert_eq!(ws.flags.get(&c), Some(&CullFlag::Green));
        assert_eq!(ws.flags.get(&a), Some(&CullFlag::Red));
    }

    #[test]
    fn select_path_focuses_matching_file_and_exits_summary() {
        let a = PathBuf::from("a.jpg");
        let b = PathBuf::from("b.jpg");
        let missing = PathBuf::from("other.jpg");
        let mut ws = CullWorkspace::new(
            vec![a.clone(), b.clone()],
            HashMap::new(),
            HashSet::new(),
            test_ctx(),
        );
        ws.summary = true;

        assert!(!ws.select_path(&missing));
        assert!(ws.summary);
        assert_eq!(ws.current_path(), Some(&a));

        assert!(ws.select_path(&b));
        assert!(!ws.summary);
        assert_eq!(ws.current_path(), Some(&b));
    }
}
