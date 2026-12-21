//! Modal preview & merge dialog for HDR and Focus Stacking.
//!
//! Pure presentation (AGENTS.md): owns ephemeral preview texture and widget
//! state, sends latest-wins preview requests to [`StackPreviewWorker`], and
//! emits [`StackDialogAction::StartMerge`] so `LowLabApp` launches the
//! non-blocking full-resolution [`StackJobHandle`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;

use crate::core::dng::DngBitDepth;
use crate::core::stack_worker::{
    self, StackFrameSummary, StackJobRequest, StackMode, StackOptions, StackPreviewUpdate,
    StackPreviewView, StackPreviewWorker,
};
use crate::pipeline::{DeghostStrength, FocusSmoothness};

/// Command emitted by the Stack modal to `LowLabApp`.
#[derive(Clone, Debug)]
pub enum StackDialogAction {
    StartMerge(Box<StackJobRequest>),
}

/// Ephemeral UI state for the open Stack modal (dropped when closed).
#[derive(Default)]
pub struct StackDialogState {
    open: bool,
    source_paths: Vec<PathBuf>,
    skipped_non_raw: usize,
    output_dir: PathBuf,
    output_filename: String,
    filename_user_edited: bool,
    bit_depth: DngBitDepth,
    group_with_sources: bool,
    open_in_develop: bool,
    options: StackOptions,
    frames: Vec<StackFrameSummary>,
    worker: Option<StackPreviewWorker>,
    preview_generation: u64,
    preview_texture: Option<egui::TextureHandle>,
    preview_size: [usize; 2],
    decoding_status: Option<(usize, usize, String)>,
    rendering_preview: bool,
    last_render_time: Option<Duration>,
    warning: Option<String>,
    error: Option<String>,
    /// Interactive preview zoom: `false` = Fit, `true` = 100% (1:1).
    zoom_100: bool,
    pan_offset: egui::Vec2,
}

impl Default for StackOptions {
    fn default() -> Self {
        Self::for_mode(StackMode::Hdr, 0)
    }
}

