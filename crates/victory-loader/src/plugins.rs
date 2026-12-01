//! Native Windows DLL/ASI plugins, loaded after title imports are bound.
//!
//! These modules deliberately retain their Windows loader references for
//! process lifetime. Even a failed initializer may have published callbacks.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LoadLibraryExW,
};

const MAX_STATUS: usize = 64 * 1024;
type Status = unsafe extern "system" fn(*mut u8, usize) -> usize;

/// Version 1 of victory-controls' native initialization ABI.
#[repr(C)]
struct ControlsContext {
    size: u32,
    version: u32,
    game_base: *mut c_void,
    game_size: usize,
    original_hash: [u8; 32],
    ini_path: *const u16,
}

struct Plugin {
    path: PathBuf,
    _module: usize,
    status: Option<Status>,
    previous_status: Option<String>,
}

/// Loaded native plugins. Dropping this collection does not unload them.
pub struct Plugins {
    entries: Vec<Plugin>,
    reload: Option<ReloadWatcher>,
}

impl Plugins {
    pub fn count(&self) -> usize {
        self.entries.len()
            + self.reload.as_ref().map_or(0, |watcher| {
                watcher
                    .sources
                    .values()
                    .filter(|source| source.active)
                    .count()
            })
    }

    /// Read plugin status at the caller's slow cadence, logging only changes.
    pub fn poll(&mut self) {
        if let Some(watcher) = &mut self.reload {
            watcher.poll();
        }
        for plugin in &mut self.entries {
            let Some(status) = plugin.status else {
                continue;
            };
            // SAFETY: export belongs to a retained native module and follows
            // the controls status ABI selected by its named export.
            let current = unsafe { read_status(status) }
                .unwrap_or_else(|error| format!("status unavailable: {error:#}"));
            if plugin.previous_status.as_ref() != Some(&current) {
                tracing::info!(path = %plugin.path.display(), status = %current, "native plugin status");
                plugin.previous_status = Some(current);
            }
        }
    }
}

/// Load direct .dll and .asi children of the supplied folders in stable order.
/// Native plugin loading resolves ordinary Windows imports and executes DllMain.
/// Missing folders are ignored; discovery/load/initializer errors stop startup.
///
/// # Safety
/// The caller must trust every plugin in these folders. Title imports must be
/// bound, game base/size/hash must identify the mapped title, and no title code
/// may have started. Initialization exports can install game-specific hooks.
pub unsafe fn load(
    roots: &[PathBuf],
    game_base: usize,
    game_size: usize,
    original_hash: [u8; 32],
) -> Result<Plugins> {
    let paths = discover(roots)?;
    let mut plugins = Plugins {
        entries: Vec::new(),
        reload: crate::reload::enabled().then(|| ReloadWatcher {
            roots: roots.to_vec(),
            sources: HashMap::new(),
            modules: Vec::new(),
            discovery_error: None,
            serial: 0,
        }),
    };
    let context = ControlsContext {
        size: std::mem::size_of::<ControlsContext>() as u32,
        version: 1,
        game_base: game_base as *mut c_void,
        game_size,
        original_hash,
        ini_path: std::ptr::null(),
    };
    for path in paths {
        // Classify before LoadLibrary: the original build output must never
        // be mapped for opted-in payloads, including their first generation.
        if plugins.reload.is_some() && is_reload_payload(&path) {
            continue;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: absolute, NUL-terminated path; native host DLLs are intended
        // to execute their normal imports and initialization here.
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        if module.is_null() {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("loading native plugin {}", path.display()));
        }
        tracing::info!(path = %path.display(), "native plugin loaded");
        // SAFETY: module is retained for process lifetime; export signatures
        // are defined by the named plugin protocols.
        let controls =
            unsafe { GetProcAddress(module, c"VictoryControlsInitialize".as_ptr().cast()) };
        let status = unsafe { GetProcAddress(module, c"VictoryControlsGetStatus".as_ptr().cast()) }
            .map(|address| unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, Status>(address)
            });
        let mut entry = Plugin {
            path,
            _module: module as usize,
            status,
            previous_status: None,
        };
        if let Some(address) = controls {
            let initialize: unsafe extern "system" fn(*const ControlsContext) -> i32 =
                unsafe { std::mem::transmute(address) };
            // SAFETY: context is readable for the call and contains the
            // identity supplied by the owner of the mapped title.
            let result = unsafe { initialize(&context) };
            if result != 0 {
                let detail = match status {
                    Some(status) => unsafe { read_status(status) }
                        .unwrap_or_else(|error| format!("status unavailable: {error:#}")),
                    None => "no status export".to_owned(),
                };
                tracing::error!(path = %entry.path.display(), result, status = %detail, "native plugin initialization failed");
                bail!(
                    "initializing native plugin {} returned {result}: {detail}",
                    entry.path.display()
                );
            }
            tracing::info!(path = %entry.path.display(), protocol = "victory-controls-v1", "native plugin initialized");
        } else if let Some(address) =
            unsafe { GetProcAddress(module, c"InitializeASI".as_ptr().cast()) }
        {
            // The common ASI protocol exports extern C void InitializeASI().
            // On Win64 the ordinary C and system conventions are identical.
            let initialize: unsafe extern "system" fn() = unsafe { std::mem::transmute(address) };
            unsafe { initialize() };
            tracing::info!(path = %entry.path.display(), protocol = "InitializeASI", "native plugin initialized");
        }
        if let Some(status) = entry.status {
            let current = unsafe { read_status(status) }
                .unwrap_or_else(|error| format!("status unavailable: {error:#}"));
            tracing::info!(path = %entry.path.display(), status = %current, "native plugin status");
            entry.previous_status = Some(current);
        }
        plugins.entries.push(entry);
    }
    if let Some(watcher) = &mut plugins.reload {
        watcher.poll();
    }
    Ok(plugins)
}

