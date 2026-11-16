//! Working out where typed text can start without landing on what is already on the page.
//!
//! reMarkable keeps all typed text of a page in one block that flows down from the top,
//! and new text goes to the end of that block. It takes no notice of handwriting: on a
//! page with a handwritten question at the top, an answer typed as it is would be set
//! right across the question.
//!
//! Tapping a line of the page puts the text cursor on it, with blank lines added to get
//! there. So the screenshot (scaled to the virtual page) is searched for the lowest thing
//! on the page, and the caller taps just below it. A tap does not work in the bottom
//! part of the screen; when the content reaches into that, the caller taps as low as it
//! can and presses Enter to go the rest of the way.

use image::RgbImage;

/// Darker than this, a pixel counts as drawn on. Well above the middle: a pen line is
/// thinner than a pixel of the scaled screenshot, and where it runs between two rows
/// or columns it comes out as a mid grey.
const DARK_BELOW: u8 = 200;

/// Connected dark pixels fewer than this are a dot of the page template, not content.
/// With `DARK_BELOW` as it is, a dot of dotted paper comes to four pixels at most.
const CONTENT_MIN_PIXELS: usize = 8;

/// A row or column that is dark over more than this share of its length is a line of
/// the page template (ruled or squared paper)
const TEMPLATE_LINE_SHARE: f32 = 0.5;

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

/// How far Enter moves the text cursor in body text, as a share of the page height
const LINE_PITCH: f32 = 0.037;

/// Which pixels of a screenshot are dark
#[derive(Clone, Debug, PartialEq)]
pub struct Ink {
    width: u32,
    height: u32,
    dark: Vec<bool>,
}

/// Where typed text is to start so that it clears what is on the page
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStart {
    /// The row to tap: the tablet puts the text cursor on the line there
    pub tap_row: u32,
    /// How many times to press Enter after that, when the content reaches further down
    /// than a tap works
    pub enters: u32,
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

/// The lowest row with content (handwriting, a drawing, typed text), looking only at
/// the part of the page that typed text can reach.
///
/// The dots and lines of the page template are not content.
pub fn lowest_content_row(page: &Ink) -> Option<u32> {
    let page = page.without_template_lines();
    let from_column = (page.width as f32 * TEXT_COLUMN_LEFT) as u32;
    let to_column = (page.width as f32 * TEXT_COLUMN_RIGHT) as u32;

    // From the bottom up, the first group of connected dark pixels that is big enough
    // has its lowest pixel on the row being looked at.
    let mut seen = vec![false; page.dark.len()];
    for y in (0..page.height).rev() {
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
                    let inside = next_x >= from_column && next_x < to_column && next_y < page.height;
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

/// How to get the text cursor below everything on `page`. `None` for a page with
/// nothing on it.
///
/// Usually a tap just below the content does it. When the content reaches into the part
/// of the screen where a tap does not work, the tap goes as low as it can and Enter
/// takes the cursor the rest of the way; the page scrolls to follow it.
pub fn text_start(page: &Ink) -> Option<TextStart> {
    let content_bottom = lowest_content_row(page)?;
    let below_content = content_bottom + (page.height as f32 * TAP_BELOW_CONTENT) as u32;
    let lowest_tap = (page.height as f32 * LOWEST_TAP) as u32;
    if below_content <= lowest_tap {
        return Some(TextStart {
            tap_row: below_content,
            enters: 0,
        });
    }

    // The cursor lands on the line that holds the tapped row, and that line can start
    // almost a whole line above it: hence the one Enter more
    let pitch = page.height as f32 * LINE_PITCH;
    let past_content = (content_bottom as f32 + pitch / 3.0 - lowest_tap as f32).max(0.0);
    Some(TextStart {
        tap_row: lowest_tap,
        enters: (past_content / pitch).ceil() as u32 + 1,
    })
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
                fill(&mut page, x..x + 2, y..y + 2);
            }
        }
        page
    }

    #[test]
    fn the_lowest_handwriting_is_found() {
        let mut page = dotted();
        // Two strokes, the lower one ending on row 119
        fill(&mut page, 60..63, 30..50);
        fill(&mut page, 80..83, 90..120);
        assert_eq!(lowest_content_row(&page), Some(119));
    }

    #[test]
    fn the_page_template_is_not_content() {
        // Dots
        assert_eq!(lowest_content_row(&dotted()), None);
        // Ruled and squared paper
        let mut page = blank();
        for y in (10..HEIGHT).step_by(25) {
            fill(&mut page, 0..WIDTH, y..y + 1);
        }
        for x in (10..WIDTH).step_by(25) {
            fill(&mut page, x..x + 1, 0..HEIGHT);
        }
        assert_eq!(lowest_content_row(&page), None);
        // Handwriting on it still is
        fill(&mut page, 80..86, 150..158);
        assert_eq!(lowest_content_row(&page), Some(157));
    }

    #[test]
    fn what_is_beside_the_text_column_is_not_content() {
        let mut page = blank();
        // A toolbar left of where text goes, and a scroll bar right of it
        fill(&mut page, 2..20, 20..80);
        fill(&mut page, 192..195, 200..260);
        assert_eq!(lowest_content_row(&page), None);
    }

    #[test]
    fn the_tap_goes_just_below_the_content() {
        // Nothing on the page: nowhere to prefer
        assert_eq!(text_start(&dotted()), None);
        // Handwriting down to row 119: a line's height below it
        let mut page = dotted();
        fill(&mut page, 80..83, 90..120);
        assert_eq!(text_start(&page), Some(TextStart { tap_row: 119 + 14, enters: 0 }));
    }

    #[test]
    fn enter_goes_the_rest_of_the_way_when_a_tap_cannot() {
        // Handwriting down to row 289 of 300: a tap works down to row 264, and a line is
        // 11 rows high. Three lines get past the handwriting, and one more allows for
        // the cursor having landed on a line that starts above the tap.
        let mut page = dotted();
        fill(&mut page, 120..123, 200..290);
        assert_eq!(text_start(&page), Some(TextStart { tap_row: 264, enters: 4 }));
        // Handwriting that only just reaches too low for a tap below it
        let mut page = dotted();
        fill(&mut page, 120..123, 200..255);
        assert_eq!(text_start(&page), Some(TextStart { tap_row: 264, enters: 1 }));
    }
}
