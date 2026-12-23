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

/// Screen-space geometry of the rendered viewport frame, returned so active
/// Step 1 overlays (`crop_overlay`, `spot_overlay`) can map coordinates cleanly
/// without coupling business logic into `ViewportState`.
#[derive(Clone, Copy, Debug)]
pub struct ViewportFrame {
    pub viewport_rect: egui::Rect,
    pub image_rect: egui::Rect,
    pub image_size: [usize; 2],
}

/// Zoom/pan state in image-space coordinates.
pub struct ViewportState {
    /// Screen pixels per image pixel.
    zoom: f32,
    /// Image-space point (pixels, origin top-left) shown at viewport center.
    center: egui::Pos2,
    /// Cleared when a new image arrives (or cropped output dimensions change)
    /// so the next frame fits it.
    fitted: bool,
    /// Most recent image dimensions rendered in `show`.
    last_image_size: Option<egui::Vec2>,
    /// Most recent viewport rectangle allocated in `show`.
    last_viewport_rect: Option<egui::Rect>,
}

impl ViewportState {
    pub fn new() -> Self {
        Self {
            zoom: 1.0,
            center: egui::Pos2::ZERO,
            fitted: false,
            last_image_size: None,
            last_viewport_rect: None,
        }
    }

    /// Call when new image content was loaded (or dimensions changed); the
    /// next `show` fits it.
    pub fn notify_new_image(&mut self) {
        self.fitted = false;
        self.last_image_size = None;
        self.last_viewport_rect = None;
    }

    /// Current zoom level expressed as a percentage (`100.0` = 1:1 preview pixels).
    pub fn zoom_percent(&self) -> f32 {
        self.zoom * 100.0
    }

    /// True when the viewport is currently centered and fitted to the screen.
    pub fn is_fitted(&self) -> bool {
        let (Some(image), Some(rect)) = (self.last_image_size, self.last_viewport_rect) else {
            return !self.fitted;
        };
        if image.x <= 0.0 || image.y <= 0.0 {
            return false;
        }
        let fit_zoom = Self::compute_fit_zoom(image, rect);
        let expected_center = egui::pos2(image.x * 0.5, image.y * 0.5);
        let zoom_close = (self.zoom - fit_zoom).abs() <= (fit_zoom * 0.015).max(1e-3);
        let center_close = (self.center - expected_center).length() <= 2.0 / self.zoom.max(1e-3);
        zoom_close && center_close
    }

    /// True when the viewport zoom is at 100% (`1:1` preview pixels).
    pub fn is_one_to_one(&self) -> bool {
        (self.zoom - 1.0).abs() < 0.005
    }

    /// Fits and recenters the image inside the viewport immediately.
    pub fn zoom_to_fit(&mut self) {
        if let (Some(image), Some(rect)) = (self.last_image_size, self.last_viewport_rect) {
            self.fit_to_rect(image, rect);
            self.fitted = true;
        } else {
            self.fitted = false;
        }
    }

    /// Sets zoom to 100% (`1:1` preview pixels), keeping the current focus
    /// point clamped inside the image bounds (or centered if no bounds exist yet).
    pub fn zoom_to_100(&mut self) {
        self.zoom = 1.0;
        if let Some(image) = self.last_image_size {
            self.center = egui::pos2(
                self.center.x.clamp(0.0, image.x),
                self.center.y.clamp(0.0, image.y),
            );
            self.fitted = true;
        }
    }

