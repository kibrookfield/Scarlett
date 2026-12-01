//! Transient native observation at translated API boundaries. No event grants
//! memory authority or changes the existing renderer's ownership decisions.

#[path = "rage_perf.rs"]
pub mod rage_perf;

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const VERSION: u32 = 1;
pub const OBSERVE_ONLY: u64 = 1;
pub const RESOURCE_CREATE: u32 = 1;
pub const RESOURCE_DESTROY: u32 = 2;
pub const RESOURCE_MAP: u32 = 3;
pub const RESOURCE_UNMAP: u32 = 4;
pub const CPU_WRITE_BEGIN: u32 = 5;
pub const CPU_WRITE_END: u32 = 6;
pub const PHYSICAL_MAP: u32 = 7;
pub const PHYSICAL_UNMAP: u32 = 8;
pub const QUEUE_EXECUTE: u32 = 9;
pub const QUEUE_SIGNAL: u32 = 10;
pub const QUEUE_WAIT: u32 = 11;
pub const TEXTURE_CONVERT: u32 = 13;
pub const PHYSICAL_WRITE: u32 = 14;
pub const DEVICE_CREATE: u32 = 15;
pub const BACKING_CREATE: u32 = 16;
pub const BACKING_DESTROY: u32 = 17;
pub const HOST_SUBMIT: u32 = 18;
pub const HOST_COMPLETE: u32 = 19;
pub const PHASE_TIMING: u32 = 20;
pub const GUEST_FENCE_PUBLISH: u32 = 21;
static GUEST_FENCE_SUPPORTED: AtomicBool = AtomicBool::new(false);
pub const BEGIN: u32 = 1;
pub const END: u32 = 2;
pub const WRITE: u32 = 4;
pub const READ: u32 = 8;
pub const PARTIAL: u32 = 16;
pub const FAILED: u32 = 32;
pub const LOGICAL: u32 = 64;
pub const REVOKE: u32 = 128;
pub const COPY_SITE: u32 = 256;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub size: u32,
    pub kind: u32,
    pub object: u64,
    pub address: u64,
    pub length: u64,
    pub arg0: u64,
    pub arg1: u64,
    pub context: u64,
    pub status: i32,
    pub flags: u32,
}

impl Default for Event {
    fn default() -> Self {
        Self {
            size: size_of::<Self>() as u32,
            kind: 0,
            object: 0,
            address: 0,
            length: 0,
            arg0: 0,
            arg1: 0,
            context: 0,
            status: 0,
            flags: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub size: u32,
    pub version: u32,
    pub total: u64,
    pub invalid: u64,
    pub dropped: u64,
    pub events: [u64; 32],
    pub lengths: [u64; 32],
}

#[repr(C)]
struct Interface {
    size: u32,
    version: u32,
    capabilities: u64,
    notify_event: Option<unsafe extern "C" fn(*const Event)>,
    get_stats: Option<unsafe extern "C" fn(*mut Stats, u32) -> u32>,
    drain: Option<unsafe extern "C" fn(*mut Event, u32) -> u32>,
}

#[repr(C)]
struct InterfaceV2 {
    base: Interface,
    get_diagnostics: Option<unsafe extern "C" fn(*mut Diagnostics, u32) -> u32>,
    configure: Option<unsafe extern "C" fn(u32) -> u32>,
}

/// Individually atomic observations, not a transactional snapshot. `instance`
/// names process-lived module state; it is not a replacement generation.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Diagnostics {
    pub size: u32,
    pub version: u32,
    pub mode: u32,
    pub capacity: u32,
    pub instance: u64,
    pub admitted: u64,
    pub drained: u64,
    pub counted_only: u64,
    pub dropped_full: u64,
    pub dropped_contention: u64,
    pub pending: u64,
    pub high_water: u64,
    pub drain_contention: u64,
    pub dropped_by_kind: [u64; 32],
}

const _: () = assert!(size_of::<Event>() == 64);
const _: () = assert!(size_of::<Stats>() == 544);
const _: () = assert!(size_of::<Diagnostics>() == 344);
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Interface>() == 40);

