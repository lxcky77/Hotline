//! The menu's look: from a [`View`] and the back buffer's size to a list of
//! rectangles, texts, icons and pictures ([`Item`]) in whole pixels, and from
//! it to quads ([`Quad`]).
//!
//! The numbers are the approved mock-up's (`docs/menu-look/mock.html`, pixels
//! at 1080p), with the changes the user asked for: 760 wide, one name, the
//! build number in the hints, the frame rate the player sees.

use super::font::{Baked, DUSK, Face, MARK, SOLID, Spot};
use super::paint;
use super::shapes::Icon;
use super::{Cap, Focus, Hint, Hud, Panel, Picture, Quad, Reading, Row, RowKind, Value, View};

/// A colour as the shader takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    const fn hex(c: u32) -> Rgba {
        Rgba((c >> 16) as u8, (c >> 8) as u8, c as u8, 0xFF)
    }

    const fn at(self, a: f32) -> Rgba {
        Rgba(self.0, self.1, self.2, (a * 255.0 + 0.5) as u8)
    }

    fn float(self) -> [f32; 4] {
        [self.0, self.1, self.2, self.3].map(|c| f32::from(c) / 255.0)
    }
}

/// How much of the scene the panel hides: one named number, the lowest that
/// keeps the secondary text readable over a white scene (the spec's contrast
/// table).
pub(crate) const PANEL_ALPHA: f32 = 0.90;
/// The rail and the strips, laid over the panel.
pub(crate) const RAIL_ALPHA: f32 = 0.94;

// Hotline Neon palette matching docs/art/hotline-banner.svg.
pub(crate) const BACKGROUND: Rgba = Rgba::hex(0x090714).at(PANEL_ALPHA);
pub(crate) const RAIL: Rgba = Rgba::hex(0x140D29).at(RAIL_ALPHA);
pub(crate) const HEADING: Rgba = Rgba::hex(0x140D29).at(0.65);
pub(crate) const CARD: Rgba = Rgba::hex(0x1B1236);
pub(crate) const LINE: Rgba = Rgba::hex(0x2D1F4E);
pub(crate) const FIELD_LINE: Rgba = Rgba::hex(0x473373);
pub(crate) const FIELD: Rgba = Rgba::hex(0x0D0A1C);
pub(crate) const EDGE: Rgba = Rgba::hex(0x6E3B78);
pub(crate) const TEXT: Rgba = Rgba::hex(0xFFF5F8);
pub(crate) const MUTED: Rgba = Rgba::hex(0xC9C1E8);
pub(crate) const DIM: Rgba = Rgba::hex(0x8D82B0);
pub(crate) const ACCENT: Rgba = Rgba::hex(0xFF2A85);
pub(crate) const ACCENT_HOT: Rgba = Rgba::hex(0x1EE6FF);
pub(crate) const INK: Rgba = Rgba::hex(0x090714);
pub(crate) const OK: Rgba = Rgba::hex(0x1EE6FF);
pub(crate) const AMBER: Rgba = Rgba::hex(0xFF8C42);
pub(crate) const BUTTON: Rgba = Rgba::hex(0x231742);
pub(crate) const CRUMB: Rgba = Rgba::hex(0x140D29).at(0.85);

// Sizes, in pixels at 1080p.
/// The panel with its edge, and the plate's width with its edge.
pub(crate) const WIDTH: f32 = 760.0;
pub(crate) const HEIGHT: f32 = 676.0;
pub(crate) const PLATE: f32 = 360.0;
/// From the screen's corner (less where the screen is too small).
const MARGIN: f32 = 48.0;
const BORDER: f32 = 2.0;
const INNER: f32 = WIDTH - 2.0 * BORDER;
const HEAD: f32 = 52.0;
const STRIP: f32 = 32.0;
const BODY: f32 = 440.0;
const DETAIL: f32 = 76.0;
const HINTS: f32 = 72.0;
const RAIL_W: f32 = 232.0;
const PANE: f32 = INNER - RAIL_W;
pub(crate) const ROW: f32 = 40.0;
pub(crate) const ROWS: usize = 10;
/// The value's cell at a row's right, the row's paddings, the gap between.
const VALUE_W: f32 = 196.0;
const PAD_L: f32 = 18.0;
const PAD_R: f32 = 22.0;
const GAP: f32 = 12.0;
const PAD: f32 = 14.0;
/// The plate: its first line, its heading, a line of numbers, a pinned row.
const PLATE_TOP: f32 = 34.0;
const PLATE_HEAD: f32 = 24.0;
const PLATE_LINE: f32 = 22.0;
/// Above and below the numbers.
const PLATE_AIR: f32 = 3.0;
/// Where the numbers begin: after a name of at most eleven characters.
const PLATE_COLUMN: usize = 11;

const CAPS_TRACK: f32 = 1.3;
const BADGE_TRACK: f32 = 0.8;
const TITLE_TRACK: f32 = 0.2;

/// What is drawn, in pixels.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Item {
    /// Left, top, right, bottom.
    Rect { r: [i32; 4], color: Rgba },
    /// From the pen at `x` on the baseline; `room`: the pixels it may use.
    Text { face: Face, track: f32, x: f32, baseline: i32, color: Rgba, text: String, room: [i32; 2] },
    Icon { icon: Icon, x: i32, y: i32, color: Rgba },
    /// The mark, or the header's strip.
    Art { spot: Spot, x: i32, y: i32 },
}

/// The picture for one back buffer size.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Layout {
    /// The scale in quarters.
    pub quarters: u32,
    /// The panel with its edge: left, top, right, bottom.
    pub panel: [i32; 4],
    pub items: Vec<Item>,
}

