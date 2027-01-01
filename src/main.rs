// SPDX-License-Identifier: GPL-3.0-or-later

//! T2000 - Cross-platform VT100/VT220/XTerm serial terminal emulator.

use eframe::egui;
use t2000::app::T2000App;

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--list-ports") {
        for p in t2000::serial::ports::list_serial_ports() {
            println!("{}\t{}", p.path, p.label);
        }
        return Ok(());
    }

    // Initial estimate for an 80x25 VT220 terminal at 14pt monospace plus menu and status bars;
    // T2000App refines this to the exact measured cell metrics on the first frame.
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("T2000 — Serial Terminal")
            .with_inner_size([692.0, 490.0])
            .with_min_inner_size([420.0, 260.0]),
        ..Default::default()
    };

    eframe::run_native(
        "T2000",
        options,
        Box::new(|cc| Ok(Box::new(T2000App::new(cc)))),
    )
}
