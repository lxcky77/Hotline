use super::{CopyWrites, UnderOthers, continues, join_ranges, refreshes_under_others, touches, under_others};
use super::{CardRef, NotOnCard, UnderOthersDo, card_refs, looks_under_others, parse_refresh_from_writers, under_others_do};
use super::{AfterCheck, Checked, PlanHolds, after_check, checked_flow, plan_holds, refreshed_refused, release_done};
use super::{held_by, older_writes};

/// A submission saw the fence at 5, then waited (for writers, a settle):
/// the copy of the submission before it (done at 8) has run by its
/// refreshes. The look just before them lets the bytes go, and counts
/// it; with only the first look they were held (a frame-late skin).
#[test]
fn the_fence_is_looked_at_again_before_the_refreshes() {
    use super::{FENCE_LOOKS, fence_before_refreshes, fence_seen_for_tests, from_writers_held};
    // (Taken whole: counted per mark, by `Shadow::resend_ahead`; the
    // switch is off in tests, so `fence_let_go` counts nothing here.)
    use std::sync::atomic::Ordering;
    let _fence = super::fence_test_lock();
    let at = 0x7ff0_0000_0000usize;
    fence_seen_for_tests(5);
    assert_eq!(from_writers_held(8, 3, at, at + 0x100, 77, u64::MAX - 1), Some(0), "the first look holds them");
    let (looks, moved) = (FENCE_LOOKS[0].load(Ordering::Relaxed), FENCE_LOOKS[1].load(Ordering::Relaxed));
    fence_before_refreshes(10);
    assert!(FENCE_LOOKS[0].load(Ordering::Relaxed) > looks && FENCE_LOOKS[1].load(Ordering::Relaxed) > moved);
    assert_eq!(from_writers_held(8, 3, at, at + 0x100, 77, u64::MAX - 2), None, "let go after the wait");
    fence_seen_for_tests(0);
}

/// The diagnostic: a piece sent under writer flight 5 is hashed again
/// once flight 5 has landed (the first landing: changed), and once no
/// flight writes it (later flight 6 changed it again); one whose writer
/// lands without a change is the same at both steps; none is looked at
/// while its flight is in the line or being landed.
#[test]
fn sent_under_others_is_compared_after_the_landing() {
    use super::{SENT_UNDER, SENT_UNDER_N, check_sent_under, hash_sent_under, note_sent_under};
    use std::sync::atomic::Ordering;
    let mut title = vec![0u8; 0x4000];
    let at = title.as_ptr() as usize;
    let span = (at as u64, 0x4000u64);
    let w = |copy: u64, a: usize, e: usize| CopyWrites { copy, span, ranges: vec![(a, e)] };
    let (r1, r2) = ((at + 0x100, at + 0x200), (at + 0x1000, at + 0x1100));
    let air = vec![w(901, r1.0, r1.1), w(902, r2.0, r2.1)];
    let flights = vec![(5u64, vec![(901u64, vec![r1]), (902, vec![r2])]), (6, vec![(901, vec![r1])])];
    let n = |i: usize| SENT_UNDER_N[i].load(Ordering::Relaxed);
    let before: Vec<u64> = (0..10).map(n).collect();
    note_sent_under(&air, &flights, &[(900, span, at, at + 0x4000)]);
    // Not hashed before the send: nothing is compared.
    check_sent_under(&[], &Vec::new(), u64::MAX);
    assert_eq!(n(7), before[7]);
    hash_sent_under();
    let ours = || SENT_UNDER.lock().unwrap().iter().filter(|p| p.writer == 901 || p.writer == 902).map(|p| (p.writer, p.first)).collect::<Vec<_>>();
    assert_eq!(ours(), vec![(901, 6), (902, 5)], "the newest flight of each writer at the decision");
    // Flight 5 being landed: nothing is looked at.
    title[0x1050] = 1;
    check_sent_under(&air, &flights[1..].to_vec(), 5);
    assert_eq!(n(6), before[6]);
    title[0x1050] = 0;
    // 5 and 6 landed for 902 (unchanged); 901's newest (6) still flies.
    title[0x150] = 7;
    check_sent_under(&[w(901, r1.0, r1.1)], &vec![(6, vec![(901, vec![r1])])], u64::MAX);
    assert_eq!(n(7), before[7] + 1, "902 the same at its first landing");
    assert_eq!(n(3), before[3] + 1, "902 the same in the end");
    assert_eq!(ours(), vec![(901, 6)]);
    // 6 lands: 901 changed at its first landing; then nothing flies.
    check_sent_under(&[], &Vec::new(), u64::MAX);
    assert_eq!(n(6), before[6] + 1);
    assert_eq!(n(1), before[1] + 1);
    assert!(ours().is_empty());
    // A writer only being landed at the decision (first 0): looked at
    // once nothing is being landed, not before.
    note_sent_under(&[w(903, r1.0, r1.1)], &Vec::new(), &[(900, span, at, at + 0x4000)]);
    hash_sent_under();
    let firsts = || SENT_UNDER.lock().unwrap().iter().filter(|p| p.writer == 903).map(|p| p.first).collect::<Vec<_>>();
    assert_eq!(firsts(), vec![0]);
    let same = n(7);
    check_sent_under(&[], &Vec::new(), 3);
    assert_eq!((n(7), firsts().len()), (same, 1), "its landing may not be merged yet: waits");
    check_sent_under(&[], &Vec::new(), u64::MAX);
    assert!(firsts().is_empty());
    drop(title);
}

