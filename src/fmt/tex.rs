//! `LaTeX` / `mhchem` math compiler backed by `ratex-*`.
//! Zero-copy fast-path when no `\ce{...}` macro is present.

use core::cell::RefCell;
use std::{borrow::Cow, sync::OnceLock};

use crate::{
    err::Error,
    fmt::{font, heal, svg, trim_ascii},
    scene::{GlyphRun, Path, Rect, Scene, Verb},
    theme::{self, ColorToken, Palette},
};
use ratex_font::FontId;
use ratex_types::{display_item::DisplayItem, path_command::PathCommand};
use skrifa::{FontRef, MetadataProvider as _};

const KATEX_FONT_FILES: [&str; 20] = [
    "KaTeX_AMS-Regular.ttf",
    "KaTeX_Caligraphic-Bold.ttf",
    "KaTeX_Caligraphic-Regular.ttf",
    "KaTeX_Fraktur-Bold.ttf",
    "KaTeX_Fraktur-Regular.ttf",
    "KaTeX_Main-Bold.ttf",
    "KaTeX_Main-BoldItalic.ttf",
    "KaTeX_Main-Italic.ttf",
    "KaTeX_Main-Regular.ttf",
    "KaTeX_Math-BoldItalic.ttf",
    "KaTeX_Math-Italic.ttf",
    "KaTeX_SansSerif-Bold.ttf",
    "KaTeX_SansSerif-Italic.ttf",
    "KaTeX_SansSerif-Regular.ttf",
    "KaTeX_Script-Regular.ttf",
    "KaTeX_Size1-Regular.ttf",
    "KaTeX_Size2-Regular.ttf",
    "KaTeX_Size3-Regular.ttf",
    "KaTeX_Size4-Regular.ttf",
    "KaTeX_Typewriter-Regular.ttf",
];
const MAIN_REGULAR_SLOT: u8 = 8;
/// Canonical terminal cell height matching `image::Context::vector_scale` (`cell_h / 18.0`).
/// With `em == CANONICAL_CELL_H`, `1 KaTeX em === 1.0 * terminal cell_h` (`KaTeX`'s 1.21em optical
/// ratio cancels ~1.2 terminal line-height), so the terminal's `cell_h` owns the final glyph size.
const CANONICAL_CELL_H: f64 = 18.0;

static KATEX_FACES: OnceLock<[Option<FontRef<'static>>; 20]> = OnceLock::new();

fn katex_slot(font: &str) -> u8 {
    match font {
        "AMS-Regular" => 0,
        "Caligraphic-Bold" => 1,
        "Caligraphic-Regular" => 2,
        "Fraktur-Bold" => 3,
        "Fraktur-Regular" => 4,
        "Main-Bold" => 5,
        "Main-BoldItalic" => 6,
        "Main-Italic" => 7,
        "Math-BoldItalic" => 9,
        "Math-Italic" => 10,
        "SansSerif-Bold" => 11,
        "SansSerif-Italic" => 12,
        "SansSerif-Regular" => 13,
        "Script-Regular" => 14,
        "Size1-Regular" => 15,
        "Size2-Regular" => 16,
        "Size3-Regular" => 17,
        "Size4-Regular" => 18,
        "Typewriter-Regular" => 19,
        _ => MAIN_REGULAR_SLOT,
    }
}

pub(crate) fn katex_face_by_slot(slot: u8) -> Option<&'static FontRef<'static>> {
    let faces = KATEX_FACES.get_or_init(|| {
        core::array::from_fn(
            |i| match ratex_katex_fonts::ttf_bytes(KATEX_FONT_FILES[i])? {
                Cow::Borrowed(bytes) => FontRef::new(bytes).ok(),
                Cow::Owned(_) => None,
            },
        )
    });
    faces
        .get(usize::from(slot))
        .and_then(Option::as_ref)
        .or_else(|| faces[usize::from(MAIN_REGULAR_SLOT)].as_ref())
}

/// Emit a compact 20-byte `KaTeX` `GlyphRun` (zero `points`/`verbs`/`text_pool` allocation).
/// Returns `true` if the glyph exists in the embedded `KaTeX` font.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Q12.4 font_q4 is clamped to 1..=u16::MAX"
)]
fn emit_katex_glyph(
    scene: &mut Scene,
    font: &str,
    char_code: u32,
    px: f32,
    py: f32,
    glyph_em: f32,
) -> bool {
    let font_id = FontId::parse(font).unwrap_or(FontId::MainRegular);
    if matches!(
        font_id,
        FontId::CjkRegular | FontId::CjkFallback | FontId::EmojiFallback
    ) {
        return false;
    }
    let slot = katex_slot(font);
    let Some(face) = katex_face_by_slot(slot) else {
        return false;
    };
    let ch = ratex_font::katex_ttf_glyph_char(font_id, char_code);
    let Some(gid) = face.charmap().map(ch).filter(|g| g.to_u32() != 0) else {
        return false;
    };
    let font_q4 = (glyph_em * 16.0).round().clamp(1.0, f32::from(u16::MAX)) as u16;
    scene.push_katex_glyph(px, py, gid.to_u32(), ColorToken::ACCENT, font_q4, slot);
    true
}

