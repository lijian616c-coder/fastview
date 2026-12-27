#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cache;
mod cad;
mod cad_view;
mod decoder;
mod exif_meta;
mod gallery;
mod heic;
mod pdf;
mod scanner;
mod video;
mod video_rescue;
mod video_view;
mod viewer;

use egui::IconData;
use std::path::PathBuf;
use std::sync::Arc;
use viewer::FastViewApp;

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/logo_64.png");

fn main() -> eframe::Result<()> {
    let initial_path: Option<PathBuf> = std::env::args_os().nth(1).map(PathBuf::from);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FastView 极速浏览")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([480.0, 320.0])
            .with_drag_and_drop(true)
            .with_icon(Arc::new(load_embedded_icon())),
        vsync: true,
        ..Default::default()
    };

    eframe::run_native(
        "FastView",
        options,
        Box::new(move |cc| Ok(Box::new(FastViewApp::new(cc, initial_path)))),
    )
}

/// 加载与 EXE PE 资源完全一致的高清矢量 LOGO 作为窗口与任务栏图标
fn load_embedded_icon() -> IconData {
    let img = image::load_from_memory_with_format(APP_ICON_PNG, image::ImageFormat::Png)
        .expect("内置图标解码失败")
        .to_rgba8();
    let (width, height) = img.dimensions();
    IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}
