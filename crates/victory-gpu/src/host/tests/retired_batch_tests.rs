use super::{Retired, merge_retired};

fn stamps(q: &std::collections::VecDeque<(u64, Retired)>) -> Vec<u64> {
    q.iter().map(|e| e.0).collect()
}

/// A batch goes in number order, behind entries of its numbers, so the
/// prefix `bury` drops is the same as had each gone in at once (sorted).
#[test]
fn a_late_batch_keeps_the_list_in_number_order() {
    let any = |n: u64| (n, Retired::Any(Box::new(n)));
    let mut q: std::collections::VecDeque<_> = [1, 3, 3, 7].into_iter().map(any).collect();
    let mut batch: Vec<_> = [8, 2, 3, 0, 9].into_iter().map(any).collect();
    merge_retired(&mut q, &mut batch);
    assert!(batch.is_empty());
    assert_eq!(stamps(&q), [0, 1, 2, 3, 3, 3, 7, 8, 9]);
    let mut none = Vec::new();
    merge_retired(&mut q, &mut none);
    assert_eq!(q.len(), 9);
}

/// Nothing is dropped by batching: every object is still held until
/// the list lets it go.
#[test]
fn batched_objects_live_until_the_list_drops_them() {
    let alive = std::sync::Arc::new(());
    let mut q = std::collections::VecDeque::new();
    let mut batch: Vec<(u64, Retired)> = (0..300).map(|n| (n % 7, Retired::Any(Box::new(alive.clone())))).collect();
    merge_retired(&mut q, &mut batch);
    assert_eq!(std::sync::Arc::strong_count(&alive), 301);
    q.clear();
    assert_eq!(std::sync::Arc::strong_count(&alive), 1);
}

#[test]
fn sweep_interval_and_removed_fence_sentinel() {
    assert_eq!(super::Host::sweep_every_ms(false), 15_000);
    assert_eq!(super::Host::sweep_every_ms(true), 1_500);
    assert!(super::fence_device_removed(u64::MAX));
    assert!(!super::fence_device_removed(u64::MAX - 1));
}
