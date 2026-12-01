use std::sync::{Arc, Mutex, TryLockError};

pub const THREAD_LIMIT: usize = 6;
pub const FRAME_LIMIT: usize = 6;
pub const PAGE_HOLD_MS: u64 = 4500;
const LABEL_LIMIT: usize = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase { Onset, Growth, Recovery, Manual }

impl Phase {
    fn index(self) -> usize { match self { Self::Onset => 0, Self::Growth => 1, Self::Recovery | Self::Manual => 2 } }
    pub fn label(self) -> &'static str { match self { Self::Onset => "ONSET", Self::Growth => "GROWTH", Self::Recovery => "RECOVERY", Self::Manual => "MANUAL" } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role { Main, Render, Worker, Streaming, Input, Relay, Window, Other, Unknown }

impl Role {
    pub fn label(self) -> &'static str {
        match self { Self::Main => "MAIN", Self::Render => "RENDER/SUBMIT", Self::Worker => "RECORDING", Self::Streaming => "STREAMING", Self::Input => "INPUT", Self::Relay => "RELAY", Self::Window => "WINDOW", Self::Other => "OTHER", Self::Unknown => "UNKNOWN" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleEvidence { CapturedName, SourceMapping, Inferred, Unknown }

impl RoleEvidence {
    pub fn label(self) -> &'static str { match self { Self::CapturedName => "CAPTURED NAME", Self::SourceMapping => "SOURCE MAPPING", Self::Inferred => "INFERRED", Self::Unknown => "UNKNOWN" } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence { SampledStack, SnapshotStack, UnwindPartial, Unavailable }

impl Evidence {
    pub fn label(self) -> &'static str { match self { Self::SampledStack => "SAMPLED STACK", Self::SnapshotStack => "SNAPSHOT STACK", Self::UnwindPartial => "PARTIAL UNWIND", Self::Unavailable => "UNAVAILABLE" } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status { Complete, Partial, Missing, Unsupported, Lost }

impl Status {
    pub fn label(self) -> &'static str { match self { Self::Complete => "COMPLETE", Self::Partial => "PARTIAL", Self::Missing => "MISSING", Self::Unsupported => "UNSUPPORTED", Self::Lost => "LOST" } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind { GameRva, NativeSymbol, NativeMissingSymbol, Unavailable }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    kind: FrameKind,
    label: String,
}

impl Frame {
    pub fn game(module: &str, rva: u64) -> Self {
        let Ok(rva) = u32::try_from(rva) else { return Self::unavailable(); };
        Self { kind: FrameKind::GameRva, label: format!("{}+0x{rva:08x}", module_basename(module)) }
    }

    pub fn native(module: &str, rva: u64, cached_symbol: Option<&str>, symbol_offset: u64) -> Self {
        Self::native_with_source(module, rva, cached_symbol, symbol_offset, None, None)
    }

    pub fn native_with_source(module: &str, rva: u64, cached_symbol: Option<&str>, symbol_offset: u64, source_file: Option<&str>, source_line: Option<u32>) -> Self {
        let Ok(rva) = u32::try_from(rva) else { return Self::unavailable(); };
        let module = module_basename(module);
        match cached_symbol.and_then(safe_symbol) {
            Some(symbol) => {
                let offset = if symbol_offset == 0 { String::new() } else { format!("+0x{symbol_offset:x}") };
                let source = source_location(source_file, source_line).map(|location| format!(" ({location})")).unwrap_or_default();
                Self { kind: FrameKind::NativeSymbol, label: format!("{symbol}{offset}{source} in {module}") }
            }
            None => Self { kind: FrameKind::NativeMissingSymbol, label: format!("{module}+0x{rva:08x} [NO SYMBOL]") },
        }
    }

    pub fn unavailable() -> Self { Self { kind: FrameKind::Unavailable, label: "STACK UNAVAILABLE".to_owned() } }
    pub fn label(&self) -> &str { &self.label }
    pub fn kind(&self) -> FrameKind { self.kind }
}

fn source_location(file: Option<&str>, line: Option<u32>) -> Option<String> {
    let line = line.filter(|line| *line > 0)?;
    let basename = file?.rsplit(['/', '\\']).next()?;
    if basename.is_empty() || basename == "." || basename == ".." || !basename.is_ascii()
        || basename.bytes().any(|b| !b.is_ascii_alphanumeric() && !b"._-".contains(&b))
        || contains_address_literal(basename) {
        return None;
    }
    let basename: String = basename.chars().take(64).collect();
    Some(format!("{basename}:{line}"))
}

fn module_basename(module: &str) -> String {
    let basename = module.rsplit(['/', '\\']).next().unwrap_or_default();
    let clean: String = basename.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).take(48).collect();
    if clean.is_empty() || clean == "." || clean == ".." { "UNKNOWN-MODULE".to_owned() } else { clean }
}

fn safe_symbol(symbol: &str) -> Option<String> {
    if symbol.is_empty() || !symbol.is_ascii() || symbol.bytes().any(|b| b.is_ascii_control() || b == b'\\')
        || symbol.replace("operator/", "").contains('/') || contains_address_literal(symbol)
        || symbol.replace("::", "").contains(':') {
        return None;
    }
    let clean: String = symbol.chars().filter(|c| c.is_ascii_alphanumeric() || "_:<>~?@()[], .='+-*&|!%/{}#$;".contains(*c)).take(LABEL_LIMIT).collect();
    if clean.trim().is_empty() { None } else { Some(clean) }
}

fn contains_address_literal(symbol: &str) -> bool {
    let bytes = symbol.as_bytes();
    for index in 0..bytes.len().saturating_sub(2) {
        if bytes[index] != b'0' || !matches!(bytes[index + 1], b'x' | b'X')
            || index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_') {
            continue;
        }
        let digits = bytes[index + 2..].iter().take_while(|b| b.is_ascii_hexdigit()).count();
        if digits >= 6 { return true; }
    }
    false
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pub tid: u32,
    pub sample_qpc: Option<u64>,
    pub captured_at_utc: Option<String>,
    pub role: Role,
    pub role_evidence: RoleEvidence,
    pub evidence: Evidence,
    pub status: Status,
    frames: Vec<Frame>,
}

impl Thread {
    pub fn new(tid: u32, sample_qpc: Option<u64>, role: Role, role_evidence: RoleEvidence, evidence: Evidence, status: Status, frames: impl IntoIterator<Item = Frame>) -> Self {
        Self { tid, sample_qpc, captured_at_utc: None, role, role_evidence, evidence, status, frames: frames.into_iter().take(FRAME_LIMIT).collect() }
    }
    pub fn with_captured_at_utc(mut self, value: Option<&str>) -> Self {
        self.captured_at_utc = value.filter(|value| !value.is_empty() && value.len() <= 40
            && value.bytes().all(|b| b.is_ascii_digit() || b"-:+.TZtz".contains(&b))).map(str::to_owned);
        self
    }
    pub fn frames(&self) -> &[Frame] { &self.frames }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub hitch_id: u64,
    pub phase: Phase,
    pub sample_qpc: Option<u64>,
    pub qpc_frequency: Option<u64>,
    threads: Vec<Thread>,
}

impl Page {
    pub fn new(hitch_id: u64, phase: Phase, sample_qpc: Option<u64>, qpc_frequency: Option<u64>, threads: impl IntoIterator<Item = Thread>) -> Self {
        Self { hitch_id, phase, sample_qpc, qpc_frequency, threads: threads.into_iter().take(THREAD_LIMIT).collect() }
    }
    pub fn threads(&self) -> &[Thread] { &self.threads }
}

#[derive(Default)]
pub struct Replay {
    newest_hitch: Option<u64>,
    pending: [Option<Arc<Page>>; 3],
    served: u8,
    active: Option<(Arc<Page>, u64)>,
}

impl Replay {
    pub const fn new() -> Self { Self { newest_hitch: None, pending: [None, None, None], served: 0, active: None } }

    pub fn publish(&mut self, hitch_id: u64, pages: impl IntoIterator<Item = Page>) -> bool {
        if self.newest_hitch.is_some_and(|id| hitch_id < id) { return false; }
        let mut incoming: [Option<Arc<Page>>; 3] = [None, None, None];
        for page in pages.into_iter().take(3) {
            if page.hitch_id == hitch_id {
                let index = page.phase.index();
                incoming[index] = Some(Arc::new(page));
            }
        }
        if incoming.iter().all(Option::is_none) { return false; }
        if self.newest_hitch != Some(hitch_id) {
            self.pending = [None, None, None];
            self.served = 0;
            self.newest_hitch = Some(hitch_id);
        }
        let mut accepted = false;
        for (index, page) in incoming.into_iter().enumerate() {
            if self.served & (1 << index) == 0 && page.is_some() {
                self.pending[index] = page;
                accepted = true;
            }
        }
        accepted
    }

    pub fn current(&mut self, now_ms: u64) -> Option<Arc<Page>> {
        if let Some((page, began)) = &self.active {
            if now_ms.checked_sub(*began).is_none_or(|elapsed| elapsed < PAGE_HOLD_MS) { return Some(Arc::clone(page)); }
        }
        self.active = None;
        for index in 0..self.pending.len() {
            if let Some(page) = self.pending[index].take() {
                self.served |= (1 << (index + 1)) - 1;
                self.active = Some((Arc::clone(&page), now_ms));
                return Some(page);
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessError { Busy, Poisoned }

fn shared() -> &'static Mutex<Replay> {
    static REPLAY: Mutex<Replay> = Mutex::new(Replay::new());
    &REPLAY
}

pub fn publish(hitch_id: u64, pages: impl IntoIterator<Item = Page>) -> Result<bool, AccessError> {
    match shared().try_lock() {
        Ok(mut replay) => Ok(replay.publish(hitch_id, pages)),
        Err(TryLockError::WouldBlock) => Err(AccessError::Busy),
        Err(TryLockError::Poisoned(_)) => Err(AccessError::Poisoned),
    }
}

pub fn current(now_ms: u64) -> Result<Option<Arc<Page>>, AccessError> {
    match shared().try_lock() {
        Ok(mut replay) => Ok(replay.current(now_ms)),
        Err(TryLockError::WouldBlock) => Err(AccessError::Busy),
        Err(TryLockError::Poisoned(_)) => Err(AccessError::Poisoned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(hitch: u64, phase: Phase) -> Page { Page::new(hitch, phase, Some(123), Some(1000), []) }

    #[test]
    fn pages_hold_and_order_without_catching_up() {
        let mut replay = Replay::new();
        replay.publish(1, [page(1, Phase::Recovery), page(1, Phase::Onset), page(1, Phase::Growth)]);
        assert_eq!(replay.current(100).unwrap().phase, Phase::Onset);
        assert_eq!(replay.current(4599).unwrap().phase, Phase::Onset);
        assert_eq!(replay.current(4600).unwrap().phase, Phase::Growth);
        assert_eq!(replay.current(100_000).unwrap().phase, Phase::Recovery);
        assert_eq!(replay.current(104_499).unwrap().phase, Phase::Recovery);
        assert!(replay.current(104_500).is_none());
    }

    #[test]
    fn new_hitch_preserves_current_full_hold_and_drops_old_queue() {
        let mut replay = Replay::new();
        replay.publish(1, [page(1, Phase::Onset), page(1, Phase::Growth)]);
        let current = replay.current(0).unwrap();
        replay.publish(2, [page(2, Phase::Onset), page(2, Phase::Recovery)]);
        assert!(Arc::ptr_eq(&current, &replay.current(4499).unwrap()));
        assert!(!replay.publish(1, [page(1, Phase::Recovery)]));
        assert_eq!(replay.current(4500).unwrap().hitch_id, 2);
        assert_eq!(replay.current(9000).unwrap().phase, Phase::Recovery);
        assert!(replay.current(13500).is_none());
    }

    #[test]
    fn duplicate_and_late_phases_cannot_replay_or_reverse() {
        let mut replay = Replay::new();
        replay.publish(1, [page(1, Phase::Growth)]);
        replay.current(100);
        assert!(!replay.publish(1, [page(1, Phase::Onset), page(1, Phase::Growth)]));
        assert!(replay.publish(1, [page(1, Phase::Recovery)]));
        assert_eq!(replay.current(4600).unwrap().phase, Phase::Recovery);
        assert!(!replay.publish(1, [page(1, Phase::Recovery)]));
        assert!(replay.current(9100).is_none());
    }

    #[test]
    fn rollback_does_not_accelerate_and_bad_batches_do_not_replace() {
        let mut replay = Replay::new();
        replay.publish(1, [page(1, Phase::Onset)]);
        replay.current(100);
        assert!(!replay.publish(2, [page(3, Phase::Growth)]));
        assert_eq!(replay.current(99).unwrap().hitch_id, 1);
        assert_eq!(replay.current(4599).unwrap().hitch_id, 1);
        assert!(replay.current(4600).is_none());
    }

    #[test]
    fn dto_caps_threads_frames_and_preserves_exact_sample_metadata() {
        let thread = Thread::new(7, Some(123456789), Role::Render, RoleEvidence::CapturedName, Evidence::UnwindPartial, Status::Partial,
            (0..20).map(|rva| Frame::game("game.dll", rva)));
        assert_eq!(thread.frames().len(), FRAME_LIMIT);
        let page = Page::new(9, Phase::Onset, Some(987654321), Some(10_000_000), (0..20).map(|_| thread.clone()));
        assert_eq!(page.threads().len(), THREAD_LIMIT);
        assert_eq!((page.sample_qpc, page.threads()[0].sample_qpc), (Some(987654321), Some(123456789)));
        assert_eq!(page.threads()[0].status, Status::Partial);
    }

    #[test]
    fn game_has_only_basename_rva_and_native_uses_only_cached_safe_symbols() {
        let game = Frame::game("C:\\private\\game.dll", 0x1234);
        assert_eq!(game.label(), "game.dll+0x00001234");
        assert_eq!(game.kind(), FrameKind::GameRva);
        let native = Frame::native("C:/Windows/System32/ntdll.dll", 0x1234, Some("NtWaitForSingleObject"), 0x10);
        assert_eq!(native.label(), "NtWaitForSingleObject+0x10 in ntdll.dll");
        let cpp = Frame::native("runtime.dll", 1, Some("worker::run"), 2);
        assert_eq!(cpp.kind(), FrameKind::NativeSymbol);
        for symbol in [None, Some("C:\\private\\source.cpp"), Some("foo\nbar"), Some("fn(0x7ff1234)"), Some("/private/source")] {
            let frame = Frame::native("C:\\private\\runtime.dll", 0x456, symbol, 0);
            assert_eq!(frame.label(), "runtime.dll+0x00000456 [NO SYMBOL]");
            assert_eq!(frame.kind(), FrameKind::NativeMissingSymbol);
        }
        assert_eq!(Frame::game("..", 0).label(), "UNKNOWN-MODULE+0x00000000");
        assert!(Frame::game("/private/ga\nme.dll", 1).label().is_ascii());
    }

    #[test]
    fn native_locations_are_optional_basenames_and_labels_start_with_functions() {
        let frame = Frame::native_with_source("C:\\private\\victory.exe", 0x1234, Some("State::bind"), 4, Some("C:\\private\\src\\draw.rs"), Some(1772));
        assert_eq!(frame.label(), "State::bind+0x4 (draw.rs:1772) in victory.exe");
        assert_eq!(Frame::native_with_source("victory.exe", 1, Some("Host::submit"), 0, None, None).label(), "Host::submit in victory.exe");
        for (file, line) in [(Some("draw.rs"), None), (None, Some(10)), (Some("draw.rs"), Some(0)), (Some("bad\nfile.rs"), Some(10))] {
            assert_eq!(Frame::native_with_source("victory.exe", 1, Some("Host::submit"), 0, file, line).label(), "Host::submit in victory.exe");
        }
        assert_eq!(Frame::game("game.dll", 0x1_0000_0000).kind(), FrameKind::Unavailable);
        assert_eq!(Frame::native("victory.exe", 0x1_0000_0000, Some("Host::submit"), 0).kind(), FrameKind::Unavailable);
    }

    #[test]
    fn individual_utc_time_is_retained_without_inventing_a_counter() {
        let captured = "2026-11-28T12:00:01.1234567Z";
        let thread = Thread::new(7, None, Role::Main, RoleEvidence::CapturedName, Evidence::UnwindPartial, Status::Partial, []).with_captured_at_utc(Some(captured));
        assert_eq!(thread.sample_qpc, None);
        assert_eq!(thread.captured_at_utc.as_deref(), Some(captured));
        assert!(thread.with_captured_at_utc(Some("C:\\private\\file.rs")).captured_at_utc.is_none());
    }

    #[test]
    fn shared_reads_and_publication_report_busy_without_waiting() {
        let _guard = shared().lock().unwrap();
        assert_eq!(current(0), Err(AccessError::Busy));
        assert_eq!(publish(1, [page(1, Phase::Onset)]), Err(AccessError::Busy));
    }

    #[test]
    fn refined_roles_and_native_type_syntax_remain_readable() {
        assert_eq!([Role::Input.label(), Role::Relay.label(), Role::Window.label()], ["INPUT", "RELAY", "WINDOW"]);
        for name in ["worker::decode0xToken", "worker::decode0x7ffabc", "std::array<int, 0x80>::operator[]", "math::Value::operator/(Value const&)", "<core::option::Option<T> as core::fmt::Debug>::fmt", "worker::{closure#0}"] {
            let frame = Frame::native("runtime.dll", 1, Some(name), 0);
            assert_eq!(frame.kind(), FrameKind::NativeSymbol, "{name}");
            assert!(frame.label().contains(name), "{name}");
        }
        for name in ["fn(0X7FF1234)", "0x7ff123456789", "C:/private/source.cpp", "fn(/private/source.cpp)"] {
            assert_eq!(Frame::native("runtime.dll", 1, Some(name), 0).kind(), FrameKind::NativeMissingSymbol, "{name}");
        }
    }
}
