//! A keyboard- and mouse-driven popup owned by the title's window.
//!
//! With `VICTORY_MENU_INPUT=0` (the default) F8 shows it and makes it the
//! foreground window. With `1` or `2` (`super::input`) it is never
//! activated: F6 shows it passive (clicks go through it), F8 interactive,
//! and its keys come from the title's input poll as `input::KEY_MESSAGE`s.

use std::cell::Cell;
use std::ptr::null_mut;

mod controls;
use std::sync::atomic::{AtomicBool, Ordering};

use super::frame;
use super::input::{self, Kind, Mode};

use windows_sys::Win32::Foundation::{GlobalFree, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::SystemServices::{SS_CENTER, SS_CENTERIMAGE};
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_SELECTED};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SetFocus, VK_BACK, VK_DOWN, VK_END, VK_ESCAPE, VK_F6, VK_F8, VK_HOME, VK_LEFT, VK_NEXT,
    VK_OEM_2, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP, ToUnicode,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use victory_core::teleport::{cash, gameplay};

mod spots;
mod waypoint;
mod gameplay_menu;

const ID_TITLE: usize = 1;
const ID_STATS: usize = 2;
const ID_ROWS: usize = 3;
const ID_STATUS: usize = 4;
const ID_HELP: usize = 5;
const TIMER_KEY: usize = 1;
const TIMER_STATS: usize = 2;

mod frame_overlay;

const WIDTH: i32 = 426;
const HEIGHT: i32 = 462;
const ROW_HEIGHT: u32 = 26;
const BACKGROUND: u32 = 0x211818;
const PANEL: u32 = 0x301f25;
const ACCENT: u32 = 0x75502c;
const TEXT: u32 = 0xf9f3ed;
const MUTED: u32 = 0xd7c5bb;
const TIME_PRESETS: [(u32, &str); 4] = [
    (6, "Early morning  ·  06:00"),
    (12, "Noon  ·  12:00"),
    (18, "Evening  ·  18:00"),
    (22, "Night  ·  22:00"),
];
const SPEED_PRESETS: [(u8, &str); 2] = [(50, "Half speed  ·  0.50×"), (100, "Normal speed  ·  1.00×")];

thread_local! {
    /// How this thread's menu window takes input (`super::input`), and its
    /// mode with the overlay.
    static KIND: Cell<Kind> = const { Cell::new(Kind::Window) };
    static MODE: Cell<Mode> = const { Cell::new(Mode::Hidden) };
}

/// The window never takes the foreground (`VICTORY_MENU_INPUT=1` or `2`).
fn overlay() -> bool {
    matches!(KIND.get(), Kind::Overlay { .. })
}

mod drive_timer;
mod frame_view;
mod hud;
mod panel;
#[cfg(test)]
mod golden;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Game,
    Controls,
    Layout(bool),
    SelectBinding(usize),
    BindKey(Option<u8>),
    ResetBindings,
    SaveControls,
    Mouse(controls::MouseField),
    ControlsDisabled,
    Graphics,
    Presets,
    Quality,
    Smooth,
    Rt,
    Performance,
    AdvancedPerformance,
    PerfWarning,
    Dev,
    TeleportMenu,
    CopyPosition,
    TeleportWaypoint,
    TeleportClipboard,
    MapWaypoint,
    SavedSpots,
    StoreSpot(usize),
    LoadSpot(usize),
    TeleportPreset(usize),
    SurpriseDestination,
    DrawAnother,
    TeleportNudge(i32, i32, i32),
    Cap,
    Earlier,
    Later,
    SetHour(u32),
    Scale,
    SetSpeed(u8),
    DriveTimer,
    DriveClock,
    DriveLap,
    DriveSummary,
    DriveReset,
    NoHit,
    Ambient,
    Framegen,
    DlssMode,
    Reflection,
    Cascade,
    Water,
    Scatter,
    Lists,
    Tells,
    Waits,
    Batch,
    Window,
    Perf(usize),
    Pause,
    Dump,
    CopyStats,
    FrameOverlay,
    /// The plate shows the player's seat and coordinates (the frame menu).
    ShowPosition,
    Save,
    Unavailable,
    Player,
    WalletCommand(cash::Command),
    PasteWalletAmount,
    WalletUnavailable,
    PlayerOptions,
    Weapons,
    Garage,
    StockSpawn,
    World,
    Weather,
    Gameplay(gameplay::Command),
    GameplayUnavailable(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(isize)]
enum Page {
    Main = 0,
    DriveTimer = 12,
    Game = 1,
    Player = 14,
    Graphics = 2,
    Presets = 10,
    Performance = 3,
    AdvancedPerformance = 11,
    Dev = 4,
    Controls = 6,
    OnFoot = 7,
    Vehicle = 8,
    Binding = 9,
    Teleport = 5,
    SavedSpots = 15,
    World = 16,
    Weather = 17,
    PlayerOptions = 18,
    Weapons = 19,
    Garage = 20,
    StockSpawn = 21,
    SurpriseDestination = 13,
}