/// The floor is read after the line, never before: a flight the relay
/// takes out of the line just as the line is looked at (it is then in
/// neither the line nor a floor read first) holds the bytes.
#[test]
fn the_floor_is_read_after_the_line() {
    use super::line_then_floor;
    use std::cell::Cell;
    let (floor, line) = (Cell::new(u64::MAX), Cell::new(vec![5u64]));
    // The relay drains flight 5 the moment the line is looked at.
    let drain = || {
        line.set(Vec::new());
        floor.set(5);
    };
    let mut cache = (u64::MAX, Vec::new());
    let read = line_then_floor(
        &mut cache,
        9,
        || {
            drain();
            (line.take().into_iter().map(|n| (n, 2, vec![(0x1000, 0x2000)])).collect(), floor.get())
        },
        || panic!("a miss reads the floor with the line"),
    );
    assert_eq!(read, 5, "the drained flight is in the floor read after the line");
    assert!(super::older_writes(&cache.1, read, 7, 0x1000, 0x2000, 1));
    // A hit: the floor as it is now.
    floor.set(u64::MAX);
    assert_eq!(line_then_floor(&mut cache, 9, || panic!("a hit does not build"), || floor.get()), u64::MAX);
}

/// A window's bytes copied in on the card ahead of submission 7, done at
/// fence value 10, are left alone by refreshes until the fence has
/// reached 10 (the copy ran, the draws that read them are done), and
/// while a flight from before 7 writes them through another copy (in the
/// line, or being landed: the floor). The writer redeclared by 7 and
/// later (and by the submission being prepared, which is not in the
/// line) does not hold them: the mark clears.
#[test]
fn a_mark_holds_for_its_copy_and_older_flights_only() {
    assert_eq!(held_by(10, 9, || panic!("the fence decides first")), Some(0));
    assert_eq!(held_by(10, 10, || true), Some(1));
    assert_eq!(held_by(10, 11, || false), None);
    let b = 2;
    let r = || vec![(0x1000, 0x2910)];
    let redeclared = [(7, b, r()), (8, b, r()), (9, b, r())];
    assert!(!older_writes(&redeclared, u64::MAX, 7, 0x1000, 0x2910, 1), "B written every submission from 7 on: no hold");
    let older = [(6, b, r()), (7, b, r())];
    assert!(older_writes(&older, u64::MAX, 7, 0x1000, 0x2910, 1));
    assert!(!older_writes(&[(6, b, r())], u64::MAX, 7, 0x3000, 0x4000, 1), "beside the bytes");
    assert!(!older_writes(&[(6, 1, r())], u64::MAX, 7, 0x1000, 0x2910, 1), "the window's own flights are its own declared ranges");
    assert!(older_writes(&[], 6, 7, 0x1000, 0x2910, 1), "a flight from before 7 being landed");
    assert!(!older_writes(&[], 7, 7, 0x1000, 0x2910, 1));
    // Several ranges of one flight and copy, joined: found by search.
    let many = [(6, b, vec![(0x100, 0x200), (0x2000, 0x2100), (0x9000, 0x9100)])];
    assert!(older_writes(&many, u64::MAX, 7, 0x20f0, 0x2200, 1));
    assert!(!older_writes(&many, u64::MAX, 7, 0x2100, 0x9000, 1));
}

/// A plan made before flights were taken out of the line is made again
/// (and a second move waits), whatever the stale test said: after a
/// settle landed writer B (its `pending` gone) the old test
/// (`Shadow::stale_under_writes`) answers no for a title write inside
/// B's range. That the plan is right when it is sent rests on the
/// title-wrote test (`Shadow::title_wrote_in`, tested in the shadow's
/// tests with `pending` empty); the move only makes the plan again.
#[test]
fn a_plan_made_before_a_line_move_is_made_again() {
    use std::cell::Cell;
    // B as cf57fbab's check saw it.
    let pending = Cell::new(true);
    let title_wrote = Cell::new(false);
    let stale_by_pending = || pending.get() && title_wrote.get();
    let moves = Cell::new(7u64);
    let made = moves.get();
    // The title writes the byte; a settle lands B.
    title_wrote.set(true);
    pending.set(false);
    moves.set(moves.get() + 1);
    // cf57fbab: sent, because the stale check is vacuous now.
    assert!(!stale_by_pending(), "the old check says nothing: the hole");
    let holds = plan_holds(made, || moves.get(), stale_by_pending);
    assert_eq!(holds, PlanHolds::Moved);
    assert_eq!(after_check(holds, false), AfterCheck::Again);
    assert_eq!(after_check(holds, true), AfterCheck::Wait(NotOnCard::LineMoved));
    // Nothing moved: the stale answer counts, asked before the line is
    // looked at again (so it was asked of the line the plan saw).
    let order = Cell::new(Vec::new());
    let holds = plan_holds(
        8,
        || {
            let mut o = order.take();
            o.push("moves");
            order.set(o);
            8
        },
        || {
            let mut o = order.take();
            o.push("stale");
            order.set(o);
            true
        },
    );
    assert_eq!(order.take(), ["stale", "moves"]);
    assert_eq!(holds, PlanHolds::Stale);
    assert_eq!(after_check(holds, false), AfterCheck::Wait(NotOnCard::TitleWrote));
    assert_eq!(after_check(plan_holds(8, || 8, || false), false), AfterCheck::Send);
}

/// The check's flow: made again after a move, then sent; or nothing under
/// others any more (no copy, no wait); or a refusal of the new plan; a
/// second move, or a stale writer, waits. Plans not sent are given back,
/// each once.
#[test]
fn the_check_makes_a_plan_again_once_then_sends_or_waits() {
    use std::cell::{Cell, RefCell};
    let run = |answers: Vec<PlanHolds>, next: Result<Option<u32>, NotOnCard>| {
        let answers = RefCell::new(answers.into_iter());
        let (given_back, replanned) = (RefCell::new(Vec::new()), Cell::new(0));
        let mut next = Some(next);
        let out = checked_flow(
            1u32,
            |_| answers.borrow_mut().next().expect("asked once per plan"),
            || next.take().expect("made again once"),
            |p| given_back.borrow_mut().push(p),
            || replanned.set(replanned.get() + 1),
        );
        (out, given_back.into_inner(), replanned.get())
    };
    assert_eq!(run(vec![PlanHolds::Holds], Ok(Some(2))), (Checked::Send(1), vec![], 0));
    assert_eq!(run(vec![PlanHolds::Moved, PlanHolds::Holds], Ok(Some(2))), (Checked::Send(2), vec![1], 1));
    assert_eq!(run(vec![PlanHolds::Moved], Ok(None)), (Checked::Nothing, vec![1], 1));
    assert_eq!(run(vec![PlanHolds::Moved], Err(NotOnCard::NoList)), (Checked::Wait(NotOnCard::NoList), vec![1], 1));
    assert_eq!(
        run(vec![PlanHolds::Moved, PlanHolds::Moved], Ok(Some(2))),
        (Checked::Wait(NotOnCard::LineMoved), vec![1, 2], 1)
    );
    assert_eq!(
        run(vec![PlanHolds::Moved, PlanHolds::Stale], Ok(Some(2))),
        (Checked::Wait(NotOnCard::TitleWrote), vec![1, 2], 1)
    );
    assert_eq!(run(vec![PlanHolds::Stale], Ok(Some(2))), (Checked::Wait(NotOnCard::TitleWrote), vec![1], 0));
}

