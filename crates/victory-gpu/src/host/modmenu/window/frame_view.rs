//! Hands the presenter what the menu shows (`VICTORY_MENU_FRAME=1`): the
//! panel or the passive plate, as `panel` has it. Nothing here runs with the
//! switch off.

use std::time::Instant;

use super::*;
use crate::host::modmenu::frame;

/// Looks at the numbers (the menu's timer, or its opening).
pub(super) fn look(hwnd: HWND) {
    panel::STATE.with_borrow_mut(|s| {
        let changed = s.changed_count(hwnd);
        let position = s.show_position();
        s.numbers.look(changed, position, Instant::now());
    });
}

/// Hands the presenter the current picture; nothing unless the menu is
/// drawn in the frame and shown.
pub(super) fn publish(hwnd: HWND) {
    if frame::active() && MODE.get().shown() {
        frame::publish(panel::view(hwnd, MODE.get()));
    }
}
