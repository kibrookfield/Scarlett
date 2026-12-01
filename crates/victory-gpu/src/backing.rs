//! Submission-lived physical backing pins, independent of current guest VAs.
//!
//! A pin preserves identity and storage lifetime, not writer completeness or
//! CPU/GPU ordering. Capture bytes from the pinned pointer itself: resolving an
//! old backing and then reading the current guest VA can pair different data.

pub(crate) mod card;
pub(crate) mod layout;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// The maximum number of exact runs accepted for one request. More fragmented
/// inputs remain unsupported and must use the caller's conservative path.
pub const MAX_RUNS: usize = 4096;

/// A physical allocation's non-recycled identity and byte offset within it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub section: u64,
    pub offset: u64,
}

/// An exact, retained view of physical storage, including its final owner.
///
/// # Safety
/// Metadata and the pointer must remain unchanged for the lease's lifetime.
/// A non-null pointer must expose `len()` committed bytes until the last owner
/// drops the lease, even after guest VA remaps or page-number release. The
/// physical identity must not be reused for another allocation. Implementations
/// must retain their section/window ownership and may not return safe mutable
/// slices: other guest views can alias this storage.
///
/// Pointer access remains unsafe. The caller must establish the access mode,
/// extent, CPU synchronization and GPU completion before dereferencing it.
/// `publish` must invalidate current aliases of this retained identity, rather
/// than resolving saved page numbers or the original guest VA again. It must
/// release owner mapping locks before calling GPU tracking/invalidation code.
pub unsafe trait Lease: Send + Sync {
    fn identity(&self) -> Identity;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn as_ptr(&self) -> *mut u8;

    /// Completed writes to `[offset, offset + len)` within this exact lease.
    /// Called only for nonempty, validated spans, after the stores complete.
    fn publish(&self, offset: usize, len: usize);
}

/// A request-relative run. The lease describes exactly this run's bytes.
#[derive(Clone)]
pub struct Run {
    pub offset: usize,
    pub lease: Arc<dyn Lease>,
}

/// Resolves an entire requested span, or declines it. Runs must be ordered and
/// cover the span exactly. Clone physical owners under the allocation lock,
/// then release it before allocating/committing windows or calling GPU code.
/// Providers must bound fragmentation to `MAX_RUNS` before allocating output.
pub type Provider = fn(address: usize, len: usize) -> Option<Vec<Run>>;

#[derive(Default)]
struct Registry(OnceLock<Provider>);

impl Registry {
    fn install(&self, provider: Provider) -> bool {
        self.0.set(provider).is_ok()
    }

    fn pin(&self, address: usize, len: usize) -> Option<Pinned> {
        valid_request(address, len)?;
        // OnceLock returns the function pointer without keeping a lock over
        // the callback. The provider owns its own bounded locking protocol.
        let provider = *self.0.get()?;
        Pinned::new(address, len, provider(address, len)?)
    }
}

static REGISTRY: Registry = Registry(OnceLock::new());

/// Installs the process-lived provider once. Replacement is rejected, including
/// an identical second installation; already returned pins remain independent.
pub fn install(provider: Provider) -> bool {
    REGISTRY.install(provider)
}

/// Pins exact physical storage. Call outside GPU guards, the write journal and
/// GPU view locks: mapping may hold the allocation lock before taking those.
/// `None` leaves the caller responsible for its conservative unsupported path.
pub fn pin(address: usize, len: usize) -> Option<Pinned> {
    REGISTRY.pin(address, len)
}

pub fn available() -> bool { REGISTRY.0.get().is_some() }

const EPOCH_BUCKET: usize = 1 << 20;
const MAX_EPOCH_BUCKETS: usize = 4096;

/// Invalidates a prepared pin only when this exact guest span changes mapping.
/// Register before resolving physical storage and compare the epoch around
/// that resolution. A token created after a change intentionally starts at 0.
pub(crate) struct Epoch {
    start: usize,
    end: usize,
    generation: AtomicU64,
}

