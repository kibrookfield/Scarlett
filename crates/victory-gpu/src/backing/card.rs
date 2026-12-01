//! Shared physical buffer tiles. This module owns storage and native lifetime,
//! not CPU writer discovery, resource states, publication, or queue ordering.
//!
//! Every view must be fully initialized before use. Aliased views need the
//! appropriate aliasing barrier; a shared tile is not itself a barrier.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

pub(crate) const TILE_BYTES: u64 = 64 << 10;
pub(crate) const SLAB_BYTES: u64 = 16 << 20;
const SLAB_TILES: usize = (SLAB_BYTES / TILE_BYTES) as usize;
/// Bounds each native mapping operation and its temporary metadata.
pub(crate) const MAX_VIEW_TILES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub section: u64,
    /// Byte offset within the Section, aligned to 64 KiB.
    pub offset: u64,
}

impl Key {
    fn valid(self) -> bool {
        self.section != 0 && self.offset % TILE_BYTES == 0
            && self.offset.checked_add(TILE_BYTES).is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unsupported {
    TiledBuffers,
    Identity,
    Capacity,
    View,
    Device,
}

#[derive(Debug)]
pub(crate) enum Error {
    Unsupported(Unsupported),
    /// The caller's existing budget declined an actual 16 MiB heap.
    Budget,
    Native(windows::core::Error),
}

impl From<windows::core::Error> for Error {
    fn from(error: windows::core::Error) -> Self { Self::Native(error) }
}

/// An existing budget's RAII charge. Drop must return the reservation. The
/// native heap retains this owner until its final COM release, including any
/// native references outside the Rust slab wrapper.
pub(crate) type BudgetLease = Box<dyn Send + Sync>;

#[derive(Default)]
struct Directory {
    keys: HashMap<Key, Weak<Tile>>,
    slabs: Vec<Weak<Slab>>,
}

pub(crate) struct Pool {
    device: ID3D12Device,
    /// Caller-selected metadata/live-tile cap; native bytes are charged by
    /// `acquire_budget`, not a second hidden global budget.
    max_tiles: usize,
    directory: Mutex<Directory>,
}

impl Pool {
    pub(crate) fn new(device: &ID3D12Device, max_tiles: usize) -> Result<Self, Error> {
        if max_tiles == 0 { return Err(Error::Unsupported(Unsupported::Capacity)); }
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
        // SAFETY: an output of the queried structure's exact size.
        unsafe {
            device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS,
                (&raw mut options).cast(), size_of_val(&options) as u32)?;
        }
        if options.TiledResourcesTier == D3D12_TILED_RESOURCES_TIER_NOT_SUPPORTED {
            return Err(Error::Unsupported(Unsupported::TiledBuffers));
        }
        Ok(Self { device: device.clone(), max_tiles, directory: Mutex::default() })
    }

    /// Canonicalizes one physical key. Budget callbacks and native allocation
    /// run outside the directory lock. Concurrent misses may create redundant
    /// candidates; only one is published, and every loser returns its charge.
    pub(crate) fn tile(&self, key: Key,
        acquire_budget: impl FnOnce(u64) -> Option<BudgetLease>,
    ) -> Result<Arc<Tile>, Error> {
        if !key.valid() { return Err(Error::Unsupported(Unsupported::Identity)); }
        let slabs = {
            let mut directory = self.directory.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tile) = directory.keys.get(&key).and_then(Weak::upgrade) {
                return Ok(tile);
            }
            directory.keys.retain(|_, tile| tile.strong_count() != 0);
            directory.slabs.retain(|slab| slab.strong_count() != 0);
            if directory.keys.len() >= self.max_tiles {
                return Err(Error::Unsupported(Unsupported::Capacity));
            }
            directory.slabs.iter().filter_map(Weak::upgrade).collect::<Vec<_>>()
        };
        let candidate = slabs.iter().find_map(|slab| slab.take(key)).map(Ok::<Arc<Tile>, Error>)
            .unwrap_or_else(|| {
                let charge = acquire_budget(SLAB_BYTES).ok_or(Error::Budget)?;
                let slab = Slab::new(&self.device, charge)?;
                Ok(slab.take(key).expect("new slab has free tiles"))
            })?;
        let winner = {
            let mut directory = self.directory.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(tile) = directory.keys.get(&key).and_then(Weak::upgrade) {
                Ok(tile)
            } else {
                directory.keys.retain(|_, tile| tile.strong_count() != 0);
                if directory.keys.len() >= self.max_tiles {
                    Err(Error::Unsupported(Unsupported::Capacity))
                } else {
                    if !directory.slabs.iter().any(|slab| slab.ptr_eq(&Arc::downgrade(&candidate.slab))) {
                        directory.slabs.push(Arc::downgrade(&candidate.slab));
                    }
                    directory.keys.insert(key, Arc::downgrade(&candidate));
                    Ok(candidate.clone())
                }
            }
        };
        // A native heap/charge destructor must not run under directory locks.
        drop(candidate);
        winner
    }
}

