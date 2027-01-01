// SPDX-License-Identifier: GPL-3.0-or-later

//! Cross-platform discovery and loading of system monospace fonts (including
//! Nerd Fonts) while filtering out proportional / variable-width fonts.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use ttf_parser::{name_id, Face, Weight, Width};

/// Dedicated egui font family name used exclusively by the terminal viewport so
/// changing the terminal font does not alter menus, status bar, or dialogs.
pub const TERMINAL_FONT_FAMILY: &str = "t2000_terminal";

/// Display label for the bundled default monospace font.
pub const BUILTIN_FONT_LABEL: &str = "Built-in (Hack)";

/// Representative ASCII characters spanning narrow and wide glyphs. Every
/// character here must have the exact same horizontal advance width for a font
/// face to qualify as monospace (fixed-width).
const MONOSPACE_PROBE_CHARS: &[char] = &[
    ' ', '!', 'i', 'l', 'I', '1', '0', 'a', 'e', 'm', 'w', 'M', 'W', '@', '-', '_',
];

/// A discovered fixed-width (monospace) font face on the local system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemFont {
    pub name: String,
    pub path: PathBuf,
    pub face_index: u32,
}

impl SystemFont {
    pub fn key(&self) -> (PathBuf, u32) {
        (self.path.clone(), self.face_index)
    }
}

/// Discover installed monospace fonts (including Nerd Fonts) from standard OS
/// font directories, filtering out proportional fonts and duplicate styles.
pub fn discover_monospace_fonts() -> Vec<SystemFont> {
    let mut best_by_family: HashMap<String, (u32, SystemFont)> = HashMap::new();

    for root in system_font_dirs() {
        if root.is_dir() {
            scan_dir(&root, 0, &mut best_by_family);
        }
    }

    let mut fonts: Vec<SystemFont> = best_by_family.into_values().map(|(_, f)| f).collect();
    fonts.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    fonts
}

/// Inspect a user-chosen font file (`.ttf`, `.otf`, `.ttc`) and return its best
/// upright monospace face, or an error explaining why it was rejected.
pub fn inspect_monospace_font_file(path: &Path) -> Result<SystemFont, String> {
    let data = fs::read(path).map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    let count = ttf_parser::fonts_in_collection(&data).unwrap_or(1);

    let mut best: Option<(u32, SystemFont)> = None;
    let mut found_any_valid_face = false;

    for face_index in 0..count {
        let Ok(face) = Face::parse(&data, face_index) else {
            continue;
        };
        found_any_valid_face = true;

        let Some(name) = extract_family_name(&face) else {
            continue;
        };
        if !is_face_monospace(&face, &name) {
            continue;
        }
        let score = style_priority(&face);
        let candidate = SystemFont {
            name,
            path: path.to_path_buf(),
            face_index,
        };
        if best.as_ref().is_none_or(|(s, _)| score < *s) {
            best = Some((score, candidate));
        }
    }

    if let Some((_, font)) = best {
        Ok(font)
    } else if !found_any_valid_face {
        Err(format!("Not a valid TTF/OTF/TTC font: {}", path.display()))
    } else {
        Err(format!(
            "Font '{}' is proportional (variable-width) or lacks vector ASCII outlines",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
        ))
    }
}

/// Returns `true` if the parsed font face is a renderable fixed-width
/// (monospace) font and not a proportional font.
pub fn is_face_monospace(face: &Face<'_>, family_name: &str) -> bool {
    // Reject hidden macOS internal UI fonts (e.g. ".SF NS Mono") and Nerd Font
    // Proportional variants ("... Nerd Font Propo" / "... NFP").
    let trimmed = family_name.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        return false;
    }
    if is_proportional_nerd_font_name(trimmed) {
        return false;
    }

    // egui's rasterizer (ab_glyph) renders TrueType (glyf) and CFF outlines.
    let tables = face.tables();
    if tables.glyf.is_none() && tables.cff.is_none() {
        return false;
    }

    // Verify every probe ASCII character exists and has the exact same advance.
    let mut expected_advance: Option<u16> = None;
    for &ch in MONOSPACE_PROBE_CHARS {
        let Some(gid) = face.glyph_index(ch) else {
            return false;
        };
        let Some(adv) = face.glyph_hor_advance(gid) else {
            return false;
        };
        if adv == 0 {
            return false;
        }
        match expected_advance {
            None => expected_advance = Some(adv),
            Some(prev) if prev != adv => return false,
            Some(_) => {}
        }
    }

    expected_advance.is_some()
}

/// Build and install egui `FontDefinitions` with a dedicated `TERMINAL_FONT_FAMILY`.
/// When `font` is `None`, the built-in default monospace font (`Hack`) is used.
pub fn apply_terminal_font(ctx: &egui::Context, font: Option<&SystemFont>) -> Result<(), String> {
    let mut defs = FontDefinitions::default();
    let default_mono = defs
        .families
        .get(&FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();

    let mut term_chain = Vec::with_capacity(default_mono.len() + 1);

    if let Some(sys_font) = font {
        let bytes = fs::read(&sys_font.path)
            .map_err(|e| format!("Failed to read font {}: {}", sys_font.path.display(), e))?;
        let face = Face::parse(&bytes, sys_font.face_index)
            .map_err(|e| format!("Failed to parse font '{}': {}", sys_font.name, e))?;
        if !is_face_monospace(&face, &sys_font.name) {
            return Err(format!(
                "Font '{}' is not a fixed-width monospace font",
                sys_font.name
            ));
        }

        let mut font_data = FontData::from_owned(bytes);
        font_data.index = sys_font.face_index;

        let key = "t2000_custom_terminal_font".to_owned();
        defs.font_data.insert(key.clone(), Arc::new(font_data));
        term_chain.push(key);
    }

    // Keep egui's built-in monospace + fallback fonts behind the custom font so
    // DEC box-drawing or missing symbols still render cleanly.
    term_chain.extend(default_mono);
    defs.families
        .insert(FontFamily::Name(TERMINAL_FONT_FAMILY.into()), term_chain);

    ctx.set_fonts(defs);
    Ok(())
}

/// Helper to construct the `FontId` for terminal viewport rendering.
pub fn terminal_font_id(size: f32) -> egui::FontId {
    egui::FontId::new(size, FontFamily::Name(TERMINAL_FONT_FAMILY.into()))
}

fn is_proportional_nerd_font_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("propo") || lower.ends_with(" nfp") || lower.contains(" nfp ")
}

