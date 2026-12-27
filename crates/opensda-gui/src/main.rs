//! `opensda-gui` — pick a build file, flash it, watch it happen, and keep a
//! history of what was flashed. The work is done by the `opensda` client
//! library through `opensda-server`.

// No console window next to the program in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod store;
mod worker;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 720.0])
            .with_min_inner_size([680.0, 520.0]),
        ..Default::default()
    };
    // A build file can be passed on the command line, or dropped on the icon.
    let file = std::env::args_os().nth(1).map(std::path::PathBuf::from);
    eframe::run_native(
        "OpenSDA Flasher",
        options,
        Box::new(move |cc| {
            let store = store::Store::new(store::data_dir());
            Ok(Box::new(app::App::new(&cc.egui_ctx, store, file)))
        }),
    )
}
