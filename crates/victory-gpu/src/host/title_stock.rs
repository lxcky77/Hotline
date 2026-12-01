//! Fresh 64 KiB title shadow buffers prepared before the first world.
//! Taking an item transfers ownership permanently: this is not a recycle pool.

use super::{Host, ID3D12Resource, entry_burst};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D12::ID3D12Pageable;
use windows::core::Interface;

const BYTES: u64 = 64 << 10;
const BATCH: usize = 32;

victory_core::launch_var!("VICTORY_TITLE_PREWARM_COUNT", "0", "Title memory blocks prewarmed at launch, at most 3584");

fn count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        std::env::var("VICTORY_TITLE_PREWARM_COUNT")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(0)
            .min(3584)
    })
}

struct Fresh(ID3D12Resource, *mut u8);
// SAFETY: the resource owns the persistent map. No thread accesses its
// bytes until the only owner removes it from stock.
unsafe impl Send for Fresh {}

#[derive(Default)]
pub(super) struct Stock {
    started: AtomicBool,
    stopped: AtomicBool,
    ready: AtomicUsize,
    buffers: Mutex<Vec<Fresh>>,
    /// `entry_burst`: the line that the stock ran out was said.
    out_said: AtomicBool,
    /// `entry_burst`: when a kept trim was last said ([`super::coarse_ms`]),
    /// and the trims kept since.
    kept_said: [std::sync::atomic::AtomicU64; 2],
}

/// What a trim did to the stock.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Trimmed {
    /// Nothing to trim, or no need.
    No,
    /// The stock was dropped (as before).
    Dropped,
    /// `entry_burst` 1 and up: the stock was kept though memory was short.
    Kept,
}

/// With `keep` (`entry_burst` 1 and up) the stock the prewarm made is never
/// dropped: a trim that would have dropped it says `Kept`. Without, as
/// before: a started, not stopped stock is dropped when `short()` (asked
/// only then, as before).
fn trim_stock(stock: &Stock, keep: bool, short: impl FnOnce() -> bool) -> Trimmed {
    if keep {
        if stock.started.load(Relaxed) && stock.ready.load(Relaxed) > 0 && short() {
            return Trimmed::Kept;
        }
        return Trimmed::No;
    }
    if stock.started.load(Relaxed) && !stock.stopped.load(Relaxed) && short() {
        stock.stop();
        return Trimmed::Dropped;
    }
    Trimmed::No
}

/// The shared-memory trim's step for the stock: the bytes given back. With
/// `keep`, none (the stock stays); without, as before.
fn drop_stock(stock: &Stock, keep: bool) -> (u64, Trimmed) {
    let held = stock.ready.load(Relaxed) as u64 * BYTES;
    if keep {
        return (0, if held > 0 { Trimmed::Kept } else { Trimmed::No });
    }
    if stock.started.load(Relaxed) {
        stock.stop();
    }
    (held, if held > 0 { Trimmed::Dropped } else { Trimmed::No })
}

/// The prewarm stops making more: with `keep` (`entry_burst` 1 and up) what
/// it made stays in stock; without, it is dropped (as before).
fn halt(stock: &Stock, keep: bool) {
    if keep {
        stock.stopped.store(true, Relaxed);
    } else {
        stock.stop();
    }
}

/// The PC's available memory in MB, for the lines.
fn available_mb() -> String {
    super::available_physical_ram().map_or("?".to_string(), |b| (b >> 20).to_string())
}

fn room(memory: Option<[u64; 4]>) -> bool {
    memory.is_some_and(|[_, _, budget, used]| {
        budget.saturating_sub(used) >= 128 << 20 && used < budget / 10 * 9
    })
}

impl Stock {
    fn take(&self) -> Option<Fresh> {
        if self.ready.load(Relaxed) == 0 {
            return None;
        }
        let mut slots = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = slots.pop()?;
        self.ready.store(slots.len(), Relaxed);
        Some(fresh)
    }

