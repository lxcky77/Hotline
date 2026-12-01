//! The presenter's side: lists of our own for the menu, run right behind the
//! present's copy list and before `Present`, the same way the copy list
//! runs (sent ahead with it, or run and waited for with it).
//!
//! With the switch off (or the menu hidden) [`Drawer::record`] is never
//! called, and a drawer holds no card object at all. On a removed device or
//! any failure it goes quiet for the rest of the run: the title's frames are
//! never touched by it, and nothing panics.

use std::sync::atomic::Ordering;
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::paint::{MAX_SLOTS, Painter};
use super::font::{self, Baked};
use super::look::{layout, quads, quarters};
use super::{COST, CPU_NS, Change, DRAWN, Quad, REBUILDS, View, change};
use crate::host::{FINISHED, Host, HostList};

/// What the layout and quads were made for.
struct Made {
    generation: u64,
    size: (u32, u32),
    quads: Vec<Quad>,
    /// Which rebuild made these quads (from 1). The painter's slots are keyed
    /// by this, not by the view's `generation`: a resize or a scale change
    /// makes new quads under the same view generation.
    layout_generation: u64,
}

/// The quads for the view as last asked for, and the count of rebuilds.
pub(super) struct MadeCache {
    made: Option<Made>,
    rebuilds: u64,
}

impl MadeCache {
    pub(super) const fn new() -> MadeCache {
        MadeCache { made: None, rebuilds: 0 }
    }

    /// The quads for `view` (generation `generation`) on a `size` back buffer
    /// with the atlas of its scale; remade, with a new `layout_generation`,
    /// when the view or the size changed.
    fn get(&mut self, generation: u64, view: &View, baked: &Baked, size: (u32, u32)) -> &Made {
        let stale = self.made.as_ref().is_none_or(|m| m.generation != generation || m.size != size);
        if stale {
            let q = quads(&layout(view, baked, size), baked);
            self.rebuilds += 1;
            self.made = Some(Made { generation, size, quads: q, layout_generation: self.rebuilds });
        }
        self.made.as_ref().expect("made just above")
    }

    /// Rebuilds so far.
    #[cfg(test)]
    pub(super) fn rebuilds(&self) -> u64 {
        self.rebuilds
    }

    /// (test) The slot generation `get` gives.
    #[cfg(test)]
    pub(super) fn slot_generation(&mut self, generation: u64, view: &View, baked: &Baked, size: (u32, u32)) -> u64 {
        self.get(generation, view, baked, size).layout_generation
    }

    /// Records `view` onto `back` on an open list: the one place the painter
    /// is called from, so that its slots are keyed by the layout and never
    /// by the view's generation.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn record(
        &mut self,
        painter: &mut Painter,
        list: &ID3D12GraphicsCommandList,
        slot: usize,
        back: &ID3D12Resource,
        size: (u32, u32),
        (generation, view): (u64, &View),
        baked: &Baked,
        fence: (u64, u64),
    ) -> Result<(), String> {
        let made = self.get(generation, view, baked, size);
        painter.record(list, slot, back, size, baked, &made.quads, made.layout_generation, fence)
    }
}

pub(crate) struct Drawer {
    painter: Option<Painter>,
    /// A list for each draw in the air, and the submission it last flew as
    /// (0: none, or waited for).
    lists: Vec<(HostList, u64)>,
    quiet: bool,
    seen: Option<(DXGI_FORMAT, (u32, u32))>,
    made: MadeCache,
    /// The letters last drawn with: kept while a new scale's are made, so
    /// that a resize does not blank the menu.
    last: Option<std::sync::Arc<Baked>>,
    /// The size at which an atlas thread panicked (tried again at another).
    panicked_at: Option<(u32, u32)>,
}

impl Drawer {
    pub(crate) const fn new() -> Drawer {
        Drawer { painter: None, lists: Vec::new(), quiet: false, seen: None, made: MadeCache::new(), last: None, panicked_at: None }
    }

    /// Card objects held (none until the first draw).
    #[cfg(test)]
    pub(crate) fn resources(&self) -> usize {
        self.lists.len() + self.painter.as_ref().map_or(0, |p| 1 + p.resources())
    }