struct Slab {
    heap: ID3D12Heap,
    device: ID3D12Device,
    occupied: Mutex<[u64; SLAB_TILES / 64]>,
}

impl Slab {
    fn new(device: &ID3D12Device, charge: BudgetLease) -> Result<Arc<Self>, Error> {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: SLAB_BYTES,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: TILE_BYTES,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: device creation with owned output. `charge` rolls back on
        // failure and is attached before the heap can escape.
        unsafe { device.CreateHeap(&desc, &mut heap)?; }
        let heap = heap.ok_or_else(|| Error::Native(windows::core::Error::from_hresult(HRESULT(0x8000_4005u32 as i32))))?;
        retain(&heap, Retained::Budget(charge))?;
        Ok(Arc::new(Self { heap, device: device.clone(), occupied: Mutex::new([0; SLAB_TILES / 64]) }))
    }

    fn take(self: &Arc<Self>, key: Key) -> Option<Arc<Tile>> {
        let mut occupied = self.occupied.lock().unwrap_or_else(|e| e.into_inner());
        for (word_index, word) in occupied.iter_mut().enumerate() {
            if *word != u64::MAX {
                let bit = (!*word).trailing_zeros() as usize;
                *word |= 1 << bit;
                return Some(Arc::new(Tile { key, slab: self.clone(), index: (word_index * 64 + bit) as u32 }));
            }
        }
        None
    }
}

pub(crate) struct Tile {
    key: Key,
    slab: Arc<Slab>,
    index: u32,
}

impl Tile {
    pub(crate) fn key(&self) -> Key { self.key }
}

impl Drop for Tile {
    fn drop(&mut self) {
        let index = self.index as usize;
        let mut occupied = self.slab.occupied.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert_ne!(occupied[index / 64] & (1 << (index % 64)), 0);
        occupied[index / 64] &= !(1 << (index % 64));
    }
}

/// The resource's native clones retain the current mapping's tile owners.
/// Submission code must retain a native resource reference through actual
/// completion; native D3D12 command lists do not retain resource references.
pub(crate) struct View {
    resource: ID3D12Resource,
    tiles: Vec<Arc<Tile>>,
    generation: u64,
}

impl View {
    pub(crate) fn new(device: &ID3D12Device, queue: &ID3D12CommandQueue,
        tiles: Vec<Arc<Tile>>, flags: D3D12_RESOURCE_FLAGS,
    ) -> Result<Self, Error> {
        validate_tiles(device, &tiles)?;
        validate_queue(device, queue)?;
        if flags != D3D12_RESOURCE_FLAG_NONE && flags != D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS {
            return Err(Error::Unsupported(Unsupported::View));
        }
        let plan = mapping_plan(&tiles);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: tiles.len() as u64 * TILE_BYTES,
            Height: 1, DepthOrArraySize: 1, MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, Flags: flags,
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: plain reserved buffer creation; it has no initial storage.
        unsafe { device.CreateReservedResource(&desc, D3D12_RESOURCE_STATE_COMMON, None, &mut resource)?; }
        let resource = resource.ok_or_else(|| Error::Native(windows::core::Error::from_hresult(HRESULT(0x8000_4005u32 as i32))))?;
        retain(&resource, Retained::Tiles(tiles.clone()))?;
        map(queue, &resource, &plan);
        Ok(Self { resource, tiles, generation: 1 })
    }

    pub(crate) fn resource(&self) -> &ID3D12Resource { &self.resource }
    pub(crate) fn generation(&self) -> u64 { self.generation }

