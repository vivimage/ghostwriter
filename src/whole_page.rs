//! The whole page, not only the part of it on the screen.
//!
//! The screenshot shows what xochitl has on screen, which on a long page (one grown down by
//! writing past its bottom) is only a part of it. This renders the open page from its `.rm`
//! file with amatl (a reimplementation of xochitl's own stroke rendering) and draws its typed
//! text with the fonts compiled into xochitl. Which page is open, and where on it the screen
//! is, comes from matching each candidate page against the screenshot.
use std::path::{Path, PathBuf};
use std::time::Instant;

use amatl::format::{Rect, Scene};
use amatl::render::{anchor_offsets, content_rect, images, Paper, Renderer, DPI};
use amatl::text::{layout, to_px, Fonts, Layout};
use anyhow::{anyhow, Result};
use image::{imageops::FilterType, RgbImage};
use log::{debug, info};
use resvg::tiny_skia::{self, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};

use crate::device::{DeviceModel, VIRTUAL_WIDTH};

pub const XOCHITL_DIR: &str = "/home/root/.local/share/remarkable/xochitl";
const XOCHITL_CONF: &str = "/home/root/.config/remarkable/xochitl.conf";
const XOCHITL_BIN: &str = "/usr/bin/xochitl";
pub const FONTS_DIR: &str = "/home/root/.cache/ghostwriter/fonts";
/// xochitl's own fonts are Latin only: other scripts (Cyrillic among them) come from the
/// system's Noto Sans.
const FALLBACK_FONT: &str = "/usr/share/fonts/ttf/noto/NotoSans-VariableFont_wdth,wght.ttf";

/// How many of the open document's pages are tried against the screen, most recently
/// changed first (plus the page xochitl last noted as open).
const CANDIDATES: usize = 6;
/// Side of a cell of the grid the page and the screen are compared on, in device pixels.
/// xochitl shows a page at one device pixel per page pixel (unless zoomed), so the two
/// line up on it.
const CELL: f64 = 24.0;
/// How far from where it is expected (flush left, or centred) the page may sit across the
/// screen, in cells.
const SLACK: i32 = 2;
/// Share of inked cells the page and the screen must have in common to count as a match.
const MIN_SCORE: f32 = 0.35;
/// No more pages are tried once this much time has gone by: the open page is nearly always
/// among the first (the one xochitl noted, then the most recently changed).
const BUDGET: std::time::Duration = std::time::Duration::from_millis(2500);
/// A match this good ends the search.
const SURE_SCORE: f32 = 0.6;
/// A page taller than this (at the virtual page's width) is scaled down to fit it.
const MAX_HEIGHT: u32 = 6144;

/// The open page, whole, and where the screen is on it.
pub struct WholePage {
    /// The page at the virtual page's width (768 px), white background.
    pub image: RgbImage,
    /// The rows of `image` the screen shows.
    pub screen_top: u32,
    pub screen_bottom: u32,
    pub document: String,
    pub page: String,
    pub score: f32,
}

impl WholePage {
    /// Whether the page holds more than the screen shows.
    pub fn reaches_past_screen(&self) -> bool {
        self.screen_top > 8 || self.image.height() > self.screen_bottom + 8
    }

    pub fn png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.image.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)?;
        Ok(out)
    }
}

