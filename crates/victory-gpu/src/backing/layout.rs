//! Retained CPU sources for a full-tile native view, without GPU authority.
//! Capture outside caller locks. This module neither reads bytes nor orders
//! CPU/GPU writers; unsupported layouts retain the caller's existing route.

use std::sync::Arc;

use super::{Identity, Lease, Pinned, Run, card};

pub(crate) struct TileSource {
    pub(crate) key: card::Key,
    pub(crate) lease: Arc<dyn Lease>,
}

pub(crate) struct Plan {
    pub(crate) prefix: usize,
    pub(crate) len: usize,
    pub(crate) logical: Arc<Pinned>,
    pub(crate) tiles: Vec<TileSource>,
}

/// Pins one rounded envelope. No caller allocation, mapping, journal or GPU
/// locks may be held: the provider owns the physical allocation lock order.
pub(crate) fn capture(address: usize, len: usize) -> Option<Plan> {
    capture_with(address, len, super::pin)
}

fn capture_with(address: usize, len: usize,
    pin: impl FnOnce(usize, usize) -> Option<Pinned>,
) -> Option<Plan> {
    let tile = usize::try_from(card::TILE_BYTES).ok()?;
    if address == 0 || len == 0 { return None; }
    let end = address.checked_add(len)?;
    let start = address & !(tile - 1);
    let rounded_end = end.checked_add(tile - 1)? & !(tile - 1);
    let bytes = rounded_end.checked_sub(start)?;
    let count = bytes / tile;
    if start == 0 || count == 0 || count > card::MAX_VIEW_TILES { return None; }
    let prefix = address - start;
    let logical_end = prefix.checked_add(len)?;
    let envelope = pin(start, bytes)?;
    if envelope.address() != start || envelope.len() != bytes { return None; }

    let mut tiles = Vec::with_capacity(count);
    let mut logical = Vec::with_capacity(envelope.runs().len());
    for run in envelope.runs() {
        let identity = run.lease.identity();
        let run_len = run.lease.len();
        if run.offset % tile != 0 || run_len % tile != 0
            || identity.offset % card::TILE_BYTES != 0
        { return None; }
        for at in (0..run_len).step_by(tile) {
            let lease: Arc<dyn Lease> = Arc::new(SliceLease::new(run.lease.clone(), at, tile)?);
            let identity = lease.identity();
            tiles.push(TileSource {
                key: card::Key { section: identity.section, offset: identity.offset },
                lease,
            });
        }
        let from = prefix.max(run.offset);
        let to = logical_end.min(run.offset.checked_add(run_len)?);
        if from < to {
            logical.push(Run {
                offset: from - prefix,
                lease: Arc::new(SliceLease::new(run.lease.clone(), from - run.offset, to - from)?),
            });
        }
    }
    if tiles.len() != count { return None; }
    Some(Plan { prefix, len, logical: Arc::new(Pinned::new(address, len, logical)?), tiles })
}

struct SliceLease {
    owner: Arc<dyn Lease>,
    offset: usize,
    len: usize,
}

impl SliceLease {
    fn new(owner: Arc<dyn Lease>, offset: usize, len: usize) -> Option<Self> {
        let end = offset.checked_add(len)?;
        if len == 0 || end > owner.len() { return None; }
        owner.identity().offset.checked_add(u64::try_from(end).ok()?)?;
        (owner.as_ptr() as usize).checked_add(end)?;
        Some(Self { owner, offset, len })
    }
}