/// The scale for a screen (in quarters): its height over 1080's, rounded to
/// a quarter, at least 1; less only where the panel would not fit.
pub(crate) fn quarters((width, height): (u32, u32)) -> u32 {
    let wanted = ((height as f32 / 1080.0) * 4.0).round().max(4.0) as u32;
    (1..=wanted)
        .rev()
        .find(|&q| {
            let s = q as f32 / 4.0;
            WIDTH * s <= width as f32 * 0.9 && HEIGHT * s + 16.0 <= height as f32
        })
        .unwrap_or(1)
}

/// Draws in pixels at 1080p from the panel's inside corner.
struct Pen<'a> {
    b: &'a Baked,
    s: f32,
    /// The corner on the screen, in pixels.
    ox: f32,
    oy: f32,
    items: Vec<Item>,
}

impl Pen<'_> {
    fn x(&self, v: f32) -> i32 {
        (self.ox + v * self.s).round() as i32
    }

    fn y(&self, v: f32) -> i32 {
        (self.oy + v * self.s).round() as i32
    }

    /// A line's thickness in pixels: never less than one.
    fn thick(&self, v: f32) -> i32 {
        ((v * self.s).round() as i32).max(1)
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Rgba) {
        let r = [self.x(x), self.y(y), self.x(x + w), self.y(y + h)];
        self.push(r, color);
    }

    fn push(&mut self, r: [i32; 4], color: Rgba) {
        if r[0] < r[2] && r[1] < r[3] {
            self.items.push(Item::Rect { r, color });
        }
    }

    /// A line across from (`x`, `y`) downward.
    fn across(&mut self, x: f32, y: f32, w: f32, color: Rgba) {
        let (top, t) = (self.y(y), self.thick(1.0));
        let r = [self.x(x), top, self.x(x + w), top + t];
        self.push(r, color);
    }

    /// A frame of thickness `t` inside the box.
    fn frame(&mut self, x: f32, y: f32, w: f32, h: f32, t: f32, color: Rgba) {
        let [l, u, r, d] = [self.x(x), self.y(y), self.x(x + w), self.y(y + h)];
        let t = self.thick(t);
        for part in [[l, u, r, u + t], [l, d - t, r, d], [l, u + t, l + t, d - t], [r - t, u + t, r, d - t]] {
            self.push(part, color);
        }
    }

    /// How wide `text` is, in pixels at 1080p.
    fn width(&self, face: Face, track: f32, text: &str) -> f32 {
        self.b.measure(face, track * self.s, text) / self.s
    }

    fn fit(&self, face: Face, track: f32, text: &str, room: f32) -> String {
        self.b.fit(face, track * self.s, text, room.max(0.0) * self.s)
    }

    /// `text` from `x`, its line's middle at `middle`, within `room` (cut to
    /// it). Returns its width.
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, face: Face, track: f32, x: f32, middle: f32, room: f32, color: Rgba, text: &str) -> f32 {
        let text = self.fit(face, track, text, room);
        let w = self.width(face, track, &text);
        if !text.is_empty() {
            let baseline = self.b.baseline(face, self.oy + middle * self.s);
            let room = [self.x(x), self.x(x + room)];
            self.items.push(Item::Text { face, track: track * self.s, x: self.ox + x * self.s, baseline, color, text, room });
        }
        w
    }

    /// The same, ending at `right`.
    fn text_right(&mut self, face: Face, right: f32, middle: f32, room: f32, color: Rgba, text: &str) -> f32 {
        let text = self.fit(face, 0.0, text, room);
        let w = self.width(face, 0.0, &text);
        if !text.is_empty() {
            let baseline = self.b.baseline(face, self.oy + middle * self.s);
            let room = [self.x(right - room), self.x(right)];
            self.items.push(Item::Text { face, track: 0.0, x: self.ox + (right - w) * self.s, baseline, color, text, room });
        }
        w
    }

    /// An icon whose box's middle is at (`cx`, `cy`).
    fn icon(&mut self, icon: Icon, cx: f32, cy: f32, color: Rgba) {
        let Some(spot) = self.b.icons.get(&icon) else { return };
        let x = (self.ox + cx * self.s - spot.w as f32 / 2.0).round() as i32;
        let y = (self.oy + cy * self.s - spot.h as f32 / 2.0).round() as i32;
        self.items.push(Item::Icon { icon, x, y, color });
    }

    fn warn(&mut self, cx: f32, cy: f32, body: Rgba) {
        self.icon(Icon::Warn, cx, cy, body);
        self.icon(Icon::WarnMark, cx, cy, INK);
    }

    /// `text` in lines of at most `room`, at most `most`, the last one cut.
    fn lines(&self, face: Face, text: &str, room: f32, most: usize) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let words: Vec<&str> = text.split(' ').collect();
        let mut at = 0;
        while at < words.len() && out.len() < most {
            if out.len() + 1 == most {
                out.push(self.fit(face, 0.0, &words[at..].join(" "), room));
                break;
            }
            let mut take = 1;
            while at + take < words.len() && self.width(face, 0.0, &words[at..=at + take].join(" ")) <= room {
                take += 1;
            }
            out.push(self.fit(face, 0.0, &words[at..at + take].join(" "), room));
            at += take;
        }
        out
    }
}

/// The picture of `view` on a `size` back buffer, with the atlas of
/// [`quarters`]`(size)`.
pub(crate) fn layout(view: &View, b: &Baked, size: (u32, u32)) -> Layout {
    match &view.picture {
        Picture::Panel(p) => panel(p, &view.build, b, size),
        Picture::Hud(h) => plate(h, b, size),
    }
}

/// The corner of a box of `w` x `h` (at 1080p): the margin, less on a screen too small for it.
fn corner(b: &Baked, w: f32, h: f32, (width, height): (u32, u32)) -> (f32, f32) {
    let s = b.quarters as f32 / 4.0;
    let at = |length: f32, screen: u32| (MARGIN * s).min(((screen as f32 - length * s) / 2.0).max(0.0)).floor();
    (at(w, width), at(h, height))
}