/// Find the open page in the screenshot (scaled to the virtual page) and render it whole.
/// `None` when it can't be told which page is open, or the page has no file yet.
pub fn locate(screen: &RgbImage) -> Result<Option<WholePage>> {
    let started = Instant::now();
    let document = open_document()?;
    let pages = candidate_pages(&document)?;
    if pages.is_empty() {
        info!("Whole page: document {document} has no page files yet");
        return Ok(None);
    }
    xochitl_fonts_ready();
    let mut fonts = Fonts::new(FONTS_DIR);
    // The screen as xochitl shows the page: upright, or turned a quarter either way when the
    // tablet is held in landscape (the page is then centred across the screen's long side)
    let device_width = DeviceModel::detect().page_size().0 as f64;
    let screen_cell = CELL * screen.width() as f64 / device_width;
    let screens = [
        Grid::of(screen, screen_cell),
        Grid::of(&image::imageops::rotate90(screen), screen_cell),
        Grid::of(&image::imageops::rotate270(screen), screen_cell),
    ];
    // (score, page row of the screen's top in device px, screen height in device px, page, render)
    let mut best: Option<(f32, f64, f64, String, RgbImage)> = None;
    for page in &pages {
        if started.elapsed() > BUDGET {
            debug!("Whole page: out of time, {page} and the rest not tried");
            break;
        }
        let path = Path::new(XOCHITL_DIR).join(&document).join(format!("{page}.rm"));
        let image_dir = Path::new(XOCHITL_DIR).join(&document).join(page);
        let rendered = match std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|d| render(&d, &mut fonts, Some(&image_dir)))
        {
            Ok(r) => r,
            Err(e) => {
                debug!("Whole page: {page} not rendered: {e}");
                continue;
            }
        };
        let page_grid = Grid::of(&rendered, CELL);
        let (score, row, rows) = screens
            .iter()
            .map(|s| {
                let (score, _, row) = s.find_in(&page_grid);
                (score, row, s.h)
            })
            .fold((0.0, 0, 0), |a, b| if b.0 > a.0 { b } else { a });
        debug!("Whole page: {page} matches {score:.2} at grid row {row}");
        if best.as_ref().is_none_or(|b| score > b.0) {
            best = Some((score, row as f64 * CELL, rows as f64 * CELL, page.clone(), rendered));
        }
        if score >= SURE_SCORE {
            break;
        }
    }
    let Some((score, top, height, page, rendered)) = best else {
        return Ok(None);
    };
    if score < MIN_SCORE {
        info!(
            "Whole page: no page of {document} matches the screen (best {score:.2}), after {:?}",
            started.elapsed()
        );
        return Ok(None);
    }
    let k = VIRTUAL_WIDTH as f64 / rendered.width() as f64;
    let mut image = scale_to_virtual_width(&rendered);
    let (mut screen_top, mut screen_bottom) = ((top * k) as u32, ((top + height) * k) as u32);
    if image.height() > MAX_HEIGHT {
        let k = MAX_HEIGHT as f64 / image.height() as f64;
        let w = (image.width() as f64 * k).round() as u32;
        image = image::imageops::resize(&image, w, MAX_HEIGHT, FilterType::Triangle);
        screen_top = (screen_top as f64 * k) as u32;
        screen_bottom = (screen_bottom as f64 * k) as u32;
    }
    screen_bottom = screen_bottom.min(image.height());
    info!(
        "Whole page: {document}/{page}, {}x{} px, screen at rows {screen_top}-{screen_bottom} (match {score:.2}), after {:?}",
        image.width(),
        image.height(),
        started.elapsed()
    );
    Ok(Some(WholePage {
        image,
        screen_top,
        screen_bottom,
        document,
        page,
        score,
    }))
}

fn xochitl_fonts_ready() {
    match crate::xochitl_fonts::ensure(Path::new(XOCHITL_BIN), Path::new(FONTS_DIR)) {
        Ok(0) => info!("Whole page: no fonts found in {XOCHITL_BIN}; typed text is left out"),
        Ok(n) => debug!("Whole page: {n} fonts in {FONTS_DIR}"),
        Err(e) => info!("Whole page: fonts not extracted ({e}); typed text is left out"),
    }
}

/// The document open in xochitl: `LastOpen` in its settings.
fn open_document() -> Result<String> {
    let conf = std::fs::read_to_string(XOCHITL_CONF)?;
    conf.lines()
        .find_map(|l| l.strip_prefix("LastOpen="))
        .map(|v| v.trim().trim_start_matches("@ByteArray(").trim_end_matches(')').to_string())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("no LastOpen in {XOCHITL_CONF}"))
}

