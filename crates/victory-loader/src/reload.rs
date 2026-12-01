//! Opt-in API payloads. Images, route tables and gateways have process lifetime.
//!
//! This is not an ASI unload protocol. A payload may publish code only through
//! its descriptor; initializers and callbacks must obey the public C contract.

use std::collections::HashSet;
use std::ffi::{OsString, c_void};
use std::io::Read;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Result, bail};
use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALGORITHM, CryptHashCertificate2};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const MAX_OVERRIDES: usize = 4096;
const MAX_NAME: usize = 256;
const GATE_SIZE: usize = 32;

/// One known function, supplied before the first title import is bound.
pub struct Api {
    pub dlls: &'static [&'static str],
    pub symbol: &'static str,
    /// Explicit aliases share this function's gate and ownership slot.
    pub aliases: &'static [&'static str],
    pub original: usize,
}

struct Route {
    api: Api,
    gate: usize,
}

/// A retained callable and the identity of the image that owns its code.
/// `publication` is this route's last update, not a consumer generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectedTarget {
    pub address: usize,
    pub publication: u64,
    pub image_id: [u8; 32],
    pub module_base: usize,
}

impl SelectedTarget {
    fn baseline(address: usize) -> Self {
        Self {
            address,
            publication: 0,
            image_id: [0; 32],
            module_base: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TargetIdentity {
    publication: u64,
    image_id: [u8; 32],
    module_base: usize,
}

struct Routing {
    targets: Vec<usize>,
    owners: Vec<Option<String>>,
    identities: Vec<TargetIdentity>,
    generation: u64,
}

struct Registry {
    routes: Vec<Route>,
    table: AtomicPtr<usize>,
    current: Mutex<Routing>,
}

static ENABLED: OnceLock<bool> = OnceLock::new();
static REGISTRY: OnceLock<&'static Registry> = OnceLock::new();

pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("VICTORY_PLUGIN_RELOAD").is_some_and(|v| v == "1"))
}

/// Initialize once, before any title code or import binding. Disabled mode
/// allocates no gateways and retains the original resolver behavior.
pub fn initialize(apis: Vec<Api>) -> Result<()> {
    if !enabled() || REGISTRY.get().is_some() {
        return Ok(());
    }
    let targets: Vec<_> = apis.iter().map(|api| api.original).collect();
    let count = targets.len();
    let initial = Box::leak(targets.clone().into_boxed_slice()).as_mut_ptr();
    let registry = Box::leak(Box::new(Registry {
        routes: apis.into_iter().map(|api| Route { api, gate: 0 }).collect(),
        table: AtomicPtr::new(initial),
        current: Mutex::new(Routing {
            targets,
            owners: vec![None; count],
            identities: vec![TargetIdentity::default(); count],
            generation: 0,
        }),
    }));
    let bytes = count
        .max(1)
        .checked_mul(GATE_SIZE)
        .ok_or_else(|| anyhow::anyhow!("too many API gates"))?;
    let base = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    } as *mut u8;
    if base.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let table_address = &registry.table as *const AtomicPtr<usize> as u64;
    for (index, route) in registry.routes.iter_mut().enumerate() {
        let offset = i32::try_from(index * std::mem::size_of::<usize>())?;
        let mut code = [0xcc; GATE_SIZE];
        // mov r11, &table; mov r11, [r11]; jmp qword ptr [r11 + index*8]
        // Only volatile R11 changes. No stack, vector, flags or LastError
        // changes. The aligned pointer load has acquire semantics on x64.
        code[..2].copy_from_slice(&[0x49, 0xbb]);
        code[2..10].copy_from_slice(&table_address.to_le_bytes());
        code[10..13].copy_from_slice(&[0x4d, 0x8b, 0x1b]);
        code[13..16].copy_from_slice(&[0x41, 0xff, 0xa3]);
        code[16..20].copy_from_slice(&offset.to_le_bytes());
        let at = unsafe { base.add(index * GATE_SIZE) };
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len()) };
        route.gate = at as usize;
    }
    let mut old = 0;
    if unsafe { VirtualProtect(base.cast(), bytes, PAGE_EXECUTE_READ, &mut old) } == 0
        || unsafe { FlushInstructionCache(GetCurrentProcess(), base.cast(), bytes) } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    REGISTRY
        .set(registry)
        .map_err(|_| anyhow::anyhow!("API reload registry initialized concurrently"))?;
    Ok(())
}

fn route_index(registry: &Registry, dll: &str, symbol: &str) -> Option<usize> {
    let dll = dll.to_ascii_lowercase();
    registry.routes.iter().position(|route| {
        (route.api.symbol == symbol || route.api.aliases.contains(&symbol))
            && route.api.dlls.iter().any(|pattern| {
                pattern
                    .strip_suffix('*')
                    .map_or(dll == *pattern, |prefix| dll.starts_with(prefix))
            })
    })
}

