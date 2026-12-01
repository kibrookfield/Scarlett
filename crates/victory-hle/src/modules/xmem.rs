#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc, dealloc};
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_COMMITMENT_LIMIT, ERROR_INVALID_PARAMETER, HANDLE, INVALID_HANDLE_VALUE, SetLastError,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER,
    MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE,
    MEM_RESERVE_PLACEHOLDER, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3,
    MemExtendedParameterAddressRequirements, PAGE_NOACCESS, PAGE_READWRITE, SEC_COMMIT,
    SEC_RESERVE, UnmapViewOfFile2, VirtualAlloc, VirtualAlloc2, VirtualFree, VirtualQueryEx,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::core::BOOL;

use crate::{HleModule, hle_export};

const MIB: usize = 1 << 20;

pub(crate) fn on_wine() -> bool {
    static WINE: LazyLock<bool> = LazyLock::new(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    });
    *WINE
}

static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

const PAGES_2M: u32 = 0x2000_0000;
const PAGES_64K_BIT: u32 = 0x40_0000;
const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;
const HOST_PROTECTION: u32 = 0x1ff;
const GRAPHICS: u64 = 3;
const ADDRESS_32BIT: u64 = 4;
const MEM_WRITE_WATCH: u32 = 0x20_0000;

fn address_range(flags: u64) -> (usize, usize) {
    let bits = match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (0, u32::MAX as usize),
    };
    (1 << 32, (1 << bits) - 1)
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    if !base.is_null() {
        materialize_for(base as usize, size, Touch::TitleCall);
    }
    let (lowest, highest) = address_range(flags);
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M {
            2 * MIB
        } else {
            0
        },
    };
    let asked = protect;
    let mut protect = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    if placeholder {
        if kind & MEM_REPLACE_PLACEHOLDER != 0 {
            return base;
        }
        protect = PAGE_NOACCESS;
    }
    let mut kind = kind & !(PAGES_2M | PAGES_64K_BIT);
    if placeholder {
        kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
    }
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    let constrained = base.is_null();
    if constrained {
        kind |= MEM_RESERVE;
        if kind & MEM_RESERVE_PLACEHOLDER == 0 {
            kind |= MEM_WRITE_WATCH;
        }
    }
    let at = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            base,
            size,
            kind,
            protect,
            if constrained {
                &mut parameter
            } else {
                std::ptr::null_mut()
            },
            constrained.into(),
        )
    };
    if at.is_null() {
        let error = std::io::Error::last_os_error();
        if kind & MEM_COMMIT != 0 {
            commit_refused(size, "virtual memory", error);
        } else {
            tracing::warn!(
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                %error,
                "XMemVirtualAlloc refused"
            );
        }
    }
    if base.is_null() {
        tracing::debug!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc"
        );
    }
    if !at.is_null() && !placeholder {
        victory_gpu::title_memory_allocated(at as usize, size);
    }
    if !at.is_null() && asked & 0x400 != 0 {
        victory_gpu::title_memory_write_combined(at as usize, size);
    }
    if !at.is_null() && constrained && kind & MEM_COMMIT == 0 && flags & ADDRESS_32BIT != 0 {
        LOW_RESERVATIONS.lock().unwrap_or_else(|e| e.into_inner()).push((at as usize, size));
    }
    note_protection(asked, kind, flags, at as usize, size);
    at
}

fn note_protection(protect: u32, kind: u32, flags: u64, at: usize, size: usize) {
    type Seen = std::collections::HashMap<(u32, u32, u64), (u64, usize)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let (n, bytes) = {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let e = seen.get_or_insert_with(Default::default).entry((protect, kind, flags)).or_default();
        *e = (e.0 + 1, e.1 + size);
        *e
    };
    if n.is_power_of_two() {
        tracing::info!(
            "title memory asked for as protection {protect:#x}, kind {kind:#x}, flags {flags:#x}: {n} times, {} MB, last {at:#x}+{size:#x}",
            bytes >> 20
        );
    }
}

#[repr(C)]
pub struct BasicInformation {
    host: MEMORY_BASIC_INFORMATION,
    flags: u64,
    tag_code: u32,
    tag: [u8; 4],
}

pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    materialize_for(address as usize, 1, Touch::TitleCall);
    unsafe {
        if VirtualQueryEx(process, address, out.cast(), size) == 0 {
            return 0;
        }
        let info = &mut *out;
        info.flags = if info.host.State == MEM_COMMIT {
            GRAPHICS
        } else {
            0
        };
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

const ALIGNMENT_SHIFT: u64 = 24;
const ALLOC_32BIT: u64 = 1 << 33;
const HEADER: usize = 2 * size_of::<usize>();

fn layout(size: usize, attributes: u64) -> Option<Layout> {
    let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f).max(4);
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
type FreeRoutine = extern "system" fn(*mut c_void, u64);

fn hooks() -> [usize; 2] {
    static AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let at = match AT.get() {
        Some(&at) => at,
        None => match crate::runtime::main_image() {
            Some(base) => *AT.get_or_init(|| {
                use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
                let at = unsafe {
                    GetProcAddress(base as _, c"__XMemAllocationHooks__".as_ptr().cast())
                }
                .map_or(0, |f| f as usize);
                tracing::info!(found = at != 0, "xmem allocation hooks");
                at
            }),
            None => 0,
        },
    };
    if at == 0 {
        return [0; 2];
    }
    unsafe { (at as *const [usize; 2]).read() }
}

pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    match hooks()[0] {
        0 => XMemAllocDefault(size, attributes),
        hook => {
            let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
            alloc(size, attributes)
        }
    }
}

pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    match hooks()[1] {
        0 => XMemFreeDefault(address, attributes),
        hook => {
            let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
            free(address, attributes)
        }
    }
}

pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    if attributes & ALLOC_32BIT != 0 {
        return XMemVirtualAlloc(
            std::ptr::null_mut(),
            size,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | ADDRESS_32BIT,
            PAGE_READWRITE,
        );
    }
    let Some(layout) = layout(size, attributes) else {
        return std::ptr::null_mut();
    };
    let block = unsafe { alloc(layout) };
    if block.is_null() {
        tracing::warn!(size, "XMemAllocDefault: the host heap is out of memory");
        return block.cast();
    }
    unsafe {
        let user = block.add(layout.align());
        user.sub(HEADER)
            .cast::<[usize; 2]>()
            .write([layout.size(), layout.align()]);
        user.cast()
    }
}

pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    if address.is_null() {
        return;
    }
    unsafe {
        if attributes & ALLOC_32BIT != 0 {
            VirtualFree(address, 0, MEM_RELEASE);
            return;
        }
        let user = address.cast::<u8>();
        let [size, align] = user.sub(HEADER).cast::<[usize; 2]>().read();
        dealloc(
            user.sub(align),
            Layout::from_size_align_unchecked(size, align),
        );
    }
}

pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    0
}

const PAGE: usize = 64 << 10;

const OBS_ALLOCATE: u64 = 1;
const OBS_MAP: u64 = 2;
const OBS_SCATTER: u64 = 3;
const OBS_LAZY: u64 = 4;
const OBS_MATERIALIZE: u64 = 5;
const OBS_UNMAP: u64 = 6;
const OBS_COPY: u64 = 7;
const OBS_FILL: u64 = 8;
static NEXT_SECTION_ID: AtomicU64 = AtomicU64::new(1);

struct Section {
    handle: HANDLE,
    identity: u64,
    pages: usize,
    window: std::sync::OnceLock<usize>,
    committed: Box<[std::sync::atomic::AtomicU64]>,
}

impl Section {
    fn observe(&self, kind: u32, address: usize, offset: usize, len: usize,
        context: u64, status: i32, flags: u32) {
        victory_gpu::intercept::report(victory_gpu::intercept::Event {
            kind,
            object: self.identity,
            address: address as u64,
            length: len as u64,
            arg0: offset as u64,
            arg1: self.handle as u64,
            context,
            status,
            flags,
            ..Default::default()
        });
    }

    fn window(&self, index: usize, n: usize) -> Option<usize> {
        use std::sync::atomic::Ordering;
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        static ON: LazyLock<bool> =
            LazyLock::new(|| std::env::var_os("VICTORY_SECTION_WINDOW").is_none_or(|v| v != "0"));
        if !*ON || index + n > self.pages {
            return None;
        }
        let base = *self.window.get_or_init(|| {
            unsafe { MapViewOfFile(self.handle, FILE_MAP_WRITE, 0, 0, self.pages * PAGE) }.Value as usize
        });
        if base == 0 {
            return None;
        }
        let missing = |page: usize| self.committed[page / 64].load(Ordering::Acquire) >> (page % 64) & 1 == 0;
        let mut page = index;
        while page < index + n {
            if !missing(page) {
                page += 1;
                continue;
            }
            let run = (page..index + n).take_while(|&p| missing(p)).count();
            if run == 0 {
                continue;
            }
            if !commit(base + page * PAGE, run * PAGE) {
                return None;
            }
            for p in page..page + run {
                self.committed[p / 64].fetch_or(1 << (p % 64), Ordering::AcqRel);
            }
            page += run;
        }
        Some(base + index * PAGE)
    }
}

impl Section {
    fn commit_shown(&self, index: usize, base: usize, len: usize) -> bool {
        use std::sync::atomic::Ordering;
        let pages = index..(index + len / PAGE).min(self.pages);
        let bit = |p: usize| (&self.committed[p / 64], 1 << (p % 64));
        let done = || {
            pages.clone().all(|p| {
                let (word, bit) = bit(p);
                word.load(Ordering::Acquire) & bit != 0
            })
        };
        if lean() && done() {
            return true;
        }
        if !counted(Call::Commit, || commit(base, len)) {
            return false;
        }
        for p in pages {
            let (word, bit) = bit(p);
            word.fetch_or(bit, Ordering::AcqRel);
        }
        true
    }
}

unsafe impl Send for Section {}
unsafe impl Sync for Section {}

impl Drop for Section {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        if let Some(&base) = self.window.get()
            && base != 0
        {
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: base as *mut c_void,
                })
            };
        }
        victory_gpu::title_memory_section_gone(self.handle as usize);
        let closed = unsafe { CloseHandle(self.handle) };
        self.observe(victory_gpu::intercept::BACKING_DESTROY, 0, 0, self.pages * PAGE,
            OBS_ALLOCATE, if closed != 0 { 0 } else { -1 },
            victory_gpu::intercept::END
                | if closed != 0 { 0 } else { victory_gpu::intercept::FAILED });
    }
}

#[derive(Clone)]
struct Slice {
    section: Arc<Section>,
    index: usize,
}

impl Slice {
    fn observe_map(&self, base: usize, len: usize, context: u64, logical: bool, okay: bool) {
        self.section.observe(victory_gpu::intercept::PHYSICAL_MAP, base,
            self.index * PAGE, len, context, if okay { 0 } else { -1 },
            victory_gpu::intercept::END
                | if logical { victory_gpu::intercept::LOGICAL } else { 0 }
                | if okay { 0 } else { victory_gpu::intercept::FAILED });
    }

    fn observe_revoke(&self, base: usize, len: usize, context: u64) {
        if !victory_gpu::intercept::enabled() {
            return;
        }
        let logical = LAZY.read().unwrap_or_else(|e| e.into_inner()).contains_key(&base);
        self.section.observe(victory_gpu::intercept::PHYSICAL_UNMAP, base,
            self.index * PAGE, len, context, 0,
            victory_gpu::intercept::BEGIN | victory_gpu::intercept::REVOKE
                | if logical { victory_gpu::intercept::LOGICAL } else { 0 });
    }

    fn observe_unmapped(&self, base: usize, len: usize, context: u64, okay: bool) {
        self.section.observe(victory_gpu::intercept::PHYSICAL_UNMAP, base,
            self.index * PAGE, len, context, if okay { 0 } else { -1 },
            victory_gpu::intercept::END
                | if okay { 0 } else { victory_gpu::intercept::FAILED });
    }
}

#[derive(Default)]
struct Physical {
    views: BTreeMap<usize, (usize, Slice)>,
    holes: HashMap<usize, usize>,
}

impl Physical {
    fn slice_at(&self, at: usize) -> Option<Slice> {
        self.views
            .range(..=at)
            .next_back()
            .filter(|(base, (size, _))| at < *base + size)
            .map(|(base, (_, s))| Slice {
                index: s.index + (at - base) / PAGE,
                section: s.section.clone(),
            })
    }
}

struct Pages {
    next_page: usize,
    pages: HashMap<usize, Slice>,
}

#[derive(Default)]
struct Shown {
    pages: HashMap<(usize, usize), Vec<usize>>,
    long: Vec<(usize, usize, usize, usize)>,
}

const SHORT: usize = 64;

static SHOWN: LazyLock<RwLock<Shown>> = LazyLock::new(Default::default);

fn shown_mut() -> RwLockWriteGuard<'static, Shown> {
    SHOWN.write().unwrap_or_else(|e| e.into_inner())
}

impl Shown {
    fn note(&mut self, base: usize, len: usize, slice: &Slice) {
        let section = Arc::as_ptr(&slice.section) as usize;
        if len / PAGE > SHORT {
            self.long.push((base, len, section, slice.index));
            return;
        }
        for k in 0..len / PAGE {
            self.pages.entry((section, slice.index + k)).or_default().push(base + k * PAGE);
        }
    }

    fn forget(&mut self, base: usize, len: usize, slice: &Slice) {
        if len / PAGE > SHORT {
            self.long.retain(|view| view.0 != base);
            return;
        }
        let section = Arc::as_ptr(&slice.section) as usize;
        for k in 0..len / PAGE {
            let key = (section, slice.index + k);
            if let Some(at) = self.pages.get_mut(&key) {
                at.retain(|&at| at != base + k * PAGE);
                if at.is_empty() {
                    self.pages.remove(&key);
                }
            }
        }
    }

    fn at(&self, slice: &Slice) -> Vec<(usize, usize)> {
        let section = Arc::as_ptr(&slice.section) as usize;
        let mut out: Vec<(usize, usize)> =
            self.pages.get(&(section, slice.index)).into_iter().flatten().map(|&at| (at, PAGE)).collect();
        for &(base, len, of, index) in &self.long {
            if of == section && (index..index + len / PAGE).contains(&slice.index) {
                out.push((base + (slice.index - index) * PAGE, PAGE));
            }
        }
        out
    }
}

pub(crate) fn stream_notice() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_STREAM_NOTICE").is_none_or(|v| v != "0"));
    *ON
}