fn panel(p: &Panel, build: &str, b: &Baked, size: (u32, u32)) -> Layout {
    let s = b.quarters as f32 / 4.0;
    let (x0, y0) = corner(b, WIDTH, HEIGHT, size);
    let outer = [x0 as i32, y0 as i32, (x0 + WIDTH * s).round() as i32, (y0 + HEIGHT * s).round() as i32];
    // The edge's thickness is whole pixels; the inside begins after it.
    let edge = ((BORDER * s).round()).max(1.0);
    let mut pen = Pen { b, s, ox: x0 + edge, oy: y0 + edge, items: Vec::new() };
    let inside = [outer[0] + edge as i32, outer[1] + edge as i32, outer[2] - edge as i32, outer[3] - edge as i32];
    pen.push(inside, BACKGROUND);
    header(&mut pen, p);
    status(&mut pen, p);
    rail(&mut pen, p);
    pane(&mut pen, p);
    detail(&mut pen, p);
    hints(&mut pen, p, build);
    let t = edge as i32;
    let [l, u, r, d] = outer;
    for part in [[l, u, r, u + t], [l, d - t, r, d], [l, u + t, l + t, d - t], [r - t, u + t, r, d - t]] {
        pen.push(part, EDGE);
    }
    Layout { quarters: b.quarters, panel: outer, items: pen.items }
}

fn header(pen: &mut Pen, p: &Panel) {
    let (dusk, mark) = (pen.b.dusk, pen.b.mark);
    let at = (pen.x(0.0), pen.y(0.0));
    debug_assert_eq!(DUSK, (INNER, HEAD));
    pen.items.push(Item::Art { spot: dusk, x: at.0, y: at.1 });
    let at = (pen.x(PAD), pen.y((HEAD - MARK) / 2.0));
    pen.items.push(Item::Art { spot: mark, x: at.0, y: at.1 });
    let middle = HEAD / 2.0;
    let x = PAD + MARK + GAP;
    let w = pen.text(Face::Title, TITLE_TRACK, x, middle, 300.0, TEXT, "HOTLINE");
    // The page's name beside it, smaller.
    let chip = x + w + GAP;
    let inside = pen.width(Face::Crumb, 0.0, &p.crumb).min(INNER - PAD - chip - 20.0);
    if !p.crumb.is_empty() && inside > 0.0 {
        pen.rect(chip, middle - 14.5, inside + 20.0, 29.0, CRUMB);
        pen.frame(chip, middle - 14.5, inside + 20.0, 29.0, 1.0, FIELD_LINE);
        pen.text(Face::Crumb, 0.0, chip + 10.0, middle, inside + 0.5, TEXT, &p.crumb);
    }
}

fn reading_width(pen: &Pen, r: &Reading) -> f32 {
    r.parts.iter().map(|(_, t)| pen.width(Face::Mono, 0.0, t)).sum()
}

/// The least of a message that is worth showing.
const MESSAGE_MIN: f32 = 60.0;

fn status(pen: &mut Pen, p: &Panel) {
    pen.rect(0.0, HEAD, INNER, STRIP, RAIL);
    pen.across(0.0, HEAD, INNER, LINE);
    pen.across(0.0, HEAD + STRIP - 1.0, INNER, LINE);
    let middle = HEAD + STRIP / 2.0;
    let room = INNER - 2.0 * PAD;
    let widths: Vec<f32> = p.readings.iter().map(|r| reading_width(pen, r)).collect();
    let message_w = p.message.as_ref().map_or(0.0, |m| 16.0 + pen.width(Face::Small, 0.0, m) + 0.5);
    // Readings give way from the last one on until the message fits beside
    // the rest; "Ready" gives way to the readings instead.
    let fits = |n: usize, gap: f32, message: f32| {
        let used: f32 = widths[..n].iter().sum::<f32>() + gap * n.saturating_sub(1) as f32;
        used + if message > 0.0 { message + if n > 0 { gap } else { 0.0 } } else { 0.0 } <= room
    };
    let ready = p.message.as_deref() == Some(READY);
    let mut n = widths.len();
    let mut gap = 20.0;
    let message_w = if ready && !fits(n, 14.0, message_w) { 0.0 } else { message_w };
    if !fits(n, gap, message_w) {
        gap = 14.0;
        while n > 1 && !fits(n, gap, message_w) {
            n -= 1;
        }
    }
    let mut x = PAD;
    for (r, w) in p.readings.iter().zip(&widths).take(n) {
        let mut at = x;
        for (bright, t) in &r.parts {
            let left = PAD + room - at;
            at += pen.text(Face::Mono, 0.0, at, middle, left, if *bright { TEXT } else { MUTED }, t);
        }
        x += w + gap;
    }
    let left = PAD + room - x;
    if let Some(m) = p.message.as_ref().filter(|_| message_w > 0.0 && left >= MESSAGE_MIN.min(message_w)) {
        let w = message_w.min(left);
        let right = PAD + room;
        pen.rect(right - w, middle - 4.0, 8.0, 8.0, OK);
        pen.text(Face::Small, 0.0, right - w + 16.0, middle, w - 16.0, TEXT, m);
    }
}

/// Shown while there is no message.
pub(crate) const READY: &str = "Ready";

