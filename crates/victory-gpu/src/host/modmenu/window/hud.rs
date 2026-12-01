//! The numbers of the menu drawn in the frame: the panel's status line and
//! the passive plate (F6). Every number is one the program already has (the
//! frame line's, the memory queries of `modmenu::stats`, the switches); none
//! is measured for the plate. They are looked at twice a second on the menu's
//! thread; one that is missing, or older than [`OLD`], is left out.

use std::time::{Duration, Instant};

use crate::host::modmenu::frame::{self, Hud, HudLine, Reading};
use crate::host::pace::Summary;

/// A number older than this is not shown.
pub(super) const OLD: Duration = Duration::from_secs(10);

/// What F6 shows: off, every number, the few; then off again. Kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum HudMode {
    #[default]
    Off,
    Full,
    Minimal,
}

impl HudMode {
    pub(super) fn next(self) -> HudMode {
        match self {
            HudMode::Off => HudMode::Full,
            HudMode::Full => HudMode::Minimal,
            HudMode::Minimal => HudMode::Off,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            HudMode::Off => "off",
            HudMode::Full => "full",
            HudMode::Minimal => "minimal",
        }
    }

    pub(super) fn parse(text: &str) -> HudMode {
        match text.trim() {
            "full" => HudMode::Full,
            "minimal" => HudMode::Minimal,
            _ => HudMode::Off,
        }
    }
}

/// The numbers as last looked at; `None` for what there is none of.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Numbers {
    /// The frame line's: frames a second, ms a frame, preparing, waiting for
    /// the GPU, draws a frame.
    pub fps: Option<f64>,
    pub ms: Option<f64>,
    pub preparing: Option<f64>,
    pub gpu_wait: Option<f64>,
    pub draws: Option<f64>,
    /// Frames rendered and frames shown a second, with frame generation.
    pub rates: Option<(f64, f64)>,
    /// The frame times of the last two whole seconds (`VICTORY_FRAME_PACE=1`):
    /// when, frames, mean, worst.
    pub pace: Vec<(Instant, u64, f64, f64)>,
    /// ms and MB a frame.
    pub copies_up: Option<(f64, f64)>,
    pub copy_back: Option<(f64, f64)>,
    /// Draws a frame not drawn for want of a pipeline, and pipelines being made.
    pub not_drawn: Option<f64>,
    pub making: Option<u64>,
    /// Lists in the air (and when that was seen), and the most allowed.
    pub lists: Option<(Instant, usize)>,
    pub lists_most: Option<usize>,
    /// MB used, and the budget.
    pub vram: Option<(u64, u64)>,
    /// MB this process uses, and MB free on the PC.
    pub ram: Option<(u64, Option<u64>)>,
    pub textures: Option<u64>,
    pub framegen: Option<String>,
    pub dlss: Option<String>,
    pub changed: Option<usize>,
    pub seat: Option<&'static str>,
    pub position: Option<(f32, f32, f32)>,
}

/// The player's position as the plate may show it: not at all unless the
/// user's switch says so (a public build's default is off).
fn shown_position(show: bool, live: Option<(f32, f32, f32)>) -> Option<(f32, f32, f32)> {
    live.filter(|_| show)
}