impl Page {
    fn current(hwnd: HWND) -> Self {
        // SAFETY: the menu owns this window and stores only Page values here.
        match unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } {
            12 => Self::DriveTimer,
            1 => Self::Game,
            14 => Self::Player,
            2 => Self::Graphics,
            10 => Self::Presets,
            3 => Self::Performance,
            11 => Self::AdvancedPerformance,
            4 => Self::Dev,
            6 => Self::Controls,
            7 => Self::OnFoot,
            8 => Self::Vehicle,
            9 => Self::Binding,
            5 => Self::Teleport,
            15 => Self::SavedSpots,
            16 => Self::World,
            17 => Self::Weather,
            18 => Self::PlayerOptions,
            19 => Self::Weapons,
            20 => Self::Garage,
            21 => Self::StockSpawn,
            13 => Self::SurpriseDestination,
            _ => Self::Main,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::DriveTimer => "GAME  /  DRIVE TIMER",
            Self::Main => "VICTORY  /  MOD8",
            Self::Game => "MOD8  /  GAME",
            Self::Player => "MOD8  /  PLAYER",
            Self::Graphics => "MOD8  /  GRAPHICS",
            Self::Presets => "GRAPHICS  /  PRESETS",
            Self::Performance => "MOD8  /  PERFORMANCE",
            Self::AdvancedPerformance => "Advanced (testing only)",
            Self::Dev => "MOD8  /  DEV",
            Self::SurpriseDestination => "TELEPORT  /  SURPRISE DESTINATION",
            Self::Teleport => "MOD8  /  TELEPORT",
            Self::SavedSpots => "TELEPORT  /  SAVED SPOTS",
            Self::World => "GAME  /  WORLD",
            Self::Weather => "WORLD  /  WEATHER",
            Self::PlayerOptions => "PLAYER  /  VITALS AND WANTED",
            Self::Weapons => "PLAYER  /  WEAPONS",
            Self::Garage => "GAME  /  VEHICLES",
            Self::StockSpawn => "VEHICLES  /  STOCK CHEAT SPAWN",
            Self::Controls => "MOD8  /  CONTROLS",
            Self::OnFoot => "CONTROLS  /  ON FOOT",
            Self::Vehicle => "CONTROLS  /  VEHICLE",
            Self::Binding => "CONTROLS  /  REBIND",
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn state(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

fn time_rows(clock: Option<&str>, speed: Option<&str>) -> Vec<(Action, String)> {
    let mut rows = Vec::new();
    if let Some(now) = clock {
        rows.extend([
            (Action::Earlier, format!("Time {now}  ·  −1 hour")),
            (Action::Later, format!("Time {now}  ·  +1 hour")),
        ]);
        rows.extend(TIME_PRESETS.map(|(hour, text)| (Action::SetHour(hour), text.to_string())));
    }
    if let Some(now) = speed {
        rows.push((Action::Scale, format!("Time scale  ·  {now}")));
        rows.extend(SPEED_PRESETS.map(|(speed, text)| (Action::SetSpeed(speed), text.to_string())));
    }
    rows
}

thread_local! {
    static SURPRISE_PRESET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn surprise_index(previous: Option<usize>, draw: u64) -> usize {
    let count = super::TELEPORT_PRESETS.len();
    match previous {
        Some(prev) if count > 1 => {
            let i = (draw % (count - 1) as u64) as usize;
            i + usize::from(i >= prev)
        }
        _ => (draw % count as u64) as usize,
    }
}

fn draw_surprise() {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;

    let draw = RandomState::new().hash_one(());
    SURPRISE_PRESET.set(Some(surprise_index(SURPRISE_PRESET.get(), draw)));
}

fn rows(page: Page) -> Vec<(Action, String)> {
    use Action::*;

    let label = |action, text: &str| (action, text.to_string());
    if page == Page::Main {
        let mut root = vec![
            label(Game, "Game  ›"),
            label(Graphics, "Graphics  ›"),
            label(Performance, "Performance  ›"),
            label(Dev, "Dev  ›"),
            label(Controls, "Controls  ›"),
        ];
        if cash::supported() || gameplay_menu::player_available() {
            root.push(label(Player, "Player  ›"));
        }
        return root;
    }

    if matches!(page, Page::Controls | Page::OnFoot | Page::Vehicle | Page::Binding) {
        return controls::rows(page);
    }
    let s = super::Settings::now();
    match page {
        Page::DriveTimer => drive_timer::rows(),
        Page::Game => {
            let mut rows = vec![label(TeleportMenu, "Teleport  ›")];
            rows.push(label(Cap, if !super::cap_live() {
                "Frame cap  ·  As launched (locked)"
            } else if s.cap30 {
                "Frame cap  ·  30 FPS"
            } else {
                "Frame cap  ·  As launched"
            }));
            let clock = super::shown("time_of_day").then(|| {
                super::clock::time().map_or("—".into(), |(h, m, _)| format!("{h:02}:{m:02}"))
            });
            let speed = super::shown("time_scale").then(|| {
                super::clock::scale().map_or("—".into(), |v| format!("{v:.2}"))
            });
            rows.extend(time_rows(clock.as_deref(), speed.as_deref()));
            rows.push(label(Garage, "Vehicles  ›"));
            rows.push(label(World, "World  ›"));
            rows.push(label(DriveTimer, "Drive timer  ›"));
            rows
        }
        Page::Player if cash::supported() => vec![
            label(WalletCommand(cash::Command::Read), "Read cash balance"),
            label(WalletCommand(cash::Command::Grant(1_000)), "Add $1,000"),
            label(WalletCommand(cash::Command::Grant(10_000)), "Add $10,000"),
            label(PasteWalletAmount, "Add whole-dollar amount from clipboard"),
            label(PlayerOptions, "Vitals and wanted level  ›"),
            label(Weapons, "Weapons  ›"),
        ],
        Page::Player => vec![
            label(WalletUnavailable, "Wallet unavailable for this launch"),
            label(PlayerOptions, "Vitals and wanted level  ›"),
            label(Weapons, "Weapons  ›"),
        ],
        Page::PlayerOptions => gameplay_menu::player_rows(),
        Page::Weapons => gameplay_menu::weapons_rows(),
        Page::Garage => gameplay_menu::vehicles_rows(),
        Page::StockSpawn => gameplay_menu::stock_spawn_rows(),
        Page::Teleport => {
            let mut rows = Vec::new();
            let pos_label = match victory_core::teleport::live_pos() {
                Some((x, y, z)) => format!("Pos ({x:.1}, {y:.1}, {z:.1})  ·  Save waypoint & copy"),
                None if victory_core::teleport::is_hooked() => "Position unavailable  ·  Enter world first".into(),
                None => "Teleport inactive  ·  Needs VICTORY_CONTROL_WRITE=1".into(),
            };
            rows.push((CopyPosition, pos_label));
            if let Some((wx, wy, wz)) = victory_core::teleport::saved_waypoint() {
                rows.push((
                    TeleportWaypoint,
                    format!("Teleport to waypoint  ·  ({wx:.1}, {wy:.1}, {wz:.1})"),
                ));
            }
            rows.push(label(TeleportClipboard, "Teleport to clipboard coords (x, y[, z])"));
            rows.push(label(SurpriseDestination, "Surprise destination  ›"));
            rows.push((MapWaypoint, waypoint::label()));
            rows.push(label(SavedSpots, "Saved spots  ›"));
            for (i, &(_, title, _, _, _)) in super::TELEPORT_PRESETS.iter().enumerate() {
                rows.push((TeleportPreset(i), title.to_string()));
            }
            rows.extend([
                (TeleportNudge(0, 50, 0), "Nudge  ·  +50 m North (+Y)".into()),
                (TeleportNudge(0, -50, 0), "Nudge  ·  −50 m South (−Y)".into()),
                (TeleportNudge(50, 0, 0), "Nudge  ·  +50 m East (+X)".into()),
                (TeleportNudge(-50, 0, 0), "Nudge  ·  −50 m West (−X)".into()),
                (TeleportNudge(0, 0, 25), "Nudge  ·  +25 m Up (+Z)".into()),
            ]);
            rows
        }
        Page::Presets => vec![
            label(Quality, "Quality  ·  Frame generation off"),
            label(Smooth, "Smooth  ·  Frame generation 2×"),
            label(Rt, "RT  ·  Relaunch with the rt argument"),
        ],
        Page::SavedSpots => spots::rows(),
        Page::World => gameplay_menu::world_rows(),
        Page::Weather => gameplay_menu::weather_rows(),
        Page::Graphics => vec![
            label(Presets, "Presets  ›"),
            (Ambient, format!("Ambient stand-in  ·  {}", crate::ambient::live_text())),
            (Framegen, format!("Frame generation  ·  {}", crate::streamline::live_text())),
            (DlssMode, format!("DLSS mode  ·  {}", crate::streamline::dlss_mode_text())),
            (Reflection, format!("Reflection misses  ·  {}", crate::reflection::live_text())),
            (NoHit, format!("Ray node tests return no hit  ·  {}", state(s.no_hit))),
            (Cascade, format!("Skip alpha cascade shadows  ·  {}", state(s.cascade_skip))),
            (Water, format!("Black water in-scatter (s1+80)  ·  {}", state(s.water_null))),
            (Scatter, format!("Black transmission in-scatter (s1+40)  ·  {}", state(s.scatter_null))),
        ],
        Page::Performance => vec![
            label(AdvancedPerformance, "Advanced (testing only)  ›"),
            label(PerfWarning, "Experimental switches can cause glitches or crashes."),
        ],
        Page::AdvancedPerformance => {
            let mut rows = vec![
                (Lists, format!("Lists in the air  ·  {}", s.lists)),
                (Tells, format!("Guards notify texture pass  ·  {}", state(s.tells))),
                (Waits, format!("Refresh waits for other writers  ·  {}", state(s.waits_writers))),
                (Batch, format!("Indirect batch  ·  {}", crate::draw::live_batches_text())),
                (Window, format!("Indirect window  ·  {}", crate::draw::live_windows_text())),
            ];
            rows.extend(crate::perf::ALL.iter().enumerate().map(|(i, live)| {
                let name = live.what.rsplit_once(" (").map_or(live.what, |(name, _)| name);
                (Perf(i), format!("{name}  ·  {}", live.text()))
            }));
            rows
        }
        Page::SurpriseDestination => {
            let mut rows = Vec::new();
            if let Some(i) = SURPRISE_PRESET.get() {
                let (_, title, _, _, _) = super::TELEPORT_PRESETS[i];
                rows.push((TeleportPreset(i), format!("Teleport to {title}")));
            }
            rows.push(label(DrawAnother, "Pick another destination"));
            rows
        }
        Page::Dev => vec![
            (Pause, format!("Pause frame stats in the log  ·  {}", state(s.log_paused))),
            if super::capture_on() {
                label(Dump, "Dump next frame")
            } else {
                label(Unavailable, "Dump next frame  ·  Capture is off")
            },
            label(CopyStats, "Copy live stats to clipboard"),
            (FrameOverlay, format!("Frame-time overlay  ·  {}", state(frame_overlay::enabled()))),
            label(Save, "Export launcher settings"),
        ],
        Page::Main | Page::Controls | Page::OnFoot | Page::Vehicle | Page::Binding => unreachable!(),
    }
}

fn item(hwnd: HWND, id: usize) -> HWND {
    // SAFETY: a query of a child of our window.
    unsafe { GetDlgItem(hwnd, id as i32) }
}

fn set_text(hwnd: HWND, id: usize, text: &str) {
    let text = wide(text);
    // SAFETY: a child of our window and terminated UTF-16.
    unsafe { SetWindowTextW(item(hwnd, id), text.as_ptr()) };
}

fn status(hwnd: HWND, text: &str) {
    set_text(hwnd, ID_STATUS, text);
    if frame::active() || cfg!(test) {
        panel::say(text);
    }
    frame_view::publish(hwnd);
}

fn row_text(list: HWND, index: usize) -> Vec<u16> {
    // SAFETY: this list stores strings; the buffer includes the terminator.
    unsafe {
        let len = SendMessageW(list, LB_GETTEXTLEN, index, 0);
        if len < 0 {
            return vec![0];
        }
        let mut text = vec![0; len as usize + 1];
        SendMessageW(list, LB_GETTEXT, index, text.as_mut_ptr() as LPARAM);
        text
    }
}

fn refresh(hwnd: HWND, reset: bool) {
    if frame::active() {
        return frame_view::publish(hwnd);
    }
    refresh_list(hwnd, reset);
}

fn refresh_list(hwnd: HWND, reset: bool) {
    let list = item(hwnd, ID_ROWS);
    let labels: Vec<_> = rows(Page::current(hwnd)).into_iter().map(|(_, label)| wide(&label)).collect();
    // SAFETY: all messages target our list, and LB_ADDSTRING copies each string.
    unsafe {
        let count = SendMessageW(list, LB_GETCOUNT, 0, 0);
        if !reset && count == labels.len() as isize && labels.iter().enumerate().all(|(i, label)| *label == row_text(list, i)) {
            return;
        }
        let selected = if reset { 0 } else { SendMessageW(list, LB_GETCURSEL, 0, 0).max(0) as usize };
        let top = if reset { 0 } else { SendMessageW(list, LB_GETTOPINDEX, 0, 0) as usize };
        SendMessageW(list, WM_SETREDRAW, 0, 0);
        SendMessageW(list, LB_RESETCONTENT, 0, 0);
        for label in &labels {
            SendMessageW(list, LB_ADDSTRING, 0, label.as_ptr() as LPARAM);
        }
        SendMessageW(list, LB_SETCURSEL, selected.min(labels.len() - 1), 0);
        SendMessageW(list, LB_SETTOPINDEX, top.min(labels.len() - 1), 0);
        SendMessageW(list, WM_SETREDRAW, 1, 0);
        InvalidateRect(list, std::ptr::null(), 1);
    }
}

fn open_page(hwnd: HWND, page: Page) {
    // SAFETY: the menu owns this window and reserves its user data for the page.
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, page as isize) };
    set_text(hwnd, ID_TITLE, page.title());
    refresh(hwnd, true);
    status(hwnd, "");
}

fn copy_text(hwnd: HWND, text: &str) -> Result<(), String> {
    let text = wide(text);
    // SAFETY: the movable block is sized for the NUL-terminated UTF-16 text.
    // Clipboard ownership transfers only after SetClipboardData succeeds.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(text.as_slice()));
        if memory.is_null() {
            return Err("Could not allocate clipboard data.".into());
        }
        let dest = GlobalLock(memory).cast::<u16>();
        if dest.is_null() {
            GlobalFree(memory);
            return Err("Could not prepare clipboard data.".into());
        }
        std::ptr::copy_nonoverlapping(text.as_ptr(), dest, text.len());
        GlobalUnlock(memory);
        if OpenClipboard(hwnd) == 0 {
            GlobalFree(memory);
            return Err("The clipboard is busy. Try again.".into());
        }
        let copied = EmptyClipboard() != 0 && !SetClipboardData(u32::from(CF_UNICODETEXT), memory).is_null();
        CloseClipboard();
        if !copied {
            GlobalFree(memory);
            return Err("Could not copy stats to the clipboard.".into());
        }
        Ok(())
    }
}

fn read_clipboard_text(hwnd: HWND) -> Result<String, String> {
    // SAFETY: reads CF_UNICODETEXT under an open clipboard handle and unlocks before closing.
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return Err("The clipboard is busy. Try again.".into());
        }
        let handle = GetClipboardData(u32::from(CF_UNICODETEXT));
        if handle.is_null() {
            CloseClipboard();
            return Err("Clipboard has no coordinates text.".into());
        }
        let max_u16 = GlobalSize(handle) / std::mem::size_of::<u16>();
        let ptr = GlobalLock(handle).cast::<u16>();
        if ptr.is_null() || max_u16 == 0 {
            if !ptr.is_null() {
                GlobalUnlock(handle);
            }
            CloseClipboard();
            return Err("Could not read clipboard text.".into());
        }
        let slice = std::slice::from_raw_parts(ptr, max_u16.min(1024));
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let text = String::from_utf16_lossy(&slice[..len]);
        GlobalUnlock(handle);
        CloseClipboard();
        Ok(text)
    }
}

