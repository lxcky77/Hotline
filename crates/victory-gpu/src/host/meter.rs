use super::*;

/// For the frame-rate line: the five that waited longest.
#[cfg(feature = "diagnostics")]
pub(super) fn log_blame(frames: f64) {
    let all = BLAME.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let wide = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_unstable_by_key(|(_, (_, us, _))| std::cmp::Reverse(*us));
    for ((kind, why, len, from, size), (n, us, at)) in all.into_iter().take(5) {
        // The passes that declare it written, the ones that do so most.
        let mut passes: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
        for ((a, b, _), (n, shaders)) in &wide {
            if *a < at + len && at < *b {
                *passes.entry(shaders).or_default() += n;
            }
        }
        let mut passes: Vec<(&str, u64)> = passes.into_iter().collect();
        passes.sort_unstable_by_key(|p| std::cmp::Reverse(p.1));
        let passes: Vec<String> =
            passes.into_iter().take(5).map(|(shaders, n)| format!("{shaders} {:.1}x", n as f64 / frames)).collect();
        tracing::info!(
            "waited for flights, per frame: {:.1} ms in {:.2} waits for {kind} +{len:#x} (last at {at:#x}), in shader writes declared \
             over {from:#x}+{size:#x} (declared per frame over a megabyte or more there, by shader: {}){}{why}",
            us as f64 / 1e3 / frames,
            n as f64 / frames,
            passes.join(", "),
            match (why.is_empty(), kind) {
                (true, _) => "",
                (_, "title memory changed under shader writes") => "; not put in under them: ",
                _ => "; not done on the card: ",
            },
        );
    }
}

/// For the frame line, beside [`log_under_others`], with the switch on.
pub(super) fn log_from_writers(frames: f64) {
    let n: Vec<u64> = FROM_WRITERS.iter().map(|s| s.swap(0, Ordering::Relaxed)).collect();
    let w: Vec<u64> = TITLE_WROTE.iter().map(|s| s.swap(0, Ordering::Relaxed)).collect();
    if !refresh_from_writers() {
        return;
    }
    let m = crate::shadow::ahead_stats();
    let looks: Vec<u64> = FENCE_LOOKS.iter().map(|s| s.swap(0, Ordering::Relaxed)).collect();
    // The copies of lists the card is done with go, used again or not.
    if let Some(host) = host() {
        // SAFETY: our fence.
        let completed = unsafe { host.fence.GetCompletedValue() };
        release_done(&mut FROM_WRITERS_LISTS.lock().unwrap_or_else(|e| e.into_inner()), completed);
    }
    let f = |i: usize| n[i] as f64 / frames;
    let refused: Vec<String> =
        NotOnCard::ALL.iter().enumerate().map(|(i, why)| format!("{:.2} {}", f(4 + i), why.says())).collect();
    tracing::info!(
        "refreshes under other copies' writes served on the card (VICTORY_REFRESH_FROM_WRITERS on), per frame: {:.1} refreshes \
         in {:.2} submissions, {:.1} KB copied in {:.1} card copies, {:.2} plans made again (flights landed after them), \
         {:.2} of them found nothing under others any more; the title-wrote test, per writer: {:.1} untouched, {:.2} the title \
         wrote the writer's page but not its bytes, {:.2} its bytes, {:.2} could not tell ({:.1} KB compared); marks in windows \
         left alone by refreshes: {:.1} until the copy and its draws are done, {:.1} for older flights that write them, {:.1} KB; \
         {:.1} marks taken whole; the oldest held {} submissions; {} marks, {:.1} KB marked now; the fence looked at again \
         before the refreshes {:.1} times, {:.2} of them moved since the first look, {:.2} marks let go by that look; \
         waited instead: {}",
        f(0),
        f(3),
        f(1) / 1024.0,
        f(2),
        f(4 + NotOnCard::ALL.len()),
        f(5 + NotOnCard::ALL.len()),
        w[0] as f64 / frames,
        w[1] as f64 / frames,
        w[2] as f64 / frames,
        w[3] as f64 / frames,
        w[4] as f64 / 1024.0 / frames,
        m[0] as f64 / frames,
        m[1] as f64 / frames,
        m[2] as f64 / 1024.0 / frames,
        m[3] as f64 / frames,
        m[4],
        m[5],
        m[6] as f64 / 1024.0,
        looks[0] as f64 / frames,
        looks[1] as f64 / frames,
        looks[2] as f64 / frames,
        refused.join(", "),
    );
}

