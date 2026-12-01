use std::cell::Cell;
use windows_sys::Win32::Foundation::HINSTANCE;
use windows_sys::Win32::UI::Controls::{EM_SETLIMITTEXT, EM_SETSEL};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, MapVirtualKeyW, MAPVK_VSC_TO_VK_EX};

use super::*;
use crate::host::modmenu::controls::{BACKEND, BindingRow, ControlsMenu};

const ID_MOUSE_VALUE: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MouseField {
    Sensitivity,
    YScale,
    Invert,
    Capture,
}

#[derive(Clone, Copy)]
enum Prompt {
    Key(Option<u8>),
    Mouse(MouseField),
}

thread_local! {
    static SELECTED: Cell<(bool, usize)> = const { Cell::new((false, 0)) };
    static PROMPT: Cell<Option<Prompt>> = const { Cell::new(None) };
}

fn backend() -> Result<&'static dyn ControlsMenu, String> {
    BACKEND.get().copied().ok_or_else(|| "Keyboard and mouse settings are unavailable.".into())
}

fn bindings(vehicle: bool) -> Option<Vec<BindingRow>> {
    backend().ok()?.bindings(vehicle)
}

pub(super) fn layout_page() -> Page {
    if SELECTED.get().0 { Page::Vehicle } else { Page::OnFoot }
}

pub(super) fn rows(page: Page) -> Vec<(Action, String)> {
    use Action::*;
    use MouseField::*;
    let disabled = || vec![(ControlsDisabled, "Keyboard and mouse controls unavailable".into())];
    match page {
        Page::Controls => {
            let Some(mouse) = backend().ok().and_then(ControlsMenu::mouse) else { return disabled() };
            vec![
                (Layout(false), "On foot  ›".into()),
                (Layout(true), "In a vehicle  ›".into()),
                (Mouse(Sensitivity), format!("Mouse sensitivity  ·  {}", mouse.sensitivity)),
                (Mouse(YScale), format!("Mouse Y scale  ·  {}", mouse.y_scale)),
                (Mouse(Invert), format!("Invert mouse Y  ·  {}", state(mouse.invert_y))),
                (Mouse(Capture), format!("Mouse capture  ·  {}", state(mouse.capture))),
                (ResetBindings, "Restore default key bindings".into()),
                (SaveControls, "Save controls to victory.toml".into()),
            ]
        }
        Page::OnFoot | Page::Vehicle => {
            let Some(rows) = bindings(page == Page::Vehicle) else { return disabled() };
            rows.into_iter().enumerate().map(|(i, row)| {
                let keys: Vec<_> = row.keys.iter().map(|(_, name)| name.as_str()).collect();
                let keys = if keys.is_empty() { "Unbound".into() } else { keys.join(", ") };
                (SelectBinding(i), format!("{}  ·  {keys}", row.action))
            }).collect()
        }
        Page::Binding => {
            let (vehicle, i) = SELECTED.get();
            let Some(row) = bindings(vehicle).and_then(|mut rows| (i < rows.len()).then(|| rows.swap_remove(i))) else {
                return disabled();
            };
            let mut rows: Vec<_> = row.keys.into_iter().map(|(vk, name)| {
                (BindKey(Some(vk)), format!("{}  ·  Replace {name}", row.action))
            }).collect();
            rows.push((BindKey(None), format!("{}  ·  Add key", row.action)));
            rows
        }
        _ => unreachable!(),
    }
}