fn rail(pen: &mut Pen, p: &Panel) {
    let top = HEAD + STRIP;
    pen.rect(0.0, top, RAIL_W, BODY, RAIL);
    for (i, c) in p.cats.iter().enumerate() {
        let y = top + i as f32 * ROW;
        let filled = c.chosen && p.rail;
        if c.chosen {
            pen.rect(0.0, y, RAIL_W - 1.0, ROW, if filled { ACCENT } else { CARD });
            pen.rect(0.0, y, 4.0, ROW, if filled { INK } else { ACCENT });
        }
        if c.line {
            pen.across(0.0, y, RAIL_W - 1.0, LINE);
        }
        let middle = y + ROW / 2.0 - if c.line { 0.0 } else { 0.5 };
        let (face, color) = match (filled, c.chosen) {
            (true, _) => (Face::PaneTitle, INK),
            (_, true) => (Face::Label, TEXT),
            _ => (Face::Label, MUTED),
        };
        pen.text(face, 0.0, PAD_L, middle, RAIL_W - 1.0 - PAD_L - PAD - 40.0, color, c.name);
        if let Some(n) = c.count {
            pen.text_right(Face::Tiny, RAIL_W - 1.0 - PAD, middle, 36.0, if filled { INK } else { MUTED }, &n.to_string());
        }
    }
    // The legend, three lines at the rail's foot.
    let legend = top + BODY - 92.0;
    if p.cats.len() as f32 * ROW <= BODY - 92.0 {
        pen.across(0.0, legend, RAIL_W - 1.0, LINE);
        let room = |x: f32| RAIL_W - 1.0 - 8.0 - x;
        let mut middle = legend + 1.0 + 10.0 + 8.0;
        pen.rect(PAD, middle - 4.0, 8.0, 8.0, ACCENT);
        pen.text(Face::Tiny, 0.0, PAD + 16.0, middle, room(PAD + 16.0), MUTED, "changed since launch");
        middle += 23.0;
        pen.warn(PAD + 8.0, middle, AMBER);
        pen.text(Face::Tiny, 0.0, PAD + 24.0, middle, room(PAD + 24.0), MUTED, "experimental value");
        middle += 8.0 + 7.0 + 11.5;
        let w = badge(pen, PAD, middle, "RESTART", MUTED);
        pen.text(Face::Tiny, 0.0, PAD + w + 8.0, middle, room(PAD + w + 8.0), MUTED, "needs a relaunch");
    }
    let r = [pen.x(RAIL_W) - pen.thick(1.0), pen.y(top), pen.x(RAIL_W), pen.y(top + BODY)];
    pen.push(r, LINE);
}

fn badge_width(pen: &Pen, text: &str) -> f32 {
    pen.width(Face::Caps, BADGE_TRACK, text) + 14.0
}

/// An outlined badge from `x`; its width.
fn badge(pen: &mut Pen, x: f32, middle: f32, text: &str, color: Rgba) -> f32 {
    let w = badge_width(pen, text);
    pen.frame(x, middle - 11.5, w, 23.0, 1.0, color);
    pen.text(Face::Caps, BADGE_TRACK, x + 7.0, middle, w - 7.0, color, text);
    w
}

fn pane(pen: &mut Pen, p: &Panel) {
    let top = HEAD + STRIP;
    let left = RAIL_W;
    let middle = top + (ROW - 1.0) / 2.0;
    pen.across(left, top + ROW - 1.0, PANE, LINE);
    let right = left + PANE - PAD;
    let count_w = pen.text_right(Face::Mono, right, middle, 140.0, MUTED, &p.count);
    match &p.search {
        Some(q) => {
            let x = left + PAD_L;
            let w = right - count_w - 10.0 - x;
            pen.rect(x, middle - 15.0, w, 30.0, FIELD);
            pen.frame(x, middle - 15.0, w, 30.0, 1.0, ACCENT);
            pen.icon(Icon::Search, x + 11.0 + 8.0, middle, TEXT);
            let tx = x + 11.0 + 16.0 + 8.0;
            // The end of a long text is what is being typed.
            let room = w - (tx - x) - 20.0;
            let mut shown = q.text.as_str();
            while pen.width(Face::Field, 0.0, shown) > room {
                let mut c = shown.chars();
                c.next();
                shown = c.as_str();
            }
            let tw = pen.text(Face::Field, 0.0, tx, middle, room + 0.5, TEXT, shown);
            if q.caret {
                pen.rect(tx + tw + 8.0, middle - 10.0, 2.0, 20.0, ACCENT);
            }
        }
        None => {
            pen.text(Face::PaneTitle, 0.0, left + PAD_L, middle, PANE - PAD_L - PAD - count_w - 10.0, TEXT, &p.title);
        }
    }
    let list = top + ROW;
    for (i, r) in p.rows.iter().take(ROWS).enumerate() {
        row(pen, r, left, list + i as f32 * ROW);
    }
    if p.rows.is_empty() && !p.empty.is_empty() {
        for (i, line) in pen.lines(Face::Label, &p.empty, PANE - PAD_L - PAD_R, 2).into_iter().enumerate() {
            pen.text(Face::Label, 0.0, left + PAD_L, list + 23.0 + i as f32 * 28.0, PANE - PAD_L - PAD_R, DIM, &line);
        }
    }
    if let Some((first, count)) = p.scroll.filter(|(_, count)| *count > ROWS) {
        let height = ROW * ROWS as f32;
        let thumb = (height * ROWS as f32 / count as f32).round().max(24.0);
        let down = ((height - thumb) * first as f32 / (count - ROWS) as f32).round();
        pen.rect(left + PANE - 9.0, list + down, 6.0, thumb, if p.rail { FIELD_LINE } else { MUTED });
    }
}