fn wallet_request(command: cash::Command) -> Result<String, String> {
    let reply = cash::queue(command)?;
    match reply.recv_timeout(std::time::Duration::from_millis(350)) {
        Ok(Ok(cash::Reply::Balance(current))) => {
            Ok(format!("Wallet cash: ${current} / ${}", cash::WALLET_LIMIT))
        }
        Ok(Ok(cash::Reply::Full(current))) => {
            Ok(format!("Wallet full (${current}). Spend or deposit cash first."))
        }
        Ok(Ok(cash::Reply::Submitted { previous, amount, .. })) => {
            Ok(format!("Queued +${amount}. Wallet before grant: ${previous}."))
        }
        Ok(Err(error)) => Err(error),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Ok("Request queued for the next game tick.".into())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("The wallet request did not complete.".into())
        }
    }
}

fn activate(hwnd: HWND) {
    // SAFETY: this message queries the selected row in our list.
    let index = unsafe { SendMessageW(item(hwnd, ID_ROWS), LB_GETCURSEL, 0, 0) };
    let Some(&(action, _)) = rows(Page::current(hwnd)).get(index as usize) else { return };
    run_action(hwnd, action);
}

/// What a row does.
fn run_action(hwnd: HWND, action: Action) {
    use super::{Change, apply, next_choice, parse_change};
    use Action::*;

    let result = match action {
        Game => return open_page(hwnd, Page::Game),
        Controls => return open_page(hwnd, Page::Controls),
        Layout(_) | SelectBinding(_) | BindKey(_) | ResetBindings | SaveControls
        | Mouse(_) | ControlsDisabled => return controls::activate(hwnd, action),
        Graphics => return open_page(hwnd, Page::Graphics),
        Presets => {
            open_page(hwnd, Page::Presets);
            return status(hwnd, "For Smooth, a 30 FPS cap in NVIDIA Control Panel helps even out pacing.");
        }
        Quality if !crate::streamline::framegen_live() => {
            return status(hwnd, "Frame generation is off for this launch.");
        }
        Quality => apply(Change::Framegen(0)),
        Smooth => apply(Change::Framegen(2)).inspect(|()| {
            status(hwnd, "A 30 FPS cap in NVIDIA Control Panel helps even out pacing.");
        }),
        Rt => return status(hwnd, "Relaunch with the rt launcher argument to enable ray tracing."),
        Performance => return open_page(hwnd, Page::Performance),
        AdvancedPerformance => return open_page(hwnd, Page::AdvancedPerformance),
        PerfWarning => return,
        Dev => return open_page(hwnd, Page::Dev),
        TeleportMenu => return open_page(hwnd, Page::Teleport),
        CopyPosition => match victory_core::teleport::live_pos() {
            Some((x, y, z)) => {
                victory_core::teleport::set_saved_waypoint(x, y, z);
                let formatted = format!("{x:.2}, {y:.2}, {z:.2}");
                copy_text(hwnd, &formatted).map(|()| {
                    status(hwnd, &format!("Waypoint ({x:.1}, {y:.1}, {z:.1}) saved & copied."));
                })
            }
            None => Err("Current position is unavailable (enter the world first).".into()),
        },
        SurpriseDestination => {
            draw_surprise();
            return open_page(hwnd, Page::SurpriseDestination);
        }
        DrawAnother => {
            draw_surprise();
            status(hwnd, "");
            return refresh(hwnd, false);
        }
        TeleportWaypoint => match victory_core::teleport::saved_waypoint() {
            Some((x, y, z)) => super::trigger_teleport(x, y, Some(z)).map(|(tx, ty, tz)| {
                status(hwnd, &format!("Teleported to waypoint ({tx:.1}, {ty:.1}, {tz:.1})."));
            }),
            None => Err("No saved waypoint yet.".into()),
        },
        MapWaypoint => {
            let result = waypoint::position().and_then(|(x, y)| {
                super::trigger_teleport(x, y, None)
            });
            return spots::report_teleport(hwnd, result);
        }
        SavedSpots => return spots::open(hwnd),
        StoreSpot(slot) => return spots::save(hwnd, slot),
        LoadSpot(slot) => return spots::teleport(hwnd, slot),
        TeleportClipboard => read_clipboard_text(hwnd)
            .and_then(|text| super::parse_teleport_coords(&text))
            .and_then(|(x, y, z)| super::trigger_teleport(x, y, z))
            .map(|(tx, ty, tz)| {
                status(hwnd, &format!("Teleported to ({tx:.1}, {ty:.1}, {tz:.1})."));
            }),
        TeleportPreset(i) => match super::TELEPORT_PRESETS.get(i) {
            Some(&(_, _, x, y, z)) => super::trigger_teleport(x, y, z).map(|(tx, ty, tz)| {
                status(hwnd, &format!("Teleported to ({tx:.1}, {ty:.1}, {tz:.1})."));
            }),
            None => Err("Unknown teleport preset.".into()),
        },
        TeleportNudge(dx, dy, dz) => match victory_core::teleport::live_pos() {
            Some((x, y, z)) => {
                super::trigger_teleport(x + dx as f32, y + dy as f32, Some(z + dz as f32)).map(|(tx, ty, tz)| {
                    status(hwnd, &format!("Nudged to ({tx:.1}, {ty:.1}, {tz:.1})."));
                })
            }
            None => Err("Current position is unavailable (enter the world first).".into()),
        },
        DriveTimer => return open_page(hwnd, Page::DriveTimer),
        DriveClock | DriveLap | DriveReset => return drive_timer::activate(hwnd, action),
        DriveSummary => return,
        Cap if !super::cap_live() => return status(hwnd, "The frame cap can be changed after an uncapped launch."),
        Cap => apply(Change::Cap30(!super::Settings::now().cap30)),
        Earlier | Later => match super::clock::time() {
            Some((hour, _, _)) => apply(Change::Time((hour + if action == Earlier { 23 } else { 1 }) % 24, None)),
            None => Err("The game clock is unavailable.".into()),
        },
        SetHour(hour) => apply(Change::Time(hour, Some(0))),
        SetSpeed(percent) => apply(Change::Scale(f32::from(percent) / 100.0)),
        Scale => {
            let now = super::clock::scale().unwrap_or(1.0);
            let next = super::clock::SCALES.iter().copied().find(|&v| v > now + 1e-3).unwrap_or(super::clock::SCALES[0]);
            apply(Change::Scale(next))
        }
        Player => return open_page(hwnd, Page::Player),
        PlayerOptions => return open_page(hwnd, Page::PlayerOptions),
        Weapons => return open_page(hwnd, Page::Weapons),
        Garage => return open_page(hwnd, Page::Garage),
        StockSpawn => {
            open_page(hwnd, Page::StockSpawn);
            return status(hwnd, "Using a stock spawn marks the profile as having used cheats.");
        }
        WalletCommand(_) | PasteWalletAmount => {
            let command = if let WalletCommand(command) = action {
                Ok(command)
            } else {
                read_clipboard_text(hwnd).and_then(|text| text.trim().parse::<u32>()
                    .map(cash::Command::Grant)
                    .map_err(|_| "Copy a whole-dollar amount such as 2500.".into()))
            };
            let note = command.and_then(wallet_request).unwrap_or_else(|error| error);
            return status(hwnd, &note);
        }
        WalletUnavailable => return status(hwnd, "Wallet needs the supported build and VICTORY_CONTROL_WRITE=1."),
        World => return open_page(hwnd, Page::World),
        Weather => return open_page(hwnd, Page::Weather),
        Gameplay(command) => return gameplay_menu::execute(hwnd, command),
        GameplayUnavailable(reason) => return status(hwnd, reason),
        NoHit => apply(Change::NoHit(!super::Settings::now().no_hit)),
        Cascade => apply(Change::CascadeSkip(!super::Settings::now().cascade_skip)),
        Water => apply(Change::WaterNull(!super::Settings::now().water_null)),
        Scatter => apply(Change::ScatterNull(!super::Settings::now().scatter_null)),
        Tells => apply(Change::Tells(!super::Settings::now().tells)),
        Waits => apply(Change::WaitsWriters(!super::Settings::now().waits_writers)),
        Pause => apply(Change::Paused(!super::Settings::now().log_paused)),
        Lists => {
            let now = crate::host::late_most_asked();
            let next = super::LISTS
                .iter()
                .copied()
                .filter(|&n| super::lists_unlocked() || n <= super::LISTS_LOCKED_MAX)
                .find(|&n| n > now)
                .unwrap_or(super::LISTS[0]);
            apply(Change::Lists(next))
        }
        // Choices this launch refuses (3x on a card without it, a DLSS mode
        // that does not take the scene) are stepped over, with the first
        // refusal shown if none is taken.
        Framegen | DlssMode => {
            let (name, choices): (&str, &[&'static str]) = if matches!(action, Framegen) {
                ("framegen", &crate::streamline::LIVE_CHOICES)
            } else {
                ("dlss_mode", &crate::streamline::plan::DLSS_MODE_CHOICES)
            };
            let now = super::switch_value(name).unwrap_or_default();
            let at = super::choice_index(&now, choices).unwrap_or(choices.len() - 1);
            let mut first = None;
            (1..=choices.len())
                .map(|k| choices[(at + k) % choices.len()])
                .find_map(|c| match parse_change(name, c).and_then(apply) {
                    Ok(()) => Some(()),
                    Err(e) => {
                        first.get_or_insert(e);
                        None
                    }
                })
                .ok_or_else(|| first.unwrap_or_default())
        }
        Ambient | Reflection | Batch | Window => {
            let (name, choices): (&str, &[&'static str]) = match action {
                Ambient => ("ambient", &crate::ambient::CHOICES),
                Reflection => ("reflection_miss", &crate::reflection::LIVE_CHOICES),
                Batch => ("indirect_batch", &["launch", "0", "1", "2"]),
                _ => ("indirect_window", &["launch", "0", "1"]),
            };
            parse_change(name, next_choice(name, choices)).and_then(apply)
        }
        Perf(i) => {
            let live = crate::perf::ALL[i];
            parse_change(live.name, live.next()).and_then(apply)
        }
        Dump => apply(Change::DumpNext).inspect(|_| {
            #[cfg(feature = "diagnostics")]
            status(hwnd, &format!("Frame {} will be captured.", crate::capture::dump_asked()));
        }),
        FrameOverlay => frame_overlay::toggle(hwnd, super::game_window() as HWND),
        ShowPosition => {
            panel::toggle_position();
            frame_view::look(hwnd);
            Ok(())
        }
        CopyStats => copy_text(hwnd, &super::stats().text())
            .map(|()| status(hwnd, "Live stats copied to the clipboard.")),
        Save => super::save_settings()
            .map(|path| status(hwnd, &format!("Saved to {}", path.display())))
            .map_err(|error| format!("Settings export failed: {error}")),
        Unavailable => return status(hwnd, "Frame capture requires a diagnostics build and VICTORY_CAPTURE."),
    };
    if let Err(error) = result {
        status(hwnd, &error);
    } else if !matches!(
        action,
        Dump | CopyStats | Smooth
            | Save
            | CopyPosition
            | TeleportWaypoint
            | TeleportClipboard
            | TeleportPreset(_)
            | TeleportNudge(_, _, _)
    ) {
        status(hwnd, "Setting updated.");
    }
    refresh(hwnd, false);
}

fn f8_pressed(hwnd: HWND, game: HWND) -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: plain queries.
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F8)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let front = unsafe { GetForegroundWindow() };
    front == hwnd || (!game.is_null() && front == game)
}

