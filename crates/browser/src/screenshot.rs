//! Screenshots of a page: taking them through the DevTools Protocol, cropping
//! the part the person framed, and drawing their marks on the picture.

use std::{
    io::Cursor,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, OnceLock},
};

use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use serde_json::{Value, json};

/// Something that can run DevTools Protocol methods on a page: the page's web
/// view.
pub trait Devtools {
    fn call(&self, method: &str, params_json: &str, callback: Box<dyn FnOnce(Result<String>)>);
}

impl Devtools for crate::host::Host {
    fn call(&self, method: &str, params_json: &str, callback: Box<dyn FnOnce(Result<String>)>) {
        self.call_devtools(method, params_json, callback);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    /// What the page shows now.
    Visible,
    /// The whole document, past the bottom of the window.
    FullPage,
}

/// The tallest picture a full-page screenshot makes, in pixels: the browser's
/// graphics limit is 16384, and a very long page is cut there.
pub const MAX_FULL_PAGE_PIXELS: f64 = 16000.;

/// Takes a screenshot of the page and hands over the protocol's answer, a
/// JSON object with the image as base64 text: [`decode_screenshot`] turns it
/// into the PNG, which takes long enough on a tall page to be done elsewhere.
pub fn capture<D: Devtools + 'static>(
    page: Rc<D>,
    mode: CaptureMode,
    done: Box<dyn FnOnce(Result<String>)>,
) {
    match mode {
        CaptureMode::Visible => {
            page.call(
                "Page.captureScreenshot",
                &json!({ "format": "png" }).to_string(),
                done,
            );
        }
        CaptureMode::FullPage => {
            let next = page.clone();
            page.call(
                "Page.getLayoutMetrics",
                "{}",
                Box::new(move |result| {
                    let params = match result.and_then(|json| full_page_params(&json)) {
                        Ok(params) => params,
                        Err(error) => return done(Err(error)),
                    };
                    next.call("Page.captureScreenshot", &params.to_string(), done);
                }),
            );
        }
    }
}

/// The `Page.captureScreenshot` parameters for the whole document, from
/// `Page.getLayoutMetrics`' answer.
pub fn full_page_params(metrics_json: &str) -> Result<Value> {
    let metrics: Value = serde_json::from_str(metrics_json)?;
    let size = if metrics["cssContentSize"].is_object() {
        &metrics["cssContentSize"]
    } else {
        &metrics["contentSize"]
    };
    let width = size["width"].as_f64().unwrap_or(0.).ceil();
    let height = size["height"].as_f64().unwrap_or(0.).ceil();
    if width < 1. || height < 1. {
        return Err(anyhow!("the page has no size"));
    }
    // Pixels per CSS pixel: the layout viewport in pixels over the same in CSS pixels.
    let density = match (
        metrics["layoutViewport"]["clientWidth"].as_f64(),
        metrics["cssLayoutViewport"]["clientWidth"].as_f64(),
    ) {
        (Some(pixels), Some(css)) if css > 0. && pixels > 0. => pixels / css,
        _ => 1.,
    };
    // Neither side may pass the limit: a very wide page is cut at the right.
    let limit = (MAX_FULL_PAGE_PIXELS / density).floor();
    let width = width.min(limit);
    let height = height.min(limit);
    Ok(json!({
        "format": "png",
        "captureBeyondViewport": true,
        "fromSurface": true,
        "clip": { "x": 0, "y": 0, "width": width, "height": height, "scale": 1 },
    }))
}

/// The PNG bytes in a `Page.captureScreenshot` answer.
pub fn decode_screenshot(json: &str) -> Result<Vec<u8>> {
    let value: Value = serde_json::from_str(json)?;
    let data = value["data"]
        .as_str()
        .ok_or_else(|| anyhow!("no image data"))?;
    Ok(base64::engine::general_purpose::STANDARD.decode(data)?)
}

/// Screenshots go to `<data dir>/browser/shots`; ones older than a week are
/// deleted when Solo starts (see [`crate::clean_up_old_images`]).
pub fn shots_dir() -> PathBuf {
    paths::data_dir().join("browser").join("shots")
}