fn row(pen: &mut Pen, r: &Row, x: f32, y: f32) {
    let middle = y + ROW / 2.0;
    match r.kind {
        RowKind::Head => {
            pen.rect(x, y, PANE, ROW, HEADING);
            pen.across(x, y + ROW - 1.0, PANE, LINE);
            let label = r.label.to_uppercase();
            pen.text(Face::Caps, CAPS_TRACK, x + PAD_L, y + ROW / 2.0 - 1.0, PANE - PAD_L - PAD_R, MUTED, &label);
            return;
        }
        RowKind::Note => {
            pen.rect(x, y, PANE, ROW, AMBER.at(0.10));
            pen.rect(x, y, 4.0, ROW, AMBER);
            pen.icon(Icon::Warn20, x + PAD_L + 10.0, middle, AMBER);
            pen.icon(Icon::WarnMark20, x + PAD_L + 10.0, middle, INK);
            let tx = x + PAD_L + 20.0 + GAP;
            let room = PANE - (tx - x) - PAD_R;
            if pen.width(Face::Field, 0.0, &r.label) <= room {
                pen.text(Face::Field, 0.0, tx, middle, room, TEXT, &r.label);
            } else {
                for (i, line) in pen.lines(Face::Small, &r.label, room, 2).into_iter().enumerate() {
                    pen.text(Face::Small, 0.0, tx, middle - 9.5 + 19.0 * i as f32, room, TEXT, &line);
                }
            }
            return;
        }
        RowKind::Plain | RowKind::Nav | RowKind::Preset => {}
    }
    let full = r.focus == Focus::Full;
    match r.focus {
        Focus::Full if r.disabled => pen.rect(x, y, PANE, ROW, ACCENT_HOT.at(0.95)),
        Focus::Full => pen.rect(x, y, PANE, ROW, ACCENT),
        Focus::Outline => pen.frame(x, y, PANE, ROW, 2.0, ACCENT),
        Focus::None => {}
    }
    let color = match (full, r.disabled) {
        (true, _) => INK,
        (_, true) => DIM,
        _ => TEXT,
    };
    let badge_color = if full { INK } else { MUTED };
    if r.changed {
        pen.rect(x + 5.0, y + 16.0, 8.0, 8.0, if full { INK } else { ACCENT });
    }

    // The value's cell: two places for the chevrons, the value between them.
    let cell_right = x + PANE - PAD_R;
    let value_right = cell_right - 18.0;
    let mut value_room = VALUE_W - 36.0;
    let label_x = x + PAD_L;
    let mut label_room = PANE - PAD_L - PAD_R - VALUE_W - GAP;
    if r.kind == RowKind::Preset && r.tag.is_none() {
        // A sentence: it may use what the label leaves.
        let marks = if r.restart { badge_width(pen, "RESTART") + 8.0 } else { 0.0 } + if r.favourite { 24.0 } else { 0.0 };
        let label = pen.width(Face::Label, 0.0, &r.label).min(label_room - marks);
        value_room = (value_right - label_x - label - marks - GAP - 1.0).max(value_room);
        label_room = label_room.min(value_right - value_room - GAP - label_x);
    }
    let mut value_left = value_right;
    match &r.value {
        Value::None => {}
        Value::Toggle(on) => {
            let word_room = 30.0;
            pen.text_right(Face::Label, value_right, middle, word_room, color, if *on { "On" } else { "Off" });
            let (tx, ty) = (value_right - 28.0 - 8.0 - 40.0, middle - 11.0);
            let (edge, knob, fill) = match (full, *on, r.disabled) {
                (true, true, _) => (INK, ACCENT, Some(INK)),
                (true, false, _) => (INK, INK, None),
                (_, true, _) => (ACCENT, INK, Some(ACCENT)),
                (_, false, true) => (DIM, MUTED, None),
                (_, false, false) => (MUTED, MUTED, None),
            };
            if let Some(fill) = fill {
                pen.rect(tx, ty, 40.0, 22.0, fill);
            } else {
                pen.frame(tx, ty, 40.0, 22.0, 2.0, edge);
            }
            pen.rect(tx + if *on { 23.0 } else { 5.0 }, ty + 5.0, 12.0, 12.0, knob);
            value_left = tx;
        }
        Value::Text(t) => {
            let lock = if r.disabled { 24.0 } else { 0.0 };
            let vc = match (full, r.changed) {
                (true, _) => INK,
                (_, true) if !r.disabled => ACCENT_HOT,
                _ => color,
            };
            let w = pen.text_right(Face::Label, value_right, middle, value_room - lock, vc, t);
            value_left = value_right - w;
            if r.disabled {
                pen.icon(Icon::Lock, value_left - 8.0 - 8.0, middle, color);
                value_left -= 24.0;
            }
        }
        Value::Editor(t, caret) => {
            let w = pen.width(Face::Label, 0.0, t).min(value_room - 24.0).max(60.0);
            pen.rect(value_right - w - 20.0, middle - 15.0, w + 20.0, 30.0, FIELD);
            pen.frame(value_right - w - 20.0, middle - 15.0, w + 20.0, 30.0, 1.0, ACCENT);
            let tw = pen.text(Face::Label, 0.0, value_right - w - 12.0, middle, w, TEXT, t);
            if *caret {
                pen.rect(value_right - w - 12.0 + tw + 2.0, middle - 10.0, 2.0, 20.0, ACCENT);
            }
            value_left = value_right - w - 20.0;
        }
    }
    if r.kind == RowKind::Nav {
        pen.icon(Icon::ChevRight, cell_right - 6.0, middle, color);
    } else if r.steps && full {
        pen.icon(Icon::ChevLeft, value_left - 6.0 - 6.0, middle, color);
        pen.icon(Icon::ChevRight, cell_right - 6.0, middle, color);
    }

    // The label may use what its value leaves of the cell, up to the left
    // chevron's place (at 760 wide the mock's label is 120 narrower).
    label_room = label_room.max(value_left - 18.0 - GAP - label_x);

    // The label, and its marks behind it.
    let mut marks = 0.0;
    if r.warned {
        marks += 24.0;
    }
    for (on, t) in [(r.restart, "RESTART"), (r.pinned, "HUD")] {
        if on {
            marks += 8.0 + badge_width(pen, t);
        }
    }
    if r.favourite {
        marks += 24.0;
    }
    // The category chip (the search's) goes when the label would show less
    // than two thirds of its width with it (and more without): the match may
    // sit in the cut part.
    let tag = r.tag.filter(|tag| {
        let chip = 8.0 + pen.width(Face::Tiny, 0.0, tag) + 14.0;
        let whole = pen.width(Face::Label, 0.0, &r.label);
        let without = (label_room - marks).max(0.0).min(whole);
        let with = (label_room - marks - chip).max(0.0).min(whole);
        with >= (whole * 2.0 / 3.0).min(without)
    });
    if let Some(tag) = tag {
        marks += 8.0 + pen.width(Face::Tiny, 0.0, tag) + 14.0;
    }
    let room = (label_room - marks).max(0.0);
    let label = pen.fit(Face::Label, 0.0, &r.label, room);
    let mut at = label_x;
    match r.found {
        Some((from, to)) if from < to && from < label.chars().filter(|c| *c != '\u{2026}').count() => {
            at = found(pen, &r.label, label_x, middle, room, (from, to), color, full);
        }
        _ => at += pen.text(Face::Label, 0.0, label_x, middle, room, color, &r.label),
    }
    // (A label that is cut has its whole room, its marks after it.)
    if label != r.label {
        at = label_x + room;
    }
    if let Some(tag) = tag {
        at += 8.0;
        let w = pen.width(Face::Tiny, 0.0, tag);
        pen.frame(at, middle - 13.0, w + 14.0, 26.0, 1.0, if full { INK } else { FIELD_LINE });
        pen.text(Face::Tiny, 0.0, at + 7.0, middle, w + 6.0, if full { INK } else { MUTED }, tag);
        at += w + 14.0;
    }
    if r.warned {
        pen.warn(at + 16.0, middle, if full { INK } else { AMBER });
        at += 24.0;
    }
    for (on, t) in [(r.restart, "RESTART"), (r.pinned, "HUD")] {
        if on {
            at += 8.0 + badge(pen, at + 8.0, middle, t, badge_color);
        }
    }
    if r.favourite {
        pen.icon(Icon::Star, at + 16.0, middle, if full { INK } else { ACCENT });
    }
}