/// The same permanent gate is used by import binding and dynamic lookup.
/// Unknown exports (including data) retain their original address.
pub fn address(dll: &str, symbol: &str, original: usize) -> usize {
    REGISTRY
        .get()
        .and_then(|registry| {
            route_index(registry, dll, symbol).map(|index| &registry.routes[index])
        })
        .filter(|route| route.api.original == original)
        .map_or(original, |route| route.gate)
}

/// Copy the actual retained entry and its identity as one routing snapshot.
/// Callers may invoke `address` directly for an entire batch; later publication
/// cannot reclaim that entry or change the copied image attribution. The zero
/// identity denotes the resident baseline, including disabled/unbound routes.
pub fn selected(dll: &str, symbol: &str, original: usize) -> SelectedTarget {
    REGISTRY.get().map_or_else(
        || SelectedTarget::baseline(original),
        |registry| selected_from(registry, dll, symbol, original),
    )
}

fn selected_from(registry: &Registry, dll: &str, symbol: &str, original: usize) -> SelectedTarget {
    let Some(index) = route_index(registry, dll, symbol) else {
        return SelectedTarget::baseline(original);
    };
    if registry.routes[index].api.original != original {
        return SelectedTarget::baseline(original);
    }
    let current = registry
        .current
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let identity = current.identities[index];
    SelectedTarget {
        address: current.targets[index],
        publication: identity.publication,
        image_id: identity.image_id,
        module_base: identity.module_base,
    }
}

#[repr(C)]
struct HostV1 {
    size: u32,
    version: u32,
    resolve_original: unsafe extern "system" fn(*const u8, *const u8) -> *mut c_void,
}

// Payloads may retain the host table and invoke its callbacks after query,
// including after the publishing thread has exited.
static HOST_V1: HostV1 = HostV1 {
    size: std::mem::size_of::<HostV1>() as u32,
    version: 1,
    resolve_original,
};

#[repr(C)]
struct OverrideV1 {
    dll: *const u8,
    symbol: *const u8,
    replacement: *mut c_void,
}

#[repr(C)]
struct PluginV1 {
    size: u32,
    version: u32,
    override_count: usize,
    overrides: *const OverrideV1,
}

unsafe extern "system" fn resolve_original(dll: *const u8, symbol: *const u8) -> *mut c_void {
    let names = unsafe {
        read_name(dll, None).and_then(|dll| read_name(symbol, None).map(|symbol| (dll, symbol)))
    };
    let Ok((dll, symbol)) = names else {
        return std::ptr::null_mut();
    };
    REGISTRY
        .get()
        .and_then(|registry| {
            route_index(registry, &dll, &symbol)
                .map(|index| registry.routes[index].api.original as *mut c_void)
        })
        .unwrap_or(std::ptr::null_mut())
}

fn check_range(
    address: usize,
    length: usize,
    module: Option<usize>,
    executable: bool,
) -> Result<()> {
    if address == 0 || length == 0 {
        bail!("null or empty payload memory range")
    }
    let end = address
        .checked_add(length)
        .ok_or_else(|| anyhow::anyhow!("payload memory range overflow"))?;
    let mut at = address;
    while at < end {
        let mut info = MEMORY_BASIC_INFORMATION::default();
        if unsafe { VirtualQuery(at as *const c_void, &mut info, std::mem::size_of_val(&info)) }
            == 0
            || info.State != MEM_COMMIT
            || info.Protect & (PAGE_GUARD | PAGE_NOACCESS) != 0
            || module.is_some_and(|module| info.AllocationBase as usize != module)
            || (executable
                && info.Protect
                    & (PAGE_EXECUTE
                        | PAGE_EXECUTE_READ
                        | PAGE_EXECUTE_READWRITE
                        | PAGE_EXECUTE_WRITECOPY)
                    == 0)
        {
            bail!(
                "payload pointer is outside its committed {}image",
                if executable { "executable " } else { "" }
            )
        }
        let next = (info.BaseAddress as usize)
            .checked_add(info.RegionSize)
            .ok_or_else(|| anyhow::anyhow!("payload memory region overflow"))?;
        if next <= at {
            bail!("invalid payload memory region")
        }
        at = next.min(end);
    }
    Ok(())
}

unsafe fn read_name(pointer: *const u8, module: Option<usize>) -> Result<String> {
    let mut bytes = Vec::new();
    for offset in 0..MAX_NAME {
        let at = (pointer as usize)
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("payload string overflow"))?;
        check_range(at, 1, module, false)?;
        let byte = unsafe { (at as *const u8).read() };
        if byte == 0 {
            if bytes.is_empty() {
                bail!("empty payload API name")
            }
            return Ok(String::from_utf8(bytes)?);
        }
        bytes.push(byte);
    }
    bail!("payload API name exceeds {MAX_NAME} bytes")
}

