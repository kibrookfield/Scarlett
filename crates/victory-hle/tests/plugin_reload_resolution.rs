//! Isolated Windows process test: all supported resolver paths must return one stable gate.
#![cfg(windows)]

use victory_hle::modules::kernel::{GetProcAddress, LoadLibraryA};
use victory_hle::{ExportKind, HleResolver, HostPolicy};
use victory_loader::{ImportResolver, Resolution};
use victory_pe::ImportSymbol;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

fn resolve(resolver: &HleResolver, dll: &str, name: &str) -> usize {
    match resolver.resolve(
        dll,
        &ImportSymbol::Name {
            hint: 0,
            name: name.into(),
        },
    ) {
        Resolution::Found { address, .. } => address,
        Resolution::Missing => panic!("missing {dll}!{name}"),
    }
}

#[test]
fn static_dynamic_host_and_data_resolution_share_the_intended_addresses() {
    unsafe {
        std::env::set_var("VICTORY_PLUGIN_RELOAD", "1");
        std::env::set_var("VICTORY_SOFT_VIEWS", "1");
    }
    victory_hle::initialize_plugin_reload().unwrap();
    let resolver = HleResolver::new(HostPolicy::default());
    let raw = |dll: &str, name: &str| {
        victory_hle::registry()
            .iter()
            .filter(|module| module.serves(dll))
            .flat_map(|module| &module.exports)
            .find(|export| export.name == name)
            .unwrap()
            .address
    };
    let gate = resolve(&resolver, "xgameruntime.dll", "XGameRuntimeInitialize");
    assert_ne!(gate, raw("xgameruntime.dll", "XGameRuntimeInitialize"));
    let pseudo = LoadLibraryA(c"xgameruntime.dll".as_ptr().cast());
    assert!(!pseudo.is_null());
    assert_eq!(
        GetProcAddress(pseudo, c"XGameRuntimeInitialize".as_ptr().cast()) as usize,
        gate
    );
    // A later resolver, as used by LateDlls::load, shares the same registry.
    assert_eq!(
        resolve(
            &HleResolver::default(),
            "XGAMERUNTIME.DLL",
            "XGameRuntimeInitialize"
        ),
        gate
    );

    let wide: Vec<u16> = "kernel32.dll".encode_utf16().chain(Some(0)).collect();
    let kernel = unsafe { GetModuleHandleW(wide.as_ptr()) };
    let file_gate = resolve(&resolver, "kernel32.dll", "CreateFileW");
    assert_ne!(file_gate, raw("kernel32.dll", "CreateFileW"));
    assert_eq!(
        GetProcAddress(kernel, c"CreateFileW".as_ptr().cast()) as usize,
        file_gate
    );

    for name in ["VirtualQuery", "VirtualProtect", "VirtualFree"] {
        let memory_gate = resolve(&resolver, "kernel32.dll", name);
        assert_ne!(memory_gate, raw("kernel32.dll", name));
        assert_eq!(memory_gate, resolve(&resolver, "xmem.dll", name));
        assert_eq!(
            memory_gate,
            resolve(&resolver, "api-ms-win-core-memory-l1-1-0.dll", name)
        );
        let symbol = std::ffi::CString::new(name).unwrap();
        assert_eq!(
            GetProcAddress(kernel, symbol.as_ptr().cast()) as usize,
            memory_gate
        );
        let xmem = LoadLibraryA(c"xmem.dll".as_ptr().cast());
        assert_eq!(
            GetProcAddress(xmem, symbol.as_ptr().cast()) as usize,
            memory_gate
        );
    }

    let winsock = unsafe {
        windows_sys::Win32::System::LibraryLoader::LoadLibraryA(c"ws2_32.dll".as_ptr().cast())
    };
    assert!(!winsock.is_null());
    for (name, ordinal) in [
        ("bind", 2u16),
        ("connect", 4),
        ("sendto", 20),
        ("gethostbyaddr", 51),
        ("gethostbyname", 52),
        ("WSAAsyncGetHostByAddr", 102),
        ("WSAAsyncGetHostByName", 103),
    ] {
        let named_gate = resolve(&resolver, "ws2_32.dll", name);
        let Resolution::Found {
            address: ordinal_gate,
            ..
        } = resolver.resolve("ws2_32.dll", &ImportSymbol::Ordinal(ordinal))
        else {
            panic!("missing ordinal {ordinal}")
        };
        assert_eq!(named_gate, ordinal_gate, "{name} ordinal {ordinal}");
        assert_ne!(named_gate, raw("ws2_32.dll", name));
        let symbol = std::ffi::CString::new(name).unwrap();
        assert_eq!(
            GetProcAddress(winsock, symbol.as_ptr().cast()) as usize,
            named_gate
        );
        assert_eq!(
            GetProcAddress(winsock, ordinal as usize as *const u8) as usize,
            named_gate
        );
    }
    unsafe {
        windows_sys::Win32::Foundation::FreeLibrary(winsock);
    }

    let data = resolve(&resolver, "d3d12_xs.dll", "IID_ID3D12Device");
    assert_eq!(data, raw("d3d12_xs.dll", "IID_ID3D12Device"));
    let module = victory_hle::registry()
        .iter()
        .find(|module| module.serves("d3d12_xs.dll"))
        .unwrap();
    assert_eq!(
        module
            .exports
            .iter()
            .find(|export| export.name == "IID_ID3D12Device")
            .unwrap()
            .kind,
        ExportKind::Data
    );
    let d3d = LoadLibraryA(c"d3d12_xs.dll".as_ptr().cast());
    assert_eq!(
        GetProcAddress(d3d, c"IID_ID3D12Device".as_ptr().cast()) as usize,
        data
    );
}