    /// Renders the texture and handles zoom/pan interaction.
    ///
    /// When `overlay_active` is `true`, primary left-click/drag is yielded to
    /// the active Step 1 viewport overlay; wheel/pinch still zooms, and
    /// middle-drag, right-drag, or `Space + left-drag` pans the image.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        texture_id: egui::TextureId,
        image_size: [usize; 2],
        overlay_active: bool,
        suppress_scroll_zoom: bool,
    ) -> ViewportFrame {
        let image = egui::vec2(image_size[0] as f32, image_size[1] as f32);
        let sense = if overlay_active {
            egui::Sense::hover()
        } else {
            egui::Sense::click_and_drag()
        };
        let (response, painter) = ui.allocate_painter(ui.available_size_before_wrap(), sense);
        let rect = response.rect;
        self.last_image_size = Some(image);
        self.last_viewport_rect = Some(rect);

        if !self.fitted {
            self.fit_to_rect(image, rect);
            self.fitted = true;
        }

        if !suppress_scroll_zoom {
            self.handle_zoom(ui, &response);
        }
        if overlay_active {
            self.handle_overlay_pan(ui, &response);
        } else {
            self.handle_pan(&response);
            if response.double_clicked() {
                self.fit_to_rect(image, rect);
            }
        }

        // Map the image-space origin to screen space and draw.
        let top_left = egui::pos2(
            rect.center().x - self.center.x * self.zoom,
            rect.center().y - self.center.y * self.zoom,
        );
        let image_rect = egui::Rect::from_min_size(top_left, image * self.zoom);
        let full_uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        painter.image(texture_id, image_rect, full_uv, egui::Color32::WHITE);

        if !overlay_active {
            response.on_hover_cursor(egui::CursorIcon::Grab);
        }

        ViewportFrame {
            viewport_rect: rect,
            image_rect,
            image_size,
        }
    }

    fn compute_fit_zoom(image: egui::Vec2, rect: egui::Rect) -> f32 {
        let fit_zoom = (rect.width() / image.x).min(rect.height() / image.y);
        fit_zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    }

    fn fit_to_rect(&mut self, image: egui::Vec2, rect: egui::Rect) {
        self.zoom = Self::compute_fit_zoom(image, rect);
        self.center = egui::pos2(image.x / 2.0, image.y / 2.0);
    }

    fn handle_zoom(&mut self, ui: &egui::Ui, response: &egui::Response) {
        // `contains_pointer()` respects egui's window/layer z-order, so
        // scrolling inside floating modals (Presets, Settings, ComboBoxes)
        // never leaks zoom events into the viewport behind them.
        if !response.contains_pointer() {
            return;
        }
        let Some(cursor) = ui.input(|input| input.pointer.hover_pos()) else {
            return;
        };
        let rect = response.rect;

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

    fn handle_overlay_pan(&mut self, ui: &egui::Ui, response: &egui::Response) {
        if !response.contains_pointer() {
            return;
        }
        let pan_delta = ui.input(|input| {
            let middle = input.pointer.button_down(egui::PointerButton::Middle);
            let secondary = input.pointer.button_down(egui::PointerButton::Secondary);
            let space_primary = input.key_down(egui::Key::Space)
                && input.pointer.button_down(egui::PointerButton::Primary);
            if middle || secondary || space_primary {
                input.pointer.delta()
            } else {
                egui::Vec2::ZERO
            }
        });
        if pan_delta != egui::Vec2::ZERO {
            self.center.x -= pan_delta.x / self.zoom;
            self.center.y -= pan_delta.y / self.zoom;
        }
    }

    fn screen_to_image(&self, screen: egui::Pos2, rect: egui::Rect) -> egui::Pos2 {
        egui::pos2(
            self.center.x + (screen.x - rect.center().x) / self.zoom,
            self.center.y + (screen.y - rect.center().y) / self.zoom,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_to_fit_and_100_update_zoom_and_center() {
        let mut vp = ViewportState::new();
        let image = egui::vec2(2000.0, 1000.0);
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
        vp.last_image_size = Some(image);
        vp.last_viewport_rect = Some(rect);
        vp.zoom_to_fit();

        assert!((vp.zoom_percent() - 50.0).abs() < 1e-3);
        assert!(vp.is_fitted());
        assert!(!vp.is_one_to_one());
        assert_eq!(vp.center, egui::pos2(1000.0, 500.0));

        // Pan off-screen, then snap to 100%: center clamps inside image bounds.
        vp.center = egui::pos2(5000.0, -200.0);
        vp.zoom_to_100();
        assert!((vp.zoom_percent() - 100.0).abs() < 1e-3);
        assert!(vp.is_one_to_one());
        assert!(!vp.is_fitted());
        assert_eq!(vp.center, egui::pos2(2000.0, 0.0));

        // Fit recenters cleanly back to image midpoint.
        vp.zoom_to_fit();
        assert!(vp.is_fitted());
        assert_eq!(vp.center, egui::pos2(1000.0, 500.0));
    }
}
