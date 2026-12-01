//! The menu's letters, icons and two small pictures, made at the size they
//! are shown at: an atlas of coverage (letters and icons) and one of colour
//! (the mark, the header's dusk strip).
//!
//! Letters: the faces the launcher uses: Segoe
//! UI Variable Text, else Segoe UI; Cascadia Mono, else Consolas. They are
//! drawn on the user's PC by the system's own DirectWrite from the fonts the
//! system has: no font file, no glyph picture and no crate is shipped.
//! `dwrite.dll` is loaded by name at the first use, so a run that never
//! shows the menu in the frame never loads it.
//!
//! The atlas is made once for each scale (quarters of the 1080p size) on a
//! thread of its own ([`get`]): the presenting thread never draws a letter.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{BOOL, GUID, HRESULT, Interface, PCWSTR, s, w};

use super::shapes::{self, Icon};

/// A text's size, weight and family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Face {
    /// The one name in the header.
    Title,
    /// The pane's title, and the rail's chosen item while the rail has the keys.
    PaneTitle,
    /// Labels, values, the rail.
    Label,
    /// The part of a label that the search found.
    Found,
    DetailTitle,
    /// The search field, the banner, the passive plate's rows.
    Field,
    /// The page's name beside the one name.
    Crumb,
    /// The detail's second line, hints, the message.
    Small,
    Mono,
    MonoHud,
    /// The legend, counts, a result's category, the build.
    Tiny,
    /// Badges and section headings.
    Caps,
    Key,
    PadKey,
}

impl Face {
    pub(crate) const ALL: [Face; 14] = [
        Face::Title, Face::PaneTitle, Face::Label, Face::Found, Face::DetailTitle, Face::Field, Face::Crumb, Face::Small,
        Face::Mono, Face::MonoHud, Face::Tiny, Face::Caps, Face::Key, Face::PadKey,
    ];

    /// Pixels an em at 1080p, weight, monospace.
    pub(crate) fn spec(self) -> (u32, i32, bool) {
        match self {
            Face::Title => (22, 600, false),
            Face::PaneTitle => (20, 600, false),
            Face::Label => (20, 400, false),
            Face::Found => (20, 700, false),
            Face::DetailTitle => (18, 600, false),
            Face::Field => (18, 400, false),
            Face::Crumb => (17, 400, false),
            Face::Small => (16, 400, false),
            Face::Mono => (16, 400, true),
            Face::MonoHud => (17, 400, true),
            Face::Tiny => (15, 400, false),
            Face::Caps => (15, 600, false),
            Face::Key => (14, 600, false),
            Face::PadKey => (13, 700, false),
        }
    }

    /// Takes any text (names of keys, paths, errors), not only our own words.
    fn wide(self) -> bool {
        matches!(self, Face::Label | Face::Found | Face::DetailTitle | Face::Field | Face::Small | Face::PaneTitle | Face::Key)
    }
}

/// Signs past Latin-1 that the menu's texts use.
const SIGNS: &str = "\u{2026}\u{2013}\u{2014}\u{2212}\u{2018}\u{2019}\u{201c}\u{201d}\u{2039}\u{203a}\u{2190}\u{2191}\u{2192}\u{2193}\u{20ac}";
const ASKED: char = '?';

fn characters(face: Face) -> Vec<char> {
    let mut out: Vec<char> = (' '..='~').collect();
    if face.wide() {
        out.extend('\u{a0}'..='\u{ff}');
        out.extend(SIGNS.chars());
    } else {
        out.extend(['\u{b7}', '\u{d7}', '\u{2026}', '\u{203a}']);
    }
    out
}

/// One letter in the atlas, and where it goes from the pen's whole pixel on
/// the baseline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Glyph {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub left: i32,
    pub top: i32,
}

/// A face at the atlas's scale.
#[derive(Debug, Default)]
pub(crate) struct Letters {
    /// Whole pixels above and below the baseline, as a browser's line has them.
    pub ascent: f32,
    pub descent: f32,
    pub advance: HashMap<char, f32>,
    /// By letter: one for each of [`Baked::sub`] places within a pixel.
    pub glyphs: HashMap<char, Vec<Glyph>>,
}

