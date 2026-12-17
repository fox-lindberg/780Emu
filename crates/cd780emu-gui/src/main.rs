//! Binary entrypoint for the 780Emu desktop simulator.

mod app;
mod disc_widget;
mod theme;

use app::Cd780EmuApp;

fn main() -> eframe::Result<()> {
    env_logger::init();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1024.0, 640.0])
            .with_min_inner_size([760.0, 480.0])
            .with_title("780Emu — Optical CD Drive Emulator & Simulator"),
        ..Default::default()
    };

    eframe::run_native(
        "780Emu",
        options,
        Box::new(|cc| Ok(Box::new(Cd780EmuApp::new(cc)))),
    )
}