    /// Replaces physical mappings without changing this resource's GPU VA.
    /// Every COM clone observes the new generation; it is not a snapshot.
    ///
    /// # Safety
    /// Establish actual completion of ALL earlier uses of this resource on
    /// EVERY queue (including recorded-but-unsubmitted references), and exclude
    /// concurrent submission/remapping. A Signal/Wait request is insufficient.
    /// Subsequent uses must be ordered after these mappings, with cross-queue
    /// waits where needed. Preserve/init bytes and insert aliasing/state
    /// barriers as required; this operation provides neither byte migration
    /// nor writer synchronization. All queues/device/tiles must share a device.
    pub(crate) unsafe fn remap_after_completion(&mut self, queue: &ID3D12CommandQueue,
        tiles: Vec<Arc<Tile>>,
    ) -> Result<(), Error> {
        if tiles.len() != self.tiles.len() || self.generation == u64::MAX {
            return Err(Error::Unsupported(Unsupported::View));
        }
        validate_tiles(&self.tiles[0].slab.device, &tiles)?;
        validate_queue(&self.tiles[0].slab.device, queue)?;
        // Allocate every native-call array before replacing the lifetime
        // notice, so an allocation unwind cannot expose a partially remapped
        // resource whose old physical owners have already been released.
        let plan = mapping_plan(&tiles);
        // Install the next owners before publishing native mappings. The old
        // `self.tiles` remain alive through every call and release afterward.
        retain(&self.resource, Retained::Tiles(tiles.clone()))?;
        map(queue, &self.resource, &plan);
        self.tiles = tiles;
        self.generation += 1;
        Ok(())
    }
}

fn validate_tiles(device: &ID3D12Device, tiles: &[Arc<Tile>]) -> Result<(), Error> {
    if tiles.is_empty() || tiles.len() > MAX_VIEW_TILES {
        return Err(Error::Unsupported(Unsupported::View));
    }
    if tiles.iter().any(|tile| tile.slab.device != *device) {
        return Err(Error::Unsupported(Unsupported::Device));
    }
    Ok(())
}

fn validate_queue(device: &ID3D12Device, queue: &ID3D12CommandQueue) -> Result<(), Error> {
    let mut owner: Option<ID3D12Device> = None;
    // SAFETY: query an owned interface into our correctly typed output.
    unsafe { queue.GetDevice(&mut owner)?; }
    if owner.as_ref() != Some(device) {
        return Err(Error::Unsupported(Unsupported::Device));
    }
    Ok(())
}

struct Mapping {
    first: u32,
    heap: ID3D12Heap,
    flags: Vec<D3D12_TILE_RANGE_FLAGS>,
    starts: Vec<u32>,
    counts: Vec<u32>,
}

fn mapping_plan(tiles: &[Arc<Tile>]) -> Vec<Mapping> {
    // Consecutive virtual tiles in one heap are batched even when their
    // physical slots are not consecutive. Each array is bounded by 4096.
    let mut first = 0;
    let mut plan = Vec::new();
    while first < tiles.len() {
        let end = (first + 1..tiles.len()).find(|&i| !Arc::ptr_eq(&tiles[first].slab, &tiles[i].slab))
            .unwrap_or(tiles.len());
        plan.push(Mapping {
            first: first as u32,
            heap: tiles[first].slab.heap.clone(),
            flags: vec![D3D12_TILE_RANGE_FLAG_NONE; end - first],
            starts: tiles[first..end].iter().map(|tile| tile.index).collect(),
            counts: vec![1; end - first],
        });
        first = end;
    }
    plan
}

fn map(queue: &ID3D12CommandQueue, resource: &ID3D12Resource, plan: &[Mapping]) {
    for mapping in plan {
        let at = D3D12_TILED_RESOURCE_COORDINATE { X: mapping.first, ..Default::default() };
        let size = D3D12_TILE_REGION_SIZE { NumTiles: mapping.starts.len() as u32, ..Default::default() };
        // SAFETY: full non-null buffer mappings backed by retained DEFAULT
        // heaps. All arrays have NumRanges entries and live through the call.
        unsafe {
            queue.UpdateTileMappings(resource, 1, Some(&at), Some(&size), &mapping.heap,
                mapping.starts.len() as u32, Some(mapping.flags.as_ptr()), Some(mapping.starts.as_ptr()), Some(mapping.counts.as_ptr()),
                D3D12_TILE_MAPPING_FLAG_NONE);
        }
    }
}