/// A place in one of the atlases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Spot {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Everything the painter needs for one scale.
#[derive(Debug)]
pub(crate) struct Baked {
    /// The scale in quarters of the 1080p size.
    pub quarters: u32,
    pub sub: u32,
    pub width: u32,
    pub height: u32,
    /// Coverage, a byte a pixel.
    pub pixels: Vec<u8>,
    pub art_width: u32,
    pub art_height: u32,
    /// Straight-alpha RGBA.
    pub art: Vec<u8>,
    pub mark: Spot,
    pub dusk: Spot,
    pub faces: HashMap<Face, Letters>,
    pub icons: HashMap<Icon, Spot>,
    /// The families drawn with.
    pub family: String,
    /// What making it took, in milliseconds.
    pub took_ms: f64,
}

/// The atlases' width, and the most either may be tall.
pub(crate) const WIDTH: u32 = 2048;
pub(crate) const MOST_HEIGHT: u32 = 4096;

impl Baked {
    /// The character drawn for `c` in `face`: itself, or the one that stands for it.
    fn stand_in(letters: &Letters, c: char) -> char {
        let c = if c == '\u{a0}' { ' ' } else { c };
        if letters.advance.contains_key(&c) {
            return c;
        }
        let plain = match c {
            '\u{203a}' | '\u{2192}' => '>',
            '\u{2039}' | '\u{2190}' => '<',
            '\u{2191}' => '^',
            '\u{2193}' => 'v',
            '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            '\u{d7}' => 'x',
            _ => ASKED,
        };
        if letters.advance.contains_key(&plain) { plain } else { ASKED }
    }

    /// How wide `text` is, with `tracking` pixels after each letter.
    pub(crate) fn measure(&self, face: Face, tracking: f32, text: &str) -> f32 {
        let letters = &self.faces[&face];
        text.chars().map(|c| letters.advance.get(&Self::stand_in(letters, c)).copied().unwrap_or(0.0) + tracking).sum()
    }

    /// `text` whole if it fits `room`, else its start and an ellipsis
    /// (nothing if not even that fits).
    pub(crate) fn fit(&self, face: Face, tracking: f32, text: &str, room: f32) -> String {
        if self.measure(face, tracking, text) <= room + 0.01 {
            return text.to_owned();
        }
        let letters = &self.faces[&face];
        let mut left = room - letters.advance.get(&'\u{2026}').copied().unwrap_or(0.0) - tracking;
        if left < 0.0 {
            return String::new();
        }
        let mut out = String::new();
        for c in text.chars() {
            left -= letters.advance.get(&Self::stand_in(letters, c)).copied().unwrap_or(0.0) + tracking;
            if left < 0.0 {
                break;
            }
            out.push(c);
        }
        out.truncate(out.trim_end().len());
        out.push('\u{2026}');
        out
    }

    /// The baseline of a line whose middle is at `middle` (pixels).
    pub(crate) fn baseline(&self, face: Face, middle: f32) -> i32 {
        let l = &self.faces[&face];
        (middle + (l.ascent - l.descent) / 2.0).round() as i32
    }

    /// The letters of `text` from the pen at `x` on `baseline`: where each
    /// goes (pixels) and its place in the atlas.
    pub(crate) fn letters<'a>(&'a self, face: Face, tracking: f32, x: f32, baseline: i32, text: &'a str) -> impl Iterator<Item = (i32, i32, Glyph)> + 'a {
        let letters = &self.faces[&face];
        let mut pen = x;
        text.chars().filter_map(move |c| {
            let c = Self::stand_in(letters, c);
            let at = pen;
            pen += letters.advance.get(&c).copied().unwrap_or(0.0) + tracking;
            let steps = (at * self.sub as f32 + 0.5).floor() as i32;
            let (whole, part) = (steps.div_euclid(self.sub as i32), steps.rem_euclid(self.sub as i32));
            let g = *letters.glyphs.get(&c)?.get(part as usize)?;
            (g.w > 0).then_some((whole + g.left, baseline + g.top, g))
        })
    }
}

/// Places boxes in rows of a picture [`WIDTH`] wide.
#[derive(Default)]
struct Shelf {
    x: u32,
    y: u32,
    row: u32,
}

impl Shelf {
    fn place(&mut self, w: u32, h: u32) -> (u32, u32) {
        if self.x + w + 1 > WIDTH {
            self.x = 0;
            self.y += self.row + 1;
            self.row = 0;
        }
        let at = (self.x, self.y);
        self.x += w + 1;
        self.row = self.row.max(h);
        at
    }