static PHYSICAL: LazyLock<Mutex<Physical>> = LazyLock::new(Default::default);

fn physical() -> Held {
    let guard = PHYSICAL.lock().unwrap_or_else(|e| e.into_inner());
    HOLDING.set(true);
    Held(guard)
}

thread_local! {
    static HOLDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct Held(MutexGuard<'static, Physical>);

impl std::ops::Deref for Held {
    type Target = Physical;
    fn deref(&self) -> &Physical {
        &self.0
    }
}

impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Physical {
        &mut self.0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        HOLDING.set(false);
    }
}

static PAGES: LazyLock<RwLock<Pages>> = LazyLock::new(|| {
    RwLock::new(Pages {
        next_page: 0x10_0000,
        pages: HashMap::new(),
    })
});

fn page_table() -> RwLockReadGuard<'static, Pages> {
    PAGES.read().unwrap_or_else(|e| e.into_inner())
}

fn page_table_mut() -> RwLockWriteGuard<'static, Pages> {
    PAGES.write().unwrap_or_else(|e| e.into_inner())
}

pub extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    let n = unsafe { *count };
    let Some(size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE | if on_wine() { SEC_COMMIT } else { SEC_RESERVE },
            (size as u64 >> 32) as u32,
            size as u32,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        tracing::warn!(n, %error, "XMemAllocatePhysicalPages failed");
        unsafe { count.write(0) };
        return 0;
    }
    tracing::debug!(
        n,
        flags = format_args!("{flags:#x}"),
        "XMemAllocatePhysicalPages"
    );
    victory_gpu::title_memory_section(handle as usize, size as u64, on_wine());
    let section = Arc::new(Section {
        handle,
        identity: NEXT_SECTION_ID.fetch_add(1, Ordering::Relaxed),
        pages: n,
        window: std::sync::OnceLock::new(),
        committed: (0..n.div_ceil(64)).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
    });
    section.observe(victory_gpu::intercept::BACKING_CREATE, 0, 0, size,
        OBS_ALLOCATE, 0, victory_gpu::intercept::END);
    let mut table = page_table_mut();
    let first = table.next_page;
    table.next_page += n * FRAMES;
    for index in 0..n {
        let slice = Slice {
            section: section.clone(),
            index,
        };
        table.pages.insert(first + index * FRAMES, slice);
    }
    drop(table);
    for index in 0..n {
        unsafe { pages.add(index).write(first + index * FRAMES) };
    }
    1
}

const FRAMES: usize = PAGE >> 12;

pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    if pages.is_null() {
        return 0;
    }
    let numbers = unsafe { std::slice::from_raw_parts(pages, n) }.to_vec();
    let mut table = page_table_mut();
    if numbers.iter().any(|number| !table.pages.contains_key(number)) {
        drop(table);
        unsafe { SetLastError(ERROR_INVALID_PARAMETER) };
        return 0;
    }
    let gone: Vec<Slice> = numbers.iter().filter_map(|number| table.pages.remove(number)).collect();
    drop(table);
    drop(gone);
    1
}

struct View {
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
}

impl View {
    fn map(slice: &Slice, n: usize) -> Option<View> {
        use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
        let (offset, len) = ((slice.index * PAGE) as u64, n * PAGE);
        let at = unsafe {
            MapViewOfFile(
                slice.section.handle,
                FILE_MAP_WRITE,
                (offset >> 32) as u32,
                offset as u32,
                len,
            )
        };
        if at.Value.is_null() {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not mapped for a write");
            return None;
        }
        let view = View { at, len };
        if !commit(at.Value as usize, len) {
            tracing::warn!(error = %std::io::Error::last_os_error(), n, "physical pages not committed for a write");
            return None;
        }
        Some(view)
    }

    fn bytes(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.at.Value.cast(), self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        unsafe { UnmapViewOfFile(self.at) };
    }
}

fn runs(pages: &[usize], offset: usize, len: usize) -> Option<Vec<(Slice, usize)>> {
    let end = offset.checked_add(len)?;
    let pages = pages.get(offset / PAGE..end.div_ceil(PAGE))?;
    let table = page_table();
    let mut runs: Vec<(Slice, usize)> = Vec::new();
    for page in pages {
        let Some(slice) = table.pages.get(page) else {
            tracing::warn!(page, offset, len, "a physical page the title does not own (any more)");
            return None;
        };
        match runs.last_mut() {
            Some((first, n))
                if Arc::ptr_eq(&first.section, &slice.section)
                    && slice.index == first.index + *n =>
            {
                *n += 1;
            }
            _ => runs.push((slice.clone(), 1)),
        }
    }
    Some(runs)
}

pub(crate) fn pages_known(pages: &[usize], offset: usize, len: usize) -> bool {
    let table = page_table();
    pages
        .get(offset / PAGE..(offset + len).div_ceil(PAGE))
        .is_some_and(|pages| pages.iter().all(|page| table.pages.contains_key(page)))
}

pub(crate) fn pages_shown(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let numbers = pages.get(offset / PAGE..(offset + len).div_ceil(PAGE)).unwrap_or_default();
    let slices: Vec<Slice> = {
        let table = page_table();
        numbers.iter().filter_map(|n| table.pages.get(n)).cloned().collect()
    };
    let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
    let mut at: Vec<(usize, usize)> = slices.iter().flat_map(|slice| shown.at(slice)).collect();
    at.sort_unstable();
    at
}

pub(crate) fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    let Some(runs) = runs(pages, offset, data.len()) else {
        victory_gpu::intercept::report(victory_gpu::intercept::Event {
            kind: victory_gpu::intercept::PHYSICAL_WRITE,
            length: data.len() as u64,
            arg0: offset as u64,
            context: OBS_COPY,
            status: -1,
            flags: victory_gpu::intercept::END | victory_gpu::intercept::WRITE
                | victory_gpu::intercept::FAILED | victory_gpu::intercept::PARTIAL,
            ..Default::default()
        });
        return false;
    };
    write_runs(&runs, offset, data, |slice, n, within, data| {
        if let Some(at) = slice.section.window(slice.index, n) {
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), (at + within) as *mut u8, data.len()) };
            Some(at + within)
        } else {
            let mut view = View::map(slice, n)?;
            view.bytes()[within..within + data.len()].copy_from_slice(data);
            Some(view.at.Value as usize + within)
        }
    })
}

fn write_runs(runs: &[(Slice, usize)], offset: usize, data: &[u8],
    mut copy: impl FnMut(&Slice, usize, usize, &[u8]) -> Option<usize>) -> bool {
    let (mut within, mut done) = (offset % PAGE, 0);
    for (slice, n) in runs {
        let k = (n * PAGE - within).min(data.len() - done);
        match copy(slice, *n, within, &data[done..done + k]) {
            Some(at) => slice.section.observe(victory_gpu::intercept::PHYSICAL_WRITE, at,
                slice.index * PAGE + within, k, OBS_COPY, 0,
                victory_gpu::intercept::END | victory_gpu::intercept::WRITE),
            None => {
                slice.section.observe(victory_gpu::intercept::PHYSICAL_WRITE, 0,
                    slice.index * PAGE + within, k, OBS_COPY, -1,
                    victory_gpu::intercept::END | victory_gpu::intercept::WRITE
                        | victory_gpu::intercept::FAILED | victory_gpu::intercept::PARTIAL);
                return false;
            }
        }
        (within, done) = (0, done + k);
    }
    true
}

pub(crate) struct PageWindow {
    view: Window,
    section: Arc<Section>,
    offset: usize,
    within: usize,
    len: usize,
}

enum Window {
    Kept(usize),
    Own(View),
}

struct GpuPin {
    section: Arc<Section>,
    view: Window,
    offset: usize,
    within: usize,
    len: usize,
}

unsafe impl Send for GpuPin {}
unsafe impl Sync for GpuPin {}

unsafe impl victory_gpu::backing::Lease for GpuPin {
    fn identity(&self) -> victory_gpu::backing::Identity {
        victory_gpu::backing::Identity { section: self.section.identity, offset: self.offset as u64 }
    }

    fn len(&self) -> usize { self.len }

    fn as_ptr(&self) -> *mut u8 {
        let base = match &self.view {
            Window::Kept(at) => *at,
            Window::Own(view) => view.at.Value as usize,
        };
        (base + self.within) as *mut u8
    }

    fn publish(&self, offset: usize, len: usize) {
        let Some(end) = offset.checked_add(len).filter(|end| *end <= self.len) else { return };
        if offset == end { return; }
        let (first, last) = (self.offset + offset, self.offset + end);
        let aliases = {
            let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
            let mut aliases = Vec::new();
            for page in first / PAGE..last.div_ceil(PAGE) {
                let slice = Slice { section: self.section.clone(), index: page };
                let lo = first.saturating_sub(page * PAGE);
                let hi = (last - page * PAGE).min(PAGE);
                aliases.extend(shown.at(&slice).into_iter().map(|(at, _)| (at + lo, hi - lo)));
            }
            aliases
        };
        for (at, bytes) in aliases {
            victory_gpu::kernel_will_write(at, bytes);
        }
    }
}

fn pin_gpu_memory(address: usize, len: usize) -> Option<Vec<victory_gpu::backing::Run>> {
    let end = address.checked_add(len)?;
    if address == 0 || len == 0 { return None; }
    let snapshots = {
        let physical = physical();
        let mut snapshots = Vec::new();
        let mut at = address;
        while at < end {
            if snapshots.len() == victory_gpu::backing::MAX_RUNS { return None; }
            let (&base, (bytes, first)) = physical.views.range(..=at).next_back()?;
            let limit = base.checked_add(*bytes)?;
            if at >= limit { return None; }
            let n = (end - at).min(limit - at).min(16 << 20);
            let within = (at - base) % PAGE;
            let slice = Slice { section: first.section.clone(), index: first.index + (at - base) / PAGE };
            snapshots.push((at - address, slice, within, n));
            at += n;
        }
        snapshots
    };
    snapshots.into_iter().map(|(offset, slice, within, len)| {
        let pages = within.checked_add(len)?.div_ceil(PAGE);
        if slice.index.checked_add(pages)? > slice.section.pages { return None; }
        let view = match slice.section.window(slice.index, pages) {
            Some(at) => Window::Kept(at),
            None => Window::Own(View::map(&slice, pages)?),
        };
        let lease = Arc::new(GpuPin {
            offset: slice.index * PAGE + within,
            section: slice.section,
            view,
            within,
            len,
        });
        Some(victory_gpu::backing::Run { offset, lease: lease as Arc<dyn victory_gpu::backing::Lease> })
    }).collect()
}

impl PageWindow {
    pub(crate) fn observe_fill(&mut self, result: &Result<usize, i32>) {
        if !victory_gpu::intercept::enabled() {
            return;
        }
        let address = self.bytes().as_ptr() as usize;
        let (len, status, extra) = match result {
            Ok(n) if *n <= self.len => (*n, 0, 0),
            Ok(_) => (self.len, -1,
                victory_gpu::intercept::FAILED | victory_gpu::intercept::PARTIAL),
            Err(hr) => (self.len, *hr,
                victory_gpu::intercept::FAILED | victory_gpu::intercept::PARTIAL),
        };
        self.section.observe(victory_gpu::intercept::PHYSICAL_WRITE, address,
            self.offset, len, OBS_FILL, status,
            victory_gpu::intercept::END | victory_gpu::intercept::WRITE | extra);
    }

    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        let (within, len) = (self.within, self.len);
        match &mut self.view {
            Window::Kept(at) => unsafe { std::slice::from_raw_parts_mut((*at + within) as *mut u8, len) },
            Window::Own(view) => &mut view.bytes()[within..within + len],
        }
    }
}

pub(crate) fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    let runs = runs(pages, offset, len)?;
    let [(slice, n)] = runs.as_slice() else {
        return None;
    };
    let view = match slice.section.window(slice.index, *n) {
        Some(at) => Window::Kept(at),
        None => Window::Own(View::map(slice, *n)?),
    };
    Some(PageWindow {
        view,
        section: slice.section.clone(),
        offset: slice.index * PAGE + offset % PAGE,
        within: offset % PAGE,
        len,
    })
}

pub(crate) fn shown_at(pages: &[usize], offset: usize, len: usize) -> Vec<(usize, usize)> {
    let Some(end) = offset.checked_add(len) else {
        return Vec::new();
    };
    let first = offset / PAGE;
    let Some(touched) = pages.get(first..end.div_ceil(PAGE)) else {
        return Vec::new();
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        touched.iter().map(|page| table.pages.get(page).cloned()).collect()
    };
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    {
        let shown = SHOWN.read().unwrap_or_else(|e| e.into_inner());
        for (i, slice) in slices.iter().enumerate() {
            let Some(slice) = slice else { continue };
            let lo = if i == 0 { offset % PAGE } else { 0 };
            let hi = (end - (first + i) * PAGE).min(PAGE);
            pieces.extend(shown.at(slice).into_iter().map(|(at, _)| (at + lo, hi - lo)));
        }
    }
    pieces.sort_unstable();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, bytes) in pieces {
        match runs.last_mut() {
            Some((start, n)) if *start + *n == at => *n += bytes,
            _ => runs.push((at, bytes)),
        }
    }
    runs
}

pub(crate) fn pages_written(pages: &[usize], offset: usize, len: usize) {
    if len == 0 {
        return;
    }
    for (at, bytes) in shown_at(pages, offset, len) {
        if stream_notice() {
            victory_gpu::kernel_will_write(at, bytes);
        } else {
            victory_gpu::title_memory_written(at, bytes, true);
        }
    }
}

static MAPPING: [std::sync::atomic::AtomicU64; 17] = [const { std::sync::atomic::AtomicU64::new(0) }; 17];

pub(crate) fn map_costs() -> Option<String> {
    static BEFORE: Mutex<[u64; SOFT_FIELDS]> = Mutex::new([0; SOFT_FIELDS]);
    let mapping: [u64; 17] = std::array::from_fn(|i| MAPPING[i].swap(0, Ordering::Relaxed));
    let mut soft = soft_since(&mut BEFORE.lock().unwrap_or_else(|e| e.into_inner())).to_vec();
    soft[Soft::ReadBytes as usize] >>= 10;
    soft.push(LAZY_N.load(Ordering::Relaxed) as u64);
    let books = lazy_views() || soft_views() != 0;
    let n: Vec<u64> = mapping.iter().chain(if books { &soft[..] } else { &[] }).copied().collect();
    let time = |i: usize| matches!(i, 2 | 3 | 4 | 6 | 8 | 10 | 12 | 14);
    (n[0] + n[5] > 0).then(|| {
        let all: Vec<String> = n
            .iter()
            .enumerate()
            .map(|(i, &n)| if time(i) { n / 1_000_000 } else { n })
            .map(|n| n.to_string())
            .collect();
        all.join("\t")
    })
}