enum Retained { Budget(BudgetLease), Tiles(Vec<Arc<Tile>>) }

#[repr(C)]
struct Notice {
    methods: &'static Methods,
    references: AtomicU32,
    _retained: Retained,
}

#[repr(transparent)]
struct Methods([*const (); 3]);
// SAFETY: immutable function addresses.
unsafe impl Sync for Methods {}
static METHODS: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);
const NOTICE_KEY: GUID = GUID::from_u128(0x3e7b2e8a_6c45_4de4_a1ca_824a301b26d1);

fn retain(object: &ID3D12Object, retained: Retained) -> Result<(), Error> {
    let notice = notice(retained);
    // SAFETY: the D3D12 object retains its own reference on success.
    unsafe { object.SetPrivateDataInterface(&NOTICE_KEY, &notice)?; }
    Ok(())
}

fn notice(retained: Retained) -> IUnknown {
    let raw = Box::into_raw(Box::new(Notice { methods: &METHODS, references: AtomicU32::new(1), _retained: retained }));
    // SAFETY: a private IUnknown with an initial owned reference.
    unsafe { IUnknown::from_raw(raw.cast()) }
}

unsafe extern "system" fn query(this: *mut std::ffi::c_void, iid: *const GUID,
    out: *mut *mut std::ffi::c_void,
) -> HRESULT {
    if out.is_null() { return HRESULT(0x8000_4003u32 as i32); }
    // SAFETY: COM output and IID parameters; only IUnknown is implemented.
    unsafe {
        *out = std::ptr::null_mut();
        if iid.as_ref().is_some_and(|id| *id == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
    }
    HRESULT(0x8000_4002u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: an owned COM reference keeps this allocation alive.
    unsafe { (*this.cast::<Notice>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut std::ffi::c_void) -> u32 {
    // SAFETY: the final COM reference owns the original allocation.
    unsafe {
        let left = (*this.cast::<Notice>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 { drop(Box::from_raw(this.cast::<Notice>())); }
        left
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::ManuallyDrop;
    use std::sync::atomic::AtomicU64;

    struct Charge(Arc<AtomicU64>);
    impl Drop for Charge {
        fn drop(&mut self) { self.0.fetch_sub(SLAB_BYTES, Ordering::AcqRel); }
    }

    fn charge(used: &Arc<AtomicU64>, bytes: u64) -> Option<BudgetLease> {
        assert_eq!(bytes, SLAB_BYTES);
        used.fetch_add(bytes, Ordering::AcqRel);
        Some(Box::new(Charge(used.clone())))
    }

    #[test]
    fn physical_keys_require_live_section_aligned_nonoverflowing_tile() {
        assert!(Key { section: 1, offset: 0 }.valid());
        assert!(Key { section: u64::MAX, offset: TILE_BYTES }.valid());
        assert!(!Key { section: 0, offset: 0 }.valid());
        assert!(!Key { section: 1, offset: 1 }.valid());
        assert!(!Key { section: 1, offset: u64::MAX - TILE_BYTES + 1 }.valid());
    }

    #[test]
    fn private_iunknown_retains_budget_until_last_native_reference() {
        let used = Arc::new(AtomicU64::new(0));
        let first = notice(Retained::Budget(charge(&used, SLAB_BYTES).unwrap()));
        let second = first.clone();
        let queried = first.cast::<IUnknown>().unwrap();
        drop(first);
        drop(second);
        assert_eq!(used.load(Ordering::Acquire), SLAB_BYTES);
        drop(queried);
        assert_eq!(used.load(Ordering::Acquire), 0);
    }

    fn buffer(device: &ID3D12Device, heap: D3D12_HEAP_TYPE, len: u64,
        state: D3D12_RESOURCE_STATES,
    ) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: len, Height: 1,
            DepthOrArraySize: 1, MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default()
        };
        let properties = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: test-owned buffer; initialized before GPU consumption.
        unsafe { device.CreateCommittedResource(&properties, D3D12_HEAP_FLAG_NONE,
            &desc, state, None, &mut out).unwrap(); }
        out.unwrap()
    }

    fn transition(list: &ID3D12GraphicsCommandList, resource: &ID3D12Resource,
        before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES,
    ) {
        let mut barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before, StateAfter: after,
            }) }, ..Default::default()
        };
        // SAFETY: test-owned list and matching tracked state; union's COM
        // reference is released explicitly because the generated type is POD.
        unsafe {
            list.ResourceBarrier(std::slice::from_ref(&barrier));
            ManuallyDrop::drop(&mut (*barrier.Anonymous.Transition).pResource);
        }
    }

    fn alias(list: &ID3D12GraphicsCommandList, before: Option<&ID3D12Resource>, after: &ID3D12Resource) {
        let mut barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Anonymous: D3D12_RESOURCE_BARRIER_0 { Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                pResourceBefore: ManuallyDrop::new(before.cloned()),
                pResourceAfter: ManuallyDrop::new(Some(after.clone())),
            }) }, ..Default::default()
        };
        // SAFETY: the active alias switches only between these retained views.
        unsafe {
            list.ResourceBarrier(std::slice::from_ref(&barrier));
            let aliasing = &mut *barrier.Anonymous.Aliasing;
            ManuallyDrop::drop(&mut aliasing.pResourceBefore);
            ManuallyDrop::drop(&mut aliasing.pResourceAfter);
        }
    }

    /// Must be run, not merely compiled, in the parent's serialized owned GPU
    /// window. No software-only/mock success is accepted as this test's proof.
    #[test]
    #[ignore = "requires an actual D3D12 device and an owned GPU test window"]
    fn gpu_alias_partial_write_remap_and_native_lifetime() {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        let host = crate::host::host().expect("actual D3D12 device required");
        let device = &host.device;
        // SAFETY: isolated queue/list/fence; no global runtime submission.
        let (queue, allocator, list, fence, event): (ID3D12CommandQueue, ID3D12CommandAllocator,
            ID3D12GraphicsCommandList, ID3D12Fence, _) = unsafe {
            let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default()
            }).unwrap();
            let allocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            (queue, allocator, list, fence, CreateEventW(None, false, false, None).unwrap())
        };
        let finish = |value| {
            // SAFETY: bounded event wait, followed by actual completed-value
            // validation. UINT64_MAX is device removal, never completion.
            unsafe {
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
                queue.Signal(&fence, value).unwrap();
                fence.SetEventOnCompletion(value, event).unwrap();
                assert_eq!(WaitForSingleObject(event, 5000), WAIT_OBJECT_0);
                let actual = fence.GetCompletedValue();
                assert_ne!(actual, u64::MAX, "device removed");
                assert!(actual >= value, "submission remains pending");
                device.GetDeviceRemovedReason().unwrap();
            }
        };
        let used = Arc::new(AtomicU64::new(0));
        let pool = Pool::new(device, 2).expect("tiled buffers required");
        let key = Key { section: 1, offset: 0 };
        assert!(matches!(pool.tile(Key { section: 0, offset: 0 }, |_| None), Err(Error::Unsupported(Unsupported::Identity))));
        assert!(matches!(pool.tile(key, |_| None), Err(Error::Budget)));
        assert_eq!(used.load(Ordering::Acquire), 0);
        let tile = pool.tile(key, |n| charge(&used, n)).unwrap();
        let same = pool.tile(key, |_| panic!("canonical hit must not acquire budget")).unwrap();
        assert!(Arc::ptr_eq(&tile, &same));
        drop(same);
        assert_eq!(tile.key(), key);
        let old_slot = tile.index;
        let old_slab = Arc::downgrade(&tile.slab);
        let old_tile = Arc::downgrade(&tile);
        let a = View::new(device, &queue, vec![tile.clone()], D3D12_RESOURCE_FLAG_NONE).unwrap();
        let mut b = View::new(device, &queue, vec![tile.clone()], D3D12_RESOURCE_FLAG_NONE).unwrap();
        let native_a = a.resource().clone();
        let va = unsafe { b.resource().GetGPUVirtualAddress() };
        let upload = buffer(device, D3D12_HEAP_TYPE_UPLOAD, TILE_BYTES + 17, D3D12_RESOURCE_STATE_GENERIC_READ);
        let readback = buffer(device, D3D12_HEAP_TYPE_READBACK, TILE_BYTES, D3D12_RESOURCE_STATE_COPY_DEST);
        let mut expected: Vec<u8> = (0..TILE_BYTES as usize).map(|i| (i.wrapping_mul(37) ^ (i >> 8)) as u8).collect();
        let patch = [0xe7u8; 17];
        let mut pointer: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: test owns upload bytes; GPU starts only after unmap.
        unsafe {
            upload.Map(0, None, Some(&mut pointer)).unwrap();
            std::ptr::copy_nonoverlapping(expected.as_ptr(), pointer.cast::<u8>(), expected.len());
            std::ptr::copy_nonoverlapping(patch.as_ptr(), pointer.cast::<u8>().add(TILE_BYTES as usize), patch.len());
            upload.Unmap(0, None);
        }
        expected[113..130].copy_from_slice(&patch);
        alias(&list, None, a.resource());
        transition(&list, a.resource(), D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST);
        // SAFETY: exact in-bounds copies; second write deliberately unaligned.
        unsafe {
            list.CopyBufferRegion(a.resource(), 0, &upload, 0, TILE_BYTES);
            list.CopyBufferRegion(a.resource(), 113, &upload, TILE_BYTES, 17);
        }
        alias(&list, Some(a.resource()), b.resource());
        transition(&list, b.resource(), D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE);
        unsafe { list.CopyBufferRegion(&readback, 0, b.resource(), 0, TILE_BYTES); }
        finish(1);
        let verify = |expected: &[u8]| {
            let mut pointer: *mut std::ffi::c_void = std::ptr::null_mut();
            // SAFETY: actual GPU completion was checked before CPU readback.
            unsafe {
                readback.Map(0, None, Some(&mut pointer)).unwrap();
                assert_eq!(std::slice::from_raw_parts(pointer.cast::<u8>(), expected.len()), expected);
                readback.Unmap(0, None);
            }
        };
        verify(&expected);
        let next = pool.tile(Key { section: 2, offset: 0 }, |n| charge(&used, n)).unwrap();
        assert_eq!(used.load(Ordering::Acquire), SLAB_BYTES, "second tile uses same slab");
        assert!(matches!(pool.tile(Key { section: 3, offset: 0 }, |_| panic!("capacity rejection must not charge")),
            Err(Error::Unsupported(Unsupported::Capacity))));
        // SAFETY: the only queue's previous submission actually completed;
        // the next list has not been recorded or submitted yet.
        unsafe { b.remap_after_completion(&queue, vec![next.clone()]).unwrap(); }
        assert_eq!(b.generation(), 2);
        assert_eq!(unsafe { b.resource().GetGPUVirtualAddress() }, va);
        drop(tile);
        drop(a);
        assert!(old_tile.upgrade().is_some(), "native A clone retains old physical generation");
        unsafe {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            upload.Map(0, None, Some(&mut pointer)).unwrap();
            std::ptr::write_bytes(pointer.cast::<u8>(), 0x3c, TILE_BYTES as usize);
            upload.Unmap(0, None);
        }
        alias(&list, None, b.resource());
        transition(&list, b.resource(), D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
        unsafe { list.CopyBufferRegion(b.resource(), 0, &upload, 0, TILE_BYTES); }
        transition(&list, b.resource(), D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
        unsafe { list.CopyBufferRegion(&readback, 0, b.resource(), 0, TILE_BYTES); }
        finish(2);
        verify(&vec![0x3c; TILE_BYTES as usize]);
        drop(native_a);
        assert!(old_tile.upgrade().is_none(), "last native A release returns its slot");
        let reused = pool.tile(Key { section: 3, offset: 0 }, |_| panic!("free slot must be reused")).unwrap();
        assert!(Arc::ptr_eq(&reused.slab, &old_slab.upgrade().unwrap()));
        assert_eq!(reused.index, old_slot);
        let heap_clone = reused.slab.heap.clone();
        drop(reused);
        drop(next);
        drop(b);
        assert_eq!(used.load(Ordering::Acquire), SLAB_BYTES, "native heap clone retains charge");
        drop(heap_clone);
        assert_eq!(used.load(Ordering::Acquire), 0);
        unsafe { CloseHandle(event).unwrap(); }
        eprintln!("physical GPU tiles: full initialization, unaligned 17-byte alias transfer, stable-VA remap, generation retention, slot reuse and native heap budget lifetime passed");
    }
}
