//! Isolated native forwarding check, not automatic polling or a real-game test.
#![cfg(windows)]

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use victory_hle::modules::xmem::{
    XMemAllocatePhysicalPages, XMemFreePhysicalPages, XMemMapPhysicalPages, XMemVirtualAlloc,
};
use victory_hle::{HleResolver, HostPolicy};
use victory_loader::{ImportResolver, Resolution, reload};
use victory_pe::ImportSymbol;
use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};
use windows_sys::Win32::System::Memory::{MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualFree};

const PAGE: usize = 64 << 10;
// Console page-size flags from the production XMemVirtualAlloc contract.
const PAGES_64K: u32 = 0x2040_0000;
type Map = extern "system" fn(*mut c_void, usize, *const usize) -> *mut c_void;
type Count = unsafe extern "system" fn() -> u64;
type Generation = unsafe extern "system" fn() -> u32;

struct OwnedMemory {
    pages: [usize; 2],
    count: usize,
    base: *mut c_void,
}

impl OwnedMemory {
    fn new() -> Self {
        let mut owned = Self {
            pages: [0; 2],
            count: 2,
            base: std::ptr::null_mut(),
        };
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut owned.count, owned.pages.as_mut_ptr()),
            1
        );
        assert_eq!(owned.count, 2);
        owned.base = XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(
            !owned.base.is_null(),
            "owned placeholder reservation failed"
        );
        owned
    }

    fn release(&mut self) -> bool {
        let mut ok = true;
        if !self.base.is_null() {
            ok &= XMemMapPhysicalPages(self.base, 2, std::ptr::null()) == self.base;
            // SAFETY: the whole two-page view has returned to its placeholder.
            let freed = unsafe { VirtualFree(self.base, 0, MEM_RELEASE) } != 0;
            ok &= freed;
            if freed {
                self.base = std::ptr::null_mut();
            }
        }
        if self.count != 0 {
            ok &= XMemFreePhysicalPages(self.count, self.pages.as_ptr()) != 0;
            self.count = 0;
        }
        ok
    }
}

impl Drop for OwnedMemory {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

struct Payload {
    module: usize,
    completed: Count,
    generation: Generation,
}

fn payload(path: &Path) -> Payload {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: trusted, explicitly built API-only fixture; its image stays
    // loaded until exit, including if publication fails.
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_WITH_ALTERED_SEARCH_PATH,
        )
    };
    assert!(!module.is_null(), "failed to load {}", path.display());
    // SAFETY: these exports have the exact signatures declared by payload.cpp.
    let completed = unsafe {
        std::mem::transmute::<_, Count>(
            GetProcAddress(module, c"VictoryGameApiCompletedCalls".as_ptr().cast()).unwrap(),
        )
    };
    let generation = unsafe {
        std::mem::transmute::<_, Generation>(
            GetProcAddress(module, c"VictoryGameApiGeneration".as_ptr().cast()).unwrap(),
        )
    };
    Payload {
        module: module as usize,
        completed,
        generation,
    }
}

fn gate_address() -> usize {
    let symbol = ImportSymbol::Name {
        hint: 0,
        name: "XMemMapPhysicalPages".into(),
    };
    match HleResolver::new(HostPolicy::none()).resolve("xmem.dll", &symbol) {
        Resolution::Found { address, .. } => address,
        Resolution::Missing => panic!("production HLE map export is missing"),
    }
}

fn invoke(map: Map, memory: &OwnedMemory, pages: *const usize) -> (*mut c_void, u32) {
    // Capture baseline LastError before any diagnostic getter or assertion.
    unsafe { SetLastError(0x51a6_4401) };
    let result = map(memory.base, 2, pages);
    let error = unsafe { GetLastError() };
    (result, error)
}

