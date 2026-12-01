//! Shared live-position and game-thread requests between the loader
//! hook (`victory-loader`) and the control port / mod menu (`victory-gpu`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub mod cash;
pub mod gameplay;

crate::launch_var!("VICTORY_MOD_ADDRESSES", "", "The local title-address file (unset: the default places)");

/// Local title-address file locations, in priority order.
pub fn address_paths() -> Vec<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("VICTORY_MOD_ADDRESSES") {
        return vec![path.into()];
    }
    let name = "mod-addresses.local.txt";
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    dir.map(|d| {
        let mut v = vec![d.join(name)];
        if let Some(up) = d.parent() {
            v.push(up.join(name));
        }
        v
    })
    .unwrap_or_default()
}

#[derive(Clone, Debug)]
struct Request {
    seq: u64,
    x: f32,
    y: f32,
    z: Option<f32>,
    heading: f32,
    remaining_holds: u32,
    reported: bool,
}

#[derive(Clone, Debug)]
struct Outcome {
    seq: u64,
    result: Result<(f32, f32, f32), String>,
}

static HOOKED: AtomicBool = AtomicBool::new(false);
static HAS_PENDING: AtomicBool = AtomicBool::new(false);
static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);
static DONE_SEQ: AtomicU64 = AtomicU64::new(0);

static LIVE_VALID: AtomicBool = AtomicBool::new(false);
static LIVE_X: AtomicU32 = AtomicU32::new(0);
static LIVE_Y: AtomicU32 = AtomicU32::new(0);
static LIVE_Z: AtomicU32 = AtomicU32::new(0);

static WAYPOINT: Mutex<Option<(f32, f32, f32)>> = Mutex::new(None);
struct Pending {
    teleport: Option<Request>,
    cash: Option<cash::Request>,
    handling_cash: bool,
    gameplay: Option<gameplay::Request>,
    handling_gameplay: bool,
}

static PENDING: Mutex<Pending> = Mutex::new(Pending {
    teleport: None,
    cash: None,
    handling_cash: false,
    gameplay: None,
    handling_gameplay: false,
});

impl Pending {
    fn publish(&self) {
        HAS_PENDING.store(
            self.teleport.is_some() || self.cash.is_some() || self.gameplay.is_some(),
            Ordering::Release,
        );
    }
}
static LAST_OUTCOME: Mutex<Option<Outcome>> = Mutex::new(None);

/// Records whether the main-thread teleport hook is installed.
pub fn set_hooked(on: bool) {
    HOOKED.store(on, Ordering::Release);
}

/// Whether the main-thread teleport hook is installed.
pub fn is_hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Updates the latest observed local player world position.
pub fn set_live_pos(x: f32, y: f32, z: f32) {
    LIVE_X.store(x.to_bits(), Ordering::Relaxed);
    LIVE_Y.store(y.to_bits(), Ordering::Relaxed);
    LIVE_Z.store(z.to_bits(), Ordering::Relaxed);
    LIVE_VALID.store(true, Ordering::Release);
}

/// Marks the live local player position as unavailable.
pub fn clear_live_pos() {
    LIVE_VALID.store(false, Ordering::Release);
}

/// Returns the latest observed local player world position `(x, y, z)`, if valid.
pub fn live_pos() -> Option<(f32, f32, f32)> {
    if !LIVE_VALID.load(Ordering::Acquire) {
        return None;
    }
    Some((
        f32::from_bits(LIVE_X.load(Ordering::Relaxed)),
        f32::from_bits(LIVE_Y.load(Ordering::Relaxed)),
        f32::from_bits(LIVE_Z.load(Ordering::Relaxed)),
    ))
}

/// Saves a waypoint `(x, y, z)` for recall from the F8 mod menu or control port.
pub fn set_saved_waypoint(x: f32, y: f32, z: f32) {
    *WAYPOINT.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y, z));
}

