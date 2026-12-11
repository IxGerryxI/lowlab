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

    let (settings_worker, loaded_settings, settings_error) =
        match crate::core::settings::SettingsWorker::open() {
            Ok((worker, loaded)) => (Some(worker), loaded, None),
            Err(error) => {
                eprintln!("[lowlab] settings database unavailable: {error}");
                (
                    None,
                    crate::core::settings::LoadedSettings::default(),
                    Some(error.to_string()),
                )
            }
        };
    let crate::core::settings::LoadedSettings {
        preferences,
        import_history,
    } = loaded_settings;

    let state = crate::core::AppState::with_lensfun_dir(preferences.lensfun_dir.clone());
    if let Some(error) = state.startup_error() {
        eprintln!("[lowlab] worker failed: {error}");
        return ExitCode::FAILURE;
    }

    let mut wgpu_setup = eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    wgpu_setup.instance_descriptor.backends = preferred_wgpu_backends();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0]),
        wgpu_options: eframe::WgpuConfiguration {
            wgpu_setup: eframe::egui_wgpu::WgpuSetup::CreateNew(wgpu_setup),
            ..Default::default()
        },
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
                import_history,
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

/// Selects `wgpu` backends for native Linux / WSLg:
/// - Respects explicit `WGPU_BACKEND` environment overrides.
/// - Probes `Backends::PRIMARY` (Vulkan on Linux) first without loading EGL;
///   when a primary adapter is present, skips `Backends::GL` so Mesa does not
///   emit EGL/Zink probe warnings on virtual DRI devices (e.g. WSLg).
/// - Falls back to `Backends::PRIMARY | Backends::GL` automatically when no
///   primary adapter is found, keeping OpenGL/EGL support intact on Vulkan-less
///   Linux machines.
fn preferred_wgpu_backends() -> eframe::wgpu::Backends {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use eframe::wgpu;

    if let Some(env_backends) = wgpu::Backends::from_env() {
        return env_backends;
    }

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let mut probe = std::pin::pin!(instance.enumerate_adapters(wgpu::Backends::PRIMARY));
    let mut cx = Context::from_waker(Waker::noop());
    let has_primary = matches!(
        probe.as_mut().poll(&mut cx),
        Poll::Ready(adapters) if !adapters.is_empty()
    );

    if has_primary {
        wgpu::Backends::PRIMARY
    } else {
        wgpu::Backends::PRIMARY | wgpu::Backends::GL
    }
}