    fn height(&self) -> u32 {
        self.y + self.row
    }
}

type MakeFactory = unsafe extern "system" fn(DWRITE_FACTORY_TYPE, *const GUID, *mut *mut core::ffi::c_void) -> HRESULT;

/// The system's DirectWrite, loaded by name.
fn factory() -> Result<IDWriteFactory2, String> {
    let why = |e: windows::core::Error| e.to_string();
    // SAFETY: a system library from the system's folder, its documented entry
    // point with its documented signature, and an interface pointer we own.
    unsafe {
        let lib = LoadLibraryExW(w!("dwrite.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(why)?;
        let make = GetProcAddress(lib, s!("DWriteCreateFactory")).ok_or("no DWriteCreateFactory")?;
        let make: MakeFactory = std::mem::transmute(make);
        let mut raw = std::ptr::null_mut();
        make(DWRITE_FACTORY_TYPE_SHARED, &IDWriteFactory::IID, &mut raw).ok().map_err(why)?;
        IDWriteFactory::from_raw(raw).cast::<IDWriteFactory2>().map_err(why)
    }
}

/// The first of `names` that the system has, at `weight`.
fn face_of(fonts: &IDWriteFontCollection, names: &[&str], weight: i32) -> Result<(IDWriteFontFace, String), String> {
    for name in names {
        let text: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let (mut at, mut has) = (0u32, BOOL(0));
        // SAFETY: a terminated name and out values of ours; plain creation calls.
        let face = unsafe {
            fonts
                .FindFamilyName(PCWSTR(text.as_ptr()), &mut at, &mut has)
                .and_then(|()| if has.as_bool() { fonts.GetFontFamily(at).map(Some) } else { Ok(None) })
                .and_then(|family| {
                    family
                        .map(|f| {
                            f.GetFirstMatchingFont(DWRITE_FONT_WEIGHT(weight), DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL)
                                .and_then(|f| f.CreateFontFace())
                        })
                        .transpose()
                })
        };
        if let Ok(Some(face)) = face {
            return Ok((face, (*name).to_owned()));
        }
    }
    Err(format!("none of the faces {} is there", names.join(", ")))
}

const UI: [&str; 4] = ["Segoe UI Variable Text", "Segoe UI", "Tahoma", "Arial"];
const MONO: [&str; 4] = ["Cascadia Mono", "Consolas", "Lucida Console", "Courier New"];

/// One letter's coverage and where its box lies from the pen at (`part`, 0).
fn draw(dw: &IDWriteFactory2, face: &IDWriteFontFace, em: f32, glyph: u16, part: f32) -> Result<(i32, i32, u32, u32, Vec<u8>), String> {
    let why = |e: windows::core::Error| e.to_string();
    let mut run = DWRITE_GLYPH_RUN {
        fontFace: std::mem::ManuallyDrop::new(Some(face.clone())),
        fontEmSize: em,
        glyphCount: 1,
        glyphIndices: &glyph,
        ..Default::default()
    };
    // SAFETY: the run's glyph and face live through the calls; the face is let go of below.
    let drawn = unsafe {
        let result = dw
            .CreateGlyphRunAnalysis(
                &run, None, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_MEASURING_MODE_NATURAL, DWRITE_GRID_FIT_MODE_DEFAULT,
                DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE, part, 0.0,
            )
            .and_then(|a| {
                let b = a.GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1)?;
                let (w, h) = ((b.right - b.left).max(0) as u32, (b.bottom - b.top).max(0) as u32);
                let mut px = vec![0u8; (w * h) as usize];
                if !px.is_empty() {
                    a.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &b, &mut px)?;
                }
                Ok((b.left, b.top, w, h, px))
            });
        std::mem::ManuallyDrop::drop(&mut run.fontFace);
        result
    };
    drawn.map_err(why)
}

/// The width of the header's strip at 1080p (the panel inside its edge).
pub(crate) const DUSK: (f32, f32) = (756.0, 52.0);
pub(crate) const MARK: f32 = 32.0;

