#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Ext Display Host.
//!
//! Linux の EVDI 仮想出力を作成し、その framebuffer を取得して egui で
//! プレビューしながら、WebRTC でブラウザへ配信するホストアプリ。
//! EVDI handle の lifetime が OS 上の仮想モニタの接続状態を決めるため、
//! capture と cleanup は各 worker の `Drop` 経路に集約している。

mod app;
mod control;
mod display;
mod evdi;
mod fonts;
mod preview;
mod profile;
mod stream;

use eframe::egui;

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,host=info"))
        .init();
    profile::init();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Ext Display Host")
            .with_inner_size([980.0, 680.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Ext Display Host",
        options,
        Box::new(|cc| {
            fonts::configure_fonts(&cc.egui_ctx);
            egui_extras::install_image_loaders(&cc.egui_ctx);
            Ok(Box::<app::HostApp>::default())
        }),
    )
}