fn anchor(hwnd: HWND, game: HWND) {
    // SAFETY: positioning our popup near the game's client origin. The monitor
    // work area keeps it visible if the game is close to a screen edge.
    unsafe {
        let mut origin = POINT::default();
        if ClientToScreen(game, &mut origin) == 0 {
            return;
        }
        let monitor = MonitorFromWindow(game, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return;
        }
        let area = info.rcWork;
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return;
        }
        let x = (origin.x + 28).clamp(area.left, (area.right - (rect.right - rect.left)).max(area.left));
        let y = (origin.y + 36).clamp(area.top, (area.bottom - (rect.bottom - rect.top)).max(area.top));
        if (rect.left, rect.top) != (x, y) {
            SetWindowPos(hwnd, null_mut(), x, y, 0, 0, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE);
        }
    }
}

fn hide(hwnd: HWND, game: HWND) {
    controls::cancel(hwnd);
    // SAFETY: hide our own window and restore focus when it was in front.
    unsafe {
        let restore = GetForegroundWindow() == hwnd;
        ShowWindow(hwnd, SW_HIDE);
        if restore && !game.is_null() {
            SetForegroundWindow(game);
        }
    }
}

fn attach(hwnd: HWND, game: HWND) -> bool {
    // SAFETY: GWLP_HWNDPARENT sets the owner of our popup, which keeps its own
    // input and message loop. The render host publishes the title HWND.
    unsafe {
        if game.is_null() || IsWindow(game) == 0 {
            return false;
        }
        if GetWindow(hwnd, GW_OWNER) != game {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, game as isize);
        }
        GetWindow(hwnd, GW_OWNER) == game
    }
}

