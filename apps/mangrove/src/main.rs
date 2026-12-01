//! The launcher window. Plain Win32: one fixed window that picks a
//! play-coolfox (Mangrove) or play-hotline (Hotline) Play launcher and its
//! words, starts it hidden in a job object,
//! and shows the run's result. Besides the game folder (which the .cmd takes
//! from the environment) it sets launch variables only through one settings
//! file: the hardware preset(s), thread counts from this CPU and the user's
//! my-settings.txt, merged (presets.rs), written to
//! `bvh-runs\launcher-applied-settings.txt` and passed by path in
//! `MANGROVE_SETTINGS_FILE`; each launcher applies it after its own defaults.
//!
//! The controls are the stock ones (edit, auto check boxes, auto radio
//! buttons, push buttons, statics, one list box), so focus, Tab, arrows and
//! Space behave as before; only their drawing is the window's own (look.rs):
//! buttons through NM_CUSTOMDRAW, statics and the list owner-drawn, the edit
//! through WM_CTLCOLOREDIT.
//!
//! `mangrove.exe --snapshot <file.bmp> [--snapshot-state ready|running|parts]
//! [--snapshot-dpi N] [--snapshot-preset auto|<id>]
//! [--snapshot-hw <card GB>,<RAM GB>,<cores>,<threads>[,<P cores>,<E cores>[,nvidia|amd|intel]]]`
//! renders the window (never shown), writes a 24-bit BMP and exits. `running`
//! shows the state right after PLAY (an empty job object stands in for the
//! game; nothing is started), `warming` the same after "Warm up first";
//! `parts` draws every button kind in its normal, hover, pressed, focus and
//! disabled states.
//!
//! Under the Runs line an amber note says when this cache has not yet made
//! the pipelines of the chosen lighting (prepared.rs reads the run folders),
//! with "Warm up first" (Warm-mangrove.cmd or Warm-hotline.cmd, same words) where the cache has a
//! pipeline book to warm up from.

#![windows_subsystem = "windows"]

mod hw;
mod look;

use look::{
    ACCENT, AMBER, BG, CARD, CARD_LINE, Canvas, FIELD, FIELD_LINE, FOOTER, FOOTER_LINE, Kind, Look, MUTED, OK, State,
    TEXT, TEXT_LINE, Text, cref, mix,
};
use mangrove::art::{self, Icon};
use mangrove::choices::{Choices, Console, Memory};
use mangrove::presets::{
    self, APPLIED_FILE, ENV_FILE, Hw, MAX_SHOWN, MY_SETTINGS, MY_SETTINGS_TEMPLATE, Merged, PRESETS_DIR, Pick,
    Presets, Setting, SettingsFile, Skip, Source,
};
use mangrove::flavor::{self, Flavor};
use mangrove::{cmdfile, prepared, runinfo, store};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, ClientToScreen, CreateSolidBrush, DT_NOPREFIX, DT_SINGLELINE, EndPaint, HBRUSH, HDC,
    InvalidateRect, PAINTSTRUCT, SRCCOPY, SetBkColor, SetTextColor,
};
use windows_sys::Win32::Storage::Xps::{PW_CLIENTONLY, PrintWindow};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemFree};
use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, NMCUSTOMDRAW, NMHDR,
    SetWindowTheme,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, GetDpiForSystem, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, IsWindowEnabled};
use windows_sys::Win32::UI::Shell::{BROWSEINFOW, SHBrowseForFolderW, SHGetPathFromIDListEx, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetDlgCtrlID, GetDlgItem, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, IDC_ARROW, IMAGE_ICON, IsDialogMessageW, KillTimer, LR_DEFAULTCOLOR,
    LoadCursorW, LoadImageW, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassExW, SM_CXICON, SM_CXSMICON,
    SM_CYICON, SM_CYSMICON, SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    TranslateMessage, WNDCLASSEXW,
};

// Window and control styles (winuser.h values).
const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_GROUP: u32 = 0x0002_0000;
const WS_CAPTION: u32 = 0x00C0_0000;
const WS_SYSMENU: u32 = 0x0008_0000;
const WS_MINIMIZEBOX: u32 = 0x0002_0000;
const WS_CLIPCHILDREN: u32 = 0x0200_0000;
const WS_VSCROLL: u32 = 0x0020_0000;
const LBS_NOTIFY: u32 = 0x0001;
const LBS_OWNERDRAWFIXED: u32 = 0x0010;
const LBS_HASSTRINGS: u32 = 0x0040;
const LBS_NOINTEGRALHEIGHT: u32 = 0x0100;
const LBS_NOSEL: u32 = 0x4000;
const WS_EX_CONTROLPARENT: u32 = 0x0001_0000;
const BS_PUSHBUTTON: u32 = 0;
const BS_DEFPUSHBUTTON: u32 = 1;
const BS_AUTOCHECKBOX: u32 = 3;
const BS_AUTORADIOBUTTON: u32 = 9;
const ES_AUTOHSCROLL: u32 = 0x80;
const SS_OWNERDRAW: u32 = 0x0D;
// Messages and notifications.
const WM_DESTROY: u32 = 0x0002;
const WM_ACTIVATE: u32 = 0x0006;
const WA_INACTIVE: usize = 0;
const WM_CTLCOLORLISTBOX: u32 = 0x0134;
const LB_ADDSTRING: u32 = 0x0180;
const LB_RESETCONTENT: u32 = 0x0184;
const LB_SETITEMHEIGHT: u32 = 0x01A0;
const LBN_SETFOCUS: u32 = 4;
const LBN_KILLFOCUS: u32 = 5;
const ODT_LISTBOX: u32 = 2;
const WM_PAINT: u32 = 0x000F;
const WM_CLOSE: u32 = 0x0010;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_DRAWITEM: u32 = 0x002B;
const WM_SETFONT: u32 = 0x0030;
const WM_NOTIFY: u32 = 0x004E;
const WM_COMMAND: u32 = 0x0111;
const WM_TIMER: u32 = 0x0113;
const WM_CHANGEUISTATE: u32 = 0x0127;
const WM_QUERYUISTATE: u32 = 0x0129;
const WM_CTLCOLOREDIT: u32 = 0x0133;
const WM_CTLCOLORBTN: u32 = 0x0135;
const WM_CTLCOLORSTATIC: u32 = 0x0138;
const WM_PRINT: u32 = 0x0317;
const WM_PRINTCLIENT: u32 = 0x0318;
const PRF_NONCLIENT: isize = 0x02;
const PRF_CLIENT: isize = 0x04;
const PRF_ERASEBKGND: isize = 0x08;
const PRF_CHILDREN: isize = 0x10;
const DM_GETDEFID: u32 = 0x0400;
const DC_HASDEFID: usize = 0x534B;
const WM_APP_DONE: u32 = 0x8000 + 1;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const BM_GETSTATE: u32 = 0x00F2;
const BST_PUSHED: usize = 0x0004;
const BST_HOT: usize = 0x0200;
const BN_CLICKED: u32 = 0;
const EN_SETFOCUS: u32 = 0x0100;
const EN_KILLFOCUS: u32 = 0x0200;
const EN_CHANGE: u32 = 0x0300;
const EM_SETCUEBANNER: u32 = 0x1501;
const NM_CUSTOMDRAW: u32 = (-12i32) as u32;
const CDDS_PREPAINT: u32 = 1;
const CDRF_SKIPDEFAULT: LRESULT = 4;
const CDIS_HOT: u32 = 0x40;
const ODT_STATIC: u32 = 5;
const UIS_INITIALIZE: usize = 3;
const UISF_HIDEFOCUS: usize = 1;
const UISF_HIDEACCEL: usize = 2;
const MB_OK: u32 = 0;
const MB_YESNO: u32 = 4;
const MB_ICONERROR: u32 = 0x10;
const MB_ICONWARNING: u32 = 0x30;
const IDYES: i32 = 6;
const SW_HIDE: i32 = 0;
const SW_SHOWNORMAL: i32 = 1;
const SW_MINIMIZE: i32 = 6;
const SW_SHOWNA: i32 = 8;
const SW_RESTORE: i32 = 9;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const GWLP_USERDATA: i32 = -21;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const COINIT_APARTMENTTHREADED: u32 = 2;
const BIF_RETURNONLYFSDIRS: u32 = 0x1;
const BIF_EDITBOX: u32 = 0x10;
const BIF_NEWDIALOGSTYLE: u32 = 0x40;
const ASFW_ANY: u32 = u32::MAX;
const TIMER_RUN: usize = 1;
// DWM window attributes (dwmapi.h); each one is skipped where Windows lacks it.
const DWMWA_DARK_OLD: u32 = 19;
const DWMWA_DARK: u32 = 20;
const DWMWA_CORNERS: u32 = 33;
const DWMWA_BORDER_COLOR: u32 = 34;
const DWMWA_CAPTION_COLOR: u32 = 35;
const DWMWCP_ROUND: i32 = 2;
/// Exit code TerminateJobObject gives the processes when Stop is pressed.
const STOPPED_CODE: u32 = 0x4D47;

// Control ids (1 and 2 are IDOK / IDCANCEL from IsDialogMessageW: unused).
const ID_GAME: i32 = 101;
const ID_BROWSE: i32 = 102;
const ID_FOUND: i32 = 103;
const ID_S: i32 = 104;
const ID_X: i32 = 105;
const ID_DLSS: i32 = 108;
const ID_FG: i32 = 109;
const ID_RT: i32 = 110;
const ID_UNCAP: i32 = 111;
const ID_30: i32 = 112;
const ID_FASTCOPY: i32 = 113;
const ID_RUNS: i32 = 114;
const ID_PROBLEM: i32 = 115;
const ID_STOP: i32 = 116;
const ID_PLAY: i32 = 117;
const ID_LAST: i32 = 118;
const ID_ERR: i32 = 119;
const ID_OPEN: i32 = 120;
/// This PC's line and the thread counts from its CPU.
const ID_PC: i32 = 123;
const ID_THREADS: i32 = 124;
/// Why the preset(s) apply; the settings list; skipped lines.
const ID_PICK: i32 = 125;
const ID_APPLIED: i32 = 126;
const ID_SKIPPED: i32 = 127;
const ID_EDIT_MY: i32 = 128;
const ID_OPEN_PRESETS: i32 = 129;
// Card titles and row labels (statics, so a screen reader reads them).
const ID_T_GAME: i32 = 130;
const ID_T_CONSOLE: i32 = 131;
const ID_T_PC: i32 = 132;
const ID_T_PICTURE: i32 = 133;
const ID_L_RATE: i32 = 134;
const ID_L_UPSCALE: i32 = 135;
const ID_L_CONSOLE: i32 = 136;
const ID_T_PRESET: i32 = 137;
const ID_T_APPLIED: i32 = 138;
/// "Warm up first", beside the note that this setup has made no pipelines yet.
const ID_WARM: i32 = 139;
const ID_MOTION_BLUR: i32 = 140;
const ID_BLUR_NOTE: i32 = 141;
/// "Experimental: skip large copy-back" (off by default).
const ID_EXP_COPY_BACK: i32 = 142;
const BLUR_STATUS: &str = "X tested. S: same shader, visuals untested.";
/// Preset rows (one radio group): Automatic, then one per listed preset file.
const ID_ROW0: i32 = 150;
const ID_ROW_LAST: i32 = ID_ROW0 + MAX_SHOWN as i32;

/// Frame generation needs these besides the interposer (Get-DLSS fetches them).
const FG_FILES: [&str; 3] = ["sl.interposer.dll", "sl.dlss_g.dll", "nvngx_dlssg.dll"];
const SETTINGS_FILE: &str = "launcher-settings.txt";