/// Makes the atlases for a scale.
pub(crate) fn build(quarters: u32) -> Result<Baked, String> {
    let began = std::time::Instant::now();
    let quarters = quarters.max(1);
    let scale = quarters as f32 / 4.0;
    let sub = if quarters < 6 { 4 } else { 2 };
    let dw = factory()?;
    let mut fonts: Option<IDWriteFontCollection> = None;
    // SAFETY: an out value of ours.
    unsafe { dw.GetSystemFontCollection(&mut fonts, false) }.map_err(|e| e.to_string())?;
    let fonts = fonts.ok_or("no fonts")?;

    let mut faces = HashMap::new();
    let mut families: Vec<String> = Vec::new();
    // What is to be placed: the letter's place in `faces`, its box, its pixels.
    let mut letters: Vec<(Face, char, usize, i32, i32, u32, u32, Vec<u8>)> = Vec::new();
    for face in Face::ALL {
        let (size, weight, mono) = face.spec();
        let (font, name) = face_of(&fonts, if mono { &MONO } else { &UI }, weight)?;
        if !families.contains(&name) {
            families.push(name);
        }
        let em = size as f32 * scale;
        let wanted = characters(face);
        let codes: Vec<u32> = wanted.iter().map(|&c| c as u32).collect();
        let mut ids = vec![0u16; codes.len()];
        let mut metrics = DWRITE_FONT_METRICS::default();
        let mut each = vec![DWRITE_GLYPH_METRICS::default(); codes.len()];
        // SAFETY: arrays of the counts given.
        unsafe {
            font.GetMetrics(&mut metrics);
            font.GetGlyphIndices(codes.as_ptr(), codes.len() as u32, ids.as_mut_ptr()).map_err(|e| e.to_string())?;
            font.GetDesignGlyphMetrics(ids.as_ptr(), ids.len() as u32, each.as_mut_ptr(), false).map_err(|e| e.to_string())?;
        }
        let unit = em / f32::from(metrics.designUnitsPerEm.max(1));
        let mut made = Letters {
            ascent: (f32::from(metrics.ascent) * unit).round(),
            descent: (f32::from(metrics.descent) * unit).round(),
            ..Letters::default()
        };
        for ((&c, &id), m) in wanted.iter().zip(&ids).zip(&each) {
            // (Glyph 0: the face has no such character.)
            if id == 0 {
                continue;
            }
            made.advance.insert(c, m.advanceWidth as f32 * unit);
            made.glyphs.insert(c, vec![Glyph::default(); sub as usize]);
            for part in 0..sub as usize {
                let (left, top, w, h, px) = draw(&dw, &font, em, id, part as f32 / sub as f32)?;
                if w > 0 && h > 0 {
                    letters.push((face, c, part, left, top, w, h, px));
                }
            }
        }
        faces.insert(face, made);
    }
    // Tall ones first: rows of near equal height waste little.
    letters.sort_by_key(|l| (std::cmp::Reverse(l.6), l.5, l.1, l.2));

    let mut shelf = Shelf::default();
    // The solid square first (rectangles are drawn from its middle).
    shelf.place(SOLID, SOLID);
    let icons: Vec<(Icon, u32)> = Icon::ALL.iter().map(|&i| (i, ((i.side() as f32 * scale).round() as u32).max(1))).collect();
    let mut icon_spots = HashMap::new();
    for &(icon, side) in &icons {
        let (x, y) = shelf.place(side, side);
        icon_spots.insert(icon, Spot { x, y, w: side, h: side });
    }
    let places: Vec<(u32, u32)> = letters.iter().map(|l| shelf.place(l.5, l.6)).collect();
    let height = shelf.height().next_multiple_of(4);
    if height > MOST_HEIGHT {
        return Err(format!("the atlas would be {height} rows tall"));
    }
    let mut pixels = vec![0u8; (WIDTH * height) as usize];
    let mut put = |x: u32, y: u32, w: u32, px: &[u8]| {
        for (row, line) in px.chunks_exact(w as usize).enumerate() {
            let at = ((y + row as u32) * WIDTH + x) as usize;
            pixels[at..at + w as usize].copy_from_slice(line);
        }
    };
    put(0, 0, SOLID, &[0xFF; (SOLID * SOLID) as usize]);
    for (icon, side) in icons {
        let at = icon_spots[&icon];
        put(at.x, at.y, side, &icon.mask(side));
    }
    for ((face, c, part, left, top, w, h, px), &(x, y)) in letters.iter().zip(&places) {
        put(x, y, *w, px);
        if let Some(g) = faces.get_mut(face).and_then(|f: &mut Letters| f.glyphs.get_mut(c)).and_then(|g| g.get_mut(*part)) {
            *g = Glyph { x, y, w: *w, h: *h, left: *left, top: *top };
        }
    }

    // The two pictures, one over the other.
    let side = ((MARK * scale).round() as u32).max(1);
    let (dusk_w, dusk_h) = (((DUSK.0 * scale).round() as u32).max(1), ((DUSK.1 * scale).round() as u32).max(1));
    let (art_width, art_height) = (dusk_w.max(side), dusk_h + side);
    let mut art = vec![0u8; (art_width * art_height * 4) as usize];
    let mut lay = |y0: u32, w: u32, px: &[u8]| {
        for (row, line) in px.chunks_exact(w as usize * 4).enumerate() {
            let at = ((y0 + row as u32) * art_width * 4) as usize;
            art[at..at + line.len()].copy_from_slice(line);
        }
    };
    lay(0, dusk_w, &shapes::dusk(dusk_w, dusk_h));
    lay(dusk_h, side, &shapes::mark(side));

    Ok(Baked {
        quarters,
        sub,
        width: WIDTH,
        height,
        pixels,
        art_width,
        art_height,
        art,
        mark: Spot { x: 0, y: dusk_h, w: side, h: side },
        dusk: Spot { x: 0, y: 0, w: dusk_w, h: dusk_h },
        faces,
        icons: icon_spots,
        family: families.join(", "),
        took_ms: began.elapsed().as_secs_f64() * 1e3,
    })
}

