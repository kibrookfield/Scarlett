//! Run this synthetic native integration test in an isolated Windows process.
//! Build fixture DLLs first; set VICTORY_RELOAD_FIXTURES to their directory.
#![cfg(windows)]

use std::ffi::{CString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use victory_loader::{
    ImportResolver, Provenance, Resolution, UnimplementedPolicy, prepare, reload,
};
use victory_pe::ImportSymbol;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, SetLastError, WAIT_OBJECT_0};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryA};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

static DATA: u32 = 0x12345678;

extern "system" fn baseline_value(input: u32) -> u32 {
    input.wrapping_add(1)
}
extern "system" fn baseline_float(a: f64, b: f32, c: f64, d: f32, e: f64) -> f64 {
    a + f64::from(b) + c + f64::from(d) + e
}
extern "system" fn baseline_many(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> u64 {
    a + b + c + d + e + f
}

fn baseline(name: &str) -> Option<usize> {
    match name {
        "ProbeValue" | "#4" | "ProbeUnrelated" => Some(baseline_value as *const () as usize),
        "ProbeFloat" => Some(baseline_float as *const () as usize),
        "ProbeMany" => Some(baseline_many as *const () as usize),
        "ProbeData" => Some(&raw const DATA as usize),
        _ => None,
    }
}

struct Resolver;
impl ImportResolver for Resolver {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let name = symbol.to_string();
        if dll.eq_ignore_ascii_case("test-reload.dll") {
            return baseline(&name).map_or(Resolution::Missing, |original| Resolution::Found {
                address: reload::address(dll, &name, original),
                provenance: Provenance::Hle,
            });
        }
        let dll = CString::new(dll).unwrap();
        let name = CString::new(name).unwrap();
        let address = unsafe {
            let module = LoadLibraryA(dll.as_ptr().cast());
            if module.is_null() {
                None
            } else {
                let name = match symbol {
                    ImportSymbol::Ordinal(ordinal) => *ordinal as usize as *const u8,
                    _ => name.as_ptr().cast(),
                };
                GetProcAddress(module, name).map(|f| f as usize)
            }
        };
        address.map_or(Resolution::Missing, |address| Resolution::Found {
            address,
            provenance: Provenance::Host,
        })
    }
}

fn fixtures() -> PathBuf {
    std::env::var_os("VICTORY_RELOAD_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.build-tools/reload-fixtures")
        })
}

fn replace(source: &Path, fixtures: &Path, variant: u32) {
    std::fs::copy(fixtures.join(format!("payload-{variant}.dll")), source).unwrap();
}