/// A label with the part the search found bold, underlined and orange; where
/// it ends.
#[allow(clippy::too_many_arguments)]
fn found(pen: &mut Pen, label: &str, x: f32, middle: f32, room: f32, (from, to): (usize, usize), color: Rgba, full: bool) -> f32 {
    let chars: Vec<char> = label.chars().collect();
    let part = |a: usize, b: usize| chars[a.min(chars.len())..b.min(chars.len())].iter().collect::<String>();
    let hot = if full { INK } else { ACCENT_HOT };
    let end = x + room;
    let mut at = x;
    let pieces = [(part(0, from), Face::Label, color, false), (part(from, to), Face::Found, hot, true), (part(to, chars.len()), Face::Label, color, false)];
    for (i, (text, face, color, line)) in pieces.iter().enumerate() {
        if text.is_empty() {
            continue;
        }
        // What follows does not fit: this piece is the last, and a plain ellipsis behind it.
        let w = pen.width(*face, 0.0, text);
        let rest: f32 = pieces[i + 1..].iter().map(|p| pen.width(p.1, 0.0, &p.0)).sum();
        let dots = pen.width(Face::Label, 0.0, "\u{2026}");
        let cut = w > end - at || (rest > 0.0 && end - at - w < dots.min(rest));
        let shown = if cut { starts(pen, *face, text, end - at - dots) } else { text.clone() };
        let drawn = pen.text(*face, 0.0, at, middle, (end - at).max(0.0), *color, &shown);
        if *line {
            let base = pen.b.baseline(*face, pen.oy + middle * pen.s);
            let t = pen.thick(1.5);
            let r = [pen.x(at), base + t, pen.x(at + drawn), base + 2 * t];
            pen.push(r, *color);
        }
        at += drawn;
        if cut {
            let dots = pieces[2].2;
            at += pen.text(Face::Label, 0.0, at, middle, (end - at).max(0.0), dots, "\u{2026}");
            break;
        }
    }
    at
}

/// The letters `text` starts with that fit `room`.
fn starts(pen: &Pen, face: Face, text: &str, room: f32) -> String {
    let mut out = String::new();
    for c in text.chars() {
        out.push(c);
        if pen.width(face, 0.0, &out) > room {
            out.pop();
            break;
        }
    }
    out.truncate(out.trim_end().len());
    out
}

fn detail(pen: &mut Pen, p: &Panel) {
    let top = HEAD + STRIP + BODY;
    pen.rect(0.0, top, INNER, DETAIL, RAIL);
    pen.across(0.0, top, INNER, LINE);
    let room = INNER - 32.0;
    let lines = pen.lines(Face::DetailTitle, &p.detail, room, 2);
    // (Two lines of a long name sit a little closer, to leave the note its own.)
    let (first, step) = if lines.len() > 1 { (top + 3.0, 22.0) } else { (top + 7.0, 24.0) };
    for (i, line) in lines.iter().enumerate() {
        pen.text(Face::DetailTitle, 0.0, 16.0, first + step * (i as f32 + 0.5), room, TEXT, line);
    }
    let middle = first + step * lines.len().max(1) as f32 + 2.0 + 10.5;
    let mut x = 16.0;
    if let Some(icon) = p.note_icon {
        if icon == Icon::Warn {
            pen.warn(x + 8.0, middle, AMBER);
        } else {
            pen.icon(icon, x + 8.0, middle, MUTED);
        }
        x += 24.0;
    }
    let color = if p.note_icon == Some(Icon::Warn) { TEXT } else { MUTED };
    pen.text(Face::Small, 0.0, x, middle, room - (x - 16.0), color, &p.note);
}

