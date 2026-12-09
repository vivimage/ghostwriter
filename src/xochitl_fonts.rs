//! The TrueType fonts compiled into the xochitl binary (as Qt resources): the fonts typed text
//! on a page is set in. The scan is amatl's `rmexport extract-fonts` (CC0,
//! https://github.com/er-azh/amatl), kept here so the tablet can extract them itself.
use std::path::Path;

use anyhow::Result;
use skrifa::{raw::TableProvider, string::StringId, FontRef, MetadataProvider};

/// Each TrueType font stored whole in `bin`, as (PostScript name, file bytes).
pub fn fonts(bin: &[u8]) -> Vec<(String, Vec<u8>)> {
    let be16 = |i: usize| bin.get(i..i + 2).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize);
    let be32 = |i: usize| bin.get(i..i + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = bin[at..].windows(4).position(|w| w == [0, 1, 0, 0]).map(|i| i + at) {
        at = i + 1;
        let Some(n) = be16(i + 4).filter(|n| (4..=64).contains(n)) else {
            continue;
        };
        // The header's searchRange is 16 * the largest power of two <= numTables.
        if be16(i + 6) != Some(16 << n.ilog2()) {
            continue;
        }
        let mut end = 0;
        let mut ok = true;
        for t in 0..n {
            let r = i + 12 + t * 16;
            let tag = bin.get(r..r + 4).unwrap_or(&[0]);
            match (be32(r + 8), be32(r + 12)) {
                (Some(off), Some(len)) if tag.iter().all(|c| c.is_ascii_graphic() || *c == b' ') => end = end.max(off + len),
                _ => ok = false,
            }
        }
        let Some(data) = bin.get(i..i + end).filter(|_| ok) else {
            continue;
        };
        let Ok(font) = FontRef::new(data) else {
            continue;
        };
        if font.glyf().is_err() {
            continue;
        }
        let Some(name) = font.localized_strings(StringId::POSTSCRIPT_NAME).english_or_first() else {
            continue;
        };
        let name: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        if !name.is_empty() {
            out.push((name, data.to_vec()));
            at = i + end;
        }
    }
    out
}

/// Make sure `dir` holds the fonts of the `xochitl` binary, extracting them on first use.
/// Returns how many fonts are there.
pub fn ensure(xochitl: &Path, dir: &Path) -> Result<usize> {
    let present = std::fs::read_dir(dir)
        .map(|d| d.filter_map(|e| e.ok()).filter(|e| e.path().extension().is_some_and(|x| x == "ttf")).count())
        .unwrap_or(0);
    if present > 0 {
        return Ok(present);
    }
    let bin = std::fs::read(xochitl)?;
    let found = fonts(&bin);
    std::fs::create_dir_all(dir)?;
    for (name, data) in &found {
        std::fs::write(dir.join(format!("{name}.ttf")), data)?;
    }
    Ok(found.len())
}