/// For the frame line: [`count_under_others`] and the waits, per frame.
pub(super) fn log_under_others(frames: f64) {
    let sent: Vec<u64> = SENT_UNDER_N.iter().map(|s| s.swap(0, Ordering::Relaxed)).collect();
    if under_others_counted() {
        let waiting = SENT_UNDER.lock().unwrap_or_else(|e| e.into_inner()).len();
        let f = |i: usize| sent[i] as f64 / frames;
        let ratio = |changed: u64, same: u64| if changed + same == 0 { 0.0 } else { changed as f64 / (changed + same) as f64 };
        let saturated = waiting >= SENT_UNDER_MOST || sent[4] > 0;
        tracing::info!(
            "refreshes under other copies' writes that sent title bytes the flight then changed (VICTORY_UNDER_OTHERS_COUNT=1), \
             per frame: {:.2} pieces ({:.1} KB) of {:.2} sent from title memory under them; {:.2} the same after the landing; \
             changed/(changed+same) {:.2}; at the first landing after the send {:.2} changed, {:.2} the same ({:.2}); by later \
             flights of the writer {:.2} changed, {:.2} not; {:.2} not noted (no room), {:.2} not readable; {:.2} with flights \
             landed or settled between the decision and the send (hashed as sent); {} waiting for their writers{}",
            f(1),
            f(2) / 1024.0,
            f(0),
            f(3),
            ratio(sent[1], sent[3]),
            f(6),
            f(7),
            ratio(sent[6], sent[7]),
            f(8),
            f(9),
            f(4),
            f(5),
            f(10),
            waiting,
            if saturated { "; SATURATED: the counts are a lower bound" } else { "" },
        );
    }
    let n: Vec<u64> = UNDER_OTHERS.iter().map(|s| s.swap(0, Ordering::Relaxed)).collect();
    let mut pairs = std::mem::take(&mut *UNDER_PAIRS.lock().unwrap_or_else(|e| e.into_inner()));
    if n[0] == 0 {
        return;
    }
    pairs.sort_unstable_by_key(|p| std::cmp::Reverse(p.2));
    let named = |(copy, (start, len)): (u64, (u64, u64))| {
        if copy == 0 { "texels copied back".to_string() } else { format!("copy #{copy} {start:#x}+{len:#x}") }
    };
    let top: Vec<String> = pairs
        .iter()
        .take(4)
        .map(|p| format!("{} under {} {:.1}x {:.1} KB", named(p.0), named(p.1), p.2 as f64 / frames, p.3 as f64 / 1024.0 / frames))
        .collect();
    let f = |i: usize| n[i] as f64 / frames;
    // Per wait.
    let w = |i: usize| n[i] as f64 / n[5].max(1) as f64;
    tracing::info!(
        "refreshes under other copies' writes in the air, per frame: {:.1} refreshes ({:.2} MB, spanning {:.1} MB) in {:.1} of {:.1} \
         submissions behind flights, {:.1} of them under texels copied back only; most: {}; waited for the writers \
         (VICTORY_REFRESH_WAITS_WRITERS {}): {:.2} waits, {:.2} ms; per wait {:.1} flights in the air, the last writer {:.1} of \
         them in (needed landed), {:.1} landed, {:.1} still in the air after; {:.2} waits only for a landing in hand",
        f(2),
        f(3) / (1 << 20) as f64,
        f(12) / (1 << 20) as f64,
        f(1),
        f(0),
        f(4),
        if top.is_empty() { "none".to_string() } else { top.join(", ") },
        if refresh_waits_writers() { "on" } else { "off" },
        f(5),
        f(6) / 1000.0,
        w(7),
        w(8),
        w(9),
        w(10),
        f(11),
    );
}