/// Pooled lists let go of the copies they held once the card is done
/// with them, used again or not; those still on the card keep theirs.
#[test]
fn pooled_lists_let_go_of_copies_by_fence_value() {
    let held = std::sync::Arc::new(());
    let mut pool: Vec<(u64, (), Vec<std::sync::Arc<()>>)> =
        vec![(3, (), vec![held.clone(), held.clone()]), (5, (), vec![held.clone()]), (0, (), Vec::new())];
    assert_eq!(std::sync::Arc::strong_count(&held), 4);
    release_done(&mut pool, 2);
    assert_eq!(std::sync::Arc::strong_count(&held), 4);
    release_done(&mut pool, 3);
    assert_eq!(std::sync::Arc::strong_count(&held), 2);
    assert_eq!(pool.len(), 3, "the lists stay pooled");
    release_done(&mut pool, 9);
    assert_eq!(std::sync::Arc::strong_count(&held), 1);
}

/// A refreshed copy the card cannot serve: picked views on, or shaders
/// write it; each named and counted on the line. One in the PC's memory
/// is served (the game's windows outside buffers are).
#[test]
fn refreshed_copies_the_card_cannot_serve_are_named() {
    assert_eq!(refreshed_refused(false, false), None);
    assert_eq!(refreshed_refused(true, false), Some(NotOnCard::Picked));
    assert_eq!(refreshed_refused(false, true), Some(NotOnCard::RefreshedWritten));
    let said: Vec<&str> = NotOnCard::ALL.iter().map(|w| w.says()).collect();
    assert!(!said.iter().any(|s| s.contains("system memory")), "no blanket refusal of copies in the PC's memory");
    for new in ["views picked from the heap", "flights landed after the plan, again"] {
        assert!(said.contains(&new), "{new}");
    }
    let mut unique = said.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), said.len());
}

/// Run 065523's shape: a 4 MB vertex buffer's copy (#219) refreshed from
/// a view to its end over two 6.4 KB buffers inside it that dispatches
/// write (#1265 whole, #35 in part), and a third (#58) that begins ahead
/// of the refresh: one copy on the card per writer, from where the
/// refresh, the buffer and what was declared all hold, by address.
#[test]
fn card_refs_copy_each_writers_declared_bytes_inside_the_refresh() {
    let a = (0x98bc0_0000u64, 0x40_0000u64);
    let from = 0x98be7_0000usize;
    let to = (a.0 + a.1) as usize;
    let by = vec![
        CopyWrites { copy: 1265, span: (0x98be7_4680, 0x1910), ranges: vec![(0x98be7_4680, 0x98be7_4680 + 0x1910)] },
        CopyWrites { copy: 35, span: (0x98be7_1460, 0x1910), ranges: vec![(0x98be7_1500, 0x98be7_1600), (0x98be7_2000, 0x98be7_2100)] },
        CopyWrites { copy: 58, span: (0x98be6_f000, 0x1910), ranges: vec![(0x98be6_f000, 0x98be6_f000 + 0x1910)] },
        // Elsewhere: nothing of it.
        CopyWrites { copy: 7, span: (0x1000, 0x1000), ranges: vec![(0x1000, 0x2000)] },
    ];
    let refs = card_refs(&by, 219, a, from, to).unwrap();
    assert_eq!(
        refs,
        vec![
            // #58 cut to the refresh's start.
            CardRef { writer: 58, at: 0x98be7_0000, len: 0x98be6_f000 + 0x1910 - 0x98be7_0000 },
            CardRef { writer: 35, at: 0x98be7_1500, len: 0x100 },
            CardRef { writer: 35, at: 0x98be7_2000, len: 0x100 },
            CardRef { writer: 1265, at: 0x98be7_4680, len: 0x1910 },
        ]
    );
    // A refresh that ends inside #1265: cut there too.
    let refs = card_refs(&by, 219, a, 0x98be7_4000, 0x98be7_5000).unwrap();
    assert_eq!(refs, vec![CardRef { writer: 1265, at: 0x98be7_4680, len: 0x5000 - 0x4680 }]);
    // A refresh past the refreshed copy's end is cut to the copy.
    let refs = card_refs(&by, 219, (0x98be7_4000, 0x1000), 0x98be7_4000, 0x98be8_0000).unwrap();
    assert_eq!(refs, vec![CardRef { writer: 1265, at: 0x98be7_4680, len: 0x5000 - 0x4680 }]);
}

/// Nothing to copy: nothing in the air, or only the refreshed copy's own
/// flights write it (the refresh leaves that alone), or bytes beside it.
#[test]
fn card_refs_nothing_without_another_copys_writes() {
    assert_eq!(card_refs(&[], 2, (0x1000, 0x1000), 0x1000, 0x2000), Ok(vec![]));
    let own = vec![CopyWrites { copy: 2, span: (0x1000, 0x1000), ranges: vec![(0x1000, 0x2000)] }];
    assert_eq!(card_refs(&own, 2, (0x1000, 0x1000), 0x1000, 0x2000), Ok(vec![]));
    let beside = vec![CopyWrites { copy: 3, span: (0x2000, 0x1000), ranges: vec![(0x2000, 0x3000)] }];
    assert_eq!(card_refs(&beside, 2, (0x1000, 0x1000), 0x1000, 0x2000), Ok(vec![]));
}