/// Pages of `document` worth trying: the page xochitl last noted as open, then the most
/// recently changed ones.
fn candidate_pages(document: &str) -> Result<Vec<String>> {
    let dir = Path::new(XOCHITL_DIR).join(document);
    let mut files: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            (path.extension()? == "rm").then_some(())?;
            let id = path.file_stem()?.to_str()?.to_string();
            Some((e.metadata().ok()?.modified().ok()?, id))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let mut pages: Vec<String> = Vec::new();
    if let Some(noted) = last_opened_page(document) {
        if files.iter().any(|(_, id)| *id == noted) {
            pages.push(noted);
        }
    }
    for (_, id) in files {
        if pages.len() >= CANDIDATES {
            break;
        }
        if !pages.contains(&id) {
            pages.push(id);
        }
    }
    Ok(pages)
}

/// The page `lastOpenedPage` in the document's metadata points at, among its pages.
fn last_opened_page(document: &str) -> Option<String> {
    let read = |ext: &str| -> Option<serde_json::Value> {
        let path = PathBuf::from(XOCHITL_DIR).join(format!("{document}.{ext}"));
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let index = read("metadata")?.get("lastOpenedPage")?.as_u64()? as usize;
    let content = read("content")?;
    let pages = content.get("cPages")?.get("pages")?.as_array()?;
    pages
        .iter()
        .filter(|p| p.get("deleted").is_none())
        .nth(index)
        .and_then(|p| p.get("id")?.as_str().map(str::to_string))
}

/// A page from its `.rm` file (v6), at device resolution, on white: grown down (or widened)
/// to hold its content as xochitl does. `image_dir` is the page's folder of images placed on
/// it (`<document>/<page>/`), if any.
pub fn render(rm: &[u8], fonts: &mut Fonts, image_dir: Option<&Path>) -> Result<RgbImage> {
    let started = Instant::now();
    let sc = Scene::parse(rm).map_err(|e| anyhow!("{e}"))?;
    debug!("Whole page: parsed in {:?}", started.elapsed());
    let paper = Paper::of(&sc).unwrap_or(Paper::RM2);
    let text_layout = sc.text.as_ref().map(|t| layout(t, fonts));
    let offsets = anchor_offsets(&sc, text_layout.as_ref().unwrap_or(&Layout::default()));
    let content = content_rect(&sc, &offsets);
    let (pw, h) = page_size(paper, content, sc.text.as_ref().map(|t| (t.y, text_layout.as_ref().unwrap())));
    let ph = h.ceil() as u32;

    let mut r = Renderer::new(pw, ph);
    r.offsets = offsets;
    if let Some(rect) = content {
        r.align_to(rect);
        r.draw_scene(&sc);
    }
    debug!("Whole page: {pw}x{ph} px of strokes after {:?}", started.elapsed());

    // Images under the ink, then the strokes (premultiplied ARGB) over them
    let mut pixmap = Pixmap::new(pw, ph).ok_or_else(|| anyhow!("page of {pw}x{ph} px"))?;
    pixmap.fill(tiny_skia::Color::WHITE);
    if let Some(dir) = image_dir {
        draw_images(&mut pixmap, &sc, &r.offsets, pw as f32 / 2.0, dir);
    }
    for (dst, &p) in pixmap.data_mut().chunks_exact_mut(4).zip(&r.canvas.px) {
        let a = p >> 24;
        if a == 0 {
            continue;
        }
        // Source over: premultiplied source plus the destination times what it lets through
        let keep = 255 - a;
        for (d, s) in dst.iter_mut().zip([(p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff, a]) {
            *d = (s + (*d as u32 * keep + 127) / 255) as u8;
        }
    }
    drop(r);

    if let (Some(t), Some(l)) = (&sc.text, &text_layout) {
        draw_text(&mut pixmap, (pw as f32 / 2.0 + t.x as f32, t.y as f32), l, fonts);
    }

    debug!("Whole page: composed after {:?}", started.elapsed());
    // Opaque throughout (white underneath), so premultiplied is plain RGB
    let rgb: Vec<u8> = pixmap.data().chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    RgbImage::from_raw(pw, ph, rgb).ok_or_else(|| anyhow!("page of {pw}x{ph} px"))
}

/// Images placed on the page (pasted, or captured with the capture tool), under the ink.
fn draw_images(pixmap: &mut Pixmap, sc: &Scene, offsets: &amatl::render::Offsets, centre: f32, dir: &Path) {
    for (item, o, _) in images(sc, offsets) {
        let Some(file) = sc.images.get(&item.image.value).map(|r| r.file.value.clone()) else {
            continue;
        };
        let picture = match image::open(dir.join(&file)) {
            Ok(p) => p.to_rgba8(),
            Err(e) => {
                debug!("Whole page: image {file} not drawn: {e}");
                continue;
            }
        };
        let (w, h) = picture.dimensions();
        let Some(texture) = to_pixmap(&picture) else {
            continue;
        };
        // The mesh's first triangle gives the mapping from the picture to the page
        let corners: Vec<_> = item.indices.iter().take(3).filter_map(|&i| item.vertices.get(i as usize)).collect();
        let [a, b, c] = corners[..] else {
            continue;
        };
        let t = |v: &amatl::format::Vertex| (v.u as f64 * w as f64, v.v as f64 * h as f64);
        let p = |v: &amatl::format::Vertex| ((centre + v.x + o.0) as f64, (v.y + o.1) as f64);
        let Some(transform) = affine([t(a), t(b), t(c)], [p(a), p(b), p(c)]) else {
            continue;
        };
        let paint = PixmapPaint {
            quality: tiny_skia::FilterQuality::Bilinear,
            ..PixmapPaint::default()
        };
        pixmap.draw_pixmap(0, 0, texture.as_ref(), &paint, transform, None);
    }
}

fn to_pixmap(picture: &image::RgbaImage) -> Option<Pixmap> {
    let mut out = Pixmap::new(picture.width(), picture.height())?;
    for (dst, p) in out.pixels_mut().iter_mut().zip(picture.pixels()) {
        *dst = tiny_skia::ColorU8::from_rgba(p[0], p[1], p[2], p[3]).premultiply();
    }
    Some(out)
}

/// The affine transform taking three points `from` to three points `to`.
fn affine(from: [(f64, f64); 3], to: [(f64, f64); 3]) -> Option<Transform> {
    let (u1, v1) = (from[1].0 - from[0].0, from[1].1 - from[0].1);
    let (u2, v2) = (from[2].0 - from[0].0, from[2].1 - from[0].1);
    let det = u1 * v2 - u2 * v1;
    if det.abs() < 1e-9 {
        return None;
    }
    let (x1, y1) = (to[1].0 - to[0].0, to[1].1 - to[0].1);
    let (x2, y2) = (to[2].0 - to[0].0, to[2].1 - to[0].1);
    // [sx kx; ky sy] = [x1 x2; y1 y2] * inverse([u1 u2; v1 v2])
    let (sx, kx) = ((x1 * v2 - x2 * v1) / det, (x2 * u1 - x1 * u2) / det);
    let (ky, sy) = ((y1 * v2 - y2 * v1) / det, (y2 * u1 - y1 * u2) / det);
    let tx = to[0].0 - sx * from[0].0 - kx * from[0].1;
    let ty = to[0].1 - ky * from[0].0 - sy * from[0].1;
    Some(Transform::from_row(sx as f32, ky as f32, kx as f32, sy as f32, tx as f32, ty as f32))
}

/// The page's size: the paper, grown down past content below its bottom (and widened when
/// content reaches past its sides), as amatl's exporter does after xochitl.
fn page_size(paper: Paper, content: Option<Rect>, text: Option<(f64, &Layout)>) -> (u32, f64) {
    const MARGIN: f64 = 5.0 / 25.4 * DPI;
    let mut rect = content.unwrap_or_default();
    if let Some((ty, l)) = text {
        if let Some(last) = l.lines.last() {
            let bottom = ty + to_px(last.baseline) as f64 + last.format.px as f64 * 0.3;
            if content.is_none() {
                rect.y = ty;
            }
            rect.h = rect.h.max(bottom - rect.y);
        }
    }
    let (mut w, h) = (paper.w, paper.h as f64);
    if rect.x <= -(w as f64) / 2.0 - MARGIN || w as f64 / 2.0 + MARGIN <= rect.right() {
        w = paper.h;
    }
    let bottom = rect.bottom();
    (w, if h + MARGIN < bottom { bottom + MARGIN } else { h })
}

/// Typed text in black, its list markers and the strikeouts of checked to-dos.
fn draw_text(pixmap: &mut Pixmap, origin: (f32, f32), l: &Layout, fonts: &mut Fonts) {
    let mut paint = Paint::default();
    paint.set_color_rgba8(0, 0, 0, 255);
    paint.anti_alias = true;
    let fallback = std::fs::read(FALLBACK_FONT).ok();
    let fallback = fallback.as_deref().and_then(|d| FontRef::new(d).ok());
    for line in l.lines.iter().chain(&l.markers) {
        let baseline = origin.1 + to_px(line.baseline);
        let size = Size::new(line.format.px as f32);
        for g in &line.glyphs {
            let Some(data) = fonts.data(line.format.font(g.flags)) else {
                continue;
            };
            let Ok(font) = FontRef::new(&data) else {
                continue;
            };
            let x = origin.0 + to_px(g.x);
            if g.id != 0 {
                fill_glyph(pixmap, &paint, &font, GlyphId::new(g.id as u32), size, x, baseline);
                continue;
            }
            // A character the font lacks: from the fallback, one after the other
            let Some(fallback) = &fallback else {
                continue;
            };
            let metrics = fallback.glyph_metrics(size, LocationRef::default());
            let mut x = x;
            for c in g.text.chars() {
                let Some(id) = fallback.charmap().map(c) else {
                    continue;
                };
                fill_glyph(pixmap, &paint, fallback, id, size, x, baseline);
                x += metrics.advance_width(id).unwrap_or(0.0);
            }
        }
    }
    for rule in &l.rules {
        let mut pb = PathBuilder::new();
        let y = origin.1 + rule.y as f32;
        pb.move_to(origin.0 + rule.x0, y);
        pb.line_to(origin.0 + rule.x1, y);
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width: rule.width,
                ..Stroke::default()
            };
            pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }
}

fn fill_glyph(pixmap: &mut Pixmap, paint: &Paint, font: &FontRef, id: GlyphId, size: Size, x: f32, y: f32) {
    let Some(outline) = font.outline_glyphs().get(id) else {
        return;
    };
    let mut pen = GlyphPen {
        path: PathBuilder::new(),
        x,
        y,
    };
    if outline.draw(DrawSettings::unhinted(size, LocationRef::default()), &mut pen).is_err() {
        return;
    }
    if let Some(path) = pen.path.finish() {
        pixmap.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}

/// Glyph outlines (y up, in px) into a path on the page (y down).
struct GlyphPen {
    path: PathBuilder,
    x: f32,
    y: f32,
}

impl OutlinePen for GlyphPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.x + x, self.y - y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.x + x, self.y - y);
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        self.path.quad_to(self.x + cx, self.y - cy, self.x + x, self.y - y);
    }
    fn curve_to(&mut self, c0x: f32, c0y: f32, c1x: f32, c1y: f32, x: f32, y: f32) {
        self.path
            .cubic_to(self.x + c0x, self.y - c0y, self.x + c1x, self.y - c1y, self.x + x, self.y - y);
    }
    fn close(&mut self) {
        self.path.close();
    }
}