impl StackDialogState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the modal for `raw_paths` (must contain >= 2 RAW/DNG paths) and
    /// immediately starts background preview decoding.
    pub fn open(
        &mut self,
        mode: StackMode,
        raw_paths: Vec<PathBuf>,
        skipped_non_raw: usize,
        ctx: &egui::Context,
    ) {
        self.close();
        if raw_paths.len() < 2 {
            return;
        }
        let output_dir = raw_paths[0]
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = stack_worker::suggest_stack_output_name(&raw_paths[0], mode);
        let options = StackOptions::for_mode(mode, raw_paths.len());

        let wake_ctx = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || wake_ctx.request_repaint());

        match StackPreviewWorker::spawn(raw_paths.clone(), options.clone(), Some(wake)) {
            Ok(worker) => {
                self.open = true;
                self.source_paths = raw_paths;
                self.skipped_non_raw = skipped_non_raw;
                self.output_dir = output_dir;
                self.output_filename = suggested;
                self.filename_user_edited = false;
                self.bit_depth = DngBitDepth::Float16;
                self.group_with_sources = true;
                self.open_in_develop = true;
                self.options = options;
                self.frames.clear();
                self.worker = Some(worker);
                self.preview_generation = 0;
                self.preview_texture = None;
                self.preview_size = [0, 0];
                self.decoding_status = Some((0, self.source_paths.len(), String::new()));
                self.rendering_preview = true;
                self.last_render_time = None;
                self.warning = None;
                self.error = None;
                self.zoom_100 = false;
                self.pan_offset = egui::Vec2::ZERO;
            }
            Err(err) => {
                self.open = true;
                self.error = Some(format!("Failed to start stack preview worker: {err}"));
            }
        }
    }

    /// Closes the modal and immediately releases worker & GPU texture memory.
    pub fn close(&mut self) {
        self.open = false;
        self.worker = None;
        self.preview_texture = None;
        self.preview_size = [0, 0];
        self.frames.clear();
        self.source_paths.clear();
        self.decoding_status = None;
        self.rendering_preview = false;
        self.warning = None;
        self.error = None;
    }

    /// Non-blocking poll of the background preview worker; uploads preview
    /// texture only when a fresh frame arrives.
    pub fn poll_worker(&mut self, ctx: &egui::Context) {
        let Some(updates) = self.worker.as_ref().map(StackPreviewWorker::drain_updates) else {
            return;
        };
        for update in updates {
            match update {
                StackPreviewUpdate::Decoding {
                    done,
                    total,
                    current_name,
                } => {
                    self.decoding_status = Some((done, total, current_name));
                    ctx.request_repaint();
                }
                StackPreviewUpdate::FramesReady {
                    frames,
                    default_ref_idx,
                    warning,
                } => {
                    self.decoding_status = None;
                    self.frames = frames;
                    self.options.reference_idx = default_ref_idx;
                    self.warning = warning;
                    ctx.request_repaint();
                }
                StackPreviewUpdate::PreviewReady {
                    generation,
                    rgb8,
                    size,
                    elapsed,
                    warning,
                } => {
                    if generation == self.preview_generation || self.preview_texture.is_none() {
                        let color_image = egui::ColorImage::from_rgb(size, &rgb8);
                        if let Some(tex) = self.preview_texture.as_mut() {
                            tex.set(color_image, egui::TextureOptions::LINEAR);
                        } else {
                            self.preview_texture = Some(ctx.load_texture(
                                "lowlab-stack-preview",
                                color_image,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                        self.preview_size = size;
                        self.last_render_time = Some(elapsed);
                        self.rendering_preview = false;
                        self.warning = warning;
                        self.error = None;
                        ctx.request_repaint();
                    }
                }
                StackPreviewUpdate::Failed(msg) => {
                    self.decoding_status = None;
                    self.rendering_preview = false;
                    self.error = Some(msg);
                    ctx.request_repaint();
                }
            }
        }
    }

    fn dispatch_preview_render(&mut self) {
        if self.options.included_count() < 2 {
            return;
        }
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.rendering_preview = true;
        if let Some(worker) = self.worker.as_ref() {
            worker.request_render(self.preview_generation, self.options.clone());
        }
    }
}

/// Renders the Stack modal dialog if open.
pub fn show(ctx: &egui::Context, state: &mut StackDialogState) -> Option<StackDialogAction> {
    if !state.open {
        return None;
    }

    let screen = ctx.content_rect();
    let modal_w = (screen.width() * 0.86).clamp(700.0, 1360.0);
    let modal_h = (screen.height() * 0.86).clamp(520.0, 920.0);

    let mut action: Option<StackDialogAction> = None;
    let mut should_close = false;
    let mut options_changed = false;

    let modal = egui::Modal::new(egui::Id::new("lowlab-stack-modal")).show(ctx, |ui| {
        ui.set_width(modal_w);
        ui.set_height(modal_h);

        // --------------------------------------------------------------------
        // Header bar: Title, HDR | Focus switcher, source count, close button.
        // --------------------------------------------------------------------
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Image Stack").size(16.0).strong());
            ui.add_space(10.0);
            for mode in [StackMode::Hdr, StackMode::Focus] {
                let selected = state.options.mode == mode;
                if ui
                    .selectable_label(selected, egui::RichText::new(mode.title()).size(13.0))
                    .clicked()
                    && !selected
                {
                    state.options.mode = mode;
                    state.options.preview_auto_tone = mode == StackMode::Hdr;
                    if !state.filename_user_edited {
                        if let Some(first) = state.source_paths.first() {
                            state.output_filename =
                                stack_worker::suggest_stack_output_name(first, mode);
                        }
                    }
                    options_changed = true;
                }
            }
            ui.add_space(8.0);
            let count_text = if state.skipped_non_raw > 0 {
                format!(
                    "{} RAWs ({} non-RAW skipped)",
                    state.source_paths.len(),
                    state.skipped_non_raw
                )
            } else {
                format!("{} RAW images", state.source_paths.len())
            };
            ui.label(egui::RichText::new(count_text).weak().small());

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("×").on_hover_text("Close (Esc)").clicked() {
                    should_close = true;
                }
            });
        });

        ui.add_space(4.0);
        ui.separator();
        ui.add_space(6.0);

        // --------------------------------------------------------------------
        // Main 2-column body (left preview viewport, right controls panel).
        // --------------------------------------------------------------------
        let footer_h = 40.0;
        let body_h = (ui.available_height() - footer_h).max(260.0);
        let right_w = 310.0_f32.min((modal_w * 0.34).max(260.0));
        let left_w = (ui.available_width() - right_w - 14.0).max(280.0);

        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), body_h),
            egui::Layout::left_to_right(egui::Align::Min),
            |ui| {
                // Left column: View toolbar + Preview viewport.
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, body_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        // View mode & Zoom toolbar.
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("View:").weak().small());
                            if ui
                                .selectable_label(
                                    state.options.view == StackPreviewView::Result,
                                    "Result",
                                )
                                .clicked()
                                && state.options.view != StackPreviewView::Result
                            {
                                state.options.view = StackPreviewView::Result;
                                options_changed = true;
                            }
                            let is_source = matches!(state.options.view, StackPreviewView::Source(_));
                            if ui
                                .selectable_label(is_source, "Source")
                                .on_hover_text("Inspect the reference or clicked source frame")
                                .clicked()
                                && !is_source
                            {
                                state.options.view =
                                    StackPreviewView::Source(state.options.reference_idx);
                                options_changed = true;
                            }
                            let diag_label = match state.options.mode {
                                StackMode::Hdr => "Ghost Mask",
                                StackMode::Focus => "Depth Map",
                            };
                            if ui
                                .selectable_label(
                                    state.options.view == StackPreviewView::Diagnostic,
                                    diag_label,
                                )
                                .clicked()
                                && state.options.view != StackPreviewView::Diagnostic
                            {
                                state.options.view = StackPreviewView::Diagnostic;
                                options_changed = true;
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .selectable_label(state.zoom_100, "100%")
                                        .on_hover_text("Inspect 1:1 preview pixels (drag to pan)")
                                        .clicked()
                                    {
                                        state.zoom_100 = true;
                                    }
                                    if ui
                                        .selectable_label(!state.zoom_100, "Fit")
                                        .on_hover_text("Fit preview to viewport")
                                        .clicked()
                                    {
                                        state.zoom_100 = false;
                                        state.pan_offset = egui::Vec2::ZERO;
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);

                        let vp_size = egui::vec2(left_w, (ui.available_height()).max(180.0));
                        show_preview_viewport(ui, state, vp_size);
                    },
                );

                ui.add_space(10.0);

                // Right column: Source Frames, Mode Options, Output Settings.
                ui.allocate_ui_with_layout(
                    egui::vec2(right_w, body_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("stack-dialog-controls")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                options_changed |= show_source_frames_section(ui, state);
                                ui.add_space(8.0);
                                ui.separator();
                                ui.add_space(6.0);
                                options_changed |= show_mode_options_section(ui, state);
                                ui.add_space(8.0);
                                ui.separator();
                                ui.add_space(6.0);
                                show_output_section(ui, state);
                            });
                    },
                );
            },
        );

        // --------------------------------------------------------------------
        // Footer bar: Status / warnings + Cancel / Merge & Save DNG.
        // --------------------------------------------------------------------
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        let filename_validation = stack_worker::normalize_dng_filename(&state.output_filename);
        let can_merge = state.decoding_status.is_none()
            && state.error.is_none()
            && state.options.included_count() >= 2
            && !state.frames.is_empty()
            && filename_validation.is_ok();

        ui.horizontal(|ui| {
            if let Some(err) = state.error.as_deref() {
                ui.colored_label(egui::Color32::LIGHT_RED, err);
            } else if let Err(ref msg) = filename_validation {
                ui.colored_label(egui::Color32::LIGHT_RED, msg);
            } else if let Some((done, total, ref name)) = state.decoding_status {
                ui.spinner();
                ui.label(
                    egui::RichText::new(format!("Decoding {}/{total}: {name}", done + 1))
                        .weak()
                        .small(),
                );
            } else if state.rendering_preview {
                ui.spinner();
                ui.label(egui::RichText::new("Updating preview…").weak().small());
            } else if let Some(warn) = state.warning.as_deref() {
                ui.colored_label(egui::Color32::from_rgb(230, 190, 70), warn);
            } else if let Some(elapsed) = state.last_render_time {
                ui.label(
                    egui::RichText::new(format!("Preview ready ({} ms)", elapsed.as_millis()))
                        .weak()
                        .small(),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let merge_btn = egui::Button::new(
                    egui::RichText::new("Merge & Save DNG").strong(),
                );
                if ui
                    .add_enabled(can_merge, merge_btn)
                    .on_hover_text(
                        "Run full-resolution merge in the background and save floating-point Linear DNG",
                    )
                    .clicked()
                {
                    if let Ok(filename) = filename_validation {
                        let mut active_paths = Vec::new();
                        let mut mapped_ref = 0usize;
                        for (i, path) in state.source_paths.iter().enumerate() {
                            if state.options.included.get(i).copied().unwrap_or(true) {
                                if i == state.options.reference_idx {
                                    mapped_ref = active_paths.len();
                                }
                                active_paths.push(path.clone());
                            }
                        }
                        if active_paths.len() >= 2 {
                            action = Some(StackDialogAction::StartMerge(Box::new(
                                StackJobRequest {
                                    mode: state.options.mode,
                                    source_paths: active_paths,
                                    reference_idx: mapped_ref,
                                    auto_align: state.options.auto_align,
                                    auto_crop: state.options.auto_crop,
                                    deghost: state.options.deghost,
                                    focus_smoothness: state.options.focus_smoothness,
                                    output_path: state.output_dir.join(filename),
                                    bit_depth: state.bit_depth,
                                    group_with_sources: state.group_with_sources,
                                    open_in_develop: state.open_in_develop,
                                },
                            )));
                            should_close = true;
                        }
                    }
                }
                if ui.button("Cancel").clicked() {
                    should_close = true;
                }
            });
        });
    });

    if options_changed && state.decoding_status.is_none() && !state.frames.is_empty() {
        state.dispatch_preview_render();
    }

    if should_close || modal.should_close() {
        state.close();
    }

    action
}