#[inline]
fn strip_delims(src: &[u8]) -> &[u8] {
    let trimmed = trim_ascii(src);
    if let Some(inner) = trimmed
        .strip_prefix(b"\x24\x24")
        .and_then(|s| s.strip_suffix(b"\x24\x24"))
    {
        return trim_ascii(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix(b"\\[")
        .and_then(|s| s.strip_suffix(b"\\]"))
    {
        return trim_ascii(inner);
    }
    if let Some(inner) = trimmed
        .strip_prefix(b"\\(")
        .and_then(|s| s.strip_suffix(b"\\)"))
    {
        return trim_ascii(inner);
    }
    trimmed
        .strip_prefix(b"$")
        .and_then(|s| s.strip_suffix(b"$"))
        .map_or(trimmed, trim_ascii)
}

fn compile_expr(
    expr: &str,
    display: bool,
    palette: &Palette,
    out_svg: &mut Vec<u8>,
) -> Result<(), Error> {
    let nodes = ratex_parser::parse(expr).map_err(|_| Error::LatexCompile)?;
    let style = if display {
        ratex_types::MathStyle::Display
    } else {
        ratex_types::MathStyle::Text
    };
    let opts = ratex_layout::LayoutOptions::default().with_style(style);
    let lbox = ratex_layout::layout(&nodes, &opts);
    let display_list = ratex_layout::to_display_list(&lbox);
    let svg_opts = ratex_svg::SvgOptions {
        font_size: CANONICAL_CELL_H,
        padding: CANONICAL_CELL_H * 0.05,
        embed_glyphs: true,
        ..ratex_svg::SvgOptions::default()
    };
    let svg_str = ratex_svg::render_to_svg_with_color_syntax(
        &display_list,
        &svg_opts,
        ratex_svg::SvgColorSyntax::Rgb,
    );
    svg::rewrite_colors_as(
        svg_str.as_bytes(),
        palette,
        theme::SemanticRole::Accent,
        out_svg,
    );
    Ok(())
}

/// Compile `LaTeX` (with optional inline `\ce{...}`) into theme-adapted SVG inside `out_svg`.
///
/// # Errors
/// Returns `Error::LatexCompile` if UTF-8 validation or `ratex_parser::parse` fails.
pub fn compile_latex(
    latex_bytes: &[u8],
    display: bool,
    palette: &Palette,
    out_svg: &mut Vec<u8>,
) -> Result<(), Error> {
    let expr = core::str::from_utf8(strip_delims(latex_bytes)).map_err(|_| Error::LatexCompile)?;
    compile_expr(expr, display, palette, out_svg)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexMode {
    Complete,
    Streaming,
}

/// Compile `LaTeX` with an explicit compilation mode (`Complete` or `Streaming`).
///
/// # Errors
/// Returns `Error::LatexCompile` if compilation or repair fails.
pub fn compile_latex_mode(
    latex_bytes: &[u8],
    display: bool,
    palette: &Palette,
    mode: TexMode,
    heal_buf: &mut Vec<u8>,
    out_svg: &mut Vec<u8>,
) -> Result<(), Error> {
    match mode {
        TexMode::Complete => compile_latex(latex_bytes, display, palette, out_svg),
        TexMode::Streaming => {
            compile_latex_streaming(latex_bytes, display, palette, heal_buf, out_svg)
        }
    }
}

/// Compile a live (possibly incomplete) expression after bounded structural repair.
/// Complete expressions borrow the original bytes and do not copy through the healer.
///
/// # Errors
/// Returns `Error::LatexCompile` when the repaired expression cannot be parsed.
pub fn compile_latex_streaming(
    latex_bytes: &[u8],
    display: bool,
    palette: &Palette,
    heal_buf: &mut Vec<u8>,
    out_svg: &mut Vec<u8>,
) -> Result<(), Error> {
    compile_latex(heal::heal(latex_bytes, heal_buf), display, palette, out_svg)
}

fn map_math_char(font: &str, cp: u32) -> char {
    let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
    let Ok(b) = u8::try_from(cp) else {
        return ch;
    };
    match font {
        "Caligraphic-Regular" | "Script-Regular" => match b {
            b'B' => 'ℬ',
            b'E' => 'ℰ',
            b'F' => 'ℱ',
            b'H' => 'ℋ',
            b'I' => 'ℐ',
            b'L' => 'ℒ',
            b'M' => 'ℳ',
            b'R' => 'ℛ',
            b'A'..=b'Z' => char::from_u32(0x1D49C + u32::from(b - b'A')).unwrap_or(ch),
            _ => ch,
        },
        "AMS-Regular" => match b {
            b'C' => 'ℂ',
            b'H' => 'ℍ',
            b'N' => 'ℕ',
            b'P' => 'ℙ',
            b'Q' => 'ℚ',
            b'R' => 'ℝ',
            b'Z' => 'ℤ',
            b'A'..=b'Z' => char::from_u32(0x1D538 + u32::from(b - b'A')).unwrap_or(ch),
            _ => ch,
        },
        "Fraktur-Regular" | "Fraktur-Bold" => match b {
            b'C' => 'ℭ',
            b'H' => 'ℌ',
            b'I' => 'ℑ',
            b'R' => 'ℜ',
            b'Z' => 'ℨ',
            b'A'..=b'Z' => char::from_u32(0x1D504 + u32::from(b - b'A')).unwrap_or(ch),
            b'a'..=b'z' => char::from_u32(0x1D51E + u32::from(b - b'a')).unwrap_or(ch),
            _ => ch,
        },
        _ => ch,
    }
}

fn font_style(font: &str) -> (u8, f64) {
    let mut flags = 0u8;
    if font.contains("Bold") {
        flags |= GlyphRun::BOLD;
    }
    if font.contains("Italic") {
        flags |= GlyphRun::ITALIC;
    }
    if font.starts_with("Typewriter") {
        flags |= GlyphRun::MONO;
    }
    let scale = match font {
        "Size1-Regular" => 1.2,
        "Size2-Regular" => 1.6,
        "Size3-Regular" => 2.0,
        "Size4-Regular" => 2.4,
        _ => 1.0,
    };
    (flags, scale)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "font_px is clamped to 1..=255 and display coordinates fit f32"
)]
fn emit_display_list(expr: &str, display: bool, scene: &mut Scene) -> Result<f32, Error> {
    let nodes = ratex_parser::parse(expr).map_err(|_| Error::LatexCompile)?;
    let style = if display {
        ratex_types::MathStyle::Display
    } else {
        ratex_types::MathStyle::Text
    };
    let opts = ratex_layout::LayoutOptions::default().with_style(style);
    let lbox = ratex_layout::layout(&nodes, &opts);
    let dlist = ratex_layout::to_display_list(&lbox);

    let em = CANONICAL_CELL_H;
    let pad = CANONICAL_CELL_H * 0.05;
    let oy = f64::from(scene.height) + pad;

    for item in &dlist.items {
        match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                ..
            } => {
                let px = x.mul_add(em, pad) as f32;
                let py = y.mul_add(em, oy) as f32;
                if emit_katex_glyph(scene, font, *char_code, px, py, (scale * em) as f32) {
                    continue;
                }
                let ch = map_math_char(font, *char_code);
                if ch.is_control() || ch == ' ' {
                    continue;
                }
                let (flags, size_mult) = font_style(font);
                let font_px = (scale * em * size_mult).round().clamp(1.0, 255.0) as u16;
                let mut utf8 = [0u8; 4];
                let s = ch.encode_utf8(&mut utf8);
                scene.push_text_styled(px, py, s, ColorToken::ACCENT, font_px, flags);
            }
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                ..
            } => {
                scene.push_rect(Rect {
                    x: x.mul_add(em, pad) as f32,
                    y: (y - thickness * 0.5).mul_add(em, oy) as f32,
                    w: (width * em) as f32,
                    h: (thickness * em).max(0.8) as f32,
                    color: ColorToken::ACCENT,
                    radius: 0,
                    stroke_width: 0,
                    flags: Rect::FILL,
                });
            }
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                ..
            } => {
                scene.push_rect(Rect {
                    x: x.mul_add(em, pad) as f32,
                    y: y.mul_add(em, oy) as f32,
                    w: (width * em) as f32,
                    h: (height * em) as f32,
                    color: ColorToken::ACCENT,
                    radius: 0,
                    stroke_width: 0,
                    flags: Rect::FILL,
                });
            }
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                ..
            } => emit_path(
                scene,
                x.mul_add(em, pad),
                y.mul_add(em, oy),
                em,
                commands,
                *fill,
            ),
        }
    }

    // Reserve right margin so `raster::append_text` (`max_x = canvas_w - 4.0`) never clips trailing glyphs.
    let total_w = 2.0_f64.mul_add(pad, dlist.width * em) as f32 + 4.0;
    let total_h = 2.0_f64.mul_add(pad, (dlist.height + dlist.depth) * em) as f32;
    scene.width = scene.width.max(total_w);
    scene.height += total_h;
    Ok(total_w)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "display coordinates fit f32"
)]
fn emit_path(scene: &mut Scene, bx: f64, by: f64, em: f64, commands: &[PathCommand], fill: bool) {
    let (Ok(pt_start), Ok(verb_start)) = (
        u32::try_from(scene.points.len()),
        u32::try_from(scene.verbs.len()),
    ) else {
        return;
    };
    let pt = |px: f64, py: f64| [px.mul_add(em, bx) as f32, py.mul_add(em, by) as f32];
    for &cmd in commands {
        match cmd {
            PathCommand::MoveTo { x, y } => {
                scene.points.push(pt(x, y));
                scene.verbs.push(Verb::MoveTo);
            }
            PathCommand::LineTo { x, y } => {
                scene.points.push(pt(x, y));
                scene.verbs.push(Verb::LineTo);
            }
            PathCommand::QuadTo { x1, y1, x, y } => {
                scene.points.push(pt(x1, y1));
                scene.points.push(pt(x, y));
                scene.verbs.push(Verb::QuadTo);
            }
            PathCommand::CubicTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => {
                scene.points.push(pt(x1, y1));
                scene.points.push(pt(x2, y2));
                scene.points.push(pt(x, y));
                scene.verbs.push(Verb::CubicTo);
            }
            PathCommand::Close => scene.verbs.push(Verb::Close),
        }
    }
    let (Ok(pt_count), Ok(verb_count)) = (
        u32::try_from(scene.points.len().saturating_sub(pt_start as usize)),
        u32::try_from(scene.verbs.len().saturating_sub(verb_start as usize)),
    ) else {
        return;
    };
    if verb_count > 0 {
        scene.paths.push(Path {
            pt_start,
            pt_count,
            verb_start,
            verb_count,
            color: ColorToken::ACCENT,
            stroke_width: 1,
            flags: if fill { Path::FILL } else { Path::STROKE },
            _pad: 0,
        });
    }
}

