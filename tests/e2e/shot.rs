//! A PNG of the emulated screen, drawn from its cells: no terminal application
//! or recording is involved. Text that differs from run to run is blanked first.
//! Fonts and their licenses: FONTS.md.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::Format;
use swash::{FontRef, GlyphId};

/// Pixels per cell, at the 2x scale of a sharp screenshot.
const CELL_W: usize = 16;
const CELL_H: usize = 38;
/// The em size of the text: a half-width glyph of the CJK font is half of it.
const EM: f32 = 32.0;
const BASELINE: i32 = 29;
const PAD: usize = 16;

const BACKGROUND: Rgb = [0x16, 0x18, 0x1d];
const FOREGROUND: Rgb = [0xd4, 0xd7, 0xdd];
const ANSI: [Rgb; 16] = [
    [0x2a, 0x2e, 0x36],
    [0xe0, 0x6c, 0x75],
    [0x98, 0xc3, 0x79],
    [0xd1, 0x9a, 0x66],
    [0x61, 0xaf, 0xef],
    [0xc6, 0x78, 0xdd],
    [0x56, 0xb6, 0xc2],
    [0xab, 0xb2, 0xbf],
    [0x6b, 0x71, 0x7d],
    [0xf0, 0x87, 0x8f],
    [0xb1, 0xd9, 0x91],
    [0xe5, 0xc0, 0x7b],
    [0x82, 0xc4, 0xff],
    [0xd8, 0x96, 0xee],
    [0x74, 0xd0, 0xdb],
    [0xf2, 0xf3, 0xf5],
];

type Rgb = [u8; 3];

/// Where the screenshots go; `None` when none are asked for.
fn output() -> Option<PathBuf> {
    std::env::var_os("EHT_E2E_SCREENSHOTS").map(PathBuf::from)
}

pub struct Fonts {
    regular: Vec<u8>,
    bold: Vec<u8>,
    symbols: Vec<u8>,
    emoji: Vec<u8>,
}

fn fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();
    FONTS.get_or_init(|| {
        let read = |name: &str| {
            let path = crate::sandbox::assets().join("fonts").join(name);
            std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        };
        Fonts {
            regular: read("mono-regular.otf"),
            bold: read("mono-bold.otf"),
            symbols: read("symbols.ttf"),
            emoji: read("emoji.ttf"),
        }
    })
}

#[derive(Clone)]
struct Cell {
    text: String,
    fg: Rgb,
    bg: Rgb,
    underline: bool,
    bold: bool,
    wide: bool,
}

fn color(color: vt100::Color, default: Rgb) -> Rgb {
    match color {
        vt100::Color::Default => default,
        vt100::Color::Rgb(r, g, b) => [r, g, b],
        vt100::Color::Idx(index @ 0..16) => ANSI[usize::from(index)],
        vt100::Color::Idx(index @ 16..232) => {
            let index = index - 16;
            let level = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
            [level(index / 36), level(index / 6 % 6), level(index % 6)]
        }
        vt100::Color::Idx(index) => [8 + (index - 232) * 10; 3],
    }
}

fn blend(front: Rgb, back: Rgb, alpha: u8) -> Rgb {
    std::array::from_fn(|i| {
        let alpha = u32::from(alpha);
        let mixed = (u32::from(front[i]) * alpha + u32::from(back[i]) * (255 - alpha)) / 255;
        u8::try_from(mixed).unwrap_or(u8::MAX)
    })
}

fn cells(screen: &vt100::Screen) -> Vec<Vec<Cell>> {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let cursor = (!screen.hide_cursor()).then(|| screen.cursor_position());
    (0..rows)
        .map(|row| {
            (0..cols)
                .map(|col| {
                    let cell = screen.cell(row, col).expect("cell in range");
                    let mut fg = color(cell.fgcolor(), FOREGROUND);
                    let mut bg = color(cell.bgcolor(), BACKGROUND);
                    if cell.inverse() {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    if cell.dim() {
                        fg = blend(fg, bg, 140);
                    }
                    if cursor == Some((row, col)) {
                        bg = FOREGROUND;
                        fg = BACKGROUND;
                    }
                    Cell {
                        text: if cell.is_wide_continuation() {
                            String::new()
                        } else {
                            cell.contents().to_string()
                        },
                        fg,
                        bg,
                        underline: cell.underline(),
                        bold: cell.bold(),
                        wide: cell.is_wide(),
                    }
                })
                .collect()
        })
        .collect()
}

/// Replace one character per cell, so that the layout stays.
fn mask_row(row: &mut [Cell], mask: impl Fn(&mut Vec<char>)) {
    let at: Vec<usize> = (0..row.len()).filter(|i| row[*i].text.len() <= 4).collect();
    let mut chars: Vec<char> = at
        .iter()
        .map(|i| row[*i].text.chars().next().unwrap_or(' '))
        .collect();
    let before = chars.clone();
    mask(&mut chars);
    for ((i, old), new) in at.into_iter().zip(before).zip(chars) {
        if old != new {
            row[i].text = new.to_string();
        }
    }
}

fn find(chars: &[char], needle: &str, from: usize) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    (from..chars.len().saturating_sub(needle.len() - 1))
        .find(|i| chars[*i..*i + needle.len()] == needle[..])
}