fn toggle(hwnd: HWND, game: HWND) {
    // SAFETY: the menu owns this popup and the render host publishes the game HWND.
    unsafe {
        if IsWindowVisible(hwnd) != 0 {
            hide(hwnd, game);
        } else if attach(hwnd, game) {
            anchor(hwnd, game);
            refresh(hwnd, false);
            set_text(hwnd, ID_STATS, &super::stats().text());
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            SetFocus(item(hwnd, ID_ROWS));
        }
    }
}

/// Esc, Backspace on the first page, the window's close: hidden; with the
/// overlay, interactive ends (back to passive if it came from there).
fn close(hwnd: HWND, game: HWND) {
    if overlay() {
        set_mode(hwnd, game, MODE.get().close());
    } else {
        hide(hwnd, game);
    }
}

/// The overlay's mode: shown or hidden without ever being activated, clicks
/// through it unless interactive, and said to the title's input
/// (`input::publish`), which takes or hands back the title's input.
fn set_mode(hwnd: HWND, game: HWND, mode: Mode) {
    let was = MODE.get();
    if was == mode {
        return;
    }
    if frame::active() {
        return set_mode_in_frame(hwnd, was, mode);
    }
    if mode.shown() && !was.shown() {
        if !attach(hwnd, game) {
            return;
        }
        anchor(hwnd, game);
        refresh(hwnd, false);
        set_text(hwnd, ID_STATS, &super::stats().text());
    }
    if was.interactive() && !mode.interactive() {
        controls::cancel(hwnd);
    }
    MODE.set(mode);
    // SAFETY: our own window's style and visibility; nothing here activates it.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let ex = if mode.interactive() { ex & !WS_EX_TRANSPARENT } else { ex | WS_EX_TRANSPARENT };
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize);
        if mode.shown() {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetWindowPos(
                hwnd, null_mut(), 0, 0, 0, 0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        } else {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
    input::publish(KIND.get(), mode);
    let said = match mode {
        Mode::Hidden => "mod menu hidden",
        Mode::Passive => "mod menu passive: shown, the title keeps every input",
        Mode::Interactive { .. } => "mod menu interactive: it takes the pointer, keys and pad; the title's input at rest",
    };
    tracing::info!(from = was.name(), "{said}");
}

/// `set_mode` with the menu drawn in the frame (`VICTORY_MENU_FRAME=1`): no
/// window is shown, moved or made see-through; the mode goes to the title's
/// input (`input::publish`) and to the presenter (`frame::set_mode`), with
/// the picture to draw.
fn set_mode_in_frame(hwnd: HWND, was: Mode, mode: Mode) {
    if was.interactive() && !mode.interactive() {
        controls::cancel(hwnd);
    }
    MODE.set(mode);
    input::publish(KIND.get(), mode);
    if mode.shown() {
        frame_view::look(hwnd);
    }
    // (The picture first: the presenter never draws the one of the old mode.)
    frame_view::publish(hwnd);
    frame::set_mode(mode);
    let said = match mode {
        Mode::Hidden => "mod menu hidden (drawn in the frame)",
        Mode::Passive => "mod menu passive: drawn in the frame, the title keeps every input",
        Mode::Interactive { .. } => "mod menu interactive: drawn in the frame; the title's input at rest",
    };
    tracing::info!(from = was.name(), "{said}");
}

/// A key's press since the last look.
fn pressed(vk: u16, was: &AtomicBool) -> bool {
    // SAFETY: plain query.
    let down = unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
    !was.swap(down, Ordering::Relaxed) && down
}

/// The overlay's own keys on the key timer: F8 interactive, F6 passive,
/// while one of our windows is in front.
fn overlay_hotkeys(hwnd: HWND, game: HWND) {
    static F8_DOWN: AtomicBool = AtomicBool::new(false);
    static F6_DOWN: AtomicBool = AtomicBool::new(false);
    // SAFETY: plain query.
    let front = unsafe { GetForegroundWindow() };
    if front == hwnd && !game.is_null() {
        // Never the foreground; if anything made it so, the title's window
        // gets it back.
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!("mod menu: its window was in front; the title's window gets the foreground back");
        }
        // SAFETY: the published game window.
        unsafe { SetForegroundWindow(game) };
    }
    let (f8, f6) = (pressed(VK_F8, &F8_DOWN), pressed(VK_F6, &F6_DOWN));
    if front != hwnd && (game.is_null() || front != game) {
        return;
    }
    if f8 {
        set_mode(hwnd, game, MODE.get().f8());
    } else if f6 && frame::active() {
        f6_in_frame(hwnd, game);
    } else if f6 {
        set_mode(hwnd, game, MODE.get().f6());
    }
}

/// F6 with the menu drawn in the frame: off, the full plate, the minimal
/// one, off. From the interactive panel: the plate as last chosen (the full
/// one if none), the input handed back. The plate's mode is kept.
fn f6_in_frame(hwnd: HWND, game: HWND) {
    let next = panel::STATE.with_borrow_mut(|s| {
        let next = match MODE.get() {
            Mode::Interactive { .. } if s.kept.hud != hud::HudMode::Off => s.kept.hud,
            Mode::Interactive { .. } | Mode::Hidden => hud::HudMode::Full,
            Mode::Passive => s.kept.hud.next(),
        };
        s.kept.hud = next;
        next
    });
    panel::store();
    let mode = if next == hud::HudMode::Off { Mode::Hidden } else { Mode::Passive };
    if MODE.get() == mode {
        frame_view::publish(hwnd);
        tracing::info!(plate = next.name(), "mod menu passive: the plate's mode");
    } else {
        set_mode(hwnd, game, mode);
    }
}