/// For the frame-rate line, with [`late`]: what the line of flights did
/// per frame since the last one.
pub(super) fn late_line(frames: f64) {
    if !late() {
        return;
    }
    let s: Vec<f64> = LATE_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "submissions sent ahead per frame: {:.1} in {:.1} settles ({:.1} flights each time), {:.1} ms waiting for the card in them; \
         settled for: a synchronous submission or present {:.1}, the card had run them {:.1}, a wait for a memory value {:.1}, \
         title memory changed under shader writes {:.1}, title memory read {:.1} (by a buffer copy {:.1}, a fill of upload memory {:.1}, \
         a texture {:.1}), a step of ours {:.1}, {} lists in the air {:.1}, \
         bottom-of-pipe writes (VICTORY_LATE_WAIT_WRITES=0) {:.1}, a blocking fence wait {:.1}; \
         {:.1} waits for memory values met by a flight's bottom-of-pipe write, {:.1} fence signals set behind flights",
        s[0],
        s[1],
        if s[1] > 0.0 { s[11] / s[1] } else { 0.0 },
        s[12] / 1000.0,
        s[WHY_SYNC],
        s[WHY_CARD_DONE],
        s[WHY_VALUE],
        s[WHY_STALE],
        s[WHY_READ],
        s[15],
        s[16],
        s[17],
        s[WHY_RUN],
        late_most(),
        s[WHY_MOST],
        s[WHY_WRITES],
        s[WHY_FENCE],
        s[13],
        s[14],
    );
    drain::line(late_most());
    crate::passframe::line(frames);
    crate::throttle::line(frames);
    {
        let w: Vec<f64> = LATE_WAITED.iter().map(|w| w.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        tracing::info!(
            "of the waiting for the card in settles, per frame, by what settled: a synchronous submission or present {:.1} ms, \
             the card had run them {:.1}, a wait for a memory value {:.1}, title memory changed under shader writes {:.1}, \
             title memory read {:.1}, a step of ours {:.1}, lists in the air {:.1}, bottom-of-pipe writes {:.1}, a blocking fence wait {:.1}",
            w[WHY_SYNC],
            w[WHY_CARD_DONE],
            w[WHY_VALUE],
            w[WHY_STALE],
            w[WHY_READ],
            w[WHY_RUN],
            w[WHY_MOST],
            w[WHY_WRITES],
            w[WHY_FENCE],
        );
    }
    if relay() {
        let r: Vec<f64> = RELAY_STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "the relay per frame (VICTORY_RELAY=1): {:.1} flights landed in {:.1} landings by the thread that copies back, \
             beside the submitting thread; that thread waited {:.1} ms for the card with nothing to land and {:.1} ms for \
             fetches of card copies' pieces, and was {:.1} ms landing in all (the frame line's \"copying back\" is its time; \
             \"settles\" above are waits of other threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
        );
        if send::own() {
            let t: Vec<f64> = send::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            let n: Vec<f64> = send::TAKE_NS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
            tracing::info!(
                "taking the sends out per frame: {:.2} ms finding room, {:.2} storing the pairs, {:.2} copying the runs",
                n[0],
                n[1],
                n[2]
            );
            tracing::info!(
                "bytes of submissions' own sent up per frame (VICTORY_SEND_OWN): {:.1} MB in {:.0} runs, {:.0} words in scatters; {:.2} ms \
                 taking them out of the CPU sides",
                t[0] / (1 << 20) as f64,
                t[1],
                t[2],
                t[3] / 1000.0,
            );
        }
        flight::log(frames);
        let t: Vec<f64> = torn::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        if t[0] > 0.0 {
            tracing::info!(
                "fetched pieces checked per frame (VICTORY_FETCH_CHECK): {:.1}, of which {:.2} were not what their flight ended                  with (caught while a later flight was at them, or title bytes went up meanwhile); {:.2} were found whole when                  fetched again",
                t[0],
                t[1],
                t[2],
            );
        }
    }
    crate::land::log(frames);
    #[cfg(feature = "diagnostics")]
    place::constant_snapshots_line(frames);
    if place::on() {
        let t: Vec<f64> = place::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "title buffer copies at their place in the lists, per frame (VICTORY_COPIES_IN_PLACE): {:.1} of {:.1} KB, {:.1} of them out              of what shaders wrote; {:.2} copies into textures out of what shaders wrote",
            t[0],
            t[1] / 1024.0,
            t[2],
            t[3],
        );
    }
    card_steps::log(frames);
    crate::copykeep::line();
    crate::hwrt::report_line(frames);
    if crate::perf::send_free_first() {
        let f: Vec<f64> = FREE_FIRST.iter().map(|f| f.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "submissions cut in front of their first list that waits for flights, per frame (VICTORY_SEND_FREE_FIRST=1): {:.1}, {:.1} lists sent in front of {:.1}",
            f[0],
            f[1],
            f[2]
        );
    }
    crate::picked::log(frames);
    log_under_others(frames);
    log_from_writers(frames);
    #[cfg(feature = "diagnostics")]
    log_blame(frames);
    if late_exact() {
        let [pages, runs, bytes] = crate::shadow::merged_stats().map(|n| n as f64 / frames);
        tracing::info!(
            "title bytes put in under flights' shader writes per frame (VICTORY_LATE_WAIT=2): {pages:.0} pages looked at, \
             {runs:.0} changed runs, {:.2} MB",
            bytes / (1 << 20) as f64
        );
    }
}

