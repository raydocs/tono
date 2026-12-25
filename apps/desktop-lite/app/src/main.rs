//! Tono, light: one window and one tray or menu bar icon. The same code on
//! Windows and macOS; only the call that starts the platform host differs.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use tono_lite::backend;

#[cfg(target_os = "macos")]
use nsh_platform_macos as host;
#[cfg(windows)]
use nsh_platform_windows as host;

#[cfg(any(windows, target_os = "macos"))]
fn main() -> std::process::ExitCode {
    if let Some(code) = backend::command() {
        return code;
    }
    host::run_app(
        host::AppSource::Rust(host::Root::of::<tono_lite::App>()),
        host::AppOptions {
            title: "Tono Lite".to_owned(),
            app_id: "com.raydocs.tono.lite".to_owned(),
            size: tono_lite::SIZE,
            // Opening it again shows the window of the one that runs. macOS
            // does that for every app.
            #[cfg(windows)]
            single_instance: true,
            login_item: true,
            // A menu bar app: no Dock icon.
            #[cfg(target_os = "macos")]
            activation_policy: host::ActivationPolicy::Accessory,
            ..Default::default()
        },
    )
}

#[cfg(not(any(windows, target_os = "macos")))]
fn main() -> std::process::ExitCode {
    backend::command().unwrap_or(std::process::ExitCode::FAILURE)
}