    /// Records the menu onto `back` (the swap chain's buffer of `size` and
    /// `format`, in the PRESENT state) on a list of ours, closed. Returns the
    /// list's number for [`Self::list`], or `None` when nothing is to be run.
    pub(crate) fn record(&mut self, host: &Host, back: &ID3D12Resource, format: DXGI_FORMAT, size: (u32, u32)) -> Option<usize> {
        if self.quiet || !super::shown() {
            return None;
        }
        let began = Instant::now();
        // Not the title's: the frame recorder leaves it out (as the numbers box's).
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            self.go_quiet(&format!("the device was removed ({e})"));
            return None;
        }
        let (generation, view) = super::current()?;
        // The letters of this scale: made on a thread of their own; nothing is
        // drawn until they are there (the first opening, a new size).
        if self.panicked_at.is_some_and(|at| at != size) {
            font::forget_panicked(quarters(size));
            self.panicked_at = None;
        }
        let baked = match font::get(quarters(size)) {
            // The new scale's are being made: the old picture stays.
            None => self.last.clone()?,
            Some(Err(e)) if e == font::PANICKED => {
                self.panicked_at = Some(size);
                return None;
            }
            Some(Ok(baked)) => {
                self.last = Some(baked.clone());
                baked
            }
            Some(Err(e)) => {
                self.go_quiet(&format!("no letters: {e}"));
                return None;
            }
        };
        let now = (format, size);
        let how = change(self.seen, now);
        self.seen = Some(now);
        if how == Change::Format || self.painter.is_none() {
            // After a format change nothing is in the air (the buffers were
            // made again behind a settle); the old painter goes at once.
            if how == Change::Format {
                REBUILDS.fetch_add(1, Ordering::Relaxed);
            }
            self.painter = None;
            match Painter::new(&host.device, format, host.timestamp_frequency()) {
                Ok(p) => self.painter = Some(p),
                Err(e) => {
                    self.go_quiet(&format!("no pipeline: {e}"));
                    return None;
                }
            }
        }
        let finished = FINISHED.load(Ordering::Acquire);
        let slot = match self.lists.iter().position(|(_, flown)| *flown <= finished) {
            Some(i) => i,
            None if self.lists.len() < MAX_SLOTS => {
                let list = match host.new_list() {
                    Ok(l) => l,
                    Err(e) => {
                        self.go_quiet(&format!("no list: {e}"));
                        return None;
                    }
                };
                list.close();
                self.lists.push((list, 0));
                self.lists.len() - 1
            }
            // Every list is still in the air: the menu skips this frame.
            None => return None,
        };
        let list = &self.lists[slot].0;
        list.reset();
        // Do not call `list.keep(back)`: the swap chain owns back buffers until
        // `ResizeBuffers` (which always calls `settle_now(WHY_SYNC)` first), and
        // retaining COM references in `HostList::deferred` breaks `ResizeBuffers`.
        let painter = self.painter.as_mut()?;
        let newest = self.lists.iter().map(|(_, flown)| *flown).max().unwrap_or(0);
        let recorded = self.made.record(painter, &list.list, slot, back, size, (generation, &view), &baked, (finished, newest));
        list.close();
        self.lists[slot].1 = 0;
        if let Err(e) = recorded {
            self.go_quiet(&e);
            return None;
        }
        COST[CPU_NS].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        COST[DRAWN].fetch_add(1, Ordering::Relaxed);
        Some(slot)
    }

    /// The closed list of a [`Self::record`].
    pub(crate) fn list(&self, slot: usize) -> &HostList {
        &self.lists[slot].0
    }

    /// The list flew as submission `flown` (not waited for).
    pub(crate) fn flew(&mut self, slot: usize, flown: u64) {
        self.lists[slot].1 = flown;
    }

    /// Releases any deferred references held on menu command lists before
    /// `IDXGISwapChain::ResizeBuffers`. The caller must have settled all
    /// in-flight submissions (`settle_now(WHY_SYNC)`) first.
    pub(crate) fn resizing(&mut self) {
        if self.quiet {
            self.lists.clear();
            return;
        }
        for (list, flown) in &mut self.lists {
            list.reset();
            list.close();
            *flown = 0;
        }
    }

    /// Cost of running it, for the frame line.
    pub(crate) fn add_cpu(&self, began: Instant) {
        COST[CPU_NS].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    fn go_quiet(&mut self, why: &str) {
        self.quiet = true;
        // (Not dropped here: a list of ours may be in the air; the objects go with the presenter.)
        tracing::warn!(why, "mod menu in the frame: stopped for this run; the title's frames are untouched");
    }
}