// SAFETY: immutable subrange metadata retains the original physical owner;
// pointer access and completed-write publication keep the Lease contract.
unsafe impl Lease for SliceLease {
    fn identity(&self) -> Identity {
        let identity = self.owner.identity();
        Identity { section: identity.section, offset: identity.offset + self.offset as u64 }
    }
    fn len(&self) -> usize { self.len }
    fn as_ptr(&self) -> *mut u8 { self.owner.as_ptr().wrapping_add(self.offset) }
    fn publish(&self, offset: usize, len: usize) {
        if len == 0 || offset.checked_add(len).is_none_or(|end| end > self.len) { return; }
        self.owner.publish(self.offset + offset, len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::sync::Mutex;

    const TILE: usize = card::TILE_BYTES as usize;

    struct Source {
        identity: Identity,
        data: UnsafeCell<Box<[u8]>>,
        published: Mutex<Vec<(usize, usize)>>,
    }

    impl Source {
        fn new(section: u64, offset: u64, len: usize) -> Arc<Self> {
            Arc::new(Self {
                identity: Identity { section, offset },
                data: UnsafeCell::new(vec![0x5a; len].into_boxed_slice()),
                published: Mutex::default(),
            })
        }
    }

    // SAFETY: fixtures never concurrently dereference their retained writable
    // storage; only immutable metadata and synchronized publication are used.
    unsafe impl Sync for Source {}
    // SAFETY: stable Box storage is retained and publication records only the
    // exact validated owner-relative range, without resolving guest mappings.
    unsafe impl Lease for Source {
        fn identity(&self) -> Identity { self.identity }
        fn len(&self) -> usize {
            // SAFETY: the Box is never resized or mutably borrowed.
            unsafe { (&*self.data.get()).len() }
        }
        fn as_ptr(&self) -> *mut u8 {
            // SAFETY: no dereference is exposed as a safe reference.
            unsafe { (&*self.data.get()).as_ptr().cast_mut() }
        }
        fn publish(&self, offset: usize, len: usize) {
            assert!(len > 0 && offset.checked_add(len).is_some_and(|end| end <= self.len()));
            self.published.lock().unwrap().push((offset, len));
        }
    }

    fn run(offset: usize, source: &Arc<Source>) -> Run {
        Run { offset, lease: source.clone() }
    }

    #[test]
    fn prefix_and_logical_pin_come_from_one_full_envelope() {
        let source = Source::new(7, 3 * TILE as u64, 2 * TILE);
        let (address, len) = (0x2_0000 + 113, TILE + 77);
        let mut calls = 0;
        let plan = capture_with(address, len, |start, bytes| {
            calls += 1;
            assert_eq!((start, bytes), (0x2_0000, 2 * TILE));
            Pinned::new(start, bytes, vec![run(0, &source)])
        }).unwrap();
        assert_eq!(calls, 1);
        assert_eq!((plan.prefix, plan.len), (113, len));
        assert_eq!((plan.logical.address(), plan.logical.len()), (address, len));
        assert_eq!(plan.tiles.len(), 2);
        for (i, tile) in plan.tiles.iter().enumerate() {
            assert_eq!(tile.key, card::Key { section: 7, offset: (3 + i) as u64 * TILE as u64 });
            assert_eq!(tile.lease.len(), TILE);
            assert_eq!(tile.lease.as_ptr(), source.as_ptr().wrapping_add(i * TILE));
        }
        let logical = &plan.logical.runs()[0].lease;
        assert_eq!(logical.identity(), Identity { section: 7, offset: 3 * TILE as u64 + 113 });
        assert_eq!(logical.as_ptr(), source.as_ptr().wrapping_add(113));
        assert!(source.published.lock().unwrap().is_empty());
    }

    #[test]
    fn split_sections_and_repeated_keys_preserve_order_and_sources() {
        let first = Source::new(7, 0, TILE);
        let second = Source::new(9, 5 * TILE as u64, TILE);
        let repeated = first.clone();
        let plan = capture_with(0x4_0000 + 113, 3 * TILE - 226, |start, bytes| {
            Pinned::new(start, bytes, vec![run(0, &first), run(TILE, &second), run(2 * TILE, &repeated)])
        }).unwrap();
        assert_eq!(plan.tiles.iter().map(|t| t.key).collect::<Vec<_>>(), vec![
            card::Key { section: 7, offset: 0 }, card::Key { section: 9, offset: 5 * TILE as u64 },
            card::Key { section: 7, offset: 0 },
        ]);
        assert_eq!(plan.tiles[0].lease.as_ptr(), first.as_ptr());
        assert_eq!(plan.tiles[2].lease.as_ptr(), repeated.as_ptr());
        assert_eq!(plan.logical.runs().iter().map(|r| (r.offset, r.lease.len())).collect::<Vec<_>>(),
            vec![(0, TILE - 113), (TILE - 113, TILE), (2 * TILE - 113, TILE - 113)]);
    }

    #[test]
    fn publication_propagates_exact_clipped_owner_offsets() {
        let first = Source::new(7, 0, TILE);
        let second = Source::new(9, 0, TILE);
        let plan = capture_with(0x6_0000 + 113, 2 * TILE - 226, |start, bytes| {
            Pinned::new(start, bytes, vec![run(0, &first), run(TILE, &second)])
        }).unwrap();
        assert!(plan.logical.publish(TILE - 118, 12));
        assert_eq!(*first.published.lock().unwrap(), vec![(TILE - 5, 5)]);
        assert_eq!(*second.published.lock().unwrap(), vec![(0, 7)]);
        plan.tiles[1].lease.publish(19, 3);
        assert_eq!(*second.published.lock().unwrap(), vec![(0, 7), (19, 3)]);
        assert!(!plan.logical.publish(plan.len - 1, 2));
        plan.tiles[1].lease.publish(TILE - 1, 2);
        plan.tiles[1].lease.publish(usize::MAX, 2);
        plan.tiles[1].lease.publish(0, 0);
        assert_eq!(*second.published.lock().unwrap(), vec![(0, 7), (19, 3)]);
    }

    #[test]
    fn logical_and_tile_sources_retain_original_mapping_owner() {
        let source = Source::new(7, 0, TILE);
        let weak = Arc::downgrade(&source);
        let mut mapping = Some(source);
        let mut plan = capture_with(0x8_0000 + 113, 17, |start, bytes| {
            Pinned::new(start, bytes, vec![run(0, mapping.as_ref().unwrap())])
        }).unwrap();
        drop(mapping.take());
        assert!(weak.upgrade().is_some());
        let logical = plan.logical.clone();
        plan.tiles.clear();
        drop(plan);
        assert!(logical.publish(2, 3));
        assert_eq!(*weak.upgrade().unwrap().published.lock().unwrap(), vec![(115, 3)]);
        drop(logical);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn invalid_envelopes_decline_before_calling_provider() {
        for (address, len) in [
            (0, TILE), (TILE, 0), (113, 5), (usize::MAX - 3, 8),
            (usize::MAX - TILE, TILE - 1), (TILE, (card::MAX_VIEW_TILES + 1) * TILE),
            (TILE + 113, card::MAX_VIEW_TILES * TILE),
        ] {
            assert!(capture_with(address, len, |_, _| panic!("invalid envelope reached provider")).is_none());
        }
    }

    #[test]
    fn capacity_boundary_is_admitted_and_wrong_envelope_is_declined() {
        let mut called = false;
        assert!(capture_with(TILE, card::MAX_VIEW_TILES * TILE, |start, bytes| {
            called = true;
            assert_eq!((start, bytes), (TILE, card::MAX_VIEW_TILES * TILE));
            None
        }).is_none());
        assert!(called);
        let source = Source::new(7, 0, TILE);
        assert!(capture_with(TILE, 17, |start, bytes| {
            Pinned::new(start + TILE, bytes, vec![run(0, &source)])
        }).is_none());
        let source = Source::new(7, 0, 2 * TILE);
        assert!(capture_with(TILE, 17, |start, _| {
            Pinned::new(start, 2 * TILE, vec![run(0, &source)])
        }).is_none());
    }

    #[test]
    fn misaligned_physical_runs_remain_unsupported() {
        let misaligned = Source::new(7, 113, TILE);
        assert!(capture_with(TILE, 17, |start, bytes| {
            Pinned::new(start, bytes, vec![run(0, &misaligned)])
        }).is_none());
        let first = Source::new(7, 0, 113);
        let second = Source::new(9, 0, TILE - 113);
        assert!(capture_with(TILE, 17, |start, bytes| {
            Pinned::new(start, bytes, vec![run(0, &first), run(113, &second)])
        }).is_none());
        assert!(capture_with(TILE, 17, |_, _| None).is_none());
    }
}