fn system_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);

    #[cfg(target_os = "macos")]
    {
        if let Some(h) = home {
            dirs.push(h.join("Library/Fonts"));
        }
        dirs.push(PathBuf::from("/Library/Fonts"));
        dirs.push(PathBuf::from("/System/Library/Fonts"));
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            dirs.push(PathBuf::from(xdg).join("fonts"));
        }
        if let Some(h) = home {
            dirs.push(h.join(".local/share/fonts"));
            dirs.push(h.join(".fonts"));
        }
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        dirs.push(PathBuf::from("/usr/share/fonts"));
    }

    dirs
}

fn scan_dir(dir: &Path, depth: usize, best_by_family: &mut HashMap<String, (u32, SystemFont)>) {
    if depth > 5 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            scan_dir(&path, depth + 1, best_by_family);
        } else if ft.is_file() || ft.is_symlink() {
            if !is_supported_font_extension(&path) {
                continue;
            }
            inspect_and_collect(&path, best_by_family);
        }
    }
}

fn is_supported_font_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            ext.eq_ignore_ascii_case("ttf")
                || ext.eq_ignore_ascii_case("otf")
                || ext.eq_ignore_ascii_case("ttc")
        })
        .unwrap_or(false)
}

fn inspect_and_collect(path: &Path, best_by_family: &mut HashMap<String, (u32, SystemFont)>) {
    // Skip very large CJK/emoji mega-collections (> 40 MB) to keep scanning instant.
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > 40 * 1024 * 1024 {
            return;
        }
    }
    let Ok(data) = fs::read(path) else {
        return;
    };
    let count = ttf_parser::fonts_in_collection(&data).unwrap_or(1);

    for face_index in 0..count {
        let Ok(face) = Face::parse(&data, face_index) else {
            continue;
        };
        // Skip italic / oblique faces from the primary family picker.
        if face.is_italic() || face.is_oblique() {
            continue;
        }
        let Some(name) = extract_family_name(&face) else {
            continue;
        };
        if !is_face_monospace(&face, &name) {
            continue;
        }

        let score = style_priority(&face);
        let key = name.to_ascii_lowercase();
        let should_replace = match best_by_family.get(&key) {
            None => true,
            Some((prev_score, _)) => score < *prev_score,
        };
        if should_replace {
            best_by_family.insert(
                key,
                (
                    score,
                    SystemFont {
                        name,
                        path: path.to_path_buf(),
                        face_index,
                    },
                ),
            );
        }
    }
}

fn decode_name_record(name: &ttf_parser::name::Name<'_>) -> Option<String> {
    if name.is_unicode() {
        name.to_string()
    } else if name.platform_id == ttf_parser::PlatformId::Macintosh
        && name.encoding_id == 0
        && name.name.is_ascii()
    {
        std::str::from_utf8(name.name).ok().map(str::to_string)
    } else {
        None
    }
}

fn extract_family_name(face: &Face<'_>) -> Option<String> {
    // Prefer Typographic Family (ID 16), then legacy Family (ID 1), then Full Name (ID 4).
    for target_id in [
        name_id::TYPOGRAPHIC_FAMILY,
        name_id::FAMILY,
        name_id::FULL_NAME,
    ] {
        let mut fallback: Option<String> = None;
        for name in face.names() {
            if name.name_id != target_id {
                continue;
            }
            let Some(s) = decode_name_record(&name) else {
                continue;
            };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Prefer English (US) when multiple localized records exist.
            if name.language_id == 0x0409 || name.language_id == 0 {
                return Some(trimmed.to_string());
            }
            if fallback.is_none() {
                fallback = Some(trimmed.to_string());
            }
        }
        if fallback.is_some() {
            return fallback;
        }
    }
    None
}

fn style_priority(face: &Face<'_>) -> u32 {
    let mut score = 0u32;

    if face.is_italic() || face.is_oblique() {
        score += 1000;
    }

    score += match face.weight() {
        Weight::Normal => 0,
        Weight::Medium => 10,
        Weight::Light => 20,
        Weight::SemiBold => 30,
        Weight::Bold => 40,
        _ => 60,
    };

    if face.width() != Width::Normal {
        score += 50;
    }

    if let Some(subfamily) = extract_subfamily_name(face) {
        let lower = subfamily.to_ascii_lowercase();
        if lower == "regular" || lower == "book" || lower == "roman" || lower == "normal" {
            // Best possible upright style.
        } else if lower.contains("retina") {
            score += 5;
        } else if lower.contains("italic") || lower.contains("oblique") {
            score += 1000;
        } else {
            score += 15;
        }
    }

    score
}

fn extract_subfamily_name(face: &Face<'_>) -> Option<String> {
    for target_id in [name_id::TYPOGRAPHIC_SUBFAMILY, name_id::SUBFAMILY] {
        for name in face.names() {
            if name.name_id == target_id && name.is_unicode() {
                if let Some(s) = name.to_string() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
    }
    None
}