fn real(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

/// The state a switch's text says, or none when it says it is not there.
fn running(text: String) -> Option<String> {
    (!text.is_empty() && !text.starts_with("not ")).then_some(text)
}

impl Numbers {
    /// Looks at them now (`changed`: switches not as launched; `show_position`:
    /// the player's seat and coordinates are looked at at all).
    pub(super) fn look(&mut self, changed: usize, show_position: bool, now: Instant) {
        use std::sync::atomic::Ordering::Relaxed;
        let stats = crate::host::modmenu::stats();
        let fresh = stats.frame.filter(|(_, age)| *age < OLD);
        let frame = fresh.map(|(f, _)| f);
        self.fps = frame.and_then(|f| real(f.fps));
        self.ms = frame.and_then(|f| real(f.ms));
        self.preparing = frame.and_then(|f| real(f.preparing));
        self.gpu_wait = frame.and_then(|f| real(f.gpu));
        self.draws = frame.and_then(|f| real(f.draws));
        self.rates = crate::streamline::rates();
        let pace: Option<Summary> = crate::host::modmenu::last_pace().filter(|p| fresh.is_some() && p.frames > 0);
        // A new second's: kept beside the one before it.
        if let Some(p) = pace {
            if self.pace.last().is_none_or(|l| (l.1, l.2, l.3) != (p.frames, p.mean, p.max)) {
                self.pace.push((now, p.frames, p.mean, p.max));
            }
        }
        self.pace.retain(|p| now.duration_since(p.0) < OLD);
        let extra = self.pace.len().saturating_sub(2);
        self.pace.drain(..extra);
        let prep = crate::perf::prep_line();
        let pair = |at: usize| Some((real(prep[at])?, real(prep[at + 1])?));
        let copies = crate::perf::prep::COPIES_MS;
        self.copies_up = frame.and_then(|_| pair(copies));
        self.copy_back = frame.and_then(|_| pair(copies + 4));
        self.not_drawn = frame.and_then(|_| crate::host::modmenu::dropped()).and_then(real);
        self.making = frame.map(|_| {
            let (made, queued) = crate::pipeline::counts();
            made + queued
        });
        if let Some(n) = crate::host::lists_in_air() {
            self.lists = Some((now, n));
        }
        self.lists = self.lists.filter(|(at, _)| now.duration_since(*at) < OLD && frame.is_some());
        self.lists_most = Some(crate::host::late_most_asked());
        self.vram = stats.vram.map(|[budget, used, _]| (used, budget)).filter(|v| v.1 > 0);
        self.ram = (stats.ram.0 > 0).then(|| (stats.ram.0, crate::host::available_physical_ram().map(|b| b >> 20)));
        self.textures = frame.map(|_| crate::draw::HEAP_TEXTURES_WAITING.load(Relaxed));
        self.framegen = running(crate::streamline::live_text());
        self.dlss = running(crate::streamline::dlss_mode_text());
        self.changed = Some(changed);
        // (Only with the position hook; the seat with the input layer's reader.)
        self.position = shown_position(show_position, victory_core::teleport::is_hooked().then(victory_core::teleport::live_pos).flatten());
        self.seat = self.position.and(victory_core::start::player_read()).map(|r| r.seat.name());
    }

    /// The status line's readings, the most wanted first.
    pub(super) fn readings(&self) -> Vec<Reading> {
        let mut out: Vec<Reading> = frame::fps_reading(self.fps, self.rates).into_iter().collect();
        let mut add = |before: &str, value: Option<String>, after: &str| {
            if let Some(v) = value {
                let parts = [(false, before.to_owned()), (true, v), (false, after.to_owned())];
                out.push(Reading { parts: parts.into_iter().filter(|p| !p.1.is_empty()).collect() });
            }
        };
        let one = |v: Option<f64>| v.map(|v| format!("{v:.1}"));
        add("", one(self.ms), " ms");
        add("prep ", one(self.preparing), "");
        add("GPU wait ", one(self.gpu_wait), "");
        add("VRAM ", self.vram.map(|(used, most)| format!("{}/{} GB", gb(used), gb(most))), "");
        out
    }

    /// Every line of the full plate there is a value for: performance, then
    /// memory, then state. Numbers stand in fixed columns.
    pub(super) fn lines(&self) -> Vec<HudLine> {
        let mut out = Vec::new();
        let mut add = |name: &'static str, text: Option<String>| {
            if let Some(text) = text {
                out.push(HudLine { name, text });
            }
        };
        let ms = |v: f64| format!("{v:6.1} ms");
        let ms_mb = |v: (f64, f64)| format!("{:6.1} ms {:7.2} MB", v.0, v.1);
        add("frame", self.frame_times().map(|(mean, worst)| format!("mean {mean:5.1} worst {worst:5.1}")));
        add("prepare", self.preparing.map(ms));
        add("copies up", self.copies_up.map(ms_mb));
        add("copy-back", self.copy_back.map(ms_mb));
        add("GPU wait", self.gpu_wait.map(ms));
        add("draws", self.draws.map(|v| format!("{v:6.0}")));
        add(
            "not drawn",
            self.not_drawn.map(|v| {
                let making = self.making.filter(|n| *n > 0).map(|n| format!(" ({n} being made)")).unwrap_or_default();
                format!("{v:6.0}{making}")
            }),
        );
        add("lists", self.lists.zip(self.lists_most).map(|((_, n), most)| format!("{n:6} / {most}")));
        add("VRAM", self.vram.map(|(used, most)| format!("{:>6} / {} GB", gb(used), gb(most))));
        add(
            "RAM",
            self.ram.map(|(used, free)| {
                let free = free.map(|f| format!(" {:>6} free", gb(f))).unwrap_or_default();
                format!("{:>6} GB{free}", gb(used))
            }),
        );
        add("textures", self.textures.map(|n| format!("{n:6} waiting")));
        add("frame gen", self.framegen.clone());
        add("DLSS", self.dlss.clone());
        add("changed", self.changed.map(|n| format!("{n:6} switch{}", if n == 1 { "" } else { "es" })));
        add("seat", self.seat.map(str::to_owned));
        add("position", self.position.map(|(x, y, z)| format!("{x:.0}, {y:.0}, {z:.0}")));
        out
    }

    /// The mean and the worst frame time of the last two seconds.
    pub(super) fn frame_times(&self) -> Option<(f64, f64)> {
        let frames: u64 = self.pace.iter().map(|p| p.1).sum();
        if frames == 0 {
            return None;
        }
        let mean = self.pace.iter().map(|p| p.2 * p.1 as f64).sum::<f64>() / frames as f64;
        Some((mean, self.pace.iter().map(|p| p.3).fold(0.0, f64::max)))
    }
}