fn sha256(bytes: &[u8]) -> Result<[u8; 32]> {
    let length = u32::try_from(bytes.len())?;
    let mut digest = [0; 32];
    let mut digest_length = digest.len() as u32;
    if unsafe {
        CryptHashCertificate2(
            BCRYPT_SHA256_ALGORITHM,
            0,
            std::ptr::null(),
            bytes.as_ptr(),
            length,
            digest.as_mut_ptr(),
            &mut digest_length,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    if digest_length != digest.len() as u32 {
        bail!("unexpected SHA256 digest length");
    }
    Ok(digest)
}

fn loaded_image_id(module: usize) -> Result<[u8; 32]> {
    let mut name = vec![0u16; 32_768];
    let length =
        unsafe { GetModuleFileNameW(module as _, name.as_mut_ptr(), name.len() as u32) } as usize;
    if length == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if length >= name.len() {
        bail!("loaded payload image path was truncated");
    }
    let path = OsString::from_wide(&name[..length]);
    // Read the retained image, never the mutable watched source. Excluding
    // write/delete sharing makes this read coherent while the handle is open.
    let mut image = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let mut bytes = Vec::new();
    image.read_to_end(&mut bytes)?;
    sha256(&bytes)
}

fn prepare_update(
    current: &Routing,
    routes: &[Route],
    owner: &str,
    replacements: &[(usize, usize)],
    image_id: [u8; 32],
    module_base: usize,
) -> Result<Routing> {
    for &(index, _) in replacements {
        if current.owners[index]
            .as_ref()
            .is_some_and(|previous| previous != owner)
        {
            bail!("API override is already owned by another payload")
        }
    }
    let generation = current
        .generation
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("API publication counter exhausted"))?;
    let mut targets = current.targets.clone();
    let mut owners = current.owners.clone();
    let mut identities = current.identities.clone();
    for (index, previous) in owners.iter_mut().enumerate() {
        if previous.as_deref() == Some(owner) {
            targets[index] = routes[index].api.original;
            identities[index] = TargetIdentity::default();
            *previous = None;
        }
    }
    for &(index, replacement) in replacements {
        targets[index] = replacement;
        owners[index] = Some(owner.to_owned());
        identities[index] = TargetIdentity {
            publication: generation,
            image_id,
            module_base,
        };
    }
    Ok(Routing {
        targets,
        owners,
        identities,
        generation,
    })
}

/// Validate without changing active routes, then publish the complete table.
/// The caller retains this module even if query or validation fails.
///
/// # Safety
/// `module` must be a trusted loaded API-only payload obeying the C contract.
/// Its recorded image path must still name the immutable input loaded by
/// Windows. The caller retains that image and its file until process exit.
pub unsafe fn publish(module: usize, source: &Path) -> Result<u64> {
    let registry = REGISTRY
        .get()
        .ok_or_else(|| anyhow::anyhow!("API reload registry is not initialized"))?;
    let query = unsafe { GetProcAddress(module as _, c"VictoryPluginQueryV1".as_ptr().cast()) }
        .ok_or_else(|| anyhow::anyhow!("missing VictoryPluginQueryV1 export"))?;
    check_range(query as usize, 1, Some(module), true)?;
    let query: unsafe extern "system" fn(*const HostV1, *mut PluginV1) -> i32 =
        unsafe { std::mem::transmute(query) };
    let mut plugin = PluginV1 {
        size: std::mem::size_of::<PluginV1>() as u32,
        version: 1,
        override_count: 0,
        overrides: std::ptr::null(),
    };
    let result = unsafe { query(&HOST_V1, &mut plugin) };
    if result != 0 {
        bail!("payload query returned {result}")
    }
    if plugin.size != std::mem::size_of::<PluginV1>() as u32
        || plugin.version != 1
        || plugin.override_count > MAX_OVERRIDES
    {
        bail!("unsupported payload descriptor size/version/count")
    }
    let mut replacements = Vec::with_capacity(plugin.override_count);
    let mut seen = HashSet::new();
    if plugin.override_count != 0 {
        check_range(
            plugin.overrides as usize,
            plugin.override_count * std::mem::size_of::<OverrideV1>(),
            Some(module),
            false,
        )?;
        if !(plugin.overrides as usize).is_multiple_of(std::mem::align_of::<OverrideV1>()) {
            bail!("unaligned payload override table")
        }
        for entry in unsafe { std::slice::from_raw_parts(plugin.overrides, plugin.override_count) }
        {
            let dll = unsafe { read_name(entry.dll, Some(module)) }?;
            let symbol = unsafe { read_name(entry.symbol, Some(module)) }?;
            let index = route_index(registry, &dll, &symbol).ok_or_else(|| {
                anyhow::anyhow!("unsupported function or data export {dll}!{symbol}")
            })?;
            if !seen.insert(index) {
                bail!("duplicate payload override {dll}!{symbol}")
            }
            check_range(entry.replacement as usize, 1, Some(module), true)?;
            replacements.push((index, entry.replacement as usize));
        }
    }
    let image_id = if replacements.is_empty() {
        [0; 32]
    } else {
        loaded_image_id(module)?
    };
    let owner = source.to_string_lossy().to_lowercase();
    let mut current = registry
        .current
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let updated = prepare_update(
        &current,
        &registry.routes,
        &owner,
        &replacements,
        image_id,
        module,
    )?;
    let published = Box::leak(updated.targets.clone().into_boxed_slice()).as_mut_ptr();
    // All tables and modules are retained: a thread that loaded the old
    // pointer can finish without a counter or reclamation race. Snapshot
    // readers take this same lock, so code and identity advance together.
    registry.table.store(published, Ordering::Release);
    *current = updated;
    Ok(current.generation)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> Registry {
        Registry {
            routes: vec![
                Route {
                    api: Api {
                        dlls: &["test.dll"],
                        symbol: "Named",
                        aliases: &["#4"],
                        original: 10,
                    },
                    gate: 100,
                },
                Route {
                    api: Api {
                        dlls: &["test.dll"],
                        symbol: "Other",
                        aliases: &[],
                        original: 20,
                    },
                    gate: 200,
                },
            ],
            table: AtomicPtr::new(std::ptr::null_mut()),
            current: Mutex::new(Routing {
                targets: vec![10, 20],
                owners: vec![None, None],
                identities: vec![TargetIdentity::default(); 2],
                generation: 0,
            }),
        }
    }

    fn update(
        registry: &Registry,
        owner: &str,
        replacements: &[(usize, usize)],
        id: u8,
    ) -> Result<u64> {
        let mut current = registry.current.lock().unwrap();
        *current = prepare_update(
            &current,
            &registry.routes,
            owner,
            replacements,
            [id; 32],
            usize::from(id) * 1000,
        )?;
        Ok(current.generation)
    }

    #[test]
    fn route_identity_survives_unrelated_publication_and_restores_baseline() {
        let registry = registry();
        assert_eq!(update(&registry, "a", &[(0, 101)], 1).unwrap(), 1);
        let first = selected_from(&registry, "test.dll", "Named", 10);
        assert_eq!(
            first,
            SelectedTarget {
                address: 101,
                publication: 1,
                image_id: [1; 32],
                module_base: 1000
            }
        );
        assert_eq!(first, selected_from(&registry, "TEST.DLL", "#4", 10));
        assert_eq!(update(&registry, "b", &[(1, 202)], 2).unwrap(), 2);
        assert_eq!(selected_from(&registry, "test.dll", "Named", 10), first);
        assert_eq!(update(&registry, "a", &[], 0).unwrap(), 3);
        assert_eq!(
            selected_from(&registry, "test.dll", "#4", 10),
            SelectedTarget::baseline(10)
        );
        assert_eq!(
            selected_from(&registry, "test.dll", "Other", 20),
            SelectedTarget {
                address: 202,
                publication: 2,
                image_id: [2; 32],
                module_base: 2000
            }
        );
        // A caller's copied snapshot remains attributed to the retained image.
        assert_eq!(first.address, 101);
        assert_eq!(first.image_id, [1; 32]);
    }

    #[test]
    fn owner_conflict_does_not_change_selected_code_or_identity() {
        let registry = registry();
        update(&registry, "a", &[(0, 101)], 1).unwrap();
        let first = selected_from(&registry, "test.dll", "#4", 10);
        assert!(update(&registry, "b", &[(0, 999)], 9).is_err());
        assert_eq!(selected_from(&registry, "test.dll", "Named", 10), first);
        assert_eq!(registry.current.lock().unwrap().generation, 1);
    }

    #[test]
    fn unknown_or_mismatched_routes_keep_the_callers_baseline() {
        let registry = registry();
        update(&registry, "a", &[(0, 101)], 1).unwrap();
        for (dll, symbol, original) in [
            ("missing.dll", "Named", 10),
            ("test.dll", "Missing", 10),
            ("test.dll", "#4", 99),
        ] {
            assert_eq!(
                selected_from(&registry, dll, symbol, original),
                SelectedTarget::baseline(original)
            );
        }
    }

    #[test]
    fn image_identity_uses_sha256() {
        assert_eq!(
            sha256(b"abc").unwrap(),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }
}