/// Two copies over the same bytes: refused (the later one's buffer need
/// not hold the earlier one's bytes), whichever came first; over bytes of
/// their own each is copied. Texels copied back, the refreshed copy's own
/// flights over a writer's bytes, a writer's range outside its copy:
/// refused, each named.
#[test]
fn card_refs_refuse_what_the_card_cannot_serve() {
    let span = (0x1_0000u64, 0x1_0000u64);
    let w = |copy: u64, from: usize, to: usize| CopyWrites { copy, span: (0x1_0000, 0x1_0000), ranges: vec![(from, to)] };
    let two = vec![w(3, 0x1_1000, 0x1_2000), w(4, 0x1_1800, 0x1_2800)];
    assert_eq!(card_refs(&two, 2, span, 0x1_0000, 0x2_0000), Err(NotOnCard::TwoCopies));
    let two = vec![w(4, 0x1_1800, 0x1_2800), w(3, 0x1_1000, 0x1_2000)];
    assert_eq!(card_refs(&two, 2, span, 0x1_0000, 0x2_0000), Err(NotOnCard::TwoCopies));
    // Same bytes, but the refresh holds only one's: served.
    assert_eq!(
        card_refs(&two, 2, span, 0x1_2000, 0x1_3000),
        Ok(vec![CardRef { writer: 4, at: 0x1_2000, len: 0x800 }])
    );
    let apart = vec![w(4, 0x1_3000, 0x1_4000), w(3, 0x1_1000, 0x1_2000)];
    assert_eq!(
        card_refs(&apart, 2, span, 0x1_0000, 0x2_0000),
        Ok(vec![CardRef { writer: 3, at: 0x1_1000, len: 0x1000 }, CardRef { writer: 4, at: 0x1_3000, len: 0x1000 }])
    );
    let texels = vec![w(3, 0x1_1000, 0x1_2000), CopyWrites { copy: 0, span: (0, 0), ranges: vec![(0x1_5000, 0x1_5100)] }];
    assert_eq!(card_refs(&texels, 2, span, 0x1_0000, 0x2_0000), Err(NotOnCard::Texels));
    let own = vec![w(3, 0x1_1000, 0x1_2000), w(2, 0x1_1f00, 0x1_3000)];
    assert_eq!(card_refs(&own, 2, span, 0x1_0000, 0x2_0000), Err(NotOnCard::OwnWrites));
    // Own writes beside the writer's: served.
    let own = vec![w(3, 0x1_1000, 0x1_2000), w(2, 0x1_2000, 0x1_3000)];
    assert_eq!(card_refs(&own, 2, span, 0x1_0000, 0x2_0000), Ok(vec![CardRef { writer: 3, at: 0x1_1000, len: 0x1000 }]));
    let outside = vec![CopyWrites { copy: 3, span: (0x1_1000, 0x100), ranges: vec![(0x1_1000, 0x1_1200)] }];
    assert_eq!(card_refs(&outside, 2, span, 0x1_0000, 0x2_0000), Err(NotOnCard::Outside));
}

/// Off (unset or anything other than 1 or 2): the plan is never made and
/// the decision is the old one: the wait with
/// `VICTORY_REFRESH_WAITS_WRITERS=1`, else nothing; and submissions are
/// looked at as before. `1`: PR #7 card copies; `2`: PR #7 + cap-512 fix.
#[test]
fn from_writers_off_keeps_the_old_decision() {
    assert_eq!(parse_refresh_from_writers(None), 0);
    assert_eq!(parse_refresh_from_writers(Some("0")), 0);
    assert_eq!(parse_refresh_from_writers(Some(" 1 ")), 1);
    assert_eq!(parse_refresh_from_writers(Some("2")), 2);
    assert_eq!(parse_refresh_from_writers(Some("yes")), 0);
    let never = || -> Result<u32, NotOnCard> { panic!("planned with the switch off") };
    for found in [false, true] {
        for waits in [false, true] {
            let did = under_others_do(found, waits, false, never);
            assert_eq!(did, if found && waits { UnderOthersDo::Wait(None) } else { UnderOthersDo::Nothing });
            for counted in [false, true] {
                let from_writers = false;
                assert_eq!(looks_under_others(waits || from_writers, counted), looks_under_others(waits, counted));
            }
        }
    }
    assert_eq!(under_others_do(true, false, true, || Ok(7)), UnderOthersDo::Card(7));
    assert_eq!(under_others_do(true, false, true, || Err::<u32, _>(NotOnCard::TwoCopies)), UnderOthersDo::Wait(Some(NotOnCard::TwoCopies)));
    assert_eq!(under_others_do(false, true, true, || -> Result<u32, NotOnCard> { panic!("nothing found") }), UnderOthersDo::Nothing);
}

/// [`PLANNED_AHEAD`] holds `[at, at + len)` for the planned destination copy
/// during submission preparation and releases cleanly once cleared/dropped.
#[test]
fn planned_ahead_holds_and_clears() {
    let _fence = super::fence_test_lock();
    let at = 0x7ff1_0000_0000usize;
    assert!(super::planned_from_writers_in(99, at, at + 0x1000).is_empty());
    {
        let mut lock = super::PLANNED_AHEAD.lock().unwrap();
        lock.clear();
        lock.push((99, at + 0x100, at + 0x500));
        super::PLANNED_AHEAD_ANY.store(true, std::sync::atomic::Ordering::Release);
    }
    assert_eq!(super::planned_from_writers_in(99, at, at + 0x300), vec![(at + 0x100, at + 0x300)]);
    assert!(super::planned_from_writers_in(100, at, at + 0x1000).is_empty());
    let mut guard = super::PlannedAheadGuard(true);
    guard.clear();
    assert!(super::planned_from_writers_in(99, at, at + 0x1000).is_empty());
}