static API: AtomicPtr<Interface> = AtomicPtr::new(std::ptr::null_mut());
#[cfg(windows)]
static MODULE: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
static EXTENSION: AtomicPtr<InterfaceV2> = AtomicPtr::new(std::ptr::null_mut());
static INITIALIZED: OnceLock<Result<bool, String>> = OnceLock::new();
static DRAINED: AtomicU64 = AtomicU64::new(0);
static BACKGROUND: AtomicBool = AtomicBool::new(false);
static CONSUMER: OnceLock<Result<(), String>> = OnceLock::new();
static PHASE_INSTANCE: OnceLock<u64> = OnceLock::new();
// Consumer serialization never blocks a native producer. It also protects the
// Present fallback and manual probe from interleaving drain/process batches.
static DRAIN_CONSUMER: Mutex<()> = Mutex::new(());
static NEXT_BATCH: AtomicU64 = AtomicU64::new(1);

/// Supplied by the resident adapter from the exact publication held during the
/// call. Payload self-report and a later registry lookup cannot establish this.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessingReceipt {
    pub generation: u64,
    pub image_id: [u8; 32],
    pub status: i32,
}

pub type BatchProcessor = fn(&[Event], u64) -> ProcessingReceipt;
pub type ProcessEvents = unsafe extern "system" fn(*const Event, u32, u64) -> i32;

extern "system" fn baseline_events(_: *const Event, _: u32, _: u64) -> i32 { 0 }

/// Resident no-op implementation for the private processing API registration.
pub fn baseline_address() -> usize { baseline_events as *const () as usize }

#[derive(Default)]
struct ProcessorConfig {
    started: bool,
    callback: Option<BatchProcessor>,
}

static PROCESSOR_CONFIG: Mutex<ProcessorConfig> = Mutex::new(ProcessorConfig {
    started: false, callback: None,
});

#[derive(Clone, Debug, Default)]
pub struct ProcessingStats {
    pub batches: u64,
    pub events: u64,
    pub failed_events: u64,
    pub inflight_batch: u64,
    pub last_batch: u64,
    pub receipt: ProcessingReceipt,
    pub copy_site_events: u64,
    pub last_copy_site: Event,
    pub ring_site_events: [u64; 2],
    pub last_ring_site: [Event; 2],
    pub kinds: [u64; 32],
    pub failed: [u64; 32],
    pub partial: [u64; 32],
    pub last: [Event; 32],
}

static PROCESSING: OnceLock<Mutex<ProcessingStats>> = OnceLock::new();

fn processing_state() -> &'static Mutex<ProcessingStats> {
    PROCESSING.get_or_init(|| Mutex::new(ProcessingStats::default()))
}

