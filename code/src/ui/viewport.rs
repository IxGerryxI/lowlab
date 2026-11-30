//! The image viewport — the application's primary component (AGENTS.md).
//!
//! Viewport rules honored here:
//! - Rendering is isolated from UI controls; the viewport never touches
//!   image buffers, it only transforms a prepared texture.
//! - Texture uploads happen in `super::app`; the viewport redraws from
//!   state changes (zoom/pan) without re-uploading.
//! - The viewport consumes a `TextureId`, not buffer data.

use eframe::egui;

/// Screen pixels per image pixel.
const MIN_ZOOM: f32 = 0.01;
const MAX_ZOOM: f32 = 32.0;

/// Zoom/pan state in image-space coordinates.
pub struct ViewportState {
    /// Screen pixels per image pixel.
    zoom: f32,
    /// Image-space point (pixels, origin top-left) shown at viewport center.
    center: egui::Pos2,
    /// Cleared when a new image arrives so the next frame fits it.
    fitted: bool,
}

impl ViewportState {
    pub fn new() -> Self {
        Self {
            zoom: 1.0,
            center: egui::Pos2::ZERO,
            fitted: false,
        }
    }

    /// Call when new image content was loaded; the next `show` fits it.
    pub fn notify_new_image(&mut self) {
        self.fitted = false;
    }

    /// Renders the texture and handles zoom/pan interaction.
    pub fn show(&mut self, ui: &mut egui::Ui, texture_id: egui::TextureId, image_size: [usize; 2]) {
        let image = egui::vec2(image_size[0] as f32, image_size[1] as f32);
        let (response, painter) = ui.allocate_painter(
            ui.available_size_before_wrap(),
            egui::Sense::click_and_drag(),
        );
        let rect = response.rect;

        if !self.fitted {
            self.fit_to_rect(image, rect);
            self.fitted = true;
        }

        self.handle_zoom(ui, &response, rect);
        self.handle_pan(&response);
        if response.double_clicked() {
            self.fit_to_rect(image, rect);
        }

        // Map the image-space origin to screen space and draw.
        let top_left = egui::pos2(
            rect.center().x - self.center.x * self.zoom,
            rect.center().y - self.center.y * self.zoom,
        );
        let image_rect = egui::Rect::from_min_size(top_left, image * self.zoom);
        let full_uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        painter.image(texture_id, image_rect, full_uv, egui::Color32::WHITE);

        // Zoom indicator overlay.
        painter.text(
            rect.left_top() + egui::vec2(6.0, 6.0),
            egui::Align2::LEFT_TOP,
            format!("{:.0}%", self.zoom * 100.0),
            egui::FontId::monospace(12.0),
            ui.visuals().weak_text_color(),
        );

        response.on_hover_cursor(egui::CursorIcon::Grab);
    }

    fn fit_to_rect(&mut self, image: egui::Vec2, rect: egui::Rect) {
        let fit_zoom = (rect.width() / image.x).min(rect.height() / image.y);
        self.zoom = fit_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.center = egui::pos2(image.x / 2.0, image.y / 2.0);
    }

    fn handle_zoom(&mut self, ui: &egui::Ui, response: &egui::Response, rect: egui::Rect) {
        let Some(cursor) = response.hover_pos() else {
            return;
        };

        // Plain mouse wheel zooms (standard RAW-editor convention);
        // ctrl-scroll/pinch zooms as well. Positive scroll Y = wheel up.
        let (wheel_delta, pinch_zoom) =
            ui.input(|input| (input.smooth_scroll_delta.y, input.zoom_delta()));

        let factor = if wheel_delta.abs() > f32::EPSILON {
            (wheel_delta * 0.002).exp()
        } else if (pinch_zoom - 1.0).abs() > 1e-4 {
            pinch_zoom
        } else {
            return;
        };

        // Keep the image point under the cursor stationary.
        let anchored = self.screen_to_image(cursor, rect);
        self.zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.center = egui::pos2(
            anchored.x - (cursor.x - rect.center().x) / self.zoom,
            anchored.y - (cursor.y - rect.center().y) / self.zoom,
        );
    }

    fn handle_pan(&mut self, response: &egui::Response) {
        let delta = response.drag_delta();
        if delta == egui::Vec2::ZERO {
            return;
        }
        self.center.x -= delta.x / self.zoom;
        self.center.y -= delta.y / self.zoom;
    }

    fn screen_to_image(&self, screen: egui::Pos2, rect: egui::Rect) -> egui::Pos2 {
        egui::pos2(
            self.center.x + (screen.x - rect.center().x) / self.zoom,
            self.center.y + (screen.y - rect.center().y) / self.zoom,
        )
    }
}
