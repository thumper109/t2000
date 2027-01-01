// SPDX-License-Identifier: GPL-3.0-or-later

//! T2000 - Cross-platform VT100/VT220/XTerm serial terminal emulator.

use std::sync::Arc;

use eframe::egui;
use t2000::app::T2000App;

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/t2000-icon-256.png");

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--list-ports") {
        for p in t2000::serial::ports::list_serial_ports() {
            println!("{}\t{}", p.path, p.label);
        }
        return Ok(());
    }

    // Initial estimate for an 80x25 VT220 terminal at 14pt monospace plus menu and status bars;
    // T2000App refines this to the exact measured cell metrics on the first frame.
    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id("org.t2000.t2000")
        .with_title("T2000 — Serial Terminal")
        .with_inner_size([692.0, 490.0])
        .with_min_inner_size([420.0, 260.0]);

    if let Ok(icon) = eframe::icon_data::from_png_bytes(APP_ICON_PNG) {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "T2000",
        options,
        Box::new(|cc| Ok(Box::new(T2000App::new(cc)))),
    )
}
