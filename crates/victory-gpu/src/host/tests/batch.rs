use super::Batch;
use std::sync::Arc;

#[test]
fn a_texture_is_checked_once_per_submission() {
    let mut batch = Batch::default();
    let (a, b) = (Arc::new([0u8; 16]), Arc::new([0u8; 16]));
    // The first list sampling each texture checks it ...
    assert!(batch.texture_due(&a));
    assert!(batch.texture_due(&b));
    // ... later lists of the same submission do not.
    assert!(!batch.texture_due(&a));
    assert!(!batch.texture_due(&a.clone()));
    assert!(!batch.texture_due(&b));
}

#[test]
fn title_writes_make_textures_due_again() {
    let mut batch = Batch::default();
    let a = Arc::new(1u32);
    assert!(batch.texture_due(&a));
    assert!(!batch.texture_due(&a));
    // A copy into title memory or work that may write it may have
    // changed the texture's memory.
    batch.title_written();
    assert!(batch.texture_due(&a));
    assert!(!batch.texture_due(&a));
    // A fresh submission starts over.
    let mut next = Batch::default();
    assert!(next.texture_due(&a));
}

/// `VICTORY_WRITTEN_AT` (#3524 fc05a1b5): a write of ours into title
/// memory makes due again only the textures that read the written
/// bytes; one refreshed before a write elsewhere is not checked again.
/// The old path (`title_written`) and an aliased or empty write make
/// every texture due again, as before.
#[test]
fn title_writes_at_range_only_invalidate_overlapping_textures() {
    let mut batch = Batch::default();
    let (a, b, c) = (Arc::new(1u32), Arc::new(2u32), Arc::new(3u32));
    assert!(batch.texture_due_at(&a, (0x1000, 0x1000)));
    assert!(batch.texture_due_at(&b, (0x4000, 0x1000)));
    // One that reads all of title memory (as `texture_due` notes it).
    assert!(batch.texture_due(&c));
    // A write elsewhere: `a` and `b` stay refreshed.
    batch.title_written_at(0x2000, 0x100);
    assert!(!batch.texture_due_at(&a, (0x1000, 0x1000)));
    assert!(!batch.texture_due_at(&b, (0x4000, 0x1000)));
    assert!(batch.texture_due(&c), "a texture of unknown memory is due after any write");
    // A write over `a` (its last byte) makes only `a` due again.
    batch.title_written_at(0x1fff, 0x100);
    assert!(batch.texture_due_at(&a, (0x1000, 0x1000)));
    assert!(!batch.texture_due_at(&b, (0x4000, 0x1000)));
    // Right after `b`'s end: none.
    batch.title_written_at(0x5000, 0x10);
    assert!(!batch.texture_due_at(&b, (0x4000, 0x1000)));
    // An empty write does all of it, as before.
    batch.title_written_at(0x9000, 0);
    assert!(batch.texture_due_at(&b, (0x4000, 0x1000)));
    // The old path forgets them all.
    batch.title_written();
    assert!(batch.texture_due_at(&a, (0x1000, 0x1000)));
    assert!(batch.texture_due_at(&b, (0x4000, 0x1000)));
}

/// The hashing a submission does for textures in physical-page memory,
/// with every list checking the textures it samples (before) and with
/// each checked once (after). Run with
/// `cargo test --release -p victory-gpu -- --ignored --nocapture texture_checks`.
#[test]
#[ignore = "benchmark"]
fn texture_checks_per_submission() {
    const TEXTURES: usize = 48;
    const SIZE: usize = 4 << 20;
    const LISTS: usize = 12;
    let textures: Vec<Arc<Vec<u8>>> = (0..TEXTURES)
        .map(|t| Arc::new((0..SIZE).map(|i| (i * 31 + t) as u8).collect()))
        .collect();
    let submit = |dedupe: bool| {
        let mut batch = Batch::default();
        let mut hashed = 0usize;
        let started = std::time::Instant::now();
        for _ in 0..LISTS {
            for t in &textures {
                if !dedupe || batch.texture_due(t) {
                    std::hint::black_box(blake3::hash(t));
                    hashed += 1;
                }
            }
        }
        (started.elapsed(), hashed)
    };
    submit(false); // warm up
    let (before, n_before) = submit(false);
    let (after, n_after) = submit(true);
    assert_eq!((n_before, n_after), (TEXTURES * LISTS, TEXTURES));
    println!(
        "{LISTS} lists sampling {TEXTURES} textures of {} MiB: \
         before {n_before} hashes in {before:?}, after {n_after} in {after:?} ({:.1}x)",
        SIZE >> 20,
        before.as_secs_f64() / after.as_secs_f64()
    );
}

