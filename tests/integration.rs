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
use t2000::transfer::xmodem::{build_packet, XmodemReceiver, XmodemSender, YmodemReceiver, EOT};
use t2000::transfer::zmodem::{
    crc32_zmodem, encode_zhex_header, ZmodemDetector, ZmodemReceiver, ZmodemSendItem,
    ZmodemSender, ZRQINIT,
};
use t2000::transfer::{sanitize_received_filename, TransferProtocol, TransferStatus};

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

#[test]
fn ymodem_sender_to_receiver_roundtrip_and_exact_size_trimming() {
    // Non-multiple of 128/1024 containing 0x1A bytes to ensure exact length preservation.
    let mut payload: Vec<u8> = (0..2500u32).map(|i| (i % 256) as u8).collect();
    payload.push(0x1A);
    payload.push(0x1A);
    payload.push(0x42);

    let mut sender = XmodemSender::new(
        "rom_image.bin".to_string(),
        payload.clone(),
        TransferProtocol::Ymodem,
    );
    let mut receiver = YmodemReceiver::new();

    let mut to_sender = receiver.start_bytes();
    for _ in 0..64 {
        let to_recv = sender.on_rx(&to_sender);
        to_sender = receiver.on_rx(&to_recv);
        if !sender.is_active() && !receiver.is_active() {
            break;
        }
    }

    assert_eq!(sender.progress.status, TransferStatus::Completed);
    assert_eq!(receiver.progress.status, TransferStatus::Completed);
    let files = receiver.take_completed_files();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename, "rom_image.bin");
    assert_eq!(files[0].data, payload);
}

#[test]
fn ymodem_receiver_batch_sanitization_and_zero_byte_file() {
    assert_eq!(
        sanitize_received_filename("../../etc/passwd"),
        "passwd"
    );
    assert_eq!(
        sanitize_received_filename(r"C:\Users\bob\notes.txt"),
        "notes.txt"
    );
    assert_eq!(sanitize_received_filename(".."), "received.bin");

    let mut receiver = YmodemReceiver::new();
    assert_eq!(receiver.start_bytes(), b"C");

    // File 1: traversal filename + 5-byte payload
    let mut hdr1 = vec![0u8; 128];
    let meta1 = b"../../evil/hello.txt\05 14000000000\0";
    hdr1[..meta1.len()].copy_from_slice(meta1);
    let reply = receiver.on_rx(&build_packet(0, &hdr1, false, true));
    assert_eq!(reply, vec![0x06, b'C']);

    let mut blk1 = vec![0x1Au8; 128];
    blk1[..5].copy_from_slice(b"Hello");
    assert_eq!(receiver.on_rx(&build_packet(1, &blk1, false, true)), vec![0x06]);
    // Double-EOT handshake
    assert_eq!(receiver.on_rx(&[EOT]), vec![0x15]);
    assert_eq!(receiver.on_rx(&[EOT]), vec![0x06, b'C']);

    // File 2: 0-byte file
    let mut hdr2 = vec![0u8; 128];
    let meta2 = b"empty.dat\00\0";
    hdr2[..meta2.len()].copy_from_slice(meta2);
    assert_eq!(receiver.on_rx(&build_packet(0, &hdr2, false, true)), vec![0x06, b'C']);
    assert_eq!(receiver.on_rx(&[EOT]), vec![0x15]);
    assert_eq!(receiver.on_rx(&[EOT]), vec![0x06, b'C']);

    // End of batch: empty block 0
    let end_reply = receiver.on_rx(&build_packet(0, &[0u8; 128], false, true));
    assert_eq!(end_reply, vec![0x06]);
    assert_eq!(receiver.progress.status, TransferStatus::Completed);

    let files = receiver.take_completed_files();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].filename, "hello.txt");
    assert_eq!(files[0].data, b"Hello");
    assert_eq!(files[1].filename, "empty.dat");
    assert!(files[1].data.is_empty());
}