/// The split of the preparing, per frame, for the frame-rate line.
#[cfg(feature = "diagnostics")]
pub(super) fn split_line(frames: f64) {
    let [examined, kept] = KEPT_AHEAD.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
    if examined != 0 {
        tracing::info!(
            "refresh ranges after narrow title writes per frame (VICTORY_KEEP_AHEAD): {:.1} kept of {:.1} examined",
            kept as f64 / frames,
            examined as f64 / frames
        );
    }
    let ms: Vec<f64> = SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
    let f: Vec<f64> = FLUSHES.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let e: Vec<f64> = crate::watch::early_asks().iter().map(|&n| n as f64 / frames).collect();
    let a: Vec<f64> = crate::watch::asks().iter().map(|&n| n as f64 / frames).collect();
    let h: Vec<f64> = crate::draw::HEAP_SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
    let s: Vec<f64> = crate::shadow::send_stats().iter().map(|&n| n as f64 / frames).collect();
    crate::perf::set_prep(
        crate::perf::prep::SPLIT,
        &[ms[0], ms[8], ms[1], ms[2], ms[6], ms[7], ms[3], ms[4], ms[5], ms[11], ms[12], ms[13], ms[14], ms[15]],
    );
    tracing::info!(
        "submissions' write-watch askings per frame: {:.0} MB asked for, before ranges near one another were joined (VICTORY_ASK_TIGHT: only those that touch)",
        crate::watch::wanted_kib() as f64 / 1024.0 / frames
    );
    let skips = crate::watch::view_skips();
    if skips != 0 {
        tracing::info!(
            "write-watch askings not made per frame, known views the kernel would refuse (VICTORY_SKIP_VIEW_ASK): {:.0}",
            skips as f64 / frames
        );
    }
    let beside = BESIDE_USED.swap(0, Ordering::Relaxed);
    if beside != 0 {
        tracing::info!(
            "submissions whose one asking was made beside them per frame (VICTORY_ASK_BESIDE): {:.1}, {:.1} more made again after flights landed",
            (beside & 0xffff_ffff) as f64 / frames,
            (beside >> 32) as f64 / frames
        );
    }
    tracing::info!(
        "preparing per frame, the submitting thread: {:.1} ms asking the write watch ({:.1} of them finding what to ask), {:.1} putting the title's bytes under flights' \
         writes, {:.1} in the lists' steps (refreshes {:.1} in {:.0} flushes of {:.0}, {:.0} of them known to copy nothing, {:.0} on \
         several threads, {:.1} one at a time in {:.0} before shader writes; copies and fills {:.1}, the refreshes before copies among them), {:.1} snapshots, {:.1} for copies in the \
         card's memory, {:.1} sending the lists (VICTORY_LIGHT_REFRESH is {}); ahead of these {:.1} waiting for the submission lock, {:.1} \
         planning steps done on the card, {:.1} waiting for flights, {:.1} the heaps' records and what is swept; at the end {:.1} waiting \
         for the heaps' records; asked early by a thread of its own {:.0} pieces of 2 MiB, {:.1} ms (VICTORY_ASK_EARLY)",
        ms[0],
        ms[8],
        ms[1],
        ms[2],
        ms[6],
        f[0],
        f[1],
        f[2],
        f[3],
        ms[9],
        ms[10] * 1e6,
        ms[7],
        ms[3],
        ms[4],
        ms[5],
        if crate::watch::light() { "on" } else { "off" },
        ms[11],
        ms[12],
        ms[13],
        ms[14],
        ms[15],
        e[0],
        e[1] / 1e3,
    );
    {
        let r: Vec<f64> = REFRESH_SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64).collect();
        tracing::info!(
            "refreshes of copies per frame, where their time goes: {:.1} ms from handing them out to the threads to the last done; of all threads' time \
             {:.1} ms in {:.0} refreshes that copy or ask (the longest {:.2} ms), {:.1} ms in {:.0} textures checked beside them (the longest {:.2} ms); \
             {:.1} ms of the submitting thread telling those known to copy nothing before the threads ({:.0} looked at); the rest is those told beside the threads and the handing out",
            r[6] / 1e6 / frames,
            r[2] / 1e6 / frames,
            r[3] / frames,
            r[4] / 1e6,
            r[0] / 1e6 / frames,
            r[1] / frames,
            r[5] / 1e6,
            r[7] / 1e6 / frames,
            r[8] / frames,
        );
    }
    tracing::info!(
        "asking about title memory per frame, all threads: {:.0} kernel askings over {:.0} MB ({:.1} ms, {:.0} pages of 4 KiB found \
         written, {:.0} askings refused); {:.0} questions about holes; view ranges: {:.0} answered by their \
         bits, {:.0} by the guards whole, {:.0} block by block; {:.0} blocks made read-only, {:.0} opened by ourselves; {:.1} ms \
         waiting for the guards, {:.1} ms changing protections; pages taken for the card: {:.1} MB compared, {:.1} MB of them \
         as they were, {:.1} MB to go up in {:.0} runs (VICTORY_SEND_CHANGED). Windows spent {:.2} ms in refused write-watch calls",
        a[0],
        a[1] / 1024.0,
        a[11] / 1e6,
        a[12],
        a[10],
        a[9],
        a[2],
        a[3],
        a[4],
        a[5],
        a[6],
        a[7] / 1e6,
        a[8] / 1e6,
        s[0] / 1048576.0,
        s[1] / 1048576.0,
        s[2] / 1048576.0,
        s[3],
        a[13] / 1e6,
    );
    if let Some(line) = crate::watch::lock_profile_line(frames) {
        tracing::info!("{line}");
    }
    tracing::info!(
        "the pass over the heap's views per frame: {:.1} ms looking at slots, {:.1} their copies' spans and refreshes, {:.1} textures; the \
         first two beside the recording (VICTORY_HEAP_PASS_ASIDE), {:.1} ms waited for at the lists' close",
        h[0],
        h[1],
        h[2],
        aside::WAITED.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames,
    );
}

impl Meter {
    pub(super) fn new() -> Self {
        static PACE_ENABLED: OnceLock<bool> = OnceLock::new();
        let pace_enabled = *PACE_ENABLED.get_or_init(|| {
            std::env::var_os("VICTORY_FRAME_PACE").is_some_and(|value| value == "1")
        });
        let now = std::time::Instant::now();
        Meter {
            since: now,
            frames: 0,
            #[cfg(feature = "diagnostics")]
            copy_stats_frames: 0,
            drawn: crate::draw::drawn(),
            logged: now,
            pace: pace_enabled.then(|| Box::new(pace::Pacer::new())),
            caption: None,
        }
    }

    /// Whether the next frame counted makes the frame-rate line.
    #[cfg(feature = "diagnostics")]
    pub(super) fn line_due(&self) -> bool {
        self.since.elapsed() >= std::time::Duration::from_secs(1)
    }