pub(super) fn activate(hwnd: HWND, action: Action) {
    use Action::*;
    use MouseField::*;
    cancel(hwnd);
    let result = (|| -> Result<String, String> {
        let backend = backend()?;
        match action {
            Layout(vehicle) => {
                open_page(hwnd, if vehicle { Page::Vehicle } else { Page::OnFoot });
                Ok(String::new())
            }
            SelectBinding(i) => {
                SELECTED.set((Page::current(hwnd) == Page::Vehicle, i));
                open_page(hwnd, Page::Binding);
                Ok(String::new())
            }
            BindKey(old) => {
                PROMPT.set(Some(Prompt::Key(old)));
                Ok("Press a key, mouse button, or wheel. F8 cancels and closes.".into())
            }
            ResetBindings => {
                backend.reset_bindings()?;
                Ok("Default bindings restored live. Select Save to keep them.".into())
            }
            SaveControls => backend.save().map(|p| format!("Saved controls to {}.", p.display())),
            Mouse(field) => {
                let mut mouse = backend.mouse().ok_or("Mouse controls are unavailable.")?;
                match field {
                    Sensitivity | YScale => {
                        let value = if field == Sensitivity { mouse.sensitivity } else { mouse.y_scale };
                        show_editor(hwnd, field, value);
                        return Ok("0.01 to 100  ·  Enter applies  ·  Esc cancels".into());
                    }
                    Invert => mouse.invert_y = !mouse.invert_y,
                    Capture => mouse.capture = !mouse.capture,
                }
                backend.set_mouse(mouse)?;
                Ok("Mouse setting updated live.".into())
            }
            ControlsDisabled => Err("Enable [controls] in victory.toml to use this page.".into()),
            _ => unreachable!(),
        }
    })();
    report(hwnd, result);
}

fn report(hwnd: HWND, result: Result<String, String>) {
    match result {
        Ok(text) => {
            status(hwnd, &text);
            refresh(hwnd, false);
        }
        Err(error) => status(hwnd, &error),
    }
}

pub(super) fn make_editor(hwnd: HWND, instance: HINSTANCE) -> bool {
    // SAFETY: this child is owned by the menu, which runs its message loop.
    unsafe {
        let edit = CreateWindowExW(
            0, wide("EDIT").as_ptr(), wide("").as_ptr(),
            WS_CHILD | WS_BORDER | ES_AUTOHSCROLL as u32,
            10, 421, WIDTH - 20, 22, hwnd, ID_MOUSE_VALUE as HMENU, instance, null_mut(),
        );
        if edit.is_null() {
            return false;
        }
        SendMessageW(edit, WM_SETFONT, GetStockObject(DEFAULT_GUI_FONT) as WPARAM, 0);
        SendMessageW(edit, EM_SETLIMITTEXT, 24, 0);
        true
    }
}

fn show_editor(hwnd: HWND, field: MouseField, value: f32) {
    PROMPT.set(Some(Prompt::Mouse(field)));
    set_text(hwnd, ID_MOUSE_VALUE, &value.to_string());
    // SAFETY: all operations target the menu's edit control.
    unsafe {
        let edit = item(hwnd, ID_MOUSE_VALUE);
        ShowWindow(edit, SW_SHOW);
        // With the overlay the menu never has the keyboard: [`key`] types
        // into the editor.
        if !overlay() {
            SetFocus(edit);
        }
        SendMessageW(edit, EM_SETSEL, 0, -1);
    }
}

/// A key for the overlay's open prompt (`input::KEY_MESSAGE`); true when
/// the prompt took it. The rebind prompt takes the key; the number editor
/// takes digits, a point, a minus, Backspace, Enter (apply) and Esc.
pub(super) fn key(hwnd: HWND, vk: u16) -> bool {
    let Some(prompt) = PROMPT.get() else { return false };
    match prompt {
        Prompt::Key(old) => {
            let Ok(vk) = u8::try_from(vk) else { return true };
            if u16::from(vk) == VK_F8 {
                return false;
            }
            let (vehicle, i) = SELECTED.get();
            let result = backend().and_then(|backend| backend.rebind(vehicle, i, old, vk)).map(|()| {
                cancel(hwnd);
                "Binding updated live. Select Save on the Controls page to keep it.".into()
            });
            report(hwnd, result);
        }
        Prompt::Mouse(field) => {
            let edit = item(hwnd, ID_MOUSE_VALUE);
            match vk {
                VK_RETURN => report(hwnd, apply_mouse(hwnd, field)),
                VK_ESCAPE => {
                    cancel(hwnd);
                    status(hwnd, "");
                }
                // SAFETY: characters to the menu's own edit control.
                VK_BACK => unsafe {
                    SendMessageW(edit, WM_CHAR, 0x08, 0);
                },
                _ => {
                    if let Some(c) = typed(vk) {
                        // SAFETY: as above.
                        unsafe { SendMessageW(edit, WM_CHAR, usize::from(c), 0) };
                    }
                }
            }
        }
    }
    true
}