/// Returns the saved waypoint `(x, y, z)`, if any.
pub fn saved_waypoint() -> Option<(f32, f32, f32)> {
    *WAYPOINT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clears the saved waypoint.
pub fn clear_saved_waypoint() {
    *WAYPOINT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Fast-path check for queued gameplay work or a held teleport.
pub fn has_pending() -> bool {
    HAS_PENDING.load(Ordering::Acquire)
}

/// Queues a teleport request and returns its sequence number.
pub fn submit(x: f32, y: f32, z: Option<f32>, heading: f32, hold_frames: u32) -> u64 {
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut guard = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    guard.teleport = Some(Request {
        seq,
        x,
        y,
        z,
        heading,
        remaining_holds: hold_frames,
        reported: false,
    });
    guard.publish();
    seq
}

/// Advances the queued teleport request by one game frame.
///
/// Returns `(seq, x, y, z, heading, should_report)`. Clears `has_pending()` once
/// `remaining_holds` reaches zero.
pub fn step_pending() -> Option<(u64, f32, f32, Option<f32>, f32, bool)> {
    let mut guard = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let req = guard.teleport.as_mut()?;
    let should_report = !req.reported;
    req.reported = true;
    let out = (req.seq, req.x, req.y, req.z, req.heading, should_report);
    if req.remaining_holds == 0 {
        guard.teleport = None;
        guard.publish();
    } else {
        req.remaining_holds -= 1;
    }
    Some(out)
}

/// Clears any queued/held teleport request (used when a tick sees an error).
pub fn cancel_pending() {
    let mut guard = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    guard.teleport = None;
    guard.publish();
}

/// Records the result of executing `seq` on the main game thread.
pub fn finish(seq: u64, result: Result<(f32, f32, f32), String>) {
    {
        let mut guard = LAST_OUTCOME.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(Outcome { seq, result });
    }
    DONE_SEQ.store(seq, Ordering::Release);
}

/// Waits up to `timeout` for `seq` to finish on the main game thread.
pub fn wait_for(seq: u64, timeout: Duration) -> Option<Result<(f32, f32, f32), String>> {
    let deadline = Instant::now() + timeout;
    loop {
        if DONE_SEQ.load(Ordering::Acquire) >= seq {
            let guard = LAST_OUTCOME.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(outcome) = guard.as_ref()
                && outcome.seq == seq
            {
                return Some(outcome.result.clone());
            }
            if let Some(outcome) = guard.as_ref()
                && outcome.seq > seq
            {
                return Some(Err("superseded by a newer teleport request".into()));
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as TestMutex;

    pub(super) static TEST_LOCK: TestMutex<()> = TestMutex::new(());

    #[test]
    fn live_pos_and_waypoint_roundtrip() {
        let _g = TEST_LOCK.lock().unwrap();
        clear_live_pos();
        clear_saved_waypoint();
        assert_eq!(live_pos(), None);
        assert_eq!(saved_waypoint(), None);
        set_live_pos(-115.25, 3460.5, 12.75);
        assert_eq!(live_pos(), Some((-115.25, 3460.5, 12.75)));
        set_saved_waypoint(-115.25, 3460.5, 12.75);
        assert_eq!(saved_waypoint(), Some((-115.25, 3460.5, 12.75)));
        clear_saved_waypoint();
        clear_live_pos();
        assert_eq!(live_pos(), None);
        assert_eq!(saved_waypoint(), None);
    }

    #[test]
    fn submit_step_hold_and_finish() {
        let _g = TEST_LOCK.lock().unwrap();
        cancel_pending();
        assert!(!has_pending());

        let seq = submit(-74.0, 3598.0, None, 1.5, 2);
        assert!(has_pending());

        // Frame 0: initial teleport, should_report=true, remaining 2 -> 1
        assert_eq!(step_pending(), Some((seq, -74.0, 3598.0, None, 1.5, true)));
        assert!(has_pending());

        // Frame 1: hold 1, should_report=false, remaining 1 -> 0
        assert_eq!(step_pending(), Some((seq, -74.0, 3598.0, None, 1.5, false)));
        assert!(has_pending());

        // Frame 2: hold 2, should_report=false, remaining 0 -> cleared
        assert_eq!(step_pending(), Some((seq, -74.0, 3598.0, None, 1.5, false)));
        assert!(!has_pending());
        assert_eq!(step_pending(), None);

        finish(seq, Ok((-74.0, 3598.0, 18.0)));
        assert_eq!(
            wait_for(seq, Duration::from_millis(50)),
            Some(Ok((-74.0, 3598.0, 18.0)))
        );
    }
}