    /// Counts a presented frame.
    pub(super) fn frame(&mut self, hwnd: HWND) {
        #[cfg(feature = "diagnostics")]
        tracing::debug!(target: "victory_gpu::frame", token = crate::frame::current(), "present");
        #[cfg(feature = "diagnostics")]
        crate::copystat::presented();
        self.frames += 1;
        #[cfg(feature = "diagnostics")]
        {
            self.copy_stats_frames += 1;
        }
        // Reuse the frame meter's clock read, including when pacing is off.
        let now = std::time::Instant::now();
        if let Some(pace) = &mut self.pace {
            pace.presented(now);
        }
        let elapsed = now.duration_since(self.since);
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        if modmenu::log_paused() {
            // The mod menu's "pause stats in the log": the lines below are
            // made as ever (every counter drained, the numbers published),
            // only not written: this thread logs to no one meanwhile.
            let none = tracing::Dispatch::none();
            tracing::dispatcher::with_default(&none, || self.lines(hwnd, now, elapsed));
        } else {
            self.lines(hwnd, now, elapsed);
        }
    }

    /// The frame-rate line and the others of [`Self::frame`], over the
    /// frames counted in `elapsed`.
    pub(super) fn lines(&mut self, hwnd: HWND, now: std::time::Instant, elapsed: std::time::Duration) {
        if let Some(pace) = &mut self.pace {
            let (second, lifetime) = pace.finish_second(now);
            modmenu::publish_pace(second);
            let pace::Summary { frames: n, mean, p50, p90, p99, max, over: [o33, o50, o100], .. } = second;
            tracing::info!(target: "victory_gpu::host",
                "frame pace per second: {n} frames, mean {mean:.1} ms, p50 {p50:.1} ms, p90 {p90:.1} ms, p99 {p99:.1} ms, max {max:.1} ms, over 33 ms {o33}, over 50 ms {o50}, over 100 ms {o100}"
            );
            if let Some(pace::Summary { frames: n, p99, p999, max, over: [_, o50, o100], .. }) = lifetime {
                tracing::info!(target: "victory_gpu::host",
                    "frame pace since start: {n} frames, p99 {p99:.1} ms, p999 {p999:.1} ms, max {max:.1} ms, over 50 ms {o50}, over 100 ms {o100}"
                );
            }
        }
        let drawn = crate::draw::drawn();
        let frames = f64::from(self.frames);
        let fps = frames / elapsed.as_secs_f64();
        let ms = elapsed.as_secs_f64() * 1000.0 / frames;
        let draws = (drawn - self.drawn) as f64 / frames;
        (self.since, self.frames, self.drawn) = (std::time::Instant::now(), 0, drawn);
        // Of a frame, ms preparing submissions and ms waiting for the GPU.
        let [cpu, gpu] = [0, 1].map(|i| {
            SUBMISSION_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames
        });
        // For the mod menu and the control port (`VICTORY_MOD_MENU`,
        // `VICTORY_CONTROL`): a few stores; they start their threads here.
        modmenu::publish(modmenu::Frame { fps, ms, preparing: cpu, gpu, draws }, hwnd.0 as usize);
        let [copy_ms, copy_mb, texture_ms, texture_mb] = [0, 1, 2, 3].map(|i| {
            let scale = if i % 2 == 0 { 1e3 } else { 1e6 };
            PREPARING[i].swap(0, Ordering::Relaxed) as f64 / scale / frames
        });
        let [back_ms, back_mb] = [0, 1].map(|i| {
            COPY_BACK[i].swap(0, Ordering::Relaxed) as f64 / [1e3, 1e6][i] / frames
        });
        // Texture read-backs landed ([`crate::texback::frame_note`]): the
        // "copying back" part's, beside (not in) its own ms and MB.
        let texback = crate::texback::frame_note(frames);
        crate::perf::set_prep(crate::perf::prep::COPIES_MS, &[copy_ms, copy_mb, texture_ms, texture_mb, back_ms, back_mb]);
        let [wait_ms, fetch_mb] = [0, 1].map(|i| COPY_BACK_WAIT[i].swap(0, Ordering::Relaxed) as f64 / [1e3, 1e6][i] / frames);
        crate::perf::set_prep(crate::perf::prep::COPY_BACK_WAIT_MS, &[wait_ms, fetch_mb]);
        let dropped = crate::draw::take_dropped() as f64 / frames;
        modmenu::publish_dropped(dropped);
        let indirect = crate::list::take_indirect() as f64 / frames;
        // Their reasons, taken with them (`VICTORY_DROP_REASONS=1`; else None).
        let drop_reasons = crate::dropwhy::take(frames);
        let mesh_largest = MESH_GROUPS[0].swap(0, Ordering::Relaxed);
        crate::memclass::indirect_largest(mesh_largest as u64);
        let mesh_groups = MESH_GROUPS[1].swap(0, Ordering::Relaxed) as f64 / frames;
        let refused = BUDGET_NOTES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        let biggest = BUDGET_NOTES[1].swap(0, Ordering::Relaxed);
        let shift = crate::indirect::budget_shift();
        tracing::info!(
            "indirect mesh dispatches: the largest group count asked for {mesh_largest} (run: at most 65535), {mesh_groups:.0} groups asked per frame; {refused:.2} indirect records a frame ran empty for want of their list's budget (2^{shift}), the largest cost of one {biggest} (0: under 2^22)"
        );
        crate::indirect::a0_line();
        crate::shadow::exact_line(frames);
        crate::bufpool::line(frames);
        crate::descriptor::sync_line(frames);
        // (Here, under this module's name: the launchers' log keeps the
        // host's frame lines.)
        if let Some(line) = crate::perf::line(frames) {
            tracing::info!("{line}");
        }
        if let Some(line) = crate::tile_lists::line(frames) {
            tracing::info!("{line}");
        }
        tracing::info!("{}", crate::watch::guard_lock_line(frames));
        if let Some(line) = crate::watch::epochs_line(frames) {
            tracing::info!("{line}");
        }
        if let Some(line) = crate::watch::submitwait::line(frames) {
            tracing::info!("{line}");
        }
        if let Some(line) = crate::watch::census_line(frames) {
            tracing::info!("{line}");
        }
        late_line(frames);
        burial::line(frames);
        send_line(frames);
        crate::stretchroute::line(frames);
        crate::queue::behind_line(frames);
        crate::streamline::line(frames);
        if let Some(line) = modmenu::frame::line(frames) {
            tracing::info!("{line}");
        }
        card_clock_line(frames, ms);
        #[cfg(feature = "diagnostics")]
        spans::line(frames);
        crate::shadow::back_line(frames);
        cheap_prep_line(frames);
        if let Some(line) = crate::wcnoback::line(frames) {
            tracing::info!("{line}");
        }
        if let Some(line) = crate::memclass::line(frames) {
            tracing::info!("{line}");
        }
        #[cfg(feature = "diagnostics")]
        split_line(frames);
        // `prep_split`: the preparing's stages over the
        // same frames as the frame line's preparing and copies.
        if let Some(line) = crate::prepsplit::line(frames, cpu, copy_ms, STARTED.load(Ordering::Relaxed)) {
            tracing::info!(target: "victory_gpu::host", "{line}");
        }
        {
            let [passes, pieces, compares] = [0, 1, 2].map(|i| CARD_PASSES[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if passes + compares > 0.0 {
                tracing::info!(
                    "our passes over copies in the card's memory per frame: {passes:.0} hash passes over {pieces:.0} pieces after \
                     ranges were sent up (VICTORY_CARD_REHASH_RUNS=1 joins them: now {}), {compares:.0} compare passes",
                    if rehash_runs() { "on" } else { "off" }
                );
            }
        }
        {
            let [own, asking, still, all] =
                [0, 1, 2, 3].map(|i| crate::texture::REFRESH_WAITS[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
            if all >= 1.0 {
                tracing::info!(
                    "texture refreshes per frame, all threads: {all:.1} ms, of them {own:.1} ms waiting for a texture another thread \
                     is refreshing, {asking:.1} ms asking the write watch and the guards, {still:.1} ms waiting for title memory to \
                     hold still (the runtime remapping it); the rest is reading, hashing and detiling"
                );
            }
            let [through, left, filled, short] =
                [0, 1, 2, 3].map(|i| crate::texture::UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if through + left + filled > 0.0 {
                tracing::info!(
                    "texture refreshes that did not wait for title memory to hold still, per frame (VICTORY_TEXTURE_NO_WAIT=1): \
                     {through:.1} read through the kernel, {left:.1} left for the next refresh (a page was not there), \
                     {filled:.1} first fillings from the pages there (VICTORY_TEXTURE_FILL=0: left empty), {short:.1} of them \
                     with less than was mapped (looked at again)"
                );
            }
            let [deferred, first] = [4, 5].map(|i| crate::texture::UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if deferred + first > 0.0 {
                tracing::info!(
                    "texture refreshes while title memory was remapping, per frame (VICTORY_TEXTURE_NO_WAIT=1, \
                     VICTORY_TEXTURE_FIRST_WAIT on): {deferred:.1} deferred with the staged contents kept, \
                     {first:.1} first fillings that waited for the remap to end"
                );
            }
        }
        {
            let [copies, joined] = [0, 1].map(|i| COPIES_JOINED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if copies > 0.0 {
                tracing::info!(
                    "title buffer copies recorded per frame: {copies:.0}, of them {joined:.0} continue the one before \
                     (VICTORY_JOIN_COPIES=1 makes those one copy with it: now {})",
                    if join_copies() { "on" } else { "off" }
                );
            }
        }
        // Passes over the heap's buffer views for shaders that pick them by index.
        let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
        let picked_ms =
            crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
        // Copies between depth textures and their colour twins, each way.
        let [twin_to_depth, twin_to_colour] =
            [2, 3].map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Depth planes drawn from their twins.
        let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        // Copies in the card's memory (`crate::shadow::cards`).
        let card = crate::shadow::card_stats();
        #[cfg(feature = "diagnostics")]
        let slow = crate::watch::slow_asks();
        // Over the same frames as the counts above.
        #[cfg(feature = "diagnostics")]
        let drops = crate::pipeline::take_drops();
        if self.logged.elapsed() >= std::time::Duration::from_secs(5) {
            self.logged = std::time::Instant::now();
            tracing::info!(
                "placed texture views: {} writes of another view of the texture a slot showed (it kept the old view until the new was made)",
                crate::descriptor::host::KEPT_VIEWS.load(Ordering::Relaxed)
            );
            crate::tiles::status();
            {
                let [queued, due, away, partly, oldest] =
                    [0, 1, 2, 3, 4].map(|i| crate::draw::HEAP_TEXTURES_QUEUE[i].load(Ordering::Relaxed));
                let [same, parts, tails] =
                    [0, 1, 2].map(|i| crate::draw::HEAP_TEXTURES_PARTLY[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures picked by index, the queue: {queued} slots, {due} of them due (the oldest written {oldest} frames ago), \
                     {away} waiting for their memory, {partly} uploaded in part; since the start: {} slots found uploaded already by \
                     the draws that read them through tables, {} writes of tables' slots (due some frames later), {} slots taken out \
                     as read through a table, {parts} uploads of textures not all mapped ({tails} of them without their first page), \
                     {same} looks that found no more mapped; {} slots made stale by a newer view of other memory there, \
                     {} ranges of memory mapped, unmapped or written under texture views ({} dropped), {} slots made due by them, \
                     {} made slots found unmapped and made null; tabled_keep {}: {} slots kept back for their grace, {} of them past it",
                    crate::draw::HEAP_TEXTURES_TABLED.load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[0].load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[0].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[2].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[3].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[4].load(Ordering::Relaxed),
                    crate::perf::TABLED_KEEP.now_text(),
                    crate::descriptor::host::TABLED_KEEP_COUNTS[0].load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_KEEP_COUNTS[1].load(Ordering::Relaxed)
                );
            }
            if crate::watch::tells_textures() {
                let [told, views, armed, already] =
                    [0, 1, 2, 3].map(|i| crate::watch::TEXTURE_TELLS[i].load(Ordering::Relaxed));
                let [ranges, dropped, due] =
                    [0, 1, 2].map(|i| crate::descriptor::host::GUARD_TELLS[i].load(Ordering::Relaxed));
                tracing::info!(
                    "guards that tell the texture pass (VICTORY_GUARD_TELLS_TEXTURES=1), since the start: {told} title writes \
                     that opened a guard told ({views} addresses, every view of their pages; {ranges} of them under texture \
                     views, {dropped} dropped), {due} slots made due by them; {armed} texture spans guarded by the pass, \
                     {already} found guarded already"
                );
            }
            if crate::resource::held_only() {
                let [copies, bytes, grown, whole] = [0, 1, 2, 3].map(|i| crate::resource::HELD[i].load(Ordering::Relaxed));
                let [flipped, missed] = [0, 1].map(|i| crate::descriptor::host::FLIPPED[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures from the first level viewed (VICTORY_HELD_LEVELS=0: whole), since the start: {copies} host copies of the \
                     levels viewed alone ({} MB on the card, {} MB of title memory whole), {grown} replaced by one with more levels, \
                     {flipped} slots made from their new view after its upload had run ({missed} written again first); {} uploads left \
                     out as the host copy held those bytes (VICTORY_TEXTURE_SAME=0: made); {} MB of texture blocks free; \
                     {} looks for textures to let go, {:.2} ms each, the longest {:.1}",
                    bytes >> 20,
                    whole >> 20,
                    crate::draw::HEAP_TEXTURES_SAME.load(Ordering::Relaxed),
                    crate::pool::texture_room() >> 20,
                    crate::resource::SWEPT_US[0].load(Ordering::Relaxed),
                    crate::resource::SWEPT_US[1].load(Ordering::Relaxed) as f64
                        / 1e3
                        / crate::resource::SWEPT_US[0].load(Ordering::Relaxed).max(1) as f64,
                    crate::resource::SWEPT_US[2].load(Ordering::Relaxed) as f64 / 1e3
                );
            }
            {
                let mode = crate::watch::page_writes();
                let [writes, bytes, guarded, plain] = [0, 1, 2, 3].map(|i| crate::watch::WRITTEN[i].load(Ordering::Relaxed));
                let [kept, dropped, slots, uploaded] =
                    [0, 1, 2, 3].map(|i| crate::descriptor::host::PAGE_WRITES[i].load(Ordering::Relaxed));
                tracing::info!(
                    "writes behind the guards, since the start: {writes} DirectStorage writes into physical pages at addresses the                      title had mapped ({} MB); {guarded} guarded 64 KiB blocks of host copies lay under them ({}); {plain} reads to                      plain addresses finished ({}); {kept} ranges under texture views kept for the texture pass ({dropped} dropped);                      {slots} slots of placed textures held their bytes, {uploaded} of them uploaded before the write ({})                      (VICTORY_PAGE_WRITES: unset or guards opens the guarded blocks, 0 counts only, 1, slots, all)",
                    bytes >> 20,
                    if mode & 1 != 0 { "opened, taken again" } else { "left as they were" },
                    if mode & 4 != 0 { "told as well" } else { "counted only" },
                    if mode & 2 != 0 { "made due again" } else { "left as they were" }
                );
            }
            #[cfg(feature = "diagnostics")]
            tracing::info!(
                "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
                slow[0] as f64 / frames,
                slow[1] as f64 / 1e3 / frames,
                slow[2] as f64 / 1e3
            );
            if crate::shadow::cards() {
                let per_frame = |i: usize| card[i] as f64 / frames;
                tracing::info!(
                    "host copies in the card's memory: {} copies {} MB, their bytes from before {} MB; per frame: \
                     {:.1} MB sent up in {:.0} ranges, {:.0} pieces compared on the card, {:.0} of them fetched \
                     ({:.1} MB) with {:.1} more waits for the card ({:.1} ms){}",
                    card[7],
                    card[8] >> 20,
                    card[9] >> 20,
                    per_frame(0) / 1e6,
                    per_frame(1),
                    per_frame(2),
                    per_frame(3),
                    per_frame(4) / 1e6,
                    per_frame(5),
                    per_frame(6) / 1e3,
                    crate::shadow::card_cap_text()
                );
            }
            tracing::info!(
                "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} preparing: copies {copy_ms:.1} ms \
                 {copy_mb:.1} MB, textures {texture_ms:.1} ms {texture_mb:.1} MB; {gpu:.1} on the \
                 GPU; {back_ms:.1} copying back {back_mb:.1} MB), {draws:.0} draws/frame, \
                 dropped {dropped:.0} without a host pipeline ({making} being made) and \
                 {indirect:.0} indirect; heap buffers {picked:.1} passes {picked_ms:.1} ms;                  texture slots written so far: {placed} placed, {objects} of objects; \
                 textures picked by index: {picked_textures} uploaded so far ({picked_mb} MB), \
                 {picked_waiting} waiting, {picked_away} passed over unmapped; depth textures with                  unordered access: {du0} made, bound as depth {du1}x, cleared as depth {du2}x,                  unordered views refused {du3}x; buffer views left null as the host would refuse them: {refused}{memo}{spread}",
                memo = {
                    // `range_memo`: ranges of copies the memo alone knew as
                    // taken whole, and their bytes not read again (nothing
                    // said with the switch off and nothing served).
                    let [ranges, bytes] = [0, 1].map(|i| crate::shadow::MEMO_SERVED[i].swap(0, Ordering::Relaxed));
                    if ranges == 0 && !crate::perf::range_memo() {
                        String::new()
                    } else {
                        format!(
                            "; copies served by the memo (VICTORY_RANGE_MEMO): {:.0} ranges {:.1} MB a frame",
                            ranges as f64 / frames,
                            bytes as f64 / 1e6 / frames
                        )
                    }
                },
                spread = crate::land::spread_line(frames),
                picked_textures = crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                picked_mb = crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20,
                picked_waiting = crate::draw::HEAP_TEXTURES_WAITING.load(Ordering::Relaxed),
                picked_away = crate::draw::HEAP_TEXTURES_AWAY.load(Ordering::Relaxed),
                du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
                du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
                du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
                du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
                refused = format!(
                    "{} ({} copies made of views off their buffer's elements); depth twins: {} alive, {} depth textures left without one; twin copies per frame: {twin_to_depth:.1} into depth textures, {twin_to_colour:.1} into twins; depth planes: {planes:.1} drawn from their twins per frame, {} times not given back to a twin, {} times used before the pass",
                    crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
                    crate::shadow::OWN_MADE.load(Ordering::Relaxed),
                    crate::resource::TWINS[0].load(Ordering::Relaxed),
                    crate::resource::TWINS[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[2].load(Ordering::Relaxed)
                ),
                making = crate::pipeline::making(),
                placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
                objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed)
            );
            // The copying back's texture read-backs, on a line of their own
            // right after it (the frame line's parsers read its "copying
            // back ... MB)" as it is).
            tracing::info!("copying back, per frame: {texback}");
            // The frame line's drops by reason, over the same frames.
            if let Some(line) = drop_reasons {
                tracing::info!("{line}");
            }
            crate::pipeline::gate_line();
            {
                let [aliased, flushed, kept] = WRITTEN_AT.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
                if aliased + flushed + kept != 0 {
                    tracing::info!(
                        "title writes of ours per frame (VICTORY_WRITTEN_AT): {:.1} flushed all (alias or empty), {:.1} flushed the refreshes or textures they read, {:.1} flushed none",
                        aliased as f64 / frames,
                        flushed as f64 / frames,
                        kept as f64 / frames
                    );
                }
            }
            log_memory_line();
            #[cfg(feature = "diagnostics")]
            {
                let put = [0, 1, 2, 3].map(|i| crate::shadow::PUT[i].swap(0, Ordering::Relaxed) as f64 / frames);
                tracing::info!(
                    "what shaders wrote put into title memory per frame (VICTORY_EXACT_BACK): {:.0} pieces in {:.0} writes, {:.1} MB; {:.0} pieces joined over gaps",
                    put[0],
                    put[1],
                    put[2] / 1e6,
                    put[3]
                );
                traffic::line(self.copy_stats_frames as f64);
                crate::copystat::log(std::mem::take(&mut self.copy_stats_frames) as f64);
                for (why, n) in drops.iter().take(40) {
                    tracing::info!(
                        "dropped {:.1}/frame without a host pipeline: {why}",
                        *n as f64 / frames
                    );
                }
            }
        }
        if self.caption.is_none() {
            // The window's own text, read without a message.
            let mut buffer = vec![0u16; 512];
            // SAFETY: a window handle and a buffer of that length.
            let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
            buffer.truncate(n.max(0) as usize);
            self.caption = Some(buffer);
        }
        let Some(caption) = &self.caption else { return };
        let text = format!(" | VIctory {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame");
        let mut text: Vec<u16> = caption.iter().copied().chain(text.encode_utf16()).collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-caption".into())
                .spawn(|| {
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}
