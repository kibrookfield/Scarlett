//! The table of everything we implement.

use std::sync::LazyLock;

use crate::modules;

/// One function we implement, under the name the title imports (`#n` for an
/// ordinal).
#[derive(Debug, Clone, Copy)]
pub struct HleExport {
    pub name: &'static str,
    /// Explicit spellings of this same export, including known ordinals.
    pub aliases: &'static [&'static str],
    pub address: usize,
    pub kind: ExportKind,
}

impl HleExport {
    pub(crate) fn matches(&self, name: &str) -> bool {
        self.name == name || self.aliases.contains(&name)
    }
}

/// Data exports must never be wrapped in executable dispatch gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    Function,
    Data,
}

/// A group of implementations and the DLL names they answer for.
#[derive(Debug)]
pub struct HleModule {
    /// Human-readable name, e.g. "kernel".
    pub name: &'static str,
    /// Lower-case DLL names served. A trailing `*` matches a prefix, which
    /// covers versioned API sets (`api-ms-win-core-libraryloader-l1-2-0.dll`).
    pub dlls: &'static [&'static str],
    pub exports: Vec<HleExport>,
}

impl HleModule {
    pub fn serves(&self, dll: &str) -> bool {
        let dll = dll.to_ascii_lowercase();
        self.dlls
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => dll.starts_with(prefix),
                None => dll == *pattern,
            })
    }
}

/// Declares an export whose Rust name equals the imported name.
#[macro_export]
macro_rules! hle_export {
    ($f:ident) => {
        $crate::hle_export!($f, [])
    };
    ($f:ident, [$($alias:literal),* $(,)?]) => {
        $crate::HleExport {
            name: stringify!($f),
            aliases: &[$($alias),*],
            address: $f as *const () as usize,
            kind: $crate::ExportKind::Function,
        }
    };
}

static REGISTRY: LazyLock<Vec<HleModule>> = LazyLock::new(modules::all);

/// All modules we implement.
pub fn registry() -> &'static [HleModule] {
    &REGISTRY
}

pub(crate) fn lookup(dll: &str, name: &str) -> Option<usize> {
    registry()
        .iter()
        .filter(|m| m.serves(dll))
        .flat_map(|m| m.exports.iter())
        .find(|e| e.matches(name))
        .map(|e| export_address(dll, e))
}

pub(crate) fn export_address(dll: &str, export: &HleExport) -> usize {
    #[cfg(windows)]
    if export.kind == ExportKind::Function {
        return victory_loader::reload::address(dll, export.name, export.address);
    }
    #[cfg(not(windows))]
    let _ = dll;
    export.address
}

#[cfg(windows)]
pub fn initialize_plugin_reload() -> Result<(), String> {
    // Module construction initializes the optional resident observer. Its
    // consumer must start only after the processing adapter is installed.
    let modules = registry();
    if victory_loader::reload::enabled() {
        let mut apis: Vec<_> = modules
            .iter()
            .flat_map(|module| {
                module
                    .exports
                    .iter()
                    .filter(|export| export.kind == ExportKind::Function)
                    .map(|export| victory_loader::reload::Api {
                        dlls: module.dlls,
                        symbol: export.name,
                        aliases: export.aliases,
                        original: export.address,
                    })
            })
            .collect();
        apis.push(crate::observer_processing::api());
        victory_loader::reload::initialize(apis).map_err(|error| format!("{error:#}"))?;
    }
    crate::observer_processing::install_and_start()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_names_are_unique_per_dll_pattern() {
        for module in registry() {
            let mut names: Vec<_> = module
                .exports
                .iter()
                .flat_map(|e| std::iter::once(e.name).chain(e.aliases.iter().copied()))
                .collect();
            names.sort_unstable();
            let before = names.len();
            names.dedup();
            assert_eq!(
                before,
                names.len(),
                "duplicate export in module {}",
                module.name
            );
        }
    }

    #[test]
    fn api_set_prefix_matching() {
        let m = HleModule {
            name: "t",
            dlls: &["api-ms-win-core-libraryloader-*"],
            exports: vec![],
        };
        assert!(m.serves("API-MS-WIN-CORE-LIBRARYLOADER-L1-2-0.dll"));
        assert!(!m.serves("api-ms-win-core-file-l1-1-0.dll"));
    }
}