/// The picture switches' texts. The launchers copy everything back by
/// default; Fast copy (off by default) sends `fastcopy`; `rt` turns it off.
const RT_TEXT: &str = "Ray-traced lighting\nturns fast copy off";
const FASTCOPY_TEXT: &str = "Fast copy\nexperimental, faster, known to stretch faces";
const FASTCOPY_RT_TEXT: &str = "Fast copy\noff: ray-traced lighting keeps the safe copy";
const EXP_TEXT: &str = "Experimental: skip large copy-back\nfaster on the test PC, can flicker; off by default";
const EXP_RAM_TEXT: &str = "Experimental: skip large copy-back\noff: needs more than 16 GB of RAM";
const EXP_RT_TEXT: &str = "Experimental: skip large copy-back\noff: ray-traced lighting keeps the safe copy";
const EXP_FASTCOPY_TEXT: &str = "Experimental: skip large copy-back\noff: Fast copy is on; use one of the two";

// Layout in 96-dpi units: (x, y, w, h). The banner (art.rs) is the top
// BANNER_H; the cards start at TOP and sit over its faded lower edge. The
// height stays 658 (with the title bar it fits a 1080p screen at 150 %).
const CLIENT_W: i32 = 1056;
const CLIENT_H: i32 = 658;
const BANNER_H: i32 = 150;
const TOP: i32 = 110;
const CARD_GAME: (i32, i32, i32, i32) = (16, TOP, 688, 96);
const CARD_CONSOLE: (i32, i32, i32, i32) = (16, 216, 208, 108);
const CARD_PC: (i32, i32, i32, i32) = (236, 216, 468, 108);
const CARD_PICTURE: (i32, i32, i32, i32) = (16, 334, 688, 174);
const CARD_PRESET: (i32, i32, i32, i32) = (720, TOP, 320, 454);
const FIELD_BOX: (i32, i32, i32, i32) = (32, 142, 544, 32);
const DIVIDER: (i32, i32, i32, i32) = (392, 372, 1, 108);
const FOOTER_Y: i32 = 572;
/// The preset card's rows: first row's top, row pitch, row height.
const ROW_Y: i32 = TOP + 32;
const ROW_STEP: i32 = 28;
const ROW_H: i32 = 26;
/// Bottom of the settings list's frame (the skipped note and buttons below it).
const LIST_BOTTOM: i32 = 484;
/// PLAY's visible box and Stop's, in the footer.
const PLAY_BOX: (i32, i32, i32, i32) = (CLIENT_W - 16 - 150, FOOTER_Y + 19, 150, 48);
const STOP_BOX: (i32, i32, i32, i32) = (PLAY_BOX.0 - 22 - 92, PLAY_BOX.1, 92, 48);
/// "Open run folder" (a link) left of Stop.
const OPEN_BOX: (i32, i32, i32, i32) = (STOP_BOX.0 - 14 - 152, FOOTER_Y + 30, 152, 26);
/// Under the Runs line: why PLAY cannot run, or the pipeline note; "Warm up
/// first" at its right end while the note offers it (the text then narrows).
const PROBLEM_BOX: (i32, i32, i32, i32) = (16, CARD_PICTURE.1 + CARD_PICTURE.3 + 30, 688, 34);
const WARM_BOX: (i32, i32, i32, i32) = (PROBLEM_BOX.0 + PROBLEM_BOX.2 - 150, PROBLEM_BOX.1 + 2, 150, 30);

struct Running {
    /// A warm-up (Warm-mangrove.cmd), not a game.
    warm: bool,
    job: HANDLE,
    before: Vec<String>,
    suffix: String,
    line: String,
    /// The settings file as written at PLAY (copied into launcher.txt).
    settings: String,
    dir: Option<PathBuf>,
    stopped: bool,
}

/// What PLAY applies on top of the chosen .cmd, from the preset choice.
struct Effective {
    blur_warning: Option<&'static str>,
    /// Why the experimental option is off though chosen (rt, Fast copy), if so.
    exp_refused: Option<&'static str>,
    /// The experimental option is in effect.
    exp_on: bool,
    /// The presets applied, in order.
    ids: Vec<String>,
    memory: Memory,
    merged: Merged,
    skipped: Vec<Skip>,
    /// Picked ids with no file in presets\.
    missing: Vec<String>,
}

/// Fonts, brushes and the pill tracks, made once for the system DPI.
struct Ui {
    look: Look,
    /// Radio button id -> its whole pill track, in the button's own coordinates.
    segs: Vec<(i32, RECT)>,
    brush_bg: HBRUSH,
    brush_card: HBRUSH,
    brush_footer: HBRUSH,
    brush_field: HBRUSH,
}

struct App {
    hwnd: HWND,
    play: Option<PathBuf>,
    release: PathBuf,
    ui: Ui,
    hw: Hw,
    /// The preset(s) Automatic applies on this PC.
    auto: Pick,
    /// Preset ids of the rows after Automatic (fixed at start, in list order).
    rows: Vec<String>,
    /// Preset files beyond MAX_SHOWN (not listed).
    unlisted: usize,
    presets: RefCell<Presets>,
    /// my-settings.txt, if it exists.
    my: RefCell<Option<SettingsFile>>,
    /// The settings list's lines as shown (the list box draws from these).
    list_lines: RefCell<Vec<String>>,
    list_focus: Cell<bool>,
    /// The settings list's frame, 96-dpi units.
    list_box: (i32, i32, i32, i32),
    texts: RefCell<[Option<String>; 3]>,
    /// Fast copy as the user chose it (ray-traced lighting unticks the switch
    /// without changing this).
    fastcopy_user: Cell<bool>,
    /// The experimental option as the user set it (kept while rt or Fast copy greys it).
    exp_user: Cell<bool>,
    run: RefCell<Option<Running>>,
    last_run: RefCell<Option<PathBuf>>,
    /// Header chip: 0 ready, 1 not ready, 2 running.
    status: Cell<u8>,
    field_focus: Cell<bool>,
    field_on: Cell<bool>,
    /// The banner with its mark, name and version, drawn once per size.
    banner: RefCell<Option<(i32, i32, Vec<u32>)>>,
    /// PLAY's hover / pressed state as it last drew itself (its light around
    /// it is the window's to paint).
    play_look: Cell<(bool, bool)>,
    /// What the run folders say of the cache's pipelines (prepared.rs), with
    /// what it was read for: the cache folder and the run folders then.
    made: RefCell<Option<(PathBuf, String, bool, prepared::Made)>>,
    /// Whether "Warm up first" shows (the note beside it then narrows).
    warm_shown: Cell<bool>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn wide_os(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn item(hwnd: HWND, id: i32) -> HWND {
    unsafe { GetDlgItem(hwnd, id) }
}

fn window_text(h: HWND) -> String {
    let n = unsafe { GetWindowTextLengthW(h) }.max(0) as usize;
    let mut buf = vec![0u16; n + 1];
    let got = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..got.min(n)])
}

/// Unchanged text is left alone (no repaint, no EN_CHANGE).
fn set_text(hwnd: HWND, id: i32, s: &str) {
    if get_text(hwnd, id) == s {
        return;
    }
    let w = wide(s);
    unsafe { SetWindowTextW(item(hwnd, id), w.as_ptr()) };
}

fn get_text(hwnd: HWND, id: i32) -> String {
    window_text(item(hwnd, id))
}

fn checked(hwnd: HWND, id: i32) -> bool {
    unsafe { SendMessageW(item(hwnd, id), BM_GETCHECK, 0, 0) == 1 }
}

fn set_check(hwnd: HWND, id: i32, on: bool) {
    unsafe { SendMessageW(item(hwnd, id), BM_SETCHECK, on as usize, 0) };
}

fn enable(hwnd: HWND, id: i32, on: bool) {
    unsafe { EnableWindow(item(hwnd, id), on as i32) };
}

fn message(hwnd: HWND, text: &str, style: u32) -> i32 {
    let t = wide(text);
    let c = wide(&format!("{} {}", product(), release()));
    unsafe { MessageBoxW(hwnd, t.as_ptr(), c.as_ptr(), style) }
}

/// The window's name and release, and its launcher folder and warm-up file,
/// for the launcher family it found ([`find_play_dir`] decides).
fn product() -> &'static str {
    flavor::current().product()
}

fn release() -> &'static str {
    flavor::current().release()
}

fn warm_cmd() -> &'static str {
    flavor::current().warm_cmd()
}

fn play_dir() -> &'static str {
    flavor::current().play_dir()
}

/// `play-hotline\` (Hotline) or `play-coolfox\` (Mangrove) beside the exe, the
/// exe's own folder, or (for a build in a source tree) the nearest one up to
/// four folders above; Hotline's is looked for first at each level. Fixes
/// the window's [`Flavor`] for the rest of the run.
fn find_play_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut d = exe.parent()?.to_path_buf();
    for _ in 0..5 {
        for f in [Flavor::Hotline, Flavor::Mangrove] {
            if d.join(f.play_cmd()).is_file() {
                flavor::set(f);
                return Some(d);
            }
            let p = d.join(f.play_dir());
            if p.join(f.play_cmd()).is_file() {
                flavor::set(f);
                return Some(p);
            }
        }
        d = d.parent()?.to_path_buf();
    }
    None
}