fn show_preview_viewport(ui: &mut egui::Ui, state: &mut StackDialogState, size: egui::Vec2) {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 4.0, egui::Color32::from_rgb(20, 20, 24));

    if let Some(tex) = state.preview_texture.as_ref() {
        let tex_size = tex.size_vec2();
        let draw_size = if state.zoom_100 {
            tex_size
        } else {
            let scale = (rect.width() / tex_size.x.max(1.0))
                .min(rect.height() / tex_size.y.max(1.0))
                .min(1.0);
            tex_size * scale
        };

        if state.zoom_100 && response.dragged() {
            state.pan_offset += response.drag_delta();
        }
        if response.double_clicked() {
            state.zoom_100 = !state.zoom_100;
            if !state.zoom_100 {
                state.pan_offset = egui::Vec2::ZERO;
            }
        }
        let max_pan_x = ((draw_size.x - rect.width()) * 0.5).max(0.0);
        let max_pan_y = ((draw_size.y - rect.height()) * 0.5).max(0.0);
        state.pan_offset.x = state.pan_offset.x.clamp(-max_pan_x, max_pan_x);
        state.pan_offset.y = state.pan_offset.y.clamp(-max_pan_y, max_pan_y);

        let img_rect = egui::Rect::from_center_size(rect.center() + state.pan_offset, draw_size);
        painter.image(
            tex.id(),
            img_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    } else if state.error.is_none() {
        ui.put(rect, egui::Spinner::new().size(28.0));
    }

    painter.rect_stroke(
        rect,
        4.0,
        ui.visuals().widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
}

fn show_source_frames_section(ui: &mut egui::Ui, state: &mut StackDialogState) -> bool {
    let mut changed = false;
    let active_count = state.options.included_count();
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!("Source Frames ({active_count}/{})", state.source_paths.len()))
                .size(13.5)
                .strong(),
        );
    });
    ui.add_space(4.0);

    if state.frames.is_empty() {
        ui.label(egui::RichText::new("Loading source frames…").weak().small());
        return false;
    }

    let ref_idx = state.options.reference_idx;
    let mode = state.options.mode;
    egui::ScrollArea::vertical()
        .id_salt("stack-source-frames-list")
        .max_height(155.0)
        .show(ui, |ui| {
            for (i, frame) in state.frames.iter().enumerate() {
                let mut included = state.options.included.get(i).copied().unwrap_or(true);
                let is_ref = i == ref_idx;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui
                        .checkbox(&mut included, "")
                        .on_hover_text("Include this frame in the stack")
                        .changed()
                    {
                        if let Some(slot) = state.options.included.get_mut(i) {
                            *slot = included;
                            changed = true;
                        }
                    }

                    let star = if is_ref { "★" } else { "☆" };
                    let star_color = if is_ref {
                        egui::Color32::from_rgb(0xE0, 0xB4, 0x00)
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new(star).color(star_color))
                                .frame(false),
                        )
                        .on_hover_text("Set as alignment & deghosting reference frame")
                        .clicked()
                        && !is_ref
                    {
                        state.options.reference_idx = i;
                        if let Some(slot) = state.options.included.get_mut(i) {
                            *slot = true;
                        }
                        changed = true;
                    }

                    let viewing_this = state.options.view == StackPreviewView::Source(i);
                    let name_resp = ui
                        .add(
                            egui::Label::new(
                                egui::RichText::new(&frame.file_name)
                                    .size(12.0)
                                    .strong()
                                    .color(if viewing_this {
                                        ui.visuals().selection.stroke.color
                                    } else if included {
                                        ui.visuals().text_color()
                                    } else {
                                        ui.visuals().weak_text_color()
                                    }),
                            )
                            .truncate()
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_text(&frame.tooltip);
                    if name_resp.clicked() {
                        state.options.view = StackPreviewView::Source(i);
                        changed = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let badge = match mode {
                            StackMode::Hdr => frame
                                .rel_ev
                                .map(|ev| format!("{ev:+.1} EV"))
                                .unwrap_or_else(|| "—".to_string()),
                            StackMode::Focus => frame
                                .focus_distance
                                .map(|d| format!("{d:.2} m"))
                                .unwrap_or_else(|| format!("#{}", i + 1)),
                        };
                        ui.label(egui::RichText::new(badge).size(11.0).weak());
                    });
                });
            }
        });

    if active_count < 2 {
        ui.colored_label(
            egui::Color32::LIGHT_RED,
            "Select at least 2 frames to merge.",
        );
    }

    changed
}

