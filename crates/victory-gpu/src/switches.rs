//! The switch registry: one declaration per switch, next to the code that
//! reads it, and an index generated from the sources that the mod menu, the
//! control port (and through it the MCP server's switch list), the frame
//! line and the docs read. No list is kept by hand.
//!
//! Three kinds of declaration (`switches/scan.rs` reads them):
//!
//! - a live switch of the plain kind, at column 0 of any module of this
//!   crate:
//!   `pub(crate) static NAME: Live = Live::new("name", "VICTORY_VAR", &["0", "1", "alt"], "What it does (VICTORY_VAR)");`
//!   (`crate::perf::Live`: its value is one of its choices, the first is
//!   the default; read from its variable at first use, changed live);
//! - a hand-wired live switch, whose value, setting and conditions are its
//!   own functions: `pub(crate) static NAME: Custom = Custom { name, var,
//!   choices, default, what, value, set, .. }` ([`Custom`]), also at column 0;
//! - a launch-only variable, read once at launch, in any crate that has
//!   `victory-core`: `victory_core::launch_var!("VICTORY_VAR", "default",
//!   "what")`, beside its read.
//!
//! The build script writes the index (`$OUT_DIR/switch_index.rs`,
//! `$OUT_DIR/perf_all.rs`): [`PORT`], the order of the control port's
//! `list_switches` and of the menu's table (`crate::host::modmenu::SWITCHES`);
//! `crate::perf::ALL`, the order of the menu's Advanced page, the frame line
//! and `get_stats`; [`LAUNCH`], this crate's launch variables. The switches
//! that were there when the index came keep their places, frozen in
//! `switch-order.txt`; any other comes after them, by name. Adding a switch
//! is its declaration and nothing else.
//!
//! The tests below hold the index to the golden tables taken before it
//! (`tests/golden/switches/`), and fail when a `VICTORY_*` name is read
//! without a declaration and is not on `docs/switches-unregistered.txt`.
//!
//! Merging a branch made before the index: the hand-kept tables it edits
//! (`perf::ALL`, `modmenu::SWITCHES`, each with its length) are gone, and
//! the build stops if a merge brings one back (`scan::OLD_TABLE_ADVICE`).
//! Drop the branch's table lines; keep a `Live` static it added (the index
//! takes it). A change to one of the menu's hand-wired switches (its row's
//! choices, the old `shown` / `switch_value` arms, the `live` rule of
//! `control.rs`) has no static to keep: carry it into that switch's
//! `Custom` in `host/modmenu/wired.rs` by hand. Nothing else notices it
//! missing: the golden tables hold the values from before the branch.

#[cfg(test)]
pub(crate) mod scan;

use std::sync::OnceLock;

use crate::perf::Live;

// Launch variables read only by the shader translator's crate and
// `shader_cache.rs`, declared here: the sources there key every cached
// translation, so a line there would start every user's cache again.
victory_core::launch_var!("VICTORY_WAVE_PAIRS_LDS_RTN", "0", "Paired Wave64 also for strided ds_*2st64, returning LDS atomics and ds_cmpst_rtn, and as the fallback of one-wave programs held at WaveSize(64) (1)");
victory_core::launch_var!("VICTORY_WAVE_PAIRS_MULTI", "0", "Paired Wave64 also for programs of several waves with converged barriers, without LDS compare-exchange (1)");
victory_core::launch_var!("VICTORY_WAVE_PAIRS_MULTI_CAS", "0", "Paired Wave64 also for programs of several waves with converged barriers and LDS compare-exchange (1)");
victory_core::launch_var!("VICTORY_WAVE_PAIRS_FP32_FALLBACK", "0", "Paired Wave64 for refused one-wave programs, with ordered replay of their FP32 reductions (1)");
victory_core::launch_var!("VICTORY_WAVE_PAIRS_UNIFORM_BARRIERS", "0", "Paired Wave64 for programs of several waves also with barriers in branches and loops proven the same for the whole group (1)");
victory_core::launch_var!("VICTORY_SHADOW_RAYS_LIT", "0", "Shadow rays miss every node, as other rays do, while the structures are not built (1)");