#[derive(Clone, Copy)]
enum Call {
    Unmap = 7,
    Split = 9,
    Map = 11,
    Commit = 13,
}

fn counted<T>(call: Call, f: impl FnOnce() -> T) -> T {
    if !super::dstorage::stream_log::on() {
        return f();
    }
    let started = std::time::Instant::now();
    let done = f();
    MAPPING[call as usize].fetch_add(1, Ordering::Relaxed);
    MAPPING[call as usize + 1].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    done
}

struct Costed {
    started: std::time::Instant,
    pages: Option<usize>,
    waited: u64,
}

impl Costed {
    fn begin(pages: Option<usize>) -> Option<Costed> {
        super::dstorage::stream_log::on().then(|| Costed { started: std::time::Instant::now(), pages, waited: 0 })
    }
}

impl Drop for Costed {
    fn drop(&mut self) {
        let ns = self.started.elapsed().as_nanos() as u64;
        let Some(pages) = self.pages else {
            MAPPING[5].fetch_add(1, Ordering::Relaxed);
            MAPPING[6].fetch_add(ns, Ordering::Relaxed);
            return;
        };
        for (i, n) in [1, pages as u64, ns].into_iter().enumerate() {
            MAPPING[i].fetch_add(n, Ordering::Relaxed);
        }
        MAPPING[3].fetch_max(ns, Ordering::Relaxed);
        MAPPING[4].fetch_add(self.waited, Ordering::Relaxed);
    }
}

fn lean() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MAP_LEAN").is_none_or(|v| v != "0"));
    *ON
}

pub(crate) fn lift_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_STREAM_PRIORITY").is_none_or(|v| v != "0"));
    if !*ON {
        return;
    }
    unsafe {
        let thread = GetCurrentThread();
        if matches!(GetThreadPriority(thread), -2..0) {
            SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

fn port_on() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var("VICTORY_PORT_CONSTANTS").map_or(true, |v| v.trim() != "0"));
    *ON
}

static LOW_RESERVATIONS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

static ARRANGED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

fn arrange(base: usize, pages: &[usize]) {
    let Some((first, bytes)) = LOW_RESERVATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|&(at, len)| at <= base && base + pages.len() * PAGE <= at + len)
    else {
        return;
    };
    let mut table = page_table_mut();
    let Some(section) = pages.first().and_then(|p| table.pages.get(p)).map(|s| s.section.clone()) else {
        return;
    };
    if section.pages * PAGE < bytes
        || !pages.iter().all(|p| table.pages.get(p).is_some_and(|s| Arc::ptr_eq(&s.section, &section)))
    {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 4 {
            tracing::warn!(
                at = format_args!("{base:#x}"),
                pages = pages.len(),
                section_pages = section.pages,
                reservation = bytes / PAGE,
                "renderer port 1: pages mapped into the 32-bit heap are not of one section as big as it: left where they are"
            );
        }
        return;
    }
    let fresh = |index: usize| section.committed[index / 64].load(Ordering::Acquire) >> (index % 64) & 1 == 0;
    let mut owner: HashMap<usize, usize> = table
        .pages
        .iter()
        .filter(|(_, s)| Arc::ptr_eq(&s.section, &section))
        .map(|(&number, s)| (s.index, number))
        .collect();
    let mut moved = 0u64;
    for (i, number) in pages.iter().enumerate() {
        let want = (base - first) / PAGE + i;
        let Some(have) = table.pages.get(number).map(|s| s.index) else {
            continue;
        };
        if have == want {
            continue;
        }
        if !fresh(have) || !fresh(want) {
            ARRANGED[1].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if let Some(other) = owner.get(&want).copied()
            && let Some(slice) = table.pages.get_mut(&other)
        {
            slice.index = have;
            owner.insert(have, other);
        }
        if let Some(slice) = table.pages.get_mut(number) {
            slice.index = want;
        }
        owner.insert(want, *number);
        moved += 1;
    }
    if moved > 0 {
        let all = ARRANGED[0].fetch_add(moved, Ordering::Relaxed) + moved;
        tracing::info!(
            at = format_args!("{base:#x}"),
            pages = pages.len(),
            moved,
            all,
            not_fresh = ARRANGED[1].load(Ordering::Relaxed),
            "renderer port 1: the title's 32-bit graphics pages given their section's slices in address order"
        );
    }
}

pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    map_pages(address, n, pages, lazy_views() || soft_views() & SOFT_POOL != 0)
}

fn map_pages(address: *mut c_void, n: usize, pages: *const usize, lazy: bool) -> *mut c_void {
    let base = address as usize;
    let pages = (!pages.is_null()).then(|| unsafe { std::slice::from_raw_parts(pages, n) }.to_vec());
    if port_on()
        && let Some(pages) = &pages
    {
        arrange(base, pages);
    }
    let mut costed = Costed::begin(Some(n));
    let _called = victory_gpu::timeline::span("the title's XMemMapPhysicalPages");
    let _busy = Busy::begin();
    let _changing = victory_gpu::title_memory_remapping();
    let mut physical = physical();
    if let Some(costed) = &mut costed {
        costed.waited = costed.started.elapsed().as_nanos() as u64;
    }
    unmap(&mut physical, base, n * PAGE);
    let Some(pages) = pages else {
        return address;
    };
    let slices: Vec<Option<Slice>> = {
        let table = page_table();
        pages.iter().map(|page| table.pages.get(page).cloned()).collect()
    };
    let mut i = 0;
    while i < n {
        let Some(first) = slices[i].clone() else {
            tracing::warn!(page = pages[i], "XMemMapPhysicalPages: unknown page");
            return std::ptr::null_mut();
        };
        let run = 1 + slices[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(slice, k)| {
                slice.as_ref().is_some_and(|s| {
                    Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k
                })
            })
            .count();
        if !place(&mut physical, base + i * PAGE, run * PAGE, first, lazy.then_some(Soft::NotedPool)) {
            return std::ptr::null_mut();
        }
        i += run;
    }
    address
}

pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    if addresses.is_null() {
        return 0;
    }
    lift_thread();
    if side_by_side() > 1 && n > 1 {
        let wanted: Vec<(usize, usize)> = (0..n)
            .map(|i| unsafe { (*addresses.add(i) as usize, if pages.is_null() { 0 } else { *pages.add(i) }) })
            .collect();
        if wanted.iter().all(|w| w.0 % PAGE == 0) {
            return scatter(&wanted).into();
        }
    }
    for i in 0..n {
        let (address, page) = unsafe {
            (
                *addresses.add(i),
                if pages.is_null() || *pages.add(i) == 0 {
                    std::ptr::null()
                } else {
                    pages.add(i)
                },
            )
        };
        if XMemMapPhysicalPages(address, 1, page).is_null() {
            return 0;
        }
    }
    1
}

pub fn map_alias(to: u64, from: u64, len: u64) -> bool {
    let _costed = Costed::begin(None);
    alias(to, from, len)
}

fn alias(to: u64, from: u64, len: u64) -> bool {
    alias_as(to, from, len, alias_runs(), soft_views() & SOFT_COPIES != 0)
}

fn alias_as(to: u64, from: u64, len: u64, runs_in_one: bool, lazy: bool) -> bool {
    let (to, from, len) = (to as usize, from as usize, len as usize);
    let lazy = lazy.then_some(Soft::NotedCopies);
    let _busy = Busy::begin();
    let _changing = victory_gpu::title_memory_remapping();
    let mut physical = physical();
    unmap(&mut physical, to, len);
    if from == 0 {
        return true;
    }
    if to < from + len && from < to + len {
        for k in (0..len).step_by(PAGE) {
            let Some(slice) = physical.slice_at(from + k) else {
                return false;
            };
            if !place(&mut physical, to + k, PAGE, slice, lazy) {
                return false;
            }
        }
        return true;
    }
    let mut slices = Vec::with_capacity(len / PAGE);
    let mut found = true;
    for k in (0..len).step_by(PAGE) {
        match physical.slice_at(from + k) {
            Some(slice) => slices.push(slice),
            None => {
                found = false;
                break;
            }
        }
    }
    let runs = runs_of(&slices);
    if super::dstorage::stream_log::on() {
        MAPPING[15].fetch_add(slices.len() as u64, Ordering::Relaxed);
        MAPPING[16].fetch_add((slices.len() - runs.len()) as u64, Ordering::Relaxed);
    }
    if runs_in_one && lazy.is_none() {
        let mut k = 0;
        for run in runs {
            let base = to + k * PAGE;
            let len = run * PAGE;
            let one = run > 1
                && if one_placeholder(&mut physical, base, len) {
                    if !map(&mut physical, base, len, slices[k].clone()) {
                        return false;
                    }
                    true
                } else {
                    (k..k + run).all(|page| !physical.holes.contains_key(&(to + page * PAGE)))
                        && map_as(&mut physical, base, len, slices[k].clone(), true)
                };
            if !one {
                for page in k..k + run {
                    if !map(&mut physical, to + page * PAGE, PAGE, slices[page].clone()) {
                        return false;
                    }
                }
            }
            k += run;
        }
        return found;
    }
    for (k, slice) in slices.into_iter().enumerate() {
        if !place(&mut physical, to + k * PAGE, PAGE, slice, lazy) {
            return false;
        }
    }
    found
}

fn one_placeholder(physical: &mut Physical, base: usize, len: usize) -> bool {
    const MEM_COALESCE_PLACEHOLDERS: u32 = 0x1;
    if physical.holes.get(&base) == Some(&len) {
        return true;
    }
    let mut parts = Vec::new();
    let mut at = base;
    while at < base + len {
        match physical.holes.get(&at) {
            Some(&part) if part > 0 && at + part <= base + len => {
                parts.push(at);
                at += part;
            }
            _ => return false,
        }
    }
    if parts.len() < 2 {
        return false;
    }
    let joined = counted(Call::Split, || unsafe {
        VirtualFree(base as *mut c_void, len, MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS)
    }) != 0;
    if joined {
        for part in parts {
            physical.holes.remove(&part);
        }
        physical.holes.insert(base, len);
    }
    joined
}

fn runs_of(slices: &[Slice]) -> Vec<usize> {
    let mut runs: Vec<usize> = Vec::new();
    for (k, slice) in slices.iter().enumerate() {
        let continues = k > 0 && {
            let before = &slices[k - 1];
            Arc::ptr_eq(&before.section, &slice.section) && before.index + 1 == slice.index
        };
        match runs.last_mut() {
            Some(run) if continues => *run += 1,
            _ => runs.push(1),
        }
    }
    runs
}

fn alias_runs() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| std::env::var_os("VICTORY_MAP_RUNS").is_some_and(|v| v == "1"));
    *ON
}

pub fn map_aliases(ranges: &[(u64, u64, u64)]) -> bool {
    let _costed = Costed::begin(None);
    lift_thread();
    if side_by_side() <= 1 {
        return ranges.iter().all(|&(to, from, len)| alias(to, from, len));
    }
    let pages: Vec<(usize, Option<usize>)> = ranges
        .iter()
        .flat_map(|&(to, from, len)| {
            (0..len as usize).step_by(PAGE).map(move |k| (to as usize + k, (from != 0).then_some(from as usize + k)))
        })
        .collect();
    if pages.iter().any(|p| p.0 % PAGE != 0 || p.1.is_some_and(|from| from % PAGE != 0)) {
        return ranges.iter().all(|&(to, from, len)| alias(to, from, len));
    }
    let mut ok = true;
    let mut at = 0;
    while at < pages.len() {
        let _busy = Busy::begin();
        let _changing = victory_gpu::title_memory_remapping();
        let mut physical = physical();
        let mut ops: Vec<Op> = Vec::new();
        let mut touched = std::collections::HashSet::new();
        for &(to, from) in &pages[at..] {
            if ops.len() == GROUP || touched.contains(&to) || from.is_some_and(|from| touched.contains(&from)) {
                break;
            }
            let slice = from.map(|from| physical.slice_at(from));
            ok &= !matches!(slice, Some(None));
            touched.insert(to);
            ops.push(Op::new(to, slice.flatten()));
            at += 1;
        }
        ok &= change(&mut physical, ops);
    }
    ok
}

fn scatter(wanted: &[(usize, usize)]) -> bool {
    let mut ok = true;
    let mut at = 0;
    while at < wanted.len() {
        let _busy = Busy::begin();
        let mut costed = Costed::begin(None);
        let mut ops: Vec<Op> = Vec::new();
        let _changing = victory_gpu::title_memory_remapping();
        let mut physical = physical();
        if let Some(costed) = &mut costed {
            costed.waited = costed.started.elapsed().as_nanos() as u64;
        }
        {
            let table = page_table();
            let mut touched = std::collections::HashSet::new();
            for &(to, page) in &wanted[at..] {
                if ops.len() == GROUP || !touched.insert(to) {
                    break;
                }
                let slice = table.pages.get(&page).cloned();
                if page != 0 && slice.is_none() {
                    tracing::warn!(page, "XMemMapPhysicalPagesScatter: unknown page");
                    ok = false;
                }
                ops.push(Op::new(to, slice));
                at += 1;
            }
        }
        if let Some(costed) = &mut costed {
            costed.pages = Some(ops.len());
        }
        ok &= change(&mut physical, ops);
    }
    ok
}

const GROUP: usize = 64;

fn side_by_side() -> usize {
    if soft_views() != 0 {
        return 1;
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(on) = victory_gpu::switched("VICTORY_MAP_THREADS") {
        return if on { 8 } else { 1 };
    }
    match asked_threads() {
        Some(n) => n,
        None if BUSY.2.load(Ordering::Relaxed) => WIDE,
        None => 1,
    }
}

const WIDE: usize = 16;

fn asked_threads() -> Option<usize> {
    static ASKED: LazyLock<Option<usize>> = LazyLock::new(|| {
        match std::env::var("VICTORY_MAP_THREADS") {
            Ok(v) if v.trim() == "auto" => None,
            v => Some(v.ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8).clamp(1, 32)),
        }
    });
    *ASKED
}

static BUSY: (Mutex<Option<std::time::Instant>>, AtomicU64, std::sync::atomic::AtomicBool) =
    (Mutex::new(None), AtomicU64::new(0), std::sync::atomic::AtomicBool::new(false));

