//! Working out where typed text can start without landing on what is already on the page.
//!
//! reMarkable keeps all typed text of a page in one block that flows down from the top,
//! and new text goes to the end of that block. It takes no notice of handwriting: on a
//! page with a handwritten question at the top, an answer typed as it is would be set
//! right across the question.
//!
//! The functions here read screenshots (scaled to the virtual page) to find the line the
//! text cursor is on and the lowest handwriting below it. The caller then presses Enter
//! until the cursor is past that handwriting.

use image::RgbImage;

/// Darker than this, a pixel counts as drawn on. Well above the middle: a pen line is
/// thinner than a pixel of the scaled screenshot, and where it runs between two rows
/// or columns it comes out as a mid grey.
const DARK_BELOW: u8 = 200;

/// Rows of changed pixels this close together belong to the same line of text
const BAND_GAP: u32 = 6;

/// Fewer changed pixels than this in a band is noise, not a line of text
const BAND_MIN_PIXELS: u32 = 6;

/// When more than this share of the page changed between two screenshots, or more
/// bands than typing can account for, the page was scrolled or redrawn and the
/// difference says nothing about the cursor
const MAX_CHANGED_SHARE: f32 = 0.004;
const MAX_BANDS: usize = 3;

/// Typed text starts this far in from the left edge, as a share of the page width.
/// Left of it are the tablet's toolbar and the handle of the paragraph being typed.
const TEXT_COLUMN_LEFT: f32 = 0.135;

/// Typed text ends this far in from the left edge. Right of it is the bar that shows
/// while the page is being scrolled.
const TEXT_COLUMN_RIGHT: f32 = 0.94;

/// The text cursor is asked for this far below the content, as a share of the page
/// height: a little over one line of text, so that the line clears the content.
const TAP_BELOW_CONTENT: f32 = 0.047;

/// The lowest row, as a share of the page height, where a tap still places the text
/// cursor. Lower down the tablet only puts it at the end of the text.
const LOWEST_TAP: f32 = 0.88;

/// Connected dark pixels fewer than this are a dot of the page template, not content.
/// With `DARK_BELOW` as it is, a dot of dotted paper comes to four pixels at most.
const CONTENT_MIN_PIXELS: usize = 8;

/// A row or column that is dark over more than this share of its length is a line of
/// the page template (ruled or squared paper)
const TEMPLATE_LINE_SHARE: f32 = 0.5;

/// Which pixels of a screenshot are dark
#[derive(Clone, Debug, PartialEq)]
pub struct Ink {
    width: u32,
    height: u32,
    dark: Vec<bool>,
}

/// The part of the page that changed when something was typed: one line of text
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    pub top: u32,
    pub bottom: u32,
    pub left: u32,
    pub right: u32,
}

impl Band {
    pub fn height(&self) -> u32 {
        self.bottom - self.top + 1
    }
}