#[derive(Default)]
struct ReloadSource {
    attempted_hash: Option<blake3::Hash>,
    error: Option<String>,
    active: bool,
}

struct ReloadWatcher {
    roots: Vec<PathBuf>,
    sources: HashMap<PathBuf, ReloadSource>,
    // A normal LoadLibrary reference is intentionally never released, even
    // for a failed candidate. Native initialization cannot be rolled back.
    modules: Vec<usize>,
    discovery_error: Option<String>,
    serial: u64,
}

fn is_reload_payload(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name.ends_with(".reload.dll") || name.ends_with(".reload.asi")
        })
}

impl ReloadWatcher {
    fn poll(&mut self) {
        let paths = match discover(&self.roots) {
            Ok(paths) => {
                self.discovery_error = None;
                paths
            }
            Err(error) => {
                let error = format!("{error:#}");
                if self.discovery_error.as_ref() != Some(&error) {
                    tracing::warn!(%error, "API payload discovery failed; active generation retained");
                    self.discovery_error = Some(error);
                }
                return;
            }
        };
        for path in paths.into_iter().filter(|path| is_reload_payload(path)) {
            let result = self.refresh(&path);
            let source = self.sources.entry(path.clone()).or_default();
            match result {
                Ok(Some((generation, hash))) => {
                    source.active = true;
                    source.error = None;
                    tracing::info!(path = %path.display(), %hash, generation, "API payload generation published");
                }
                Ok(None) => {}
                Err(error) => {
                    let error = format!("{error:#}");
                    if source.error.as_ref() != Some(&error) {
                        tracing::warn!(path = %path.display(), %error, "API payload rejected; active generation retained");
                        source.error = Some(error);
                    }
                }
            }
        }
    }

    fn refresh(&mut self, path: &Path) -> Result<Option<(u64, blake3::Hash)>> {
        const MAX_IMAGE: u64 = 128 * 1024 * 1024;
        // Sharing reads/deletes but not writes prevents accepting an image
        // while the linker has it open for writing. Atomic build renames are
        // allowed; this handle still gives one coherent old/new snapshot.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 4)
            .open(path)
            .with_context(|| format!("opening payload snapshot {}", path.display()))?;
        let mut bytes = Vec::new();
        file.take(MAX_IMAGE + 1).read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_IMAGE {
            bail!("payload image is empty or exceeds {MAX_IMAGE} bytes");
        }
        let hash = blake3::hash(&bytes);
        let source = self.sources.entry(path.to_owned()).or_default();
        if source.attempted_hash == Some(hash) {
            return Ok(None);
        }
        // Windows also maps EXEs through LoadLibrary, but leaves their
        // imports uninitialized. Calling a query export from one can crash.
        // The PE parser validates AMD64/PE32+ before any native initialization.
        match victory_pe::ImageInfo::parse(&bytes) {
            Ok(image) if image.is_dll() => {}
            Ok(_) => {
                source.attempted_hash = Some(hash);
                bail!("API payload must be a DLL, not an executable image");
            }
            Err(error) => {
                source.attempted_hash = Some(hash);
                return Err(error).context("validating API payload as AMD64 PE32+");
            }
        }
        self.serial += 1;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        // An adjacent file preserves LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR without
        // changing process-wide search directories. Its .image extension is
        // excluded from DLL/ASI discovery and can be removed after exit.
        let shadow = path.with_file_name(format!(
            ".victory-reload-{}-{stamp}-{}.image",
            std::process::id(),
            self.serial
        ));
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&shadow)?;
        output.write_all(&bytes)?;
        drop(output);
        self.sources
            .get_mut(path)
            .expect("source registered above")
            .attempted_hash = Some(hash);
        let wide: Vec<u16> = shadow.as_os_str().encode_wide().chain(Some(0)).collect();
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        if module.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("loading API payload shadow image");
        }
        self.modules.push(module as usize);
        let generation = unsafe { crate::reload::publish(module as usize, path) }?;
        Ok(Some((generation, hash)))
    }
}