fn cap_width(pen: &Pen, cap: &Cap, pad: bool) -> f32 {
    match cap {
        Cap::Icon(_) if pad => 24.0,
        Cap::Text(t) if pad && t.len() <= 2 => 24.0,
        Cap::Text(t) => (pen.width(Face::Key, 0.0, t) + 14.0).max(24.0),
        Cap::Icon(_) => 26.0,
    }
}

fn hint_width(pen: &Pen, h: &Hint, pad: bool) -> f32 {
    h.keys.iter().map(|k| cap_width(pen, k, pad) + 6.0).sum::<f32>() + pen.width(Face::Small, 0.0, h.text)
}

fn hint(pen: &mut Pen, h: &Hint, mut x: f32, middle: f32, pad: bool) {
    for k in &h.keys {
        let w = cap_width(pen, k, pad);
        match k {
            Cap::Text(t) if pad && t.len() <= 2 => {
                pen.icon(Icon::Ring, x + 12.0, middle, MUTED);
                let tw = pen.width(Face::PadKey, 0.0, t);
                pen.text(Face::PadKey, 0.0, x + 12.0 - tw / 2.0, middle, tw + 1.0, TEXT, t);
            }
            Cap::Icon(i) if pad => {
                pen.icon(Icon::Ring, x + 12.0, middle, MUTED);
                pen.icon(*i, x + 12.0, middle, TEXT);
            }
            _ => {
                pen.rect(x, middle - 12.0, w, 24.0, BUTTON);
                pen.frame(x, middle - 12.0, w, 24.0, 1.0, FIELD_LINE);
                pen.rect(x, middle + 9.0, w, 3.0, FIELD_LINE);
                match k {
                    Cap::Text(t) => {
                        let tw = pen.width(Face::Key, 0.0, t);
                        pen.text(Face::Key, 0.0, x + (w - tw) / 2.0, middle - 1.0, tw + 1.0, TEXT, t);
                    }
                    Cap::Icon(i) => pen.icon(*i, x + w / 2.0, middle - 1.0, TEXT),
                }
            }
        }
        x += w + 6.0;
    }
    let room = INNER - PAD - x;
    pen.text(Face::Small, 0.0, x, middle, room, MUTED, h.text);
}

/// Hints to a line at most: the second line has the rest, the one at the right and the build.
const HINTS_A_LINE: usize = 5;

fn hints(pen: &mut Pen, p: &Panel, build: &str) {
    let top = HEAD + STRIP + BODY + DETAIL;
    pen.rect(0.0, top, INNER, HINTS, RAIL);
    pen.across(0.0, top, INNER, LINE);
    let (right_hints, rest): (Vec<&Hint>, Vec<&Hint>) = p.hints.iter().partition(|h| h.right);
    // A long label is cut: it never reaches the hints' half of the line.
    let build = if build.is_empty() { String::new() } else { pen.fit(Face::Tiny, 0.0, &format!("build {build}"), INNER / 2.0 - PAD) };
    let warning = "Experimental value";
    let wide = |pen: &Pen, hints: &[&Hint]| hints.iter().map(|h| hint_width(pen, h, p.pad) + 16.0).sum::<f32>();
    let build_w = if build.is_empty() { 0.0 } else { pen.width(Face::Tiny, 0.0, &build) + 16.0 };
    let warning_w = if p.hint_warning { pen.width(Face::Small, 0.0, warning) + 24.0 + 16.0 } else { 0.0 };
    let all = wide(pen, &rest) + wide(pen, &right_hints) + build_w + warning_w;
    // One line in the middle where that holds everything, else two.
    let lines = if all - 16.0 <= INNER - 2.0 * PAD {
        [top + 1.0 + 35.5; 2]
    } else {
        [top + 1.0 + 7.5 + 12.0, top + 1.0 + 7.5 + 24.0 + 8.0 + 12.0]
    };
    // The right end of the last line, from the right: the build, a hint (`Close`).
    let mut right = INNER - PAD;
    if !build.is_empty() {
        pen.text_right(Face::Tiny, right, lines[1], INNER / 2.0 - PAD, MUTED, &build);
        right -= build_w;
    }
    if p.hint_warning {
        let x = right - (warning_w - 40.0);
        pen.warn(x - 16.0, lines[1], AMBER);
        pen.text(Face::Small, 0.0, x, lines[1], warning_w - 39.0, TEXT, warning);
        right -= warning_w;
    }
    for h in right_hints {
        let w = hint_width(pen, h, p.pad);
        hint(pen, h, right - w, lines[1], p.pad);
        right -= w + 16.0;
    }
    let (mut x, mut line, mut on_line) = (PAD, 0, 0);
    let ends = if lines[0] == lines[1] { [right; 2] } else { [INNER - PAD, right] };
    for h in rest {
        let w = hint_width(pen, h, p.pad);
        if line == 0 && lines[0] != lines[1] && (on_line == HINTS_A_LINE || x + w > ends[0]) {
            (x, line, on_line) = (PAD, 1, 0);
        }
        // (A hint that fits nowhere is left out, never drawn over another.)
        if x + w > ends[line] + 0.5 {
            break;
        }
        hint(pen, h, x, lines[line], p.pad);
        x += w + 16.0;
        on_line += 1;
    }
}