pub fn processing_stats() -> ProcessingStats {
    processing_state().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Read the last completed batch and its actual processing receipt without
/// blocking on the consumer. None means the receipt is not available to this
/// sample. The caller supplies its own observation timestamp.
pub fn try_latest_processing_receipt() -> Option<(u64, ProcessingReceipt)> {
    let state = PROCESSING.get()?.try_lock().ok()?;
    (state.last_batch != 0).then_some((state.last_batch, state.receipt))
}

/// Install once before starting the consumer. The function itself must remain
/// resident. It may route replaceable processing code while holding that exact
/// code's publication identity and lifetime for the complete synchronous call.
pub fn install_processor(processor: BatchProcessor) -> Result<(), String> {
    let mut config = PROCESSOR_CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    if config.started || config.callback.is_some() {
        return Err("native metadata processor is already installed or started".into());
    }
    config.callback = Some(processor);
    Ok(())
}

fn baseline_processor(_: &[Event], _: u64) -> ProcessingReceipt {
    ProcessingReceipt::default()
}

fn process_batch(events: &[Event], processor: BatchProcessor) {
    let batch = NEXT_BATCH.fetch_add(1, Ordering::Relaxed);
    {
        let mut state = processing_state().lock().unwrap_or_else(|e| e.into_inner());
        state.inflight_batch = batch;
        for event in events {
            if let Some(kind) = state.kinds.get_mut(event.kind as usize) {
                *kind += 1;
                let index = event.kind as usize;
                state.failed[index] += u64::from(event.flags & FAILED != 0);
                state.partial[index] += u64::from(event.flags & PARTIAL != 0);
                state.last[index] = *event;
                match copy_site(event) {
                    Some(0) => {
                        state.copy_site_events += 1;
                        state.last_copy_site = *event;
                    }
                    Some(site @ 1..=2) => {
                        state.ring_site_events[site - 1] += 1;
                        state.last_ring_site[site - 1] = *event;
                    }
                    _ => {},
                }
            }
        }
    }
    // No state lock crosses backend code. One consumer owns the complete
    // drain -> process -> receipt sequence; failed batches are counted, not retried.
    let receipt = processor(events, batch);
    let mut state = processing_state().lock().unwrap_or_else(|e| e.into_inner());
    state.batches += 1;
    state.events += events.len() as u64;
    if receipt.status != 0 { state.failed_events += events.len() as u64; }
    state.inflight_batch = 0;
    state.last_batch = batch;
    if state.batches == 1 || state.receipt.generation != receipt.generation || state.receipt.image_id != receipt.image_id {
        let native = stats();
        tracing::info!(batch, generation = receipt.generation, image_id = ?receipt.image_id,
            status = receipt.status, batches = state.batches, processed_events = state.events,
            failed_events = state.failed_events, drained = DRAINED.load(Ordering::Relaxed),
            native_available = native.is_some(), native_total = native.map_or(0, |s| s.total),
            native_dropped = native.map_or(0, |s| s.dropped), copy_site_events = state.copy_site_events,
            ring_p1_events = state.ring_site_events[0], ring_p2_events = state.ring_site_events[1],
            "native metadata processing generation consumed");
    }
    state.receipt = receipt;
}

fn copy_site(event: &Event) -> Option<usize> {
    let required = COPY_SITE | END | WRITE;
    if event.kind != CPU_WRITE_END || event.flags & required != required { return None; }
    // Context is otherwise producer-specific (DirectStorage uses page offsets).
    // Only the explicit native instruction-copy flag qualifies these RVAs.
    match event.context {
        0x6DD0B => Some(0),
        0x4D9F55D => Some(1),
        0x4D9F281 => Some(2),
        _ => None,
    }
}

#[inline]
pub fn enabled() -> bool {
    !API.load(Ordering::Acquire).is_null()
}

/// Called during HLE setup, before title execution. No loading occurs in report.
/// A successful load is retained for process lifetime: callbacks may run on any
/// title/submission thread, so unloading a live interface is not supported.
pub fn initialize() -> Result<bool, String> {
    INITIALIZED.get_or_init(load).clone()
}

#[cfg(not(windows))]
fn load() -> Result<bool, String> {
    if std::env::var_os("VIDISCRETE_INTERCEPT_DLL").is_some() {
        Err("native interception requires Windows".into())
    } else {
        Ok(false)
    }
}

#[cfg(windows)]
fn load() -> Result<bool, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };
    let Some(path) = std::env::var_os("VIDISCRETE_INTERCEPT_DLL") else {
        return Ok(false);
    };
    let counters_only = match std::env::var("VIDISCRETE_INTERCEPT_MODE") {
        Err(std::env::VarError::NotPresent) => false,
        Ok(mode) if mode == "metadata" => false,
        Ok(mode) if mode == "counters" => true,
        _ => return Err("VIDISCRETE_INTERCEPT_MODE must be metadata or counters".into()),
    };
    let path = std::path::PathBuf::from(path);
    if !path.is_absolute() {
        return Err("VIDISCRETE_INTERCEPT_DLL must be an absolute DLL path".into());
    }
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err("interception DLL path contains a null character".into());
    }
    wide.push(0);
    // SAFETY: terminated absolute path; dependencies resolve beside it or in System32.
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(format!(
            "load interception DLL: {}",
            std::io::Error::last_os_error()
        ));
    }
    let checked = (|| {
        // SAFETY: the module is loaded and the export name is terminated.
        let symbol = unsafe { GetProcAddress(module, c"VdIntercept_GetInterface".as_ptr().cast()) }
            .ok_or_else(|| "interception DLL has no VdIntercept_GetInterface export".to_owned())?;
        // SAFETY: the versioned native ABI specifies this export's exact signature.
        let get: unsafe extern "C" fn(u32, u32) -> *const Interface =
            unsafe { std::mem::transmute(symbol) };
        // SAFETY: scalar negotiation, before publishing any callback pointer.
        let extended = unsafe { get(2, size_of::<InterfaceV2>() as u32) };
        let table = if extended.is_null() {
            unsafe { get(VERSION, size_of::<Interface>() as u32) }
        } else {
            extended
        };
        if table.is_null() {
            return Err("interception DLL rejected ABI version/size".into());
        }
        // SAFETY: a non-null negotiated table begins with its size field.
        if unsafe { (*table).size } < size_of::<Interface>() as u32 {
            return Err("interception DLL returned a short interface".into());
        }
        // SAFETY: table size checked; the DLL promises an immutable process-lived table.
        let api = unsafe { &*table };
        if api.version != if extended.is_null() { VERSION } else { 2 }
            || api.capabilities != OBSERVE_ONLY
            || api.notify_event.is_none()
            || api.get_stats.is_none()
            || api.drain.is_none()
        {
            return Err("interception DLL has an incompatible observation interface".into());
        }
        if !extended.is_null() {
            if api.size < size_of::<InterfaceV2>() as u32 {
                return Err("interception DLL returned a short v2 interface".into());
            }
            // SAFETY: the negotiated v2 extent includes these two callbacks.
            let extension = unsafe { &*table.cast::<InterfaceV2>() };
            let configure = extension.configure.ok_or("interception DLL lacks mode configuration")?;
            if extension.get_diagnostics.is_none() || unsafe { configure(u32::from(counters_only)) } != 1 {
                return Err("interception DLL rejected initial capture mode".into());
            }
            // SAFETY: a retained module and the optional scalar C export.
            // Legacy V2 DLLs omit it and keep receiving their existing kinds.
            let supports_kind = unsafe {
                GetProcAddress(module, c"VdIntercept_SupportsEventKind".as_ptr().cast())
                    .is_some_and(|symbol| {
                        let query: unsafe extern "C" fn(u32, u32) -> u32 = std::mem::transmute(symbol);
                        query(2, GUEST_FENCE_PUBLISH) == 1
                    })
            };
            GUEST_FENCE_SUPPORTED.store(supports_kind, Ordering::Release);
            EXTENSION.store(table.cast_mut().cast(), Ordering::Release);
        } else if counters_only {
            return Err("counters mode requires the native v2 diagnostics interface".into());
        }
        API.store(table.cast_mut(), Ordering::Release);
        MODULE.store(module, Ordering::Release);
        Ok(true)
    })();
    if checked.is_err() {
        // SAFETY: initialization failed before publishing the table; release this load.
        unsafe { FreeLibrary(module) };
    } else {
        let version = unsafe { (*API.load(Ordering::Acquire)).version };
        tracing::info!(path = %path.display(), version,
            "VIctory-Discrete native interception enabled (observation only)");
    }
    checked
}

