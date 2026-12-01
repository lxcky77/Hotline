use super::*;

/// A device buffer of `size` bytes in the common state.
fn device_buffer(host: &Host, size: u64) -> ID3D12Resource {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a device-local buffer.
    unsafe {
        host.device
            .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
            .unwrap();
    }
    buffer.unwrap()
}

/// `N` submissions sent ahead, each a list that first copies what the
/// head buffer holds into its place in the trail and then puts its own
/// number (one more than its place) into the head; `published(i)` says
/// which go to the thread that sends ([`publish`]), the others are sent
/// under the lock after [`wait_sent`]. The trail as the card left it, and
/// the fence values given, in order.
fn trail(host: &'static Host, n: usize, published: impl Fn(usize) -> bool) -> (Vec<u32>, Vec<u64>) {
    let head = device_buffer(host, 256);
    let trail = host.read_back_buffer(16 * n as u64).unwrap();
    let (numbers, at) = host.upload_buffer(16 * n as u64).unwrap();
    for i in 0..n {
        // SAFETY: the upload mapping holds 16 bytes per list.
        unsafe { (at.add(16 * i) as *mut [u32; 4]).write_unaligned([i as u32 + 1; 4]) };
    }
    let mut lists = Vec::new();
    let mut fences = Vec::new();
    for i in 0..n {
        let list = host.new_list().unwrap();
        // SAFETY: an open list; live buffers holding the ranges; the head
        // is promoted to a copy source by the first copy and moved to
        // a copy destination before the second.
        unsafe {
            list.list.CopyBufferRegion(&trail, 16 * i as u64, &head, 0, 16);
            list.list.ResourceBarrier(&[transition(&head, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
            list.list.CopyBufferRegion(&head, 0, &numbers, 16 * i as u64, 16);
        }
        list.close();
        let publish_it = published(i);
        let (submitted, sent) = host.submit(&[&list], &[], true, None, publish_it).unwrap();
        assert_eq!(sent.handoff.is_some(), publish_it);
        fences.push(*submitted);
        if let Some(handoff) = sent.handoff {
            // As [`Host::send_late`]: under the lock, after the line.
            super::publish(handoff);
        }
        drop(submitted);
        lists.push(list);
    }
    // Every one published is sent; then the card is waited for.
    {
        let submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
        wait_sent();
        let sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(sends.1, sends.2, "every published submission sent");
        assert!(sends.0.is_empty());
        drop(sends);
        // SAFETY: the host's fence and event, under its lock.
        unsafe {
            host.fence.SetEventOnCompletion(*submitted, host.event).unwrap();
            WaitForSingleObject(host.event, INFINITE);
        }
    }
    let mut out = vec![0u32; n];
    let range = D3D12_RANGE { Begin: 0, End: 16 * n };
    let mut bytes = std::ptr::null_mut();
    // SAFETY: the card is done with the read-back buffer; only read.
    unsafe {
        trail.Map(0, Some(&range), Some(&mut bytes)).unwrap();
        for (i, word) in out.iter_mut().enumerate() {
            *word = (bytes.cast::<u8>().add(16 * i) as *const u32).read_unaligned();
        }
        trail.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
    }
    drop(lists);
    (out, fences)
}

/// `submit_split`: the card runs submissions in the
/// order of their fence values whether they are published to the thread
/// that sends or sent under the lock, mixed as the switch and the
/// present's copy mix them: the trail each list leaves is the same as
/// with every one sent under the lock (the old path), and each list saw
/// the one before it.
#[test]
fn published_submissions_reach_the_card_in_their_order() {
    let _fence = fence_test_lock();
    let Some(host) = host() else {
        eprintln!("no D3D12 device: the split's order not tested");
        return;
    };
    const N: usize = 24;
    let (old, old_fences) = trail(host, N, |_| false);
    let expected: Vec<u32> = (0..N as u32).collect();
    assert_eq!(old, expected, "the old path: each list after the one before");
    // All published, and mixed (every third under the lock, as a
    // present's copy or a submission with the switch off), with a
    // sender as fast as it is and a slow one (the lists sent under the
    // lock then come while published ones still wait).
    for (mixed, slow) in [(false, 0), (true, 0), (false, 3), (true, 3)] {
        SENDER_SLOW_MS.store(slow, std::sync::atomic::Ordering::Relaxed);
        let (split, fences) = trail(host, N, |i| !mixed || i % 3 != 2);
        SENDER_SLOW_MS.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(split, old, "published (mixed: {mixed}, slow: {slow}): the same trail as the old path");
        assert!(fences.windows(2).all(|w| w[1] == w[0] + 1), "fence values rise by one: {fences:?}");
        assert!(fences[0] > old_fences[N - 1]);
    }
}

/// With nothing published since the start, [`wait_sent`] returns at once
/// and touches no lock; once published, it returns only when the sender
/// has finished every one (its tail after the signal included).
#[test]
fn wait_sent_returns_when_the_sender_is_done() {
    let _fence = fence_test_lock();
    let Some(host) = host() else {
        return;
    };
    let (trail_old, _) = trail(host, 4, |_| true);
    assert_eq!(trail_old, [0, 1, 2, 3]);
    assert!(ever_published());
    wait_sent();
    let sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(sends.1, sends.2);
}

/// #3103 (qlfu), as fitted here: the sender's wait for landings and a
/// settle's wait without the submission lock leave the lock holder's
/// state alone (whether it works, its stand at the card, its wait on the
/// frame line); only the unlocked settle counts as a settle.
#[test]
fn waits_without_the_submission_lock_leave_its_counts() {
    use std::sync::atomic::Ordering::Relaxed;
    let _fence = fence_test_lock();
    // Whoever holds the submission lock is this test (none of the lock
    // holder's moves happen meanwhile).
    let _submitted = host().map(|h| h.submitted.lock().unwrap_or_else(|e| e.into_inner()));
    let was = working(true);
    for unlocked in [false, true] {
        let before = (WORKING[0].load(Relaxed), WORKING[1].load(Relaxed), CARD_CLOCK_US[2].load(Relaxed), SUBMISSION_US[1].load(Relaxed));
        let settles = LATE_STATS[1].load(Relaxed);
        line().settling = true;
        let waker = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(30));
            line().settling = false;
            LINE_LANDED.notify_all();
        });
        if unlocked {
            relay_wait_unlocked(WHY_FENCE, |line| !line.settling);
        } else {
            sender_wait(|line| !line.settling);
        }
        waker.join().unwrap();
        let after = (WORKING[0].load(Relaxed), WORKING[1].load(Relaxed), CARD_CLOCK_US[2].load(Relaxed), SUBMISSION_US[1].load(Relaxed));
        assert_eq!(after, before, "unlocked {unlocked}: the lock holder's counts as they were");
        assert_eq!(LATE_STATS[1].load(Relaxed), settles + u64::from(unlocked));
    }
    working(was);
}