/// Overwrite the text after every `prefix` while `keep` accepts it.
fn mask_after(chars: &mut [char], prefix: &str, with: char, keep: impl Fn(char) -> bool) {
    let mut from = 0;
    while let Some(start) = find(chars, prefix, from) {
        from = start + prefix.chars().count();
        for c in chars[from..].iter_mut().take_while(|c| keep(**c)) {
            *c = with;
        }
    }
}

/// Everything that changes between runs: the sandbox's random directory name,
/// the fake model's port, the version, elapsed times, task ids and the spinner.
fn mask(chars: &mut [char], sandbox: &str) {
    let random = sandbox.len() - "/tmp/eht-e2e-".len();
    // A long path is shortened from the left, so match its end.
    if let Some(start) = find(chars, &sandbox[sandbox.len() - random..], 0) {
        chars[start..start + random].fill('0');
    }
    mask_after(chars, "127.0.0.1:", '0', |c| c.is_ascii_digit());
    mask_after(chars, "Task ID: ", '0', |c| c.is_ascii_alphanumeric());
    mask_after(chars, "jcode-bg-tasks/", '0', |c| c.is_ascii_alphanumeric());
    // The version: `eht 1.2.3` becomes `eht 0.0.0`.
    let mut from = 0;
    while let Some(start) = find(chars, "eht ", from) {
        from = start + 4;
        for c in chars[from..]
            .iter_mut()
            .take_while(|c| c.is_ascii_digit() || **c == '.')
        {
            if c.is_ascii_digit() {
                *c = '0';
            }
        }
    }
    for i in 0..chars.len() {
        if ('\u{2800}'..='\u{28ff}').contains(&chars[i]) {
            chars[i] = '⠋';
        }
        // Elapsed times: `0.1s`, `(2s ·`, `16s ago`.
        if chars[i] == 's' && !chars.get(i + 1).is_some_and(|c| c.is_alphanumeric()) {
            for j in (0..i).rev() {
                match chars[j] {
                    '0'..='9' => chars[j] = '0',
                    '.' => {}
                    _ => break,
                }
            }
        }
    }
}

/// Write `<name>.png` into the screenshot directory, if there is one.
pub fn save(name: &str, screen: &vt100::Screen, sandbox: &Path) {
    let Some(dir) = output() else { return };
    let mut grid = cells(screen);
    let sandbox = sandbox.to_string_lossy();
    for row in &mut grid {
        mask_row(row, |chars| mask(chars, &sandbox));
    }
    std::fs::create_dir_all(&dir).expect("screenshot directory");
    write(&dir.join(format!("{name}.png")), &grid);
}

struct Canvas {
    pixels: Vec<u8>,
    width: usize,
    height: usize,
}

impl Canvas {
    fn put(&mut self, x: i32, y: i32, color: Rgb, alpha: u8) {
        let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else {
            return;
        };
        if x >= self.width || y >= self.height {
            return;
        }
        let at = (y * self.width + x) * 3;
        let back = [self.pixels[at], self.pixels[at + 1], self.pixels[at + 2]];
        self.pixels[at..at + 3].copy_from_slice(&blend(color, back, alpha));
    }

    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: Rgb) {
        for py in y..y + h {
            for px in x..x + w {
                self.put(to_i32(px), to_i32(py), color, 255);
            }
        }
    }
}