/// The character a key types into the number editor: a digit (top row or
/// keypad), a point, a minus.
fn typed(vk: u16) -> Option<u8> {
    match vk {
        0x30..=0x39 => Some(vk as u8),
        0x60..=0x69 => Some((vk - 0x60) as u8 + b'0'),
        0xBE | 0x6E => Some(b'.'),
        0xBD | 0x6D => Some(b'-'),
        _ => None,
    }
}

/// The number editor's text while it is open.
pub(super) fn editor_text(hwnd: HWND) -> Option<String> {
    if !matches!(PROMPT.get(), Some(Prompt::Mouse(_))) {
        return None;
    }
    let mut text = [0u16; 25];
    // SAFETY: writable buffer sized to the edit's text limit plus its terminator.
    let len = unsafe { GetWindowTextW(item(hwnd, ID_MOUSE_VALUE), text.as_mut_ptr(), text.len() as i32) };
    Some(String::from_utf16_lossy(&text[..len.max(0) as usize]))
}

/// What an open prompt waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PromptKind {
    Key,
    Number,
}

pub(super) fn prompt() -> Option<PromptKind> {
    PROMPT.get().map(|p| match p {
        Prompt::Key(_) => PromptKind::Key,
        Prompt::Mouse(_) => PromptKind::Number,
    })
}

/// The number editor's text while it is open for the row of `action`.
pub(super) fn editing(hwnd: HWND, action: Action) -> Option<String> {
    match (PROMPT.get(), action) {
        (Some(Prompt::Mouse(open)), Action::Mouse(field)) if open == field => editor_text(hwnd),
        _ => None,
    }
}

pub(super) fn cancel(hwnd: HWND) {
    let prompt = PROMPT.take();
    if prompt.is_some() {
        status(hwnd, "");
    }
    if let Some(Prompt::Mouse(_)) = prompt {
        // SAFETY: the edit and list are menu children on this thread.
        unsafe {
            let edit = item(hwnd, ID_MOUSE_VALUE);
            if GetForegroundWindow() == hwnd && GetFocus() == edit {
                SetFocus(item(hwnd, ID_ROWS));
            }
            ShowWindow(edit, SW_HIDE);
        }
    }
}

fn apply_mouse(hwnd: HWND, field: MouseField) -> Result<String, String> {
    let mut text = [0u16; 25];
    // SAFETY: writable buffer sized to the edit's text limit plus its terminator.
    let len = unsafe { GetWindowTextW(item(hwnd, ID_MOUSE_VALUE), text.as_mut_ptr(), text.len() as i32) };
    let value: f32 = String::from_utf16_lossy(&text[..len as usize]).trim().parse()
        .map_err(|_| "Enter a number from 0.01 to 100.")?;
    let backend = backend()?;
    let mut mouse = backend.mouse().ok_or("Mouse controls are unavailable.")?;
    if field == MouseField::Sensitivity {
        mouse.sensitivity = value;
    } else {
        mouse.y_scale = value;
    }
    backend.set_mouse(mouse)?;
    cancel(hwnd);
    Ok("Mouse setting updated live.".into())
}