#[test]
fn zmodem_crc32_multi_file_streaming_and_special_bytes_roundtrip() {
    assert_eq!(crc32_zmodem(b"123456789"), 0xCBF4_3926);

    // File 1: 40 KiB binary payload containing every byte 0x00..=0xFF plus "@\r", ZDLE, XON/XOFF
    let mut big_payload = Vec::with_capacity(40 * 1024 + 37);
    big_payload.extend_from_slice(b"@\r@\x8d\x18\x18\x18\x18\x11\x13\x10\x7f\xff");
    for i in 0..(40 * 1024 + 24) {
        big_payload.push((i % 256) as u8);
    }
    // File 2: 0-byte file
    let empty_payload = Vec::new();
    // File 3: small text file
    let small_payload = b"Amiga 1000 & VT220 forever!\r\n".to_vec();

    let mut sender = ZmodemSender::new(vec![
        ZmodemSendItem::from_bytes("firmware.bin", big_payload.clone()),
        ZmodemSendItem::from_bytes("empty.bin", empty_payload.clone()),
        ZmodemSendItem::from_bytes("readme.txt", small_payload.clone()),
    ]);
    let mut receiver = ZmodemReceiver::in_memory();

    let mut to_recv = sender.start_bytes();
    let mut to_sender = receiver.start_bytes();
    let now = Instant::now();

    for _ in 0..500 {
        if !to_recv.is_empty() {
            let reply = receiver.on_rx(&to_recv);
            to_recv.clear();
            to_sender.extend_from_slice(&reply);
        }
        if !to_sender.is_empty() {
            let reply = sender.on_rx(&to_sender);
            to_sender.clear();
            to_recv.extend_from_slice(&reply);
        }
        let burst = sender.poll_tx(now);
        to_recv.extend_from_slice(&burst);
        if !sender.is_active() && !receiver.is_active() {
            break;
        }
    }

    assert_eq!(sender.progress.status, TransferStatus::Completed);
    assert_eq!(receiver.progress.status, TransferStatus::Completed);
    let files = receiver.take_completed_files();
    assert_eq!(files.len(), 3);
    assert_eq!(files[0].filename, "firmware.bin");
    assert_eq!(files[0].data, big_payload);
    assert_eq!(files[1].filename, "empty.bin");
    assert_eq!(files[1].data, empty_payload);
    assert_eq!(files[2].filename, "readme.txt");
    assert_eq!(files[2].data, small_payload);
}

#[test]
fn zmodem_zrpos_corruption_recovery_and_disk_streaming() {
    let payload: Vec<u8> = (0..12_345u32).map(|i| ((i * 37) % 256) as u8).collect();
    let base = std::env::temp_dir().join(format!("t2000_zmodem_test_{}", std::process::id()));
    let src_dir = base.join("src");
    let dst_dir = base.join("dst");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&src_dir).unwrap();
    let src_file = src_dir.join("kernel.img");
    std::fs::write(&src_file, &payload).unwrap();

    let mut sender = ZmodemSender::from_paths(&[src_file]).unwrap();
    let mut receiver = ZmodemReceiver::to_directory(dst_dir.clone());

    let mut to_recv = sender.start_bytes();
    let mut to_sender = Vec::new();
    let mut injected_corruption = false;
    let now = Instant::now();

    for _ in 0..300 {
        if !to_recv.is_empty() {
            // Corrupt a byte mid-data stream once to verify ZRPOS rewind & recovery.
            if !injected_corruption && receiver.progress.bytes_transferred >= 2048 && to_recv.len() > 200
            {
                to_recv[150] ^= 0xFF;
                injected_corruption = true;
            }
            let reply = receiver.on_rx(&to_recv);
            to_recv.clear();
            to_sender.extend_from_slice(&reply);
        }
        if !to_sender.is_empty() {
            let reply = sender.on_rx(&to_sender);
            to_sender.clear();
            to_recv.extend_from_slice(&reply);
        }
        to_recv.extend_from_slice(&sender.poll_tx(now));
        if !sender.is_active() && !receiver.is_active() {
            break;
        }
    }

    assert!(injected_corruption, "expected to inject a mid-stream bit flip");
    assert_eq!(sender.progress.status, TransferStatus::Completed);
    assert_eq!(receiver.progress.status, TransferStatus::Completed);
    assert!(receiver.progress.retries >= 1);

    let saved = std::fs::read(dst_dir.join("kernel.img")).unwrap();
    assert_eq!(saved, payload);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
fn run_lrzsz_pipe<F>(
    bin: &str,
    args: &[&str],
    work_dir: &std::path::Path,
    mut initial_tx: Vec<u8>,
    mut driver: F,
) where
    F: FnMut(&[u8], Instant) -> (Vec<u8>, bool),
{
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let mut child = Command::new(bin)
        .args(args)
        .current_dir(work_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn lrzsz binary");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    if !initial_tx.is_empty() {
        stdin.write_all(&initial_tx).unwrap();
        stdin.flush().unwrap();
        initial_tx.clear();
    }

    let (rx_tx, rx_rx) = mpsc::channel::<Vec<u8>>();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            if rx_tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let chunk = match rx_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(c) => c,
            Err(mpsc::RecvTimeoutError::Timeout) => Vec::new(),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let (out, done) = driver(&[], Instant::now());
                if !out.is_empty() {
                    let _ = stdin.write_all(&out);
                    let _ = stdin.flush();
                }
                if done {
                    break;
                }
                break;
            }
        };
        let (out, done) = driver(&chunk, Instant::now());
        if !out.is_empty() {
            let _ = stdin.write_all(&out);
            let _ = stdin.flush();
        }
        if done {
            break;
        }
    }

    drop(stdin);
    let _ = child.wait();
    let _ = reader.join();
}