/// A live switch with its own value and setter (the menu's hand-wired
/// ones). Most fields have a plain value in [`Custom::PLAIN`]:
///
/// ```ignore
/// pub(crate) static MY_SWITCH: Custom = Custom {
///     name: "my_switch",
///     var: "VICTORY_MY_SWITCH",
///     choices: &["0", "1"],
///     default: "0",
///     what: "What it does",
///     value: || u8::from(my_switch()).to_string(),
///     set: |name, v| {
///         set_my_switch(parse(v)?);
///         tracing::info!(switch = name, value = v, "mod menu: switch changed while the title runs");
///         Ok(())
///     },
///     ..Custom::PLAIN
/// };
/// ```
pub(crate) struct Custom {
    /// The control port's and the menu's name.
    pub name: &'static str,
    /// The launch variable (a pseudo name in brackets when there is none).
    pub var: &'static str,
    /// The values the menu steps through and the port lists.
    pub choices: &'static [&'static str],
    /// The value with nothing set at launch ("" for an action, or a value
    /// of the title's own).
    pub default: &'static str,
    /// What it does, one line.
    pub what: &'static str,
    /// When it is live, if not always ("" for always).
    pub when: &'static str,
    /// Its value now, as text.
    pub value: fn() -> String,
    /// Checks and applies a value (its name, the value); says in the log
    /// what changed.
    pub set: fn(&'static str, &str) -> Result<(), String>,
    /// Whether the menu and the port show it now.
    pub shown: fn() -> bool,
    /// Whether it can change now.
    pub live: fn() -> bool,
    /// The choices on offer now, if not all of them.
    pub offered: fn() -> Option<&'static [&'static str]>,
}

fn always() -> bool {
    true
}

fn every_choice() -> Option<&'static [&'static str]> {
    None
}

impl Custom {
    /// Shown and live always, every choice offered; no value, no setter.
    pub(crate) const PLAIN: Custom = Custom {
        name: "",
        var: "",
        choices: &[],
        default: "",
        what: "",
        when: "",
        value: String::new,
        set: |name, _| Err(format!("{name}: cannot be set")),
        shown: always,
        live: always,
        offered: every_choice,
    };
}

/// A switch of the index.
#[derive(Clone, Copy)]
pub(crate) enum Entry {
    Live(&'static Live),
    Custom(&'static Custom),
}

impl Entry {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Entry::Live(l) => l.name,
            Entry::Custom(c) => c.name,
        }
    }

    pub(crate) fn var(self) -> &'static str {
        match self {
            Entry::Live(l) => l.var,
            Entry::Custom(c) => c.var,
        }
    }

    /// Every choice.
    pub(crate) fn choices(self) -> &'static [&'static str] {
        match self {
            Entry::Live(l) => l.choices,
            Entry::Custom(c) => c.choices,
        }
    }

    /// The choices on offer now (the port's list).
    pub(crate) fn offered(self) -> &'static [&'static str] {
        match self {
            Entry::Live(l) => l.choices,
            Entry::Custom(c) => (c.offered)().unwrap_or(c.choices),
        }
    }

    /// The value with nothing set at launch.
    pub(crate) fn default(self) -> &'static str {
        match self {
            Entry::Live(l) => l.choices[0],
            Entry::Custom(c) => c.default,
        }
    }

    pub(crate) fn what(self) -> &'static str {
        match self {
            Entry::Live(l) => l.what,
            Entry::Custom(c) => c.what,
        }
    }

    /// When it is live ("" for always).
    pub(crate) fn when(self) -> &'static str {
        match self {
            Entry::Live(_) => "",
            Entry::Custom(c) => c.when,
        }
    }

    /// Its value now, as `list_switches` shows it.
    pub(crate) fn value(self) -> String {
        match self {
            Entry::Live(l) => l.text(),
            Entry::Custom(c) => (c.value)(),
        }
    }

    pub(crate) fn shown(self) -> bool {
        match self {
            Entry::Live(_) => true,
            Entry::Custom(c) => (c.shown)(),
        }
    }

    pub(crate) fn live(self) -> bool {
        match self {
            Entry::Live(_) => true,
            Entry::Custom(c) => (c.live)(),
        }
    }

    /// Checks `value` and applies it, or says why not.
    pub(crate) fn set(self, value: &str) -> Result<(), String> {
        match self {
            // As the menu and the port always set them: checked as one of
            // the choices, applied, said in the log.
            Entry::Live(l) => crate::host::modmenu::parse_change(l.name, value).and_then(crate::host::modmenu::apply),
            Entry::Custom(c) => (c.set)(c.name, value),
        }
    }
}