/// A key for the interactive overlay (`input::KEY_MESSAGE`), taken as the
/// focused list took it before: a prompt first, then the rows.
fn on_key(hwnd: HWND, vk: u16) {
    on_key_from(hwnd, vk, false);
}

/// `on_key` with the source the input poll named (`pad`: a pad's button).
fn on_key_from(hwnd: HWND, vk: u16, pad: bool) {
    if frame::active() {
        return on_key_in_frame(hwnd, vk, pad);
    }
    if controls::key(hwnd, vk) {
        return;
    }
    match vk {
        VK_RETURN | VK_RIGHT => activate(hwnd),
        VK_BACK | VK_LEFT => back(hwnd),
        VK_ESCAPE => close(hwnd, super::game_window() as HWND),
        VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT | VK_HOME | VK_END => {
            // SAFETY: the list's own key handling, on its thread.
            unsafe { SendMessageW(item(hwnd, ID_ROWS), WM_KEYDOWN, usize::from(vk), 0) };
        }
        _ => {}
    }
}

/// The same with the menu drawn in the frame: the panel's own keys. `pad`:
/// the key came from a pad's button (for the hints, and for Backspace in the
/// search), as the input poll saw it when the key went down.
fn on_key_in_frame(hwnd: HWND, vk: u16, pad: bool) {
    // SAFETY: plain query.
    let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT)) } < 0;
    if panel::key(hwnd, vk, pad, shift) {
        frame_view::publish(hwnd);
    } else {
        close(hwnd, super::game_window() as HWND);
    }
}

/// A click on the overlay's list, taken here: the list's own handling of a
/// click takes the keyboard focus, and with it the foreground.
fn click_row(hwnd: HWND, at: LPARAM, double: bool) {
    let list = item(hwnd, ID_ROWS);
    // SAFETY: messages to our own list; `at` is the click's client point.
    unsafe {
        let hit = SendMessageW(list, LB_ITEMFROMPOINT, 0, at) as usize;
        if (hit >> 16) & 0xffff != 0 {
            return;
        }
        SendMessageW(list, LB_SETCURSEL, hit & 0xffff, 0);
    }
    if double {
        activate(hwnd);
    }
}

fn paint_row(draw: &DRAWITEMSTRUCT) {
    // SAFETY: the list supplies a valid HDC and rectangle for this callback.
    unsafe {
        let selected = draw.itemState & ODS_SELECTED != 0;
        let brush = GetStockObject(DC_BRUSH);
        SetDCBrushColor(draw.hDC, if selected { ACCENT } else { PANEL });
        FillRect(draw.hDC, &draw.rcItem, brush);
        if draw.itemID == u32::MAX {
            return;
        }
        let text = row_text(draw.hwndItem, draw.itemID as usize);
        let mut rect = draw.rcItem;
        rect.left += 12;
        rect.right -= 8;
        let font = SelectObject(draw.hDC, GetStockObject(DEFAULT_GUI_FONT));
        let disabled = text.len() > "Unavailable".len()
            && "Unavailable".encode_utf16().zip(&text).all(|(a, &b)| a == b);
        SetTextColor(draw.hDC, if disabled { MUTED } else { TEXT });
        SetBkMode(draw.hDC, TRANSPARENT as i32);
        DrawTextW(draw.hDC, text.as_ptr(), -1, &mut rect, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
        SelectObject(draw.hDC, font);
    }
}

unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let game = super::game_window() as HWND;
    match msg {
        WM_TIMER if wparam == TIMER_KEY => {
            if overlay() {
                overlay_hotkeys(hwnd, game);
            } else if f8_pressed(hwnd, game) {
                toggle(hwnd, game);
            }
            0
        }
        input::KEY_MESSAGE => {
            if overlay() && MODE.get().interactive() {
                on_key_from(hwnd, wparam as u16, lparam != 0);
            }
            0
        }
        WM_MOUSEACTIVATE if overlay() => MA_NOACTIVATE as LRESULT,
        WM_TIMER if wparam == TIMER_STATS && frame::active() => {
            // Never visible: the picture is the presenter's.
            if MODE.get().shown() {
                panel::tick();
                frame_view::look(hwnd);
                frame_view::publish(hwnd);
            }
            0
        }
        WM_TIMER if wparam == TIMER_STATS => {
            // SAFETY: a query of our window.
            if unsafe { IsWindowVisible(hwnd) } != 0 {
                anchor(hwnd, game);
                set_text(hwnd, ID_STATS, &super::stats().text());
                refresh(hwnd, false);
            }
            0
        }
        WM_TIMER if wparam == frame_overlay::TIMER => {
            frame_overlay::update(hwnd, game);
            0
        }
        WM_MEASUREITEM if wparam == ID_ROWS => {
            // SAFETY: WM_MEASUREITEM provides a writable MEASUREITEMSTRUCT.
            unsafe { (*(lparam as *mut MEASUREITEMSTRUCT)).itemHeight = ROW_HEIGHT };
            1
        }
        WM_DRAWITEM if wparam == ID_ROWS => {
            // SAFETY: WM_DRAWITEM provides a valid DRAWITEMSTRUCT.
            paint_row(unsafe { &*(lparam as *const DRAWITEMSTRUCT) });
            1
        }
        WM_ERASEBKGND | WM_CTLCOLORSTATIC | WM_CTLCOLORLISTBOX => {
            // SAFETY: these messages supply a valid HDC and their control HWND.
            unsafe {
                let dc = wparam as HDC;
                let header = msg == WM_CTLCOLORSTATIC && lparam as HWND == item(hwnd, ID_TITLE);
                let color = if header { ACCENT } else if msg == WM_CTLCOLORLISTBOX { PANEL } else { BACKGROUND };
                let brush = GetStockObject(DC_BRUSH);
                SetDCBrushColor(dc, color);
                if msg == WM_ERASEBKGND {
                    let mut rect = RECT::default();
                    GetClientRect(hwnd, &mut rect);
                    FillRect(dc, &rect, brush);
                    1
                } else {
                    SetBkColor(dc, color);
                    SetTextColor(dc, if header { TEXT } else { MUTED });
                    brush as LRESULT
                }
            }
        }
        WM_COMMAND if wparam & 0xffff == ID_ROWS && (wparam >> 16) as u32 == LBN_DBLCLK => {
            activate(hwnd);
            0
        }
        WM_ACTIVATE if wparam & 0xffff == WA_INACTIVE as usize => {
            controls::cancel(hwnd);
            0
        }
        WM_CLOSE => {
            close(hwnd, game);
            0
        }
        WM_DESTROY => {
            frame_overlay::stop(hwnd);
            super::MENU_WINDOW.store(0, Ordering::Relaxed);
            // SAFETY: only the menu window uses this procedure on its thread.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: default processing for messages we do not handle.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn back(hwnd: HWND) {
    match Page::current(hwnd) {
        Page::Binding => return open_page(hwnd, controls::layout_page()),
        Page::OnFoot | Page::Vehicle => return open_page(hwnd, Page::Controls),
        _ => {}
    }
    let previous = Page::current(hwnd);
    if previous == Page::SurpriseDestination {
        return open_page(hwnd, Page::Teleport);
    }
    match previous {
        Page::DriveTimer => open_page(hwnd, Page::Game),
        Page::Main => close(hwnd, super::game_window() as HWND),
        Page::AdvancedPerformance => open_page(hwnd, Page::Performance),
        Page::SavedSpots => open_page(hwnd, Page::Teleport),
        Page::World | Page::Garage => open_page(hwnd, Page::Game),
        Page::StockSpawn => open_page(hwnd, Page::Garage),
        Page::Weather => open_page(hwnd, Page::World),
        Page::PlayerOptions | Page::Weapons => open_page(hwnd, Page::Player),
        Page::Teleport => {
            open_page(hwnd, Page::Game);
            // SAFETY: selects the Teleport entry at row 0 in Page::Game.
            unsafe { SendMessageW(item(hwnd, ID_ROWS), LB_SETCURSEL, 0, 0) };
        }
        Page::Presets => open_page(hwnd, Page::Graphics),
        _ => {
            open_page(hwnd, Page::Main);
            if previous == Page::Player {
                if let Some(row) = rows(Page::Main).iter().position(|&(action, _)| action == Action::Player) {
                    // SAFETY: this selects a verified row in the menu's list.
                    unsafe { SendMessageW(item(hwnd, ID_ROWS), LB_SETCURSEL, row, 0) };
                }
                return;
            }
            // SAFETY: select the category just visited in the root list.
            let row = if previous == Page::Controls { 4 } else { previous as usize - 1 };
            unsafe { SendMessageW(item(hwnd, ID_ROWS), LB_SETCURSEL, row, 0) };
        }
    }
}

fn create_window() -> HWND {
    create_window_as(input::kind())
}

/// The menu window, taking input as `kind` says (for this thread).
fn create_window_as(kind: Kind) -> HWND {
    KIND.set(kind);
    MODE.set(Mode::Hidden);
    // With the overlay: never activated, and see-through for clicks until
    // interactive (`set_mode`); layered, fully opaque, for that.
    let ex_style = match kind {
        Kind::Window => WS_EX_TOOLWINDOW,
        Kind::Overlay { .. } => WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
    };
    // SAFETY: our window class, terminated captions, and child controls on
    // this thread. The HWND remains hidden until the game opens it with F8.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide("VIctoryModMenu");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 && GetClassInfoW(instance, class.as_ptr(), &mut WNDCLASSW::default()) == 0 {
            return null_mut();
        }
        let title = wide("Hotline");
        let hwnd = CreateWindowExW(
            ex_style, class.as_ptr(), title.as_ptr(), WS_POPUP,
            0, 0, WIDTH, HEIGHT, null_mut(), null_mut(), instance, null_mut(),
        );
        if hwnd.is_null() {
            return hwnd;
        }
        if kind != Kind::Window {
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        }
        let child = |class: &str, style, y, height, id| {
            let made = CreateWindowExW(
                0, wide(class).as_ptr(), wide("").as_ptr(), WS_CHILD | WS_VISIBLE | style,
                10, y, WIDTH - 20, height, hwnd, id as HMENU, instance, null_mut(),
            );
            SendMessageW(made, WM_SETFONT, GetStockObject(DEFAULT_GUI_FONT) as WPARAM, 0);
            !made.is_null()
        };
        if !child("STATIC", SS_CENTER | SS_CENTERIMAGE, 10, 32, ID_TITLE) ||
            !child("STATIC", 0, 51, 86, ID_STATS) ||
            !child("LISTBOX", LBS_OWNERDRAWFIXED as u32 | LBS_HASSTRINGS as u32 | LBS_NOTIFY as u32 | WS_VSCROLL, 139, 260, ID_ROWS) ||
            !child("STATIC", 0, 403, 35, ID_STATUS) ||
            !child("STATIC", SS_CENTER, 441, 18, ID_HELP)
        {
            DestroyWindow(hwnd);
            return null_mut();
        }
        if kind == Kind::Window {
            set_text(hwnd, ID_HELP, "↑ ↓  Move     Enter  Select     Backspace  Back     F8  Close");
        } else {
            set_text(hwnd, ID_HELP, "↑ ↓  Move   Enter  Select   Backspace  Back   F8  Close   F6  Keep shown");
        }
        if !controls::make_editor(hwnd, instance) {
            DestroyWindow(hwnd);
            return null_mut();
        }
        open_page(hwnd, Page::Main);
        hwnd
    }
}