const CACHE_SETS: usize = 16;
const CACHE_WAYS: usize = 4;
const CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_CACHED_SRC: usize = 4096;

#[inline]
const fn plru_touch(bits: u8, way: usize) -> u8 {
    match way & 3 {
        0 => bits | 0b011,
        1 => (bits | 0b001) & !0b010,
        2 => (bits & !0b001) | 0b100,
        _ => bits & !0b101,
    }
}

#[inline]
const fn plru_victim(bits: u8) -> usize {
    let b0 = (bits & 1) as usize;
    let b_sub = ((bits >> (1 + b0)) & 1) as usize;
    (b0 << 1) | b_sub
}

#[inline]
fn hash_key(src: &[u8], flags: u8) -> u64 {
    let mut h = 0x9E37_79B9_7F4A_7C15_u64 ^ u64::from(flags) ^ (src.len() as u64);
    let (chunks, rem) = src.as_chunks::<8>();
    for &arr in chunks {
        h = (h ^ u64::from_le_bytes(arr)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    }
    let mut tail = 0u64;
    for (i, &b) in rem.iter().enumerate() {
        tail |= u64::from(b) << (i * 8);
    }
    h = (h ^ tail).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    (h ^ (h >> 33)) | 1
}

#[derive(Default)]
struct CachedScene {
    src: Vec<u8>,
    glyphs: Vec<GlyphRun>,
    rects: Vec<Rect>,
    paths: Vec<Path>,
    points: Vec<[f32; 2]>,
    verbs: Vec<Verb>,
    text_pool: Vec<u8>,
    w: f32,
    h: f32,
    flags: u8,
}

impl CachedScene {
    const fn byte_len(&self) -> usize {
        self.src.len()
            + self.glyphs.len() * size_of::<GlyphRun>()
            + self.rects.len() * size_of::<Rect>()
            + self.paths.len() * size_of::<Path>()
            + self.points.len() * size_of::<[f32; 2]>()
            + self.verbs.len()
            + self.text_pool.len()
    }

    fn capture(&mut self, raw_src: &[u8], flags: u8, scene: &Scene, snap: &SceneSnap, w: f32) {
        self.src.clear();
        self.src.extend_from_slice(raw_src);
        self.glyphs.clear();
        self.glyphs.extend_from_slice(&scene.glyphs[snap.glyphs..]);
        self.rects.clear();
        self.rects.extend_from_slice(&scene.rects[snap.rects..]);
        self.paths.clear();
        self.paths.extend_from_slice(&scene.paths[snap.paths..]);
        self.points.clear();
        self.points.extend_from_slice(&scene.points[snap.points..]);
        self.verbs.clear();
        self.verbs.extend_from_slice(&scene.verbs[snap.verbs..]);
        self.text_pool.clear();
        self.text_pool
            .extend_from_slice(&scene.text_pool[snap.text_pool..]);
        self.w = w;
        self.h = scene.height - snap.height;
        self.flags = flags;
        let text_base = u32::try_from(snap.text_pool).unwrap_or(0);
        let pt_base = u32::try_from(snap.points).unwrap_or(0);
        let verb_base = u32::try_from(snap.verbs).unwrap_or(0);
        for g in &mut self.glyphs {
            g.y -= snap.height;
            if g.flags & GlyphRun::KATEX == 0 {
                g.text_off = g.text_off.saturating_sub(text_base);
            }
        }
        for r in &mut self.rects {
            r.y -= snap.height;
        }
        for p in &mut self.paths {
            p.pt_start = p.pt_start.saturating_sub(pt_base);
            p.verb_start = p.verb_start.saturating_sub(verb_base);
        }
        for pt in &mut self.points {
            pt[1] -= snap.height;
        }
    }

    #[inline]
    fn replay_into(&self, scene: &mut Scene) {
        if scene.height == 0.0
            && scene.text_pool.is_empty()
            && scene.points.is_empty()
            && scene.verbs.is_empty()
        {
            scene.glyphs.extend_from_slice(&self.glyphs);
            scene.rects.extend_from_slice(&self.rects);
            scene.paths.extend_from_slice(&self.paths);
            scene.points.extend_from_slice(&self.points);
            scene.verbs.extend_from_slice(&self.verbs);
            scene.text_pool.extend_from_slice(&self.text_pool);
            scene.width = scene.width.max(self.w);
            scene.height = self.h;
            return;
        }
        let Ok(base_text) = u32::try_from(scene.text_pool.len()) else {
            return;
        };
        let Ok(base_pt) = u32::try_from(scene.points.len()) else {
            return;
        };
        let Ok(base_verb) = u32::try_from(scene.verbs.len()) else {
            return;
        };
        let y_off = scene.height;
        let g_start = scene.glyphs.len();
        let r_start = scene.rects.len();
        let path_start = scene.paths.len();
        let pts_from = scene.points.len();
        scene.glyphs.extend_from_slice(&self.glyphs);
        scene.rects.extend_from_slice(&self.rects);
        scene.paths.extend_from_slice(&self.paths);
        scene.points.extend_from_slice(&self.points);
        scene.verbs.extend_from_slice(&self.verbs);
        scene.text_pool.extend_from_slice(&self.text_pool);
        for g in &mut scene.glyphs[g_start..] {
            g.y += y_off;
            if g.flags & GlyphRun::KATEX == 0 {
                g.text_off += base_text;
            }
        }
        for r in &mut scene.rects[r_start..] {
            r.y += y_off;
        }
        for p in &mut scene.paths[path_start..] {
            p.pt_start += base_pt;
            p.verb_start += base_verb;
        }
        for pt in &mut scene.points[pts_from..] {
            pt[1] += y_off;
        }
        scene.width = scene.width.max(self.w);
        scene.height += self.h;
    }
}

struct SceneCache {
    tags: [[u64; CACHE_WAYS]; CACHE_SETS],
    plru: [u8; CACHE_SETS],
    ways: Box<[[CachedScene; CACHE_WAYS]; CACHE_SETS]>,
    bytes: usize,
}

impl SceneCache {
    fn new() -> Self {
        Self {
            tags: [[0; CACHE_WAYS]; CACHE_SETS],
            plru: [0; CACHE_SETS],
            ways: Box::new(core::array::from_fn(|_| {
                core::array::from_fn(|_| CachedScene::default())
            })),
            bytes: 0,
        }
    }

    #[inline]
    fn lookup_and_replay(
        &mut self,
        tag: u64,
        raw_src: &[u8],
        flags: u8,
        scene: &mut Scene,
    ) -> bool {
        let set = ((tag >> 4) as usize) & (CACHE_SETS - 1);
        for way in 0..CACHE_WAYS {
            if self.tags[set][way] == tag {
                let slot = &self.ways[set][way];
                if slot.flags == flags && slot.src.as_slice() == raw_src {
                    self.plru[set] = plru_touch(self.plru[set], way);
                    slot.replay_into(scene);
                    return true;
                }
            }
        }
        false
    }

    fn insert(
        &mut self,
        tag: u64,
        raw_src: &[u8],
        flags: u8,
        scene: &Scene,
        snap: &SceneSnap,
        w: f32,
    ) {
        if raw_src.len() > MAX_CACHED_SRC {
            return;
        }
        let set = ((tag >> 4) as usize) & (CACHE_SETS - 1);
        let way = (0..CACHE_WAYS)
            .find(|&w| self.tags[set][w] == 0)
            .unwrap_or_else(|| plru_victim(self.plru[set]));
        let slot = &mut self.ways[set][way];
        self.bytes = self.bytes.saturating_sub(slot.byte_len());
        slot.capture(raw_src, flags, scene, snap, w);
        let added = slot.byte_len();
        if self.bytes.saturating_add(added) > CACHE_MAX_BYTES {
            slot.src.clear();
            slot.glyphs.clear();
            slot.rects.clear();
            slot.paths.clear();
            slot.points.clear();
            slot.verbs.clear();
            slot.text_pool.clear();
            self.tags[set][way] = 0;
            return;
        }
        self.bytes += added;
        self.tags[set][way] = tag;
        self.plru[set] = plru_touch(self.plru[set], way);
    }
}

thread_local! {
    static TEX_CACHE: RefCell<Option<SceneCache>> = const { RefCell::new(None) };
}

struct SceneSnap {
    glyphs: usize,
    rects: usize,
    paths: usize,
    points: usize,
    verbs: usize,
    text_pool: usize,
    width: f32,
    height: f32,
}

impl SceneSnap {
    #[inline]
    const fn take(scene: &Scene) -> Self {
        Self {
            glyphs: scene.glyphs.len(),
            rects: scene.rects.len(),
            paths: scene.paths.len(),
            points: scene.points.len(),
            verbs: scene.verbs.len(),
            text_pool: scene.text_pool.len(),
            width: scene.width,
            height: scene.height,
        }
    }

    #[inline]
    fn rollback(&self, scene: &mut Scene) {
        scene.glyphs.truncate(self.glyphs);
        scene.rects.truncate(self.rects);
        scene.paths.truncate(self.paths);
        scene.points.truncate(self.points);
        scene.verbs.truncate(self.verbs);
        scene.text_pool.truncate(self.text_pool);
        scene.width = self.width;
        scene.height = self.height;
    }
}

fn compile_scene_bytes(raw: &[u8], display: bool, scene: &mut Scene) -> Result<f32, Error> {
    let expr = core::str::from_utf8(strip_delims(raw)).map_err(|_| Error::LatexCompile)?;
    emit_display_list(expr, display, scene)
}

fn stage_or_fallback(
    raw_src: &[u8],
    display: bool,
    is_chem: bool,
    _palette: &Palette,
    scene: &mut Scene,
) {
    let flags = u8::from(display) | (u8::from(is_chem) << 1);
    let tag = hash_key(raw_src, flags);
    let hit = TEX_CACHE.with_borrow_mut(|slot| {
        slot.get_or_insert_with(SceneCache::new)
            .lookup_and_replay(tag, raw_src, flags, scene)
    });
    if hit {
        return;
    }

    let snap = SceneSnap::take(scene);
    let compiled = if is_chem && memchr::memmem::find(raw_src, b"\\ce{").is_none() {
        let mut wrapped = b"\\ce{".to_vec();
        wrapped.extend_from_slice(trim_ascii(raw_src));
        wrapped.push(b'}');
        compile_scene_bytes(&wrapped, display, scene)
    } else {
        compile_scene_bytes(raw_src, display, scene)
    };
    if let Ok(w) = compiled {
        TEX_CACHE.with_borrow_mut(|slot| {
            slot.get_or_insert_with(SceneCache::new)
                .insert(tag, raw_src, flags, scene, &snap, w);
        });
        return;
    }

    snap.rollback(scene);
    if !is_chem {
        let mut healed = Vec::with_capacity(raw_src.len().saturating_add(64));
        let repaired = heal::heal(raw_src, &mut healed);
        if repaired != raw_src && compile_scene_bytes(repaired, display, scene).is_ok() {
            return;
        }
        snap.rollback(scene);
    }

    let fallback = core::str::from_utf8(trim_ascii(raw_src)).unwrap_or("");
    let cursor_y = scene.height + 16.0;
    scene.push_text(8.0, cursor_y, fallback, ColorToken::FG_MUTED, 14);
    scene.width = scene.width.max(font::measure_str(fallback, 14.0) + 16.0);
    scene.height = cursor_y + 8.0;
}

/// Compile `LaTeX` math block into `Scene` (honest degradation to literal text on syntax error).
///
/// # Errors
/// Never fails hard; returns `Ok(())`.
pub fn parse_into_scene(src: &[u8], scene: &mut Scene) -> Result<(), Error> {
    stage_or_fallback(src, true, false, &theme::DARK, scene);
    Ok(())
}

/// Compile inline `LaTeX` math (`$...$`) into `Scene`.
///
/// # Errors
/// Never fails hard; returns `Ok(())`.
pub fn parse_inline_into_scene(src: &[u8], scene: &mut Scene) -> Result<(), Error> {
    stage_or_fallback(src, false, false, &theme::DARK, scene);
    Ok(())
}

/// Compile bare `mhchem` block into `Scene` via `ratex-*`.
///
/// # Errors
/// Never fails hard; returns `Ok(())`.
pub fn parse_chem_into_scene(src: &[u8], scene: &mut Scene) -> Result<(), Error> {
    stage_or_fallback(src, true, true, &theme::DARK, scene);
    Ok(())
}

/// Compile using the receiving surface palette.
///
/// # Errors
/// Invalid expressions produce literal fallback text.
pub fn parse_with_palette(
    src: &[u8],
    display: bool,
    chem: bool,
    palette: &Palette,
    scene: &mut Scene,
) -> Result<(), Error> {
    stage_or_fallback(src, display, chem, palette, scene);
    Ok(())
}

/// Normalize non-executing document wrappers and section headings for prose composition.
///
/// # Errors
/// Rejects invalid UTF-8.
pub fn document_to_markdown(src: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    let text = core::str::from_utf8(src).map_err(|_| Error::LatexCompile)?;
    for line in text.lines() {
        let clean = line.trim();
        if [
            "\\documentclass",
            "\\usepackage",
            "\\begin{document}",
            "\\end{document}",
        ]
        .iter()
        .any(|prefix| clean.starts_with(prefix))
        {
            continue;
        }
        let heading = [
            ("\\section{", b"# ".as_slice()),
            ("\\subsection{", b"## ".as_slice()),
            ("\\subsubsection{", b"### ".as_slice()),
        ]
        .into_iter()
        .find_map(|(tag, marker)| {
            clean
                .strip_prefix(tag)
                .and_then(|s| s.strip_suffix('}'))
                .map(|body| (marker, body))
        });
        if let Some((marker, body)) = heading {
            out.extend_from_slice(marker);
            out.extend_from_slice(body.as_bytes());
        } else {
            let bytes = line.as_bytes();
            let mut start = 0;
            for pos in memchr::memchr_iter(b'\\', bytes) {
                let marker: &[u8] = match bytes.get(pos + 1) {
                    Some(b'[' | b']') => b"$$",
                    Some(b'(' | b')') => b"$",
                    _ => continue,
                };
                out.extend_from_slice(&bytes[start..pos]);
                out.extend_from_slice(marker);
                start = pos + 2;
            }
            out.extend_from_slice(&bytes[start..]);
        }
        out.push(b'\n');
    }
    Ok(())
}
