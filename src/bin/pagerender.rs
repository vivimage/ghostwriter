//! Trying out whole-page capture on the tablet.
//!   pagerender FILE.rm OUT.png   render one page file
//!   pagerender --locate DIR      screenshot, find the open page, write screen.png and page.png
use std::time::Instant;

use anyhow::Result;
use ghostwriter::screenshot::Screenshot;
use ghostwriter::whole_page;

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [flag, dir] if flag == "--locate" => {
            let mut shot = Screenshot::new()?;
            shot.take_screenshot()?;
            let screen = shot.pixels().expect("a screenshot").clone();
            screen.save(format!("{dir}/screen.png"))?;
            match whole_page::locate(&screen)? {
                Some(p) => {
                    p.image.save(format!("{dir}/page.png"))?;
                    println!(
                        "{}/{} score {:.2}, {}x{}, screen rows {}-{}, past screen: {}",
                        p.document,
                        p.page,
                        p.score,
                        p.image.width(),
                        p.image.height(),
                        p.screen_top,
                        p.screen_bottom,
                        p.reaches_past_screen()
                    );
                }
                None => println!("no page found"),
            }
        }
        [rm, out] => {
            // Without xochitl (off the tablet) typed text is left out
            let _ = ghostwriter::xochitl_fonts::ensure("/usr/bin/xochitl".as_ref(), whole_page::FONTS_DIR.as_ref());
            let mut fonts = amatl::text::Fonts::new(whole_page::FONTS_DIR);
            let t = Instant::now();
            // Images placed on the page are in the folder named like the page file
            let dir = std::path::Path::new(rm).with_extension("");
            let img = whole_page::render(&std::fs::read(rm)?, &mut fonts, Some(&dir))?;
            println!("{}x{} in {:?}", img.width(), img.height(), t.elapsed());
            img.save(out)?;
        }
        _ => eprintln!("usage: pagerender FILE.rm OUT.png | pagerender --locate DIR"),
    }
    Ok(())
}