/// The side of the solid square.
pub(crate) const SOLID: u32 = 4;

/// Why an atlas was not made when its thread panicked (a retry on resize
/// is allowed for this one only).
pub(crate) const PANICKED: &str = "the atlas thread panicked";

/// `build`, with a panic turned into an answer: a thread that dies without
/// storing leaves the scale pending for good and the menu never shows.
fn build_caught(quarters: u32) -> Result<Arc<Baked>, String> {
    caught(quarters, || build(quarters))
}

fn caught(quarters: u32, make: impl FnOnce() -> Result<Baked, String> + std::panic::UnwindSafe) -> Result<Arc<Baked>, String> {
    match std::panic::catch_unwind(make) {
        Ok(result) => result.map(Arc::new),
        Err(_) => {
            tracing::warn!(quarters, "mod menu in the frame: the atlas thread panicked; it is tried again at the next size");
            Err(PANICKED.to_owned())
        }
    }
}

/// Forgets a scale whose atlas thread panicked, so that asking again starts
/// a new one. Any other answer stays.
pub(crate) fn forget_panicked(quarters: u32) {
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    made.retain(|(q, state)| !(*q == quarters && matches!(state, Some(Err(e)) if e == PANICKED)));
}

/// What has been made or is being made, by scale.
static MADE: Mutex<Vec<(u32, Option<Result<Arc<Baked>, String>>)>> = Mutex::new(Vec::new());

/// The atlases for a scale: `None` while they are being made (the first
/// asking starts a thread), then they, or why there are none.
pub(crate) fn get(quarters: u32) -> Option<Result<Arc<Baked>, String>> {
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, state)) = made.iter().find(|(q, _)| *q == quarters) {
        return state.clone();
    }
    let store = move |result: Result<Arc<Baked>, String>| {
        let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = made.iter_mut().find(|(q, _)| *q == quarters) {
            slot.1 = Some(result);
        }
    };
    made.push((quarters, None));
    let spawned = std::thread::Builder::new().name("victory-menu-atlas".into()).spawn(move || store(build_caught(quarters)));
    if let Err(e) = spawned {
        let result = Some(Err(e.to_string()));
        made.retain(|(q, _)| *q != quarters);
        made.push((quarters, result.clone()));
        return result;
    }
    None
}