fn gb(mb: u64) -> String {
    format!("{:.1}", mb as f64 / 1024.0)
}

/// The plate in `mode` (shown while the menu is passive).
pub(super) fn plate(n: &Numbers, mode: HudMode, pins: Vec<(String, String, bool)>) -> Hud {
    let full = mode == HudMode::Full;
    let fps = match (n.rates, n.fps) {
        (Some((rendered, shown)), _) if rendered > 0.0 && shown > 0.0 => Some(format!("{shown:.0} shown / {rendered:.0} rendered")),
        (_, Some(fps)) => Some(format!("{fps:.1} fps")),
        _ => None,
    };
    Hud { fps, ms: n.ms.map(|v| format!("{v:.1} ms")), lines: if full { n.lines() } else { Vec::new() }, pins }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Numbers {
        let now = Instant::now();
        Numbers {
            fps: Some(59.4),
            ms: Some(16.8),
            preparing: Some(12.1),
            gpu_wait: Some(0.3),
            draws: Some(5932.0),
            rates: Some((59.2, 118.4)),
            pace: vec![(now, 60, 16.0, 20.0), (now, 30, 19.0, 41.5)],
            copies_up: Some((4.2, 2.1)),
            copy_back: Some((7.1, 9.4)),
            not_drawn: Some(12.0),
            making: Some(3),
            lists: Some((now, 12)),
            lists_most: Some(256),
            vram: Some((9400, 14000)),
            ram: Some((9300, Some(6300))),
            textures: Some(124),
            framegen: Some("on (2x frames)".into()),
            dlss: Some("auto (now quality)".into()),
            changed: Some(3),
            seat: Some("driver"),
            position: Some((-1234.5, 2345.6, 12.3)),
        }
    }

    fn names(n: &Numbers) -> Vec<&'static str> {
        n.lines().iter().map(|l| l.name).collect()
    }

    #[test]
    fn the_position_is_shown_only_when_the_switch_says_so() {
        let here = Some((1.0, 2.0, 3.0));
        assert_eq!(shown_position(true, here), here, "control: on shows it");
        assert_eq!(shown_position(false, here), None);
        let mut n = full();
        n.position = shown_position(false, here);
        n.seat = n.position.and(Some("driver"));
        let names: Vec<_> = n.lines().iter().map(|l| l.name).collect();
        assert!(!names.contains(&"position") && !names.contains(&"seat"));
    }

    #[test]
    fn performance_first_then_memory_then_state() {
        assert_eq!(
            names(&full()),
            [
                "frame", "prepare", "copies up", "copy-back", "GPU wait", "draws", "not drawn", "lists", "VRAM", "RAM", "textures", "frame gen",
                "DLSS", "changed", "seat", "position"
            ]
        );
    }

    /// Each number left out takes its line with it and no other; none of
    /// them leaves a 0 behind.
    #[test]
    fn missing_data_is_left_out_not_shown_as_0() {
        type Drop = fn(&mut Numbers);
        let drops: [(&str, Drop); 16] = [
            ("frame", |n| n.pace.clear()),
            ("prepare", |n| n.preparing = None),
            ("copies up", |n| n.copies_up = None),
            ("copy-back", |n| n.copy_back = None),
            ("GPU wait", |n| n.gpu_wait = None),
            ("draws", |n| n.draws = None),
            ("not drawn", |n| n.not_drawn = None),
            ("lists", |n| n.lists = None),
            ("VRAM", |n| n.vram = None),
            ("RAM", |n| n.ram = None),
            ("textures", |n| n.textures = None),
            ("frame gen", |n| n.framegen = None),
            ("DLSS", |n| n.dlss = None),
            ("changed", |n| n.changed = None),
            ("seat", |n| n.seat = None),
            ("position", |n| n.position = None),
        ];
        for (name, drop) in drops {
            let mut n = full();
            drop(&mut n);
            let want: Vec<&str> = names(&full()).into_iter().filter(|l| *l != name).collect();
            assert_eq!(names(&n), want, "without {name}");
        }
        let none = Numbers::default();
        assert!(none.lines().is_empty() && none.readings().is_empty());
        let bare = plate(&none, HudMode::Full, Vec::new());
        assert!(bare.fps.is_none() && bare.ms.is_none() && bare.lines.is_empty());
        // A measured 0 is a number, and shown.
        let mut zero = full();
        zero.not_drawn = Some(0.0);
        zero.making = Some(0);
        assert!(zero.lines().iter().any(|l| l.name == "not drawn" && l.text == "     0"));
        // Not running is not a state to show; nor is a number that is none.
        assert_eq!(running("not ready (made ready with ...)".into()), None);
        assert_eq!(running("off".into()).as_deref(), Some("off"));
        assert_eq!(real(f64::NAN), None);
    }

    /// In this process no frame line was made and no card is there: what
    /// `look` finds it leaves out.
    #[test]
    fn looking_without_a_frame_line_finds_no_frame_numbers() {
        let mut n = full();
        n.pace = vec![(Instant::now() - Duration::from_secs(11), 60, 16.0, 20.0)];
        // (Another test of this process may have published a frame line.)
        let fresh = crate::host::modmenu::last_frame().is_some_and(|(_, age)| age < OLD);
        n.look(0, true, Instant::now());
        assert_eq!(n.fps.is_some(), fresh);
        assert_eq!(n.copies_up.is_some(), fresh);
        assert!(n.pace.iter().all(|p| p.0.elapsed() < OLD), "the old second is gone");
        assert!(n.framegen.is_none() && n.dlss.is_none(), "not running here");
    }

    #[test]
    fn the_frame_times_are_of_the_last_two_seconds() {
        let (mean, worst) = full().frame_times().unwrap();
        assert!((mean - 17.0).abs() < 1e-9 && worst == 41.5);
    }

    /// The numbers stand at the same characters whatever they are.
    #[test]
    fn the_columns_do_not_move_with_the_numbers() {
        let mut small = full();
        small.preparing = Some(0.1);
        small.copies_up = Some((0.0, 0.0));
        small.lists = Some((Instant::now(), 1));
        small.textures = Some(0);
        small.vram = Some((100, 14000));
        let (a, b) = (full().lines(), small.lines());
        for (x, y) in a.iter().zip(&b) {
            if ["prepare", "copies up", "lists", "textures", "VRAM"].contains(&x.name) {
                assert_eq!(x.text.chars().count(), y.text.chars().count(), "{}", x.name);
            }
        }
    }

    #[test]
    fn f6_goes_off_full_minimal_off_and_is_kept() {
        let mut m = HudMode::Off;
        let seen: Vec<HudMode> = (0..4)
            .map(|_| {
                m = m.next();
                m
            })
            .collect();
        assert_eq!(seen, [HudMode::Full, HudMode::Minimal, HudMode::Off, HudMode::Full]);
        for m in [HudMode::Off, HudMode::Full, HudMode::Minimal] {
            assert_eq!(HudMode::parse(m.name()), m);
        }
        assert_eq!(HudMode::parse("anything"), HudMode::Off);
    }

    #[test]
    fn the_status_line_gives_shown_then_rendered_with_frame_generation() {
        let text = |n: &Numbers| n.readings()[0].parts.iter().map(|p| p.1.as_str()).collect::<String>();
        assert_eq!(text(&full()), "118 fps shown / 59 rendered");
        let mut off = full();
        off.rates = None;
        assert_eq!(text(&off), "59.4 fps");
        // A counter that says nothing makes no claim.
        off.rates = Some((0.0, 0.0));
        assert_eq!(text(&off), "59.4 fps");
        assert_eq!(plate(&full(), HudMode::Minimal, Vec::new()).fps.as_deref(), Some("118 shown / 59 rendered"));
        assert_eq!(plate(&off, HudMode::Minimal, Vec::new()).fps.as_deref(), Some("59.4 fps"));
    }
}