impl Ink {
    pub fn from_image(image: &RgbImage) -> Self {
        let dark = image.pixels().map(|pixel| pixel[0] < DARK_BELOW).collect();
        Self {
            width: image.width(),
            height: image.height(),
            dark,
        }
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    fn at(&self, x: u32, y: u32) -> bool {
        self.dark[(y * self.width + x) as usize]
    }

    fn clear(&mut self, x: u32, y: u32) {
        self.dark[(y * self.width + x) as usize] = false;
    }

    /// Take out the lines of ruled and squared paper, which would otherwise count as content
    fn without_template_lines(&self) -> Self {
        let mut cleaned = self.clone();
        for y in 0..self.height {
            let dark = (0..self.width).filter(|&x| self.at(x, y)).count();
            if dark as f32 > self.width as f32 * TEMPLATE_LINE_SHARE {
                (0..self.width).for_each(|x| cleaned.clear(x, y));
            }
        }
        for x in 0..self.width {
            let dark = (0..self.height).filter(|&y| self.at(x, y)).count();
            if dark as f32 > self.height as f32 * TEMPLATE_LINE_SHARE {
                (0..self.height).for_each(|y| cleaned.clear(x, y));
            }
        }
        cleaned
    }
}

/// The lines of the page that differ between two screenshots, from the top down.
///
/// Returns `None` when so much changed that the page must have moved.
pub fn changed_bands(before: &Ink, after: &Ink) -> Option<Vec<Band>> {
    if before.width != after.width || before.height != after.height {
        return None;
    }

    let mut bands: Vec<(Band, u32)> = Vec::new();
    let mut changed_in_total = 0;
    for y in 0..before.height {
        let changed: Vec<u32> = (0..before.width).filter(|&x| before.at(x, y) != after.at(x, y)).collect();
        let (Some(&left), Some(&right)) = (changed.first(), changed.last()) else {
            continue;
        };
        changed_in_total += changed.len() as u32;

        match bands.last_mut() {
            Some((band, pixels)) if y <= band.bottom + BAND_GAP => {
                band.bottom = y;
                band.left = band.left.min(left);
                band.right = band.right.max(right);
                *pixels += changed.len() as u32;
            }
            _ => bands.push((
                Band {
                    top: y,
                    bottom: y,
                    left,
                    right,
                },
                changed.len() as u32,
            )),
        }
    }

    if changed_in_total as f32 > (before.width * before.height) as f32 * MAX_CHANGED_SHARE {
        return None;
    }
    let bands: Vec<Band> = bands
        .into_iter()
        .filter(|&(_, pixels)| pixels >= BAND_MIN_PIXELS)
        .map(|(band, _)| band)
        .collect();
    (bands.len() <= MAX_BANDS).then_some(bands)
}

/// The lowest row with content (handwriting, a drawing, typed text) at or below
/// `from_row`, looking only at the part of the page that typed text can reach.
/// What is inside `cursor`, the line being typed on, is not counted.
///
/// The dots and lines of the page template are not content.
pub fn lowest_content_row(page: &Ink, from_row: u32, cursor: Option<&Band>) -> Option<u32> {
    let mut page = page.without_template_lines();
    if let Some(cursor) = cursor {
        for y in cursor.top..=cursor.bottom.min(page.height - 1) {
            for x in cursor.left..=cursor.right.min(page.width - 1) {
                page.clear(x, y);
            }
        }
    }
    let from_column = (page.width as f32 * TEXT_COLUMN_LEFT) as u32;
    let to_column = (page.width as f32 * TEXT_COLUMN_RIGHT) as u32;

    // From the bottom up, the first group of connected dark pixels that is big enough
    // has its lowest pixel on the row being looked at.
    let mut seen = vec![false; page.dark.len()];
    for y in (from_row..page.height).rev() {
        for x in from_column..to_column {
            if !page.at(x, y) || seen[(y * page.width + x) as usize] {
                continue;
            }

            let lowest_row = y;
            let mut size = 0;
            let mut pending = vec![(x, y)];
            seen[(y * page.width + x) as usize] = true;
            while let Some((x, y)) = pending.pop() {
                size += 1;
                if size >= CONTENT_MIN_PIXELS {
                    return Some(lowest_row);
                }
                for (next_x, next_y) in neighbours(x, y) {
                    let inside = next_x >= from_column && next_x < to_column && next_y >= from_row && next_y < page.height;
                    if inside && page.at(next_x, next_y) && !seen[(next_y * page.width + next_x) as usize] {
                        seen[(next_y * page.width + next_x) as usize] = true;
                        pending.push((next_x, next_y));
                    }
                }
            }
        }
    }
    None
}

/// The eight pixels around one. Coordinates past the top or left edge wrap around to
/// huge values, which the caller's bounds check rejects.
fn neighbours(x: u32, y: u32) -> impl Iterator<Item = (u32, u32)> {
    const OFFSETS: [(i32, i32); 8] = [(-1, -1), (0, -1), (1, -1), (-1, 0), (1, 0), (-1, 1), (0, 1), (1, 1)];
    OFFSETS.into_iter().map(move |(dx, dy)| (x.wrapping_add_signed(dx), y.wrapping_add_signed(dy)))
}

/// The row to tap so that the text cursor lands below everything on `page`: tapping a
/// row puts the cursor on it, with blank lines added to get there. `None` for a page
/// with nothing on it.
///
/// When the content reaches the bottom of the screen, this is the lowest row a tap
/// works on; the cursor then still has to be moved further down with Enter.
pub fn row_to_tap(page: &Ink) -> Option<u32> {
    let content_bottom = lowest_content_row(page, 0, None)?;
    let below = content_bottom + (page.height as f32 * TAP_BELOW_CONTENT) as u32;
    Some(below.min((page.height as f32 * LOWEST_TAP) as u32))
}

/// How many times Enter has to be pressed for a cursor on `line` to get clear of content
/// that reaches down to `content_bottom`.
///
/// How far one Enter moves the cursor is taken to be twice the height of the line,
/// which is close for body text. The caller looks again afterwards.
pub fn enters_needed(line: &Band, content_bottom: u32) -> u32 {
    let step = line.height() as f32 * 2.0;
    // Leave some air between the content and the text
    let clear_from = content_bottom as f32 + step / 3.0;
    ((clear_from - line.top as f32) / step).ceil().max(0.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: u32 = 200;
    const HEIGHT: u32 = 300;

    fn blank() -> Ink {
        Ink {
            width: WIDTH,
            height: HEIGHT,
            dark: vec![false; (WIDTH * HEIGHT) as usize],
        }
    }

    fn fill(ink: &mut Ink, x: std::ops::Range<u32>, y: std::ops::Range<u32>) {
        for y in y {
            for x in x.clone() {
                ink.dark[(y * WIDTH + x) as usize] = true;
            }
        }
    }

    /// A page with a dot every 20 pixels, like dotted paper
    fn dotted() -> Ink {
        let mut page = blank();
        for y in (5..HEIGHT).step_by(20) {
            for x in (5..WIDTH).step_by(20) {
                fill(&mut page, x..x + 2, y..y + 1);
            }
        }
        page
    }

    fn line_at(top: u32) -> Band {
        Band {
            top,
            bottom: top + 11,
            left: 30,
            right: 60,
        }
    }

    #[test]
    fn typing_shows_up_as_one_band() {
        let before = dotted();
        let mut after = before.clone();
        // A paragraph handle in the margin and two letters, on the same line
        fill(&mut after, 30..40, 52..60);
        fill(&mut after, 50..58, 50..62);

        assert_eq!(
            changed_bands(&before, &after),
            Some(vec![Band {
                top: 50,
                bottom: 61,
                left: 30,
                right: 57
            }])
        );
        assert_eq!(changed_bands(&before, &before), Some(vec![]));
    }

    #[test]
    fn a_cursor_that_moved_shows_up_as_two_bands() {
        let mut before = blank();
        fill(&mut before, 50..58, 50..62);
        let mut after = blank();
        fill(&mut after, 50..58, 90..102);

        let bands = changed_bands(&before, &after).unwrap();
        assert_eq!(bands.iter().map(|band| band.top).collect::<Vec<_>>(), vec![50, 90]);
    }

    #[test]
    fn a_page_that_scrolled_gives_no_bands() {
        let before = dotted();
        let mut after = blank();
        fill(&mut after, 0..WIDTH, 100..110);
        assert_eq!(changed_bands(&before, &after), None);
    }

    #[test]
    fn a_page_that_scrolled_by_a_line_gives_no_bands() {
        // Few pixels change on dotted paper, but in many more places than typing explains
        let before = dotted();
        let mut after = blank();
        for y in (9..HEIGHT).step_by(20) {
            for x in (5..WIDTH).step_by(20) {
                fill(&mut after, x..x + 2, y..y + 1);
            }
        }
        assert_eq!(changed_bands(&before, &after), None);
    }

    #[test]
    fn handwriting_below_the_cursor_is_found() {
        let mut page = dotted();
        // A stroke from row 40 down to row 119
        fill(&mut page, 80..83, 40..120);
        assert_eq!(lowest_content_row(&page, 50, Some(&line_at(50))), Some(119));
        assert_eq!(lowest_content_row(&page, 0, None), Some(119));
        // Nothing but dots below a cursor that is already past it
        assert_eq!(lowest_content_row(&page, 130, Some(&line_at(130))), None);
    }

    #[test]
    fn the_page_template_is_not_content() {
        // Dots
        assert_eq!(lowest_content_row(&dotted(), 0, None), None);
        // Ruled and squared paper
        let mut page = blank();
        for y in (10..HEIGHT).step_by(25) {
            fill(&mut page, 0..WIDTH, y..y + 1);
        }
        for x in (10..WIDTH).step_by(25) {
            fill(&mut page, x..x + 1, 0..HEIGHT);
        }
        assert_eq!(lowest_content_row(&page, 0, None), None);
        // Handwriting on it still is
        fill(&mut page, 80..86, 150..158);
        assert_eq!(lowest_content_row(&page, 0, None), Some(157));
    }

    #[test]
    fn the_cursor_and_the_margin_are_not_content() {
        let mut page = blank();
        // A cursor inside the line, a toolbar left of where text goes and a scroll bar right of it
        fill(&mut page, 45..47, 50..62);
        fill(&mut page, 2..20, 20..80);
        fill(&mut page, 192..195, 200..260);
        assert_eq!(lowest_content_row(&page, 50, Some(&line_at(50))), None);
        // Without knowing the line, the cursor is content like anything else
        assert_eq!(lowest_content_row(&page, 0, None), Some(61));
    }

    #[test]
    fn the_tap_goes_just_below_the_content() {
        // Nothing on the page: no row to prefer
        assert_eq!(row_to_tap(&dotted()), None);
        // Handwriting down to row 119: a line's height below it
        let mut page = dotted();
        fill(&mut page, 80..83, 40..120);
        assert_eq!(row_to_tap(&page), Some(119 + 14));
        // More handwriting, down to the bottom: the lowest row a tap works on
        fill(&mut page, 120..123, 200..290);
        assert_eq!(row_to_tap(&page), Some(264));
    }

    #[test]
    fn enter_is_pressed_until_the_cursor_is_past_the_content() {
        // A line 12 rows high: one Enter is taken to move the cursor 24 rows
        let line = line_at(50);
        // Content ending well above the line needs none
        assert_eq!(enters_needed(&line, 20), 0);
        // Content ending on the line needs one
        assert_eq!(enters_needed(&line, 55), 1);
        // Content down to row 119 needs enough to pass it with some air
        assert_eq!(enters_needed(&line, 119), 4);
    }
}
