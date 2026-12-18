use std::path::PathBuf;

use jafte::app::JafteApp;

fn main() -> eframe::Result {
    // Every argument is a file to open in its own tab (skip the process
    // serial number old macOS passes to apps launched from Finder).
    let paths: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .filter(|a| !a.to_string_lossy().starts_with("-psn_"))
        .map(PathBuf::from)
        .collect();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 750.0])
            .with_title("jafte")
            .with_drag_and_drop(true),
        // winit's default menu quits on ⌘Q via `terminate:`, which ends the
        // process without a close request, skipping the unsaved-changes
        // guard. jafte installs its own menu instead (see macos.rs).
        event_loop_builder: Some(Box::new(|b| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            b.with_default_menu(false);
            jafte::macos::install_open_handler();
        })),
        ..Default::default()
    };
    eframe::run_native(
        "jafte",
        options,
        Box::new(move |cc| {
            jafte::macos::install_menu(&cc.egui_ctx);
            Ok(Box::new(JafteApp::new(cc, paths)))
        }),
    )
}