/// With `VICTORY_READBACK_PENDING=1` a texture read-back still in the air
/// holds back a later CPU copy of the title memory it fills, and its
/// range is the flight's; off, as before, it is not among them (gomeaw's
/// test from avatarmanz/VIctory#150, picked in notquiteog f99ea56b, run
/// both ways).
#[test]
fn a_late_texture_readback_blocks_a_following_cpu_copy() {
    use super::{INFINITE, WHY_READ, WaitForSingleObject, blocked_by, host, read_backs};
    let Some(host) = host() else {
        eprintln!("no D3D12 device; texture readback dependency not tested");
        return;
    };
    let live = &crate::perf::READBACK_PENDING;
    let launched = live.text();
    for on in [false, true] {
        live.set(if on { "1" } else { "0" }).unwrap();
        let mut title = [0u8; 64];
        let producer = host.new_list().unwrap();
        let (upload, upload_bytes) = host.upload_buffer(512).unwrap();
        let readback = host.read_back_buffer(512).unwrap();
        // SAFETY: the live upload mapping holds 512 bytes; the producer
        // is open and both buffers hold the whole transfer.
        unsafe {
            upload_bytes.write_bytes(0x5a, 512);
            producer.list.CopyBufferRegion(&readback, 0, &upload, 0, 512);
        }
        producer.defer_read_back(readback, title.as_mut_ptr(), [16, 2, 32]);
        producer.close();
        let (submitted, sent) = host.submit(&[&producer], &[], true, None, false).unwrap();
        // SAFETY: the submission lock is held and the event and fence are
        // ours; the test keeps the producer, upload and destination alive.
        unsafe {
            host.fence.SetEventOnCompletion(*submitted, host.event).unwrap();
            WaitForSingleObject(host.event, INFINITE);
        }
        if let Some(plan) = sent.card {
            host.card_done(plan);
        }
        if let Some(own) = sent.own {
            own.landed();
        }
        drop(submitted);
        let consumer = host.new_list().unwrap();
        let mut taken = [0u8; 16];
        consumer.defer_copy(taken.as_mut_ptr(), title[32..].as_ptr(), taken.len());
        let at = title.as_ptr() as usize;
        if on {
            assert_eq!(blocked_by(&sent.texture_back_ranges, &[&consumer], false), Some(WHY_READ));
            assert_eq!(sent.texture_back_ranges, [(at, at + 48)]);
        } else {
            assert!(sent.texture_back_ranges.is_empty(), "as before: read-backs not among them");
            assert_eq!(blocked_by(&sent.texture_back_ranges, &[&consumer], false), None);
        }
        read_backs(&producer);
        assert_eq!(title[..16], [0x5a; 16]);
        assert_eq!(title[16..32], [0; 16]);
        assert_eq!(title[32..48], [0x5a; 16]);
        consumer.close();
    }
    live.set(launched.split(' ').next().unwrap_or("0")).unwrap();
}

/// What the line holds per copy: the heap's copy (#1, declared whole by a
/// flight), a buffer inside it (#2, a range of its own declared), and
/// texels going back (0).
fn air() -> (Vec<CopyWrites>, Vec<(usize, usize)>) {
    let by = vec![
        CopyWrites { copy: 1, span: (0x10_0000, 0x10_0000), ranges: vec![(0x10_0000, 0x20_0000)] },
        CopyWrites { copy: 2, span: (0x18_0000, 0x1000), ranges: vec![(0x18_0800, 0x18_0c00)] },
        CopyWrites { copy: 0, span: (0, 0), ranges: vec![(0x40_0000, 0x40_1000)] },
    ];
    let mut written = Vec::new();
    join_ranges(&mut written, by.iter().flat_map(|w| w.ranges.iter().copied()));
    (by, written)
}

/// A refresh of a copy over bytes another copy's flight writes is
/// found, with its bytes and the writer; what a copy's own flights write
/// is not (the refresh leaves it alone), nor bytes nobody writes, nor a
/// range that only touches a declared one's end.
#[test]
fn refreshes_under_other_copies_writes_are_found() {
    let (by, _) = air();
    // The buffer (#2) refreshed whole: the heap's flight writes all of
    // it, less what #2's own flight writes.
    assert_eq!(under_others(&by, 2, 0x18_0000, 0x18_1000), (0x1000 - 0x400, vec![0]));
    // Only what #2 itself writes: nothing to wait for.
    assert_eq!(under_others(&by, 2, 0x18_0800, 0x18_0c00).0, 0);
    // The heap's copy (#1) refreshed over the buffer: #2 writes 0x400 of
    // it, but #1's own flight declares all of it (the refresh leaves it
    // alone): nothing.
    assert_eq!(under_others(&by, 1, 0x18_0000, 0x18_1000), (0, vec![]));
    // A copy nobody declares, inside the heap: all of it.
    assert_eq!(under_others(&by, 7, 0x1f_f000, 0x20_1000), (0x1000, vec![0]));
    // Outside everything, or only touching an end.
    assert_eq!(under_others(&by, 7, 0x20_0000, 0x30_0000).0, 0);
    assert_eq!(under_others(&by, 7, 0x0f_0000, 0x10_0000).0, 0);
    assert_eq!(under_others(&by, 7, 0x18_0000, 0x18_0000).0, 0);
    // Under texels going back.
    assert_eq!(under_others(&by, 7, 0x40_0800, 0x40_2000), (0x800, vec![2]));
    // Nothing in the air.
    assert_eq!(under_others(&[], 7, 0, usize::MAX).0, 0);
}

