//! Empty egui window — measures the pure GUI baseline cost of
//! eframe/wgpu without any app data, to isolate how much of the real
//! app's memory is renderer vs application state.
#![windows_subsystem = "windows"]

fn main() -> eframe::Result {
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 800.0]),
        ..Default::default()
    };
    if std::env::args().any(|a| a == "--glow") {
        options.renderer = eframe::Renderer::Glow;
    }
    eframe::run_native(
        "baseline",
        options,
        Box::new(|_cc| Ok(Box::new(EmptyApp) as Box<dyn eframe::App>)),
    )
}

struct EmptyApp;

impl eframe::App for EmptyApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.label("baseline");
    }
}