struct Busy(std::time::Instant);

impl Busy {
    fn begin() -> Busy {
        Busy(std::time::Instant::now())
    }
}

fn busy_after(was: bool, spent: std::time::Duration, window: std::time::Duration) -> bool {
    spent * if was { 20 } else { 4 } > window
}

impl Drop for Busy {
    fn drop(&mut self) {
        const WINDOW: std::time::Duration = std::time::Duration::from_millis(250);
        let now = std::time::Instant::now();
        let all = BUSY.1.fetch_add((now - self.0).as_nanos() as u64, Ordering::Relaxed) + (now - self.0).as_nanos() as u64;
        let mut began = BUSY.0.lock().unwrap_or_else(|e| e.into_inner());
        let window = now - *began.get_or_insert(self.0);
        if window < WINDOW {
            return;
        }
        *began = Some(now);
        BUSY.1.store(0, Ordering::Relaxed);
        let was = BUSY.2.load(Ordering::Relaxed);
        let is = busy_after(was, std::time::Duration::from_nanos(all), window);
        if was != is {
            BUSY.2.store(is, Ordering::Relaxed);
            static SAID: AtomicU64 = AtomicU64::new(0);
            if asked_threads().is_none() && SAID.fetch_add(1, Ordering::Relaxed) < 200 {
                tracing::info!(
                    "title pages are mapped by {} (VICTORY_MAP_THREADS): {:.0} ms of the last {:.0} ms went into mapping calls",
                    if is { "several threads" } else { "the caller alone" },
                    all as f64 / 1e6,
                    window.as_secs_f64() * 1e3
                );
            }
        }
    }
}

struct Op {
    at: usize,
    slice: Option<Slice>,
    previous: Option<Slice>,
    had: bool,
    own: bool,
}

impl Op {
    fn new(at: usize, slice: Option<Slice>) -> Op {
        Op { at, slice, previous: None, had: false, own: false }
    }

    fn run(&self) -> bool {
        if self.had {
            let gone = counted(Call::Unmap, || unsafe {
                UnmapViewOfFile2(
                    GetCurrentProcess(),
                    MEMORY_MAPPED_VIEW_ADDRESS { Value: self.at as *mut c_void },
                    MEM_PRESERVE_PLACEHOLDER,
                )
            });
            if let Some(previous) = &self.previous {
                previous.observe_unmapped(self.at, PAGE, OBS_SCATTER, gone != 0);
            }
            if gone == 0 {
                return false;
            }
        }
        let Some(slice) = &self.slice else {
            return true;
        };
        show(self.at, PAGE, slice, self.own)
    }
}

fn change(physical: &mut Physical, mut ops: Vec<Op>) -> bool {
    for op in &mut ops {
        let there = physical
            .views
            .range(..=op.at)
            .next_back()
            .filter(|(base, view)| op.at < **base + view.0)
            .map(|(base, view)| (*base, view.0));
        match there {
            Some((base, PAGE)) if base == op.at => {
                if let Some((size, slice)) = physical.views.get(&op.at) {
                    slice.observe_revoke(op.at, *size, OBS_SCATTER);
                }
                if let Some((size, slice)) = physical.views.remove(&op.at) {
                    shown_mut().forget(op.at, size, &slice);
                    if victory_gpu::intercept::enabled() {
                        op.previous = Some(slice);
                    }
                }
                victory_gpu::title_memory_unmapping(op.at, PAGE);
                physical.holes.remove(&op.at);
                if unlazy(op.at) {
                    count(Soft::Gone, 1);
                    if op.slice.is_none() {
                        physical.holes.insert(op.at, PAGE);
                    }
                    op.own = true;
                    continue;
                }
                (op.had, op.own) = (true, lean());
            }
            Some(_) => {
                unmap(physical, op.at, PAGE);
            }
            None => {}
        }
        if op.had {
            continue;
        }
        op.own = physical.holes.remove(&op.at) == Some(PAGE) && lean();
        if op.slice.is_some() && !op.own {
            split(op.at, PAGE);
            op.own = true;
        }
    }
    let done = pool::all(ops);
    let mut ok = true;
    for (op, done) in done {
        match op.slice {
            Some(slice) if done => {
                shown_mut().note(op.at, PAGE, &slice);
                victory_gpu::title_memory_remapped(op.at, PAGE);
                victory_gpu::title_memory_view(op.at, PAGE, slice.section.handle as usize, (slice.index * PAGE) as u64);
                slice.observe_map(op.at, PAGE, OBS_SCATTER, false, true);
                physical.views.insert(op.at, (PAGE, slice));
            }
            Some(slice) => {
                slice.section.observe(victory_gpu::intercept::PHYSICAL_MAP, op.at,
                    slice.index * PAGE, PAGE, OBS_SCATTER, -1,
                    victory_gpu::intercept::END | victory_gpu::intercept::FAILED
                        | victory_gpu::intercept::PARTIAL);
                ok = false;
            }
            None if op.had && done => {
                physical.holes.insert(op.at, PAGE);
            }
            _ => ok &= done,
        }
    }
    ok
}

mod pool {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};

    use super::{Op, side_by_side};

    struct Batch {
        ops: Vec<(Op, AtomicBool)>,
        next: AtomicUsize,
        left: AtomicUsize,
        over: (Mutex<bool>, Condvar),
    }

    impl Batch {
        fn work(&self) {
            loop {
                let i = self.next.fetch_add(1, Ordering::Relaxed);
                let Some((op, done)) = self.ops.get(i) else {
                    return;
                };
                done.store(op.run(), Ordering::Release);
                if self.left.fetch_sub(1, Ordering::AcqRel) == 1 {
                    *self.over.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    self.over.1.notify_all();
                }
            }
        }
    }

    struct Pool {
        batches: Mutex<VecDeque<Arc<Batch>>>,
        more: Condvar,
    }

    fn pool() -> &'static Pool {
        static POOL: OnceLock<Pool> = OnceLock::new();
        static STARTED: std::sync::Once = std::sync::Once::new();
        let pool = POOL.get_or_init(|| Pool { batches: Mutex::default(), more: Condvar::new() });
        STARTED.call_once(|| {
            let started = (1..super::asked_threads().unwrap_or(super::WIDE).max(side_by_side()))
                .filter(|i| std::thread::Builder::new().name(format!("mapping {i}")).spawn(|| serve(pool)).is_ok())
                .count();
            tracing::info!(started, "threads that map pages side by side (VICTORY_MAP_THREADS=1: none)");
        });
        pool
    }

    fn serve(pool: &Pool) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
        let mut batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(batch) = batches.front().cloned() else {
                batches = pool.more.wait(batches).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            if batch.next.load(Ordering::Relaxed) >= batch.ops.len() {
                if batches.front().is_some_and(|b| Arc::ptr_eq(b, &batch)) {
                    batches.pop_front();
                }
                continue;
            }
            drop(batches);
            batch.work();
            batches = pool.batches.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn all(ops: Vec<Op>) -> Vec<(Op, bool)> {
        if ops.len() < 3 {
            return ops
                .into_iter()
                .map(|op| {
                    let done = op.run();
                    (op, done)
                })
                .collect();
        }
        let n = ops.len();
        let batch = Arc::new(Batch {
            ops: ops.into_iter().map(|op| (op, AtomicBool::new(false))).collect(),
            next: AtomicUsize::new(0),
            left: AtomicUsize::new(n),
            over: Default::default(),
        });
        let pool = pool();
        pool.batches.lock().unwrap_or_else(|e| e.into_inner()).push_back(batch.clone());
        if n > side_by_side() {
            pool.more.notify_all();
        } else {
            (1..n).for_each(|_| pool.more.notify_one());
        }
        batch.work();
        let mut over = batch.over.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*over {
            over = batch.over.1.wait(over).unwrap_or_else(|e| e.into_inner());
        }
        drop(over);
        batch
            .ops
            .iter()
            .map(|(op, done)| {
                let op = Op { at: op.at, slice: op.slice.clone(), previous: op.previous.clone(), had: op.had, own: op.own };
                (op, done.load(Ordering::Acquire))
            })
            .collect()
    }
}

fn map(physical: &mut Physical, base: usize, len: usize, slice: Slice) -> bool {
    map_as(physical, base, len, slice, false)
}

fn map_as(physical: &mut Physical, base: usize, len: usize, slice: Slice, quiet: bool) -> bool {
    one_placeholder(physical, base, len);
    let own = physical.holes.remove(&base) == Some(len) && lean();
    if !show_as(base, len, &slice, own, quiet) {
        slice.observe_map(base, len, OBS_MAP, false, false);
        return false;
    }
    shown_mut().note(base, len, &slice);
    victory_gpu::title_memory_remapped(base, len);
    victory_gpu::title_memory_view(base, len, slice.section.handle as usize, (slice.index * PAGE) as u64);
    slice.observe_map(base, len, OBS_MAP, false, true);
    physical.views.insert(base, (len, slice));
    true
}

fn split(base: usize, len: usize) {
    counted(Call::Split, || unsafe {
        VirtualFree(
            base as *mut c_void,
            len,
            MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
        )
    });
}

fn show(base: usize, len: usize, slice: &Slice, own: bool) -> bool {
    show_as(base, len, slice, own, false)
}

fn show_as(base: usize, len: usize, slice: &Slice, own: bool, quiet: bool) -> bool {
    let map_view = || {
        counted(Call::Map, || unsafe {
            MapViewOfFile3(
                slice.section.handle,
                GetCurrentProcess(),
                base as *const c_void,
                (slice.index * PAGE) as u64,
                len,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        })
    };
    let mut view = if own { map_view() } else { MEMORY_MAPPED_VIEW_ADDRESS { Value: std::ptr::null_mut() } };
    if view.Value as usize != base {
        split(base, len);
        view = map_view();
    }
    if view.Value as usize != base {
        if quiet {
            return false;
        }
        tracing::warn!(
            address = format_args!("{base:#x}"),
            len,
            error = %std::io::Error::last_os_error(),
            "mapping physical pages failed (not a placeholder?)"
        );
        return false;
    }
    if !slice.section.commit_shown(slice.index, base, len) {
        unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) };
        return false;
    }
    true
}

fn commit(base: usize, len: usize) -> bool {
    if on_wine() {
        return true;
    }
    if !unsafe { VirtualAlloc(base as *const c_void, len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
        return true;
    }
    commit_refused(len, "physical pages", std::io::Error::last_os_error());
    false
}

fn commit_refused(len: usize, what: &str, error: std::io::Error) {
    if error.raw_os_error() == Some(ERROR_COMMITMENT_LIMIT as i32) {
        let mut info = PERFORMANCE_INFORMATION {
            cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
            ..Default::default()
        };
        let queried = unsafe { K32GetPerformanceInfo(&mut info, info.cb) } != 0;
        victory_loader::log_crash(&commit_limit_message(
            len,
            what,
            &error,
            queried.then_some(&info),
        ));
    } else {
        tracing::warn!(len, %error, "committing {what} failed");
    }
}

fn commit_limit_message(
    len: usize,
    what: &str,
    error: &std::io::Error,
    info: Option<&PERFORMANCE_INFORMATION>,
) -> String {
    let mut message = format!(
        "VIctory: Windows commit limit reached while committing {len} bytes of {what}: {error}.\n"
    );
    if let Some(info) = info {
        use std::fmt::Write;

        let committed = info.CommitTotal * info.PageSize / MIB;
        let limit = info.CommitLimit * info.PageSize / MIB;
        let _ = writeln!(
            message,
            "System commit: {committed} MiB of {limit} MiB in use."
        );
    }
    message.push_str(
        "Close other applications or increase the Windows paging file size, then retry.\n",
    );
    message
}

fn unmap(physical: &mut Physical, base: usize, len: usize) {
    if len == 0 {
        return;
    }
    let end = base + len;
    let first = physical
        .views
        .range(..=base)
        .next_back()
        .filter(|(at, (size, _))| *at + size > base)
        .map(|(at, _)| *at);
    let hit: Vec<usize> = first
        .into_iter()
        .chain(physical.views.range(base + 1..end).map(|(at, _)| *at))
        .collect();
    for at in hit {
        if let Some((size, slice)) = physical.views.get(&at) {
            slice.observe_revoke(at, *size, OBS_UNMAP);
        }
        let Some((size, slice)) = physical.views.remove(&at) else {
            continue;
        };
        shown_mut().forget(at, size, &slice);
        if at < base || at + size > end {
            victory_gpu::title_memory_splitting(at, size);
        }
        victory_gpu::title_memory_unmapping(at, size);
        if unlazy(at) {
            count(Soft::Gone, 1);
            if at >= base && at + size <= end {
                physical.holes.insert(at, size);
            }
            if at < base {
                map_lazy(physical, at, base - at, slice.clone(), None);
            }
            if at + size > end {
                let index = slice.index + (end - at) / PAGE;
                map_lazy(physical, end, at + size - end, Slice { index, ..slice }, None);
            }
            continue;
        }
        let gone = counted(Call::Unmap, || unsafe {
            UnmapViewOfFile2(
                GetCurrentProcess(),
                MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: at as *mut c_void,
                },
                MEM_PRESERVE_PLACEHOLDER,
            )
        });
        slice.observe_unmapped(at, size, OBS_UNMAP, gone != 0);
        if gone != 0 && at >= base && at + size <= end {
            physical.holes.insert(at, size);
        }
        if at < base {
            map(physical, at, base - at, slice.clone());
        }
        if at + size > end {
            let index = slice.index + (end - at) / PAGE;
            map(physical, end, at + size - end, Slice { index, ..slice });
        }
    }
}

fn lazy_views() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        let on = std::env::var_os("VICTORY_LAZY_VIEWS").is_some_and(|v| v == "1");
        if on {
            victory_gpu::use_lazy_views(materialize);
            tracing::info!("title pages are mapped on the host when first touched (VICTORY_LAZY_VIEWS=1)");
        }
        on
    });
    *ON
}

const SOFT_POOL: u8 = 1;
const SOFT_COPIES: u8 = 2;

