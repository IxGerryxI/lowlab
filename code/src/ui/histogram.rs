//! RGB + Luminance histogram widget for the top of the Develop right sidebar.
//!
//! Pure presentation (AGENTS.md): consumes precomputed 256-bin counts from
//! `crate::pipeline::Histogram` and renders directly with `egui::Painter`
//! meshes — zero image pixel scanning on the UI thread.

use eframe::egui;

use crate::pipeline::Histogram;

const HISTOGRAM_HEIGHT: f32 = 96.0;
const CLIP_DOT_RADIUS: f32 = 3.5;

/// Renders the RGB + Luminance histogram frame, optionally showing a
/// right-aligned `Reset all` button on the title row. Returns `true` when
/// `Reset all` was clicked.
pub fn show(
    ui: &mut egui::Ui,
    histogram: Option<&Histogram>,
    reset_all_tooltip: Option<&str>,
) -> bool {
    let mut reset_all_clicked = false;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Histogram").size(15.0).strong());
        if let Some(tooltip) = reset_all_tooltip {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                if ui
                    .button(egui::RichText::new("Reset all").size(12.0))
                    .on_hover_text(tooltip)
                    .clicked()
                {
                    reset_all_clicked = true;
                }
            });
        }
    });
    ui.add_space(4.0);

    let width = ui.available_width().max(80.0);
    let (rect, _response) =
        ui.allocate_exact_size(egui::vec2(width, HISTOGRAM_HEIGHT), egui::Sense::hover());
    let painter = ui.painter_at(rect);

    // Dark recessed frame with subtle border.
    let bg = egui::Color32::from_rgb(0x16, 0x17, 0x1A);
    let border = ui.visuals().widgets.noninteractive.bg_stroke;
    painter.rect_filled(rect, 4.0, bg);
    painter.rect_stroke(rect, 4.0, border, egui::StrokeKind::Inside);

    // Four subtle tonal zone guides (Blacks | Shadows | Midtones | Highlights | Whites).
    let guide_color = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 18);
    let inner = rect.shrink2(egui::vec2(4.0, 4.0));
    for step in 1..=4 {
        let x = inner.left() + inner.width() * (step as f32 / 5.0);
        painter.line_segment(
            [egui::pos2(x, inner.top()), egui::pos2(x, inner.bottom())],
            egui::Stroke::new(1.0, guide_color),
        );
    }

    let Some(hist) = histogram.filter(|h| h.display_peak > 0) else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No image",
            egui::FontId::proportional(11.0),
            ui.visuals().weak_text_color(),
        );
        return reset_all_clicked;
    };

    let peak = hist.display_peak as f32;
    let plot = rect.shrink2(egui::vec2(3.0, 6.0));

    // Translucent R, G, B filled area meshes.
    paint_channel_fill(
        &painter,
        plot,
        &hist.r,
        peak,
        egui::Color32::from_rgba_unmultiplied(235, 72, 72, 105),
    );
    paint_channel_fill(
        &painter,
        plot,
        &hist.g,
        peak,
        egui::Color32::from_rgba_unmultiplied(76, 208, 102, 105),
    );
    paint_channel_fill(
        &painter,
        plot,
        &hist.b,
        peak,
        egui::Color32::from_rgba_unmultiplied(74, 146, 240, 115),
    );

    // Crisp luminance contour on top.
    paint_channel_outline(
        &painter,
        plot,
        &hist.luma,
        peak,
        egui::Color32::from_rgba_unmultiplied(235, 235, 240, 175),
    );

    // Subtle clipping indicators in top corners.
    if hist.has_shadow_clip() {
        let dot = egui::pos2(rect.left() + 8.0, rect.top() + 8.0);
        painter.circle_filled(dot, CLIP_DOT_RADIUS, egui::Color32::from_rgb(90, 165, 255));
        let hit = egui::Rect::from_center_size(dot, egui::vec2(14.0, 14.0));
        ui.interact(hit, ui.id().with("hist-shadow-clip"), egui::Sense::hover())
            .on_hover_text("Shadow clipping (bin 0)");
    }
    if hist.has_highlight_clip() {
        let dot = egui::pos2(rect.right() - 8.0, rect.top() + 8.0);
        painter.circle_filled(dot, CLIP_DOT_RADIUS, egui::Color32::from_rgb(245, 95, 85));
        let hit = egui::Rect::from_center_size(dot, egui::vec2(14.0, 14.0));
        ui.interact(
            hit,
            ui.id().with("hist-highlight-clip"),
            egui::Sense::hover(),
        )
        .on_hover_text("Highlight clipping (bin 255)");
    }

    reset_all_clicked
}

