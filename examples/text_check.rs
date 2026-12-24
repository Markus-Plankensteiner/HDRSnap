//! Reads the text in cut-outs of the sample picture and on busy backgrounds, and checks the result. Needs English
//! among the Windows languages. With another picture as argument, it prints the text it finds there.
//! Usage: text_check [picture.png]

use hdrsnap::annotate::{Content, Item, Shape, Style};
use hdrsnap::{capture::init_thread, image8::Image8, ocr, render};
use std::path::Path;
use std::time::Instant;

/// Text as the editor draws it, on a restless background with strong colors, like in a game.
fn on_busy_background(text: &str, color: [u8; 3], outline: bool, size: f32) -> anyhow::Result<Image8> {
    render::with_renderer(|r| {
        let (w, h) = r.measure(text, size);
        let (iw, ih) = (w as u32 + 40, h as u32 + 30);
        let mut seed = 7u32;
        let px = (0..iw * ih).flat_map(|i| {
            let (x, y) = ((i % iw) as f32, (i / iw) as f32);
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let grain = (seed >> 24) as f32 / 255.0 * 50.0;
            let wave = |a: f32, b: f32, c: f32| ((x * a + (y * b).sin() * 2.0 + c).sin() * 0.5 + 0.5) * 170.0 + grain;
            [wave(0.05, 0.09, 0.0) as u8, wave(0.03, 0.12, 2.0) as u8, wave(0.08, 0.05, 4.0) as u8, 255]
        });
        let back = Image8::from_px(iw, ih, px.collect());
        let style = Style { color, size, filled: false, outline };
        let item = Item { id: 1, shape: Shape::Text { at: (20.0, 15.0), text: text.into(), size: (w, h) }, style, time: None };
        r.export(&back, 1, &Content { items: vec![item], ..Default::default() }, (iw as f32, ih as f32), 0)
    })
}

fn main() -> anyhow::Result<()> {
    init_thread();
    if let Some(p) = std::env::args().nth(1) {
        println!("{}", ocr::read(&Image8::load_png(Path::new(&p))?)?);
        return Ok(());
    }
    let img = Image8::load_png(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/sample.png"))?;
    let check = |what: &str, img: &Image8, want: &str| -> anyhow::Result<()> {
        let start = Instant::now();
        let got = ocr::read(img)?;
        let ms = start.elapsed().as_millis();
        println!("{}  {what} ({} × {}, {ms} ms)", if got == want { "ok   " } else { "FAIL " }, img.w, img.h);
        if got != want {
            println!("       expected {want:?}\n       got      {got:?}");
        }
        Ok(())
    };
    check("white heading on blue", &img.crop(0, 0, 400, 65), "Quarterly Overview")?;
    check("one small word", &img.crop(1080, 128, 90, 32), "Returns")?;
    let rows = "Customer 1042\tperson2@example.com\t881.00 EUR\r\nCustomer 1043\tperson3@example.com\t372.00 EUR";
    check("table with a tab between the columns", &img.crop(40, 564, 1500, 88), rows)?;
    let dark = Image8::from_px(img.w, img.h, img.px.chunks_exact(4).flat_map(|p| [255 - p[0], 255 - p[1], 255 - p[2], 255]).collect());
    check("the same in light text on dark", &dark.crop(40, 564, 1500, 88), rows)?;
    check("a chart without text", &img.crop(60, 190, 450, 225), "")?;
    let mut plain = Image8::from_px(680, 140, [37, 99, 235, 255].repeat(680 * 140));
    plain.blit(&Image8::from_px(340, 140, [250, 204, 21, 255].repeat(340 * 140)), 340, 0);
    // app_e2e relies on this one: it reads this area with the real clipboard behind it.
    check("two plain colors", &plain, "")?;
    for (what, text, color, outline, size) in [
        ("white text with an outline on a busy background", "XK7MPQ4R", [255, 255, 255], true, 8.0),
        ("the same, smaller", "Victory reward 250", [255, 255, 255], true, 3.0),
        ("yellow text with an outline", "Season 4 Level 87", [255, 220, 40], true, 5.0),
        ("white text without an outline", "HARBOR STATION", [255, 255, 255], false, 6.0),
    ] {
        check(what, &on_busy_background(text, color, outline, size)?, text)?;
    }
    render::release();
    // Only for the time it takes: a whole 4K screen.
    let mut screen = Image8::from_px(3840, 2160, [243, 244, 248, 255].repeat(3840 * 2160));
    for (x, y) in [(0, 0), (1900, 0), (0, 1080), (1900, 1080)] {
        screen.blit(&img, x, y);
    }
    let start = Instant::now();
    let lines = ocr::read(&screen)?.lines().count();
    println!("info   a full 4K screen: {lines} lines in {} ms", start.elapsed().as_millis());
    Ok(())
}