#[cfg(unix)]
#[test]
fn lrzsz_interop_ymodem_and_zmodem() {
    if !std::path::Path::new("/usr/bin/sz").exists()
        || !std::path::Path::new("/usr/bin/rz").exists()
        || !std::path::Path::new("/usr/bin/sb").exists()
        || !std::path::Path::new("/usr/bin/rb").exists()
    {
        return;
    }

    let base = std::env::temp_dir().join(format!("t2000_lrzsz_interop_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let src_dir = base.join("src");
    let rb_dir = base.join("rb_out");
    let rz_dir = base.join("rz_out");
    let zrecv_dir = base.join("zrecv_out");
    for d in [&src_dir, &rb_dir, &rz_dir, &zrecv_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let mut bin_data: Vec<u8> = (0..18_500u32).map(|i| ((i * 13 + 7) % 256) as u8).collect();
    bin_data.extend_from_slice(b"@\r\x18\x11\x13\x7f\xff");
    let text_data = b"Hello from T2000 interop test!\n".to_vec();

    let f1 = src_dir.join("payload.bin");
    let f2 = src_dir.join("hello.txt");
    std::fs::write(&f1, &bin_data).unwrap();
    std::fs::write(&f2, &text_data).unwrap();

    // 1. T2000 YmodemReceiver <- lrzsz `sb` (2-file batch)
    {
        let mut recv = YmodemReceiver::new();
        let init = recv.start_bytes();
        run_lrzsz_pipe(
            "/usr/bin/sb",
            &[f1.to_str().unwrap(), f2.to_str().unwrap()],
            &src_dir,
            init,
            |rx, now| {
                let mut tx = recv.on_rx(rx);
                tx.extend_from_slice(&recv.poll_tick(now));
                (tx, !recv.is_active())
            },
        );
        assert_eq!(recv.progress.status, TransferStatus::Completed);
        let files = recv.take_completed_files();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, "payload.bin");
        assert_eq!(files[0].data, bin_data);
        assert_eq!(files[1].filename, "hello.txt");
        assert_eq!(files[1].data, text_data);
    }

    // 2. T2000 XmodemSender (Ymodem) -> lrzsz `rb`
    {
        let mut sender = XmodemSender::new(
            "sent_ym.bin".to_string(),
            bin_data.clone(),
            TransferProtocol::Ymodem,
        );
        run_lrzsz_pipe("/usr/bin/rb", &["-y"], &rb_dir, Vec::new(), |rx, _now| {
            let tx = sender.on_rx(rx);
            (tx, !sender.is_active())
        });
        assert_eq!(sender.progress.status, TransferStatus::Completed);
        assert_eq!(std::fs::read(rb_dir.join("sent_ym.bin")).unwrap(), bin_data);
    }

    // 3. T2000 ZmodemReceiver <- lrzsz `sz` (2-file batch, CRC-32)
    {
        let mut recv = ZmodemReceiver::to_directory(zrecv_dir.clone());
        let init = recv.start_bytes();
        run_lrzsz_pipe(
            "/usr/bin/sz",
            &["-b", f1.to_str().unwrap(), f2.to_str().unwrap()],
            &src_dir,
            init,
            |rx, now| {
                let mut tx = recv.on_rx(rx);
                tx.extend_from_slice(&recv.poll_tick(now));
                (tx, !recv.is_active())
            },
        );
        assert_eq!(recv.progress.status, TransferStatus::Completed);
        assert_eq!(std::fs::read(zrecv_dir.join("payload.bin")).unwrap(), bin_data);
        assert_eq!(std::fs::read(zrecv_dir.join("hello.txt")).unwrap(), text_data);
    }

    // 4. T2000 ZmodemSender -> lrzsz `rz` (2-file batch, CRC-32)
    {
        let mut sender = ZmodemSender::from_paths(&[f1.clone(), f2.clone()]).unwrap();
        let init = sender.start_bytes();
        run_lrzsz_pipe("/usr/bin/rz", &["-b", "-y"], &rz_dir, init, |rx, now| {
            let mut tx = sender.on_rx(rx);
            tx.extend_from_slice(&sender.poll_tx(now));
            (tx, !sender.is_active())
        });
        assert_eq!(sender.progress.status, TransferStatus::Completed);
        assert_eq!(std::fs::read(rz_dir.join("payload.bin")).unwrap(), bin_data);
        assert_eq!(std::fs::read(rz_dir.join("hello.txt")).unwrap(), text_data);
    }

    let _ = std::fs::remove_dir_all(&base);
}