#[test]
fn vram_idle_ms_scales_with_pressure() {
    let vram_idle_ms = |memory| super::vram_idle_for(memory, false);
    let keeps = |memory| super::vram_idle_for(memory, true);
    let gib = 1024 * 1024 * 1024;
    assert_eq!(keeps(Some([100, 67, 0, 0])), 600_000);
    assert_eq!(keeps(Some([100, 68, 0, 0])), 30_000);
    assert_eq!(keeps(Some([100, 75, 0, 0])), 2_500);
    assert_eq!(keeps(Some([100, 85, 0, 0])), 1_000);
    assert_eq!(keeps(None), 5_000);
    // Normal (< 75%)
    assert_eq!(vram_idle_ms(Some([10 * gib, 0, 0, 0])), 5_000);
    assert_eq!(vram_idle_ms(Some([10 * gib, 7 * gib, 0, 0])), 5_000);
    assert_eq!(vram_idle_ms(Some([100, 74, 0, 0])), 5_000);
    // Moderate (75%..85%)
    assert_eq!(vram_idle_ms(Some([100, 75, 0, 0])), 2_500);
    assert_eq!(vram_idle_ms(Some([100, 84, 0, 0])), 2_500);
    // High (>= 85%, including over-budget)
    assert_eq!(vram_idle_ms(Some([100, 85, 0, 0])), 1_000);
    assert_eq!(vram_idle_ms(Some([10 * gib, 12 * gib, 0, 0])), 1_000);
    // Missing or zero budget falls back to normal
    assert_eq!(vram_idle_ms(None), 5_000);
    assert_eq!(vram_idle_ms(Some([0, 100, 0, 0])), 5_000);
}

#[test]
fn textures_are_kept_while_the_card_has_room() {
    use super::vram_keep;
    let gib = 1 << 30;
    assert_eq!(vram_keep(100 * gib, 87 * gib).0, 600_000);
    // Past it: the longest idle ones, enough to come down to 85 %.
    let (ms, bytes) = vram_keep(100 * gib, 90 * gib);
    assert_eq!((ms, bytes), (5_000, 5 * gib));
    assert_eq!(vram_keep(100 * gib, 120 * gib), (1_500, 35 * gib));
    assert_eq!(vram_keep(0, 7).0, 5_000);
}

#[test]
fn ram_idle_ms_scales_with_pressure() {
    let ram_idle_ms = |avail| super::ram_idle_for(avail, false);
    assert_eq!(super::ram_idle_for(Some(12 << 30), true), 300_000);
    assert_eq!(super::ram_idle_for(Some((12 << 30) - 1), true), 10_000);
    assert_eq!(super::ram_idle_for(None, true), 10_000);
    let gib = 1024 * 1024 * 1024;
    // Normal (>= 4 GiB)
    assert_eq!(ram_idle_ms(Some(8 * gib)), 10_000);
    assert_eq!(ram_idle_ms(Some(4 * gib)), 10_000);
    // Moderate (2 GiB..4 GiB)
    assert_eq!(ram_idle_ms(Some(4 * gib - 1)), 5_000);
    assert_eq!(ram_idle_ms(Some(2 * gib)), 5_000);
    // High (< 2 GiB)
    assert_eq!(ram_idle_ms(Some(2 * gib - 1)), 2_000);
    assert_eq!(ram_idle_ms(Some(0)), 2_000);
    // Missing falls back to normal
    assert_eq!(ram_idle_ms(None), 10_000);
}

/// The memory line keeps its shape: log tools read it by these words.
#[test]
fn memory_line_shape() {
    let mib = 1 << 20;
    let line = super::memory_line(
        [18_000 * mib, 9_000 * mib, 51_100 * mib, 20_100 * mib, 3_000 * mib],
        123_456,
        [10_300 * mib, 10_400 * mib, 15_900 * mib, 6_200 * mib],
        Some(false),
    );
    assert_eq!(
        line,
        "memory limits: process 18000 MB private, 9000 MB working set, 123456 page faults; commit 31000 of 51100 MB, 3000 MB physical free; card's own 10400 of 10300 MB; shared with the card 6200 of 15900 MB; GPU upload heaps no"
    );
    // No adapter: the card's part reads zero, and commit never goes below zero.
    assert!(super::memory_line([0, 0, 1, 2 * mib, 0], 0, [0; 4], None).contains("commit 0 of 0 MB"));
    assert!(super::memory_line([0; 5], 0, [0; 4], None).ends_with("; GPU upload heaps unknown"));
    assert!(super::memory_line([0; 5], 0, [0; 4], Some(true)).ends_with("; GPU upload heaps yes"));
}