fn paint_channel_fill(
    painter: &egui::Painter,
    plot: egui::Rect,
    bins: &[u32; 256],
    peak: f32,
    color: egui::Color32,
) {
    let mut mesh = egui::epaint::Mesh::default();
    mesh.vertices.reserve(256 * 2);
    mesh.indices.reserve(255 * 6);

    let bottom = plot.bottom();
    let height = plot.height();
    let left = plot.left();
    let width = plot.width();
    let inv_255 = 1.0 / 255.0;

    for (i, &count) in bins.iter().enumerate() {
        let x = left + width * (i as f32 * inv_255);
        let norm = (count as f32 / peak).clamp(0.0, 1.0);
        let y = bottom - height * norm;
        mesh.vertices.push(egui::epaint::Vertex {
            pos: egui::pos2(x, y),
            uv: egui::epaint::WHITE_UV,
            color,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: egui::pos2(x, bottom),
            uv: egui::epaint::WHITE_UV,
            color,
        });
    }

    for i in 0..255u32 {
        let top_left = i * 2;
        let bot_left = top_left + 1;
        let top_right = top_left + 2;
        let bot_right = top_left + 3;
        mesh.indices.extend_from_slice(&[
            top_left, bot_left, top_right, top_right, bot_left, bot_right,
        ]);
    }

    painter.add(egui::Shape::mesh(mesh));
}

fn paint_channel_outline(
    painter: &egui::Painter,
    plot: egui::Rect,
    bins: &[u32; 256],
    peak: f32,
    color: egui::Color32,
) {
    let bottom = plot.bottom();
    let height = plot.height();
    let left = plot.left();
    let width = plot.width();
    let inv_255 = 1.0 / 255.0;

    let points: Vec<egui::Pos2> = bins
        .iter()
        .enumerate()
        .map(|(i, &count)| {
            let x = left + width * (i as f32 * inv_255);
            let norm = (count as f32 / peak).clamp(0.0, 1.0);
            egui::pos2(x, bottom - height * norm)
        })
        .collect();

    painter.add(egui::Shape::line(points, egui::Stroke::new(1.0, color)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_text_rect(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Rect> {
        for clipped in shapes {
            if let egui::epaint::Shape::Text(text) = &clipped.shape {
                if text.galley.text() == needle {
                    return Some(text.galley.rect.translate(text.pos.to_vec2()));
                }
            }
        }
        None
    }

    #[test]
    fn reset_all_renders_on_histogram_title_line_and_emits_click() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 200.0));

        let run = |events: Vec<egui::Event>, tooltip: Option<&str>| -> (egui::FullOutput, bool) {
            let mut clicked = false;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        clicked = show(ui, None, tooltip);
                    });
                },
            );
            out.textures_delta.clear();
            (out, clicked)
        };

        let (hidden_out, hidden_click) = run(Vec::new(), None);
        assert!(!hidden_click);
        assert!(find_text_rect(&hidden_out.shapes, "Reset all").is_none());

        let (shown_out, _) = run(Vec::new(), Some("Reset all steps to neutral"));
        let hist_rect = find_text_rect(&shown_out.shapes, "Histogram").expect("Histogram title");
        let reset_rect = find_text_rect(&shown_out.shapes, "Reset all").expect("Reset all button");
        assert!(
            (hist_rect.center().y - reset_rect.center().y).abs() < 6.0,
            "Reset all must share the Histogram title line"
        );
        assert!(reset_rect.left() > hist_rect.right());

        let pos = reset_rect.center();
        let mut emitted = false;
        for pressed in [true, false] {
            let (_, clicked) = run(
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                Some("Reset all steps to neutral"),
            );
            emitted |= clicked;
        }
        assert!(emitted);
    }
}