/// Optional build-qualified, in-memory title interception. The caller must
/// invoke this before any title code or threads run and retain the title image
/// until process exit. Native validation rejects unsupported files/sites.
#[cfg(windows)]
pub unsafe fn instrument_title(base: *mut u8, extent: usize, path: &std::path::Path) -> Result<bool, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    let asked = |name: &str| match std::env::var_os(name) {
        None => Ok(false),
        Some(value) if value == "1" => Ok(true),
        _ => Err(format!("{name} must be 1 when set")),
    };
    let copy = asked("VIDISCRETE_INTERCEPT_COPY_HOOK")?;
    let rings = asked("VIDISCRETE_INTERCEPT_RING_HOOKS")?;
    let phases = asked("VIDISCRETE_INTERCEPT_PHASE_HOOKS")?;
    if !copy && !rings && !phases { return Ok(false); }
    let module = MODULE.load(Ordering::Acquire);
    if module.is_null() { return Err("title hooks require a loaded native observer".into()); }
    let phase_instance = if phases {
        let diagnostics = diagnostics().filter(|d| d.mode == 0 && d.instance != 0)
            .ok_or("phase hooks require the native v2 observer in metadata mode")?;
        if !matches!(CONSUMER.get(), Some(Ok(()))) || !BACKGROUND.load(Ordering::Acquire) {
            return Err("phase hooks require the resident metadata consumer".into());
        }
        Some(diagnostics.instance)
    } else {
        None
    };
    let absolute = std::fs::canonicalize(path).map_err(|error| format!("title hook image path: {error}"))?;
    let mut wide: Vec<u16> = absolute.as_os_str().encode_wide().collect();
    if wide.contains(&0) { return Err("title hook image path contains a null character".into()); }
    wide.push(0);
    // SAFETY: retained module and terminated export name. No hook is installed
    // until the caller's pre-execution guarantee and native checks both hold.
    let install = |name: &std::ffi::CStr| -> Result<i32, String> {
        let symbol = unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .ok_or_else(|| format!("native observer lacks {}", name.to_string_lossy()))?;
        let call: unsafe extern "C" fn(*mut std::ffi::c_void, u64, *const u16) -> i32 =
            unsafe { std::mem::transmute(symbol) };
        let status = unsafe { call(base.cast(), extent as u64, wide.as_ptr()) };
        if status != 1 && status != 2 {
            return Err(format!("{} rejected image/site (status {status})", name.to_string_lossy()));
        }
        Ok(status)
    };
    if copy {
        let status = install(c"VdIntercept_InstallCopyHook")?;
        tracing::info!(path = %absolute.display(), status, rva = 0x6DD0Bu64,
            "native transient copy hook installed before title execution");
    }
    if rings {
        let status = install(c"VdIntercept_InstallRingHooks")?;
        tracing::info!(path = %absolute.display(), status, p1 = 0x4D9F55Du64, p2 = 0x4D9F281u64,
            "native transient ring hooks installed before title execution");
    }
    if let Some(instance) = phase_instance {
        let status = install(c"VdIntercept_InstallPhaseHooks")?;
        if *PHASE_INSTANCE.get_or_init(|| instance) != instance {
            return Err("phase hooks changed the resident observer identity".into());
        }
        tracing::info!(path = %absolute.display(), status, instance, phase1 = 0x021B6CD0u64,
            phase2 = 0x021B6CE9u64, "native phase hooks installed before title execution");
    }
    Ok(true)
}