fn discover(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let directory = match std::fs::read_dir(root) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("reading plugin folder {}", root.display()));
            }
        };
        let mut entries = directory.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name().to_string_lossy().to_lowercase());
        for entry in entries {
            if !entry.file_type()?.is_file() || !is_plugin(&entry.path()) {
                continue;
            }
            let path = entry
                .path()
                .canonicalize()
                .with_context(|| format!("resolving plugin {}", entry.path().display()))?;
            let key = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .context("plugin path is not valid Unicode")?
                .to_lowercase();
            if seen.insert(key) {
                paths.push(path);
            }
        }
    }
    Ok(paths)
}

fn is_plugin(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("dll") || extension.eq_ignore_ascii_case("asi")
        })
}

unsafe fn read_status(status: Status) -> Result<String> {
    // Query once and allow one bounded retry if the status grew concurrently.
    let needed = unsafe { status(std::ptr::null_mut(), 0) };
    if !(1..=MAX_STATUS).contains(&needed) {
        bail!("status size {needed} is outside 1..={MAX_STATUS}");
    }
    let mut bytes = vec![0xff; needed];
    let mut returned = unsafe { status(bytes.as_mut_ptr(), bytes.len()) };
    if returned > bytes.len() {
        if returned > MAX_STATUS {
            bail!("status grew beyond {MAX_STATUS} bytes");
        }
        bytes.resize(returned, 0xff);
        bytes.fill(0xff);
        returned = unsafe { status(bytes.as_mut_ptr(), bytes.len()) };
    }
    if returned == 0 || returned > bytes.len() {
        bail!("status size changed during bounded read");
    }
    let end = bytes[..returned]
        .iter()
        .position(|&byte| byte == 0)
        .context("status was not NUL terminated")?;
    Ok(std::str::from_utf8(&bytes[..end])
        .context("status was not UTF-8")?
        .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_is_sorted_nonrecursive_and_deduplicated() {
        let temp = tempfile::tempdir().unwrap();
        let plugins = temp.path().join("plugins");
        let asi = temp.path().join("asi");
        std::fs::create_dir_all(plugins.join("nested")).unwrap();
        std::fs::create_dir_all(&asi).unwrap();
        for name in ["Z.DLL", "a.ASI", "readme.txt"] {
            std::fs::write(plugins.join(name), "fixture").unwrap();
        }
        std::fs::write(plugins.join("nested/ignored.dll"), "fixture").unwrap();
        std::fs::write(asi.join("b.dll"), "fixture").unwrap();
        let found = discover(&[plugins.clone(), asi, plugins, temp.path().join("absent")]).unwrap();
        let names: Vec<_> = found
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.ASI", "Z.DLL", "b.dll"]);
    }

    #[test]
    fn folder_read_errors_are_not_silently_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("not-a-folder");
        std::fs::write(&file, "fixture").unwrap();
        assert!(discover(&[file]).is_err());
    }

    #[test]
    fn controls_context_matches_win64_header() {
        assert_eq!(std::mem::size_of::<ControlsContext>(), 64);
        assert_eq!(std::mem::offset_of!(ControlsContext, game_base), 8);
        assert_eq!(std::mem::offset_of!(ControlsContext, game_size), 16);
        assert_eq!(std::mem::offset_of!(ControlsContext, original_hash), 24);
        assert_eq!(std::mem::offset_of!(ControlsContext, ini_path), 56);
    }
}