pub(super) fn run() {
    let hwnd = create_window();
    if hwnd.is_null() {
        tracing::warn!("mod menu: no window");
        return;
    }
    super::MENU_WINDOW.store(hwnd as usize, Ordering::Relaxed);
    if overlay() {
        input::publish(KIND.get(), Mode::Hidden);
        tracing::info!("mod menu: never takes the foreground (VICTORY_MENU_INPUT); F6 passive, F8 interactive");
    }
    if frame::asked() {
        if frame::active() {
            tracing::info!("mod menu: drawn inside the presented frame (VICTORY_MENU_FRAME=1); its window is never shown");
            panel::begin();
            // The plate as it was left.
            if panel::STATE.with_borrow(|s| s.kept.hud != hud::HudMode::Off) {
                set_mode(hwnd, super::game_window() as HWND, Mode::Passive);
            }
        } else {
            tracing::warn!("VICTORY_MENU_FRAME=1 needs VICTORY_MENU_INPUT=1 or 2; the menu stays its own window");
        }
    }
    // SAFETY: the menu thread owns the window, timers and message queue.
    unsafe {
        SetTimer(hwnd, TIMER_KEY, 35, None);
        SetTimer(hwnd, TIMER_STATS, 500, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if controls::message(hwnd, &msg) {
                continue;
            }
            if overlay() && msg.hwnd == item(hwnd, ID_ROWS) && matches!(msg.message, WM_LBUTTONDOWN | WM_LBUTTONDBLCLK) {
                click_row(hwnd, msg.lParam, msg.message == WM_LBUTTONDBLCLK);
                continue;
            }
            if msg.message == WM_KEYDOWN && (msg.hwnd == item(hwnd, ID_ROWS) || msg.hwnd == hwnd) {
                match msg.wParam as u16 {
                    VK_RETURN | VK_RIGHT => {
                        if msg.lParam & (1 << 30) == 0 { activate(hwnd) }
                        continue;
                    }
                    VK_BACK | VK_LEFT => {
                        if msg.lParam & (1 << 30) == 0 { back(hwnd) }
                        continue;
                    }
                    VK_ESCAPE => {
                        close(hwnd, super::game_window() as HWND);
                        continue;
                    }
                    _ => {}
                }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus};

    #[test]
    fn graphics_presets_offer_quality_smooth_and_relaunch_help() {
        assert_eq!(rows(Page::Graphics)[0].0, Action::Presets);
        let actions: Vec<_> = rows(Page::Presets).into_iter().map(|(action, _)| action).collect();
        assert_eq!(actions, [Action::Quality, Action::Smooth, Action::Rt]);
    }

    #[test]
    fn time_presets_follow_the_available_clock_and_speed_controls() {
        assert!(time_rows(None, None).is_empty());
        let actions = |clock, speed| {
            time_rows(clock, speed).into_iter().map(|(action, _)| action).collect::<Vec<_>>()
        };
        assert_eq!(
            actions(Some("19:41"), None),
            [Action::Earlier, Action::Later, Action::SetHour(6), Action::SetHour(12), Action::SetHour(18), Action::SetHour(22)],
        );
        assert_eq!(
            actions(None, Some("1.50")),
            [Action::Scale, Action::SetSpeed(50), Action::SetSpeed(100)],
        );
    }

    #[test]
    fn surprise_draw_can_choose_each_preset_except_the_previous_one() {
        let count = super::super::TELEPORT_PRESETS.len();
        for previous in 0..count {
            let mut picked: Vec<_> = (0..(count - 1) as u64)
                .map(|draw| surprise_index(Some(previous), draw))
                .collect();
            picked.sort_unstable();
            assert_eq!(picked, (0..count).filter(|&i| i != previous).collect::<Vec<_>>());
        }
    }

    #[test]
    fn the_native_menu_attaches_and_can_reach_the_dev_and_performance_rows() {
        // SAFETY: native windows and list messages are confined to this test thread.
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let game = CreateWindowExW(
                0, wide("STATIC").as_ptr(), wide("MOD8 test owner").as_ptr(), WS_OVERLAPPEDWINDOW,
                60, 60, 800, 640, null_mut(), null_mut(), instance, null_mut(),
            );
            assert!(!game.is_null());
            let hwnd = create_window();
            assert!(!hwnd.is_null());
            assert!(!attach(hwnd, null_mut()));
            assert!(attach(hwnd, game));
            assert_eq!(GetWindow(hwnd, GW_OWNER), game);
            assert_eq!(GetParent(hwnd), game);
            assert_eq!(IsWindowVisible(hwnd), 0);

            let list = item(hwnd, ID_ROWS);
            let count = || SendMessageW(list, LB_GETCOUNT, 0, 0) as usize;
            let select = |i| SendMessageW(list, LB_SETCURSEL, i, 0);
            let selected = || SendMessageW(list, LB_GETCURSEL, 0, 0);
            let double_click = || SendMessageW(
                hwnd, WM_COMMAND, ID_ROWS | ((LBN_DBLCLK as usize) << 16), list as LPARAM,
            );
            assert_eq!(count(), 5);
            assert_eq!(selected(), 0);
            select(4);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::Controls);
            back(hwnd);
            assert_eq!(selected(), 4);
            select(3);
            double_click();
            assert_eq!(Page::current(hwnd), Page::Dev);
            assert_eq!(count(), 5);
            assert_eq!(row_text(list, 2), wide("Copy live stats to clipboard"));
            assert_eq!(rows(Page::Dev)[2].0, Action::CopyStats);
            assert_eq!(row_text(list, 3), wide("Frame-time overlay  ·  Off"));
            assert_eq!(row_text(list, 4), wide("Export launcher settings"));
            back(hwnd);
            assert_eq!(Page::current(hwnd), Page::Main);
            assert_eq!(selected(), 3);

            select(2);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::Performance);
            assert_eq!(count(), 2);
            assert_eq!(rows(Page::Performance)[1].0, Action::PerfWarning);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::AdvancedPerformance);
            assert_eq!(count(), 5 + crate::perf::ALL.len());
            let last = count() - 1;
            assert_eq!(select(last), last as isize);
            assert!(SendMessageW(list, LB_GETTOPINDEX, 0, 0) > 0);
            refresh(hwnd, false);
            assert_eq!(selected(), last as isize);

            back(hwnd);
            assert_eq!(Page::current(hwnd), Page::Performance);
            back(hwnd);
            select(0);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::Game);
            assert_eq!(rows(Page::Game)[0].0, Action::TeleportMenu);
            select(0);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::Teleport);
            let wp = usize::from(victory_core::teleport::saved_waypoint().is_some());
            assert_eq!(count(), 5 + wp + super::super::TELEPORT_PRESETS.len() + 5);
            select(4 + wp);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::SavedSpots);
            back(hwnd);
            assert_eq!(Page::current(hwnd), Page::Teleport);
            select(2 + wp);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::SurpriseDestination);
            let first = rows(Page::SurpriseDestination)[0].0;
            assert!(matches!(first, Action::TeleportPreset(_)));
            select(1);
            activate(hwnd);
            let next = rows(Page::SurpriseDestination)[0].0;
            assert!(matches!(next, Action::TeleportPreset(_)));
            assert_ne!(first, next);
            back(hwnd);
            assert_eq!(Page::current(hwnd), Page::Teleport);
            back(hwnd);
            assert_eq!(Page::current(hwnd), Page::Game);
            select(count() - 1);
            activate(hwnd);
            assert_eq!(Page::current(hwnd), Page::DriveTimer);
            assert_eq!(rows(Page::DriveTimer)[0].0, Action::DriveClock);
            back(hwnd);
            assert_eq!(Page::current(hwnd), Page::Game);

            open_page(hwnd, Page::Player);
            assert_eq!(row_text(list, 0), wide("Wallet unavailable for this launch"));
            back(hwnd);
            assert_eq!(Page::current(hwnd), Page::Main);

            DestroyWindow(hwnd);
            DestroyWindow(game);
        }
    }

    /// `VICTORY_MENU_INPUT=1`: the window is never activated. Interactive
    /// (F8) shows it without the foreground or the keyboard and takes clicks;
    /// keys sent to it move and choose rows; passive (F6) lets clicks
    /// through; each mode is what the title's input reads.
    #[test]
    fn the_overlay_never_takes_the_foreground_and_runs_on_sent_keys() {
        // SAFETY: native windows and messages confined to this test thread.
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let game = CreateWindowExW(
                0, wide("STATIC").as_ptr(), wide("overlay test owner").as_ptr(), WS_OVERLAPPEDWINDOW,
                60, 60, 800, 640, null_mut(), null_mut(), instance, null_mut(),
            );
            assert!(!game.is_null());
            let hwnd = create_window_as(Kind::Overlay { tell: false });
            assert!(!hwnd.is_null());
            let ex = || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            assert_ne!(ex() & WS_EX_NOACTIVATE, 0);
            let list = item(hwnd, ID_ROWS);
            let selected = || SendMessageW(list, LB_GETCURSEL, 0, 0);
            let pump = || {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
            };

            // F8: interactive, shown, not active, no keyboard focus.
            set_mode(hwnd, game, MODE.get().f8());
            assert_eq!(MODE.get(), Mode::Interactive { from_passive: false });
            assert_ne!(IsWindowVisible(hwnd), 0);
            assert_ne!(GetActiveWindow(), hwnd);
            assert_ne!(GetFocus(), list);
            assert_eq!(ex() & WS_EX_TRANSPARENT, 0, "interactive takes clicks");
            assert_eq!(input::seen(), input::Seen::Interactive { tell: false });

            // Keys as the title's input poll sends them.
            assert_eq!(selected(), 0);
            PostMessageW(hwnd, input::KEY_MESSAGE, usize::from(VK_DOWN), 0);
            pump();
            assert_eq!(selected(), 1);
            on_key(hwnd, VK_UP);
            assert_eq!(selected(), 0);
            for _ in 0..3 {
                on_key(hwnd, VK_DOWN);
            }
            on_key(hwnd, VK_RETURN);
            assert_eq!(Page::current(hwnd), Page::Dev);
            on_key(hwnd, VK_BACK);
            assert_eq!(Page::current(hwnd), Page::Main);
            assert_ne!(GetActiveWindow(), hwnd);

            // F6: passive, still shown, clicks go through.
            set_mode(hwnd, game, MODE.get().f6());
            assert_eq!(MODE.get(), Mode::Passive);
            assert_ne!(IsWindowVisible(hwnd), 0);
            assert_ne!(ex() & WS_EX_TRANSPARENT, 0, "passive lets clicks through");
            assert_eq!(input::seen(), input::Seen::Passive);
            // Keys are the menu's only while interactive.
            let before = selected();
            PostMessageW(hwnd, input::KEY_MESSAGE, usize::from(VK_DOWN), 0);
            pump();
            assert_eq!(selected(), before);

            // F8 from passive, Backspace on the first page: passive again.
            set_mode(hwnd, game, MODE.get().f8());
            on_key(hwnd, VK_BACK);
            assert_eq!(MODE.get(), Mode::Passive);
            // F6 hides; F8 then Esc: hidden.
            set_mode(hwnd, game, MODE.get().f6());
            assert_eq!((MODE.get(), IsWindowVisible(hwnd)), (Mode::Hidden, 0));
            set_mode(hwnd, game, MODE.get().f8());
            on_key(hwnd, VK_ESCAPE);
            assert_eq!((MODE.get(), IsWindowVisible(hwnd)), (Mode::Hidden, 0));
            assert_eq!(input::seen(), input::Seen::Hidden);

            // No game window yet: nothing is shown.
            set_mode(hwnd, null_mut(), Mode::Hidden.f8());
            assert_eq!(MODE.get(), Mode::Hidden);

            DestroyWindow(hwnd);
            DestroyWindow(game);
        }
    }

    /// The old window is unchanged by the switch: made without it, it has
    /// none of the overlay's styles and the title's input reads `Window`.
    #[test]
    fn without_the_switch_the_window_is_as_before() {
        // SAFETY: a native window on this test thread.
        unsafe {
            let hwnd = create_window_as(Kind::Window);
            assert!(!hwnd.is_null());
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            assert_eq!(ex & (WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT), 0);
            assert!(!overlay());
            DestroyWindow(hwnd);
        }
        assert_eq!(input::seen_as(Kind::Window, Mode::Interactive { from_passive: false }), input::Seen::Window);
    }
}
