use super::*;

impl Batch {
    pub(super) fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let end = address + len;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if self.ahead.get(&key).is_some_and(|&(from, to)| from <= address && end <= to) {
            return;
        }
        match self.index.get(&key) {
            Some(&at) => {
                let r = &mut self.refreshes[at];
                let was = (r.1, r.2);
                (r.1, r.2) = (r.1.min(address), r.2.max(end));
                // What it covers now and did not.
                if let Some(keyed) = self.keyed.as_deref_mut() {
                    if r.1 < was.0 {
                        keyed.refreshes.note(key, r.1, was.0);
                    }
                    if r.2 > was.1 {
                        keyed.refreshes.note(key, was.1, r.2);
                    }
                }
            }
            None => {
                self.index.insert(key, self.refreshes.len());
                self.refreshes.push((shadow.clone(), address, end));
                if let Some(keyed) = self.keyed.as_deref_mut() {
                    keyed.refreshes.note(key, address, end);
                }
            }
        }
    }

    /// A fill not done yet ([`wide_fills`]).
    pub(super) fn push_fill(&mut self, dst: usize, src: usize, len: usize) {
        if let Some(keyed) = self.keyed.as_deref_mut() {
            keyed.fills.note(self.fills.len(), src, src.saturating_add(len));
        }
        self.fills.push((dst, src, len));
    }

    /// A texture due ([`Batch::refresh_textures`]).
    pub(super) fn push_due(&mut self, staging: std::sync::Arc<crate::texture::Staging>) {
        if let Some(keyed) = self.keyed.as_deref_mut() {
            let (at, len) = staging.memory();
            keyed.due.note(self.due.len(), at, at.saturating_add(len));
        }
        self.due.push(staging);
    }

    /// `ahead[key] = range`.
    pub(super) fn ahead_insert(&mut self, key: usize, range: (usize, usize)) {
        if self.ahead.insert(key, range) != Some(range)
            && let Some(keyed) = self.keyed.as_deref_mut()
        {
            keyed.ahead.note(key, range.0, range.1);
        }
    }

    /// Before shaders are given a range of `shadow`'s copy: its pending
    /// refresh is done, the others stay pending.
    pub(super) fn flush_one(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) {
        // From here on it is refreshed around what the shaders write. (What
        // is in front of all the steps was, up to here.)
        if !self.front {
            self.ahead.remove(&(std::sync::Arc::as_ptr(shadow) as usize));
        }
        let Some(at) = self.index.remove(&(std::sync::Arc::as_ptr(shadow) as usize)) else {
            return;
        };
        let (shadow, from, to) = self.refreshes.swap_remove(at);
        // The last entry took its place.
        if let Some(moved) = self.refreshes.get(at) {
            self.index.insert(std::sync::Arc::as_ptr(&moved.0) as usize, at);
        }
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        if !(crate::watch::light() && shadow.nothing_new(from, to - from)) {
            Self::update(&shadow, from, to);
        }
        #[cfg(feature = "diagnostics")]
        {
            let ns = started.elapsed().as_nanos() as u64;
            SPLIT[6].fetch_add(ns, Ordering::Relaxed);
            SPLIT[9].fetch_add(ns, Ordering::Relaxed);
            SPLIT[10].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Brings `[from, to)` of a copy up to date, timed.
    pub(super) fn update(shadow: &crate::shadow::Shadow, from: usize, to: usize) {
        let started = std::time::Instant::now();
        let _one = crate::timeline::span("a copy's refresh");
        let copied = shadow.update(from, to - from);
        #[cfg(feature = "diagnostics")]
        {
            let ns = started.elapsed().as_nanos() as u64;
            REFRESH_SPLIT[2].fetch_add(ns, Ordering::Relaxed);
            REFRESH_SPLIT[3].fetch_add(1, Ordering::Relaxed);
            REFRESH_SPLIT[4].fetch_max(ns, Ordering::Relaxed);
        }
        let us = started.elapsed().as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::range(from, to - from, us, 0);
        PREPARING[0].fetch_add(us, Ordering::Relaxed);
        PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
    }

    /// Whether `staging` is still to be refreshed in this submission (and
    /// notes it refreshed), as one that reads all of title memory: any write
    /// of ours makes it due again.
    pub(super) fn texture_due<T>(&mut self, staging: &std::sync::Arc<T>) -> bool {
        self.texture_due_at(staging, (0, usize::MAX))
    }

    /// [`Batch::texture_due`] of a texture reading `(at, len)` of title
    /// memory, which is noted with it.
    pub(super) fn texture_due_at<T>(&mut self, staging: &std::sync::Arc<T>, (at, len): (usize, usize)) -> bool {
        let key = std::sync::Arc::as_ptr(staging) as *const () as usize;
        let range = (at, at.saturating_add(len));
        let was = self.textures.insert(key, range);
        if was != Some(range)
            && let Some(keyed) = self.keyed.as_deref_mut()
        {
            keyed.textures.note(key, range.0, range.1);
        }
        was.is_none()
    }

    /// Before a step that writes title memory: pending refreshes are done
    /// first, and textures are checked again after it.
    pub(super) fn title_written(&mut self) {
        self.flush();
        self.ahead.clear();
        self.textures.clear();
        if let Some(keyed) = self.keyed.as_deref_mut() {
            keyed.ahead.clear();
            keyed.textures.clear();
        }
    }

    /// As in Vice-Tay #388, preserve earlier refreshes outside a known write.
    /// Mapped physical pages may be visible at other addresses.
    pub(super) fn title_wrote(&mut self, dst: usize, len: usize, keep: bool) {
        if !keep || self.ahead.is_empty() || crate::inplace::shown_bytes(dst, len).is_some() {
            self.title_written();
            return;
        }
        self.flush();
        self.textures.clear();
        if let Some(keyed) = self.keyed.as_deref_mut() {
            keyed.textures.clear();
        }
        let end = dst.saturating_add(len);
        #[cfg(feature = "diagnostics")]
        let examined = self.ahead.len();
        self.ahead.retain(|_, &mut (from, to)| len == 0 || to <= dst || end <= from);
        #[cfg(feature = "diagnostics")]
        {
            KEPT_AHEAD[0].fetch_add(examined as u64, Ordering::Relaxed);
            KEPT_AHEAD[1].fetch_add(self.ahead.len() as u64, Ordering::Relaxed);
        }
    }

    /// Before a copy of ours writes title memory `[dst, dst + len)`
    /// ([`crate::perf::WRITTEN_AT`]; in place of [`Batch::fill`] and
    /// [`Batch::title_wrote`]): the pending fills are done first only if one
    /// reads those bytes, the pending refreshes only if one reads them, the
    /// textures due only if one reads them, and only the `ahead` spans and
    /// the refreshed textures over them are forgotten (those are checked
    /// again after it). Pages the title shows at another address too (or an
    /// empty write) do all of it, as before: a write through one address is
    /// a write of the bytes the other shows.
    ///
    /// After trustno1-coder/VIctory-NVIDIA pull request #3524, commits
    /// a8ef506 and fc05a1b5 (Maverick0351a): 32-46 full flushes a frame on an
    /// RTX 5080 Laptop, frame preparing 151-172 ms there with the commit's
    /// sibling; then 25-31 a frame left, from textures every own write
    /// made due again.
    pub(super) fn title_written_at(&mut self, dst: usize, len: usize) {
        let end = dst.saturating_add(len);
        if len == 0 || crate::inplace::has_alias(dst, end) {
            WRITTEN_AT[0].fetch_add(1, Ordering::Relaxed);
            self.fill();
            self.title_written();
            return;
        }
        if self.keyed.is_some() && Where::narrow(dst, end) {
            self.title_written_keyed(dst, end);
            return;
        }
        let over = |from: usize, to: usize| from < end && dst < to;
        if self.fills.iter().any(|&(_, src, n)| over(src, src.saturating_add(n))) {
            self.fill();
        }
        if self.refreshes.iter().any(|r| over(r.1, r.2)) {
            WRITTEN_AT[1].fetch_add(1, Ordering::Relaxed);
            self.flush();
        } else if self.due.iter().any(|staging| {
            let (at, len) = staging.memory();
            over(at, at.saturating_add(len))
        }) {
            WRITTEN_AT[1].fetch_add(1, Ordering::Relaxed);
            self.refresh_textures();
        } else {
            WRITTEN_AT[2].fetch_add(1, Ordering::Relaxed);
        }
        self.ahead.retain(|_, &mut (from, to)| !over(from, to));
        self.textures.retain(|_, &mut (from, to)| !over(from, to));
    }

    /// [`Batch::title_written_at`] of `[dst, end)` (not empty, no alias)
    /// with [`crate::perf::CHEAP_PREP`]: the pending fills, refreshes and
    /// textures and the kept ranges and textures it touches are found through
    /// [`Batch::keyed`] ([`Where`]: all those that overlap, and maybe others,
    /// each checked as the walk checks it), not by a walk over all of them.
    /// The same is done first and the same is forgotten, in the same order;
    /// `ahead` and `textures` are never walked in order, so which way their
    /// entries go makes no difference.
    pub(super) fn title_written_keyed(&mut self, dst: usize, end: usize) {
        let over = |from: usize, to: usize| from < end && dst < to;
        let pending = (self.fills.len() + self.refreshes.len() + self.due.len() + self.ahead.len() + self.textures.len()) as u64;
        let mut looked = 0u64;
        // (A fill done changes neither the refreshes nor the textures due.)
        let (fills, refreshes, due) = {
            let keyed = self.keyed.as_deref().expect("keyed");
            let fills = keyed.fills.find(dst, end, |i| {
                looked += 1;
                self.fills.get(i).is_some_and(|&(_, src, n)| over(src, src.saturating_add(n)))
            });
            let refreshes = keyed.refreshes.find(dst, end, |key| {
                looked += 1;
                self.index.get(&key).and_then(|&at| self.refreshes.get(at)).is_some_and(|r| over(r.1, r.2))
            });
            let due = !refreshes
                && keyed.due.find(dst, end, |i| {
                    looked += 1;
                    self.due.get(i).is_some_and(|staging| {
                        let (at, len) = staging.memory();
                        over(at, at.saturating_add(len))
                    })
                });
            (fills, refreshes, due)
        };
        if fills {
            self.fill();
        }
        if refreshes {
            WRITTEN_AT[1].fetch_add(1, Ordering::Relaxed);
            self.flush();
        } else if due {
            WRITTEN_AT[1].fetch_add(1, Ordering::Relaxed);
            self.refresh_textures();
        } else {
            WRITTEN_AT[2].fetch_add(1, Ordering::Relaxed);
        }
        let mut gone = std::mem::take(&mut self.keyed.as_deref_mut().expect("keyed").gone);
        gone.clear();
        self.keyed.as_deref().expect("keyed").ahead.find(dst, end, |key| {
            looked += 1;
            if self.ahead.get(&key).is_some_and(|&(from, to)| over(from, to)) {
                gone.push(key);
            }
            false
        });
        for key in gone.drain(..) {
            self.ahead.remove(&key);
        }
        self.keyed.as_deref().expect("keyed").textures.find(dst, end, |key| {
            looked += 1;
            if self.textures.get(&key).is_some_and(|&(from, to)| over(from, to)) {
                gone.push(key);
            }
            false
        });
        for key in gone.drain(..) {
            self.textures.remove(&key);
        }
        self.keyed.as_deref_mut().expect("keyed").gone = gone;
        KEYED[0].fetch_add(1, Ordering::Relaxed);
        KEYED[1].fetch_add(looked, Ordering::Relaxed);
        KEYED[2].fetch_add(pending, Ordering::Relaxed);
    }

    /// Before the steps of `runs` ([`refresh_front`]), a new part of the
    /// submission beginning at each of `parts`.
    pub(super) fn refresh_front(&mut self, runs: &[&HostList], parts: &[usize]) {
        let mut due = Vec::new();
        let textures = &mut self.textures;
        let keyed = &mut self.keyed;
        // `prep_split`: every step of every list walked for the spans.
        let gathering = crate::prepsplit::sub(crate::prepsplit::sub::FRONT_SPANS);
        let spans = collect_front_spans(runs, parts, |staging| {
            let (at, len) = staging.memory();
            let key = std::sync::Arc::as_ptr(staging) as *const () as usize;
            if wide_textures() {
                let range = (at, at.saturating_add(len));
                let was = textures.insert(key, range);
                if was != Some(range)
                    && let Some(keyed) = keyed.as_deref_mut()
                {
                    keyed.textures.note(key, range.0, range.1);
                }
                if was.is_none() {
                    due.push(staging.clone());
                }
            }
        });
        self.front = true;
        for (shadow, from, to) in &spans {
            self.ahead_insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
        }
        drop(gathering);
        #[cfg(feature = "diagnostics")]
        {
            FLUSHES[0].fetch_add(1, Ordering::Relaxed);
            FLUSHES[1].fetch_add(spans.len() as u64, Ordering::Relaxed);
        }
        let _flush = crate::timeline::span("refreshes of copies");
        let started = std::time::Instant::now();
        let before = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed));
        // Those known to copy nothing are said so here, unless they are very
        // many: then beside the others.
        const FEW: usize = 256;
        let mut spans = spans;
        let many = spans.len() > FEW;
        if !many {
            #[cfg(feature = "diagnostics")]
            let (all, told) = (spans.len(), std::time::Instant::now());
            retain_changed(&mut spans);
            #[cfg(feature = "diagnostics")]
            {
                FLUSHES[2].fetch_add((all - spans.len()) as u64, Ordering::Relaxed);
                REFRESH_SPLIT[7].fetch_add(told.elapsed().as_nanos() as u64, Ordering::Relaxed);
                REFRESH_SPLIT[8].fetch_add(all as u64, Ordering::Relaxed);
            }
        }
        let ahead = spans.len() > 1;
        if ahead {
            let ranges: Vec<(usize, usize)> = spans.iter().filter(|r| r.0.asked_ahead()).map(|r| (r.1, r.2)).collect();
            crate::watch::ask_ahead(&ranges);
        }
        // The view memory only guarding answers, guarded once here and not by
        // each span's thread under the guards' one lock (`VICTORY_GUARD_FIRST`,
        // off unless `1`; after trustno1-coder/VIctory-NVIDIA#4247).
        if spans.len() > 1 && crate::watch::guard_first_on() {
            let mut ranges: Vec<(usize, usize)> = spans.iter().filter(|r| !r.0.in_place()).map(|r| (r.1, r.2)).collect();
            crate::watch::guard_first(&mut ranges);
        }
        #[cfg(feature = "diagnostics")]
        FLUSHES[3].fetch_add(spans.len() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        let spread = SpreadTimed(std::time::Instant::now());
        // With `VICTORY_REFRESH_BATCH` (trustno1-coder/VIctory-NVIDIA#59):
        // the textures in groups, a group under one take of the mapping lock.
        let group = crate::perf::refresh_group();
        let groups = due.len().div_ceil(group);
        let chunked = many && crate::watch::journal_batch();
        let span_jobs = if chunked { spans.len().div_ceil(NOTHING_NEW_CHUNK) } else { spans.len() };
        let place = if chunked { crate::shadow::Fanout::FrontChunked } else { crate::shadow::Fanout::Front };
        crate::shadow::wide_each_from_at(place, span_jobs + groups, groups, crate::shadow::wide_chunk(), move |i| {
            // The textures first: they are the longer pieces.
            let Some(i) = i.checked_sub(groups) else {
                #[cfg(feature = "diagnostics")]
                let checked = std::time::Instant::now();
                if group == 1 {
                    due[i].refresh();
                } else {
                    crate::texture::refresh_group(&due[crate::texture::group_range(due.len(), group, i)]);
                }
                #[cfg(feature = "diagnostics")]
                {
                    let ns = checked.elapsed().as_nanos() as u64;
                    REFRESH_SPLIT[0].fetch_add(ns, Ordering::Relaxed);
                    REFRESH_SPLIT[1].fetch_add((due.len() - i * group).min(group) as u64, Ordering::Relaxed);
                    REFRESH_SPLIT[5].fetch_max(ns, Ordering::Relaxed);
                }
                return;
            };
            if chunked {
                let start = i * NOTHING_NEW_CHUNK;
                update_changed_chunk(&spans[start..(start + NOTHING_NEW_CHUNK).min(spans.len())]);
                return;
            }
            let (shadow, from, to) = &spans[i];
            if many && shadow.nothing_new(*from, *to - *from) {
                #[cfg(feature = "diagnostics")]
                FLUSHES[2].fetch_add(1, Ordering::Relaxed);
                return;
            }
            Self::update(shadow, *from, *to);
        });
        #[cfg(feature = "diagnostics")]
        drop(spread);
        if ahead {
            crate::watch::ask_ahead_done();
        }
        // The time counted is the time it took, not the threads' sum.
        let took = started.elapsed().as_micros() as u64;
        let summed = [
            PREPARING[0].load(Ordering::Relaxed).saturating_sub(before[0]),
            PREPARING[2].load(Ordering::Relaxed).saturating_sub(before[1]),
        ];
        PREPARING[2].fetch_sub(summed[1], Ordering::Relaxed);
        PREPARING[0].fetch_sub(summed[0], Ordering::Relaxed);
        PREPARING[0].fetch_add(took, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        SPLIT[6].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Before the steps of `runs` ([`ahead_of_writes`]); copies and fills
    /// that `taken` names are not done on the CPU.
    pub(super) fn refresh_ahead(&mut self, runs: &[&HostList], taken: impl Fn(&HostList, usize) -> bool) {
        // `prep_split`: the steps walked for the spans.
        let gathering = crate::prepsplit::sub(crate::prepsplit::sub::FRONT_SPANS);
        let mut copies: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
        let mut touches = Vec::new();
        'steps: for list in runs {
            for (i, step) in list.deferred().copies.iter().enumerate() {
                touches.push(match step {
                    Step::Refresh(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        copies.entry(key).or_insert_with(|| shadow.clone());
                        Touch::Refresh(key, *at, *at + *len)
                    }
                    Step::GpuWrite(shadow, ..) => Touch::Write(std::sync::Arc::as_ptr(shadow) as usize),
                    Step::Copy(..) if taken(list, i) => Touch::Nothing,
                    Step::Copy(..) | Step::Run(_) | Step::Placed(_) => break 'steps,
                    _ => Touch::Nothing,
                });
            }
        }
        let due: Vec<_> = written_spans(touches.into_iter())
            .into_iter()
            .filter_map(|(key, from, to)| Some((copies.get(&key)?.clone(), from, to)))
            .collect();
        for (shadow, from, to) in &due {
            self.ahead_insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
        }
        drop(gathering);
        #[cfg(feature = "diagnostics")]
        let began = std::time::Instant::now();
        let started = std::time::Instant::now();
        let before = PREPARING[0].load(Ordering::Relaxed);
        if crate::watch::journal_batch() {
            crate::shadow::wide_each_at(crate::shadow::Fanout::Ahead, due.len().div_ceil(NOTHING_NEW_CHUNK), move |i| {
                let start = i * NOTHING_NEW_CHUNK;
                update_changed_chunk(&due[start..(start + NOTHING_NEW_CHUNK).min(due.len())]);
            });
        } else {
            crate::shadow::wide_each_at(crate::shadow::Fanout::Ahead, due.len(), move |i| {
                let (shadow, from, to) = &due[i];
                if !shadow.nothing_new(*from, *to - *from) {
                    Self::update(shadow, *from, *to);
                }
            });
        }
        // The time counted is the time it took, not the threads' sum.
        let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            let ns = began.elapsed().as_nanos() as u64;
            SPLIT[6].fetch_add(ns, Ordering::Relaxed);
            SPLIT[9].fetch_add(ns, Ordering::Relaxed);
        }
    }

    /// The fills noted are done.
    pub(super) fn fill(&mut self) {
        // Below this many the threads cost more than they save.
        const FEW: usize = 96;
        const PART: usize = 64;
        if self.fills.is_empty() {
            return;
        }
        if let Some(keyed) = self.keyed.as_deref_mut() {
            keyed.fills.clear();
        }
        let started = std::time::Instant::now();
        if self.fills.len() < FEW {
            for (dst, src, len) in self.fills.drain(..) {
                copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
        } else {
            let fills = std::mem::take(&mut self.fills);
            crate::shadow::wide_each_at(crate::shadow::Fanout::Fills, fills.len().div_ceil(PART), move |i| {
                for &(dst, src, len) in fills.iter().skip(i * PART).take(PART) {
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                }
            });
        }
        let took = started.elapsed();
        PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        SPLIT[7].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    }

    /// The textures due are brought up to date.
    pub(super) fn refresh_textures(&mut self) {
        if let Some(keyed) = self.keyed.as_deref_mut() {
            keyed.due.clear();
        }
        if self.due.len() < 2 || !wide_textures() {
            self.due.drain(..).for_each(|staging| staging.refresh());
            return;
        }
        let _textures = crate::timeline::span("textures brought up to date");
        // The time counted is the time it took, not the threads' sum.
        let started = std::time::Instant::now();
        let before = PREPARING[2].load(Ordering::Relaxed);
        let due = std::mem::take(&mut self.due);
        let group = crate::perf::refresh_group();
        if group == 1 {
            crate::shadow::wide_each_at(crate::shadow::Fanout::Textures, due.len(), move |i| due[i].refresh());
        } else {
            crate::shadow::wide_each_at(crate::shadow::Fanout::Textures, due.len().div_ceil(group), move |i| {
                crate::texture::refresh_group(&due[crate::texture::group_range(due.len(), group, i)]);
            });
        }
        let summed = PREPARING[2].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[2].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
    }

    pub(super) fn flush(&mut self) {
        self.refresh_textures();
        self.index.clear();
        // (`flush_all` leaves none.)
        if let Some(keyed) = self.keyed.as_deref_mut() {
            keyed.refreshes.clear();
        }
        if self.refreshes.is_empty() {
            return;
        }
        #[cfg(feature = "diagnostics")]
        let (began, all) = (std::time::Instant::now(), self.refreshes.len());
        let _flush = crate::timeline::span("refreshes of copies");
        self.flush_all();
        #[cfg(feature = "diagnostics")]
        {
            SPLIT[6].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
            FLUSHES[0].fetch_add(1, Ordering::Relaxed);
            FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
        }
    }

    pub(super) fn flush_all(&mut self) {
        // Most of a flush's copies are as they were: they are told so here,
        // from what the submission's asking found, before anything is asked
        // and any thread woken. (Thousands of them, the heap's buffer views
        // once a frame: on the threads, below.)
        const FEW: usize = 256;
        let light = crate::watch::light();
        if light && self.refreshes.len() <= FEW {
            let started = std::time::Instant::now();
            #[cfg(feature = "diagnostics")]
            let all = self.refreshes.len();
            retain_changed(&mut self.refreshes);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                FLUSHES[2].fetch_add((all - self.refreshes.len()) as u64, Ordering::Relaxed);
                REFRESH_SPLIT[7].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                REFRESH_SPLIT[8].fetch_add(all as u64, Ordering::Relaxed);
            }
        }
        // One write-watch asking for the copies that lie close together,
        // not one per copy.
        let ahead = self.refreshes.len() > 1;
        if ahead {
            let started = std::time::Instant::now();
            let ranges: Vec<(usize, usize)> = self
                .refreshes
                .iter()
                .filter(|r| r.0.asked_ahead())
                .map(|r| (r.1, r.2))
                .collect();
            crate::watch::ask_ahead(&ranges);
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if wide_refresh() && self.refreshes.len() >= 4 {
            // Each copy on its own, several at a time: a copy's refresh
            // writes that copy and reads title memory, nothing of another's.
            // The time counted is the time it took, not the threads' sum.
            let started = std::time::Instant::now();
            let before = PREPARING[0].load(Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            FLUSHES[3].fetch_add(self.refreshes.len() as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            let _spread = SpreadTimed(std::time::Instant::now());
            if light {
                // A number to a free thread, not a job to each copy.
                let refreshes = std::mem::take(&mut self.refreshes);
                let chunked = refreshes.len() > FEW && crate::watch::journal_batch();
                let jobs = if chunked { refreshes.len().div_ceil(NOTHING_NEW_CHUNK) } else { refreshes.len() };
                let place = if chunked { crate::shadow::Fanout::FlushChunked } else { crate::shadow::Fanout::Flush };
                crate::shadow::wide_each_from_at(place, jobs, 0, crate::shadow::wide_chunk(), move |i| {
                    if chunked {
                        let start = i * NOTHING_NEW_CHUNK;
                        update_changed_chunk(&refreshes[start..(start + NOTHING_NEW_CHUNK).min(refreshes.len())]);
                        return;
                    }
                    let (shadow, from, to) = &refreshes[i];
                    if refreshes.len() > FEW && shadow.nothing_new(*from, *to - *from) {
                        #[cfg(feature = "diagnostics")]
                        FLUSHES[2].fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    Self::update(shadow, *from, *to);
                });
            } else {
                let jobs: Vec<Box<dyn FnOnce() + Send>> = self
                    .refreshes
                    .drain(..)
                    .map(|(shadow, from, to)| Box::new(move || Self::update(&shadow, from, to)) as Box<dyn FnOnce() + Send>)
                    .collect();
                crate::shadow::wide_run(jobs);
            }
            let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
            PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        } else {
            for (shadow, from, to) in self.refreshes.drain(..) {
                Self::update(&shadow, from, to);
            }
        }
        if ahead {
            crate::watch::ask_ahead_done();
        }
    }
}
