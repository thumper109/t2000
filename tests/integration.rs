// SPDX-License-Identifier: GPL-3.0-or-later

use std::time::{Duration, Instant};

use t2000::config::{
    ConnectionProfile, ProfileStore, WindowLayout, DEFAULT_FONT_SIZE, DEFAULT_TERM_COLS,
    DEFAULT_TERM_ROWS,
};
use t2000::logging::{Direction, HexInspector};
use t2000::terminal::cell::{CellAttrs, Color};
use t2000::terminal::input::{
    encode_key, encode_paste, BackspaceMode, InputOptions, KeyModifiers, NewlineMode, TerminalKey,
};
use t2000::terminal::TerminalEmulator;
use t2000::transfer::ascii::{AsciiSendOptions, AsciiSender};
use t2000::transfer::xmodem::{XmodemReceiver, XmodemSender};
use t2000::transfer::zmodem::{encode_zhex_header, ZmodemDetector, ZRQINIT};
use t2000::transfer::{TransferProtocol, TransferStatus};

#[test]
fn vt100_cursor_colors_and_dec_line_drawing() {
    let mut term = TerminalEmulator::new(40, 10, 100);
    // TrueColor + Bold + DEC Special Graphics box
    term.feed(b"\x1b[1;38;2;255;128;64mHI\x1b[0m\r\n");
    term.feed(b"\x1b(0lqqk\x1b(B");

    assert_eq!(term.state.grid.lines[0][0].ch, 'H');
    assert!(term.state.grid.lines[0][0].attrs.contains(CellAttrs::BOLD));
    assert_eq!(term.state.grid.lines[0][0].fg, Color::Rgb(255, 128, 64));

    let row1: String = term.state.grid.lines[1][..4].iter().map(|c| c.ch).collect();
    assert_eq!(row1, "┌──┐");
}

#[test]
fn xterm_alt_screen_scrollback_and_device_reports() {
    let mut term = TerminalEmulator::new(20, 4, 100);
    term.feed(b"L1\r\nL2\r\nL3\r\nL4\r\nL5");
    assert_eq!(term.state.grid.scrollback.len(), 1);

    // Enter alt screen, draw, then leave and verify main screen restored
    term.feed(b"\x1b[?1049hALT");
    assert!(term.state.grid.in_alt_screen());
    assert_eq!(term.state.grid.lines[0][0].ch, 'A');
    term.feed(b"\x1b[?1049l");
    assert!(!term.state.grid.in_alt_screen());
    assert_eq!(term.state.grid.lines[0][0].ch, 'L');

    // Cursor position report (DSR 6n) and Primary DA (VT220)
    term.feed(b"\x1b[2;5H\x1b[6n\x1b[c");
    let replies = String::from_utf8(term.take_responses()).unwrap();
    assert!(replies.contains("\x1b[2;5R"));
    assert!(replies.contains("\x1b[?62;"));
}

#[test]
fn vt220_key_encoding_and_decckm() {
    let mut opts = InputOptions::default();
    assert_eq!(
        encode_key(TerminalKey::Up, KeyModifiers::default(), opts),
        b"\x1b[A"
    );
    opts.app_cursor_keys = true;
    assert_eq!(
        encode_key(TerminalKey::Up, KeyModifiers::default(), opts),
        b"\x1bOA"
    );
    assert_eq!(
        encode_key(TerminalKey::F(5), KeyModifiers::default(), opts),
        b"\x1b[15~"
    );
    opts.backspace = BackspaceMode::Bs;
    assert_eq!(
        encode_key(TerminalKey::Backspace, KeyModifiers::default(), opts),
        b"\x08"
    );
    opts.bracketed_paste = true;
    opts.tx_newline = NewlineMode::Cr;
    assert_eq!(encode_paste("a\nb", opts), b"\x1b[200~a\rb\x1b[201~");
}

#[test]
fn xmodem_crc_roundtrip_sender_to_receiver() {
    let payload: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
    let mut sender = XmodemSender::new(
        "firmware.bin".to_string(),
        payload.clone(),
        TransferProtocol::XmodemCrc,
    );
    let mut receiver = XmodemReceiver::new("firmware.bin".to_string(), true);

    let mut wire_to_sender = receiver.start_bytes();
    for _ in 0..32 {
        let to_recv = sender.on_rx(&wire_to_sender);
        wire_to_sender = receiver.on_rx(&to_recv);
        if !sender.is_active() && !receiver.is_active() {
            break;
        }
    }

    assert_eq!(sender.progress.status, TransferStatus::Completed);
    assert_eq!(receiver.progress.status, TransferStatus::Completed);
    assert_eq!(&receiver.received[..payload.len()], &payload[..]);
}