    /// `entry_burst`: a trim by `what` was refused for the stock
    /// ([`Trimmed::Kept`]): said at most once every 5 s, with the trims kept
    /// since.
    fn say_kept(&self, what: &str) {
        let n = self.kept_said[1].fetch_add(1, Relaxed) + 1;
        let now = super::coarse_ms();
        let last = self.kept_said[0].load(Relaxed);
        if last != 0 && now < last + 5000 {
            return;
        }
        if self.kept_said[0].compare_exchange(last, now.max(1), Relaxed, Relaxed).is_err() {
            return;
        }
        self.kept_said[1].store(0, Relaxed);
        tracing::info!(
            "entry burst: the title stock is kept ({} buffers, {} MB) though {what} asked to trim it ({n} such asks since the last line); {} MB of the PC's memory available",
            self.ready.load(Relaxed),
            (self.ready.load(Relaxed) as u64 * BYTES) >> 20,
            available_mb()
        );
    }

    /// `entry_burst`: says once that the stock is empty.
    fn say_out(&self) {
        if self.ready.load(Relaxed) == 0 && !self.out_said.swap(true, Relaxed) {
            tracing::info!(
                "entry burst: the prewarmed title stock ran out; the next 64 KiB title copies are made one at a time; {} MB of the PC's memory available",
                available_mb()
            );
        }
    }

    fn stop(&self) {
        let unused = {
            let mut slots = self.buffers.lock().unwrap_or_else(|e| e.into_inner());
            self.stopped.store(true, Relaxed);
            self.ready.store(0, Relaxed);
            std::mem::take(&mut *slots)
        };
        drop(unused);
    }
}

impl Host {
    fn fresh_title_batch(&self, n: usize) -> windows::core::Result<Vec<Fresh>> {
        let buffers = (0..n)
            .map(|_| self.create_shared_buffer(BYTES))
            .collect::<windows::core::Result<Vec<_>>>()?;
        let objects = buffers
            .iter()
            .map(|b| b.cast::<ID3D12Pageable>().map(Some))
            .collect::<windows::core::Result<Vec<_>>>()?;
        // SAFETY: all pageables are fresh committed resources on this device.
        unsafe {
            self.device.MakeResident(&objects)?;
        }
        // One mapping fence covers the batch. No descriptor can reference
        // any of these buffers until all allocations and maps succeed.
        super::mapped(&self.device)?;
        buffers
            .into_iter()
            .map(|b| {
                self.map_shared_buffer(b).map(|(b, p)| {
                    crate::othercount::made_as(&self.device, &b, crate::othercount::Class::TitleBuffers, BYTES);
                    Fresh(b, p)
                })
            })
            .collect()
    }

    pub(super) fn start_title_stock(&self) {
        let count = count();
        if count == 0 || !super::wait_resident() || self.title_stock.started.load(Relaxed) {
            return;
        }
        let Some(owner) = super::HOST
            .get()
            .and_then(Option::as_ref)
            .filter(|h| std::ptr::eq(*h, self))
        else {
            return;
        };
        if self.title_stock.started.swap(true, Relaxed) {
            return;
        }
        let start = Instant::now();
        if let Err(e) = std::thread::Builder::new()
            .name("title-prewarm".into())
            .spawn(move || {
                let stock = &owner.title_stock;
                let mut made = 0;
                let reason = loop {
                    if made == count {
                        break "cap";
                    }
                    if start.elapsed() >= Duration::from_secs(8) {
                        break "deadline";
                    }
                    if stock.stopped.load(Relaxed) {
                        break "pressure";
                    }
                    if !room(owner.video_memory()) || !owner.shared_room(BATCH as u64 * BYTES)
                        || crate::residency::pressured()
                        || crate::residency::critical_commit()
                        || super::available_physical_ram().is_none_or(|n| n < 3 << 30)
                    {
                        halt(stock, entry_burst::level() >= 1);
                        break "pressure";
                    }
                    let batch = match owner.fresh_title_batch(BATCH.min(count - made)) {
                        Ok(batch) => batch,
                        Err(error) => {
                            tracing::warn!(%error, "title prewarm batch failed");
                            halt(stock, entry_burst::level() >= 1);
                            break "allocation failed";
                        }
                    };
                    let mut slots = stock.buffers.lock().unwrap_or_else(|e| e.into_inner());
                    if stock.stopped.load(Relaxed) {
                        break "pressure";
                    }
                    made += batch.len();
                    slots.extend(batch);
                    stock.ready.store(slots.len(), Relaxed);
                };
                tracing::info!(
                    count,
                    made,
                    reason,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "title prewarm finished"
                );
                if entry_burst::level() >= 1 {
                    tracing::info!(
                        "entry burst: title prewarm ended ({reason}) with {} buffers in stock, kept until taken; {} MB of the PC's memory available",
                        stock.ready.load(Relaxed),
                        available_mb()
                    );
                }
            })
        {
            tracing::warn!(%e, "could not start title prewarm");
        }
    }