#[test]
#[ignore = "requires built game API reload fixture DLLs"]
fn generations_forward_the_real_map_baseline_and_preserve_owned_pages() {
    // One test per native process; configure before registry/application use.
    unsafe {
        std::env::set_var("VICTORY_PLUGIN_RELOAD", "1");
        std::env::set_var("VICTORY_SOFT_VIEWS", "0");
        std::env::set_var("VICTORY_LAZY_VIEWS", "0");
    }
    let fixtures = std::env::var_os("VICTORY_GAME_API_RELOAD_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/game-api-reload")
        });
    for generation in 1..=2 {
        assert!(
            fixtures
                .join(format!("game-api-{generation}.dll"))
                .is_file(),
            "build tests/fixtures/game-api-reload first"
        );
    }
    victory_hle::initialize_plugin_reload().unwrap();
    let original: Map = XMemMapPhysicalPages;
    let gate = gate_address();
    assert_ne!(gate, original as *const () as usize);
    // SAFETY: the dispatch gate preserves this production export's ABI.
    let cached: Map = unsafe { std::mem::transmute(gate) };
    let temp = tempfile::tempdir().unwrap();
    let owner = temp.path().join("game-api.reload.dll");
    let mut memory = OwnedMemory::new();
    let page_ids = memory.pages;
    assert_eq!(
        invoke(original, &memory, memory.pages.as_ptr()).0,
        memory.base
    );
    // SAFETY: both owned physical pages are mapped read-write by the baseline.
    unsafe {
        memory.base.cast::<u32>().write(0x1122_3344);
        memory
            .base
            .wrapping_byte_add(PAGE)
            .cast::<u32>()
            .write(0x5566_7788);
    }
    assert_eq!(invoke(original, &memory, std::ptr::null()).0, memory.base);

    // A repeated unknown-page request is a deterministic failure oracle after
    // the real map/unmap path has initialized its process-lived state.
    let unknown_pages = [usize::MAX; 2];
    let failure = invoke(original, &memory, unknown_pages.as_ptr());
    assert!(failure.0.is_null());
    let first = payload(&fixtures.join("game-api-1.dll"));
    let second = payload(&fixtures.join("game-api-2.dll"));
    for (generation, current) in [(1, &first), (2, &second)] {
        assert_eq!(unsafe { (current.generation)() }, generation);
        assert_eq!(
            unsafe { (current.completed)() },
            0,
            "load/query cannot consume calls"
        );
        // SAFETY: trusted API-only fixture with pure query and exact map ABI.
        assert_eq!(
            unsafe { reload::publish(current.module, &owner) }.unwrap(),
            u64::from(generation)
        );
        assert_eq!(
            gate_address(),
            gate,
            "cached gate changed after publication"
        );
        assert_eq!(
            unsafe { (current.completed)() },
            0,
            "query emitted a consumption"
        );
        assert_eq!(
            invoke(cached, &memory, unknown_pages.as_ptr()),
            failure,
            "failure return or LastError changed"
        );
        assert_eq!(unsafe { (current.completed)() }, 1);
        assert_eq!(
            invoke(cached, &memory, memory.pages.as_ptr()).0,
            memory.base
        );
        // SAFETY: the same two owned physical pages are mapped again.
        unsafe {
            assert_eq!(memory.base.cast::<u32>().read(), 0x1122_3343 + generation);
            assert_eq!(
                memory.base.wrapping_byte_add(PAGE).cast::<u32>().read(),
                0x5566_7787 + generation
            );
            memory.base.cast::<u32>().write(0x1122_3344 + generation);
            memory
                .base
                .wrapping_byte_add(PAGE)
                .cast::<u32>()
                .write(0x5566_7788 + generation);
        }
        assert_eq!(memory.pages, page_ids, "forwarder changed caller page IDs");
        assert_eq!(invoke(cached, &memory, std::ptr::null()).0, memory.base);
        assert_eq!(unsafe { (current.completed)() }, 3);
        if generation == 2 {
            assert_eq!(
                unsafe { (first.completed)() },
                3,
                "old generation still receives calls"
            );
        }
    }
    // Baseline ownership/data remain usable after both forwarding generations.
    assert_eq!(
        invoke(original, &memory, memory.pages.as_ptr()).0,
        memory.base
    );
    unsafe {
        assert_eq!(memory.base.cast::<u32>().read(), 0x1122_3346);
        assert_eq!(
            memory.base.wrapping_byte_add(PAGE).cast::<u32>().read(),
            0x5566_778a
        );
    }
    assert_eq!(unsafe { (first.completed)() }, 3);
    assert_eq!(unsafe { (second.completed)() }, 3);
    assert!(memory.release(), "owned mapping/page cleanup failed");
    println!(
        "GAME_API_FORWARDING_OK generations=1,2 cached_gate={gate} completed=3,3 data_and_last_error=preserved"
    );
}
