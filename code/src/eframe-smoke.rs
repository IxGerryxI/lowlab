use eframe::egui;

struct SmokeApp;
impl eframe::App for SmokeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.label("hello from smoke test");
    }
}
fn main() -> eframe::Result<()> {
    eframe::run_native(
        "Smoke",
        Default::default(),
        Box::new(|_| Ok(Box::new(SmokeApp))),
    )
}
