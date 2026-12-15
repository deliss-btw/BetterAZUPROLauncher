#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod crc64;
mod disk;
mod download;
mod game;
mod install;
mod manifest;
mod state;
mod storage;
mod ui;
mod update;
mod verify;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([800.0, 640.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Better AZUPRO Launcher",
        options,
        Box::new(|cc| Ok(Box::new(ui::Launcher::new(cc)))),
    )
}

#[cfg(test)]
mod test_support;

#[cfg(test)]
mod e2e;