pub(crate) fn guest_fence_publication_supported() -> bool {
    GUEST_FENCE_SUPPORTED.load(Ordering::Acquire)
}

/// Stack-only dispatch. The native observer copies scalar metadata and must not
/// dereference title pointers, allocate, wait, throw, or retain this stack pointer.
#[inline]
pub fn report(event: Event) {
    // New scalar event families require v2. An older observer keeps its exact
    // v1 validation contract and continues receiving the original families.
    if event.kind > DEVICE_CREATE && EXTENSION.load(Ordering::Acquire).is_null() {
        return;
    }
    if event.kind == GUEST_FENCE_PUBLISH && !guest_fence_publication_supported() {
        return;
    }
    let table = API.load(Ordering::Acquire);
    if !table.is_null() {
        // SAFETY: validated immutable table; loaded module is retained for process lifetime.
        if let Some(notify) = unsafe { (*table).notify_event } {
            // SAFETY: event is valid for the synchronous callback only.
            unsafe { notify(&event) };
        }
    }
}

pub fn stats() -> Option<Stats> {
    let table = API.load(Ordering::Acquire);
    if table.is_null() {
        return None;
    }
    let mut out = Stats::default();
    // SAFETY: negotiated table remains loaded; out has the specified byte extent.
    let okay = unsafe { ((*table).get_stats?)(&mut out, size_of::<Stats>() as u32) };
    (okay == 1 && out.size == size_of::<Stats>() as u32 && out.version == VERSION).then_some(out)
}