fn show_mode_options_section(ui: &mut egui::Ui, state: &mut StackDialogState) -> bool {
    let mut changed = false;

    let heading = match state.options.mode {
        StackMode::Hdr => "HDR Options",
        StackMode::Focus => "Focus Options",
    };
    ui.label(egui::RichText::new(heading).size(13.5).strong());
    ui.add_space(4.0);

    let align_label = match state.options.mode {
        StackMode::Hdr => "Auto-align frames (Ward MTB)",
        StackMode::Focus => "Auto-align & fix focus breathing",
    };
    if ui.checkbox(&mut state.options.auto_align, align_label).changed() {
        changed = true;
    }

    ui.add_enabled_ui(state.options.auto_align, |ui| {
        if ui
            .checkbox(&mut state.options.auto_crop, "Auto-crop aligned borders")
            .on_hover_text("Trims invalid edge margins introduced by alignment or focus breathing")
            .changed()
        {
            changed = true;
        }
    });

    ui.add_space(4.0);
    match state.options.mode {
        StackMode::Hdr => {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Deghosting").size(12.5).weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    for level in DeghostStrength::ALL.into_iter().rev() {
                        let sel = state.options.deghost == level;
                        if ui.selectable_label(sel, level.label()).clicked() && !sel {
                            state.options.deghost = level;
                            changed = true;
                        }
                    }
                });
            });
        }
        StackMode::Focus => {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Smoothness").size(12.5).weak());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    for level in FocusSmoothness::ALL.into_iter().rev() {
                        let sel = state.options.focus_smoothness == level;
                        if ui.selectable_label(sel, level.label()).clicked() && !sel {
                            state.options.focus_smoothness = level;
                            changed = true;
                        }
                    }
                });
            });
        }
    }

    ui.add_space(6.0);
    ui.label(
        egui::RichText::new("Preview Tone (display only, never baked into DNG)")
            .size(11.5)
            .weak(),
    );
    if ui
        .checkbox(&mut state.options.preview_auto_tone, "Auto-tone HDR preview")
        .changed()
    {
        changed = true;
    }
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Exposure").size(12.0));
        if ui
            .add(
                egui::Slider::new(&mut state.options.preview_ev, -3.0..=3.0)
                    .step_by(0.1)
                    .suffix(" EV"),
            )
            .changed()
        {
            changed = true;
        }
    });

    changed
}