/// With `VICTORY_REFRESH_WAITS_WRITERS`: a refresh under a flight that
/// writes through another copy waits until that flight has landed, and
/// only that long; refreshes under their own copy's flights, or under
/// nothing in the air, do not wait. The line as `relay_land` keeps it:
/// after each landing, what the flights still in the air declare.
#[test]
fn a_refresh_under_another_copys_flight_waits_for_that_flight() {
    use super::{Declared, Refreshed, add_copy_writes, writers_landed};
    use crate::shadow::Shadow;
    let copy = |start: u64, len: u64| {
        let data: &'static mut [u8] = Vec::leak(vec![0u8; 16]);
        Shadow::unbacked(start, data.as_mut_ptr(), len, false)
    };
    // The title's heap, a buffer inside it, a buffer elsewhere, another
    // buffer inside the heap that no flight writes through.
    let (heap, inner, apart, quiet) = (
        copy(0x1000_0000, 0x100_0000),
        copy(0x1080_0000, 0x1_0000),
        copy(0x2000_0000, 0x1000),
        copy(0x1040_0000, 0x1000),
    );
    // Flights in the order sent: the skinning pass through the heap's
    // copy (declared whole), one through the inner buffer, one through
    // the buffer elsewhere, texels going back into the heap.
    let mut flights: Vec<(Vec<Declared>, Vec<(usize, usize)>)> = vec![
        (vec![(heap.clone(), vec![(0x1000_0000, 0x1100_0000)])], vec![]),
        (vec![(inner.clone(), vec![(0x1080_0000, 0x1080_1000)])], vec![]),
        (vec![(apart.clone(), vec![(0x2000_0000, 0x2000_1000)])], vec![(0x1060_0000, 0x1060_0100)]),
    ];
    let line = |flights: &[(Vec<Declared>, Vec<(usize, usize)>)]| {
        let (mut by, mut written) = (Vec::new(), Vec::new());
        for (back, texture) in flights {
            join_ranges(&mut written, back.iter().flat_map(|(_, r)| r.iter().copied()).chain(texture.iter().copied()));
            add_copy_writes(&mut by, back, texture);
        }
        (by, written)
    };
    let refresh = |shadow: &std::sync::Arc<Shadow>, from: usize, to: usize| -> Refreshed { (shadow.id(), shadow.span(), from, to) };
    let inner_all = [refresh(&inner, 0x1080_0000, 0x1081_0000)];
    let inner_own = [refresh(&inner, 0x1080_0000, 0x1080_1000)];
    let heap_over_inner = [refresh(&heap, 0x1080_0000, 0x1081_0000)];
    let heap_elsewhere = [refresh(&heap, 0x10f0_0000, 0x10f1_0000)];
    let quiet_all = [refresh(&quiet, 0x1040_0000, 0x1040_1000)];
    let apart_all = [refresh(&apart, 0x2000_0000, 0x2000_1000)];
    let heap_under_texels = [refresh(&heap, 0x1060_0000, 0x1060_1000)];
    let waits = |flights: &[(Vec<Declared>, Vec<(usize, usize)>)], r: &[Refreshed]| {
        let (by, written) = line(flights);
        !writers_landed(&by, &written, r)
    };
    // All three in the air.
    assert!(waits(&flights, &inner_all), "the inner buffer under the heap's flight");
    assert!(waits(&flights, &quiet_all), "a copy no flight writes through, inside the heap");
    assert!(!waits(&flights, &inner_own), "only what its own flight writes");
    assert!(!waits(&flights, &heap_elsewhere), "only what its own flight writes");
    assert!(!waits(&flights, &apart_all), "only what its own flight writes");
    // The heap's own flight declares all of it: its refresh leaves the
    // bytes alone (`Shadow::update`), whoever else writes them.
    assert!(!waits(&flights, &heap_over_inner), "under its own flight too");
    assert!(!waits(&flights, &heap_under_texels), "under its own flight too");
    assert!(!waits(&[], &inner_all), "nothing in the air");
    // The heap's flight landed: the inner buffer and the quiet copy go
    // on; the heap's copy now waits for the inner buffer's flight, and
    // for the texels.
    flights.remove(0);
    assert!(!waits(&flights, &inner_all));
    assert!(!waits(&flights, &quiet_all));
    assert!(waits(&flights, &heap_over_inner), "the heap's copy under the inner buffer's flight");
    assert!(waits(&flights, &heap_under_texels), "the heap's copy under texels going back");
    assert!(!waits(&flights, &heap_elsewhere));
    // The inner buffer's flight landed: only the texels are left.
    flights.remove(0);
    assert!(!waits(&flights, &heap_over_inner));
    assert!(waits(&flights, &heap_under_texels));
    flights.remove(0);
    assert!(!waits(&flights, &heap_under_texels));
    // The switch: off unless 1, and live.
    assert!(super::parse_refresh_waits(Some("1")) && super::parse_refresh_waits(Some(" 1 ")));
    assert!(!super::parse_refresh_waits(Some("0")) && !super::parse_refresh_waits(Some("on")));
    assert!(!super::parse_refresh_waits(None));
}

/// Flights as the tests give them: per flight its declared writes per
/// host copy and the title ranges its texels go back to.
type Flights = [(Vec<super::Declared>, Vec<(usize, usize)>)];

/// The line as `relay_land` rebuilds it from the flights still in the
/// air: what they write per copy and all they write.
fn line_of(flights: &Flights) -> (Vec<CopyWrites>, Vec<(usize, usize)>) {
    let (mut by, mut written) = (Vec::new(), Vec::new());
    for (back, texture) in flights {
        join_ranges(&mut written, back.iter().flat_map(|(_, r)| r.iter().copied()).chain(texture.iter().copied()));
        super::add_copy_writes(&mut by, back, texture);
    }
    (by, written)
}

/// Where `relay_wait(WHY_READ, writers_landed)` stops when one flight
/// lands at a time: the fewest flights from the front whose landing
/// leaves `writers_landed` true.
fn wait_ends_after(flights: &Flights, refreshes: &[super::Refreshed]) -> usize {
    (0..=flights.len())
        .find(|&j| {
            let (by, written) = line_of(&flights[j..]);
            super::writers_landed(&by, &written, refreshes)
        })
        .unwrap_or(flights.len())
}