fn soft_views() -> u8 {
    static ON: LazyLock<u8> = LazyLock::new(|| {
        let which = match std::env::var("VICTORY_SOFT_VIEWS").as_deref().map(str::trim) {
            Ok("1") => SOFT_POOL | SOFT_COPIES,
            Ok("pool") => SOFT_POOL,
            Ok("copies") => SOFT_COPIES,
            _ => 0,
        };
        if which != 0 {
            use_soft_views();
            let said = std::thread::Builder::new().name("victory-soft-views".into()).spawn(|| {
                let mut before = ([0; SOFT_FIELDS], [0; 2]);
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    if let Some(line) = soft_line(&mut before, 10) {
                        tracing::info!("{line}");
                    }
                }
            });
            tracing::info!(
                pool = which & SOFT_POOL != 0,
                copies = which & SOFT_COPIES != 0,
                line = said.is_ok(),
                "title views are kept in the books alone until the title's CPU touches them (VICTORY_SOFT_VIEWS)"
            );
        }
        which
    });
    *ON
}

fn use_soft_views() {
    victory_gpu::use_soft_views(victory_gpu::SoftViews {
        materialize: |at, len| materialize_for(at, len, Touch::Asked),
        fault: |at, code| materialize_for(at, 1, Touch::Fault(code)),
        read: soft_read,
        runs: soft_runs,
    });
}

static LAZY: LazyLock<RwLock<BTreeMap<usize, (usize, Slice)>>> = LazyLock::new(Default::default);

static LAZY_N: AtomicUsize = AtomicUsize::new(0);

static LAZY_AT: [std::sync::atomic::AtomicU32; 1 << 12] = [const { std::sync::atomic::AtomicU32::new(0) }; 1 << 12];

const LAZY_PIECE: u32 = 28;

fn lazy_at(base: usize, len: usize, there: bool) {
    for piece in base >> LAZY_PIECE..=(base + len.max(1) - 1) >> LAZY_PIECE {
        match LAZY_AT.get(piece) {
            Some(n) if there => n.fetch_add(1, Ordering::AcqRel),
            Some(n) => n.fetch_sub(1, Ordering::AcqRel),
            None => break,
        };
    }
}

fn maybe_lazy(at: usize, len: usize) -> bool {
    if LAZY_N.load(Ordering::Acquire) == 0 {
        return false;
    }
    let (first, last) = (at >> LAZY_PIECE, at.saturating_add(len.max(1) - 1) >> LAZY_PIECE);
    last - first >= 16 || last >= LAZY_AT.len() || LAZY_AT[first..=last].iter().any(|n| n.load(Ordering::Acquire) != 0)
}

#[derive(Clone, Copy)]
enum Soft {
    Noted = 0,
    Gone = 1,
    Real = 2,
    NotedPool = 3,
    NotedCopies = 4,
    FaultTitle = 5,
    FaultOther = 6,
    Asked = 7,
    TitleCall = 8,
    Reads = 9,
    ReadBytes = 10,
}

const SOFT_FIELDS: usize = 11;

static SOFT_N: [AtomicU64; SOFT_FIELDS] = [const { AtomicU64::new(0) }; SOFT_FIELDS];

fn count(what: Soft, n: u64) {
    SOFT_N[what as usize].fetch_add(n, Ordering::Relaxed);
}

fn soft_since(before: &mut [u64; SOFT_FIELDS]) -> [u64; SOFT_FIELDS] {
    let now: [u64; SOFT_FIELDS] = std::array::from_fn(|i| SOFT_N[i].load(Ordering::Relaxed));
    let since = std::array::from_fn(|i| now[i].wrapping_sub(before[i]));
    *before = now;
    since
}

static LAST_FAULT: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

fn soft_line(before: &mut ([u64; SOFT_FIELDS], [u64; 2]), seconds: u64) -> Option<String> {
    let n = soft_since(&mut before.0);
    let guards = victory_gpu::soft_view_guards();
    let guarded = [guards[0].wrapping_sub(before.1[0]), guards[1].wrapping_sub(before.1[1])];
    before.1 = guards;
    let now = LAZY_N.load(Ordering::Relaxed);
    if n.iter().all(|&n| n == 0) && now == 0 {
        return None;
    }
    let of = |what: Soft| n[what as usize];
    let image = crate::runtime::main_image().unwrap_or(0);
    let last = |i: usize| {
        let (at, code) = (LAST_FAULT[i].load(Ordering::Relaxed), LAST_FAULT[i + 1].load(Ordering::Relaxed));
        match (at, i) {
            (0, _) => String::new(),
            (_, 0) => format!(" (the last at {at:#x}, code title+{:#x})", code.wrapping_sub(image)),
            _ => format!(" (the last at {at:#x}, code {code:#x})"),
        }
    };
    Some(format!(
        "title views kept in the books alone (VICTORY_SOFT_VIEWS), last {seconds} s: {} noted with no view of the host's ({} by the title's mapping calls, {} by page-mapping copies), \
         {} let go untouched (no map, no unmap); {} made views of the host's: {} by a fault of the title's code{}, {} by a fault of other code{}, \
         {} asked for by the GPU side, {} by a call of the title's; {} reads of the GPU side served from the pages ({} MB); \
         guarded in the books: {} blocks, {} more as other views of guarded pages; {now} such views now",
        of(Soft::Noted),
        of(Soft::NotedPool),
        of(Soft::NotedCopies),
        of(Soft::Gone),
        of(Soft::Real),
        of(Soft::FaultTitle),
        last(0),
        of(Soft::FaultOther),
        last(2),
        of(Soft::Asked),
        of(Soft::TitleCall),
        of(Soft::Reads),
        of(Soft::ReadBytes) >> 20,
        guarded[0],
        guarded[1],
    ))
}

fn unlazy(at: usize) -> bool {
    if LAZY_N.load(Ordering::Acquire) == 0 {
        return false;
    }
    let gone = LAZY.write().unwrap_or_else(|e| e.into_inner()).remove(&at);
    if let Some((size, _)) = &gone {
        lazy_at(at, *size, false);
        LAZY_N.fetch_sub(1, Ordering::AcqRel);
    }
    gone.is_some()
}

fn map_lazy(physical: &mut Physical, base: usize, len: usize, slice: Slice, who: Option<Soft>) -> bool {
    if slice.section.window(slice.index, len / PAGE).is_none() {
        return map(physical, base, len, slice);
    }
    let own = physical.holes.remove(&base) == Some(len);
    if !own {
        split(base, len);
        if !one_placeholder_there(base, len) {
            return map(physical, base, len, slice);
        }
    }
    lazy_at(base, len, true);
    match LAZY.write().unwrap_or_else(|e| e.into_inner()).insert(base, (len, slice.clone())) {
        Some((before, _)) => lazy_at(base, before, false),
        None => {
            LAZY_N.fetch_add(1, Ordering::AcqRel);
        }
    }
    shown_mut().note(base, len, &slice);
    victory_gpu::title_memory_remapped(base, len);
    victory_gpu::title_memory_view(base, len, slice.section.handle as usize, (slice.index * PAGE) as u64);
    slice.observe_map(base, len, OBS_LAZY, true, true);
    physical.views.insert(base, (len, slice));
    if let Some(who) = who {
        count(Soft::Noted, 1);
        count(who, 1);
    }
    true
}

fn place(physical: &mut Physical, base: usize, len: usize, slice: Slice, lazy: Option<Soft>) -> bool {
    match lazy {
        Some(who) => map_lazy(physical, base, len, slice, Some(who)),
        None => map(physical, base, len, slice),
    }
}

fn soft_read(at: usize, to: *mut u8, len: usize) -> (bool, usize) {
    if len == 0 || !maybe_lazy(at, len) {
        return (false, len);
    }
    let found = {
        let lazy = LAZY.read().unwrap_or_else(|e| e.into_inner());
        match lazy.range(..=at).next_back().filter(|(base, view)| at < **base + view.0) {
            Some((&base, (size, slice))) => Ok((base, *size, slice.clone())),
            None => Err(lazy.range(at..).next().map_or(len, |(&next, _)| (next - at).min(len))),
        }
    };
    let (base, size, slice) = match found {
        Ok(view) => view,
        Err(n) => return (false, n),
    };
    let n = (base + size - at).min(len);
    let (first, within) = ((at - base) / PAGE, (at - base) % PAGE);
    let Some(window) = slice.section.window(slice.index + first, (within + n).div_ceil(PAGE)) else {
        materialize_for(at, n, Touch::Asked);
        return (false, n);
    };
    unsafe { std::ptr::copy_nonoverlapping((window + within) as *const u8, to, n) };
    count(Soft::Reads, 1);
    count(Soft::ReadBytes, n as u64);
    (true, n)
}

fn soft_runs(at: usize, len: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    if len == 0 || !maybe_lazy(at, len) {
        return runs;
    }
    let end = at.saturating_add(len);
    let lazy = LAZY.read().unwrap_or_else(|e| e.into_inner());
    let first = lazy.range(..=at).next_back().filter(|(base, view)| **base + view.0 > at).map(|(&base, view)| (base, view.0));
    let rest = lazy.range(at.saturating_add(1)..end.max(at.saturating_add(1))).map(|(&base, view)| (base, view.0));
    for (base, size) in first.into_iter().chain(rest) {
        let (from, to) = (base.max(at), (base + size).min(end));
        match runs.last_mut() {
            Some((start, bytes)) if *start + *bytes == from => *bytes += to - from,
            _ => runs.push((from, to - from)),
        }
    }
    runs
}

#[derive(Clone, Copy)]
enum Touch {
    Fault(usize),
    Asked,
    TitleCall,
}

fn title_code(code: usize) -> bool {
    static SIZE: AtomicUsize = AtomicUsize::new(0);
    let Some(base) = crate::runtime::main_image() else {
        return false;
    };
    let mut size = SIZE.load(Ordering::Relaxed);
    if size == 0 {
        size = unsafe {
            let pe = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
            ((pe + 0x50) as *const u32).read_unaligned() as usize
        };
        SIZE.store(size, Ordering::Relaxed);
    }
    (base..base + size).contains(&code)
}

fn one_placeholder_there(base: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::VirtualQuery;
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let n = unsafe { VirtualQuery(base as *const c_void, &mut info, size_of_val(&info)) };
    n != 0
        && info.State == MEM_RESERVE
        && info.AllocationBase as usize == base
        && info.BaseAddress as usize == base
        && info.RegionSize == len
}

fn materialize(at: usize, len: usize) -> bool {
    materialize_for(at, len, Touch::Asked)
}

fn materialize_for(at: usize, len: usize, touch: Touch) -> bool {
    if !maybe_lazy(at, len.max(1)) {
        return false;
    }
    let end = at.saturating_add(len.max(1));
    let overlapping = |lazy: &BTreeMap<usize, (usize, Slice)>| -> Vec<usize> {
        lazy.range(..end).rev().take_while(|&(&base, view)| base + view.0 > at).map(|(&base, _)| base).collect()
    };
    {
        let lazy = LAZY.read().unwrap_or_else(|e| e.into_inner());
        if lazy.is_empty() || overlapping(&lazy).is_empty() {
            return false;
        }
    }
    if HOLDING.get() {
        return false;
    }
    let physical = physical();
    let bases = overlapping(&LAZY.read().unwrap_or_else(|e| e.into_inner()));
    let mut all = !bases.is_empty();
    for base in bases {
        let Some((size, slice)) = physical.views.get(&base).cloned() else {
            unlazy(base);
            all = false;
            continue;
        };
        let made = show(base, size, &slice, true);
        slice.observe_map(base, size, OBS_MATERIALIZE, false, made);
        unlazy(base);
        victory_gpu::title_memory_made_real(base, size);
        count(Soft::Real, 1);
        match touch {
            Touch::Fault(code) => {
                let title = title_code(code);
                count(if title { Soft::FaultTitle } else { Soft::FaultOther }, 1);
                let last = if title { 0 } else { 2 };
                LAST_FAULT[last].store(at, Ordering::Relaxed);
                LAST_FAULT[last + 1].store(code, Ordering::Relaxed);
            }
            Touch::Asked => count(Soft::Asked, 1),
            Touch::TitleCall => count(Soft::TitleCall, 1),
        }
        all &= made;
    }
    drop(physical);
    all
}

#[repr(C)]
#[derive(Debug, Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

pub extern "system" fn XMemGetWorkingSetStatistics(_which: u32, out: *mut WorkingSet) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    let (gpu_optimal, standard) = victory_gpu::console::current().title_memory();
    let stats = WorkingSet {
        title_limit: gpu_optimal + standard - TRANSFERRED.load(Ordering::Relaxed),
        title_used: counters.PagefileUsage,
        gpu_optimal_limit: gpu_optimal,
        ..Default::default()
    };
    static ASKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let asked = ASKED.fetch_add(1, Ordering::Relaxed);
    if asked.is_multiple_of(1024) {
        tracing::info!(
            asked = asked + 1,
            which = _which,
            limit_mb = stats.title_limit >> 20,
            used_mb = stats.title_used >> 20,
            "the title asks how much memory it uses"
        );
    }
    unsafe { out.write(stats) };
    1
}

pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    tracing::info!(kind, size, "XMemTransferMemory");
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let standard = victory_gpu::console::current().title_memory().1;
    let moved = kind == TITLE_TO_SYSTEM
        && TRANSFERRED
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                t.checked_add(size).filter(|&t| t <= standard)
            })
            .is_ok();
    moved.into()
}

extern "system" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
    materialize_for(address as usize, size, Touch::TitleCall);
    if kind & (MEM_PRESERVE_PLACEHOLDER | MEM_COALESCE_PLACEHOLDERS) == 0 {
        victory_gpu::title_memory_freed(address as usize, size);
    }
    unsafe { VirtualFree(address, size, kind) }
}

extern "system" fn title_virtual_query(address: *const c_void, out: *mut MEMORY_BASIC_INFORMATION, size: usize) -> usize {
    use windows_sys::Win32::System::Memory::VirtualQuery;
    materialize_for(address as usize, 1, Touch::TitleCall);
    unsafe { VirtualQuery(address, out, size) }
}

extern "system" fn title_virtual_protect(address: *const c_void, size: usize, protect: u32, old: *mut u32) -> BOOL {
    use windows_sys::Win32::System::Memory::VirtualProtect;
    materialize_for(address as usize, size, Touch::TitleCall);
    unsafe { VirtualProtect(address, size, protect, old) }
}

