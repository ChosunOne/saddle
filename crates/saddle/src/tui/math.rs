use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose;
use latex_rust::{
    Color, Dim, MathFont, MathStyle, ParseOptions, PngOptions, layout_with_max_depth,
    parse_with_options, render_png,
};
use png::BitDepth;
use png::ColorType;
use png::Decoder;
use png::Encoder;
use typst::Library;
use typst::LibraryExt;
use typst::World;
use typst::diag::FileError;
use typst::diag::FileResult;
use typst::foundations::Bytes;
use typst::foundations::Datetime;
use typst::foundations::Duration;
use typst::syntax::FileId;
use typst::syntax::RootedPath;
use typst::syntax::Source;
use typst::syntax::VirtualPath;
use typst::syntax::VirtualRoot;
use typst::text::Font;
use typst::text::FontBook;
use typst::utils::LazyHash;
use typst::utils::Scalar;
use typst_layout::PagedDocument;
use typst_render::RenderOptions;
use typst_render::render as rasterise;

use crate::provider::Image;

const FONT_PT: f32 = 11.0;

const LINE_PT: f32 = 13.2;

const DISPLAY: f32 = 1.15;

const X_HEIGHT: f32 = 1.2;

const FLOOR: f32 = 0.55;

const PAD_X_PT: f32 = 2.0;
const PAD_TOP_PT: f32 = 1.0;
const PAD_BOTTOM_PT: f32 = 7.0;

const RESOLUTION: u32 = 2;

const MAX_PIXELS: f64 = 4_000_000.0;

const MIN_SCALE: f32 = 0.5;
const MAX_SCALE: f32 = 4.0;

const INLINE_BASELINE: f32 = 0.75;

const INLINE_PAD_X_PT: f32 = 1.5;

const MAX_LATEX_BYTES: usize = 8192;
const MAX_LATEX_DEPTH: usize = 64;
const LATEX_INLINE_FLOOR: f32 = 0.48;

pub struct Room {
    pub cell: (u32, u32),
    pub cols: u16,
    pub rows: u16,
    pub colour: (u8, u8, u8),
    pub scale: f32,
}

