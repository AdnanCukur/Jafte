//! Editor fonts: Menlo as the primary monospace font (egui's Hack after it),
//! then Apple Symbols, then a big CJK fallback (Arial Unicode) that is read
//! on a background thread so it never delays the first frame. Missing font
//! files are skipped silently.

use std::sync::Arc;

use egui::epaint::text::{FontInsert, FontPriority, InsertFontFamily};
use egui::{FontData, FontFamily};

/// Primary monospace font (file, face index). Small (about 2 MB) and read
/// synchronously: it decides the column width, so it must be there for the
/// first frame.
pub const MONO_FONT: (&str, u32) = ("/System/Library/Fonts/Menlo.ttc", 0);
/// Symbols egui's fonts lack (e.g. `⌘`).
pub const SYMBOL_FONT: &str = "/System/Library/Fonts/Apple Symbols.ttf";
/// CJK / wide-coverage fallback (about 23 MB): loaded in the background.
pub const CJK_FONT: &str = "/System/Library/Fonts/Supplemental/Arial Unicode.ttf";

fn read(path: &str, index: u32) -> Option<FontData> {
    let bytes = std::fs::read(path).ok()?;
    Some(FontData::from_blob(Arc::new(bytes), index))
}

fn insert(
    ctx: &egui::Context,
    name: &str,
    data: FontData,
    families: &[(FontFamily, FontPriority)],
) {
    let families = families
        .iter()
        .map(|(family, priority)| InsertFontFamily {
            family: family.clone(),
            priority: *priority,
        })
        .collect();
    ctx.add_font(FontInsert::new(name, data, families));
}

/// Installs Menlo (primary monospace) and Apple Symbols (fallback).
pub fn install_primary(ctx: &egui::Context) {
    if let Some(d) = read(MONO_FONT.0, MONO_FONT.1) {
        insert(
            ctx,
            "Menlo",
            d,
            &[(FontFamily::Monospace, FontPriority::Highest)],
        );
    }
    if let Some(d) = read(SYMBOL_FONT, 0) {
        insert(
            ctx,
            SYMBOL_FONT,
            d,
            &[
                (FontFamily::Proportional, FontPriority::Lowest),
                (FontFamily::Monospace, FontPriority::Lowest),
            ],
        );
    }
}

/// Installs the CJK fallback now (blocking); `false` if it is missing.
pub fn install_cjk(ctx: &egui::Context) -> bool {
    let Some(d) = read(CJK_FONT, 0) else {
        return false;
    };
    insert(
        ctx,
        CJK_FONT,
        d,
        &[
            (FontFamily::Proportional, FontPriority::Lowest),
            (FontFamily::Monospace, FontPriority::Lowest),
        ],
    );
    true
}

/// All fonts: the primary ones now, the CJK fallback from a background
/// thread, which requests a repaint once it is installed (egui rebuilds its
/// fonts and galley cache at the start of the next pass; rows keep only
/// text, so nothing stale is painted).
pub fn install(ctx: &egui::Context) {
    install_primary(ctx);
    let ctx = ctx.clone();
    let _ = std::thread::Builder::new()
        .name("jafte-cjk-font".into())
        .spawn(move || {
            if install_cjk(&ctx) {
                ctx.request_repaint();
            }
        });
}

/// All fonts, synchronously (tests, renders, benchmarks).
pub fn install_blocking(ctx: &egui::Context) {
    install_primary(ctx);
    install_cjk(ctx);
}