#[test]
fn ascii_paced_send_and_zmodem_detection() {
    let mut ascii = AsciiSender::new(
        "cfg.txt".into(),
        b"line1\nline2\r\n",
        AsciiSendOptions {
            char_delay_ms: 0,
            line_delay_ms: 5,
            newline_mode: NewlineMode::Cr,
        },
    );
    let t0 = Instant::now();
    let c1 = ascii.poll_tx(t0);
    assert_eq!(c1, b"line1\r");
    assert!(ascii.poll_tx(t0).is_empty());
    let c2 = ascii.poll_tx(t0 + Duration::from_millis(10));
    assert_eq!(c2, b"line2\r");
    assert_eq!(ascii.progress.status, TransferStatus::Completed);

    let mut det = ZmodemDetector::default();
    let hdr = encode_zhex_header(ZRQINIT, [0, 0, 0, 0]);
    assert!(det.feed(&hdr));
}

#[test]
fn hex_inspector_and_profile_persistence() {
    let mut hex = HexInspector::new(16);
    hex.record(Direction::Rx, b"Hello\r\n");
    assert_eq!(hex.chunks().len(), 1);
    let formatted = HexInspector::format_chunk(&hex.chunks()[0]);
    assert!(formatted.contains("48 65 6C 6C 6F 0D 0A"));
    assert!(formatted.contains("Hello.."));

    let tmp = std::env::temp_dir().join("t2000_test_profiles.json");
    let mut store = ProfileStore::default();
    let mut p = ConnectionProfile::default();
    assert_eq!(p.window_layout.cols, DEFAULT_TERM_COLS);
    assert_eq!(p.window_layout.rows, DEFAULT_TERM_ROWS);
    assert_eq!(p.window_layout.cols, 80);
    assert_eq!(p.window_layout.rows, 25);
    assert_eq!(p.window_layout.font_size, DEFAULT_FONT_SIZE);

    p.name = "Zeta v2 Console".into();
    p.serial.port = "usb://067b:23a3/EFEGb11BS14".into();
    p.serial.baud_rate = 38400;
    p.serial.flow_control = t2000::serial::SerialFlowControl::Hardware;
    p.window_layout = WindowLayout {
        cols: 80,
        rows: 25,
        font_size: 16.0,
        font_name: Some("JetBrainsMono Nerd Font Mono".into()),
        font_path: Some("/Users/example/Library/Fonts/JetBrainsMonoNerdFontMono-Regular.ttf".into()),
        font_face_index: 0,
        show_hex: true,
        hex_height: 180.0,
        window_pos: Some([120.0, 80.0]),
    };
    store.upsert(p.clone());
    store.save_to(&tmp).unwrap();
    let loaded = ProfileStore::load_from(&tmp).unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(loaded.profiles.len(), 1);
    assert_eq!(loaded.profiles[0], p);

    // Legacy profile JSON without `window_layout` must deserialize cleanly to 80x25 VT220 defaults.
    let legacy_json = r#"{
      "profiles": [
        {
          "name": "Legacy Board",
          "serial": {
            "port": "/dev/cu.usbserial-0",
            "baud_rate": 115200,
            "data_bits": "Eight",
            "parity": "None",
            "stop_bits": "One",
            "flow_control": "None",
            "dtr_on_open": true,
            "rts_on_open": true
          },
          "local_echo": false,
          "rx_crlf": false,
          "tx_newline": "Cr",
          "backspace": "Del"
        }
      ]
    }"#;
    let legacy_store: ProfileStore = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(legacy_store.profiles.len(), 1);
    assert_eq!(legacy_store.profiles[0].window_layout, WindowLayout::default());

    let bad_layout = WindowLayout {
        cols: 2,
        rows: 999,
        font_size: f32::NAN,
        font_name: Some("   ".into()),
        font_path: Some("".into()),
        font_face_index: 0,
        show_hex: false,
        hex_height: 10.0,
        window_pos: Some([f32::INFINITY, 10.0]),
    }
    .sanitized();
    assert_eq!(bad_layout.cols, 20);
    assert_eq!(bad_layout.rows, 160);
    assert_eq!(bad_layout.font_size, DEFAULT_FONT_SIZE);
    assert_eq!(bad_layout.font_name, None);
    assert_eq!(bad_layout.font_path, None);
    assert_eq!(bad_layout.hex_height, 80.0);
    assert_eq!(bad_layout.window_pos, None);

    let mut lb = t2000::serial::SerialSession::open_loopback();
    lb.set_flow_control(t2000::serial::SerialFlowControl::Hardware);
    lb.set_flow_control(t2000::serial::SerialFlowControl::Software);
    lb.set_flow_control(t2000::serial::SerialFlowControl::None);
    lb.disconnect();
}

#[test]
fn monospace_font_discovery_filters_out_proportional_fonts() {
    let fonts = t2000::fonts::discover_monospace_fonts();
    for f in &fonts {
        let lower = f.name.to_ascii_lowercase();
        assert!(
            !lower.contains("propo") && !lower.ends_with(" nfp"),
            "proportional Nerd Font leaked into monospace list: {}",
            f.name
        );
        assert!(
            !matches!(
                lower.as_str(),
                "helvetica" | "arial" | "times new roman" | "georgia" | "verdana"
            ),
            "proportional system font leaked into monospace list: {}",
            f.name
        );
    }
}