fn needed(flights: &Flights, refreshes: &[super::Refreshed]) -> usize {
    let each: Vec<Vec<CopyWrites>> = flights.iter().map(|(back, texture)| super::flight_writes(back, texture)).collect();
    super::flights_to_land(&each, refreshes)
}

fn copy_at(start: u64, len: u64) -> std::sync::Arc<crate::shadow::Shadow> {
    let data: &'static mut [u8] = Vec::leak(vec![0u8; 16]);
    crate::shadow::Shadow::unbacked(start, data.as_mut_ptr(), len, false)
}

/// The writer wait (`VICTORY_REFRESH_WAITS_WRITERS=1`, relay stage 2)
/// lands only the flights up to the last one that writes the refreshed
/// bytes through another copy; those sent after it stay in the air. As
/// in run 065523: a 4 MB vertex buffer refreshed from a view to its end
/// (`root_view`: 1.7 MB) over two 6.4 KB buffers inside it that
/// dispatches write. When the last writer is the last flight, the wait
/// lands everything, as a settle would: no narrower set exists then.
#[test]
fn the_writer_wait_lands_only_up_to_the_last_writer() {
    let big = copy_at(0x9800_0000, 0x40_0000);
    let (w1, w2) = (copy_at(0x983e_0000, 0x1910), copy_at(0x983f_0000, 0x1910));
    let apart = copy_at(0x2000_0000, 0x1000);
    let writes = |c: &std::sync::Arc<crate::shadow::Shadow>| -> (Vec<super::Declared>, Vec<(usize, usize)>) {
        let (start, len) = c.span();
        (vec![(c.clone(), vec![(start as usize, (start + len) as usize)])], vec![])
    };
    let refresh = |c: &std::sync::Arc<crate::shadow::Shadow>, from: usize, to: usize| -> super::Refreshed { (c.id(), c.span(), from, to) };
    // w1, elsewhere, w2, elsewhere, elsewhere.
    let flights = vec![writes(&w1), writes(&apart), writes(&w2), writes(&apart), writes(&apart)];
    let to_end = [refresh(&big, 0x983c_0000, 0x9840_0000)];
    assert_eq!(wait_ends_after(&flights, &to_end), 3);
    assert_eq!(needed(&flights, &to_end), 3, "two flights stay in the air; a settle lands five");
    // Over w1 only: the first flight.
    let over_w1 = [refresh(&big, 0x983e_0000, 0x983e_1000)];
    assert_eq!((wait_ends_after(&flights, &over_w1), needed(&flights, &over_w1)), (1, 1));
    // Over neither: no wait; nor of a writer over its own bytes.
    let elsewhere = [refresh(&big, 0x9800_0000, 0x9810_0000)];
    assert_eq!((wait_ends_after(&flights, &elsewhere), needed(&flights, &elsewhere)), (0, 0));
    let own = [refresh(&w2, 0x983f_0000, 0x983f_1910)];
    assert_eq!(needed(&flights, &own), 0);
    // The last writer sent last: everything lands.
    let last = vec![writes(&apart), writes(&w1), writes(&apart), writes(&w2)];
    assert_eq!((wait_ends_after(&last, &to_end), needed(&last, &to_end)), (4, 4));
    assert_eq!(needed(&[], &to_end), 0);
}

/// [`super::flights_to_land`] is exactly where the wait stops, for
/// every line of up to four flights out of six kinds (the heap's copy
/// declared whole, a buffer inside it, one elsewhere, texels going
/// back into the heap, a small buffer inside the inner one, the inner
/// buffer over part of its range) and refreshes of each copy: the
/// count on the frame line is the wait as it is, which the diagnostics
/// leave as it was (same bytes read).
#[test]
fn flights_to_land_is_where_the_writer_wait_stops() {
    let heap = copy_at(0x1000_0000, 0x100_0000);
    let inner = copy_at(0x1080_0000, 0x1_0000);
    let apart = copy_at(0x2000_0000, 0x1000);
    let small = copy_at(0x1080_4000, 0x100);
    let kinds: Vec<(Vec<super::Declared>, Vec<(usize, usize)>)> = vec![
        (vec![(heap.clone(), vec![(0x1000_0000, 0x1100_0000)])], vec![]),
        (vec![(inner.clone(), vec![(0x1080_0000, 0x1080_1000)])], vec![]),
        (vec![(apart.clone(), vec![(0x2000_0000, 0x2000_1000)])], vec![]),
        (vec![], vec![(0x1080_0800, 0x1080_0900)]),
        (vec![(small.clone(), vec![(0x1080_4000, 0x1080_4100)])], vec![]),
        (vec![(inner.clone(), vec![(0x1080_8000, 0x1080_9000)]), (apart.clone(), vec![(0x2000_0800, 0x2000_0900)])], vec![]),
    ];
    let refresh = |c: &std::sync::Arc<crate::shadow::Shadow>, from: usize, to: usize| -> super::Refreshed { (c.id(), c.span(), from, to) };
    let sets: Vec<Vec<super::Refreshed>> = vec![
        vec![refresh(&inner, 0x1080_0000, 0x1081_0000)],
        vec![refresh(&heap, 0x1080_0000, 0x1081_0000)],
        vec![refresh(&heap, 0x10f0_0000, 0x1100_0000)],
        vec![refresh(&small, 0x1080_4000, 0x1080_4100)],
        vec![refresh(&apart, 0x2000_0000, 0x2000_1000)],
        vec![refresh(&inner, 0x1080_0000, 0x1080_1000), refresh(&small, 0x1080_4000, 0x1080_4100)],
        vec![refresh(&inner, 0x1080_0400, 0x1080_0c00)],
    ];
    // Every line of up to four flights (kinds in the order sent).
    let mut lines: Vec<Vec<usize>> = vec![Vec::new()];
    let mut longest: Vec<Vec<usize>> = vec![Vec::new()];
    for _ in 0..4 {
        longest = longest.iter().flat_map(|l| (0..kinds.len()).map(move |k| l.iter().copied().chain([k]).collect())).collect();
        lines.extend(longest.iter().cloned());
    }
    let (mut waited, mut short) = (0, 0);
    for picked in &lines {
        let flights: Vec<_> = picked.iter().map(|&k| kinds[k].clone()).collect();
        for r in &sets {
            let stops = wait_ends_after(&flights, r);
            assert_eq!(needed(&flights, r), stops, "line {picked:?}, refreshes {r:x?}");
            waited += usize::from(stops > 0);
            short += usize::from(stops > 0 && stops < flights.len());
        }
    }
    assert_eq!(lines.len(), 1 + 6 + 36 + 216 + 1296);
    // The cases are not all trivial: waits, some ending before the last.
    assert!(waited > 1000 && short > 500, "{waited} waits, {short} before the last flight");
}

