#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
mod gui;
mod shell;
use eframe::egui;
fn main() -> eframe::Result {
    let icon =
        eframe::icon_data::from_png_bytes(include_bytes!("../assets/app.png")).expect("app icon");
    let settings = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VSEM WinRAR")
            .with_inner_size([1080., 710.])
            .with_min_inner_size([880., 610.])
            .with_icon(icon)
            .with_app_id("vsem-winrar"),
        ..Default::default()
    };
    eframe::run_native(
        "VSEM WinRAR",
        settings,
        Box::new(|cc| {
            Ok(Box::new(gui::App::new(
                &cc.egui_ctx,
                std::env::args_os().skip(1).collect(),
            )))
        }),
    )
}