fn scale_to_virtual_width(page: &RgbImage) -> RgbImage {
    let h = (page.height() as u64 * VIRTUAL_WIDTH as u64 / page.width() as u64) as u32;
    image::imageops::resize(page, VIRTUAL_WIDTH, h.max(1), FilterType::Triangle)
}

/// Inked cells of an image, a row of up to 128 cells per bit set.
struct Grid {
    w: u32,
    h: u32,
    rows: Vec<u128>,
}

impl Grid {
    /// Cells of `cell` pixels; one is inked when enough of it is dark: a stroke, not a
    /// template dot or line.
    fn of(image: &RgbImage, cell: f64) -> Grid {
        let w = ((image.width() as f64 / cell).ceil() as u32).clamp(1, 128);
        let h = ((image.height() as f64 / cell).ceil() as u32).max(1);
        let mut dark = vec![0u32; (w * h) as usize];
        for (x, y, p) in image.enumerate_pixels() {
            if (p[0] as u32 + p[1] as u32 + p[2] as u32) < 3 * 110 {
                let (cx, cy) = ((x as f64 / cell) as u32, (y as f64 / cell) as u32);
                dark[(cy.min(h - 1) * w + cx.min(w - 1)) as usize] += 1;
            }
        }
        let enough = ((cell * cell * 0.04).round() as u32).max(3);
        let rows = dark
            .chunks(w as usize)
            .map(|r| r.iter().enumerate().fold(0u128, |acc, (i, &n)| acc | (((n >= enough) as u128) << i)))
            .collect();
        Grid { w, h, rows }
    }

