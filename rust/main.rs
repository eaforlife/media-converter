#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod encode;
mod install;
mod logs;
mod media;
mod process;
mod queue;
mod runtime;
#[cfg(windows)]
mod taskbar;
mod ui;

fn main() {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            show_error(&error.to_string());
            return;
        }
    };
    if install::installer_event(&executable) {
        return;
    }
    if let Ok((root, _)) = config::Config::storage(&executable) {
        logs::start(&root);
    }
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1150.0, 780.0])
        .with_min_inner_size([820.0, 560.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("app-icon.png")) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        hardware_acceleration: eframe::HardwareAcceleration::Preferred,
        ..Default::default()
    };
    if let Err(error) = eframe::run_native(
        "EA Media Tools",
        options,
        Box::new(|context| Ok(Box::new(ui::App::new(context, executable)))),
    ) {
        show_error(&error.to_string());
    }
}

fn show_error(message: &str) {
    logs::app(message);
    rfd::MessageDialog::new()
        .set_title("EA Media Tools")
        .set_description(message)
        .set_level(rfd::MessageLevel::Error)
        .show();
}