fn captured_key(msg: &MSG) -> Option<u8> {
    match msg.message {
        WM_KEYDOWN | WM_SYSKEYDOWN if msg.lParam & (1 << 30) == 0 => {
            let vk = u8::try_from(msg.wParam).ok()?;
            if matches!(vk, 0x10..=0x12) {
                let scan = ((msg.lParam >> 16) & 0xff) as u32;
                let extended = if msg.lParam & (1 << 24) == 0 { 0 } else { 0xe000 };
                // SAFETY: converts this key message's scan code to a virtual key.
                let mapped = unsafe { MapVirtualKeyW(scan | extended, MAPVK_VSC_TO_VK_EX) };
                u8::try_from(mapped).ok().filter(|&key| key != 0)
            } else {
                Some(vk)
            }
        }
        WM_LBUTTONDOWN => Some(0x01),
        WM_RBUTTONDOWN => Some(0x02),
        WM_MBUTTONDOWN => Some(0x04),
        WM_XBUTTONDOWN => Some(if (msg.wParam >> 16) == 1 { 0x05 } else { 0x06 }),
        WM_MOUSEWHEEL => Some(if ((msg.wParam >> 16) as i16) > 0 { 0x0e } else { 0x0f }),
        _ => None,
    }
}

pub(super) fn message(hwnd: HWND, msg: &MSG) -> bool {
    let Some(prompt) = PROMPT.get() else { return false };
    // SAFETY: only consider messages for the menu or one of its children.
    if msg.hwnd != hwnd && unsafe { IsChild(hwnd, msg.hwnd) } == 0 {
        return false;
    }
    match prompt {
        Prompt::Key(old) => {
            let Some(vk) = captured_key(msg) else {
                // A key used to open this prompt must first be released.
                return matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
            };
            if u16::from(vk) == VK_F8 {
                return false; // The existing F8 timer closes the menu.
            }
            let (vehicle, i) = SELECTED.get();
            let result = backend().and_then(|backend| backend.rebind(vehicle, i, old, vk))
                .map(|()| {
                    cancel(hwnd);
                    "Binding updated live. Select Save on the Controls page to keep it.".into()
                });
            report(hwnd, result);
            true
        }
        Prompt::Mouse(field) if msg.hwnd == item(hwnd, ID_MOUSE_VALUE) && msg.message == WM_KEYDOWN => {
            match msg.wParam as u16 {
                VK_RETURN => report(hwnd, apply_mouse(hwnd, field)),
                VK_ESCAPE => {
                    cancel(hwnd);
                    status(hwnd, "");
                }
                _ => return false,
            }
            true
        }
        Prompt::Mouse(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With the overlay the number editor is typed into by sent keys, never
    /// taking the keyboard focus.
    #[test]
    fn the_overlay_types_into_the_number_editor_without_focus() {
        let hwnd = super::super::create_window_as(Kind::Overlay { tell: false });
        assert!(!hwnd.is_null());
        assert!(!key(hwnd, VK_RETURN), "no prompt: the rows take it");
        show_editor(hwnd, MouseField::Sensitivity, 1.0);
        let edit = item(hwnd, ID_MOUSE_VALUE);
        let text = || {
            let mut buf = [0u16; 32];
            // SAFETY: a buffer of its length for the menu's own edit control.
            let len = unsafe { GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32) };
            String::from_utf16_lossy(&buf[..len as usize])
        };
        // SAFETY: plain query.
        assert_ne!(unsafe { GetFocus() }, edit);
        for vk in [0x37, 0xBE, 0x65] {
            assert!(key(hwnd, vk));
        }
        assert_eq!(text(), "7.5", "the first character replaces the value shown");
        assert!(key(hwnd, VK_BACK));
        assert_eq!(text(), "7.");
        assert!(key(hwnd, u16::from(b'Q')), "the editor keeps every key");
        assert_eq!(text(), "7.");
        assert!(key(hwnd, VK_ESCAPE));
        assert!(PROMPT.get().is_none());
        // SAFETY: plain query; then our own window.
        unsafe {
            assert_eq!(IsWindowVisible(edit), 0);
            DestroyWindow(hwnd);
        }
    }
}