/// The count per submission: refreshes, bytes, pairs; the quick look
/// stops at the first.
#[test]
fn refreshes_under_others_are_counted_by_pair() {
    let (by, written) = air();
    let refreshes = [
        (2, (0x18_0000, 0x1000), 0x18_0000, 0x18_1000),
        (2, (0x18_0000, 0x1000), 0x18_0000, 0x18_0400),
        (2, (0x18_0000, 0x1000), 0x18_0800, 0x18_0c00),
        (9, (0x40_0000, 0x10_0000), 0x40_0000, 0x40_0100),
        (9, (0x40_0000, 0x10_0000), 0x50_0000, 0x50_0100),
    ];
    let found = refreshes_under_others(&by, &written, refreshes, false);
    assert_eq!(found.refreshes, 3);
    assert_eq!(found.bytes, 0xc00 + 0x400 + 0x100);
    assert_eq!(found.textures, 1);
    assert_eq!(
        found.pairs,
        [((2, (0x18_0000, 0x1000)), (1, (0x10_0000, 0x10_0000)), 2, 0x1000), ((9, (0x40_0000, 0x10_0000)), (0, (0, 0)), 1, 0x100)]
    );
    let first = refreshes_under_others(&by, &written, refreshes, true);
    assert_eq!((first.refreshes, first.bytes), (1, 0xc00));
    // Its own writes only, or nothing in the air: none.
    assert_eq!(refreshes_under_others(&by, &written, [refreshes[2]], false), UnderOthers::default());
    assert_eq!(refreshes_under_others(&[], &[], refreshes, false), UnderOthers::default());
}

/// The count of refreshes under other copies' writes is made only when
/// the wait is on or VICTORY_UNDER_OTHERS_COUNT=1 asks for it, and the
/// wait happens exactly as before in every case: with the wait on the
/// submission is looked at as ever; off, no submission waited before
/// either (the wait needs both a find and the switch).
#[test]
fn refreshes_under_others_are_looked_for_only_when_waited_for_or_counted() {
    assert!(!super::parse_under_others_count(None));
    assert!(!super::parse_under_others_count(Some("0")));
    assert!(!super::parse_under_others_count(Some("")));
    assert!(!super::parse_under_others_count(Some("on")));
    assert!(super::parse_under_others_count(Some("1")));
    assert!(super::parse_under_others_count(Some(" 1 ")));
    for waits in [false, true] {
        for counted in [false, true] {
            let looks = super::looks_under_others(waits, counted);
            assert_eq!(looks, waits || counted, "waits {waits} counted {counted}");
            for found in [false, true] {
                // Before: every submission behind flights was looked at.
                let waited_before = found && waits;
                let waited_now = looks && found && waits;
                assert_eq!(waited_now, waited_before, "waits {waits} counted {counted} found {found}");
            }
        }
    }
    // Unset (as the play launchers leave it): not counted.
    if std::env::var_os("VICTORY_UNDER_OTHERS_COUNT").is_none() {
        assert!(!super::under_others_counted());
    }
}

/// Copies join only when both ends continue and the whole does not
/// overlap itself.
#[test]
fn copies_join_only_end_to_end_and_apart() {
    // (destination, source, bytes)
    assert!(continues((1000, 5000, 16), (1016, 5016, 32)));
    assert!(continues((5000, 1000, 16), (5016, 1016, 32)));
    // A gap, or only one side continues.
    assert!(!continues((1000, 5000, 16), (1020, 5016, 32)));
    assert!(!continues((1000, 5000, 16), (1016, 5020, 32)));
    assert!(!continues((1000, 5000, 16), (1000, 5000, 16)));
    // Together they would overlap: the second reads what the first wrote.
    assert!(!continues((1000, 1016, 16), (1016, 1032, 16)));
    assert!(!continues((1016, 1000, 16), (1032, 1016, 16)));
    // They touch without overlapping.
    assert!(continues((1000, 1032, 16), (1016, 1048, 16)));
    assert!(!continues((usize::MAX - 8, 0, 8), (0, 8, 8)));
}

/// Ranges are found by what they hold, not by where they start, and a
/// range that only touches another's end does not touch it.
#[test]
fn ranges_touch_where_they_overlap() {
    let mut ranges = Vec::new();
    join_ranges(&mut ranges, [(40, 50), (10, 20), (20, 25), (45, 60), (7, 7)]);
    assert_eq!(ranges, [(10, 25), (40, 60)]);
    join_ranges(&mut ranges, [(25, 40)]);
    assert_eq!(ranges, [(10, 60)]);
    let ranges = [(10usize, 25usize), (40, 60), (100, 101)];
    for (from, to, hit) in [
        (0, 10, false),
        (0, 11, true),
        (24, 25, true),
        (25, 40, false),
        (25, 41, true),
        (59, 200, true),
        (60, 100, false),
        (100, 101, true),
        (101, 500, false),
        (30, 30, false),
        (50, 50, false),
    ] {
        assert_eq!(touches(&ranges, from, to), hit, "{from}..{to}");
    }
    assert!(!touches(&[], 0, usize::MAX));
}