impl Epoch {
    pub(crate) fn current(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

#[derive(Default)]
struct Epochs {
    buckets: BTreeMap<usize, Vec<Weak<Epoch>>>,
    generation: u64,
    tracks_since_cleanup: u8,
}

impl Epochs {
    fn track(&mut self, address: usize, len: usize) -> Option<Arc<Epoch>> {
        valid_request(address, len)?;
        let end = address.checked_add(len)?;
        let (first, last) = (address / EPOCH_BUCKET, (end - 1) / EPOCH_BUCKET);
        if last.checked_sub(first)?.checked_add(1)? > MAX_EPOCH_BUCKETS {
            return None;
        }
        self.tracks_since_cleanup += 1;
        if self.tracks_since_cleanup == 128 {
            self.tracks_since_cleanup = 0;
            self.buckets.retain(|_, entries| {
                entries.retain(|entry| entry.strong_count() != 0);
                !entries.is_empty()
            });
        }
        let epoch = Arc::new(Epoch { start: address, end, generation: AtomicU64::new(0) });
        for bucket in first..=last {
            let entries = self.buckets.entry(bucket).or_default();
            entries.retain(|entry| entry.strong_count() != 0);
            entries.push(Arc::downgrade(&epoch));
        }
        Some(epoch)
    }

    fn mapping_changed(&mut self, address: usize, len: usize) {
        if valid_request(address, len).is_none() {
            return;
        }
        let end = address + len;
        let (first, last) = (address / EPOCH_BUCKET, (end - 1) / EPOCH_BUCKET);
        let generation = self.generation.checked_add(1).expect("physical mapping epoch exhausted");
        self.generation = generation;
        // Iterate registered keys, not every bucket in a possibly large map.
        // Epoch has no Drop callback; releasing an upgraded token cannot
        // re-enter this registry or invoke provider/GPU code.
        for (_, entries) in self.buckets.range_mut(first..=last) {
            entries.retain(|entry| {
                let Some(epoch) = entry.upgrade() else { return false; };
                if epoch.start < end && address < epoch.end {
                    epoch.generation.store(generation, Ordering::Release);
                }
                true
            });
        }
    }
}

static EPOCHS: Mutex<Epochs> = Mutex::new(Epochs {
    buckets: BTreeMap::new(),
    generation: 0,
    tracks_since_cleanup: 0,
});

/// Register before calling the pin provider. Larger/invalid spans return None
/// so the caller can use its global mapping-generation fallback.
pub(crate) fn track(address: usize, len: usize) -> Option<Arc<Epoch>> {
    EPOCHS.lock().unwrap_or_else(|error| error.into_inner()).track(address, len)
}

/// Notify at the owning map/unmap boundary. No pin provider, GPU callback or
/// token Drop callback runs under this registry lock.
pub(crate) fn mapping_changed(address: usize, len: usize) {
    EPOCHS.lock().unwrap_or_else(|error| error.into_inner()).mapping_changed(address, len);
}

fn valid_request(address: usize, len: usize) -> Option<()> {
    if address == 0 || len == 0 || len > isize::MAX as usize {
        return None;
    }
    address.checked_add(len)?;
    Some(())
}

fn valid_run(pointer: usize, len: usize, identity: Identity) -> Option<()> {
    if pointer == 0 || len == 0 || identity.section == 0 {
        return None;
    }
    pointer.checked_add(len)?;
    identity.offset.checked_add(u64::try_from(len).ok()?)?;
    Some(())
}

/// Validated exact coverage plus retained physical storage. No current-VA
/// lookup is needed to read/write its runs or publish completed writes.
pub struct Pinned {
    address: usize,
    len: usize,
    runs: Vec<Run>,
}

impl Pinned {
    /// Physical 64 KiB blocks touched by a request-relative range. Uses only
    /// retained metadata, including after the original guest VA is remapped.
    pub(crate) fn blocks(&self, offset: usize, len: usize) -> Option<Vec<Identity>> {
        let end = offset.checked_add(len).filter(|end| *end <= self.len)?;
        let mut blocks = Vec::new();
        for run in &self.runs {
            let lo = offset.max(run.offset);
            let hi = end.min(run.offset + run.lease.len());
            if lo >= hi { continue; }
            let identity = run.lease.identity();
            let first = identity.offset + (lo - run.offset) as u64;
            let last = identity.offset + (hi - run.offset - 1) as u64;
            for block in first / card::TILE_BYTES..=last / card::TILE_BYTES {
                blocks.push(Identity { section: identity.section, offset: block * card::TILE_BYTES });
            }
        }
        Some(blocks)
    }

    /// Compare physical bytes, independently of how current VA views split runs.
    pub fn same_storage(&self, other: &Self) -> bool {
        if self.address != other.address || self.len != other.len { return false; }
        let (mut left, mut right, mut at) = (0, 0, 0);
        while at < self.len {
            let (a, b) = (&self.runs[left], &other.runs[right]);
            let (ai, bi) = (a.lease.identity(), b.lease.identity());
            if ai.section != bi.section || ai.offset + (at - a.offset) as u64 != bi.offset + (at - b.offset) as u64 {
                return false;
            }
            let ae = a.offset + a.lease.len();
            let be = b.offset + b.lease.len();
            at = ae.min(be);
            if at == ae { left += 1; }
            if at == be { right += 1; }
        }
        true
    }

    pub fn new(address: usize, len: usize, runs: Vec<Run>) -> Option<Self> {
        valid_request(address, len)?;
        if runs.is_empty() || runs.len() > MAX_RUNS {
            return None;
        }
        let mut next = 0;
        for run in &runs {
            let bytes = run.lease.len();
            let identity = run.lease.identity();
            let pointer = run.lease.as_ptr() as usize;
            if run.offset != next {
                return None;
            }
            valid_run(pointer, bytes, identity)?;
            next = next.checked_add(bytes)?;
            if next > len {
                return None;
            }
        }
        (next == len).then_some(Self { address, len, runs })
    }

    pub fn address(&self) -> usize {
        self.address
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    /// Publish only an exact completed write. Invalid spans cause no callbacks;
    /// empty spans within the request succeed without invalidating anything.
    pub fn publish(&self, offset: usize, len: usize) -> bool {
        let Some(end) = offset.checked_add(len).filter(|end| *end <= self.len) else {
            return false;
        };
        for run in &self.runs {
            let from = offset.max(run.offset);
            let to = end.min(run.offset + run.lease.len());
            if from < to {
                run.lease.publish(from - run.offset, to - from);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::sync::Mutex;

    struct Storage {
        identity: Identity,
        bytes: Box<[UnsafeCell<u8>]>,
        writes: Mutex<Vec<(usize, usize)>>,
    }

    impl Storage {
        fn new(section: u64, offset: u64, len: usize, value: u8) -> Arc<Self> {
            Arc::new(Self {
                identity: Identity { section, offset },
                bytes: (0..len).map(|_| UnsafeCell::new(value)).collect(),
                writes: Mutex::default(),
            })
        }
    }

    // SAFETY: storage and identity stay fixed; raw accesses in these tests are
    // read-only and callbacks only append to the protected publication log.
    unsafe impl Sync for Storage {}

    // SAFETY: the boxed cells remain live while any Arc owns this lease;
    // publications use the retained allocation, without resolving guest VAs.
    unsafe impl Lease for Storage {
        fn identity(&self) -> Identity {
            self.identity
        }
        fn len(&self) -> usize {
            self.bytes.len()
        }
        fn as_ptr(&self) -> *mut u8 {
            self.bytes.as_ptr().cast::<u8>().cast_mut()
        }
        fn publish(&self, offset: usize, len: usize) {
            assert!(len != 0 && offset + len <= self.bytes.len());
            self.writes.lock().unwrap().push((offset, len));
        }
    }

    fn run(offset: usize, section: u64, physical: u64, len: usize) -> Run {
        Run {
            offset,
            lease: Storage::new(section, physical, len, 0x31),
        }
    }

    fn first(address: usize, len: usize) -> Option<Vec<Run>> {
        (address == 0x1000).then(|| vec![run(0, 7, 64, len)])
    }

    fn replacement(_: usize, len: usize) -> Option<Vec<Run>> {
        Some(vec![run(0, 8, 128, len)])
    }

    #[test]
    fn physical_blocks_follow_runs_and_not_guest_addresses() {
        let tile = card::TILE_BYTES;
        let pinned = Pinned::new(0x1000, 20, vec![
            run(0, 7, tile - 3, 6), run(6, 8, tile * 4 + 1, 14),
        ]).unwrap();
        assert_eq!(pinned.blocks(0, 20).unwrap(), vec![
            Identity { section: 7, offset: 0 },
            Identity { section: 7, offset: tile },
            Identity { section: 8, offset: tile * 4 },
        ]);
        assert_eq!(pinned.blocks(3, 3).unwrap(), vec![Identity { section: 7, offset: tile }]);
        assert!(pinned.blocks(20, 0).unwrap().is_empty());
        assert!(pinned.blocks(20, 1).is_none());
        assert!(pinned.blocks(usize::MAX, 2).is_none());
        let alias = Pinned::new(0x9000, 6, vec![run(0, 7, tile - 3, 6)]).unwrap();
        assert_eq!(pinned.blocks(0, 6), alias.blocks(0, 6));
        let next_generation = Pinned::new(0x1000, 6, vec![run(0, 9, tile - 3, 6)]).unwrap();
        assert_ne!(pinned.blocks(0, 6), next_generation.blocks(0, 6));
    }

    #[test]
    fn provider_is_once_installed_and_existing_pins_keep_storage() {
        let registry = Registry::default();
        assert!(registry.pin(0x1000, 4).is_none());
        assert!(registry.install(first));
        let pinned = registry.pin(0x1000, 4).unwrap();
        let weak = Arc::downgrade(&pinned.runs()[0].lease);
        assert!(!registry.install(replacement));
        assert!(!registry.install(first));
        assert_eq!(pinned.address(), 0x1000);
        assert_eq!(pinned.len(), 4);
        assert_eq!(
            pinned.runs()[0].lease.identity(),
            Identity {
                section: 7,
                offset: 64
            }
        );
        assert_eq!(
            registry.pin(0x1000, 4).unwrap().runs()[0]
                .lease
                .identity()
                .section,
            7
        );
        assert!(registry.pin(0x2000, 4).is_none());
        // SAFETY: a live retained lease, with no concurrent writers.
        assert_eq!(unsafe { pinned.runs()[0].lease.as_ptr().read() }, 0x31);
        assert!(weak.upgrade().is_some());
        drop(pinned);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn reused_guest_address_does_not_replace_the_pinned_generation() {
        let old = Storage::new(11, 0, 8, 0x41);
        let weak = Arc::downgrade(&old);
        let pinned = Pinned::new(
            0x2000,
            8,
            vec![Run {
                offset: 0,
                lease: old.clone(),
            }],
        )
        .unwrap();
        drop(old); // page-number and guest mapping owners may now be gone
        let new = Storage::new(12, 0, 8, 0x52);
        let remapped = Pinned::new(
            0x2000,
            8,
            vec![Run {
                offset: 0,
                lease: new.clone(),
            }],
        )
        .unwrap();
        assert_ne!(
            pinned.runs()[0].lease.identity(),
            remapped.runs()[0].lease.identity()
        );
        // SAFETY: both retained allocations are live, with no writers.
        unsafe {
            assert_eq!(pinned.runs()[0].lease.as_ptr().read(), 0x41);
            assert_eq!(remapped.runs()[0].lease.as_ptr().read(), 0x52);
        }
        assert!(pinned.publish(2, 3));
        assert_eq!(*weak.upgrade().unwrap().writes.lock().unwrap(), [(2, 3)]);
        assert!(new.writes.lock().unwrap().is_empty());
        drop(pinned);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn exact_scattered_coverage_and_publication_stay_with_each_owner() {
        let a = Storage::new(21, 128, 4, 1);
        let b = Storage::new(22, 256, 6, 2);
        let pinned = Pinned::new(
            0x3000,
            10,
            vec![
                Run {
                    offset: 0,
                    lease: a.clone(),
                },
                Run {
                    offset: 4,
                    lease: b.clone(),
                },
            ],
        )
        .unwrap();
        assert!(pinned.publish(2, 5));
        assert_eq!(*a.writes.lock().unwrap(), [(2, 2)]);
        assert_eq!(*b.writes.lock().unwrap(), [(0, 3)]);
        assert!(pinned.publish(10, 0));
        for (offset, len) in [(10, 1), (11, 0), (usize::MAX, 2)] {
            assert!(!pinned.publish(offset, len));
        }
        assert_eq!(*a.writes.lock().unwrap(), [(2, 2)]);
        assert_eq!(*b.writes.lock().unwrap(), [(0, 3)]);
    }

    #[test]
    fn invalid_coverage_is_declined_without_partial_pins() {
        for runs in [
            vec![],
            vec![run(1, 1, 0, 4)],
            vec![run(0, 1, 0, 3)],
            vec![run(0, 1, 0, 5)],
            vec![run(0, 1, 0, 2), run(3, 2, 0, 1)],
            vec![run(0, 1, 0, 3), run(2, 2, 0, 2)],
            vec![run(0, 1, 0, 0)],
            vec![run(0, 0, 0, 4)],
            vec![run(0, 1, u64::MAX - 1, 4)],
        ] {
            assert!(Pinned::new(0x1000, 4, runs).is_none());
        }
        assert!(Pinned::new(0, 4, vec![run(0, 1, 0, 4)]).is_none());
        assert!(Pinned::new(usize::MAX - 1, 4, vec![run(0, 1, 0, 4)]).is_none());
        assert!(Pinned::new(0x1000, 0, vec![]).is_none());
        assert!(Pinned::new(1, isize::MAX as usize + 1, vec![]).is_none());
        let runs = (0..=MAX_RUNS)
            .map(|offset| run(offset, 1, offset as u64, 1))
            .collect();
        assert!(Pinned::new(0x1000, MAX_RUNS + 1, runs).is_none());
    }

    #[test]
    fn null_and_overflowing_pointer_metadata_is_declined() {
        let identity = Identity {
            section: 1,
            offset: 8,
        };
        assert!(valid_run(0, 4, identity).is_none());
        assert!(valid_run(usize::MAX - 1, 4, identity).is_none());
        assert!(
            valid_run(
                0x1000,
                4,
                Identity {
                    section: 1,
                    offset: u64::MAX - 1
                }
            )
            .is_none()
        );
        assert!(valid_run(0x1000, 4, identity).is_some());
    }

    #[test]
    fn epoch_changes_test_exact_ranges_within_one_bucket() {
        let mut epochs = Epochs::default();
        let a = epochs.track(0x1000, 16).unwrap();
        let b = epochs.track(0x1010, 16).unwrap();
        let c = epochs.track(0x1200, 16).unwrap();
        epochs.mapping_changed(0x100f, 1);
        assert_eq!((a.current(), b.current(), c.current()), (1, 0, 0));
        epochs.mapping_changed(0x1010, 1);
        assert_eq!((a.current(), b.current(), c.current()), (1, 2, 0));
        epochs.mapping_changed(0x0ff0, 16);
        assert_eq!((a.current(), b.current(), c.current()), (1, 2, 0));
        epochs.mapping_changed(0x100f, 2);
        assert_eq!((a.current(), b.current(), c.current()), (4, 4, 0));
    }

    #[test]
    fn epoch_multi_bucket_overlaps_share_one_notification_generation() {
        let mut epochs = Epochs::default();
        let a = epochs.track(EPOCH_BUCKET - 8, EPOCH_BUCKET + 16).unwrap();
        let b = epochs.track(EPOCH_BUCKET + 4, 32).unwrap();
        let c = epochs.track(EPOCH_BUCKET * 3, 1).unwrap();
        epochs.mapping_changed(EPOCH_BUCKET, EPOCH_BUCKET + 1);
        assert_eq!((a.current(), b.current(), c.current()), (1, 1, 0));
        epochs.mapping_changed(1, EPOCH_BUCKET * 4);
        assert_eq!((a.current(), b.current(), c.current()), (2, 2, 2));
    }

    #[test]
    fn epoch_registration_after_a_notification_starts_at_zero() {
        let mut epochs = Epochs::default();
        let before = epochs.track(0x2000, 4).unwrap();
        epochs.mapping_changed(0x2000, 4);
        let after = epochs.track(0x2000, 4).unwrap();
        assert_eq!((before.current(), after.current()), (1, 0));
        epochs.mapping_changed(0x2002, 1);
        assert_eq!((before.current(), after.current()), (2, 2));
    }

    #[test]
    fn epoch_invalid_requests_are_no_ops_and_large_spans_decline() {
        let mut epochs = Epochs::default();
        let token = epochs.track(0x4000, 4).unwrap();
        for (address, len) in [(0, 4), (0x4000, 0), (usize::MAX - 1, 4), (1, isize::MAX as usize + 1)] {
            assert!(epochs.track(address, len).is_none());
            epochs.mapping_changed(address, len);
        }
        assert_eq!(token.current(), 0);
        assert_eq!(epochs.generation, 0);
        assert!(epochs.track(1, EPOCH_BUCKET * MAX_EPOCH_BUCKETS).is_none());
        assert!(epochs.track(EPOCH_BUCKET, EPOCH_BUCKET * MAX_EPOCH_BUCKETS).is_some());
    }

    #[test]
    fn epoch_registration_and_notifications_are_serialized() {
        let epochs = Arc::new(Mutex::new(Epochs::default()));
        let start = Arc::new(std::sync::Barrier::new(2));
        let (tokens, ()) = std::thread::scope(|scope| {
            let register = scope.spawn(|| {
                start.wait();
                (0..256).map(|_| epochs.lock().unwrap().track(0x8000, 8).unwrap()).collect::<Vec<_>>()
            });
            let notify = scope.spawn(|| {
                start.wait();
                for _ in 0..256 { epochs.lock().unwrap().mapping_changed(0x8000, 8); }
            });
            (register.join().unwrap(), notify.join().unwrap())
        });
        let disjoint = epochs.lock().unwrap().track(0x9000, 8).unwrap();
        epochs.lock().unwrap().mapping_changed(0x8000, 8);
        assert!(tokens.iter().all(|token| token.current() == 257));
        assert_eq!(disjoint.current(), 0);
        // Exercise the process-wide public seam separately from local registries.
        let token = track(0x7000_0000, 8).unwrap();
        let before = token.current();
        mapping_changed(0x7000_0000, 8);
        assert!(token.current() > before);
    }

    #[test]
    fn epoch_dead_entries_are_cleaned_locally_and_by_track_128() {
        let mut epochs = Epochs::default();
        drop(epochs.track(EPOCH_BUCKET * 9, 1).unwrap());
        for i in 0..126 { drop(epochs.track(EPOCH_BUCKET * (100 + i), 1).unwrap()); }
        assert!(epochs.buckets.contains_key(&9));
        let live = epochs.track(EPOCH_BUCKET * 999, 1).unwrap();
        assert_eq!(epochs.buckets.len(), 1);
        assert!(!epochs.buckets.contains_key(&9));
        drop(live);
        let replacement = epochs.track(EPOCH_BUCKET * 999, 1).unwrap();
        assert_eq!(epochs.buckets[&999].len(), 1);
        epochs.mapping_changed(EPOCH_BUCKET * 999, 1);
        assert_eq!(replacement.current(), 1);
    }

    #[test]
    fn epoch_generation_exhaustion_never_wraps_to_zero() {
        let mut epochs = Epochs::default();
        let token = epochs.track(0x3000, 4).unwrap();
        epochs.generation = u64::MAX;
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| epochs.mapping_changed(0x3000, 4))).is_err());
        assert_eq!(token.current(), 0);
        assert_eq!(epochs.generation, u64::MAX);
    }
}