    /// The best match of this (the screen) on `page`: the share of inked cells in common
    /// (intersection over union, over the screen), the page's column at the screen's left
    /// (negative when the page sits right of the screen's left edge) and its row at the
    /// screen's top. The page is tried flush left and centred, give or take `SLACK` cells.
    fn find_in(&self, page: &Grid) -> (f32, i32, u32) {
        let centred = (page.w as i32 - self.w as i32) / 2;
        let mut shifts: Vec<i32> = (-SLACK..=SLACK).flat_map(|d| [d, centred + d]).collect();
        shifts.sort_unstable();
        shifts.dedup();
        // xochitl scrolls past a page's last content into blank paper: the page continues
        // blank for up to a screen below the render
        let page_rows: Vec<u128> = page.rows.iter().copied().chain(std::iter::repeat_n(0, self.h as usize)).collect();
        let page_h = page_rows.len() as u32;
        let rows = self.h;
        let mask = if self.w == 128 { u128::MAX } else { (1u128 << self.w) - 1 };
        let mut best = (0.0, 0, 0);
        for &dx in &shifts {
            // The page row moved to screen columns: page column c lands on screen column c - dx
            let shifted: Vec<u128> = page_rows
                .iter()
                .map(|&r| if dx >= 0 { r >> dx as u32 } else { r.checked_shl((-dx) as u32).unwrap_or(0) } & mask)
                .collect();
            for top in 0..=page_h - rows {
                let (mut both, mut either) = (0u32, 0u32);
                for y in 0..rows as usize {
                    let (a, b) = (self.rows[y], shifted[top as usize + y]);
                    both += (a & b).count_ones();
                    either += (a | b).count_ones();
                }
                let score = if either == 0 { 0.0 } else { both as f32 / either as f32 };
                if score > best.0 {
                    best = (score, dx, top);
                }
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(rows: &[&str]) -> Grid {
        let w = rows[0].len() as u32;
        let rows: Vec<u128> = rows
            .iter()
            .map(|r| r.chars().enumerate().fold(0, |acc, (i, c)| acc | (((c == '#') as u128) << i)))
            .collect();
        Grid { w, h: rows.len() as u32, rows }
    }

    #[test]
    fn finds_the_screen_further_down_the_page() {
        let page = grid(&["#...", "....", ".##.", "...#", "#..."]);
        let screen = grid(&[".##.", "...#"]);
        assert_eq!(screen.find_in(&page), (1.0, 0, 2));
    }

    #[test]
    fn finds_a_page_centred_on_a_wider_screen() {
        let page = grid(&["#..#", ".##.", "#...", "...."]);
        let screen = grid(&["..##..", ".#....", "......"]);
        assert_eq!(screen.find_in(&page), (1.0, -1, 1));
    }

    #[test]
    fn maps_three_points_onto_three_points() {
        let t = affine([(0.0, 0.0), (10.0, 0.0), (0.0, 20.0)], [(5.0, 7.0), (25.0, 7.0), (5.0, 47.0)]).unwrap();
        let mut p = [tiny_skia::Point::from_xy(10.0, 20.0)];
        t.map_points(&mut p);
        assert_eq!((p[0].x, p[0].y), (25.0, 47.0));
    }

    #[test]
    fn finds_the_screen_scrolled_past_the_last_content() {
        let page = grid(&["#...", ".##.", "#..#"]);
        let screen = grid(&["#..#", "....", "...."]);
        assert_eq!(screen.find_in(&page), (1.0, 0, 2));
    }

    #[test]
    fn a_blank_screen_matches_nothing() {
        let page = grid(&["#...", "...."]);
        let screen = grid(&["....", "...."]);
        assert_eq!(screen.find_in(&page).0, 0.0);
    }
}