fn read_text(p: &Path) -> Option<String> {
    std::fs::read(p).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// The last `max` bytes of a file, as text.
fn read_tail(p: &Path, max: u64) -> Option<String> {
    let mut f = std::fs::File::open(p).ok()?;
    let len = f.metadata().ok()?.len();
    if len > max {
        f.seek(SeekFrom::Start(len - max)).ok()?;
    }
    let mut b = Vec::new();
    f.read_to_end(&mut b).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

fn list_dirs(p: &Path) -> Vec<String> {
    std::fs::read_dir(p)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Every `presets\*.txt`, read, by id (the file name without `.txt`).
fn load_presets(play: &Path) -> Presets {
    let mut out = Presets::new();
    let Ok(rd) = std::fs::read_dir(play.join(PRESETS_DIR)) else { return out };
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".txt").filter(|id| !id.is_empty()) else { continue };
        if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        if let Ok(b) = std::fs::read(e.path()) {
            let f = presets::parse(&format!(r"presets\{name}"), id, &presets::decode(&b));
            out.insert(id.to_string(), f);
        }
    }
    out
}

fn load_my(play: &Path) -> Option<SettingsFile> {
    let b = std::fs::read(play.join(MY_SETTINGS)).ok()?;
    Some(presets::parse(MY_SETTINGS, "my-settings", &presets::decode(&b)))
}

/// Open a file or folder the way Explorer would; a .txt file falls back to Notepad.
fn shell_open(hwnd: HWND, p: &Path) -> bool {
    let op = wide("open");
    let f = wide_os(p);
    let r = unsafe { ShellExecuteW(hwnd, op.as_ptr(), f.as_ptr(), null(), null(), SW_SHOWNORMAL) } as isize;
    if r > 32 {
        return true;
    }
    if p.is_file() {
        let np = wide("notepad.exe");
        let arg = wide(&format!("\"{}\"", p.display()));
        return unsafe { ShellExecuteW(hwnd, op.as_ptr(), np.as_ptr(), arg.as_ptr(), null(), SW_SHOWNORMAL) } as isize
            > 32;
    }
    false
}

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

/// What each control sits on.
fn surface(id: i32) -> u32 {
    match id {
        ID_LAST | ID_ERR | ID_OPEN | ID_STOP | ID_PLAY => FOOTER,
        ID_RUNS | ID_PROBLEM | ID_WARM => BG,
        _ => CARD,
    }
}

fn text_kind(id: i32) -> Text {
    match id {
        ID_T_GAME => Text::Title(Some(Icon::Folder)),
        ID_T_CONSOLE => Text::Title(Some(Icon::Console)),
        ID_T_PC => Text::Title(Some(Icon::Pc)),
        ID_T_PICTURE => Text::Title(Some(Icon::Picture)),
        ID_T_PRESET => Text::Title(Some(Icon::Memory)),
        ID_T_APPLIED => Text::Title(Some(Icon::Sliders)),
        ID_FOUND => Text::Found,
        ID_L_RATE | ID_L_UPSCALE => Text::Label,
        ID_PC => Text::Body,
        ID_SKIPPED => Text::Warn,
        ID_RUNS => Text::Runs,
        ID_PROBLEM => Text::Problem,
        ID_LAST => Text::Last,
        ID_ERR => Text::Err,
        _ => Text::Note,
    }
}

/// "a + b" from preset ids, by their titles (the rows carry the untested tags).
fn titles(presets: &Presets, ids: &[&str]) -> String {
    ids.iter()
        .map(|id| presets.get(*id).map(|f| f.title.clone()).unwrap_or_else(|| format!("{id} (no file)")))
        .collect::<Vec<_>>()
        .join(" + ")
}

impl App {
    fn bvh_runs(&self) -> PathBuf {
        self.release.join("bvh-runs")
    }

    fn text(&self, m: Memory) -> Option<String> {
        self.texts.borrow()[m.index()].clone()
    }

    fn reload_texts(&self) {
        if let (Some(play), Ok(mut t)) = (&self.play, self.texts.try_borrow_mut()) {
            for m in Memory::ALL {
                t[m.index()] = read_text(&play.join(m.cmd_file()));
            }
        }
    }

    fn running(&self) -> bool {
        self.run.try_borrow().map(|r| r.is_some()).unwrap_or(true)
    }

    /// A warm-up is what runs now.
    fn warming(&self) -> bool {
        self.run.try_borrow().map(|r| r.as_ref().is_some_and(|r| r.warm)).unwrap_or(false)
    }

    /// Run folder suffixes of the Play launchers, both consoles.
    fn play_suffixes(&self) -> Vec<String> {
        let mut suffixes = Vec::new();
        for m in Memory::ALL {
            if let Some(t) = self.text(m) {
                for w in ["s", "x"] {
                    if let Some(s) = cmdfile::console_value(&t, w).and_then(|v| cmdfile::run_leaf_suffix(&t, v)) {
                        suffixes.push(s);
                    }
                }
            }
        }
        suffixes
    }

    /// The warm-up's run folder suffix (`-mangrove-warm`), from its RUN line.
    fn warm_suffix(&self) -> String {
        let text = self.play.as_ref().and_then(|p| read_text(&p.join(warm_cmd())));
        text.and_then(|t| cmdfile::run_leaf_suffix(&t, "")).unwrap_or_default()
    }

    /// The cache folder the chosen .cmd sets (`%W%\bvh-runs\cache-<version>`).
    fn cache_dir(&self, text: &str) -> Option<PathBuf> {
        let play = self.play.as_ref()?;
        let v = cmdfile::set_value(text, "VICTORY_CACHE_DIR")?;
        cmdfile::expand(v, &play.to_string_lossy(), &self.release.to_string_lossy(), None).map(PathBuf::from)
    }

    /// The amber note when the cache has not made the chosen lighting's
    /// pipelines yet (prepared.rs). The run folders are read again only
    /// when they changed (a new folder, or the newest one ended).
    fn pipeline_note(&self, c: &Choices) -> Option<prepared::Note> {
        let text = self.text(c.memory)?;
        let cache = self.cache_dir(&text)?;
        let key = prepared::cache_key(&cache.to_string_lossy())?;
        let runs = self.bvh_runs();
        let names = list_dirs(&runs);
        let newest = names.iter().max().cloned().unwrap_or_default();
        let ended = runs.join(&newest).join("exit.txt").is_file();
        let seen = format!("{} {newest} {ended}", names.len());
        let stale = self.made.borrow().as_ref().is_none_or(|(p, s, _, _)| *p != cache || *s != seen);
        if stale {
            let book = prepared::has_book(&cache);
            let made = prepared::scan(&runs, &key, &self.play_suffixes(), &self.warm_suffix());
            *self.made.borrow_mut() = Some((cache, seen, book, made));
        }
        let (_, _, book, made) = self.made.borrow().clone()?;
        prepared::note(book, made, c.rt)
    }

    /// "Warm up first" shown or hidden; the note beside it narrows for it.
    fn show_warm(&self, on: bool) {
        if self.warm_shown.replace(on) == on {
            return;
        }
        let l = &self.ui.look;
        let (x, y, w, h) = PROBLEM_BOX;
        let tw = if on { w - WARM_BOX.2 - 12 } else { w };
        unsafe {
            ShowWindow(item(self.hwnd, ID_WARM), if on { SW_SHOWNA } else { SW_HIDE });
            let problem = item(self.hwnd, ID_PROBLEM);
            SetWindowPos(problem, null_mut(), l.s(x), l.s(y), l.s(tw), l.s(h), SWP_NOZORDER | SWP_NOACTIVATE);
        }
        self.invalidate(PROBLEM_BOX);
    }

    /// The .cmd follows the preset(s) (their `# launcher:` line).
    fn choices(&self) -> Choices {
        let h = self.hwnd;
        let console = if checked(h, ID_X) { Console::X } else { Console::S };
        Choices {
            console,
            memory: self.effective(console).memory,
            rt: checked(h, ID_RT),
            fps30: checked(h, ID_30),
            fastcopy: checked(h, ID_FASTCOPY),
            fg: checked(h, ID_FG),
        }
    }

    /// The preset row chosen by hand, or None for Automatic.
    fn selected(&self) -> Option<String> {
        self.rows.iter().enumerate().find(|(i, _)| checked(self.hwnd, ID_ROW0 + 1 + *i as i32)).map(|(_, id)| id.clone())
    }

    fn select(&self, preset: &str) {
        let at = self.rows.iter().position(|r| r == preset);
        set_check(self.hwnd, ID_ROW0, at.is_none());
        for i in 0..self.rows.len() {
            set_check(self.hwnd, ID_ROW0 + 1 + i as i32, at == Some(i));
        }
    }

    /// Presets, then the thread counts from this CPU, then my-settings.txt.
    fn effective(&self, console: Console) -> Effective {
        let ids: Vec<String> = match self.selected() {
            Some(id) => vec![id],
            None => self.auto.ids.iter().map(|s| s.to_string()).collect(),
        };
        let all = self.presets.borrow();
        let (mut sources, mut skipped, mut missing, mut used) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for id in &ids {
            match all.get(id) {
                Some(f) => {
                    sources.push(Source { label: format!("preset: {}", f.label()), settings: f.settings.clone() });
                    skipped.extend(f.skipped.iter().cloned());
                    used.push(f);
                }
                None => missing.push(id.clone()),
            }
        }
        let threads = presets::thread_settings(self.hw.threads);
        if !threads.is_empty() {
            let settings = threads
                .into_iter()
                .map(|(n, v)| Setting { name: n.to_string(), value: v.to_string(), console: None })
                .collect();
            sources.push(Source { label: presets::threads_label(self.hw.threads), settings });
        }
        if let Some(my) = self.my.borrow().as_ref() {
            sources.push(Source { label: MY_SETTINGS.to_string(), settings: my.settings.clone() });
            skipped.extend(my.skipped.iter().cloned());
        }
        let memory = presets::launcher(used);
        let mut merged = presets::merge(&sources, console);
        let blur_warning = merged.motion_blur(checked(self.hwnd, ID_MOTION_BLUR));
        let want = self.exp_user.get();
        let exp_refused = merged.skip_copy_back(want, checked(self.hwnd, ID_RT), checked(self.hwnd, ID_FASTCOPY), presets::low_ram(&self.hw, memory));
        let exp_on = want && exp_refused.is_none();
        Effective { ids, memory, merged, skipped, missing, blur_warning, exp_refused, exp_on }
    }

    /// Read the preset files and my-settings.txt again (they may have been edited).
    fn reload_presets(&self) {
        let Some(play) = &self.play else { return };
        if let Ok(mut p) = self.presets.try_borrow_mut() {
            *p = load_presets(play);
        }
        if let Ok(mut m) = self.my.try_borrow_mut() {
            *m = load_my(play);
        }
    }

    /// The comment lines at the top of the settings file.
    fn applied_header(&self, c: &Choices, eff: &Effective) -> Vec<String> {
        let how = if self.selected().is_some() { "chosen by hand" } else { "automatic" };
        let console = match c.console {
            Console::S => "s",
            Console::X => "x",
        };
        let maker = if self.hw.maker.is_empty() { String::new() } else { format!(" (card maker: {})", self.hw.maker) };
        vec![
            format!(
                "{} {} launcher window: the settings for this launch, written at PLAY. {} applies each VICTORY_ line after its own defaults; # lines are comments.",
                product(),
                release(),
                c.memory.cmd_file()
            ),
            format!("Preset: {} ({how}); console {console}", eff.ids.join(" + ")),
            format!("{}{maker}", self.hw.line()),
            format!("Lines skipped in the preset and my-settings files: {}", eff.skipped.len()),
        ]
    }

    fn game_dir_field(&self) -> String {
        get_text(self.hwnd, ID_GAME).trim().to_string()
    }

    fn game_dir(&self) -> PathBuf {
        let f = self.game_dir_field();
        if f.is_empty() { self.release.join("game") } else { PathBuf::from(f) }
    }

    /// Streamline folder from the chosen .cmd's own line.
    fn streamline_dir(&self, text: &str) -> Option<PathBuf> {
        let play = self.play.as_ref()?;
        let v = cmdfile::set_value(text, "VICTORY_STREAMLINE_DIR")?;
        let lad = std::env::var("LOCALAPPDATA").ok();
        cmdfile::expand(v, &play.to_string_lossy(), &self.release.to_string_lossy(), lad.as_deref()).map(PathBuf::from)
    }

    /// Why PLAY cannot run now (first reason), or None.
    fn problem(&self, c: &Choices) -> Option<String> {
        let Some(play) = &self.play else {
            return Some(
                format!(
                    r"{}\ was not found beside the launcher: keep the launcher window's exe in the unpacked release folder.",
                    play_dir()
                ),
            );
        };
        if self.release.to_string_lossy().starts_with(r"\\") {
            return Some(
                r"A network (\\) folder cannot run the .cmd launchers: unpack the release to a local drive.".into(),
            );
        }
        let Some(text) = self.text(c.memory) else {
            return Some(format!(r"{}\{} is missing.", play_dir(), c.memory.cmd_file()));
        };
        match cmdfile::banner_version(&text) {
            Some(v) if v == release() => {}
            v => {
                return Some(format!(
                    r"{}\ is {}, this launcher is {}: use the launcher from the same release.",
                    play_dir(),
                    v.unwrap_or("of an unknown version"),
                    release()
                ));
            }
        }
        if !play.join("victory.exe").is_file() {
            return Some(format!(r"{}\victory.exe is missing (an antivirus may have moved it).", play_dir()));
        }
        if let Err(e) = store::check_game_dir(&self.game_dir_field()) {
            return Some(format!("{e}."));
        }
        let Some(title) = cmdfile::title_exe(&text) else {
            return Some(format!("{}: its start line was not understood.", c.memory.cmd_file()));
        };
        if !self.game_dir().join(title).is_file() {
            return Some(format!("{title} was not found in the game folder."));
        }
        None
    }

    fn refresh(&self) {
        let h = self.hwnd;
        let running = self.running();
        let c = self.choices();
        let text = self.text(c.memory);

        // Upscaling and frame generation: the .cmd turns DLSS on where its files are.
        let sl = text.as_deref().and_then(|t| self.streamline_dir(t));
        let has = |f: &str| sl.as_ref().is_some_and(|d| d.join(f).is_file());
        let dlss = has(FG_FILES[0]);
        let fg_ok = FG_FILES.iter().all(|&f| has(f));
        let dlss_text = if dlss {
            "DLSS (its mode follows the title's render size). DLSS files: found.".to_string()
        } else {
            format!(
                r"The title's own upscaling. DLSS files not found: run {}\{} once for DLSS.",
                play_dir(),
                flavor::current().dlss_cmd()
            )
        };
        set_text(h, ID_DLSS, &dlss_text);
        set_text(h, ID_FG, if fg_ok { "Frame generation (2x)" } else { "Frame generation (2x)\nneeds the DLSS files" });
        if !fg_ok {
            set_check(h, ID_FG, false);
        }
        // Ray tracing turns fast copy off in the .cmd: untick and lock it, and say so.
        if c.rt {
            set_check(h, ID_FASTCOPY, false);
        } else {
            set_check(h, ID_FASTCOPY, self.fastcopy_user.get());
        }
        set_text(h, ID_FASTCOPY, if c.rt { FASTCOPY_RT_TEXT } else { FASTCOPY_TEXT });
        for id in [ID_GAME, ID_BROWSE, ID_S, ID_X, ID_RT, ID_UNCAP, ID_30] {
            enable(h, id, !running);
        }
        for id in ID_ROW0..=ID_ROW0 + self.rows.len() as i32 {
            enable(h, id, !running);
        }
        enable(h, ID_FG, fg_ok && !running);
        enable(h, ID_MOTION_BLUR, !running);
        enable(h, ID_FASTCOPY, !c.rt && !running);

        let c = self.choices();
        let eff = self.effective(c.console);
        // The experimental option: unticked and locked while low_ram, rt, or Fast copy is on (its choice is kept).
        let low_ram = presets::low_ram(&self.hw, eff.memory);
        set_check(h, ID_EXP_COPY_BACK, eff.exp_on);
        enable(h, ID_EXP_COPY_BACK, eff.exp_refused.is_none() && !low_ram && !running && !c.rt && !c.fastcopy);
        set_text(h, ID_EXP_COPY_BACK, if low_ram { EXP_RAM_TEXT } else if c.rt { EXP_RT_TEXT } else if c.fastcopy { EXP_FASTCOPY_TEXT } else { EXP_TEXT });
        set_text(h, ID_BLUR_NOTE, eff.blur_warning.unwrap_or(BLUR_STATUS));
        self.show_presets(&eff);
        set_text(h, ID_RUNS, &format!("Runs: {}  + {} settings", c.command_line(), eff.merged.count()));
        let title = text.as_deref().and_then(cmdfile::title_exe).unwrap_or("the title");
        let found = self.game_dir().join(title).is_file();
        let beside = format!(r"game\ beside {}\", play_dir());
        let shown = if self.game_dir_field().is_empty() { beside.as_str() } else { "this folder" };
        set_text(
            h,
            ID_FOUND,
            &if found { format!("found: {title} ({shown})") } else { format!("not found: {title} ({shown})") },
        );
        let problem = self.problem(&c);
        // Nothing in the way: say so when this lighting has made no pipelines with this cache yet.
        let note = if problem.is_none() && !running { self.pipeline_note(&c) } else { None };
        let exp_hint = if eff.exp_on { Some(presets::EXP_HINT) } else { None };
        set_text(h, ID_PROBLEM, problem.as_deref().or(note.map(|n| n.text)).or(exp_hint).unwrap_or(""));
        self.show_warm(note.is_some_and(|n| n.warm));
        enable(h, ID_WARM, !running);
        enable(h, ID_PLAY, problem.is_none() && !running);
        set_text(h, ID_PLAY, if self.warming() { "Warming up..." } else if running { "Running..." } else { "PLAY" });
        let can_stop = self.run.try_borrow().map(|r| r.as_ref().is_some_and(|r| !r.job.is_null())).unwrap_or(false);
        enable(h, ID_STOP, can_stop);
        let have_dir = self.last_run.try_borrow().map(|d| d.is_some()).unwrap_or(false)
            || self.run.try_borrow().map(|r| r.as_ref().is_some_and(|r| r.dir.is_some())).unwrap_or(false);
        enable(h, ID_OPEN, have_dir);

        // Parts the window paints itself: the header chip and the folder field's frame.
        let status = if running {
            2
        } else if problem.is_some() {
            1
        } else {
            0
        };
        if self.status.replace(status) != status {
            self.invalidate((0, 0, CLIENT_W, TOP));
        }
        if self.field_on.replace(!running) == running {
            self.invalidate(FIELD_BOX);
        }
    }

    /// The preset card: row texts, why, the settings list and skipped lines.
    fn show_presets(&self, eff: &Effective) {
        let h = self.hwnd;
        let all = self.presets.borrow();
        for (i, id) in self.rows.iter().enumerate() {
            let (title, tag) = match all.get(id) {
                Some(f) => (f.title.clone(), if f.tested { "" } else { "untested" }),
                None => (format!("{id} (file gone)"), ""),
            };
            let chip = if self.auto.ids.contains(&id.as_str()) { "this PC" } else { "" };
            set_text(h, ID_ROW0 + 1 + i as i32, &format!("{title}\n{tag}\n{chip}"));
        }
        let auto = titles(&all, &self.auto.ids);
        let mut why = match self.selected() {
            None => format!("Automatic applies {auto}: {}.", self.auto.why),
            Some(_) => format!("Chosen by hand. Automatic would apply {auto} ({}).", self.auto.why),
        };
        if !eff.missing.is_empty() {
            why.push_str(&format!(r" Not in presets\: {}.txt, so nothing of it applies.", eff.missing.join(".txt, ")));
        }
        if self.unlisted > 0 {
            why.push_str(&format!(" {} more preset files are not listed ({MAX_SHOWN} at most).", self.unlisted));
        }
        drop(all);
        set_text(h, ID_PICK, &why);
        set_text(h, ID_T_APPLIED, &format!("Settings that will be applied: {}", eff.merged.count()));
        // The list is the settings file below its header, line for line.
        let mut lines = eff.merged.display();
        lines.extend(presets::skip_comments(&eff.skipped));
        let changed = *self.list_lines.borrow() != lines;
        if changed {
            // The list draws from list_lines: set them before the list box hears of them.
            *self.list_lines.borrow_mut() = lines.clone();
            let lb = item(h, ID_APPLIED);
            unsafe { SendMessageW(lb, LB_RESETCONTENT, 0, 0) };
            for l in &lines {
                let w = wide(l);
                unsafe { SendMessageW(lb, LB_ADDSTRING, 0, w.as_ptr() as LPARAM) };
            }
        }
        let skipped = match eff.skipped.len() {
            0 => String::new(),
            1 => "1 line skipped (not applied): where and why at the end of the list.".to_string(),
            n => format!("{n} lines skipped (not applied): where and why at the end of the list."),
        };
        set_text(h, ID_SKIPPED, &skipped);
    }

    fn my_path(&self) -> Option<PathBuf> {
        self.play.as_ref().map(|p| p.join(MY_SETTINGS))
    }

    /// "Edit settings": make my-settings.txt the first time, then open it.
    fn edit_my(&self) {
        let Some(p) = self.my_path() else { return };
        if !p.exists() && std::fs::write(&p, MY_SETTINGS_TEMPLATE.replace('\n', "\r\n")).is_err() {
            message(self.hwnd, &format!("{} could not be written.", p.display()), MB_OK | MB_ICONERROR);
            return;
        }
        if !shell_open(self.hwnd, &p) {
            message(self.hwnd, &format!("No program opened {}.", p.display()), MB_OK | MB_ICONWARNING);
        }
        self.reload_presets();
        self.refresh();
    }

    fn open_presets(&self) {
        let Some(play) = &self.play else { return };
        let dir = play.join(PRESETS_DIR);
        let _ = std::fs::create_dir_all(&dir);
        shell_open(self.hwnd, &dir);
    }

    fn invalidate(&self, (x, y, w, h): (i32, i32, i32, i32)) {
        let l = &self.ui.look;
        let r = rect(l.s(x), l.s(y), l.s(x + w), l.s(y + h));
        unsafe { InvalidateRect(self.hwnd, &r, 0) };
    }

    fn show_result(&self, dir: &Path, stopped: bool) {
        let leaf = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let exit = read_text(&dir.join("exit.txt")).and_then(|t| runinfo::parse_exit(&t));
        let what =
            if stopped && exit.is_none() { "stopped from the launcher".into() } else { runinfo::describe_exit(exit) };
        set_text(self.hwnd, ID_LAST, &format!("Last run {leaf}   {what}"));
        let err = read_tail(&dir.join("victory.log"), 4 << 20).and_then(|t| runinfo::last_error_line(&t));
        set_text(self.hwnd, ID_ERR, &format!("Last error: {}", err.as_deref().unwrap_or("none")));
        *self.last_run.borrow_mut() = Some(dir.to_path_buf());
    }

    /// The newest run folder of any Play launcher, shown at start.
    fn show_newest(&self) {
        let suffixes = self.play_suffixes();
        let names = list_dirs(&self.bvh_runs());
        match runinfo::newest_run(&names, &suffixes) {
            Some(n) => self.show_result(&self.bvh_runs().join(n), false),
            None => set_text(self.hwnd, ID_LAST, "Last run: none yet"),
        }
    }

    fn save_settings(&self, c: &Choices) {
        let mut c = *c;
        c.fastcopy = self.fastcopy_user.get();
        c.memory = Memory::Normal;
        let preset = self.selected().unwrap_or_else(|| store::AUTO.to_string());
        let s = store::Saved { game_dir: self.game_dir_field(), choices: c, preset, disable_motion_blur: !checked(self.hwnd, ID_MOTION_BLUR), exp_copy_back: self.exp_user.get() };
        let _ = std::fs::write(self.bvh_runs().join(SETTINGS_FILE), store::to_text(&s));
    }

    fn load_settings(&self) {
        let h = self.hwnd;
        let s = read_text(&self.bvh_runs().join(SETTINGS_FILE)).map(|t| store::from_text(&t)).unwrap_or_else(|| {
            let mut d = store::Saved::default();
            if flavor::current() == Flavor::Hotline {
                d.choices.console = Console::X;
                d.choices.rt = true;
            }
            d
        });
        let c = s.choices;
        set_text(h, ID_GAME, &s.game_dir);
        set_check(h, ID_S, c.console == Console::S);
        set_check(h, ID_X, c.console == Console::X);
        self.select(&s.preset);
        set_check(h, ID_RT, c.rt);
        set_check(h, ID_UNCAP, !c.fps30);
        set_check(h, ID_30, c.fps30);
        set_check(h, ID_FG, c.fg);
        set_check(h, ID_MOTION_BLUR, !s.disable_motion_blur);
        self.fastcopy_user.set(c.fastcopy);
        set_check(h, ID_FASTCOPY, c.fastcopy);
        self.exp_user.set(s.exp_copy_back);
        set_check(h, ID_EXP_COPY_BACK, s.exp_copy_back);
    }

    fn browse(&self) {
        let mut name = vec![0u16; 260];
        let title = wide("Folder that holds the title's files");
        let bi = BROWSEINFOW {
            hwndOwner: self.hwnd,
            pidlRoot: null_mut(),
            pszDisplayName: name.as_mut_ptr(),
            lpszTitle: title.as_ptr(),
            ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
            lpfn: None,
            lParam: 0,
            iImage: 0,
        };
        let pidl = unsafe { SHBrowseForFolderW(&bi) };
        if pidl.is_null() {
            return;
        }
        let mut buf = vec![0u16; 32768];
        let ok = unsafe { SHGetPathFromIDListEx(pidl, buf.as_mut_ptr(), buf.len() as u32, 0) };
        unsafe { CoTaskMemFree(pidl as *const c_void) };
        if ok != 0 {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            set_text(self.hwnd, ID_GAME, &String::from_utf16_lossy(&buf[..n]));
            self.refresh();
        }
    }

    fn play(&self) {
        self.launch(false);
    }

    /// PLAY (`warm` false) or "Warm up first": Warm-mangrove.cmd with the same
    /// words and settings file, no game window, the launcher stays open.
    fn launch(&self, warm: bool) {
        let h = self.hwnd;
        if self.running() {
            return;
        }
        self.reload_texts();
        self.reload_presets();
        let c = self.choices();
        if let Some(p) = self.problem(&c) {
            self.refresh();
            message(h, &p, MB_OK | MB_ICONWARNING);
            return;
        }
        let Some(play) = self.play.clone() else { return };
        let Some(play_text) = self.text(c.memory) else { return };
        let file = if warm { warm_cmd() } else { c.memory.cmd_file() };
        let text = if warm {
            match read_text(&play.join(warm_cmd())) {
                Some(t) if cmdfile::banner_version(&t) == Some(release()) => t,
                _ => {
                    let why = format!(r"{}\{} is missing or of another version.", play_dir(), warm_cmd());
                    message(h, &why, MB_OK | MB_ICONWARNING);
                    return;
                }
            }
        } else {
            play_text
        };
        // bvh-runs\ must be writable, or the .cmd makes no run folder and the exe never starts.
        let runs = self.bvh_runs();
        let probe = runs.join(format!(".launcher-write-test-{}", std::process::id()));
        if std::fs::create_dir_all(&runs).and_then(|_| std::fs::write(&probe, b"x")).is_err() {
            message(
                h,
                &format!(r"bvh-runs\ beside {}\ cannot be written (for example under Program Files). Move the release folder to a place you can write to, such as Documents.", play_dir()),
                MB_OK | MB_ICONERROR,
            );
            return;
        }
        let _ = std::fs::remove_file(&probe);
        self.save_settings(&c);

        // The settings file: written fresh for every launch, read by the .cmd after its defaults.
        let eff = self.effective(c.console);
        let settings = eff.merged.file_text(&self.applied_header(&c, &eff), &presets::skip_comments(&eff.skipped));
        let applied = runs.join(APPLIED_FILE);
        if let Err(e) = std::fs::write(&applied, &settings) {
            message(h, &format!("{} could not be written: {e}", applied.display()), MB_OK | MB_ICONERROR);
            return;
        }
        self.refresh();

        // (The warm-up's run folder has no console in its name.)
        let console = cmdfile::console_value(&text, c.words()[0]).unwrap_or_default();
        let suffix = cmdfile::run_leaf_suffix(&text, console).unwrap_or_default();
        let before = list_dirs(&runs);
        let line = if warm { format!("{} {}", warm_cmd(), c.words().join(" ")) } else { c.command_line() };
        let mut cmd = Command::new(play.join(file));
        cmd.args(c.words())
            .current_dir(&self.release)
            .env(ENV_FILE, &applied)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let game = self.game_dir_field();
        if game.is_empty() {
            cmd.env_remove("VICTORY_GAME_DIR");
        } else {
            cmd.env("VICTORY_GAME_DIR", &game);
        }
        // The game window is a grandchild (launcher -> cmd -> exe): let it take the foreground.
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        let mut child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(e) => {
                message(h, &format!("Could not start {file}: {e}"), MB_OK | MB_ICONERROR);
                return;
            }
        };
        // One job holds cmd, the exe and its helpers, for Stop. No kill-on-close:
        // closing the launcher leaves the game running.
        let mut job = unsafe { CreateJobObjectW(null(), null()) };
        if !job.is_null() && unsafe { AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) } == 0 {
            unsafe { CloseHandle(job) };
            job = null_mut();
        }
        *self.run.borrow_mut() = Some(Running { warm, job, before, suffix, line, settings, dir: None, stopped: false });
        let hwnd = h as usize;
        std::thread::spawn(move || {
            let _ = child.wait();
            unsafe { PostMessageW(hwnd as HWND, WM_APP_DONE, 0, 0) };
        });
        unsafe { SetTimer(h, TIMER_RUN, 1000, None) };
        set_text(h, ID_LAST, if warm { "Warming up: starting..." } else { "Starting..." });
        set_text(h, ID_ERR, "");
        self.refresh();
        // A warm-up has no game window: the launcher stays in view and says when it ends.
        if !warm {
            unsafe { ShowWindow(h, SW_MINIMIZE) };
        }
    }

    /// Look for the run folder this launch made; note the launch line in it.
    fn find_run_dir(&self) -> bool {
        let runs = self.bvh_runs();
        let names = list_dirs(&runs);
        let Ok(mut r) = self.run.try_borrow_mut() else { return false };
        let Some(r) = r.as_mut() else { return false };
        if r.dir.is_some() {
            return false;
        }
        if let Some(n) = runinfo::newest_new_run(&r.before, &names, &r.suffix) {
            let dir = runs.join(n);
            let note = format!("Runs: {}\r\nSettings file at PLAY (bvh-runs\\{APPLIED_FILE}):\r\n{}", r.line, r.settings);
            let _ = std::fs::write(dir.join("launcher.txt"), note);
            set_text(self.hwnd, ID_LAST, &format!("{}: {n}", if r.warm { "Warming up" } else { "Running" }));
            r.dir = Some(dir);
            return true;
        }
        false
    }

    fn stop(&self) {
        let (job, warm) = match self.run.try_borrow() {
            Ok(r) => match r.as_ref() {
                Some(r) if !r.job.is_null() => (r.job, r.warm),
                _ => return,
            },
            Err(_) => return,
        };
        let ask = if warm {
            "Stop the warm-up now? The pipelines made so far are kept; the next warm-up goes on from there."
        } else {
            "Stop the game now? Progress since the last save is lost."
        };
        if message(self.hwnd, ask, MB_YESNO | MB_ICONWARNING) != IDYES {
            return;
        }
        if let Ok(mut r) = self.run.try_borrow_mut()
            && let Some(r) = r.as_mut()
            && r.job == job
        {
            r.stopped = true;
            unsafe { TerminateJobObject(job, STOPPED_CODE) };
        }
    }

    fn done(&self) {
        self.find_run_dir();
        let r = match self.run.try_borrow_mut() {
            Ok(mut r) => r.take(),
            Err(_) => {
                // Busy (a message box is open from inside a handler): try again shortly.
                unsafe { PostMessageW(self.hwnd, WM_APP_DONE, 0, 0) };
                return;
            }
        };
        unsafe { KillTimer(self.hwnd, TIMER_RUN) };
        if let Some(r) = r {
            if !r.job.is_null() {
                unsafe { CloseHandle(r.job) };
            }
            match &r.dir {
                Some(d) => self.show_result(d, r.stopped),
                None => {
                    set_text(self.hwnd, ID_LAST, r"Last run: no run folder was made (is bvh-runs\ writable?)");
                    set_text(self.hwnd, ID_ERR, "");
                }
            }
        }
        // The run may have made this cache's pipelines: read the run folders again.
        *self.made.borrow_mut() = None;
        unsafe { ShowWindow(self.hwnd, SW_RESTORE) };
        self.refresh();
    }

    fn open_run(&self) {
        let dir = self.run.try_borrow().ok().and_then(|r| r.as_ref().and_then(|r| r.dir.clone()));
        let Some(dir) = dir.or_else(|| self.last_run.borrow().clone()) else { return };
        let op = wide("open");
        let d = wide_os(&dir);
        unsafe { ShellExecuteW(self.hwnd, op.as_ptr(), d.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    }

    fn command(&self, id: i32, code: u32) {
        match (id, code) {
            (ID_GAME, EN_CHANGE) => self.refresh(),
            (ID_GAME, EN_SETFOCUS | EN_KILLFOCUS) => {
                self.field_focus.set(code == EN_SETFOCUS);
                self.invalidate(FIELD_BOX);
            }
            (ID_BROWSE, BN_CLICKED) => self.browse(),
            (ID_FASTCOPY, BN_CLICKED) => {
                self.fastcopy_user.set(checked(self.hwnd, ID_FASTCOPY));
                self.refresh();
            }
            (ID_EXP_COPY_BACK, BN_CLICKED) => {
                self.exp_user.set(checked(self.hwnd, ID_EXP_COPY_BACK));
                self.refresh();
            }
            (ID_S | ID_X | ID_FG | ID_RT | ID_MOTION_BLUR | ID_UNCAP | ID_30 | ID_ROW0..=ID_ROW_LAST, BN_CLICKED) => self.refresh(),
            (ID_EDIT_MY, BN_CLICKED) => self.edit_my(),
            (ID_OPEN_PRESETS, BN_CLICKED) => self.open_presets(),
            (ID_APPLIED, LBN_SETFOCUS | LBN_KILLFOCUS) => {
                self.list_focus.set(code == LBN_SETFOCUS);
                self.invalidate(self.list_box);
            }
            (ID_PLAY, BN_CLICKED) => self.play(),
            (ID_WARM, BN_CLICKED) => self.launch(true),
            (ID_STOP, BN_CLICKED) => self.stop(),
            (ID_OPEN, BN_CLICKED) => self.open_run(),
            _ => {}
        }
    }

    fn close(&self) {
        if self.running()
            && message(
                self.hwnd,
                "The game keeps running when the launcher closes. Close the launcher?",
                MB_YESNO | MB_ICONWARNING,
            ) != IDYES
        {
            return;
        }
        unsafe { DestroyWindow(self.hwnd) };
    }

    // ---- drawing ----

    /// The banner (art.rs) with the mark, the name and the version on it, for
    /// a `w` x `h` pixel strip. Drawn once; the chip goes on at each paint.
    fn render_banner(&self, w: i32, h: i32) -> Vec<u32> {
        let l = &self.ui.look;
        let k = l.dpi as f32 / 96.0;
        let scene = art::banner(w as usize, h as usize, k, BG);
        let Some(mut cv) = Canvas::new(w, h) else { return scene };
        cv.put(0, 0, w as usize, &scene);
        // Mark: the app icon's art at this size, with a soft dark halo.
        let ms = l.s(46);
        let (mx, my) = (l.s(22), l.s(47) - ms / 2);
        cv.glow(mx as f32, my as f32, ms as f32, ms as f32, ms as f32 * 0.5, l.f(12.0), 0x05040A, 0.45);
        cv.rgba(mx, my, ms as usize, ms as usize, &art::mark(ms as usize));
        // Name and version, each over a blurred shadow.
        let cy = l.s(47);
        let name_x = mx + ms + l.s(14);
        let top = cy - l.banner.height / 2 - l.s(1);
        let name = product();
        let nw = cv.width(name, &l.banner);
        let name_rc = rect(name_x, top, name_x + nw + l.s(4), top + l.banner.height);
        let flags = DT_SINGLELINE | DT_NOPREFIX;
        cv.text_shadow(name, &l.banner, name_rc, flags, l.s(2), l.s(3), 0.85);
        cv.text(name, &l.banner, TEXT, name_rc, flags);
        // The version in a small dark-glass tag on the name's baseline (the
        // sky behind it brightens downward; the tag keeps it 4.5:1).
        let base = top + l.banner.ascent;
        let vx = name_x + nw + l.s(20);
        let vt = base - l.body.ascent;
        let vw = cv.width(release(), &l.body);
        let (px, py) = (l.s(8), l.s(3));
        let (tx, ty, tw, th) = (vx - px, vt - py, vw + 2 * px, l.body.height + 2 * py);
        let r = th as f32 * 0.5;
        cv.rrect_a(tx as f32, ty as f32, tw as f32, th as f32, r, 0x0B0912, 0.55);
        cv.ring_a(tx as f32, ty as f32, tw as f32, th as f32, r, l.f(1.0), TEXT, 0.14);
        cv.text(release(), &l.body, mix(TEXT, MUTED, 0.2), rect(vx, vt, vx + vw + l.s(2), vt + l.body.height), flags);
        cv.pixels().to_vec()
    }

    /// Background, banner, cards, the folder field's frame, the footer band
    /// and PLAY's light, drawn off-screen and copied in one blit.
    fn paint(&self, hdc: HDC) {
        let l = &self.ui.look;
        let mut cr = rect(0, 0, 0, 0);
        unsafe { GetClientRect(self.hwnd, &mut cr) };
        let Some(mut cv) = Canvas::new(cr.right, cr.bottom) else { return };
        cv.clear(BG);

        // Banner (cached), then the status chip on it.
        let (bw, bh) = (cr.right, l.s(BANNER_H).min(cr.bottom));
        {
            let mut cache = self.banner.borrow_mut();
            if cache.as_ref().is_none_or(|b| b.0 != bw || b.1 != bh) {
                *cache = Some((bw, bh, self.render_banner(bw, bh)));
            }
            if let Some((w, _, px)) = cache.as_ref() {
                cv.put(0, 0, *w as usize, px);
            }
        }
        let (label, c) = match self.status.get() {
            2 => ("Running", ACCENT),
            1 => ("Not ready", AMBER),
            _ => ("Ready", OK),
        };
        look::status_chip(&mut cv, l, l.s(CLIENT_W - 22), l.s(47), label, c);

        for (x, y, w, h) in [CARD_GAME, CARD_CONSOLE, CARD_PC, CARD_PICTURE, CARD_PRESET] {
            // A faint shadow under each card, then the card.
            cv.glow(l.p(x), l.p(y), l.p(w), l.p(h), l.f(8.0), l.f(10.0), 0x050409, 0.35);
            cv.rrect(l.p(x), l.p(y), l.p(w), l.p(h), l.f(8.0), CARD);
            cv.ring(l.p(x), l.p(y), l.p(w), l.p(h), l.f(8.0), l.f(1.0), CARD_LINE);
        }
        // The settings list's frame (accent while the list has focus).
        let (x, y, w, h) = self.list_box;
        let line = if self.list_focus.get() { ACCENT } else { FIELD_LINE };
        cv.rrect(l.p(x), l.p(y), l.p(w), l.p(h), l.f(6.0), FIELD);
        cv.ring(l.p(x), l.p(y), l.p(w), l.p(h), l.f(6.0), l.f(1.0), line);
        // The folder field: the edit sits inside; 1 px border, accent while it has focus.
        let (x, y, w, h) = FIELD_BOX;
        let on = self.field_on.get();
        let line = if self.field_focus.get() {
            ACCENT
        } else if on {
            FIELD_LINE
        } else {
            mix(CARD, FIELD_LINE, 0.45)
        };
        cv.rrect(l.p(x), l.p(y), l.p(w), l.p(h), l.f(6.0), FIELD);
        cv.ring(l.p(x), l.p(y), l.p(w), l.p(h), l.f(6.0), l.f(1.0), line);
        let (x, y, _, h) = DIVIDER;
        cv.rect(l.s(x), l.s(y), l.s(1).max(1), l.s(h), CARD_LINE);

        let fy = l.s(FOOTER_Y);
        cv.rect(0, fy, cv.w, cv.h - fy, FOOTER);
        cv.rect(0, fy, cv.w, l.s(1).max(1), FOOTER_LINE);
        // PLAY's light around it (the button paints the same light in its margin).
        let (hot, down) = self.play_look.get();
        let disabled = unsafe { IsWindowEnabled(item(self.hwnd, ID_PLAY)) } == 0;
        let st = State { hot, down, disabled, ..State::default() };
        let (x, y, w, h) = PLAY_BOX;
        look::play_glow(&mut cv, l, l.p(x), l.p(y), l.p(w), l.p(h), st);
        cv.blit(hdc, 0, 0);
    }

    fn draw_static(&self, d: &DRAWITEMSTRUCT) {
        let r = d.rcItem;
        let Some(mut cv) = Canvas::new(r.right - r.left, r.bottom - r.top) else { return };
        let id = d.CtlID as i32;
        look::text_item(&mut cv, &self.ui.look, text_kind(id), &window_text(d.hwndItem), surface(id));
        cv.blit(d.hDC, r.left, r.top);
    }

    /// One line of the settings list (owner-drawn list box, no selection).
    fn draw_list_item(&self, d: &DRAWITEMSTRUCT) {
        let r = d.rcItem;
        let Some(mut cv) = Canvas::new(r.right - r.left, r.bottom - r.top) else { return };
        let lines = self.list_lines.borrow();
        let text = lines.get(d.itemID as usize).map(String::as_str).unwrap_or("");
        look::list_line(&mut cv, &self.ui.look, text, FIELD);
        cv.blit(d.hDC, r.left, r.top);
    }

    fn kind(&self, id: i32) -> Option<Kind> {
        Some(match id {
            ID_PLAY => Kind::Primary,
            ID_STOP => Kind::Danger,
            ID_OPEN => Kind::Ghost,
            ID_BROWSE | ID_EDIT_MY | ID_OPEN_PRESETS | ID_WARM => Kind::Secondary,
            ID_FG | ID_RT | ID_FASTCOPY | ID_MOTION_BLUR | ID_EXP_COPY_BACK => Kind::Toggle,
            ID_ROW0..=ID_ROW_LAST => Kind::Choice,
            _ => return self.ui.segs.iter().find(|s| s.0 == id).map(|s| Kind::Segment(s.1)),
        })
    }

    /// NM_CUSTOMDRAW from a button: draw it whole, skip the stock drawing.
    fn custom_draw(&self, cd: &NMCUSTOMDRAW) -> LRESULT {
        let id = cd.hdr.idFrom as i32;
        let Some(kind) = self.kind(id) else { return 0 };
        if cd.dwDrawStage != CDDS_PREPAINT {
            return 0;
        }
        let h = cd.hdr.hwndFrom;
        let bs = unsafe { SendMessageW(h, BM_GETSTATE, 0, 0) } as usize;
        let cues = unsafe { SendMessageW(h, WM_QUERYUISTATE, 0, 0) } as usize & UISF_HIDEFOCUS == 0;
        let st = State {
            hot: cd.uItemState & CDIS_HOT != 0 || bs & BST_HOT != 0,
            down: bs & BST_PUSHED != 0,
            focus: cues && unsafe { GetFocus() } == h,
            disabled: unsafe { IsWindowEnabled(h) } == 0,
            checked: unsafe { SendMessageW(h, BM_GETCHECK, 0, 0) } == 1,
        };
        let r = cd.rc;
        let Some(mut cv) = Canvas::new(r.right - r.left, r.bottom - r.top) else { return 0 };
        look::button(&mut cv, &self.ui.look, kind, &window_text(h), st, surface(id));
        cv.blit(cd.hdc, r.left, r.top);
        if id == ID_PLAY && self.play_look.replace((st.hot, st.down)) != (st.hot, st.down) {
            // Its light outside the button is the window's: repaint that ring.
            let (x, y, w, h) = PLAY_BOX;
            let g = look::PLAY_GLOW;
            self.invalidate((x - g, y - g, w + 2 * g, h + 2 * g));
        }
        CDRF_SKIPDEFAULT
    }

    fn brush(&self, surface: u32) -> HBRUSH {
        match surface {
            FOOTER => self.ui.brush_footer,
            BG => self.ui.brush_bg,
            _ => self.ui.brush_card,
        }
    }

    fn ctl_color(&self, msg: u32, hdc: HDC, ctl: HWND) -> LRESULT {
        let id = unsafe { GetDlgCtrlID(ctl) };
        if msg == WM_CTLCOLORLISTBOX {
            unsafe {
                SetTextColor(hdc, cref(look::CODE));
                SetBkColor(hdc, cref(FIELD));
            }
            return self.ui.brush_field as LRESULT;
        }
        if id == ID_GAME {
            // Enabled: WM_CTLCOLOREDIT; disabled (during a run): WM_CTLCOLORSTATIC.
            let fg = if msg == WM_CTLCOLOREDIT { TEXT } else { look::DIM };
            unsafe {
                SetTextColor(hdc, cref(fg));
                SetBkColor(hdc, cref(FIELD));
            }
            return self.ui.brush_field as LRESULT;
        }
        let s = surface(id);
        unsafe {
            SetTextColor(hdc, cref(TEXT));
            SetBkColor(hdc, cref(s));
        }
        self.brush(s) as LRESULT
    }

    /// `--snapshot`: the client area through PrintWindow, as a 24-bit BMP.
    fn snapshot(&self, path: &Path, state: &str) -> i32 {
        if state == "running" || state == "warming" {
            // The state right after PLAY (or Warm up first). The empty job only lets Stop show as it does then.
            let warm = state == "warming";
            let job = unsafe { CreateJobObjectW(null(), null()) };
            let line = self.choices().command_line();
            *self.run.borrow_mut() = Some(Running {
                warm,
                job,
                before: Vec::new(),
                suffix: String::new(),
                line,
                settings: String::new(),
                dir: None,
                stopped: false,
            });
            set_text(self.hwnd, ID_LAST, if warm { "Warming up: starting..." } else { "Starting..." });
            set_text(self.hwnd, ID_ERR, "");
            self.refresh();
        }
        let mut cr = rect(0, 0, 0, 0);
        unsafe { GetClientRect(self.hwnd, &mut cr) };
        let Some(mut cv) = Canvas::new(cr.right, cr.bottom) else { return 3 };
        let printed = unsafe { PrintWindow(self.hwnd, cv.dc, PW_CLIENTONLY) } != 0;
        // PrintWindow repaints into a redirection surface, which a window that was
        // never shown does not get: the copy comes back black. Then ask the window
        // itself (WM_PRINT: frame, client area, then each child). Children are
        // placed from the window's corner, so print the whole window and cut out
        // the client area.
        if !printed || cv.pixels().iter().all(|&p| p & 0xFF_FFFF == 0) {
            let mut wr = rect(0, 0, 0, 0);
            let mut org = POINT { x: 0, y: 0 };
            unsafe {
                GetWindowRect(self.hwnd, &mut wr);
                ClientToScreen(self.hwnd, &mut org);
            }
            let Some(full) = Canvas::new(wr.right - wr.left, wr.bottom - wr.top) else { return 3 };
            let flags = PRF_NONCLIENT | PRF_CLIENT | PRF_ERASEBKGND | PRF_CHILDREN;
            unsafe {
                SendMessageW(self.hwnd, WM_PRINT, full.dc as usize, flags);
                BitBlt(cv.dc, 0, 0, cv.w, cv.h, full.dc, org.x - wr.left, org.y - wr.top, SRCCOPY);
            }
        }
        let (w, h) = (cv.w as u32, cv.h as u32);
        let bmp = mangrove::bmp::bmp24(w, h, cv.pixels());
        if std::fs::write(path, bmp).is_ok() { 0 } else { 5 }
    }
}

/// `--snapshot <file> --snapshot-state parts`: every button kind in its states.
fn snapshot_parts(l: &Look, path: &Path) -> i32 {
    let cols = ["normal", "hover", "pressed", "focus", "disabled"];
    let (cell_w, cell_h, head) = (l.s(330), l.s(66), l.s(30));
    // (kind, text, checked, w, h, surface): the footer's controls on the footer colour.
    let rows: [(Kind, &str, bool, i32, i32, u32); 11] = [
        (Kind::Choice, "8 GB card\nuntested\nthis PC", true, 304, ROW_H, CARD),
        (Kind::Choice, "16 GB card (default)\n\n", false, 304, ROW_H, CARD),
        (Kind::Primary, "PLAY", false, 156, 54, FOOTER),
        (Kind::Danger, "Stop", false, 98, 54, FOOTER),
        (Kind::Secondary, "Browse...", false, 110, 38, CARD),
        (Kind::Ghost, "Open run folder", false, 158, 32, FOOTER),
        (Kind::Toggle, RT_TEXT, false, 300, 40, CARD),
        (Kind::Toggle, FASTCOPY_TEXT, true, 300, 40, CARD),
        (Kind::Toggle, "Frame generation (2x)", true, 300, 40, CARD),
        (Kind::Segment(rect(0, 0, 0, 0)), "16 GB RAM\nuntested", true, 145, 34, CARD),
        (Kind::Segment(rect(0, 0, 0, 0)), "Normal", false, 145, 34, CARD),
    ];
    let strip = l.s(64);
    let Some(mut out) = Canvas::new(cell_w * cols.len() as i32, head + cell_h * rows.len() as i32 + strip) else {
        return 3;
    };
    out.clear(CARD);
    for (i, c) in cols.iter().enumerate() {
        let x = cell_w * i as i32 + l.s(12);
        out.text(c, &l.small, MUTED, rect(x, 0, x + cell_w, head), TEXT_LINE);
    }
    for (ri, &(kind, text, checked, w, h, surf)) in rows.iter().enumerate() {
        if surf != CARD {
            out.rect(0, head + cell_h * ri as i32, out.w, cell_h, surf);
        }
        for ci in 0..cols.len() {
            let st = State { hot: ci == 1, down: ci == 2, focus: ci == 3, disabled: ci == 4, checked };
            let (w, h) = (l.s(w), l.s(h));
            let kind = match kind {
                Kind::Segment(_) => Kind::Segment(rect(0, 0, w, h)),
                k => k,
            };
            let (ox, oy) = (cell_w * ci as i32 + l.s(12), head + cell_h * ri as i32 + (cell_h - h) / 2);
            if matches!(kind, Kind::Primary) {
                // The window's part of PLAY's light, as paint() draws it.
                let m = l.p(3);
                look::play_glow(&mut out, l, ox as f32 + m, oy as f32 + m, w as f32 - 2.0 * m, h as f32 - 2.0 * m, st);
            }
            let Some(mut cv) = Canvas::new(w, h) else { return 3 };
            look::button(&mut cv, l, kind, text, st, surf);
            cv.blit(out.dc, ox, oy);
        }
    }
    // The card titles with their icons, and the mark at the icon's sizes.
    let y0 = head + cell_h * rows.len() as i32;
    let titles = [
        (Icon::Folder, "Game folder"),
        (Icon::Console, "Console mode"),
        (Icon::Pc, "This PC"),
        (Icon::Picture, "Picture"),
        (Icon::Memory, "Hardware preset"),
        (Icon::Sliders, "Settings"),
    ];
    for (i, (icon, t)) in titles.iter().enumerate() {
        let (x, y) = (l.s(12) + (i as i32 % 3) * l.s(200), y0 + l.s(6) + (i as i32 / 3) * l.s(26));
        let Some(mut cv) = Canvas::new(l.s(190), l.s(18)) else { return 3 };
        look::text_item(&mut cv, l, Text::Title(Some(*icon)), t, CARD);
        cv.blit(out.dc, x, y);
    }
    let mut x = l.s(640);
    for s in [16, 24, 32, 48] {
        out.rgba(x, y0 + l.s(8), s, s, &art::mark(s));
        x += s as i32 + l.s(14);
    }
    let (w, h) = (out.w as u32, out.h as u32);
    let bmp = mangrove::bmp::bmp24(w, h, out.pixels());
    if std::fs::write(path, bmp).is_ok() { 0 } else { 5 }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let app = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const App;
    if app.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    // SAFETY: set once in main from a leaked Box, never freed.
    let app = unsafe { &*app };
    match msg {
        WM_COMMAND => {
            app.command((wp & 0xFFFF) as i32, ((wp >> 16) & 0xFFFF) as u32);
            0
        }
        // Enter anywhere but on another push button = PLAY (IsDialogMessage asks for it).
        DM_GETDEFID => ((DC_HASDEFID << 16) | ID_PLAY as usize) as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            app.paint(hdc);
            unsafe { EndPaint(hwnd, &ps) };
            0
        }
        WM_PRINTCLIENT => {
            app.paint(wp as HDC);
            0
        }
        WM_DRAWITEM => {
            // SAFETY: lParam of WM_DRAWITEM is a DRAWITEMSTRUCT for the length of the call.
            let d = unsafe { &*(lp as *const DRAWITEMSTRUCT) };
            if d.CtlType == ODT_STATIC {
                app.draw_static(d);
                return 1;
            }
            if d.CtlType == ODT_LISTBOX {
                app.draw_list_item(d);
                return 1;
            }
            0
        }
        // Back to the window (perhaps from editing my-settings.txt): read the files again.
        WM_ACTIVATE => {
            if wp & 0xFFFF != WA_INACTIVE {
                app.reload_presets();
                app.refresh();
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_NOTIFY => {
            // SAFETY: lParam of WM_NOTIFY points at an NMHDR; NM_CUSTOMDRAW's is an NMCUSTOMDRAW.
            let hdr = unsafe { &*(lp as *const NMHDR) };
            if hdr.code == NM_CUSTOMDRAW {
                return app.custom_draw(unsafe { &*(lp as *const NMCUSTOMDRAW) });
            }
            0
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLORLISTBOX => {
            app.ctl_color(msg, wp as HDC, lp as HWND)
        }
        WM_TIMER => {
            if app.find_run_dir() {
                app.refresh();
            }
            0
        }
        WM_APP_DONE => {
            app.done();
            0
        }
        WM_CLOSE => {
            app.close();
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

struct Layout<'a> {
    hwnd: HWND,
    look: &'a Look,
    segs: RefCell<Vec<(i32, RECT)>>,
}

impl Layout<'_> {
    fn s(&self, v: i32) -> i32 {
        self.look.s(v)
    }

    /// A control at pixel coordinates.
    #[allow(clippy::too_many_arguments)]
    fn px(&self, class: &str, text: &str, style: u32, id: i32, x: i32, y: i32, w: i32, h: i32) -> HWND {
        let c = wide(class);
        let t = wide(text);
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                c.as_ptr(),
                t.as_ptr(),
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                self.hwnd,
                id as usize as *mut c_void,
                GetModuleHandleW(null()),
                null(),
            )
        };
        unsafe { SendMessageW(hwnd, WM_SETFONT, self.look.body.h as usize, 1) };
        hwnd
    }

    /// Owner-drawn static (96-dpi units); WS_GROUP so it ends a radio group before it.
    fn stat(&self, id: i32, text: &str, x: i32, y: i32, w: i32, h: i32) {
        let s = |v| self.s(v);
        self.px("STATIC", text, SS_OWNERDRAW | WS_GROUP, id, s(x), s(y), s(w), s(h));
    }

    /// Push button by its visible box; the control is 3 units larger all round
    /// for the focus ring.
    #[allow(clippy::too_many_arguments)]
    fn button(&self, id: i32, text: &str, style: u32, x: i32, y: i32, w: i32, h: i32) {
        let s = |v| self.s(v);
        let m = s(3);
        let tab = WS_TABSTOP | WS_GROUP;
        self.px("BUTTON", text, tab | style, id, s(x) - m, s(y) - m, s(w) + 2 * m, s(h) + 2 * m);
    }

    fn toggle(&self, id: i32, text: &str, x: i32, y: i32, w: i32, h: i32) {
        let s = |v| self.s(v);
        self.px("BUTTON", text, WS_TABSTOP | WS_GROUP | BS_AUTOCHECKBOX, id, s(x), s(y), s(w), s(h));
    }

    /// One radio group drawn as a pill track split evenly between its buttons.
    fn pills(&self, items: &[(i32, &str)], x: i32, y: i32, w: i32, h: i32) {
        let (x0, y0, tw, th) = (self.s(x), self.s(y), self.s(w), self.s(h));
        let n = items.len() as i32;
        for (i, &(id, text)) in items.iter().enumerate() {
            let i = i as i32;
            let (a, b) = (x0 + tw * i / n, x0 + tw * (i + 1) / n);
            let style = if i == 0 { WS_TABSTOP | WS_GROUP } else { WS_TABSTOP };
            self.px("BUTTON", text, style | BS_AUTORADIOBUTTON, id, a, y0, b - a, th);
            self.segs.borrow_mut().push((id, rect(x0 - a, 0, x0 - a + tw, th)));
        }
    }
}

/// The preset card's column, top to bottom, for `n` rows (Automatic + files);
/// returns the settings list's frame.
fn build_preset_card(l: &Layout, rows: &[String]) -> (i32, i32, i32, i32) {
    let (cx, _, cw, _) = CARD_PRESET;
    let (x, w) = (cx + 16, cw - 32);
    l.stat(ID_T_PRESET, "Hardware preset", x, TOP + 10, w, 18);
    let mut y = ROW_Y;
    for (i, text) in std::iter::once("Automatic\n\n").chain(rows.iter().map(String::as_str)).enumerate() {
        let style = if i == 0 { WS_TABSTOP | WS_GROUP } else { WS_TABSTOP };
        let s = |v| l.s(v);
        l.px("BUTTON", text, style | BS_AUTORADIOBUTTON, ID_ROW0 + i as i32, s(cx + 8), s(y), s(cw - 16), s(ROW_H));
        y += ROW_STEP;
    }
    l.stat(ID_PICK, "", x, y + 2, w, 50);
    l.stat(ID_T_APPLIED, "Settings that will be applied", x, y + 58, w, 18);
    let frame = (x, y + 80, w, LIST_BOTTOM - (y + 80));
    let (fx, fy, fw, fh) = frame;
    let s = |v| l.s(v);
    let style = WS_TABSTOP
        | WS_GROUP
        | WS_VSCROLL
        | LBS_NOTIFY
        | LBS_OWNERDRAWFIXED
        | LBS_HASSTRINGS
        | LBS_NOINTEGRALHEIGHT
        | LBS_NOSEL;
    // Whole rows only, centred in the frame (no half-cut last line).
    let item_h = l.look.mono.height.max(l.look.small.height) + l.s(1);
    let lb_h = (s(fh) - s(8)) / item_h * item_h;
    let lb_y = s(fy) + (s(fh) - lb_h) / 2;
    let lb = l.px("LISTBOX", "", style, ID_APPLIED, s(fx) + s(6), lb_y, s(fw) - s(8), lb_h);
    let theme = wide("DarkMode_Explorer");
    unsafe {
        SendMessageW(lb, LB_SETITEMHEIGHT, 0, item_h as LPARAM);
        // Dark scroll bar where Windows has the theme; fails quietly elsewhere.
        SetWindowTheme(lb, theme.as_ptr(), null());
    }
    // Two lines of the small font need 34 units; ends 2 above the buttons' focus margin.
    l.stat(ID_SKIPPED, "", x, LIST_BOTTOM + 3, w, 34);
    l.button(ID_EDIT_MY, "Edit settings", BS_PUSHBUTTON, x, LIST_BOTTOM + 40, 140, 30);
    l.button(ID_OPEN_PRESETS, "Open presets folder", BS_PUSHBUTTON, x + w - 140, LIST_BOTTOM + 40, 140, 30);
    frame
}

/// Creation order is the Tab order: folder, Browse, console, the preset card
/// (rows, settings list, its two buttons), the picture switches, frame rate,
/// Open run folder, Stop, PLAY.
fn build_controls(l: &Layout, rows: &[String]) -> (i32, i32, i32, i32) {
    l.stat(ID_T_GAME, "Game folder", 32, TOP + 10, 300, 18);
    let (fx, fy, fw, fh) = FIELD_BOX;
    let eh = l.look.body.height + 2;
    let ey = l.s(fy) + (l.s(fh) - eh) / 2;
    let edit = l.px("EDIT", "", WS_TABSTOP | WS_GROUP | ES_AUTOHSCROLL, ID_GAME, l.s(fx + 10), ey, l.s(fw - 20), eh);
    // Grey text while empty (the edit copies it).
    let cue = wide(&format!(r"empty = game\ beside {}\", play_dir()));
    unsafe { SendMessageW(edit, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM) };
    l.button(ID_BROWSE, "Browse...", BS_PUSHBUTTON, 584, fy, 104, 32);
    l.stat(ID_FOUND, "", 32, fy + 38, 656, 18);

    let cy = CARD_CONSOLE.1;
    l.stat(ID_T_CONSOLE, "Console mode", 32, cy + 10, 176, 18);
    l.pills(&[(ID_S, "S"), (ID_X, "X")], 32, cy + 32, 176, 34);
    l.stat(ID_L_CONSOLE, "S is the default", 32, cy + 72, 176, 18);

    l.stat(ID_T_PC, "This PC", 252, cy + 10, 436, 18);
    l.stat(ID_PC, "", 252, cy + 30, 436, 40);
    l.stat(ID_THREADS, "", 252, cy + 72, 436, 32);

    let list_box = build_preset_card(l, rows);

    let py = CARD_PICTURE.1;
    l.stat(ID_T_PICTURE, "Picture", 32, py + 10, 100, 18);
    l.toggle(ID_MOTION_BLUR, "Motion blur", 144, py + 1, 196, 30);
    l.stat(ID_BLUR_NOTE, BLUR_STATUS, 350, py + 2, 338, 28);
    l.toggle(ID_FG, "Frame generation (2x)", 24, py + 30, 352, 36);
    l.toggle(ID_RT, RT_TEXT, 24, py + 66, 352, 36);
    l.toggle(ID_FASTCOPY, FASTCOPY_TEXT, 24, py + 102, 352, 36);
    l.toggle(ID_EXP_COPY_BACK, EXP_TEXT, 24, py + 138, 352, 36);
    l.stat(ID_L_RATE, "Frame rate", 408, py + 32, 100, 38);
    l.pills(&[(ID_UNCAP, "Uncapped"), (ID_30, "30")], 512, py + 34, 176, 34);
    l.stat(ID_L_UPSCALE, "Upscaling", 408, py + 78, 280, 20);
    l.stat(ID_DLSS, "", 408, py + 100, 280, 50);

    let ry = CARD_PICTURE.1 + CARD_PICTURE.3 + 4;
    l.stat(ID_RUNS, "", 16, ry, 688, 26);
    let (x, y, w, h) = PROBLEM_BOX;
    l.stat(ID_PROBLEM, "", x, y, w, h);
    // Shown (and the note narrowed) by refresh() when the note offers it.
    let (x, y, w, h) = WARM_BOX;
    l.button(ID_WARM, "Warm up first", BS_PUSHBUTTON, x, y, w, h);
    unsafe { ShowWindow(item(l.hwnd, ID_WARM), SW_HIDE) };

    let (ox, oy, ow, oh) = OPEN_BOX;
    let text_w = ox - 16 - 16;
    l.stat(ID_LAST, "Last run: none yet", 16, FOOTER_Y + 10, text_w, 38);
    l.stat(ID_ERR, "", 16, FOOTER_Y + 48, text_w, 30);
    l.button(ID_OPEN, "Open run folder", BS_PUSHBUTTON, ox, oy, ow, oh);
    let (sx, sy, sw, sh) = STOP_BOX;
    l.button(ID_STOP, "Stop", BS_PUSHBUTTON, sx, sy, sw, sh);
    let (px, py, pw, ph) = PLAY_BOX;
    l.button(ID_PLAY, "PLAY", BS_DEFPUSHBUTTON, px, py, pw, ph);
    list_box
}

/// Dark title bar, rounded corners and a caption in the window's own colour.
/// Each call fails quietly where Windows lacks the attribute.
fn dark_frame(hwnd: HWND) {
    let set = |attr: u32, v: u32| unsafe { DwmSetWindowAttribute(hwnd, attr, &v as *const u32 as *const c_void, 4) };
    if set(DWMWA_DARK, 1) != 0 {
        set(DWMWA_DARK_OLD, 1);
    }
    set(DWMWA_CORNERS, DWMWCP_ROUND as u32);
    set(DWMWA_CAPTION_COLOR, cref(BG));
    set(DWMWA_BORDER_COLOR, cref(CARD_LINE));
}

struct Snap {
    file: PathBuf,
    state: String,
    /// Lay out for this DPI instead of the system's (to check scaling).
    dpi: Option<i32>,
    /// Choose this preset row (`auto` or an id) before rendering.
    preset: Option<String>,
    /// Made-up hardware instead of this PC's (`<card GB>,<RAM GB>,<cores>,<threads>`).
    hw: Option<String>,
}

/// `--snapshot <file>`, `--snapshot-state <state>`, `--snapshot-dpi <n>`,
/// `--snapshot-preset <id>`, `--snapshot-hw <spec>`; other words are ignored.
fn snapshot_args() -> Option<Snap> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut file = None;
    let mut state = "ready".to_string();
    let mut dpi = None;
    let (mut preset, mut hw) = (None, None);
    let mut i = 0;
    while i < args.len() {
        let next = || args.get(i + 1).and_then(|s| s.to_str()).map(str::to_string);
        match args[i].to_str() {
            Some("--snapshot-preset") => {
                preset = next();
                i += 2;
            }
            Some("--snapshot-hw") => {
                hw = next();
                i += 2;
            }
            Some("--snapshot") => {
                file = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            Some("--snapshot-state") => {
                state = args.get(i + 1).and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
                i += 2;
            }
            Some("--snapshot-dpi") => {
                dpi = args
                    .get(i + 1)
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse().ok())
                    .filter(|&d| (96..=480).contains(&d));
                i += 2;
            }
            _ => i += 1,
        }
    }
    file.map(|file| Snap { file, state, dpi, preset, hw })
}

fn main() {
    let snap = snapshot_args();
    unsafe {
        // The manifest asks for system DPI awareness; this covers a build without it.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
        CoInitializeEx(null(), COINIT_APARTMENTTHREADED);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);
    }
    let system_dpi = unsafe { GetDpiForSystem() }.max(96) as i32;
    let dpi = snap.as_ref().and_then(|s| s.dpi).unwrap_or(system_dpi);
    let look = Look::new(dpi);
    if let Some(s) = &snap
        && s.state == "parts"
    {
        std::process::exit(snapshot_parts(&look, &s.file));
    }
    let brush = |c: u32| unsafe { CreateSolidBrush(cref(c)) };
    let (brush_bg, brush_card, brush_footer, brush_field) = (brush(BG), brush(CARD), brush(FOOTER), brush(FIELD));

    let hinst = unsafe { GetModuleHandleW(null()) };
    let class = wide("MangroveLauncher");
    // The exe's icon (group 1, made by build.rs) at the sizes Windows asks for
    // title bar and taskbar; null where it is missing, as before. The name is
    // the resource number (MAKEINTRESOURCE(1)), not a pointer to text.
    let icon_id = std::ptr::without_provenance::<u16>(1);
    let icon = |cx, cy| unsafe {
        LoadImageW(hinst, icon_id, IMAGE_ICON, GetSystemMetrics(cx), GetSystemMetrics(cy), LR_DEFAULTCOLOR)
    };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: icon(SM_CXICON, SM_CYICON),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: brush_bg,
        lpszMenuName: null(),
        lpszClassName: class.as_ptr(),
        hIconSm: icon(SM_CXSMICON, SM_CYSMICON),
    };
    unsafe { RegisterClassExW(&wc) };

    // Locate the launcher family before creating the window so the title bar
    // gets the right product name and release (Hotline vs Mangrove).
    let play = find_play_dir();

    let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let mut wr = rect(0, 0, CLIENT_W * dpi / 96, CLIENT_H * dpi / 96);
    unsafe { AdjustWindowRectEx(&mut wr, style, 0, WS_EX_CONTROLPARENT) };
    let title = wide(&format!("{} {}", product(), release()));
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_CONTROLPARENT,
            class.as_ptr(),
            title.as_ptr(),
            style,
            i32::MIN, // CW_USEDEFAULT
            i32::MIN,
            wr.right - wr.left,
            wr.bottom - wr.top,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        )
    };
    if hwnd.is_null() {
        return;
    }
    dark_frame(hwnd);

    let release = play.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf).unwrap_or_default();
    let hw = snap.as_ref().and_then(|s| s.hw.as_deref()).and_then(hw::fake).unwrap_or_else(hw::detect);
    let auto = presets::pick(&hw);
    let all = play.as_deref().map(load_presets).unwrap_or_default();
    let mut rows: Vec<String> = all.keys().cloned().collect();
    presets::order_for(&mut rows, &auto.ids);
    let unlisted = rows.len().saturating_sub(MAX_SHOWN);
    rows.truncate(MAX_SHOWN);
    let row_texts: Vec<String> = rows.iter().map(|id| format!("{id}\n\n")).collect();

    let (segs, list_box) = {
        let l = Layout { hwnd, look: &look, segs: RefCell::new(Vec::new()) };
        let list_box = build_controls(&l, &row_texts);
        (l.segs.into_inner(), list_box)
    };
    set_text(hwnd, ID_PC, &hw.line());
    set_text(hwnd, ID_THREADS, &presets::threads_line(hw.threads));

    let my = play.as_deref().and_then(load_my);
    let app: &'static App = Box::leak(Box::new(App {
        hwnd,
        play,
        release,
        ui: Ui { look, segs, brush_bg, brush_card, brush_footer, brush_field },
        hw,
        auto,
        rows,
        unlisted,
        presets: RefCell::new(all),
        my: RefCell::new(my),
        list_lines: RefCell::new(Vec::new()),
        list_focus: Cell::new(false),
        list_box,
        texts: RefCell::new([None, None, None]),
        fastcopy_user: Cell::new(false),
        exp_user: Cell::new(false),
        run: RefCell::new(None),
        last_run: RefCell::new(None),
        status: Cell::new(0),
        field_focus: Cell::new(false),
        field_on: Cell::new(true),
        banner: RefCell::new(None),
        play_look: Cell::new((false, false)),
        made: RefCell::new(None),
        warm_shown: Cell::new(false),
    }));
    app.reload_texts();
    app.load_settings();
    if let Some(p) = snap.as_ref().and_then(|s| s.preset.as_deref()) {
        app.select(p);
    }
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, app as *const App as isize) };
    app.show_newest();
    app.refresh();
    if let Some(s) = &snap {
        std::process::exit(app.snapshot(&s.file, &s.state));
    }
    // Focus rings follow the last input (hidden after a mouse start, shown on Tab).
    unsafe {
        SendMessageW(hwnd, WM_CHANGEUISTATE, UIS_INITIALIZE | ((UISF_HIDEFOCUS | UISF_HIDEACCEL) << 16), 0);
        ShowWindow(hwnd, SW_SHOWNORMAL);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        unsafe {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