pub(crate) fn module() -> HleModule {
    let _ = victory_gpu::backing::install(pin_gpu_memory);
    let soft = std::env::var_os("VICTORY_SOFT_VIEWS").is_some_and(|v| v != "0");
    let asks = [
        crate::HleExport { name: "VirtualQuery", address: title_virtual_query as *const () as usize, aliases: &[], kind: crate::ExportKind::Function },
        crate::HleExport { name: "VirtualProtect", address: title_virtual_protect as *const () as usize, aliases: &[], kind: crate::ExportKind::Function },
    ];
    HleModule {
        name: "xmem",
        dlls: &["xmem.dll", "kernel32.dll", "kernelbase.dll", "api-ms-win-core-memory-*"],
        exports: soft.then_some(asks).into_iter().flatten().chain([
            crate::HleExport { name: "VirtualFree", address: title_virtual_free as *const () as usize, aliases: &[], kind: crate::ExportKind::Function },
            hle_export!(XMemAlloc),
            hle_export!(XMemFree),
            hle_export!(XMemAllocDefault),
            hle_export!(XMemFreeDefault),
            hle_export!(XMemIsToolsMemAvailable),
            hle_export!(XMemAllocatePhysicalPages),
            hle_export!(XMemFreePhysicalPages),
            hle_export!(XMemMapPhysicalPages),
            hle_export!(XMemMapPhysicalPagesScatter),
            hle_export!(XMemVirtualAlloc),
            hle_export!(XMemVirtualQuery),
            hle_export!(XMemGetWorkingSetStatistics),
            hle_export!(XMemTransferMemory),
        ])
        .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_pin_keeps_original_scattered_backing_after_remap_and_page_free() {
        let first = allocate(1);
        let second = allocate(1);
        let replacement = allocate(2);
        let weak = Arc::downgrade(&page_table().pages[&first[0]].section);
        let base = XMemVirtualAlloc(std::ptr::null_mut(), 2 * PAGE,
            MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        let alias = XMemVirtualAlloc(std::ptr::null_mut(), PAGE,
            MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!base.is_null() && !alias.is_null());
        let scattered = [first[0], second[0]];
        assert_eq!(map_pages(base, 2, scattered.as_ptr(), false), base);
        assert_eq!(map_pages(alias, 1, first.as_ptr(), false), alias);
        assert!(write_physical(&first, 0, &vec![0x31; PAGE]));
        assert!(write_physical(&second, 0, &vec![0x47; PAGE]));
        let address = base as usize + 17;
        let len = PAGE + 31;
        let pin = victory_gpu::backing::Pinned::new(address, len, pin_gpu_memory(address, len).unwrap()).unwrap();
        assert_eq!(pin.runs().len(), 2);
        assert_ne!(pin.runs()[0].lease.identity().section, pin.runs()[1].lease.identity().section);
        assert_eq!(pin.runs()[0].lease.identity().offset, 17);
        assert_eq!(map_pages(base, 2, replacement.as_ptr(), false), base);
        assert!(write_physical(&replacement, 0, &vec![0x99; 2 * PAGE]));
        assert_eq!(XMemFreePhysicalPages(1, first.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, second.as_ptr()), 1);
        for (run, expected) in pin.runs().iter().zip([0x31, 0x47]) {
            let bytes = unsafe { std::slice::from_raw_parts(run.lease.as_ptr(), run.lease.len()) };
            assert!(bytes.iter().all(|b| *b == expected));
        }
        unsafe { pin.runs()[0].lease.as_ptr().write(0x5a) };
        assert!(pin.publish(0, 1));
        unsafe {
            assert_eq!(alias.cast::<u8>().add(17).read(), 0x5a);
            assert_eq!(base.cast::<u8>().add(17).read(), 0x99);
        }
        assert_eq!(map_pages(alias, 1, std::ptr::null(), false), alias);
        assert!(weak.upgrade().is_some(), "pin still owns original Section");
        drop(pin);
        assert!(weak.upgrade().is_none(), "original Section retires after final pin");
        assert_eq!(map_pages(base, 2, std::ptr::null(), false), base);
        assert_eq!(XMemFreePhysicalPages(2, replacement.as_ptr()), 1);
        assert!(pin_gpu_memory(base as usize, PAGE).is_none());
        assert!(pin_gpu_memory(usize::MAX - 7, 16).is_none());
    }

    #[test]
    #[ignore = "requires VIDISCRETE_INTERCEPT_DLL; run alone with --test-threads=1"]
    fn physical_observer_tracks_generations_maps_and_partial_writes() {
        use victory_gpu::intercept as observer;
        assert_eq!(observer::initialize(), Ok(true));
        fn take() -> Vec<observer::Event> {
            let mut all = Vec::new();
            let mut batch = [observer::Event::default(); 64];
            loop {
                let n = observer::drain(&mut batch);
                all.extend_from_slice(&batch[..n]);
                if n == 0 { return all; }
            }
        }
        take();
        let pages = allocate(2);
        let section = page_table().pages[&pages[0]].section.clone();
        let id = section.identity;
        assert_ne!(id, 0);
        let created = take();
        assert!(created.iter().any(|e| e.kind == observer::BACKING_CREATE
            && e.object == id && e.length == (2 * PAGE) as u64));

        let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), PAGE,
            MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        let (real, lazy) = (reserve(), reserve());
        assert!(!real.is_null() && !lazy.is_null());
        assert_eq!(map_pages(real, 1, pages.as_ptr(), false), real);
        assert_eq!(map_pages(lazy, 1, pages.as_ptr(), true), lazy);
        let mapped = take();
        assert!(mapped.iter().any(|e| e.kind == observer::PHYSICAL_MAP
            && e.object == id && e.address == real as u64 && e.flags == observer::END));
        assert!(mapped.iter().any(|e| e.kind == observer::PHYSICAL_MAP
            && e.object == id && e.address == lazy as u64
            && e.flags == (observer::END | observer::LOGICAL)));
        assert!(materialize_for(lazy as usize, 1, Touch::Asked));
        let materialized = take();
        assert!(materialized.iter().any(|e| e.kind == observer::PHYSICAL_MAP
            && e.object == id && e.context == OBS_MATERIALIZE && e.flags == observer::END));
        assert_eq!(map_pages(real, 1, std::ptr::null(), false), real);
        assert_eq!(map_pages(lazy, 1, std::ptr::null(), false), lazy);
        let unmapped = take();
        for at in [real as u64, lazy as u64] {
            assert!(unmapped.iter().any(|e| e.kind == observer::PHYSICAL_UNMAP
                && e.object == id && e.address == at && e.flags & observer::REVOKE != 0));
            assert!(unmapped.iter().any(|e| e.kind == observer::PHYSICAL_UNMAP
                && e.object == id && e.address == at && e.flags == observer::END));
        }
        let selected = page_table().pages[&pages[0]].clone();
        {
            let mut mappings = physical();
            assert!(change(&mut mappings, vec![Op::new(real as usize, Some(selected))]));
            assert!(change(&mut mappings, vec![Op::new(real as usize, None)]));
        }
        let scattered = take();
        assert!(scattered.iter().any(|e| e.kind == observer::PHYSICAL_MAP
            && e.object == id && e.context == OBS_SCATTER && e.flags == observer::END));
        assert!(scattered.iter().any(|e| e.kind == observer::PHYSICAL_UNMAP
            && e.object == id && e.context == OBS_SCATTER && e.flags == observer::END));

        let runs = runs(&[pages[1], pages[0]], PAGE - 2, 6).unwrap();
        let mut attempts = 0;
        assert!(!write_runs(&runs, PAGE - 2, &[1, 2, 3, 4, 5, 6],
            |slice, n, within, data| {
                attempts += 1;
                if attempts == 2 { return None; }
                let at = slice.section.window(slice.index, n).unwrap() + within;
                unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), at as *mut u8, data.len()) };
                Some(at)
            }));
        assert_eq!(attempts, 2);
        let copied = take();
        let writes: Vec<_> = copied.iter().filter(|e| e.kind == observer::PHYSICAL_WRITE).collect();
        assert_eq!(writes.len(), 2);
        assert_eq!((writes[0].object, writes[0].arg0, writes[0].length, writes[0].status),
            (id, (2 * PAGE - 2) as u64, 2, 0));
        assert_eq!((writes[1].object, writes[1].arg0, writes[1].length, writes[1].status),
            (id, 0, 4, -1));
        assert_eq!(writes[1].flags & (observer::FAILED | observer::PARTIAL), observer::FAILED | observer::PARTIAL);
        drop(runs);
        let mut held = page_window(&pages[..1], 0, 4).unwrap();
        assert!(take().iter().all(|e| e.kind != observer::PHYSICAL_WRITE));
        assert_eq!(XMemFreePhysicalPages(pages.len(), pages.as_ptr()), 1);
        assert!(take().iter().all(|e| e.kind != observer::BACKING_DESTROY));
        held.bytes()[0] = 9;
        held.observe_fill(&Ok(1));
        let held_events = take();
        assert!(held_events.iter().any(|e| e.kind == observer::PHYSICAL_WRITE
            && e.object == id && e.length == 1 && e.context == OBS_FILL));
        drop(held);
        drop(section);
        assert!(take().iter().any(|e| e.kind == observer::BACKING_DESTROY && e.object == id));
        let next = allocate(1);
        assert_ne!(page_table().pages[&next[0]].section.identity, id);
        assert_eq!(XMemFreePhysicalPages(next.len(), next.as_ptr()), 1);
        println!("physical observer: generations, host/logical maps, materialization, revoke/results, partial-copy extents and retained-window lifetime passed");
    }

    fn query(address: *const c_void) -> BasicInformation {
        let mut info: BasicInformation = unsafe { std::mem::zeroed() };
        let process = unsafe { GetCurrentProcess() };
        assert_eq!(XMemVirtualQuery(process, address, &mut info), 1);
        info
    }

    #[test]
    fn physical_free_refuses_unknown_pages_without_partial_release() {
        use windows_sys::Win32::Foundation::GetLastError;

        let mut n = 2;
        let mut pages = [0; 2];
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        assert_eq!(n, pages.len());

        let mixed = [pages[0], 0, pages[1]];
        assert_eq!(XMemFreePhysicalPages(mixed.len(), mixed.as_ptr()), 0);
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        assert!(pages.iter().all(|page| page_table().pages.contains_key(page)));

        let repeated = [pages[0], pages[0], pages[1]];
        assert_eq!(XMemFreePhysicalPages(repeated.len(), repeated.as_ptr()), 1);
        assert!(pages.iter().all(|page| !page_table().pages.contains_key(page)));
        assert_eq!(XMemFreePhysicalPages(pages.len(), pages.as_ptr()), 0);
        assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn alloc_honours_alignment_and_frees() {
        for (field, align) in [(0, 16), (4, 16), (0xc, 4096), (0x10, 64 * 1024)] {
            let attributes = field << ALIGNMENT_SHIFT | 1 << 29;
            let p = XMemAlloc(100, attributes);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0, "field {field:#x}");
            unsafe { p.cast::<u8>().write_bytes(0xab, 100) };
            XMemFree(p, attributes);
        }
        let p = XMemAlloc(4096, ALLOC_32BIT);
        assert!(!p.is_null() && (p as usize) < 1 << 32);
        XMemFree(p, ALLOC_32BIT);
    }

    #[test]
    fn virtual_alloc_meets_console_constraints() {
        const GPU_READ_WRITE: u32 = 0x2000;
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4 * MIB,
            PAGES_2M | MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | 7 << 12,
            PAGE_READWRITE | GPU_READ_WRITE,
        );
        assert!(!p.is_null());
        assert_eq!(p as usize % (2 * MIB), 0);
        assert!((p as usize) < 1 << 40);
        let info = query(p);
        assert_eq!(info.host.State, MEM_COMMIT);
        assert_eq!(info.host.Protect, PAGE_READWRITE);
        assert_eq!(info.flags & GRAPHICS, GRAPHICS);
        let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
        let watched = unsafe {
            windows_sys::Win32::System::Memory::GetWriteWatch(
                0,
                p,
                4 * MIB,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        };
        assert_eq!(watched, 0);
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
        assert_eq!(query(p).flags, 0);
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            16 << 30,
            MEM_RESERVE,
            GRAPHICS,
            PAGE_NOACCESS,
        );
        assert!(!p.is_null() && (p as usize) >= 1 << 32, "{p:p}");
        assert!((p as usize) + (16 << 30) <= 1 << 40, "{p:p}");
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn transfers_shrink_the_title_budget() {
        let mut before = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut before), 1);
        assert!(before.title_used > 0);
        assert_eq!(XMemTransferMemory(0, 128 * MIB - 1), 1);
        assert_eq!(XMemTransferMemory(2, MIB), 0, "no tools memory");
        let standard = victory_gpu::console::current().title_memory().1;
        assert_eq!(XMemTransferMemory(0, standard), 0, "over budget");
        let mut after = WorkingSet::default();
        XMemGetWorkingSetStatistics(0x2000_0001, &mut after);
        assert_eq!(before.title_limit - after.title_limit, 128 * MIB);
    }

    #[test]
    fn statistics_have_the_console_layout() {
        assert_eq!(size_of::<WorkingSet>(), 0x50);
        assert_eq!(size_of::<BasicInformation>(), 0x40);
        assert_eq!(std::mem::offset_of!(WorkingSet, gpu_optimal_limit), 0x28);
    }

    #[test]
    fn commit_limit_report_includes_request_and_system_commit() {
        let error = std::io::Error::from_raw_os_error(ERROR_COMMITMENT_LIMIT as i32);
        let info = PERFORMANCE_INFORMATION {
            CommitTotal: 512,
            CommitLimit: 768,
            PageSize: 4096,
            ..Default::default()
        };
        let report = commit_limit_message(4 * MIB, "physical pages", &error, Some(&info));
        assert!(report.contains("4194304 bytes of physical pages"));
        assert!(report.contains("2 MiB of 3 MiB in use"));
        let fallback = commit_limit_message(4 * MIB, "virtual memory", &error, None);
        assert!(fallback.contains("4194304 bytes of virtual memory"));
        for report in [&report, &fallback] {
            assert!(report.contains("os error 1455"));
            assert!(report.contains("Windows paging file size"));
        }
        assert!(!fallback.contains("System commit:"));
    }

    #[test]
    fn the_32_bit_heap_gets_its_slices_in_address_order() {
        let base = XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, GRAPHICS | ADDRESS_32BIT, PAGE_NOACCESS);
        assert!(!base.is_null() && (base as usize) < 1 << 32);
        assert!(LOW_RESERVATIONS.lock().unwrap().iter().any(|r| r.0 == base as usize), "the reservation is known");
        let pages = allocate(4);
        let index = |number: usize| page_table().pages.get(&number).map(|s| s.index);
        let at = |page: usize| base.wrapping_byte_add(page * PAGE);
        arrange(at(2) as usize, &pages[..2]);
        assert_eq!(XMemMapPhysicalPages(at(2), 2, pages.as_ptr()), at(2));
        arrange(base as usize, &pages[2..]);
        assert_eq!(XMemMapPhysicalPages(base, 2, pages[2..].as_ptr()), base);
        assert_eq!([index(pages[0]), index(pages[1]), index(pages[2]), index(pages[3])], [Some(2), Some(3), Some(0), Some(1)]);
        arrange(base as usize, &pages[..2]);
        assert_eq!(index(pages[0]), Some(2));
        unsafe { at(3).cast::<u32>().write(7) };
        assert_eq!(XMemMapPhysicalPages(base, 4, std::ptr::null()), base);
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    #[test]
    fn physical_pages_map_alias_and_unmap() {
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        assert_eq!(n, 3);
        for p in pages {
            assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
        }
        let reserve = || {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            )
        };
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);

        assert_eq!(
            XMemMapPhysicalPages(at(b, 1), 1, pages[2..].as_ptr()),
            at(b, 1)
        );
        unsafe {
            at(a, 2).cast::<u8>().write(7);
            assert_eq!(at(b, 1).cast::<u8>().read(), 7);
            a.cast::<u8>().write(1);
        }
        assert!(write_physical(&pages[2..], 1, &[9]));
        assert_eq!(unsafe { at(b, 1).cast::<u8>().add(1).read() }, 9);

        assert_eq!(
            XMemMapPhysicalPages(at(a, 1), 1, std::ptr::null()),
            at(a, 1)
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(at(a, 2)).host.State, MEM_COMMIT);
        assert_eq!(unsafe { at(a, 2).cast::<u8>().read() }, 7);

        let addresses = [at(a, 1)];
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, pages.as_ptr()),
            1
        );
        assert_eq!(unsafe { at(a, 1).cast::<u8>().read() }, 1);
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, [0usize].as_ptr()),
            1
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        assert!(map_alias(b as u64, at(a, 2) as u64, PAGE as u64));
        assert_eq!(unsafe { b.cast::<u8>().read() }, 7);
        assert!(map_alias(b as u64, 0, PAGE as u64));
        assert_eq!(query(b).host.State, MEM_RESERVE);
        assert!(!map_alias(b as u64, at(a, 1) as u64, PAGE as u64));
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
        assert_eq!(XMemIsToolsMemAvailable(), 0);
    }

    #[test]
    fn lazy_views_are_mapped_when_touched() {
        victory_gpu::use_lazy_views(materialize);
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 3 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        let (a, b, c, d) = (reserve(), reserve(), reserve(), reserve());
        let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
        let lazy = |p: *mut c_void| LAZY.read().unwrap().contains_key(&(p as usize));
        let host = |p: *mut c_void| {
            use windows_sys::Win32::System::Memory::VirtualQuery;
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            unsafe { VirtualQuery(p, &mut info, size_of_val(&info)) };
            info.State
        };
        assert_eq!(map_pages(a, 3, pages.as_ptr(), false), a);
        for k in 0..3 {
            unsafe { at(a, k).cast::<u8>().write(20 + k as u8) };
        }

        assert_eq!(map_pages(b, 3, pages.as_ptr(), true), b);
        assert!(lazy(b));
        assert_eq!(host(b), MEM_RESERVE);
        assert_eq!(physical().views.get(&(b as usize)).map(|v| v.0), Some(3 * PAGE));
        assert_eq!(unsafe { at(b, 1).cast::<u8>().read_volatile() }, 21);
        assert!(!lazy(b));
        assert_eq!(host(at(b, 2)), MEM_COMMIT);
        unsafe { at(b, 2).cast::<u8>().write_volatile(42) };
        assert_eq!(unsafe { at(a, 2).cast::<u8>().read() }, 42);

        assert_eq!(map_pages(c, 3, pages.as_ptr(), true), c);
        assert!(lazy(c));
        assert_eq!(map_pages(c, 3, std::ptr::null(), true), c);
        assert!(!lazy(c));
        assert!(physical().views.get(&(c as usize)).is_none());
        assert_eq!(host(c), MEM_RESERVE);
        assert_eq!(map_pages(c, 3, pages.as_ptr(), false), c);
        assert_eq!(unsafe { c.cast::<u8>().read() }, 20);

        assert_eq!(map_pages(d, 3, pages.as_ptr(), true), d);
        assert_eq!(map_pages(at(d, 1), 1, std::ptr::null(), true), at(d, 1));
        assert!(lazy(d) && lazy(at(d, 2)));
        assert!(physical().views.get(&(at(d, 1) as usize)).is_none());
        assert!(materialize(at(d, 2) as usize, 1));
        assert!(!lazy(at(d, 2)) && lazy(d));
        assert_eq!(unsafe { at(d, 2).cast::<u8>().read() }, 42);
        assert_eq!(host(at(d, 1)), MEM_RESERVE);
        let mut info: BasicInformation = unsafe { std::mem::zeroed() };
        assert_eq!(XMemVirtualQuery(unsafe { GetCurrentProcess() }, d, &mut info), 1);
        assert_eq!(info.host.State, MEM_COMMIT);
        assert!(!lazy(d));
        assert!(!materialize(d as usize, PAGE));

        for p in [a, b, c, d] {
            map_pages(p, 3, std::ptr::null(), true);
        }
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn views_in_the_books_alone_are_read_from_their_pages() {
        use_soft_views();
        let counted = |what: Soft| SOFT_N[what as usize].load(Ordering::Relaxed);
        let before = [Soft::Noted, Soft::NotedPool, Soft::NotedCopies, Soft::Gone, Soft::Real, Soft::FaultOther, Soft::Reads].map(counted);
        let mut pages = [0usize; 4];
        let mut n = 4;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        let (pool, heap) = (reserve(), reserve());
        let lazy = |at: usize| LAZY.read().unwrap().contains_key(&at);
        let host = |at: usize| {
            use windows_sys::Win32::System::Memory::VirtualQuery;
            let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            unsafe { VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
            info.State
        };
        let read = |at: usize, len: usize| {
            let mut out = vec![0xeeu8; len];
            let answer = soft_read(at, out.as_mut_ptr(), len);
            (answer, out)
        };
        let alias = |to: usize, from: usize| alias_as(to as u64, from as u64, PAGE as u64, false, true);
        for k in 0..4 {
            assert_eq!(map_pages((pool + k * PAGE) as *mut c_void, 1, pages[k..].as_ptr(), true) as usize, pool + k * PAGE);
            assert!(write_physical(&pages[k..k + 1], 0, &vec![k as u8 + 1; PAGE]));
        }
        for (to, from) in [(0, 2), (1, 0), (2, 3)] {
            assert!(alias(heap + to * PAGE, pool + from * PAGE));
        }
        for k in 0..4 {
            assert!(lazy(pool + k * PAGE));
            assert_eq!(host(pool + k * PAGE), MEM_RESERVE);
            assert_eq!(lazy(heap + k * PAGE), k < 3);
            assert_eq!(host(heap + k * PAGE), MEM_RESERVE);
        }
        assert_eq!(soft_runs(heap, 4 * PAGE), [(heap, 3 * PAGE)]);
        assert_eq!(soft_runs(heap + PAGE / 2, PAGE), [(heap + PAGE / 2, PAGE)]);
        assert!(soft_runs(heap + 3 * PAGE, PAGE).is_empty());
        for (k, byte) in [(0, 3), (1, 1), (2, 4)] {
            let ((from_pages, n), out) = read(heap + k * PAGE, 3 * PAGE);
            assert!(from_pages);
            assert_eq!(n, PAGE);
            assert!(out[..PAGE].iter().all(|&b| b == byte) && out[PAGE..].iter().all(|&b| b == 0xee), "page {k}");
        }
        let (answer, out) = read(heap + PAGE - 4, 8);
        assert_eq!((answer, &out[..]), ((true, 4), &[3, 3, 3, 3, 0xee, 0xee, 0xee, 0xee][..]));
        assert_eq!(read(heap + 3 * PAGE, PAGE).0, (false, PAGE));
        assert!((0..3).all(|k| lazy(heap + k * PAGE) && host(heap + k * PAGE) == MEM_RESERVE));
        assert!(alias(heap, pool + PAGE));
        assert!(lazy(heap) && host(heap) == MEM_RESERVE);
        assert_eq!(read(heap, 1), ((true, 1), vec![2]));
        assert!(alias_as((heap + PAGE) as u64, 0, PAGE as u64, false, true));
        assert!(!lazy(heap + PAGE) && physical().views.get(&(heap + PAGE)).is_none());
        assert_eq!(soft_runs(heap, 4 * PAGE), [(heap, PAGE), (heap + 2 * PAGE, PAGE)]);
        assert_eq!(read(heap + PAGE, 2 * PAGE).0, (false, PAGE));
        assert_eq!(unsafe { ((heap + 2 * PAGE) as *const u8).read_volatile() }, 4);
        assert!(!lazy(heap + 2 * PAGE));
        assert_eq!(host(heap + 2 * PAGE), MEM_COMMIT);
        unsafe { ((heap + 2 * PAGE) as *mut u8).write_volatile(77) };
        assert_eq!(read(pool + 3 * PAGE, 2), ((true, 2), vec![77, 4]));
        assert_eq!(read(heap + 2 * PAGE, 1).0, (false, 1));
        assert_eq!(map_pages((pool + 3 * PAGE) as *mut c_void, 1, std::ptr::null(), true) as usize, pool + 3 * PAGE);
        assert!(!lazy(pool + 3 * PAGE));
        assert_eq!(unsafe { ((heap + 2 * PAGE) as *const u8).read_volatile() }, 77);
        let after = [Soft::Noted, Soft::NotedPool, Soft::NotedCopies, Soft::Gone, Soft::Real, Soft::FaultOther, Soft::Reads].map(counted);
        for (i, least) in [8, 4, 4, 3, 1, 1, 6].into_iter().enumerate() {
            assert!(after[i] - before[i] >= least, "count {i}: {} to {}", before[i], after[i]);
        }
        let line = soft_line(&mut ([0; SOFT_FIELDS], [0; 2]), 10).expect("something to say");
        assert!(line.contains("noted with no view of the host's") && line.contains("by a fault of other code (the last at"), "{line}");
        assert!(alias_as(heap as u64, 0, 4 * PAGE as u64, false, true));
        map_pages(pool as *mut c_void, 4, std::ptr::null(), true);
        assert_eq!(host(heap + 2 * PAGE), MEM_RESERVE);
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    #[test]
    fn a_reader_in_place_faults_into_a_lazy_view_while_a_mapping_waits() {
        victory_gpu::use_lazy_views(materialize);
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 2 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        let (a, b, c) = (reserve(), reserve(), reserve());
        assert_eq!(map_pages(a as *mut c_void, 2, pages.as_ptr(), false) as usize, a);
        unsafe { (a as *mut u8).write(9) };
        assert_eq!(map_pages(b as *mut c_void, 2, pages.as_ptr(), true) as usize, b);
        let (reading, read) = (std::sync::Barrier::new(2), std::sync::atomic::AtomicU8::new(0));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _reading = victory_gpu::title_memory_reading();
                reading.wait();
                std::thread::sleep(std::time::Duration::from_millis(50));
                read.store(unsafe { (b as *const u8).read_volatile() }, std::sync::atomic::Ordering::Relaxed);
            });
            reading.wait();
            assert_eq!(map_pages(c as *mut c_void, 2, pages.as_ptr(), true) as usize, c);
        });
        assert_eq!(read.load(std::sync::atomic::Ordering::Relaxed), 9);
        for p in [a, b, c] {
            map_pages(p as *mut c_void, 2, std::ptr::null(), true);
        }
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    fn a_copy_of_consecutive_pages_shows_them_through_one_view() {
        let mut pages = [0usize; 4];
        let mut n = 4;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        let (a, b, c) = (reserve(), reserve(), reserve());
        let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
        let order = [pages[0], pages[1], pages[2]];
        assert_eq!(XMemMapPhysicalPages(a, 3, order.as_ptr()), a);
        assert_eq!(XMemMapPhysicalPages(at(a, 3), 1, pages[3..].as_ptr()), at(a, 3));
        for k in 0..4 {
            unsafe { at(a, k).cast::<u8>().write(10 + k as u8) };
        }
        let runs = {
            let physical = physical();
            let slices: Vec<Slice> = (0..4).map(|k| physical.slice_at(at(a, k) as usize).unwrap()).collect();
            runs_of(&slices)
        };
        assert_eq!(runs, vec![4]);
        for (to, in_one) in [(b, false), (c, true)] {
            assert!(alias_as(to as u64, a as u64, 4 * PAGE as u64, in_one, false));
            for k in 0..4 {
                assert_eq!(unsafe { at(to, k).cast::<u8>().read() }, 10 + k as u8);
            }
        }
        assert_eq!(physical().views.get(&(c as usize)).map(|v| v.0), Some(4 * PAGE));
        assert_eq!(physical().views.get(&(b as usize)).map(|v| v.0), Some(PAGE));
        assert!(alias_as(b as u64, a as u64, 4 * PAGE as u64, true, false));
        assert_eq!(physical().views.get(&(b as usize)).map(|v| v.0), Some(4 * PAGE));
        for k in 0..4 {
            assert_eq!(unsafe { at(b, k).cast::<u8>().read() }, 10 + k as u8);
        }
        assert!(map_alias(at(c, 1) as u64, 0, PAGE as u64));
        assert_eq!(query(at(c, 1)).host.State, MEM_RESERVE);
        for k in [0, 2, 3] {
            assert_eq!(unsafe { at(c, k).cast::<u8>().read() }, 10 + k as u8);
        }
        assert!(XMemMapPhysicalPages(at(a, 2), 1, std::ptr::null()) == at(a, 2));
        assert!(!alias_as(c as u64, a as u64, 4 * PAGE as u64, true, false));
        assert_eq!(unsafe { at(c, 1).cast::<u8>().read() }, 11);
        assert_eq!(query(at(c, 2)).host.State, MEM_RESERVE);
        for p in [a, b, c] {
            XMemMapPhysicalPages(p, 4, std::ptr::null());
        }
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    #[test]
    fn a_read_in_place_never_meets_the_gap_of_a_remapping() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            3 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        unsafe { a.cast::<u8>().write(1) };
        let first = a as usize;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let reader = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while reads == 0 || !stop.load(Ordering::Relaxed) {
                    let _reading = victory_gpu::title_memory_reading();
                    assert_eq!(unsafe { (first as *const u8).read_volatile() }, 1);
                    reads += 1;
                }
                reads
            })
        };
        for _ in 0..2000 {
            assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        }
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().expect("the reader never faulted") > 0);
        assert_eq!(XMemMapPhysicalPages(a, 3, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn a_title_thread_goes_on_using_the_rest_of_a_view() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let pages = allocate(4);
        for _ in 0..200 {
            let a = XMemVirtualAlloc(
                std::ptr::null_mut(),
                4 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            );
            assert!(!a.is_null());
            assert_eq!(XMemMapPhysicalPages(a, 4, pages.as_ptr()), a);
            let (first, stop) = (a as usize, AtomicBool::new(false));
            unsafe { (first as *mut u64).write_volatile(0) };
            std::thread::scope(|s| {
                let title = s.spawn(|| {
                    let mut n = 0u64;
                    unsafe {
                        while !stop.load(Ordering::Relaxed) {
                            assert_eq!((first as *const u64).read_volatile(), n);
                            n += 1;
                            (first as *mut u64).write_volatile(n);
                        }
                    }
                    n
                });
                while !title.is_finished() && unsafe { (first as *const u64).read_volatile() } < 100 {}
                for page in [3, 2, 1] {
                    let at = a.wrapping_byte_add(page * PAGE);
                    assert_eq!(XMemMapPhysicalPages(at, 1, std::ptr::null()), at);
                    assert_eq!(XMemMapPhysicalPages(at, 1, pages[page..].as_ptr()), at);
                }
                stop.store(true, Ordering::Relaxed);
                assert!(title.join().expect("the title's thread never faulted") > 0);
            });
            assert_eq!(XMemMapPhysicalPages(a, 4, std::ptr::null()), a);
        }
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    #[test]
    fn a_scatter_of_many_pages_is_what_one_after_the_other_is() {
        const N: usize = 200;
        let pages = allocate(N);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 2 * N * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        let at = |k: usize| (a + k * PAGE) as *mut c_void;
        let first = |k: usize| at(k).cast::<u64>();
        for round in 0..4_usize {
            let to: Vec<*mut c_void> = (0..N).map(|i| at((i + 7 * round) % N)).collect();
            assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), N, pages.as_ptr()), 1);
            for i in 0..N {
                unsafe {
                    if round > 0 {
                        assert_eq!(first((i + 7 * round) % N).read(), (1000 * (round - 1) + i) as u64);
                    }
                    first((i + 7 * round) % N).write((1000 * round + i) as u64);
                }
            }
        }
        let half = (N / 2 * PAGE) as u64;
        let (from, to) = (a as u64, at(N) as u64);
        assert!(map_aliases(&[(to, from, half), (to + half, to, half)]));
        for k in 0..N / 2 {
            unsafe {
                assert_eq!(first(N + k).read(), first(k).read());
                assert_eq!(first(N + N / 2 + k).read(), first(k).read());
                first(N + k).write(5);
                assert_eq!(first(k).read(), 5);
            }
        }
        let to = [at(0), at(1), at(0), at(2), at(3), at(0)];
        let what = [pages[5], pages[6], 0, 0, pages[7], pages[8]];
        assert_eq!(XMemMapPhysicalPagesScatter(to.as_ptr(), 6, what.as_ptr()), 1);
        assert_eq!(query(at(2)).host.State, MEM_RESERVE);
        unsafe {
            first(0).write(77);
            assert_eq!(XMemMapPhysicalPagesScatter([at(2), at(4), at(6)].as_ptr(), 3, [pages[8]; 3].as_ptr()), 1);
            assert_eq!((first(2).read(), first(4).read(), first(6).read()), (77, 77, 77));
        }
        assert_eq!(XMemMapPhysicalPagesScatter([at(0), at(1)].as_ptr(), 2, [pages[0], 1].as_ptr()), 0);
        assert_eq!(XMemMapPhysicalPages(at(0), 4, std::ptr::null()), at(0));
        unsafe { VirtualFree(at(0), 4 * PAGE, MEM_RELEASE | 1 ) };
        assert_eq!(XMemMapPhysicalPages(at(0), 4, pages.as_ptr()), at(0));
        assert!(map_aliases(&[(a as u64, 0, (2 * N * PAGE) as u64)]));
        assert!((0..2 * N).all(|k| query(at(k)).host.State == MEM_RESERVE));
        assert!(physical().views.range(a..a + 2 * N * PAGE).next().is_none());
        assert_eq!(XMemFreePhysicalPages(N, pages.as_ptr()), 1);
    }

    #[test]
    fn pages_mapped_again_hold_what_they_held() {
        let pages = allocate(3);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!a.is_null());
        let at = |k: usize| a.wrapping_byte_add(k * PAGE);
        for round in 0..6_usize {
            for (k, page) in pages.iter().enumerate() {
                let to = at((round + 2 * k) % 8);
                assert_eq!(XMemMapPhysicalPages(to, 1, page), to);
                let first = to.cast::<u64>();
                unsafe {
                    if round > 0 {
                        assert_eq!(first.read(), (round * 16 + k - 16) as u64);
                        assert_eq!(first.add(PAGE / 8 - 1).read(), k as u64);
                    }
                    first.write((round * 16 + k) as u64);
                    first.add(PAGE / 8 - 1).write(k as u64);
                }
            }
            for k in 0..pages.len() {
                let to = at((round + 2 * k) % 8);
                assert_eq!(XMemMapPhysicalPages(to, 1, std::ptr::null()), to);
                assert_eq!(query(to).host.State, MEM_RESERVE);
            }
            if round == 3 {
                unsafe {
                    VirtualFree(a, 8 * PAGE, MEM_RELEASE | 1 )
                };
            }
        }
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn mapping_no_pages_changes_nothing() {
        let pages = allocate(2);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
        unsafe { a.cast::<u8>().write(5) };
        let second = a.wrapping_byte_add(PAGE);

        for at in [a, second, a.wrapping_byte_add(2 * PAGE)] {
            assert_eq!(XMemMapPhysicalPages(at, 0, pages.as_ptr()), at);
            assert_eq!(XMemMapPhysicalPages(at, 0, std::ptr::null()), at);
            assert!(map_alias(at as u64, a as u64, 0));
            assert!(map_alias(at as u64, 0, 0));
        }

        let view = physical().views.get(&(a as usize)).map(|v| v.0);
        assert_eq!(view, Some(2 * PAGE));
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(second).host.State, MEM_COMMIT);
        assert_eq!(unsafe { a.cast::<u8>().read() }, 5);

        assert_eq!(XMemMapPhysicalPages(second, 1, std::ptr::null()), second);
        assert_eq!(query(second).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    #[ignore = "a benchmark"]
    fn map_bench() {
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant};
        let pages = allocate(1024);
        let a = XMemVirtualAlloc(std::ptr::null_mut(), 1024 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE) as usize;
        for mapping in [false, true] {
            let (done, waited, worst, maps) =
                (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
            let until = Instant::now() + Duration::from_secs(3);
            std::thread::scope(|s| {
                if mapping {
                    s.spawn(|| {
                        let at: Vec<*mut c_void> = (0..256).map(|i| (a + i * PAGE) as *mut c_void).collect();
                        while Instant::now() < until {
                            assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, pages.as_ptr()), 1);
                            assert_eq!(XMemMapPhysicalPagesScatter(at.as_ptr(), 256, std::ptr::null()), 1);
                            maps.fetch_add(512, Ordering::Relaxed);
                        }
                    });
                }
                for t in 0..24 {
                    let (pages, done, waited, worst) = (&pages, &done, &waited, &worst);
                    s.spawn(move || {
                        let mut i = 256 + t * 16;
                        while Instant::now() < until {
                            let page = &pages[i..=i];
                            i = if i == 256 + t * 16 + 15 { 256 + t * 16 } else { i + 1 };
                            let began = Instant::now();
                            assert!(pages_known(page, 0, PAGE));
                            let mut window = page_window(page, 0, PAGE).unwrap();
                            let looked = began.elapsed();
                            window.bytes().fill(t as u8);
                            let began = Instant::now();
                            pages_written(page, 0, PAGE);
                            let took = (looked + began.elapsed()).as_nanos() as u64;
                            waited.fetch_add(took, Ordering::Relaxed);
                            worst.fetch_max(took, Ordering::Relaxed);
                            done.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            let n = done.load(Ordering::Relaxed).max(1);
            println!(
                "mapping {mapping}: {:.0} requests/s, {:.1} us of each on lookups and notices (worst {:.1} ms); {:.0} maps/s",
                n as f64 / 3.0,
                waited.load(Ordering::Relaxed) as f64 / n as f64 / 1e3,
                worst.load(Ordering::Relaxed) as f64 / 1e6,
                maps.load(Ordering::Relaxed) as f64 / 3.0
            );
        }
        assert_eq!(XMemFreePhysicalPages(1024, pages.as_ptr()), 1);
    }

    fn allocate(n: usize) -> Vec<usize> {
        let (mut pages, mut given) = (vec![0; n], n);
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        assert_eq!(given, n);
        pages
    }

    fn page_bytes(page: usize) -> Vec<u8> {
        let slice = page_table().pages.get(&page).cloned().expect("known page");
        View::map(&slice, 1).expect("mapped").bytes().to_vec()
    }

    #[test]
    fn runs_group_consecutive_pages_of_one_allocation() {
        let (a, b) = (allocate(3), allocate(1));
        let lengths = |pages: &[usize], offset, len| {
            runs(pages, offset, len).map(|r| r.iter().map(|&(_, n)| n).collect::<Vec<_>>())
        };
        assert_eq!(lengths(&a, 0, 3 * PAGE), Some(vec![3]));
        assert_eq!(lengths(&a, PAGE + 5, 10), Some(vec![1]));
        assert_eq!(lengths(&a, PAGE - 1, 2), Some(vec![2]));
        assert_eq!(lengths(&a, 0, 0), Some(vec![]));
        assert_eq!(
            lengths(&[a[0], a[2], a[1]], 0, 3 * PAGE),
            Some(vec![1, 1, 1])
        );
        assert_eq!(lengths(&[a[1], a[2], b[0]], 0, 3 * PAGE), Some(vec![2, 1]));
        assert_eq!(lengths(&[b[0], a[1]], 0, 2 * PAGE), Some(vec![1, 1]));
        assert_eq!(lengths(&a, 0, 3 * PAGE + 1), None);
        assert_eq!(lengths(&[a[0], 0x10], 0, 2 * PAGE), None);
        assert_eq!(lengths(&a, usize::MAX, 2), None);
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn writes_cross_runs_and_allocations() {
        let (a, b) = (allocate(2), allocate(1));
        let pages = [a[0], a[1], b[0]];
        let data: Vec<u8> = (0..2 * PAGE + 64).map(|i| (i * 7 % 251) as u8).collect();
        let offset = PAGE - 32;
        assert!(!write_physical(&pages, offset, &data));
        assert!(write_physical(&pages, offset, &data[..2 * PAGE]));
        let seen: Vec<u8> = pages.iter().flat_map(|&p| page_bytes(p)).collect();
        assert!(seen[..offset].iter().all(|&b| b == 0), "before the offset");
        assert_eq!(seen[offset..offset + 2 * PAGE], data[..2 * PAGE]);
        assert!(seen[offset + 2 * PAGE..].iter().all(|&b| b == 0), "after");
        assert!(
            !write_physical(&[a[0], 0x10], 0, &data[..PAGE + 1]),
            "unknown page"
        );
        assert_eq!(XMemFreePhysicalPages(2, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn pages_say_where_they_are_mapped() {
        let pages = allocate(3);
        let reserve = |n: usize| {
            let at = XMemVirtualAlloc(std::ptr::null_mut(), n * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
            assert!(!at.is_null());
            at
        };
        let (a, b) = (reserve(3), reserve(4));
        assert!(shown_at(&pages, 0, 3 * PAGE).is_empty(), "mapped nowhere");
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        let second = b.wrapping_byte_add(PAGE);
        assert_eq!(XMemMapPhysicalPages(second, 2, pages[1..].as_ptr()), second);
        let (a, second) = (a as usize, second as usize);
        let sorted = |mut runs: Vec<(usize, usize)>| {
            runs.sort_unstable();
            runs
        };
        assert_eq!(shown_at(&pages, 0, PAGE), vec![(a, PAGE)]);
        assert_eq!(shown_at(&pages, 0x4000, 0x3000), vec![(a + 0x4000, 0x3000)]);
        assert_eq!(
            shown_at(&pages, PAGE + 1, PAGE),
            sorted(vec![(a + PAGE + 1, PAGE), (second + 1, PAGE)])
        );
        let middle = (a + PAGE) as *mut c_void;
        assert_eq!(XMemMapPhysicalPages(middle, 1, std::ptr::null()), middle);
        assert_eq!(
            shown_at(&pages, 0, 3 * PAGE),
            sorted(vec![(a, PAGE), (a + 2 * PAGE, PAGE), (second, 2 * PAGE)])
        );
        assert!(shown_at(&pages, 0, 3 * PAGE + 1).is_empty());
        for (at, n) in [(a, 3), (second, 2)] {
            let at = at as *mut c_void;
            assert_eq!(XMemMapPhysicalPages(at, n, std::ptr::null()), at);
        }
        assert!(shown_at(&pages, 0, 3 * PAGE).is_empty());
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn mapping_is_busy_from_a_quarter_of_the_time_to_a_twentieth() {
        let ms = std::time::Duration::from_millis;
        assert!(!busy_after(false, ms(60), ms(250)) && busy_after(false, ms(70), ms(250)));
        assert!(busy_after(true, ms(15), ms(250)) && !busy_after(true, ms(12), ms(250)));
        assert!(!busy_after(true, ms(5), ms(4000)));
    }

    #[test]
    fn page_windows_cover_one_run_in_place() {
        let (a, b) = (allocate(3), allocate(1));
        let mut window = page_window(&a, PAGE + 3, PAGE).expect("one run");
        assert_eq!(window.bytes().len(), PAGE);
        window.bytes().fill(0x5a);
        drop(window);
        let (second, third) = (page_bytes(a[1]), page_bytes(a[2]));
        assert!(second[..3].iter().all(|&b| b == 0));
        assert!(second[3..].iter().all(|&b| b == 0x5a));
        assert!(third[..3].iter().all(|&b| b == 0x5a));
        assert!(third[3..].iter().all(|&b| b == 0));
        assert!(page_window(&[a[0], b[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[a[1], a[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[0x10], 0, 1).is_none());
        assert!(page_window(&[a[0], b[0]], 0, PAGE).is_some());
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }
}
