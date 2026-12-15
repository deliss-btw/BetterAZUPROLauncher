#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod crc64;
mod crypto;
mod diagnostics;
mod disk;
mod download;
mod game;
mod install;
mod launcher_update;
mod manifest;
mod state;
mod storage;
mod ui;
mod update;
mod verify;

fn main() -> eframe::Result {
    diagnostics::init();
    if let Some(result) = launcher_update::helper_mode() {
        if let Err(error) = result {
            diagnostics::error("launcher updater", &error);
            std::process::exit(1);
        }
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([800.0, 640.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let result = eframe::run_native(
        "Better AZUPRO Launcher",
        options,
        Box::new(|cc| Ok(Box::new(ui::Launcher::new(cc)))),
    );
    match &result {
        Ok(()) => diagnostics::record("shutdown", "window closed"),
        Err(error) => diagnostics::record("startup", &error.to_string()),
    }
    result
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod e2e;