/// Single consumer; copies metadata only. No title pointers are dereferenced.
pub fn drain(out: &mut [Event]) -> usize {
    let Ok(_consumer) = DRAIN_CONSUMER.try_lock() else { return 0; };
    if BACKGROUND.load(Ordering::Acquire) {
        return 0;
    }
    drain_native(out)
}

fn drain_native(out: &mut [Event]) -> usize {
    let table = API.load(Ordering::Acquire);
    if table.is_null() {
        return 0;
    }
    let capacity = out.len().min(u32::MAX as usize) as u32;
    // SAFETY: negotiated function, writable caller-owned array of capacity events.
    let taken = unsafe { ((*table).drain.unwrap())(out.as_mut_ptr(), capacity) };
    (taken as usize).min(capacity as usize)
}

pub fn diagnostics() -> Option<Diagnostics> {
    let table = EXTENSION.load(Ordering::Acquire);
    if table.is_null() { return None; }
    let mut out = Diagnostics::default();
    // SAFETY: this validated table and its code remain loaded for process lifetime.
    let okay = unsafe { ((*table).get_diagnostics?)(&mut out, size_of::<Diagnostics>() as u32) };
    (okay == 1 && out.size == size_of::<Diagnostics>() as u32 && out.version == 2).then_some(out)
}