/// The passive plate.
fn plate(h: &Hud, b: &Baked, size: (u32, u32)) -> Layout {
    let s = b.quarters as f32 / 4.0;
    let edge = (BORDER * s).round().max(1.0);
    let inner = PLATE - 2.0 * BORDER;
    // Pinned rows as far as the screen goes (they are the last).
    let air = if h.lines.is_empty() { 0.0 } else { PLATE_AIR };
    let fixed = PLATE_TOP + h.lines.len() as f32 * PLATE_LINE + 2.0 * air + PLATE_HEAD + 2.0 * BORDER;
    let room = (size.1 as f32 / s - 16.0 - fixed).max(0.0);
    let pins = h.pins.len().min((room / PLATE_TOP) as usize);
    let height = fixed + pins as f32 * PLATE_TOP;
    let (x0, y0) = corner(b, PLATE, height, size);
    let outer = [x0 as i32, y0 as i32, (x0 + PLATE * s).round() as i32, (y0 + height * s).round() as i32];
    let mut pen = Pen { b, s, ox: x0 + edge, oy: y0 + edge, items: Vec::new() };
    let inside = [outer[0] + edge as i32, outer[1] + edge as i32, outer[2] - edge as i32, outer[3] - edge as i32];
    pen.push(inside, BACKGROUND);
    let (left, right) = (PAD, inner - PAD);
    let middle = PLATE_TOP / 2.0;
    let ms_w = h.ms.as_ref().map_or(0.0, |t| pen.text_right(Face::MonoHud, right, middle, 110.0, MUTED, t) + 8.0);
    if let Some(t) = &h.fps {
        pen.text(Face::MonoHud, 0.0, left, middle, right - left - ms_w, TEXT, t);
    }
    let mut y = PLATE_TOP + air;
    // The numbers: a name, and from a fixed column on its value.
    let column = left + pen.width(Face::Mono, 0.0, &"0".repeat(PLATE_COLUMN));
    for (i, l) in h.lines.iter().enumerate() {
        if i == 0 {
            pen.across(0.0, y - air, inner, LINE);
        }
        let middle = y + PLATE_LINE / 2.0;
        pen.text(Face::Mono, 0.0, left, middle, column - left - 4.0, MUTED, l.name);
        pen.text(Face::Mono, 0.0, column, middle, right - column, TEXT, &l.text);
        y += PLATE_LINE;
    }
    y += air;
    pen.rect(0.0, y, inner, PLATE_HEAD, RAIL);
    let middle = y + PLATE_HEAD / 2.0;
    let w = pen.text(Face::Tiny, 0.0, left, middle, 120.0, MUTED, "PINNED");
    pen.text_right(Face::Tiny, right, middle, right - left - w - 8.0, MUTED, "P pins a row");
    y += PLATE_HEAD;
    for (label, value, changed) in h.pins.iter().take(pins) {
        pen.across(0.0, y, inner, LINE);
        let middle = y + PLATE_TOP / 2.0 + 0.5;
        let w = pen.text_right(Face::Field, right, middle, (right - left) / 2.0, if *changed { ACCENT_HOT } else { TEXT }, value);
        pen.text(Face::Field, 0.0, left, middle, right - left - w - 8.0, TEXT, label);
        y += PLATE_TOP;
    }
    let t = edge as i32;
    let [l, u, r, d] = outer;
    for part in [[l, u, r, u + t], [l, d - t, r, d], [l, u + t, l + t, d - t], [r - t, u + t, r, d - t]] {
        pen.push(part, EDGE);
    }
    Layout { quarters: b.quarters, panel: outer, items: pen.items }
}

/// The quads of a layout.
pub(crate) fn quads(l: &Layout, b: &Baked) -> Vec<Quad> {
    let (w, h) = (b.width as f32, b.height as f32);
    let (aw, ah) = (b.art_width as f32, b.art_height as f32);
    // Rectangles: the middle of the solid square, everywhere.
    let solid = SOLID as f32 / 2.0;
    let mut out = Vec::new();
    for item in &l.items {
        match item {
            Item::Rect { r, color } => out.push(Quad {
                rect: [r[0] as f32, r[1] as f32, (r[2] - r[0]) as f32, (r[3] - r[1]) as f32],
                uv: [solid / w, solid / h, solid / w, solid / h],
                color: color.float(),
            }),
            Item::Text { face, track, x, baseline, color, text, .. } => {
                for (gx, gy, g) in b.letters(*face, *track, *x, *baseline, text) {
                    out.push(Quad {
                        rect: [gx as f32, gy as f32, g.w as f32, g.h as f32],
                        uv: [g.x as f32 / w, g.y as f32 / h, (g.x + g.w) as f32 / w, (g.y + g.h) as f32 / h],
                        color: color.float(),
                    });
                }
            }
            Item::Icon { icon, x, y, color } => {
                let Some(spot) = b.icons.get(icon) else { continue };
                out.push(Quad {
                    rect: [*x as f32, *y as f32, spot.w as f32, spot.h as f32],
                    uv: [spot.x as f32 / w, spot.y as f32 / h, (spot.x + spot.w) as f32 / w, (spot.y + spot.h) as f32 / h],
                    color: color.float(),
                });
            }
            Item::Art { spot, x, y } => out.push(Quad {
                rect: [*x as f32, *y as f32, spot.w as f32, spot.h as f32],
                uv: [spot.x as f32 / aw, spot.y as f32 / ah, (spot.x + spot.w) as f32 / aw, (spot.y + spot.h) as f32 / ah],
                color: [-1.0, 0.0, 0.0, 1.0],
            }),
        }
    }
    debug_assert!(out.len() <= paint::MAX_QUADS, "{} quads", out.len());
    out.truncate(paint::MAX_QUADS);
    out
}

/// Every text of a layout, in the order drawn.
#[cfg(test)]
pub(crate) fn texts(l: &Layout) -> Vec<&str> {
    l.items.iter().filter_map(|i| if let Item::Text { text, .. } = i { Some(text.as_str()) } else { None }).collect()
}

#[cfg(test)]
pub(crate) fn baked_for(size: (u32, u32)) -> std::sync::Arc<Baked> {
    super::font::baked(quarters(size))
}