/// A name for a new screenshot in `directory` that no other has: the day and
/// time, then a number if there are two in the same second.
pub fn new_shot_path(directory: &Path, stamp: &str) -> PathBuf {
    let first = directory.join(format!("{stamp}.png"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|number| directory.join(format!("{stamp}-{number}.png")))
        .find(|path| !path.exists())
        .unwrap_or(first)
}

pub fn shot_stamp() -> String {
    chrono::Local::now().format("%m%d-%H%M%S").to_string()
}

/// A rectangle in the pixels of a picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The rectangle between two corners, kept inside a `width` × `height`
/// picture; `None` when it is too small to be what someone meant to frame.
pub fn framed_rect(from: (f32, f32), to: (f32, f32), width: u32, height: u32) -> Option<PixelRect> {
    const MIN_SIDE: f32 = 8.;
    let clamp = |value: f32, max: u32| value.clamp(0., max as f32);
    let left = clamp(from.0.min(to.0), width);
    let right = clamp(from.0.max(to.0), width);
    let top = clamp(from.1.min(to.1), height);
    let bottom = clamp(from.1.max(to.1), height);
    if right - left < MIN_SIDE || bottom - top < MIN_SIDE {
        return None;
    }
    let x = left.floor() as u32;
    let y = top.floor() as u32;
    Some(PixelRect {
        x,
        y,
        width: (right.ceil() as u32).saturating_sub(x).max(1),
        height: (bottom.ceil() as u32).saturating_sub(y).max(1),
    })
}

/// The part of a PNG inside `rect`, as a PNG.
pub fn crop_png(png: &[u8], rect: PixelRect) -> Result<Vec<u8>> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .context("reading the screenshot")?;
    let cropped = image.crop_imm(rect.x, rect.y, rect.width, rect.height);
    encode_png(cropped.to_rgba8())
}

pub fn png_size(png: &[u8]) -> Result<(u32, u32)> {
    let reader = image::ImageReader::with_format(Cursor::new(png), image::ImageFormat::Png);
    Ok(reader.into_dimensions()?)
}

fn encode_png(image: image::RgbaImage) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)?;
    Ok(bytes)
}

/// A mark the person drew on a screenshot, in the picture's pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum Annotation {
    Rect {
        from: (f32, f32),
        to: (f32, f32),
    },
    Pen {
        points: Vec<(f32, f32)>,
    },
    Arrow {
        from: (f32, f32),
        to: (f32, f32),
    },
    /// A label whose top-left corner is `at`.
    Text {
        at: (f32, f32),
        text: String,
    },
}

/// How thick marks are for a picture `width` pixels wide: they must show on a
/// wide page and not swallow a small one.
pub fn stroke_width(width: u32) -> f32 {
    (width as f32 / 300.).clamp(2.5, 8.)
}

/// The height of a label's text for a picture `width` pixels wide.
pub fn text_size(width: u32) -> f32 {
    (width as f32 / 90.).clamp(14., 36.)
}

/// The size of a label, with room around the text.
pub fn label_size(text: &str, font_size: f32) -> (f32, f32) {
    let text_width: f32 = text
        .chars()
        .map(|character| if character.is_ascii() { 0.58 } else { 1.0 } * font_size)
        .sum();
    (text_width + font_size * 0.8, font_size * 1.5)
}

const FONT_FAMILIES: &str =
    "Microsoft YaHei UI, Microsoft YaHei, Segoe UI, Noto Sans CJK SC, Arial, sans-serif";

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn hex(color: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2])
}

