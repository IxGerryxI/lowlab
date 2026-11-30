//! LowLab — a simple, fast, preset-first RAW image editor for Linux.
//!
//! Entry point: parses the CLI, starts the decode worker (via `AppState`),
//! and launches the egui application.

mod core;
mod pipeline;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use eframe::egui;

fn main() -> ExitCode {
    let initial_file = std::env::args().nth(1).map(PathBuf::from);

    let state = crate::core::AppState::new();
    if let Some(error) = state.startup_error() {
        eprintln!("[lowlab] worker failed: {error}");
        return ExitCode::FAILURE;
    }

    let (settings_worker, preferences, settings_error) =
        match crate::core::settings::SettingsWorker::open() {
            Ok((worker, preferences)) => (Some(worker), preferences, None),
            Err(error) => {
                eprintln!("[lowlab] settings database unavailable: {error}");
                (
                    None,
                    crate::core::settings::AppPreferences::default(),
                    Some(error.to_string()),
                )
            }
        };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };

    match eframe::run_native(
        "LowLab",
        options,
        Box::new(move |creation_context| {
            // The sidebar's root-folder watcher needs the Context for
            // cross-thread repaint requests.
            let ctx = creation_context.egui_ctx.clone();
            Ok(Box::new(ui::LowLabApp::new(
                state,
                initial_file,
                ctx,
                settings_worker,
                preferences,
                settings_error,
            )))
        }),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[lowlab] failed to start the UI: {error}");
            ExitCode::FAILURE
        }
    }
}