#[test]
#[ignore = "requires built native reload fixture DLLs"]
fn rebuild_changes_live_imports_cached_gateways_and_preserves_inflight_calls() {
    // This test binary contains one test. Set the opt-in before creating any
    // application threads or initializing reload's process-wide registry.
    unsafe { std::env::set_var("VICTORY_PLUGIN_RELOAD", "1") };
    let fixtures = fixtures();
    assert!(
        fixtures.join("reload_title.dll").is_file(),
        "build tests/fixtures/plugin-reload first"
    );
    reload::initialize(
        ["ProbeValue", "ProbeFloat", "ProbeMany", "ProbeUnrelated"]
            .into_iter()
            .map(|symbol| reload::Api {
                dlls: &["test-reload.dll"],
                symbol,
                aliases: if symbol == "ProbeValue" { &["#4"] } else { &[] },
                original: baseline(symbol).unwrap(),
            })
            .collect(),
    )
    .unwrap();

    let temp = tempfile::tempdir().unwrap();
    let roots = [
        temp.path().join("plugins"),
        temp.path().join("initially-absent"),
    ];
    std::fs::create_dir(&roots[0]).unwrap();
    // Dependency remains beside the watched source, never in a cache or
    // application directory. Shadow loading must preserve this lookup.
    std::fs::copy(
        fixtures.join("reload-helper.dll"),
        roots[0].join("reload-helper.image"),
    )
    .unwrap();
    let source = roots[0].join("example.reload.dll");
    let mut plugins = unsafe { victory_loader::plugins::load(&roots, 0, 0, [0; 32]) }.unwrap();
    assert_eq!(plugins.count(), 0);
    assert!(
        reload::enabled(),
        "caller must keep polling an initially empty folder"
    );

    let prepared = prepare(&std::fs::read(fixtures.join("reload_title.dll")).unwrap()).unwrap();
    let image_dir = temp.path().join("mapped");
    let image = victory_loader::load(&prepared, &image_dir).unwrap();
    let report = image
        .bind_imports(&Resolver, UnimplementedPolicy::Trap)
        .unwrap();
    assert!(report.missing.is_empty(), "{:?}", report.missing);
    assert_eq!(report.hle, 5, "four function imports and one data import");
    unsafe { image.attach() }.unwrap();
    let call: extern "system" fn(u32) -> u32 =
        unsafe { std::mem::transmute(image.export("CallValue").unwrap()) };
    let ordinal: extern "system" fn(u32) -> u32 =
        unsafe { std::mem::transmute(image.export("CallOrdinal").unwrap()) };
    let cached: extern "system" fn(u32) -> u32 =
        unsafe { std::mem::transmute(image.export("CallCachedValue").unwrap()) };
    let float: extern "system" fn(f64, f32, f64, f32, f64) -> f64 =
        unsafe { std::mem::transmute(image.export("CallFloat").unwrap()) };
    let many: extern "system" fn(u64, u64, u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(image.export("CallMany").unwrap()) };
    let data: extern "system" fn() -> *const u32 =
        unsafe { std::mem::transmute(image.export("GetDataAddress").unwrap()) };
    assert_eq!(call(7), 8);
    assert_eq!(ordinal(7), 8);
    assert_eq!(cached(7), 8);
    assert_eq!(data(), &raw const DATA, "data imports must remain data");
    let gate = reload::address(
        "test-reload.dll",
        "ProbeValue",
        baseline_value as *const () as usize,
    );
    assert_ne!(gate, baseline_value as *const () as usize);
    assert_eq!(
        reload::address(
            "test-reload.dll",
            "#4",
            baseline_value as *const () as usize
        ),
        gate
    );
    let unrelated_gate = reload::address(
        "test-reload.dll",
        "ProbeUnrelated",
        baseline_value as *const () as usize,
    );
    assert_ne!(
        unrelated_gate, gate,
        "equal baseline addresses do not declare aliases"
    );
    let unrelated: extern "system" fn(u32) -> u32 = unsafe { std::mem::transmute(unrelated_gate) };
    let direct: extern "system" fn(u32) -> u32 = unsafe { std::mem::transmute(gate) };

    // A normal dependency DLL is not itself a reload payload. Add it after
    // initial discovery to keep it out of the legacy plugin startup list.
    std::fs::rename(
        roots[0].join("reload-helper.image"),
        roots[0].join("reload-helper.dll"),
    )
    .unwrap();
    replace(&source, &fixtures, 1);
    // Query runs on a short-lived thread. Its retained host pointer must
    // remain valid when an override later resolves the baseline elsewhere.
    plugins = std::thread::spawn(move || {
        plugins.poll();
        plugins
    })
    .join()
    .unwrap();
    assert_eq!(plugins.count(), 1);
    assert_eq!(call(7), 107);
    assert_eq!(ordinal(7), 107);
    assert_eq!(unrelated(7), 8);
    assert_eq!(cached(7), 107);
    assert_eq!(float(1.0, 2.0, 3.0, 4.0, 5.5), 115.5);
    assert_eq!(many(1, 2, 3, 4, 5, 6), 121);
    assert_eq!(
        direct(0xf0000000),
        0xf0000001,
        "retained host table must remain valid after query thread exit"
    );
    unsafe { SetLastError(0x4567) };
    assert_eq!(direct(7), 107);
    assert_eq!(
        unsafe { GetLastError() },
        0x4567,
        "gateway preserves LastError"
    );

    let shadow = std::fs::read_dir(&roots[0])
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "image")
        })
        .unwrap();
    let wide: Vec<u16> = shadow.as_os_str().encode_wide().chain(Some(0)).collect();
    let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
    assert!(
        !module.is_null(),
        "nonstandard shadow extension must load as a native image"
    );
    let setter =
        unsafe { GetProcAddress(module, c"ReloadFixtureSetBlock".as_ptr().cast()) }.unwrap();
    let setter: extern "system" fn(*mut c_void, *mut c_void) =
        unsafe { std::mem::transmute(setter) };
    let entered = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let release = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    assert!(!entered.is_null() && !release.is_null());
    setter(entered, release);
    let old_call = std::thread::spawn(move || direct(9));
    assert_eq!(
        unsafe { WaitForSingleObject(entered, 10_000) },
        WAIT_OBJECT_0
    );
    // Overwriting succeeds because only the adjacent immutable shadow is mapped.
    replace(&source, &fixtures, 2);
    plugins.poll();
    assert_eq!(call(7), 207);
    assert_eq!(ordinal(7), 207);
    assert_eq!(unrelated(7), 8);
    assert_eq!(cached(7), 207);
    assert_eq!(float(1.0, 2.0, 3.0, 4.0, 5.5), 215.5);
    assert_eq!(many(1, 2, 3, 4, 5, 6), 221);
    assert_eq!(
        reload::address(
            "TEST-RELOAD.DLL",
            "ProbeValue",
            baseline_value as *const () as usize
        ),
        gate
    );
    unsafe { SetEvent(release) };
    assert_eq!(
        old_call.join().unwrap(),
        109,
        "in-flight old generation must finish"
    );
    setter(std::ptr::null_mut(), std::ptr::null_mut());
    unsafe {
        CloseHandle(entered);
        CloseHandle(release);
    }

    // Check rejection at publication itself, so a failed image load cannot
    // accidentally stand in for duplicate-alias or ownership validation.
    let rejection = |variant: u32, owner: &Path| {
        let path: Vec<u16> = fixtures
            .join(format!("payload-{variant}.dll"))
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let module = unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                windows_sys::Win32::System::LibraryLoader::LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        };
        assert!(!module.is_null(), "rejection fixture failed to load");
        // Query may retain host callbacks, so retain even rejected modules.
        unsafe { reload::publish(module as usize, owner) }
            .unwrap_err()
            .to_string()
    };
    assert!(rejection(3, &source).contains("duplicate payload override"));
    let other_owner = roots[0].join("alias-owner.reload.dll");
    for variant in [1, 2] {
        assert!(rejection(variant, &other_owner).contains("already owned"));
        assert_eq!(ordinal(7), 207);
        assert_eq!(unrelated(7), 8);
    }

    for variant in [3, 5, 6, 7, 8, 9] {
        replace(&source, &fixtures, variant);
        plugins.poll();
        assert_eq!(
            call(7),
            207,
            "invalid candidate {variant} replaced active code"
        );
        let before = std::fs::read_dir(&roots[0]).unwrap().count();
        plugins.poll();
        assert_eq!(
            std::fs::read_dir(&roots[0]).unwrap().count(),
            before,
            "identical rejected hash must not be loaded again"
        );
    }
    // A second source cannot steal the first source's canonical API ownership.
    let other = roots[0].join("other.reload.asi");
    replace(&other, &fixtures, 1);
    plugins.poll();
    assert_eq!(call(7), 207);
    assert_eq!(ordinal(7), 207);
    assert_eq!(unrelated(7), 8);
    std::fs::remove_file(&other).unwrap();
    // Transient malformed build output also preserves the active generation.
    std::fs::write(&source, b"not a PE image").unwrap();
    plugins.poll();
    assert_eq!(call(7), 207);
    assert_eq!(ordinal(7), 207);
    assert_eq!(unrelated(7), 8);

    // A valid AMD64 PE32+ image with IMAGE_FILE_DLL cleared must be rejected
    // before LoadLibrary can map it without initializing its import table.
    let mut executable = std::fs::read(fixtures.join("payload-2.dll")).unwrap();
    let pe_offset = u32::from_le_bytes(executable[0x3c..0x40].try_into().unwrap()) as usize;
    let characteristics = pe_offset + 4 + 18;
    let flags = u16::from_le_bytes(
        executable[characteristics..characteristics + 2]
            .try_into()
            .unwrap(),
    );
    assert_ne!(flags & 0x2000, 0, "fixture starts as a DLL");
    executable[characteristics..characteristics + 2]
        .copy_from_slice(&(flags & !0x2000).to_le_bytes());
    assert!(!victory_pe::ImageInfo::parse(&executable).unwrap().is_dll());
    let before = std::fs::read_dir(&roots[0]).unwrap().count();
    std::fs::write(&source, executable).unwrap();
    plugins.poll();
    assert_eq!(
        call(7),
        207,
        "executable candidate must retain active generation"
    );
    assert_eq!(
        std::fs::read_dir(&roots[0]).unwrap().count(),
        before,
        "executable candidate must not reach shadow loading"
    );

    replace(&source, &fixtures, 4);
    plugins.poll();
    assert_eq!(call(7), 8, "omitted override must restore baseline");
    assert_eq!(cached(7), 8);
    assert_eq!(ordinal(7), 8);
    assert_eq!(float(1.0, 2.0, 3.0, 4.0, 5.5), 15.5);
    assert_eq!(many(1, 2, 3, 4, 5, 6), 21);
    assert_eq!(data(), &raw const DATA);
    unsafe {
        image.detach();
        image.unload();
    }
}