/// The marks as an SVG image of the picture's size, with nothing behind them.
pub fn annotations_svg(width: u32, height: u32, marks: &[Annotation], color: [u8; 3]) -> String {
    let stroke = stroke_width(width);
    let font_size = text_size(width);
    let color = hex(color);
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">"
    );
    for mark in marks {
        match mark {
            Annotation::Rect { from, to } => {
                let (left, top) = (from.0.min(to.0), from.1.min(to.1));
                let (rect_width, rect_height) = ((from.0 - to.0).abs(), (from.1 - to.1).abs());
                svg.push_str(&format!(
                    "<rect x=\"{left}\" y=\"{top}\" width=\"{rect_width}\" height=\"{rect_height}\" rx=\"{}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"{stroke}\"/>",
                    stroke
                ));
            }
            Annotation::Pen { points } => {
                let Some(first) = points.first() else {
                    continue;
                };
                if points.len() == 1 {
                    svg.push_str(&format!(
                        "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"{color}\"/>",
                        first.0,
                        first.1,
                        stroke / 2.
                    ));
                    continue;
                }
                let path = points
                    .iter()
                    .map(|(x, y)| format!("{x},{y}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                svg.push_str(&format!(
                    "<polyline points=\"{path}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"{stroke}\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/>"
                ));
            }
            Annotation::Arrow { from, to } => {
                let (head_left, head_right) = arrow_head(*from, *to, stroke * 5.);
                svg.push_str(&format!(
                    "<line x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" stroke=\"{color}\" stroke-width=\"{stroke}\" stroke-linecap=\"round\"/>\
                     <polygon points=\"{},{} {},{} {},{}\" fill=\"{color}\" stroke=\"{color}\" stroke-width=\"{}\" stroke-linejoin=\"round\"/>",
                    from.0, from.1, to.0, to.1, to.0, to.1, head_left.0, head_left.1, head_right.0, head_right.1,
                    stroke / 2.
                ));
            }
            Annotation::Text { at, text } => {
                if text.trim().is_empty() {
                    continue;
                }
                let (label_width, label_height) = label_size(text, font_size);
                svg.push_str(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"{label_width}\" height=\"{label_height}\" rx=\"{}\" fill=\"{color}\"/>\
                     <text x=\"{}\" y=\"{}\" font-family=\"{FONT_FAMILIES}\" font-size=\"{font_size}\" fill=\"#ffffff\">{}</text>",
                    at.0,
                    at.1,
                    font_size * 0.25,
                    at.0 + font_size * 0.4,
                    at.1 + font_size * 1.12,
                    escape_xml(text.trim())
                ));
            }
        }
    }
    svg.push_str("</svg>");
    svg
}

/// The two back corners of an arrow's head, `length` long, at the tip `to`.
pub fn arrow_head(from: (f32, f32), to: (f32, f32), length: f32) -> ((f32, f32), (f32, f32)) {
    let angle = (to.1 - from.1).atan2(to.0 - from.0);
    let spread = 0.45_f32;
    let corner = |side: f32| {
        (
            to.0 - length * (angle + side).cos(),
            to.1 - length * (angle + side).sin(),
        )
    };
    (corner(spread), corner(-spread))
}

fn font_database() -> Arc<resvg::usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<resvg::usvg::fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut fonts = resvg::usvg::fontdb::Database::new();
            fonts.load_system_fonts();
            Arc::new(fonts)
        })
        .clone()
}

/// Whether this computer has fonts to write labels with.
pub fn has_fonts() -> bool {
    !font_database().is_empty()
}

/// `png` with the marks drawn on it, as a PNG.
pub fn draw_annotations(png: &[u8], marks: &[Annotation], color: [u8; 3]) -> Result<Vec<u8>> {
    let mut base = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .context("reading the screenshot")?
        .to_rgba8();
    if marks.is_empty() {
        return encode_png(base);
    }
    let (width, height) = base.dimensions();
    let svg = annotations_svg(width, height, marks, color);

    let mut options = resvg::usvg::Options::default();
    options.fontdb = font_database();
    options.font_family = "Microsoft YaHei UI".to_string();
    let tree = resvg::usvg::Tree::from_str(&svg, &options).context("drawing the marks")?;
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(width, height).context("the picture has no size")?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );

    // Straight onto the picture: a layer of its own would be a third copy of
    // a picture that can be 16000 pixels tall.
    for (target, source) in base.pixels_mut().zip(pixmap.pixels()) {
        *target = over(*target, *source);
    }
    drop(pixmap);
    encode_png(base)
}

