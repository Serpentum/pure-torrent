#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use eframe::egui;
use pure_torrent::engine::Engine;
use pure_torrent::ui::{DESIGN_VIEWPORT, MainWindow, apply_dark_theme};

fn main() -> eframe::Result<()> {
    let mut smoke = false;
    let mut inputs = Vec::new();
    for argument in std::env::args().skip(1) {
        if argument == "--smoke" {
            smoke = true;
        } else {
            inputs.push(argument);
        }
    }
    let engine = Engine::new(None).expect("не удалось создать каталог состояния PureTorrent");
    engine.start();
    let mut window = MainWindow::new(engine, smoke);
    for input in inputs {
        if input
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:?"))
        {
            window.add_magnet_interactive(input, !smoke);
        } else if input.to_lowercase().ends_with(".torrent") {
            window.add_torrent_path(PathBuf::from(input), !smoke);
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(DESIGN_VIEWPORT)
            .with_min_inner_size(DESIGN_VIEWPORT)
            .with_resizable(true)
            .with_decorations(false),
        ..Default::default()
    };
    let title = format!("PureTorrent {}", env!("CARGO_PKG_VERSION"));
    eframe::run_native(
        &title,
        options,
        Box::new(|cc| {
            apply_dark_theme(&cc.egui_ctx);
            Ok(Box::new(window))
        }),
    )
}