/// (test) Whether the presenter asked for any.
#[cfg(test)]
pub(super) fn any_asked_for() -> bool {
    !MADE.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

#[cfg(test)]
pub(super) fn baked(quarters: u32) -> Arc<Baked> {
    use std::sync::OnceLock;
    static ALL: OnceLock<Mutex<HashMap<u32, Arc<Baked>>>> = OnceLock::new();
    let mut all = ALL.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    all.entry(quarters).or_insert_with(|| Arc::new(build(quarters).expect("the atlas"))).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_in_the_atlas_thread_is_an_answer_and_a_retry_is_allowed() {
        let r = caught(99, || panic!("boom"));
        assert_eq!(r.err().as_deref(), Some(PANICKED));
        // The retry: a panicked scale is forgotten, any other answer stays.
        MADE.lock().unwrap().push((97, Some(Err(PANICKED.to_owned()))));
        MADE.lock().unwrap().push((98, Some(Err("no font".to_owned()))));
        forget_panicked(97);
        forget_panicked(98);
        let made = MADE.lock().unwrap();
        assert!(!made.iter().any(|(q, _)| *q == 97), "forgotten, so asked again");
        assert!(made.iter().any(|(q, _)| *q == 98), "control: a plain failure stays");
        drop(made);
        // (The presenter's own tests ask whether anything was asked for.)
        MADE.lock().unwrap().retain(|(q, _)| *q < 90);
    }

    #[test]
    fn the_atlas_fits_at_every_scale_and_no_two_letters_share_a_pixel() {
        for q in [2u32, 4, 5, 8] {
            let b = baked(q);
            assert!(b.height <= MOST_HEIGHT && b.pixels.len() == (b.width * b.height) as usize);
            assert!(b.art_width <= MOST_HEIGHT && b.art.len() == (b.art_width * b.art_height * 4) as usize);
            let mut used = vec![false; b.pixels.len()];
            let mut take = |x: u32, y: u32, w: u32, h: u32, what: &str| {
                assert!(x + w <= b.width && y + h <= b.height, "{what} past the atlas at {q}");
                for row in y..y + h {
                    for col in x..x + w {
                        let at = (row * b.width + col) as usize;
                        assert!(!std::mem::replace(&mut used[at], true), "{what} shares a pixel at {q}");
                    }
                }
            };
            take(0, 0, SOLID, SOLID, "solid");
            for (i, s) in &b.icons {
                take(s.x, s.y, s.w, s.h, &format!("{i:?}"));
            }
            for (f, l) in &b.faces {
                for (c, gs) in &l.glyphs {
                    for g in gs.iter().filter(|g| g.w > 0) {
                        take(g.x, g.y, g.w, g.h, &format!("{f:?} {c:?}"));
                    }
                }
            }
            eprintln!("scale {:.2}: coverage {}x{}, colour {}x{}, {} faces, {} in {:.0} ms", q as f32 / 4.0, b.width, b.height, b.art_width, b.art_height, b.faces.len(), b.family, b.took_ms);
        }
    }

    #[test]
    fn the_faces_are_the_mocks_and_differ_in_size_weight_and_width() {
        let b = baked(4);
        let width = |f: Face, t: &str| b.measure(f, 0.0, t);
        // Proportional, and the monospace is not.
        assert!(width(Face::Label, "iiii") < 0.6 * width(Face::Label, "mmmm"));
        assert_eq!(width(Face::Mono, "iiii"), width(Face::Mono, "mmmm"));
        // Semibold is wider than regular at one size; the title is the largest.
        assert!(width(Face::PaneTitle, "Graphics") > width(Face::Label, "Graphics"));
        assert!(width(Face::Title, "Graphics") > width(Face::PaneTitle, "Graphics"));
        assert!(width(Face::Crumb, "Graphics") < width(Face::Title, "Graphics"));
    }

    #[test]
    fn a_text_is_cut_to_its_room_and_never_past_it() {
        let b = baked(4);
        let long = "Table fills: one descriptor-copy call per table";
        for room in [0.0, 5.0, 40.0, 137.0, 276.0, 4000.0] {
            let t = b.fit(Face::Label, 0.0, long, room);
            assert!(b.measure(Face::Label, 0.0, &t) <= room + 0.01, "{t:?} in {room}");
        }
        assert_eq!(b.fit(Face::Label, 0.0, long, 4000.0), long);
        assert!(b.fit(Face::Label, 0.0, long, 137.0).ends_with('\u{2026}'));
        // The control: the whole text does not fit where it was cut.
        assert!(b.measure(Face::Label, 0.0, long) > 137.0);
        // Characters no face has become a question mark and still take room.
        assert!(b.measure(Face::Label, 0.0, "\u{4e2d}") > 0.0);
        assert_eq!(b.letters(Face::Label, 0.0, 10.0, 20, "a \u{4e2d}").count(), 2);
    }
}
