#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod catalog;
mod config;
mod fonts;
mod i18n;
mod pdf;
mod settings;
mod snippets;
mod worker;

fn main() -> eframe::Result {
    // Headless smoke test: catalogue -> page images -> PDF, no window.
    if std::env::args().any(|argument| argument == "--selftest") {
        match worker::selftest() {
            Ok(report) => println!("selftest OK: {report}"),
            Err(error) => {
                eprintln!("selftest FAILED: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 820.0])
            .with_min_inner_size([880.0, 600.0])
            .with_title("TextbookGrab"),
        ..Default::default()
    };

    eframe::run_native(
        "TextbookGrab",
        native_options,
        Box::new(|creation_context| Ok(Box::new(app::TextbookGrabApp::new(creation_context)))),
    )
}