/// A launch variable declared in this crate (`victory_core::launch_var!`).
pub(crate) struct LaunchVar {
    pub var: &'static str,
    pub default: &'static str,
    pub what: &'static str,
    /// The file it is declared in, under `src`.
    pub file: &'static str,
}

mod index {
    include!(concat!(env!("OUT_DIR"), "/switch_index.rs"));
}

pub(crate) use index::{LAUNCH, PORT};

/// The switch named `name`.
pub(crate) fn find(name: &str) -> Option<Entry> {
    PORT.iter().copied().find(|e| e.name() == name)
}

/// What a name that is not a switch is told: every switch's name.
pub(crate) fn not_a_switch(name: &str) -> String {
    format!("{name:?} is not a live switch ({})", PORT.iter().map(|e| e.name()).collect::<Vec<_>>().join(", "))
}

/// A switch of the menu's table (`crate::host::modmenu::SWITCHES`).
pub(crate) struct Switch {
    pub name: &'static str,
    /// The launch variable it stands for.
    pub var: &'static str,
    pub choices: &'static [&'static str],
    pub entry: Entry,
}

/// [`PORT`] as the menu's table, made at first use.
pub(crate) struct Table(OnceLock<Vec<Switch>>);

impl Table {
    pub(crate) const fn new() -> Table {
        Table(OnceLock::new())
    }
}

impl std::ops::Deref for Table {
    type Target = [Switch];

    fn deref(&self) -> &[Switch] {
        self.0.get_or_init(|| {
            PORT.iter().map(|&entry| Switch { name: entry.name(), var: entry.var(), choices: entry.choices(), entry }).collect()
        })
    }
}

impl<'a> IntoIterator for &'a Table {
    type Item = &'a Switch;
    type IntoIter = std::slice::Iter<'a, Switch>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// The registry as text for people (`docs/switches.md` when written): the
/// live switches in [`PORT`]'s order, then every crate's launch variables
/// (`launch`: variable, default, what, crate and file).
#[cfg(test)]
pub(crate) fn docs(launch: &[(String, String, String, String)]) -> String {
    let cell = |s: &str| if s.is_empty() { "-".to_string() } else { s.replace('|', "\\|") };
    let mut out = String::from(
        "# Switches\n\nWritten from the switch registry (`crates/victory-gpu/src/switches.rs`): \
         `VICTORY_SWITCH_DOCS=<file> cargo test -p victory-gpu --lib write_the_switch_docs`.\n\n\
         ## Live switches\n\nThe control port's `list_switches` and the mod menu, in their order. \
         `default`: with nothing set at launch.\n\n\
         | # | name | variable | default | choices | live | what |\n|---|---|---|---|---|---|---|\n",
    );
    for (i, e) in PORT.iter().enumerate() {
        let live = if e.when().is_empty() { "always".to_string() } else { e.when().to_string() };
        out.push_str(&format!(
            "| {i} | `{}` | `{}` | {} | {} | {} | {} |\n",
            e.name(),
            e.var(),
            cell(e.default()),
            cell(&e.choices().join(", ")),
            cell(&live),
            cell(e.what())
        ));
    }
    out.push_str(&format!(
        "\n## Launch variables\n\nRead once at launch; declared with `victory_core::launch_var!` beside their read. \
         {} declared.\n\n| variable | default | what | declared in |\n|---|---|---|---|\n",
        launch.len()
    ));
    for (var, default, what, at) in launch {
        out.push_str(&format!("| `{var}` | {} | {} | {} |\n", cell(default), cell(what), cell(at)));
    }
    out
}

#[cfg(test)]
mod tests;
