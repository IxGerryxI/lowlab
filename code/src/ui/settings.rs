//! The settings dialog, opened from the header cog.
//!
//! Stretches over the whole screen with a 5% margin on each side,
//! recomputed every frame so it tracks window resizes. Placeholder content
//! for now; real settings arrive in a later phase.

use eframe::egui;

pub fn show(ctx: &egui::Context, open: &mut bool) {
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
            ui.label(egui::RichText::new("Settings arrive in a later phase.").weak());
        });

    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        *open = false;
    }
}