impl Room {
    #[cfg(test)]
    pub fn tiny() -> Self {
        Self {
            cell: (8, 16),
            cols: 2,
            rows: 1,
            scale: 1.0,
            colour: (0, 0, 0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Notation {
    Latex,
    Typst,
}

pub const TYPST: &str = "typst-math";

#[derive(Clone, Debug)]
pub struct Formula {
    pub image: Image,
    pub cells: (u16, u16),
    pub inline: bool,
    pub notation: Notation,
    pub source: String,
}

pub fn render(source: &str, room: &Room) -> Option<Formula> {
    place(source, Notation::Latex, room, false)
}

pub fn render_typst(source: &str, room: &Room) -> Option<Formula> {
    place(source, Notation::Typst, room, false)
}

fn place(source: &str, notation: Notation, room: &Room, inline: bool) -> Option<Formula> {
    let key = (
        notation,
        source.to_owned(),
        room.cell,
        room.cols,
        room.rows,
        room.colour,
        room.scale.to_bits(),
        inline,
    );
    if let Some(formula) = cache().lock().ok().and_then(|c| c.get(&key).cloned()) {
        return Some(formula);
    }
    let mut formula = match notation {
        Notation::Latex => typeset_latex(source, room, inline)?,
        Notation::Typst => typeset_typst(source.trim(), room)?,
    };
    formula.source = source.to_owned();
    formula.notation = notation;
    if let Ok(mut cache) = cache().lock() {
        cache.insert(key, formula.clone());
    }
    Some(formula)
}

fn cache() -> &'static Mutex<HashMap<Key, Formula>> {
    static CACHE: OnceLock<Mutex<HashMap<Key, Formula>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type Key = (
    Notation,
    String,
    (u32, u32),
    u16,
    u16,
    (u8, u8, u8),
    u32,
    bool,
);

const MAIN: &str = "/equation.typ";

fn typeset_typst(body: &str, room: &Room) -> Option<Formula> {
    let document = compile_typst(body, room)?;
    let page = document.pages().first()?;
    let size = page.frame.size();
    let (width_pt, height_pt) = (size.x.to_pt(), size.y.to_pt());
    if width_pt <= 0.0 || height_pt <= 0.0 {
        return None;
    }
    let (cell_w, cell_h) = (room.cell.0.max(1) as f64, room.cell.1.max(1) as f64);
    let chosen = DISPLAY as f64 * X_HEIGHT as f64 * room.scale.clamp(MIN_SCALE, MAX_SCALE) as f64;
    let natural = cell_h / LINE_PT as f64;
    let mut scale = chosen * natural;
    scale = scale.min(room.cols.max(1) as f64 * cell_w / width_pt);
    scale = scale.min(room.rows.max(1) as f64 * cell_h / height_pt);
    if scale < natural * FLOOR as f64 {
        return None;
    }
    let cells = (
        ((width_pt * scale / cell_w).round() as u16).max(1),
        ((height_pt * scale / cell_h).round() as u16).max(1),
    );
    let refine = (scale * RESOLUTION as f64).min((MAX_PIXELS / (width_pt * height_pt)).sqrt());
    let pixmap = rasterise(
        page,
        &RenderOptions {
            pixel_per_pt: Scalar::new(refine),
            render_bleed: false,
        },
    );
    let (width, height) = (pixmap.width(), pixmap.height());
    if width == 0 || height == 0 {
        return None;
    }
    let bytes = encode_png(pixmap.width(), pixmap.height(), pixmap.data())?;
    Some(picture(cells, false, width, height, &bytes))
}

pub fn render_inline(source: &str, room: &Room) -> Option<Formula> {
    place(source, Notation::Latex, room, true)
}

fn dim(value: &Dim) -> f32 {
    f32::from_bits(value.to_ieee32_bits())
}

fn typeset_latex(source: &str, room: &Room, inline: bool) -> Option<Formula> {
    static FONT: OnceLock<Option<MathFont>> = OnceLock::new();
    if source.len() > MAX_LATEX_BYTES {
        return None;
    }
    let font = FONT
        .get_or_init(|| MathFont::stix_two_math().ok())
        .as_ref()?;
    let (math, _) =
        parse_with_options(source, &ParseOptions::new().with_max_depth(MAX_LATEX_DEPTH)).ok()?;
    let style = if inline {
        MathStyle::Text
    } else {
        MathStyle::Display
    };
    let tree = layout_with_max_depth(&math, font, style, MAX_LATEX_DEPTH).ok()?;
    let (width, ascent, descent) = (dim(&tree.width), dim(&tree.height), dim(&tree.depth));
    let (cell_w, cell_h) = (room.cell.0.max(1) as f32, room.cell.1.max(1) as f32);
    if ![width, ascent, descent].into_iter().all(f32::is_finite)
        || width <= 0.0
        || ascent + descent <= 0.0
    {
        return None;
    }
    let natural = cell_h * FONT_PT / LINE_PT;
    let chosen = room.scale.clamp(MIN_SCALE, MAX_SCALE);
    let pad_x = (if inline { INLINE_PAD_X_PT } else { PAD_X_PT }) / FONT_PT;
    let display_height = ascent + descent + (PAD_TOP_PT + PAD_BOTTOM_PT) / FONT_PT;
    let box_width = width + 2.0 * pad_x;
    let scale = if inline {
        let fit = (ascent / INLINE_BASELINE).max(descent / (1.0 - INLINE_BASELINE));
        (natural * X_HEIGHT * chosen).min(cell_h / fit)
    } else {
        (natural * X_HEIGHT * DISPLAY * chosen)
            .min(f32::from(room.cols) * cell_w / box_width)
            .min(f32::from(room.rows) * cell_h / display_height)
    };
    let floor = if inline { LATEX_INLINE_FLOOR } else { FLOOR };
    if !scale.is_finite() || scale < natural * floor {
        return None;
    }
    let cols = ((box_width * scale / cell_w).ceil() as u16).max(1);
    let rows = if inline {
        1
    } else {
        ((display_height * scale / cell_h).ceil() as u16).max(1)
    };
    if cols > room.cols || rows > room.rows || (inline && cols > room.cols.saturating_mul(3) / 4) {
        return None;
    }
    let box_px = f32::from(cols) * cell_w;
    let height_px = f32::from(rows) * cell_h;
    let resolution =
        (RESOLUTION as f32).min((MAX_PIXELS / f64::from(box_px * height_px)).sqrt() as f32);
    let out_w = (box_px * resolution).floor() as u32;
    let out_h = (height_px * resolution).floor() as u32;
    if out_w == 0 || out_h == 0 || f64::from(out_w) * f64::from(out_h) > MAX_PIXELS {
        return None;
    }
    let em = scale * resolution;
    let em_dim = Dim::from_ieee32_bits(em.to_bits());
    let ink_w = (&tree.width * &em_dim).ceil_to_u32().ok()?.max(1);
    let ink_h = ((&tree.height + &tree.depth) * &em_dim)
        .ceil_to_u32()
        .ok()?
        .max(1);
    if ink_w > out_w || ink_h > out_h {
        return None;
    }
    let (r, g, b) = room.colour;
    let bytes = render_png(
        &tree,
        font,
        &PngOptions {
            font_size_pt: em_dim,
            dpi: Dim::from_i64(72),
            color: Color::rgb(r, g, b),
            ..PngOptions::default()
        },
    )
    .ok()?;
    let mut reader = Decoder::new(Cursor::new(bytes)).read_info().ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    if info.color_type != ColorType::Rgba
        || info.bit_depth != BitDepth::Eight
        || info.width > out_w
        || info.height > out_h
    {
        return None;
    }
    let left = (out_w - info.width) / 2;
    let top = if inline {
        (INLINE_BASELINE * out_h as f32 - ascent * em)
            .round()
            .max(0.0) as u32
    } else {
        (PAD_TOP_PT / FONT_PT * em).round() as u32
    }
    .min(out_h - info.height);
    let stride = out_w as usize * 4;
    let mut canvas = vec![0; stride * out_h as usize];
    for (y, row) in pixels[..info.buffer_size()]
        .chunks_exact(info.line_size)
        .enumerate()
    {
        let at = (top as usize + y) * stride + left as usize * 4;
        canvas[at..at + row.len()].copy_from_slice(row);
    }
    let bytes = encode_rgba(out_w, out_h, &canvas)?;
    Some(picture((cols, rows), inline, out_w, out_h, &bytes))
}

fn picture(cells: (u16, u16), inline: bool, width: u32, height: u32, bytes: &[u8]) -> Formula {
    Formula {
        cells,
        inline,
        notation: Notation::Latex,
        source: String::new(),
        image: Image {
            media_type: "image/png".to_owned(),
            data: general_purpose::STANDARD.encode(bytes),
            name: "equation".to_owned(),
            width,
            height,
        },
    }
}

fn compile_typst(body: &str, room: &Room) -> Option<PagedDocument> {
    let (r, g, b) = room.colour;
    let text = format!(
        "#set page(width: auto, height: auto, margin: (x: {PAD_X_PT}pt, top: {PAD_TOP_PT}pt, bottom: {PAD_BOTTOM_PT}pt), fill: none)\n\
         #set text(size: {FONT_PT}pt, fill: rgb({r}, {g}, {b}))\n\
         $ {body} $\n"
    );
    let world = Snippet::new(&text)?;
    typst::compile::<PagedDocument>(&world).output.ok()
}

fn encode_png(width: u32, height: u32, data: &[u8]) -> Option<Vec<u8>> {
    let mut rgba = data.to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = pixel[3] as u32;
        if alpha == 0 {
            pixel.fill(0);
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((*channel as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
    encode_rgba(width, height, &rgba)
}

fn encode_rgba(width: u32, height: u32, data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = Encoder::new(&mut out, width, height);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(data).ok()?;
    }
    Some(out)
}

struct Snippet {
    main: FileId,
    source: Source,
    library: LazyHash<Library>,
    book: &'static LazyHash<FontBook>,
    fonts: &'static [Font],
}

impl Snippet {
    fn new(text: &str) -> Option<Self> {
        let (book, fonts) = fonts();
        let main = FileId::new(RootedPath::new(
            VirtualRoot::Project,
            VirtualPath::new(MAIN).ok()?,
        ));
        Some(Self {
            main,
            source: Source::new(main, text.to_owned()),
            library: LazyHash::new(Library::default()),
            book,
            fonts,
        })
    }
}

fn fonts() -> (&'static LazyHash<FontBook>, &'static [Font]) {
    static FONTS: OnceLock<(LazyHash<FontBook>, Vec<Font>)> = OnceLock::new();
    let (book, fonts) = FONTS.get_or_init(|| {
        let mut book = FontBook::new();
        let mut fonts = Vec::new();
        for data in typst_assets::fonts() {
            for font in Font::iter(Bytes::new(data.to_vec())) {
                book.push(font.info().clone());
                fonts.push(font);
            }
        }
        (LazyHash::new(book), fonts)
    });
    (book, fonts.as_slice())
}

impl World for Snippet {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        self.book
    }

    fn main(&self) -> FileId {
        self.main
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main {
            Ok(self.source.clone())
        } else {
            Err(FileError::NotFound(MAIN.into()))
        }
    }

    fn file(&self, _id: FileId) -> FileResult<Bytes> {
        Err(FileError::NotFound(MAIN.into()))
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn room() -> Room {
        Room {
            cell: (10, 20),
            cols: 100,
            rows: 30,
            colour: (205, 214, 244),
            scale: 1.0,
        }
    }

    #[test]
    fn a_formula_is_typeset_into_a_picture_at_the_terminal_s_pixel_size() {
        let room = Room {
            cell: (8, 17),
            cols: 100,
            rows: 10,
            colour: (220, 220, 220),
            scale: 1.0,
        };
        let formula = render(r"E = m c^2", &room).expect("a formula renders");
        assert_eq!(formula.image.media_type, "image/png");
        assert!(formula.image.width > 8, "{:?}", formula.image);
        assert_eq!(formula.cells.1, 2, "{formula:?}");
        assert!(
            formula.image.height >= 2 * room.cell.1,
            "the raster is finer than the box it fills: {:?}",
            formula.image
        );
        let again = render(r"E = m c^2", &room).expect("a formula renders");
        assert_eq!(formula.image.data, again.image.data);
    }

    #[test]
    fn a_formula_in_a_line_is_one_row_of_cells() {
        let room = Room {
            cell: (8, 17),
            cols: 100,
            rows: 1,
            colour: (220, 220, 220),
            scale: 1.0,
        };
        let formula = render_inline(r"a^2 + b^2", &room).expect("a formula renders");
        let bound = render_inline(r"k \epsilon^2 \gtrsim \log n", &room)
            .expect("an inline formula renders");
        assert_eq!(bound.cells.1, 1, "one row: {bound:?}");
        assert!(formula.inline, "it sits inside a line");
        assert_eq!(
            formula.cells.1, 1,
            "one row, whatever it holds: {formula:?}"
        );
        assert!(formula.cells.0 > 2, "as wide as it is: {formula:?}");
        assert!(
            formula.image.height >= room.cell.1 * RESOLUTION,
            "the raster is finer than the box it fills: {:?}",
            formula.image
        );
        let drawn = formula.image.width as f32 / formula.image.height as f32;
        let box_ratio = (formula.cells.0 as f32 * room.cell.0 as f32) / room.cell.1 as f32;
        assert!(
            (drawn / box_ratio - 1.0).abs() < 0.02,
            "the picture is the box's shape: {drawn} against {box_ratio}, {:?}",
            formula.image
        );
        let again = render_inline(r"a^2 + b^2", &room).expect("a formula renders");
        assert_eq!(formula.image.data, again.image.data);
    }

    #[test]
    fn a_formula_in_a_line_sits_on_the_line_s_baseline() {
        let room = Room {
            cell: (8, 20),
            cols: 100,
            rows: 1,
            colour: (0, 0, 0),
            scale: 1.0,
        };
        let formula = render_inline("x", &room).expect("a letter renders");
        let rows = ink_rows_of(&formula.image.data);
        let (top, bottom) = rows.expect("a letter has ink");
        let height = formula.image.height as f32;
        let baseline = INLINE_BASELINE * height;
        assert!(
            (bottom as f32 - baseline).abs() <= 2.0,
            "the ink ends on the baseline: ink {top}..{bottom} of {height}, baseline {baseline}"
        );
        assert!((top as f32) < baseline, "above the baseline");
        assert!(top as f32 > height * 0.2, "not at the very top: {top}");
    }

    #[test]
    fn a_formula_in_a_line_too_tall_for_one_row_is_left_to_its_source() {
        let room = Room {
            cell: (8, 20),
            cols: 100,
            rows: 1,
            colour: (0, 0, 0),
            scale: 1.0,
        };
        assert!(render_inline(r"\frac{1}{1 + \frac{1}{x}}", &room).is_none());
        assert!(render_inline(r"\frac{a}{b}", &room).is_some());
    }

    fn ink_rows_of(png: &str) -> Option<(u32, u32)> {
        let bytes = general_purpose::STANDARD.decode(png).ok()?;
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().ok()?;
        let mut buffer = vec![0; reader.output_buffer_size()?];
        let info = reader.next_frame(&mut buffer).ok()?;
        let row_bytes = info.width as usize * 4;
        let mut first = None;
        let mut last = 0;
        for y in 0..info.height as usize {
            let row = &buffer[y * row_bytes..(y + 1) * row_bytes];
            if row.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 8) {
                first.get_or_insert(y as u32);
                last = y as u32;
            }
        }
        first.map(|first| (first, last))
    }

    #[test]
    fn a_larger_scale_draws_a_larger_formula() {
        let one = render(r"E = m c^2", &room()).expect("a formula renders");
        let bigger = Room {
            scale: 1.5,
            ..room()
        };
        let and_a_half = render(r"E = m c^2", &bigger).expect("a formula renders");
        assert!(
            and_a_half.cells.0 >= one.cells.0 && and_a_half.cells.1 >= one.cells.1,
            "{and_a_half:?} {one:?}"
        );
        assert!(
            and_a_half.image.width > one.image.width,
            "{:?} {:?}",
            and_a_half.image,
            one.image
        );
        assert_ne!(and_a_half.image.data, one.image.data);
        let absurd = Room {
            scale: 500.0,
            ..room()
        };
        let capped = render(r"E = m c^2", &absurd).expect("a formula renders");
        let four = Room {
            scale: MAX_SCALE,
            ..room()
        };
        let allowed = render(r"E = m c^2", &four).expect("a formula renders");
        assert_eq!(
            (capped.cells, capped.image.width, capped.image.height),
            (allowed.cells, allowed.image.width, allowed.image.height)
        );
    }

    #[test]
    fn a_formula_with_no_room_is_left_to_its_source() {
        assert!(render(r"\frac{a+b+c+d+e+f}{g+h+i+j+k}", &Room::tiny()).is_none());
        assert!(render(r"\foo{x}", &Room::tiny()).is_none());
    }

    #[test]
    fn latex_rejects_oversized_and_deep_snippets() {
        assert!(render(&"x".repeat(MAX_LATEX_BYTES + 1), &room()).is_none());
        let nested = format!(
            "{}x{}",
            "{".repeat(MAX_LATEX_DEPTH + 1),
            "}".repeat(MAX_LATEX_DEPTH + 1)
        );
        assert!(render(&nested, &room()).is_none());
    }

    #[test]
    fn latex_and_typst_use_separate_engines_and_cache_entries() {
        let source = "frac(a, b)";
        let latex = render(source, &room()).unwrap();
        let typst = render_typst(source, &room()).unwrap();
        assert_eq!(latex.notation, Notation::Latex);
        assert_eq!(typst.notation, Notation::Typst);
        assert_ne!(latex.image.data, typst.image.data);
        assert!(render_typst(r"\frac{a}{b}", &room()).is_none());
        assert!(render(r"\input{file}", &room()).is_none());
        assert!(render(r"\begin{pmatrix}a & b \\ \foo & d\end{pmatrix}", &room()).is_none());
    }

    #[test]
    fn a_formula_written_the_way_people_write_it_is_typeset() {
        for formula in [
            r"\int_0^1 x^2 \, dx = \frac{1}{3}",
            r"\sum_{k=1}^{n} k = \frac{n(n+1)}{2}",
            r"\det \begin{pmatrix} a & b \\ c & d \end{pmatrix} = ad - bc",
            r"\sqrt[3]{\frac{\alpha + \beta}{2}} \le \lim_{n\to\infty} \left(1 + \frac{1}{n}\right)^n",
            r"\frac{\partial^2 u}{\partial t^2} = c^2 \nabla^2 u + \frac{1}{\rho} \int_{\Omega} f \, dV",
            r"\{ x \in \mathbb{R} : x > 0 \}",
            r"r^\top \delta > b-r^\top h_q",
            r"k \epsilon^2 \gtrsim \log n",
            r"\mathcal{L} = -\sum_{(a \succ b)} \log \sigma\big(r_\theta(x_a) - r_\theta(x_b)\big)",
        ] {
            assert!(render(formula, &room()).is_some(), "{formula}");
        }
    }
}