fn to_i32(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// The arms of a light box-drawing character: left, right, up, down.
fn box_arms(c: char) -> Option<[bool; 4]> {
    Some(match c {
        '─' | '━' | '╌' => [true, true, false, false],
        '│' => [false, false, true, true],
        '┌' | '╭' => [false, true, false, true],
        '┐' | '╮' => [true, false, false, true],
        '└' | '╰' => [false, true, true, false],
        '┘' | '╯' => [true, false, true, false],
        '├' => [false, true, true, true],
        '┤' => [true, false, true, true],
        '┬' => [true, true, false, true],
        '┴' => [true, true, true, false],
        '┼' => [true, true, true, true],
        _ => return None,
    })
}

/// The font for `c` and its glyph: emoji that the text fonts lack or that fill
/// two cells come from the colour font.
fn glyph(c: char, bold: bool, wide: bool) -> Option<(FontRef<'static>, GlyphId, bool)> {
    let fonts = fonts();
    let font = |data: &'static [u8]| FontRef::from_index(data, 0).expect("font file");
    let text = font(if bold { &fonts.bold } else { &fonts.regular });
    let symbols = font(&fonts.symbols);
    let emoji = font(&fonts.emoji);
    // The CJK font draws many symbols full width; in one cell the narrow
    // symbol font fits better.
    let order: [(FontRef<'static>, bool); 3] = if wide {
        [(emoji, true), (text, false), (symbols, false)]
    } else if c.is_ascii() {
        [(text, false), (symbols, false), (emoji, true)]
    } else {
        [(symbols, false), (text, false), (emoji, true)]
    };
    order.into_iter().find_map(|(font, color)| {
        let id = font.charmap().map(c);
        (id != 0).then_some((font, id, color))
    })
}

#[expect(
    clippy::many_single_char_names,
    reason = "coordinates and colour channels"
)]
fn draw_char(
    canvas: &mut Canvas,
    context: &mut ScaleContext,
    c: char,
    cell: &Cell,
    x: usize,
    y: usize,
) {
    let span = if cell.wide { 2 * CELL_W } else { CELL_W };
    if let Some([left, right, up, down]) = box_arms(c) {
        let (cx, cy) = (x + CELL_W / 2 - 1, y + CELL_H / 2 - 1);
        if left {
            canvas.fill(x, cy, CELL_W / 2 + 1, 2, cell.fg);
        }
        if right {
            canvas.fill(cx, cy, CELL_W / 2 + 1, 2, cell.fg);
        }
        if up {
            canvas.fill(cx, y, 2, CELL_H / 2 + 1, cell.fg);
        }
        if down {
            canvas.fill(cx, cy, 2, CELL_H / 2 + 1, cell.fg);
        }
        return;
    }
    let Some((font, id, is_color)) = glyph(c, cell.bold, cell.wide) else {
        return;
    };
    #[expect(clippy::cast_precision_loss, reason = "a few pixels")]
    let span_px = span as f32;
    let advance = font.glyph_metrics(&[]).scale(EM).advance_width(id);
    // Shrink what is wider than its cells.
    let size = if advance > span_px {
        EM * span_px / advance
    } else {
        EM
    };
    let mut scaler = context.builder(font).size(size).hint(false).build();
    let sources: &[Source] = if is_color {
        &[Source::ColorBitmap(StrikeWith::BestFit), Source::Outline]
    } else {
        &[Source::Outline]
    };
    let Some(image) = Render::new(sources)
        .format(Format::Alpha)
        .render(&mut scaler, id)
    else {
        return;
    };
    let width = i32::try_from(image.placement.width).unwrap_or(0);
    let height = i32::try_from(image.placement.height).unwrap_or(0);
    let left = if is_color {
        to_i32(x) + (to_i32(span) - width) / 2
    } else {
        to_i32(x) + image.placement.left
    };
    let top = if is_color {
        to_i32(y) + (to_i32(CELL_H) - height) / 2
    } else {
        to_i32(y) + BASELINE - image.placement.top
    };
    let mut data = image.data.iter();
    for row in 0..height {
        for col in 0..width {
            if image.content == Content::Color {
                let [r, g, b, a] = std::array::from_fn(|_| data.next().copied().unwrap_or(0));
                canvas.put(left + col, top + row, [r, g, b], a);
            } else {
                let alpha = data.next().copied().unwrap_or(0);
                canvas.put(left + col, top + row, cell.fg, alpha);
            }
        }
    }
}

fn write(path: &Path, grid: &[Vec<Cell>]) {
    let cols = grid.first().map_or(0, Vec::len);
    let width = cols * CELL_W + 2 * PAD;
    let height = grid.len() * CELL_H + 2 * PAD;
    let mut canvas = Canvas {
        pixels: BACKGROUND.repeat(width * height),
        width,
        height,
    };
    // All backgrounds first: a wide glyph reaches into the next cell.
    for (row, cells) in grid.iter().enumerate() {
        for (col, cell) in cells.iter().enumerate() {
            canvas.fill(
                PAD + col * CELL_W,
                PAD + row * CELL_H,
                CELL_W,
                CELL_H,
                cell.bg,
            );
        }
    }
    let mut context = ScaleContext::new();
    for (row, cells) in grid.iter().enumerate() {
        for (col, cell) in cells.iter().enumerate() {
            let (x, y) = (PAD + col * CELL_W, PAD + row * CELL_H);
            // Joiners and variation selectors have nothing to draw.
            for c in cell
                .text
                .chars()
                .filter(|c| !matches!(c, ' ' | '\u{200d}' | '\u{fe0f}'))
            {
                draw_char(&mut canvas, &mut context, c, cell, x, y);
            }
            if cell.underline {
                canvas.fill(x, y + CELL_H - 5, CELL_W, 2, cell.fg);
            }
        }
    }
    let file = std::fs::File::create(path).expect("screenshot file");
    let mut encoder = png::Encoder::new(
        std::io::BufWriter::new(file),
        u32::try_from(width).expect("width"),
        u32::try_from(height).expect("height"),
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&canvas.pixels))
        .expect("write the PNG");
}
