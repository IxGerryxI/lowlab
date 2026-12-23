//! Step 2 interactive White Balance Pipette viewport overlay.
//!
//! Pure presentation & pointer interaction (AGENTS.md): maps clicks inside the
//! viewport image rect to normalized `[0.0, 1.0]` coordinates and returns a
//! command so `ui::app` dispatches camera-linear sampling to the decode worker.

use eframe::egui;

use crate::ui::viewport::ViewportFrame;

#[derive(Default)]
pub struct WbOverlayResult {
    /// Normalized `[0.0, 1.0]` image coordinates clicked for WB sampling.
    pub sample_point: Option<(f32, f32)>,
    /// User pressed Esc or right-clicked to exit the WB Pipette tool.
    pub exit_requested: bool,
}

pub fn show(ui: &mut egui::Ui, frame: &ViewportFrame) -> WbOverlayResult {
    show_with_hint(
        ui,
        frame,
        "WB Pipette · Click neutral area (5×5 linear sample) · W / Esc or Right-click to exit",
    )
}

pub fn show_with_hint(ui: &mut egui::Ui, frame: &ViewportFrame, hint: &str) -> WbOverlayResult {
    let mut result = WbOverlayResult::default();
    let img_rect = frame.image_rect;
    if img_rect.width() <= 1.0 || img_rect.height() <= 1.0 {
        return result;
    }

    let (space_down, esc_pressed) = ui.input(|input| {
        (
            input.key_down(egui::Key::Space),
            input.key_pressed(egui::Key::Escape),
        )
    });
    if esc_pressed {
        result.exit_requested = true;
    }

    let sense = if space_down {
        egui::Sense::hover()
    } else {
        egui::Sense::click()
    };
    let response = ui
        .interact(
            frame.viewport_rect,
            ui.id().with("wb-pipette-overlay"),
            sense,
        )
        .on_hover_cursor(if space_down {
            egui::CursorIcon::Grab
        } else {
            egui::CursorIcon::Crosshair
        });

    if response.secondary_clicked() {
        result.exit_requested = true;
    } else if !space_down && response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            if img_rect.contains(pos) {
                let norm_x = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                let norm_y = ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                result.sample_point = Some((norm_x, norm_y));
            }
        }
    }

    let painter = ui.painter().with_clip_rect(frame.viewport_rect);

    // Draw 5x5 sample footprint reticle around cursor when hovering the image.
    if !space_down {
        if let Some(hover) = ui
            .input(|i| i.pointer.hover_pos())
            .filter(|p| img_rect.contains(*p))
        {
            let px_w = (img_rect.width() / frame.image_size[0].max(1) as f32).max(1.0);
            let px_h = (img_rect.height() / frame.image_size[1].max(1) as f32).max(1.0);
            let box_w = (5.0 * px_w).clamp(10.0, 44.0);
            let box_h = (5.0 * px_h).clamp(10.0, 44.0);
            let reticle = egui::Rect::from_center_size(hover, egui::vec2(box_w, box_h));
            painter.rect_stroke(
                reticle.expand(1.0),
                2.0,
                egui::Stroke::new(1.5, egui::Color32::from_black_alpha(190)),
                egui::StrokeKind::Outside,
            );
            painter.rect_stroke(
                reticle,
                2.0,
                egui::Stroke::new(1.25, egui::Color32::WHITE),
                egui::StrokeKind::Outside,
            );
            // Crosshair ticks.
            let tick = 5.0;
            let stroke = egui::Stroke::new(1.0, egui::Color32::from_white_alpha(210));
            painter.line_segment(
                [
                    egui::pos2(reticle.left() - tick, hover.y),
                    egui::pos2(reticle.left() - 1.5, hover.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(reticle.right() + 1.5, hover.y),
                    egui::pos2(reticle.right() + tick, hover.y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(hover.x, reticle.top() - tick),
                    egui::pos2(hover.x, reticle.top() - 1.5),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(hover.x, reticle.bottom() + 1.5),
                    egui::pos2(hover.x, reticle.bottom() + tick),
                ],
                stroke,
            );
        }
    }

    // Subtle bottom hint pill inside viewport.
    let galley = painter.layout_no_wrap(
        hint.to_string(),
        egui::FontId::proportional(11.5),
        egui::Color32::from_gray(235),
    );
    let pad = egui::vec2(10.0, 4.0);
    let pill_size = galley.size() + pad * 2.0;
    let pill_rect = egui::Rect::from_center_size(
        egui::pos2(
            frame.viewport_rect.center().x,
            frame.viewport_rect.bottom() - pill_size.y * 0.5 - 10.0,
        ),
        pill_size,
    );
    painter.rect_filled(pill_rect, 6.0, egui::Color32::from_black_alpha(180));
    painter.galley(pill_rect.min + pad, galley, egui::Color32::from_gray(235));

    result
}