/// `source`, drawn with its own transparency, over `target`.
fn over(
    target: image::Rgba<u8>,
    source: resvg::tiny_skia::PremultipliedColorU8,
) -> image::Rgba<u8> {
    let alpha = source.alpha() as u32;
    if alpha == 0 {
        return target;
    }
    let behind = 255 - alpha;
    let mix =
        |above: u8, below: u8| (above as u32 + (below as u32 * behind + 127) / 255).min(255) as u8;
    image::Rgba([
        mix(source.red(), target.0[0]),
        mix(source.green(), target.0[1]),
        mix(source.blue(), target.0[2]),
        mix(source.alpha(), target.0[3]),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn solid_png(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
        encode_png(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba(color),
        ))
        .unwrap()
    }

    fn pixel(png: &[u8], x: u32, y: u32) -> [u8; 4] {
        image::load_from_memory(png)
            .unwrap()
            .to_rgba8()
            .get_pixel(x, y)
            .0
    }

    const RED: [u8; 3] = [229, 72, 77];

    #[test]
    fn a_box_is_drawn_around_its_edge_only() {
        let png = solid_png(400, 300, [255, 255, 255, 255]);
        let marked = draw_annotations(
            &png,
            &[Annotation::Rect {
                from: (100., 80.),
                to: (300., 220.),
            }],
            RED,
        )
        .unwrap();
        assert_eq!(png_size(&marked).unwrap(), (400, 300));
        // On the edge: the mark's color. Inside, outside, and the corner of the picture: untouched.
        assert_eq!(&pixel(&marked, 100, 150)[..3], &RED);
        assert_eq!(&pixel(&marked, 200, 80)[..3], &RED);
        assert_eq!(pixel(&marked, 200, 150), [255, 255, 255, 255]);
        assert_eq!(pixel(&marked, 20, 20), [255, 255, 255, 255]);
        assert_eq!(pixel(&marked, 399, 299), [255, 255, 255, 255]);
    }

    #[test]
    fn a_pen_stroke_and_an_arrow_are_drawn() {
        let png = solid_png(400, 300, [10, 20, 30, 255]);
        let marked = draw_annotations(
            &png,
            &[
                Annotation::Pen {
                    points: vec![(20., 20.), (60., 20.), (60., 60.)],
                },
                Annotation::Arrow {
                    from: (150., 250.),
                    to: (350., 250.),
                },
            ],
            RED,
        )
        .unwrap();
        assert_eq!(&pixel(&marked, 40, 20)[..3], &RED);
        assert_eq!(&pixel(&marked, 60, 40)[..3], &RED);
        assert_eq!(&pixel(&marked, 250, 250)[..3], &RED);
        // The head is wider than the shaft.
        assert_eq!(&pixel(&marked, 340, 253)[..3], &RED);
        assert_eq!(pixel(&marked, 250, 230), [10, 20, 30, 255]);
        assert_eq!(pixel(&marked, 200, 100), [10, 20, 30, 255]);
    }

    #[test]
    fn a_label_is_drawn_with_its_text() {
        if !has_fonts() {
            eprintln!("no fonts on this computer: skipped");
            return;
        }
        let png = solid_png(600, 200, [255, 255, 255, 255]);
        let marked = draw_annotations(
            &png,
            &[Annotation::Text {
                at: (40., 40.),
                text: "深色模式下看不清".into(),
            }],
            RED,
        )
        .unwrap();
        // The label's background is the mark's color, and the text on it is white.
        assert_eq!(&pixel(&marked, 42, 42)[..3], &RED);
        let size = text_size(600);
        let (label_width, label_height) = label_size("深色模式下看不清", size);
        let image = image::load_from_memory(&marked).unwrap().to_rgba8();
        let mut text_pixels = 0;
        for y in 40..(40 + label_height as u32) {
            for x in 40..(40 + label_width as u32) {
                if image.get_pixel(x, y).0[1] > 200 {
                    text_pixels += 1;
                }
            }
        }
        assert!(
            text_pixels > 40,
            "no text drawn: {text_pixels} light pixels"
        );
        // Nothing outside the label.
        assert_eq!(pixel(&marked, 300, 150), [255, 255, 255, 255]);
    }

    #[test]
    fn marks_blend_over_the_picture_without_leaving_it_see_through() {
        let png = solid_png(60, 60, [0, 0, 0, 255]);
        let marked = draw_annotations(
            &png,
            &[Annotation::Rect {
                from: (10.5, 10.5),
                to: (50.5, 50.5),
            }],
            RED,
        )
        .unwrap();
        let image = image::load_from_memory(&marked).unwrap().to_rgba8();
        assert!(image.pixels().all(|pixel| pixel.0[3] == 255));
        // The soft edge of a half-covered pixel is between the picture and the mark.
        let edge = image.get_pixel(9, 30).0;
        assert!(edge[0] > 0 && edge[0] < RED[0], "{edge:?}");
    }

    #[test]
    fn no_marks_keep_the_picture_as_it_was() {
        let png = solid_png(30, 20, [1, 2, 3, 255]);
        let same = draw_annotations(&png, &[], RED).unwrap();
        assert_eq!(pixel(&same, 5, 5), [1, 2, 3, 255]);
        assert_eq!(png_size(&same).unwrap(), (30, 20));
    }

    #[test]
    fn text_in_a_label_cannot_break_the_drawing() {
        let svg = annotations_svg(
            300,
            100,
            &[Annotation::Text {
                at: (1., 1.),
                text: "<b>\"a\" & 'b'</b>".into(),
            }],
            RED,
        );
        assert!(svg.contains("&lt;b&gt;&quot;a&quot; &amp; 'b'&lt;/b&gt;"));
        let png = solid_png(300, 100, [255, 255, 255, 255]);
        draw_annotations(
            &png,
            &[Annotation::Text {
                at: (1., 1.),
                text: "<b>\"a\" & 'b'</b>".into(),
            }],
            RED,
        )
        .unwrap();
    }

    #[test]
    fn framing_stays_inside_the_picture() {
        assert_eq!(
            framed_rect((300., 200.), (100.5, 50.), 400, 300),
            Some(PixelRect {
                x: 100,
                y: 50,
                width: 200,
                height: 150
            })
        );
        assert_eq!(
            framed_rect((-50., -50.), (500., 400.), 400, 300),
            Some(PixelRect {
                x: 0,
                y: 0,
                width: 400,
                height: 300
            })
        );
        // A click, or a sliver, is not a frame.
        assert_eq!(framed_rect((10., 10.), (12., 90.), 400, 300), None);
        assert_eq!(framed_rect((10., 10.), (10., 10.), 400, 300), None);
    }

    #[test]
    fn cropping_keeps_only_the_frame() {
        let mut image = image::RgbaImage::from_pixel(100, 80, image::Rgba([255, 255, 255, 255]));
        for x in 20..40 {
            for y in 10..30 {
                image.put_pixel(x, y, image::Rgba([0, 0, 255, 255]));
            }
        }
        let png = encode_png(image).unwrap();
        let cropped = crop_png(
            &png,
            PixelRect {
                x: 20,
                y: 10,
                width: 20,
                height: 20,
            },
        )
        .unwrap();
        assert_eq!(png_size(&cropped).unwrap(), (20, 20));
        assert_eq!(pixel(&cropped, 0, 0), [0, 0, 255, 255]);
        assert_eq!(pixel(&cropped, 19, 19), [0, 0, 255, 255]);
    }

    #[test]
    fn marks_scale_with_the_picture() {
        assert_eq!(stroke_width(100), 2.5);
        assert!(stroke_width(1200) > stroke_width(600));
        assert_eq!(stroke_width(10_000), 8.);
        assert_eq!(text_size(100), 14.);
        assert_eq!(text_size(10_000), 36.);
    }

    #[test]
    fn an_arrow_head_is_behind_the_tip() {
        let (left, right) = arrow_head((0., 0.), (100., 0.), 10.);
        assert!(left.0 < 100. && right.0 < 100.);
        assert!((left.1 + right.1).abs() < 0.001);
        assert!(left.1 != right.1);
    }

    #[test]
    fn a_long_page_is_cut_at_the_graphics_limit() {
        let metrics = json!({
            "layoutViewport": { "clientWidth": 1000 },
            "cssLayoutViewport": { "clientWidth": 800 },
            "contentSize": { "width": 1250, "height": 99999 },
            "cssContentSize": { "width": 1000.4, "height": 50000.2 },
        })
        .to_string();
        let params = full_page_params(&metrics).unwrap();
        assert_eq!(params["captureBeyondViewport"], true);
        assert_eq!(params["clip"]["x"], 0);
        assert_eq!(params["clip"]["y"], 0);
        assert_eq!(params["clip"]["width"], 1001.0);
        // 1.25 pixels per CSS pixel: 16000 / 1.25.
        assert_eq!(params["clip"]["height"], 12800.0);

        let short = json!({ "cssContentSize": { "width": 800, "height": 2500.5 } }).to_string();
        let params = full_page_params(&short).unwrap();
        assert_eq!(params["clip"]["height"], 2501.0);

        // A very wide page is cut too.
        let wide = json!({ "cssContentSize": { "width": 40000, "height": 900 } }).to_string();
        let params = full_page_params(&wide).unwrap();
        assert_eq!(params["clip"]["width"], 16000.0);
        assert_eq!(params["clip"]["height"], 900.0);

        assert!(full_page_params("{}").is_err());
        assert!(full_page_params("nope").is_err());
    }

    #[test]
    fn shot_names_do_not_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        let first = new_shot_path(directory.path(), "1123-182041");
        assert_eq!(first.file_name().unwrap(), "1123-182041.png");
        std::fs::write(&first, b"x").unwrap();
        let second = new_shot_path(directory.path(), "1123-182041");
        assert_eq!(second.file_name().unwrap(), "1123-182041-2.png");
    }

    struct FakePage {
        calls: RefCell<Vec<(String, Value)>>,
        metrics: String,
    }

    impl Devtools for FakePage {
        fn call(&self, method: &str, params_json: &str, callback: Box<dyn FnOnce(Result<String>)>) {
            self.calls.borrow_mut().push((
                method.to_string(),
                serde_json::from_str(params_json).unwrap(),
            ));
            let png = solid_png(4, 4, [0, 0, 0, 255]);
            callback(Ok(match method {
                "Page.getLayoutMetrics" => self.metrics.clone(),
                _ => json!({ "data": base64::engine::general_purpose::STANDARD.encode(png) })
                    .to_string(),
            }));
        }
    }

    #[test]
    fn the_modes_ask_the_page_for_different_pictures() {
        let page = Rc::new(FakePage {
            calls: RefCell::default(),
            metrics: json!({ "cssContentSize": { "width": 900, "height": 3000 } }).to_string(),
        });
        let got = Rc::new(RefCell::new(Vec::new()));
        for mode in [CaptureMode::Visible, CaptureMode::FullPage] {
            let got = got.clone();
            capture(
                page.clone(),
                mode,
                Box::new(move |result| {
                    got.borrow_mut().push(
                        result
                            .and_then(|json| decode_screenshot(&json))
                            .map(|png| png.len()),
                    )
                }),
            );
        }
        let calls = page.calls.borrow();
        let methods: Vec<_> = calls.iter().map(|(method, _)| method.as_str()).collect();
        assert_eq!(
            methods,
            [
                "Page.captureScreenshot",
                "Page.getLayoutMetrics",
                "Page.captureScreenshot"
            ]
        );
        assert!(calls[0].1.get("captureBeyondViewport").is_none());
        assert_eq!(calls[2].1["captureBeyondViewport"], true);
        assert_eq!(calls[2].1["clip"]["height"], 3000.0);
        assert!(got.borrow().iter().all(|result| result.is_ok()));
        assert_eq!(got.borrow().len(), 2);
    }

    #[test]
    fn a_page_that_cannot_be_captured_reports_why() {
        struct Broken;
        impl Devtools for Broken {
            fn call(&self, _: &str, _: &str, callback: Box<dyn FnOnce(Result<String>)>) {
                callback(Err(anyhow!("the page is not ready")));
            }
        }
        for mode in [CaptureMode::Visible, CaptureMode::FullPage] {
            let error = Rc::new(RefCell::new(None));
            let sink = error.clone();
            capture(
                Rc::new(Broken),
                mode,
                Box::new(move |result| *sink.borrow_mut() = Some(result.unwrap_err().to_string())),
            );
            assert_eq!(error.borrow().as_deref(), Some("the page is not ready"));
        }
    }
}