/// Production owns one process-lived metadata consumer, started before title
/// execution rather than at its first Present. Public manual drains are disabled
/// after this call. The probe deliberately retains the manual consumer contract.
pub fn start_consumer() -> Result<(), String> {
    if !enabled() { return Ok(()); }
    CONSUMER.get_or_init(|| {
        let _consumer = DRAIN_CONSUMER.lock().unwrap_or_else(|e| e.into_inner());
        let processor = {
            let mut config = PROCESSOR_CONFIG.lock().unwrap_or_else(|e| e.into_inner());
            config.started = true;
            config.callback.unwrap_or(baseline_processor)
        };
        BACKGROUND.store(true, Ordering::Release);
        if diagnostics().is_some_and(|d| d.mode == 1) { return Ok(()); }
        let started = std::thread::Builder::new().name("native-observation".into()).spawn(move || {
            let mut events = [Event::default(); 256];
            let mut phase = None;
            loop {
                drain_batch(&mut events, processor, |batch| {
                    // Check after draining so the first published phase record
                    // can never be consumed before the worker learns the instance.
                    if let Some(&instance) = PHASE_INSTANCE.get() {
                        let (reporter, _) = phase.get_or_insert_with(|| {
                            let now = Instant::now();
                            (rage_perf::Reporter::new(instance, std::process::id(), now),
                                now + Duration::from_secs(1))
                        });
                        for event in batch { reporter.record(event); }
                    }
                });
                if let Some((reporter, next)) = &mut phase {
                    let now = Instant::now();
                    if now >= *next {
                        *next = now + Duration::from_secs(1);
                        if let Some(d) = diagnostics()
                            && let Some(report) = reporter.poll(now, d.dropped_by_kind[PHASE_TIMING as usize])
                        {
                            tracing::info!(?report, "native phase instrumented wall time");
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        if let Err(error) = started {
            BACKGROUND.store(false, Ordering::Release);
            return Err(format!("start native metadata consumer: {error}"));
        }
        Ok(())
    }).clone()
}

fn drain_batch(events: &mut [Event], processor: BatchProcessor, mut observe: impl FnMut(&[Event])) {
    let Ok(_consumer) = DRAIN_CONSUMER.try_lock() else { return; };
    for _ in 0..8 {
        let n = drain_native(events);
        if n > 0 {
            DRAINED.fetch_add(n as u64, Ordering::Relaxed);
            observe(&events[..n]);
            process_batch(&events[..n], processor);
        }
        // A short batch can also mean an unpublished head, not stable emptiness.
        // The next scheduled iteration retries without blocking a producer.
        if n < events.len() { break; }
    }
}

/// Log cumulative observations at Present. Before `start_consumer`, this also
/// supports the original bounded manual drain. Production drains from setup;
/// overload remains explicit and never grants memory authority.
pub fn frame_report(frame: u64) {
    if !enabled() { return; }
    let mut events = [Event::default(); 256];
    if !BACKGROUND.load(Ordering::Acquire) {
        let processor = PROCESSOR_CONFIG.lock().unwrap_or_else(|e| e.into_inner())
            .callback.unwrap_or(baseline_processor);
        drain_batch(&mut events, processor, |_| {});
    }
    let drained = DRAINED.load(Ordering::Relaxed);
    if frame != 1 && !frame.is_multiple_of(120) {
        return;
    }
    if let Some(s) = stats() {
        tracing::info!(frame, total = s.total, invalid = s.invalid, dropped = s.dropped, drained,
            events = ?s.events, "native interception counters (observation only)");
    }
    if let Some(d) = diagnostics() {
        tracing::info!(frame, mode = d.mode, instance = d.instance, capacity = d.capacity,
            admitted = d.admitted, native_drained = d.drained, counted_only = d.counted_only,
            dropped_full = d.dropped_full, dropped_contention = d.dropped_contention,
            pending = d.pending, high_water = d.high_water, drain_contention = d.drain_contention,
            dropped_by_kind = ?d.dropped_by_kind,
            "native interception diagnostics (concurrent snapshot)");
    }
    let p = processing_stats();
    tracing::info!(frame, batches = p.batches, processed_events = p.events,
        failed_events = p.failed_events, inflight_batch = p.inflight_batch,
        last_batch = p.last_batch, generation = p.receipt.generation,
        image_id = ?p.receipt.image_id, status = p.receipt.status,
        copy_site_events = p.copy_site_events, last_copy_site = ?p.last_copy_site,
        ring_p1_events = p.ring_site_events[0], ring_p2_events = p.ring_site_events[1],
        last_ring_p1 = ?p.last_ring_site[0], last_ring_p2 = ?p.last_ring_site[1],
        consumed_by_kind = ?p.kinds, failed_by_kind = ?p.failed, partial_by_kind = ?p.partial,
        last_physical_map = ?p.last[PHYSICAL_MAP as usize],
        last_physical_write = ?p.last[PHYSICAL_WRITE as usize],
        last_host_completion = ?p.last[HOST_COMPLETE as usize],
        last_guest_fence = ?p.last[GUEST_FENCE_PUBLISH as usize],
        "native metadata processing counters (concurrent snapshot)");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_receipt_is_unavailable_while_consumer_holds_state() {
        const RECEIPT: ProcessingReceipt = ProcessingReceipt {
            generation: 3,
            image_id: [0x45; 32],
            status: 17,
        };
        let state = processing_state().lock().unwrap();
        assert_eq!(try_latest_processing_receipt(), None);
        drop(state);
        assert_eq!(try_latest_processing_receipt(), None);

        process_batch(&[Event::default()], |_, _| {
            assert_eq!(try_latest_processing_receipt(), None);
            RECEIPT
        });

        let (batch, receipt) = try_latest_processing_receipt().unwrap();
        assert_ne!(batch, 0);
        assert_eq!(receipt, RECEIPT);
    }

    #[test]
    fn instruction_copy_requires_explicit_producer_flag() {
        let mut event = Event { kind: CPU_WRITE_END, context: 0x6DD0B, flags: END | WRITE, ..Default::default() };
        assert_eq!(copy_site(&event), None);
        event.flags |= COPY_SITE;
        assert_eq!(copy_site(&event), Some(0));
        event.context = 0x4D9F55D;
        assert_eq!(copy_site(&event), Some(1));
        event.context = 0x4D9F281;
        assert_eq!(copy_site(&event), Some(2));
        event.kind = RESOURCE_MAP;
        assert_eq!(copy_site(&event), None);
    }
    #[test]
    fn native_abi_layout() {
        assert_eq!(size_of::<Event>(), 64);
        assert_eq!(std::mem::offset_of!(Event, status), 56);
        assert_eq!(std::mem::offset_of!(Event, context), 48);
        assert_eq!(size_of::<Stats>(), 544);
        assert_eq!(size_of::<Interface>(), 40);
        assert_eq!(size_of::<InterfaceV2>(), 56);
        assert_eq!(size_of::<Diagnostics>(), 344);
        assert_eq!(Event::default().size, 64);
    }
}