    /// The bytes of buffers the prewarm holds.
    pub(crate) fn title_stock_bytes(&self) -> u64 {
        self.title_stock.ready.load(Relaxed) as u64 * BYTES
    }

    /// Stops the prewarm and drops the buffers it holds; the bytes.
    pub(super) fn drop_title_stock(&self) -> u64 {
        if entry_burst::level() >= 1 {
            let (given, trimmed) = drop_stock(&self.title_stock, true);
            if trimmed == Trimmed::Kept {
                self.title_stock.say_kept("the shared-memory trim");
            }
            return given;
        }
        let held = self.title_stock.ready.load(Relaxed) as u64 * BYTES;
        if self.title_stock.started.load(Relaxed) {
            self.title_stock.stop();
        }
        held
    }

    pub(crate) fn title_shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        if size == BYTES
            && let Some(Fresh(b, p)) = self.title_stock.take()
        {
            if entry_burst::level() >= 1 {
                self.title_stock.say_out();
            }
            return Some((b, p));
        }
        self.ensure_shared_room(size, None);
        crate::shared::note(crate::shared::Site::Stock, size);
        self.placed_title_buffer(size).or_else(|| self.shared_buffer(size))
    }

    /// With `VICTORY_TITLE_BUFFER_HEAPS` (`crate::bufferheaps`): a title
    /// buffer's copy in a heap of ours, mapped. `None`: off, too big, or it
    /// did not work.
    fn placed_title_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        use crate::bufferheaps::{Kind, on};
        if !on(Kind::Title) {
            return None;
        }
        let _timed = crate::winaudit::creating();
        // SAFETY: a buffer's description.
        let placed = unsafe { crate::bufferheaps::buffer(&self.device, Kind::Title, &super::uav_desc(size)) }?;
        let (buffer, data) = self.map_shared_buffer(placed.resource).ok()?;
        if placed.stale {
            // A committed buffer is zeros, and so a copy starts: what is not
            // refreshed is zeros on both its sides.
            // SAFETY: the buffer's own mapped bytes, handed to no one yet.
            unsafe { std::ptr::write_bytes(data, 0, size.max(1) as usize) };
        }
        super::MADE[2].fetch_add(1, Relaxed);
        super::MADE[3].fetch_add(size, Relaxed);
        // (The shared memory is the heap's, counted whole as the heap is made.)
        Some((buffer, data))
    }

    pub(super) fn trim_title_stock(&self, memory: Option<[u64; 4]>) {
        if entry_burst::level() >= 1 {
            let short = || {
                !room(memory)
                    || crate::residency::pressured()
                    || crate::residency::critical_commit()
                    || super::available_physical_ram().is_none_or(|n| n < 3 << 30)
            };
            match trim_stock(&self.title_stock, true, short) {
                Trimmed::Kept => self.title_stock.say_kept("the sweep"),
                Trimmed::Dropped => tracing::info!(
                    "entry burst: the title stock was trimmed by the sweep; {} MB of the PC's memory available",
                    available_mb()
                ),
                Trimmed::No => {}
            }
            return;
        }
        if self.title_stock.started.load(Relaxed)
            && !self.title_stock.stopped.load(Relaxed)
            && (!room(memory)
                || crate::residency::pressured()
                || crate::residency::critical_commit()
                || super::available_physical_ram().is_none_or(|n| n < 3 << 30))
        {
            self.title_stock.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_requires_known_shared_budget_and_slack() {
        assert!(!room(None));
        assert!(!room(Some([0, 0, 0, 0])));
        assert!(!room(Some([0, 0, 127 << 20, 0])));
        assert!(!room(Some([0, 0, 8 << 30, 15 << 29])));
        assert!(room(Some([0, 0, 8 << 30, 4 << 30])));
    }

    /// A stock as the prewarm leaves it: started, `n` buffers counted (no
    /// device objects: only the count is looked at).
    fn started(n: usize) -> Stock {
        let stock = Stock::default();
        stock.started.store(true, Relaxed);
        stock.ready.store(n, Relaxed);
        stock
    }

    #[test]
    fn trims_drop_the_stock_when_off_and_keep_it_when_on() {
        // Off (as before): dropped when short, left when not.
        let stock = started(7);
        assert_eq!(trim_stock(&stock, false, || false), Trimmed::No);
        assert_eq!(stock.ready.load(Relaxed), 7);
        assert_eq!(trim_stock(&stock, false, || true), Trimmed::Dropped);
        assert_eq!(stock.ready.load(Relaxed), 0);
        assert!(stock.stopped.load(Relaxed));
        // On: kept, however short and however often.
        let stock = started(7);
        for _ in 0..3 {
            assert_eq!(trim_stock(&stock, true, || true), Trimmed::Kept);
        }
        assert_eq!(trim_stock(&stock, true, || false), Trimmed::No);
        assert_eq!(stock.ready.load(Relaxed), 7);
        assert!(!stock.stopped.load(Relaxed));
        // A stock never started is never looked at (`short` not asked).
        let stock = Stock::default();
        for keep in [false, true] {
            assert_eq!(trim_stock(&stock, keep, || panic!("asked")), Trimmed::No);
        }
    }

    #[test]
    fn the_shared_trim_step_gives_the_stock_only_when_off() {
        let stock = started(3);
        assert_eq!(drop_stock(&stock, true), (0, Trimmed::Kept));
        assert_eq!(stock.ready.load(Relaxed), 3);
        assert_eq!(drop_stock(&stock, false), (3 * BYTES, Trimmed::Dropped));
        assert_eq!(stock.ready.load(Relaxed), 0);
        assert_eq!(drop_stock(&stock, false), (0, Trimmed::No));
        assert_eq!(drop_stock(&stock, true), (0, Trimmed::No));
    }

    #[test]
    fn a_prewarm_halted_under_pressure_keeps_its_stock_only_when_on() {
        let stock = started(5);
        halt(&stock, true);
        assert!(stock.stopped.load(Relaxed));
        assert_eq!(stock.ready.load(Relaxed), 5);
        // Stopped and kept: the sweep's trim keeps it still.
        assert_eq!(trim_stock(&stock, true, || true), Trimmed::Kept);
        let stock = started(5);
        halt(&stock, false);
        assert!(stock.stopped.load(Relaxed));
        assert_eq!(stock.ready.load(Relaxed), 0);
    }

    #[test]
    fn the_run_out_line_is_said_once_when_empty() {
        let stock = started(1);
        stock.say_out();
        assert!(!stock.out_said.load(Relaxed));
        stock.ready.store(0, Relaxed);
        stock.say_out();
        assert!(stock.out_said.load(Relaxed));
        stock.say_out();
    }

    #[test]
    fn stopping_stock_keeps_issued_buffers_independent_and_mapped() {
        let Some(host) = super::super::host() else {
            return;
        };
        if !super::super::wait_resident() {
            return;
        }
        let stock = Stock::default();
        *stock.buffers.lock().unwrap() = host.fresh_title_batch(3).unwrap();
        stock.ready.store(3, Relaxed);
        let a = stock.take().unwrap();
        let b = stock.take().unwrap();
        stock.stop();
        assert!(stock.take().is_none());
        // SAFETY: the two fresh maps are live and have not been submitted.
        unsafe {
            assert_ne!(a.0.GetGPUVirtualAddress(), b.0.GetGPUVirtualAddress());
            assert_eq!(a.1.read_volatile(), 0);
            a.1.write_volatile(0xa5);
            assert_eq!(b.1.read_volatile(), 0);
            drop(b);
            assert_eq!(a.1.read_volatile(), 0xa5);
        }
    }
}