fn show_output_section(ui: &mut egui::Ui, state: &mut StackDialogState) {
    ui.label(egui::RichText::new("Output (Linear DNG)").size(13.5).strong());
    ui.add_space(4.0);

    ui.label(egui::RichText::new("Filename").size(12.0).weak());
    if ui
        .add(
            egui::TextEdit::singleline(&mut state.output_filename)
                .desired_width(ui.available_width()),
        )
        .changed()
    {
        state.filename_user_edited = true;
    }
    ui.label(
        egui::RichText::new(format!("Folder: {}", state.output_dir.display()))
            .size(11.0)
            .weak(),
    );

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Bit depth").size(12.0).weak());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            for depth in [DngBitDepth::Float32, DngBitDepth::Float16] {
                let short = match depth {
                    DngBitDepth::Float16 => "f16 (Compact)",
                    DngBitDepth::Float32 => "f32 (Max)",
                };
                if ui
                    .selectable_label(state.bit_depth == depth, short)
                    .on_hover_text(depth.label())
                    .clicked()
                {
                    state.bit_depth = depth;
                }
            }
        });
    });

    ui.add_space(6.0);
    ui.checkbox(&mut state.group_with_sources, "Group stack images together")
        .on_hover_text(
            "Groups all source frames and the new Linear DNG into a Library Image Group with the stacked DNG as Cover",
        );
    ui.checkbox(&mut state.open_in_develop, "Open in Develop when finished");
}
