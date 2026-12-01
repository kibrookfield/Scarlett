//! Title log calls, recorded from inline hooks on the title's two log wrappers.
//!
//! Normal initialization publishes immutable module records and atomic thread
//! identities and installs the hooks before title code runs. The hook path uses
//! fixed storage and synchronous append-only writes; it does not open files,
//! allocate, symbolize, or take application locks.

use std::fmt::{self, Write as _};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{GetLastError, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_WRITE_THROUGH, WriteFile};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetCurrentThreadStackLimits,
};

const MODULES: usize = 128;
const THREADS: usize = 4096;
const LINE_BYTES: usize = 4096;
const STACK: usize = 16;
const ARGV: usize = 4;
const SITES: usize = 1 << 14;
const IDA_BASE: usize = 0x140000000;

struct Module {
    base: usize,
    size: usize,
    hash: [u8; 32],
}

// Records are immutable and deliberately process-lived. A hook racing module
// unload can safely read metadata; no pointer into the image is kept.
static MODULE: [AtomicPtr<Module>; MODULES] = [const { AtomicPtr::new(null_mut()) }; MODULES];
// Only normal map/unmap producers take this lock. Hooks only acquire immutable
// pointers and never wait for a mapping operation.
static MODULE_WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
static MODULE_LOSS: AtomicU64 = AtomicU64::new(0);
static THREAD_LOSS: AtomicU64 = AtomicU64::new(0);
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
static SEQUENCE: AtomicU64 = AtomicU64::new(1);
static WRITE_ERRORS: AtomicU64 = AtomicU64::new(0);
static LAST_WRITE_ERROR: AtomicU32 = AtomicU32::new(0);
static EMERGENCY_ERRORS: AtomicU64 = AtomicU64::new(0);
static STDERR_ERRORS: AtomicU64 = AtomicU64::new(0);
static FORMAT_LOSS: AtomicU64 = AtomicU64::new(0);
static SITE_LOSS: AtomicU64 = AtomicU64::new(0);

struct Thread {
    tid: AtomicU32,
    // Zero while being initialized/retired; instances never derive from TID.
    instance: AtomicU64,
    kind: AtomicU32,
    entry: AtomicU64,
    win32_start: AtomicU64,
    hash: [AtomicU64; 4],
    role: [AtomicU64; 4],
}

impl Thread {
    const fn new() -> Self {
        Self {
            tid: AtomicU32::new(0),
            instance: AtomicU64::new(0),
            kind: AtomicU32::new(0),
            entry: AtomicU64::new(0),
            win32_start: AtomicU64::new(0),
            hash: [const { AtomicU64::new(0) }; 4],
            role: [const { AtomicU64::new(0) }; 4],
        }
    }
}

static THREAD: [Thread; THREADS] = [const { Thread::new() }; THREADS];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestThreadEntryKind {
    Win32TitleEntry,
    MainGuest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestThreadEntry {
    pub kind: GuestThreadEntryKind,
    pub module_hash: [u8; 32],
    pub rva: usize,
    pub role_hash: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadIdentity {
    pub tid: u32,
    pub instance: u64,
    pub win32_start: usize,
    pub guest_entry: Option<GuestThreadEntry>,
}

/// Read an existing loader thread record, off the frame producer path. The
/// instance identifies a recorder lifetime. It does not establish OS birth
/// time or a worker's current job. Missing or changing records are unavailable.
pub fn thread_identity(tid: u32) -> Option<ThreadIdentity> {
    SINK.get()?;
    if tid == 0 {
        return None;
    }
    let slot = THREAD
        .iter()
        .find(|slot| slot.tid.load(Ordering::SeqCst) == tid)?;
    snapshot_thread_identity(slot, tid)
}

fn snapshot_thread_identity(slot: &Thread, tid: u32) -> Option<ThreadIdentity> {
    let first = read_thread_identity(slot, tid)?;
    // Attach and detach clear the instance before mutating the slot. A main
    // entry override restores the same instance, so compare the contents too.
    (read_thread_identity(slot, tid)? == first).then_some(first)
}

fn read_thread_identity(slot: &Thread, tid: u32) -> Option<ThreadIdentity> {
    let instance = slot.instance.load(Ordering::SeqCst);
    if instance == 0 || slot.tid.load(Ordering::SeqCst) != tid {
        return None;
    }
    let kind = slot.kind.load(Ordering::SeqCst);
    let win32_start = slot.win32_start.load(Ordering::SeqCst) as usize;
    let guest_entry = match kind {
        0 => None,
        1 | 2 => {
            let at = Location {
                hash: load_hash(&slot.hash),
                rva: slot.entry.load(Ordering::SeqCst) as usize,
            };
            let role_hash = load_hash(&slot.role);
            if role(Some(at), kind)?.as_bytes() != &role_hash {
                return None;
            }
            let kind = if kind == 1 {
                GuestThreadEntryKind::Win32TitleEntry
            } else {
                GuestThreadEntryKind::MainGuest
            };
            Some(GuestThreadEntry {
                kind,
                module_hash: at.hash,
                rva: at.rva,
                role_hash,
            })
        }
        _ => return None,
    };
    if slot.instance.load(Ordering::SeqCst) != instance || slot.tid.load(Ordering::SeqCst) != tid {
        return None;
    }
    Some(ThreadIdentity {
        tid,
        instance,
        win32_start,
        guest_entry,
    })
}

struct Sink {
    file: File,
    emergency: File,
    stderr: usize,
    pid: u32,
    run: i64,
    frequency: i64,
}

static SINK: OnceLock<Sink> = OnceLock::new();

/// Called alongside crash-log initialization, before title code. The emergency
/// stream is also preopened, so a write failure can publish the full record and
/// its error without opening a file or calling the ordinary logger.
pub(crate) fn initialize(crash_log: &Path) -> std::io::Result<()> {
    if SINK.get().is_some() {
        return Ok(());
    }
    let run = counter();
    let path = crash_log.with_file_name(format!("failure-events-{}-{run}.log", std::process::id()));
    let emergency_path = crash_log.with_file_name(format!(
        "failure-events-{}-{run}.emergency.log",
        std::process::id()
    ));
    let open = |path: &Path| {
        OpenOptions::new()
            .create_new(true)
            .append(true)
            .custom_flags(FILE_FLAG_WRITE_THROUGH)
            .open(path)
    };
    let file = open(&path)?;
    let emergency = open(&emergency_path)?;
    let mut frequency = 0;
    // SAFETY: writes a local counter frequency.
    if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 || frequency <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    let sink = Sink {
        file,
        emergency,
        stderr: std::io::stderr().as_raw_handle() as usize,
        pid: std::process::id(),
        run,
        frequency,
    };
    let mut header = Line::new();
    let _ = write!(
        header,
        "{{\n  \"format_version\": 3,\n  \"process_id\": {},\n  \"start_time_counter\": {},\n  \"counter_frequency_hz\": {},\n  \"addresses\": \"IDA addresses with image base {IDA_BASE:#x}\",\n  \"source\": \"title log wrappers\",\n  \"repeats\": \"a call site is logged in full once, then at 2, 4, 8, ... calls\",\n  \"hooks\": {{",
        sink.pid, sink.run, sink.frequency
    );
    for (i, wrapper) in WRAPPERS.iter().enumerate() {
        let state = match HOOK_STATE[i].load(Ordering::SeqCst) {
            HOOKED => "installed",
            MISMATCH => "not installed: unexpected code",
            FAILED => "not installed: patch failed",
            _ => "not installed: wrapper not mapped",
        };
        let _ = write!(
            header,
            "{}\n    \"{:#x}\": \"{state}\"",
            if i == 0 { "" } else { "," },
            IDA_BASE + wrapper.rva
        );
    }
    let _ = writeln!(
        header,
        "\n  }},\n  \"lost_module_records\": {},\n  \"lost_thread_records\": {}\n}}",
        MODULE_LOSS.load(Ordering::Relaxed),
        THREAD_LOSS.load(Ordering::Relaxed)
    );
    if !sink.write(header.bytes()) {
        return Err(std::io::Error::from_raw_os_error(
            LAST_WRITE_ERROR.load(Ordering::Relaxed) as i32,
        ));
    }
    if SINK.set(sink).is_ok() {
        tracing::info!(path = %path.display(), emergency_path = %emergency_path.display(), "failure event files opened");
    }
    Ok(())
}

pub(crate) fn mapped(base: usize, size: usize, hash: [u8; 32]) {
    let _writer = MODULE_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let record = Box::into_raw(Box::new(Module { base, size, hash }));
    // Match the owning thread-notification registry: a newly mapped image at
    // the same base replaces its old identity instead of leaving a stale first
    // match (or consuming another slot for repeated loads of the same image).
    for slot in &MODULE {
        let previous = slot.load(Ordering::SeqCst);
        // SAFETY: published metadata is immutable and process-lived.
        if !previous.is_null() && unsafe { (*previous).base } == base {
            slot.store(record, Ordering::SeqCst);
            return;
        }
    }
    for slot in &MODULE {
        if slot
            .compare_exchange(null_mut(), record, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
    let lost = MODULE_LOSS.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::error!(base, size, original_hash = %blake3::Hash::from(hash), module_loss = lost, "failure module metadata capacity exhausted");
    if let Some(sink) = SINK.get() {
        let mut line = Line::new();
        let _ = writeln!(
            line,
            "{{\n  \"lost_module_records\": {lost},\n  \"module_base\": \"{base:#x}\",\n  \"module_size\": {size}\n}}"
        );
        sink.write(line.bytes());
    }
    // SAFETY: record was never published.
    unsafe {
        drop(Box::from_raw(record));
    }
}

pub(crate) fn unmapped(base: usize) {
    let _writer = MODULE_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    release_hooks(base);
    for slot in &MODULE {
        let p = slot.load(Ordering::SeqCst);
        // SAFETY: published metadata is immutable and never freed.
        if !p.is_null() && unsafe { (*p).base } == base {
            let _ = slot.compare_exchange(p, null_mut(), Ordering::SeqCst, Ordering::SeqCst);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Location {
    hash: [u8; 32],
    rva: usize,
}

fn locate(address: usize) -> Option<Location> {
    for slot in &MODULE {
        let p = slot.load(Ordering::SeqCst);
        if p.is_null() {
            continue;
        }
        // SAFETY: published metadata is immutable and never freed.
        let m = unsafe { &*p };
        if let Some(rva) = address.checked_sub(m.base).filter(|rva| *rva < m.size) {
            return Some(Location { hash: m.hash, rva });
        }
    }
    None
}

fn counter() -> i64 {
    let mut value = 0;
    // SAFETY: writes a local counter value.
    unsafe {
        QueryPerformanceCounter(&mut value);
    }
    value
}

/// Normal thread initialization only. A Win32 start in title code is evidence
/// for that entry, not for a pool worker's current job. Host trampolines stay
/// guest-unknown. No Rust TLS is touched before Rust's own startup.
pub(crate) fn thread_attach(win32_start: usize, main_entry: Option<usize>) {
    if SINK.get().is_none() {
        return;
    }
    // SAFETY: queries this thread only.
    let tid = unsafe { GetCurrentThreadId() };
    cache_thread(&THREAD, tid, win32_start, main_entry);
}

fn cache_thread(slots: &[Thread], tid: u32, win32_start: usize, main_entry: Option<usize>) {
    let slot = slots
        .iter()
        .find(|s| s.tid.load(Ordering::SeqCst) == tid)
        .or_else(|| {
            slots.iter().find(|s| {
                s.tid
                    .compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            })
        });
    let Some(slot) = slot else {
        THREAD_LOSS.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let old = slot.instance.swap(0, Ordering::SeqCst);
    let entry = main_entry.unwrap_or(win32_start);
    let normalized = locate(entry);
    let kind = if normalized.is_none() {
        0
    } else if main_entry.is_some() {
        2
    } else {
        1
    };
    slot.entry
        .store(normalized.map_or(0, |at| at.rva as u64), Ordering::SeqCst);
    store_hash(&slot.hash, normalized.map_or([0; 32], |at| at.hash));
    store_hash(
        &slot.role,
        role(normalized, kind).map_or([0; 32], |h| *h.as_bytes()),
    );
    slot.win32_start.store(win32_start as u64, Ordering::SeqCst);
    slot.kind.store(kind, Ordering::SeqCst);
    slot.instance.store(
        // A fresh Windows attach is a new lifetime even if an abruptly ended
        // thread left the same TID cached without a detach notification. Only
        // the explicit main-entry override belongs to the existing lifetime.
        if old != 0 && main_entry.is_some() {
            old
        } else {
            NEXT_INSTANCE.fetch_add(1, Ordering::SeqCst)
        },
        Ordering::SeqCst,
    );
}

pub(crate) fn thread_detach() {
    // SAFETY: queries this thread only.
    let tid = unsafe { GetCurrentThreadId() };
    if let Some(slot) = THREAD.iter().find(|s| s.tid.load(Ordering::SeqCst) == tid) {
        slot.instance.store(0, Ordering::SeqCst);
        slot.tid.store(0, Ordering::SeqCst);
    }
}

struct Line {
    bytes: [u8; LINE_BYTES],
    len: usize,
}
impl Line {
    fn new() -> Self {
        Self {
            bytes: [0; LINE_BYTES],
            len: 0,
        }
    }
    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}
impl fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self
            .len
            .checked_add(text.len())
            .filter(|n| *n <= self.bytes.len())
            .ok_or(fmt::Error)?;
        self.bytes[self.len..end].copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn raw_write(handle: HANDLE, bytes: &[u8]) -> Result<(), u32> {
    let mut written = 0;
    // SAFETY: preopened handle and bounded live slice. One append per record.
    let ok = unsafe {
        WriteFile(
            handle,
            bytes.as_ptr(),
            bytes.len() as u32,
            &mut written,
            null_mut(),
        )
    } != 0;
    if ok && written as usize == bytes.len() {
        Ok(())
    }
    // SAFETY: capture this thread's error immediately; 29 is ERROR_WRITE_FAULT
    // for a successful but incomplete write.
    else {
        Err(if ok { 29 } else { unsafe { GetLastError() } })
    }
}

/// An address in a registered module, as its IDA address (fixed display base
/// plus RVA); anything else as the runtime address, marked as outside.
fn address(line: &mut Line, at: usize) -> fmt::Result {
    match locate(at) {
        Some(l) => write!(line, "\"{:#x}\"", IDA_BASE + l.rva),
        None => write!(line, "\"outside game: {at:#x}\""),
    }
}

fn role(entry: Option<Location>, kind: u32) -> Option<blake3::Hash> {
    let entry = entry?;
    if kind == 0 {
        return None;
    }
    let mut h = blake3::Hasher::new();
    h.update(b"victory-thread-role-v1");
    h.update(&entry.hash);
    h.update(&(entry.rva as u64).to_le_bytes());
    h.update(&kind.to_le_bytes());
    Some(h.finalize())
}

fn store_hash(to: &[AtomicU64; 4], hash: [u8; 32]) {
    for (slot, bytes) in to.iter().zip(hash.chunks_exact(8)) {
        slot.store(
            u64::from_le_bytes(bytes.try_into().expect("eight hash bytes")),
            Ordering::SeqCst,
        );
    }
}

fn load_hash(from: &[AtomicU64; 4]) -> [u8; 32] {
    let mut hash = [0; 32];
    for (bytes, slot) in hash.chunks_exact_mut(8).zip(from) {
        bytes.copy_from_slice(&slot.load(Ordering::SeqCst).to_le_bytes());
    }
    hash
}

impl Sink {
    fn write(&self, bytes: &[u8]) -> bool {
        let Err(error) = raw_write(self.file.as_raw_handle() as HANDLE, bytes) else {
            return true;
        };
        WRITE_ERRORS.fetch_add(1, Ordering::Relaxed);
        LAST_WRITE_ERROR.store(error, Ordering::Relaxed);
        let mut prefix = Line::new();
        let _ = writeln!(
            prefix,
            "{{\n  \"write_error_code\": {error},\n  \"write_errors_so_far\": {}\n}}",
            WRITE_ERRORS.load(Ordering::Relaxed)
        );
        // Prefix and record are one append, including on concurrent failures.
        let text = std::str::from_utf8(bytes).unwrap_or("{\n  \"invalid_record_encoding\": true\n}\n");
        if prefix.write_str(text).is_err() {
            FORMAT_LOSS.fetch_add(1, Ordering::Relaxed);
        }
        if let Err(emergency_error) =
            raw_write(self.emergency.as_raw_handle() as HANDLE, prefix.bytes())
        {
            EMERGENCY_ERRORS.fetch_add(1, Ordering::Relaxed);
            let mut fallback = Line::new();
            let _ = writeln!(
                fallback,
                "{{\n  \"write_error_code\": {error},\n  \"emergency_write_error_code\": {emergency_error},\n  \"emergency_write_errors_so_far\": {}\n}}",
                EMERGENCY_ERRORS.load(Ordering::Relaxed)
            );
            if fallback.write_str(text).is_err() {
                FORMAT_LOSS.fetch_add(1, Ordering::Relaxed);
            }
            if raw_write(self.stderr as HANDLE, fallback.bytes()).is_err() {
                STDERR_ERRORS.fetch_add(1, Ordering::Relaxed);
                // Last-resort debugger output is synchronous, with a bounded,
                // NUL-terminated full record. All persistent transports failing
                // cannot promise durable storage; counters remain explicit.
                if fallback.len < fallback.bytes.len() {
                    fallback.bytes[fallback.len] = 0;
                    // SAFETY: fixed buffer terminated above, no application lock.
                    unsafe {
                        windows_sys::Win32::System::Diagnostics::Debug::OutputDebugStringA(
                            fallback.bytes.as_ptr(),
                        );
                    }
                }
            }
        }
        false
    }
}

/// A title log wrapper: where it is, the bytes its first instructions must be,
/// and how its arguments arrive.
struct Wrapper {
    rva: usize,
    prologue: [u8; PATCH],
    shape: Shape,
}

#[derive(Clone, Copy)]
enum Shape {
    /// `(channel*, level, line, hash)`.
    Plain,
    /// `(channel*, level, unused, line, hash, types, ...)`: `types` holds one
    /// nibble per variadic argument, lowest first (2: 32-bit, 8: 64-bit).
    Variadic,
}

/// The patched span: a 14-byte absolute jump and padding, covering whole
/// instructions with no RIP-relative operand, so the copy runs unmodified.
const PATCH: usize = 16;

static WRAPPERS: [Wrapper; 2] = [
    Wrapper {
        rva: 0x57D1EC0,
        // push r15; push r14; push r12; push rsi; push rdi; push rbx; sub rsp, 178h
        prologue: [
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0x78, 0x01,
            0x00, 0x00,
        ],
        shape: Shape::Plain,
    },
    Wrapper {
        rva: 0x2675A0,
        // sub rsp, 38h; mov r8d, r9d; mov r9d, [rsp+60h]; mov eax, [rsp+68h]
        prologue: [
            0x48, 0x83, 0xEC, 0x38, 0x45, 0x89, 0xC8, 0x44, 0x8B, 0x4C, 0x24, 0x60, 0x8B, 0x44,
            0x24, 0x68,
        ],
        shape: Shape::Variadic,
    },
];

const HOOKED: u32 = 1;
const MISMATCH: u32 = 2;
const FAILED: u32 = 3;
static HOOK_STATE: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

// Each stub's tail jump reads its trampoline from here.
static VICTORY_TITLE_LOG_TRAMPOLINE_0: AtomicU64 = AtomicU64::new(0);
static VICTORY_TITLE_LOG_TRAMPOLINE_1: AtomicU64 = AtomicU64::new(0);

// The stub saves the argument registers (and xmm0-3: a variadic call passes
// floats in both), plus the nonvolatile ones for the unwind of the caller, calls
// `record` with the original stack pointer, restores everything and tail-jumps
// to the trampoline, so the wrapper sees exactly its original entry state.
macro_rules! stub {
    ($index:literal, $trampoline:ident) => {
        std::arch::global_asm!(
            concat!(".p2align 4\n.globl victory_title_log_hook_", $index, "\nvictory_title_log_hook_", $index, ":"),
            "mov r10, rsp",
            "push r15", "push r14", "push r13", "push r12",
            "push rdi", "push rsi", "push rbp", "push rbx",
            "push r9", "push r8", "push rdx", "push rcx",
            "sub rsp, 0x68",
            "movdqu xmmword ptr [rsp + 0x20], xmm0",
            "movdqu xmmword ptr [rsp + 0x30], xmm1",
            "movdqu xmmword ptr [rsp + 0x40], xmm2",
            "movdqu xmmword ptr [rsp + 0x50], xmm3",
            concat!("mov ecx, ", $index),
            "lea rdx, [rsp + 0x68]",
            "mov r8, r10",
            "call {record}",
            "movdqu xmm0, xmmword ptr [rsp + 0x20]",
            "movdqu xmm1, xmmword ptr [rsp + 0x30]",
            "movdqu xmm2, xmmword ptr [rsp + 0x40]",
            "movdqu xmm3, xmmword ptr [rsp + 0x50]",
            "add rsp, 0x68",
            "pop rcx", "pop rdx", "pop r8", "pop r9",
            "pop rbx", "pop rbp", "pop rsi", "pop rdi",
            "pop r12", "pop r13", "pop r14", "pop r15",
            "jmp qword ptr [rip + {trampoline}]",
            record = sym record,
            trampoline = sym $trampoline,
        );
    };
}
stub!("0", VICTORY_TITLE_LOG_TRAMPOLINE_0);
stub!("1", VICTORY_TITLE_LOG_TRAMPOLINE_1);

unsafe extern "C" {
    fn victory_title_log_hook_0();
    fn victory_title_log_hook_1();
}

fn hook_entry(index: usize) -> usize {
    if index == 0 {
        victory_title_log_hook_0 as *const () as usize
    } else {
        victory_title_log_hook_1 as *const () as usize
    }
}

fn trampoline_slot(index: usize) -> &'static AtomicU64 {
    if index == 0 {
        &VICTORY_TITLE_LOG_TRAMPOLINE_0
    } else {
        &VICTORY_TITLE_LOG_TRAMPOLINE_1
    }
}

fn absolute_jump(to: usize) -> [u8; 14] {
    let mut jump = [0xFF, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    jump[6..].copy_from_slice(&(to as u64).to_le_bytes());
    jump
}

#[derive(Debug, PartialEq, Eq)]
enum HookError {
    /// The span is not committed executable memory.
    NotCode,
    Mismatch,
    /// Another mapped image owns this wrapper's hook.
    Owned,
    Patch(u32),
}

/// The image base whose wrapper each hook (and its trampoline) belongs to.
static HOOK_OWNER: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether `at..at + len` lies in one committed, executable, accessible region.
fn is_code(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
        PAGE_GUARD, VirtualQuery,
    };
    // SAFETY: an all-zero structure is valid output storage.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: queries the region containing `at`; nothing is dereferenced.
    let got = unsafe { VirtualQuery(at as _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
    if got == 0 || info.State != MEM_COMMIT || info.Protect & PAGE_GUARD != 0 {
        return false;
    }
    let readable_code = matches!(
        info.Protect & 0xFF,
        PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
    );
    readable_code && at + len <= info.BaseAddress as usize + info.RegionSize
}

/// Hooks the wrapper `index` at `at` in the image mapped at `owner`, after
/// checking that the span is code with the expected first bytes and that no
/// other image owns the hook.
///
/// # Safety
/// No thread may execute the span at `at` yet.
unsafe fn install(index: usize, at: usize, owner: usize) -> Result<(), HookError> {
    let wrapper = &WRAPPERS[index];
    if !is_code(at, PATCH) {
        return Err(HookError::NotCode);
    }
    // SAFETY: committed, readable code checked above.
    let current = unsafe { std::slice::from_raw_parts(at as *const u8, PATCH) };
    if current != wrapper.prologue {
        return Err(HookError::Mismatch);
    }
    // Ownership is taken before anything is published, so of two images
    // mapped at once only one gets the hook.
    match HOOK_OWNER[index].compare_exchange(0, owner as u64, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => {}
        Err(held) if held == owner as u64 => {}
        Err(_) => return Err(HookError::Owned),
    }
    // SAFETY: forwarded from the caller.
    let result = unsafe { patch_wrapper(index, at) };
    if result.is_err() {
        let _ = HOOK_OWNER[index].compare_exchange(owner as u64, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
    result
}

/// Publishes the trampoline and writes the jump for an owned, checked wrapper.
///
/// # Safety
/// As for [`install`].
unsafe fn patch_wrapper(index: usize, at: usize) -> Result<(), HookError> {
    let wrapper = &WRAPPERS[index];
    // SAFETY: a fresh private page, filled before it becomes executable.
    let trampoline = unsafe { VirtualAlloc(std::ptr::null(), 64, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
    if trampoline.is_null() {
        // SAFETY: plain error query.
        return Err(HookError::Patch(unsafe { GetLastError() }));
    }
    let mut copy = [0u8; PATCH + 14];
    copy[..PATCH].copy_from_slice(&wrapper.prologue);
    copy[PATCH..].copy_from_slice(&absolute_jump(at + PATCH));
    let mut old = 0;
    // SAFETY: the page is ours and at least `copy.len()` bytes long.
    unsafe {
        std::ptr::copy_nonoverlapping(copy.as_ptr(), trampoline.cast(), copy.len());
        if VirtualProtect(trampoline, 64, PAGE_EXECUTE_READ, &mut old) == 0 {
            return Err(HookError::Patch(GetLastError()));
        }
        FlushInstructionCache(GetCurrentProcess(), trampoline, 64);
    }
    trampoline_slot(index).store(trampoline as u64, Ordering::SeqCst);
    let mut patch = [0x90u8; PATCH];
    patch[..14].copy_from_slice(&absolute_jump(hook_entry(index)));
    // SAFETY: the caller guarantees no thread runs this code yet; protection is
    // restored and the instruction cache flushed after the write.
    unsafe {
        if VirtualProtect(at as _, PATCH, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(HookError::Patch(GetLastError()));
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, PATCH);
        let mut ignored = 0;
        VirtualProtect(at as _, PATCH, old, &mut ignored);
        FlushInstructionCache(GetCurrentProcess(), at as _, PATCH);
    }
    Ok(())
}

/// Hooks the title's log wrappers in a freshly mapped image, before its code
/// runs. An image without code with the expected bytes at those RVAs is left
/// untouched, as is any image after the one that owns a hook.
pub(crate) fn hook_title_log(base: usize, size: usize) {
    for (index, wrapper) in WRAPPERS.iter().enumerate() {
        if wrapper.rva + PATCH > size {
            continue;
        }
        // SAFETY: inside the mapped image; its code has not started.
        let state = match unsafe { install(index, base + wrapper.rva, base) } {
            Ok(()) => HOOKED,
            Err(HookError::NotCode | HookError::Mismatch) => {
                if HOOK_STATE[index].load(Ordering::SeqCst) == 0 {
                    HOOK_STATE[index].store(MISMATCH, Ordering::SeqCst);
                }
                continue;
            }
            Err(HookError::Owned) => {
                tracing::warn!(wrapper = format_args!("{:#x}", IDA_BASE + wrapper.rva), base = format_args!("{base:#x}"), "title log hook already owned by another image");
                continue;
            }
            Err(HookError::Patch(error)) => {
                tracing::error!(wrapper = format_args!("{:#x}", IDA_BASE + wrapper.rva), error, "title log hook not installed");
                FAILED
            }
        };
        HOOK_STATE[index].store(state, Ordering::SeqCst);
        if state == HOOKED {
            tracing::info!(wrapper = format_args!("{:#x}", IDA_BASE + wrapper.rva), base = format_args!("{base:#x}"), "title log hook installed");
        }
    }
}

/// An unmapped image gives up the hooks it owned.
fn release_hooks(base: usize) {
    for (owner, state) in HOOK_OWNER.iter().zip(&HOOK_STATE) {
        if owner.compare_exchange(base as u64, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            state.store(0, Ordering::SeqCst);
        }
    }
}

/// Repeat counts per call site (its return address), so a log call in a frame
/// loop writes its full record once and then a short one at each power of two.
static SITE_KEY: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];
static SITE_COUNT: [AtomicU64; SITES] = [const { AtomicU64::new(0) }; SITES];

/// The call count at `site` including this one; `None` when the table is full.
fn bump(site: u64) -> Option<u64> {
    let start = (site.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 50) as usize;
    for probe in 0..SITES {
        let i = (start + probe) % SITES;
        let key = SITE_KEY[i].load(Ordering::Acquire);
        if key == site
            || (key == 0
                && match SITE_KEY[i].compare_exchange(0, site, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => true,
                    Err(other) => other == site,
                })
        {
            return Some(SITE_COUNT[i].fetch_add(1, Ordering::Relaxed) + 1);
        }
    }
    None
}

/// One log call as the wrapper received it.
#[derive(Clone, Copy)]
struct Call {
    wrapper: usize,
    channel: usize,
    level: u32,
    line: u32,
    hash: u32,
    types: Option<u32>,
    argv: [u64; ARGV],
    site: usize,
}

/// The registers the stub saved, in this order.
const RCX: usize = 0;
const RDX: usize = 1;
const R8: usize = 2;
const R9: usize = 3;
const NONVOLATILE: usize = 4;

/// Entered from the stubs only, on the title thread making the log call.
extern "C" fn record(index: u32, regs: *const u64, stack: *const u64) {
    let Some(sink) = SINK.get() else {
        return;
    };
    // SAFETY: the stub passes its 12 saved registers and the wrapper's entry
    // stack pointer, which holds the return address and the stack arguments.
    let (regs, site) = unsafe { (std::slice::from_raw_parts(regs, 12), stack.read() as usize) };
    let count = bump(site as u64);
    if count.is_none() {
        SITE_LOSS.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(n) = count.filter(|n| *n > 1) {
        if n.is_power_of_two() {
            let mut line = Line::new();
            if write_repeat(&mut line, sink, site, n).is_ok() {
                sink.write(line.bytes());
            }
        }
        return;
    }
    let wrapper = (index as usize).min(WRAPPERS.len() - 1);
    let mut call = Call {
        wrapper,
        channel: regs[RCX] as usize,
        level: regs[RDX] as u32,
        line: regs[R8] as u32,
        hash: regs[R9] as u32,
        types: None,
        argv: [0; ARGV],
        site,
    };
    if let Shape::Variadic = WRAPPERS[wrapper].shape {
        // SAFETY: the 5th and 6th arguments and the variadic ones follow the
        // return address and the 32-byte home area of the wrapper's frame.
        unsafe {
            call.line = regs[R9] as u32;
            call.hash = stack.add(5).read() as u32;
            let types = stack.add(6).read() as u32;
            call.types = Some(types);
            for (i, value) in call.argv.iter_mut().enumerate().take(arity(types).min(ARGV)) {
                *value = stack.add(7 + i).read();
            }
        }
    }
    let trace = stack_trace(site, stack as usize + 8, &regs[NONVOLATILE..]);
    // SAFETY: process-local scalar query, independent of Rust TLS.
    let tid = unsafe { GetCurrentThreadId() };
    let slot = THREAD.iter().find(|s| s.tid.load(Ordering::SeqCst) == tid);
    let mut line = Line::new();
    if write_call(&mut line, sink, &call, tid, slot, &trace, count.unwrap_or(0)).is_err() {
        FORMAT_LOSS.fetch_add(1, Ordering::Relaxed);
        line = Line::new();
        let _ = writeln!(
            line,
            "{{\n  \"records_too_long_to_format\": {},\n  \"call_site\": \"{site:#x}\"\n}}",
            FORMAT_LOSS.load(Ordering::Relaxed)
        );
    }
    sink.write(line.bytes());
}

/// The call site and up to `STACK - 1` frames above it, game or not: unwinds
/// from the wrapper's entry state, whose nonvolatile registers are still the
/// caller's. Unused entries are zero.
fn stack_trace(site: usize, rsp: usize, nonvolatile: &[u64]) -> [usize; STACK] {
    let mut out = [0; STACK];
    out[0] = site;
    let (mut low, mut high) = (0usize, 0usize);
    // SAFETY: writes two locals.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    // SAFETY: an all-zero CONTEXT is valid input for the unwinder.
    let mut aligned = crate::crash::Aligned16(unsafe { std::mem::zeroed() });
    let context = &mut aligned.0;
    context.Rip = site as u64;
    context.Rsp = rsp as u64;
    [
        context.Rbx, context.Rbp, context.Rsi, context.Rdi,
        context.R12, context.R13, context.R14, context.R15,
    ] = nonvolatile[..8].try_into().expect("eight nonvolatile registers");
    for slot in out.iter_mut().skip(1) {
        let at = context.Rsp as usize;
        if at < low || at + 8 > high {
            break;
        }
        let mut image = 0;
        // SAFETY: looks up the function table entry covering `Rip`, if any.
        let entry = unsafe { RtlLookupFunctionEntry(context.Rip, &mut image, null_mut()) };
        if entry.is_null() {
            // SAFETY: `at` is inside this thread's stack.
            context.Rip = unsafe { (at as *const u64).read() };
            context.Rsp += 8;
        } else {
            let (mut data, mut frame) = (null_mut(), 0);
            // SAFETY: `entry` belongs to `image`; the context is our copy.
            unsafe {
                RtlVirtualUnwind(UNW_FLAG_NHANDLER, image, context.Rip, entry, context, &mut data, &mut frame, null_mut())
            };
        }
        if context.Rip == 0 {
            break;
        }
        *slot = context.Rip as usize;
    }
    out
}

/// One stack frame as text: a game address with the function that contains it
/// (both as IDA addresses), or a module name and offset for anything else.
fn write_frame(line: &mut Line, at: usize) -> fmt::Result {
    if let Some(l) = locate(at) {
        write!(line, "\"{:#x}", IDA_BASE + l.rva)?;
        let mut image = 0;
        // SAFETY: looks up the function table entry covering `at`, if any.
        let entry = unsafe { RtlLookupFunctionEntry(at as u64, &mut image, null_mut()) };
        if !entry.is_null() {
            // SAFETY: a non-null entry points at the image's function table.
            let begin = unsafe { (*entry).BeginAddress } as usize;
            if let Some(start) = locate(image as usize + begin) {
                write!(line, " in function {:#x}", IDA_BASE + start.rva)?;
            }
        }
        return line.write_char('"');
    }
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };
    let mut module = null_mut();
    // SAFETY: looks up the module containing `at` without taking a reference.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            at as *const u16,
            &mut module,
        )
    } != 0;
    let mut path = [0u16; 260];
    // SAFETY: a fixed local buffer of the given length.
    let len = if found {
        (unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) }) as usize
    } else {
        0
    };
    if len == 0 {
        return write!(line, "\"outside game: {at:#x}\"");
    }
    let name = &path[path[..len].iter().rposition(|c| *c == u16::from(b'\\')).map_or(0, |i| i + 1)..len];
    line.write_char('"')?;
    for c in char::decode_utf16(name.iter().copied()) {
        line.write_char(c.unwrap_or('?'))?;
    }
    write!(line, "+{:#x}\"", at - module as usize)
}

/// Variadic arguments described by `types`: its nibbles up to the first zero.
fn arity(types: u32) -> usize {
    (0..8).take_while(|i| (types >> (4 * i)) & 0xF != 0).count()
}

fn elapsed_ms(sink: &Sink) -> f64 {
    (counter() - sink.run) as f64 * 1000.0 / sink.frequency as f64
}

fn argument_type(code: u32) -> &'static str {
    match code {
        2 => "32-bit",
        8 => "64-bit",
        _ => "other",
    }
}

fn write_call(
    line: &mut Line,
    sink: &Sink,
    call: &Call,
    tid: u32,
    slot: Option<&Thread>,
    trace: &[usize; STACK],
    n: u64,
) -> fmt::Result {
    write!(
        line,
        "{{\n  \"event\": {},\n  \"milliseconds_since_start\": {:.3},\n  \"thread\": {{\n    \"id\": {tid}",
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
        elapsed_ms(sink)
    )?;
    if let Some(identity) = slot.and_then(|s| snapshot_thread_identity(s, tid)) {
        write!(line, ",\n    \"instance\": {}", identity.instance)?;
        if let Some(entry) = identity.guest_entry {
            write!(line, ",\n    \"entry_point\": \"{:#x}\",\n    \"role\": \"", IDA_BASE + entry.rva)?;
            for byte in &entry.role_hash[..4] {
                write!(line, "{byte:02x}")?;
            }
            line.write_char('"')?;
        }
    }
    write!(
        line,
        "\n  }},\n  \"logged_by\": \"{:#x}\",\n  \"level\": {},\n  \"source_line\": {},\n  \"message_hash\": \"{:#010x}\",\n  \"channel\": {{\n    \"address\": ",
        IDA_BASE + WRAPPERS[call.wrapper].rva,
        call.level,
        call.line,
        call.hash
    )?;
    address(line, call.channel)?;
    // A channel the title passes is a static of its image: its first word
    // names it and its fifth byte is the level it lets through.
    if locate(call.channel).is_some_and(|l| locate(call.channel + 4).is_some_and(|m| m.hash == l.hash)) {
        // SAFETY: both bytes lie inside the mapped title image.
        let (id, level) = unsafe {
            (
                (call.channel as *const u32).read_unaligned(),
                ((call.channel + 4) as *const u8).read(),
            )
        };
        write!(line, ",\n    \"id\": \"{id:#010x}\",\n    \"level_limit\": {level}")?;
    }
    line.write_str("\n  }")?;
    if let Some(types) = call.types {
        write!(line, ",\n  \"argument_types\": \"{types:#x}\",\n  \"arguments\": [")?;
        let count = arity(types).min(ARGV);
        for (i, value) in call.argv.iter().take(count).enumerate() {
            let code = (types >> (4 * i)) & 0xF;
            let value = if code == 2 { *value & 0xFFFF_FFFF } else { *value };
            write!(
                line,
                "{}\n    {{ \"type\": \"{}\", \"value\": \"{value:#x}\" }}",
                if i == 0 { "" } else { "," },
                argument_type(code)
            )?;
        }
        line.write_str(if count == 0 { "]" } else { "\n  ]" })?;
    }
    line.write_str(",\n  \"call_site\": ")?;
    address(line, call.site)?;
    line.write_str(",\n  \"stack_trace\": [")?;
    let mut any = false;
    for (i, at) in trace.iter().filter(|at| **at != 0).enumerate() {
        line.write_str(if i == 0 { "\n    " } else { ",\n    " })?;
        write_frame(line, *at)?;
        any = true;
    }
    if any {
        line.write_str("\n  ")?;
    }
    writeln!(line, "],\n  \"times_seen\": {n}\n}}")
}

fn write_repeat(line: &mut Line, sink: &Sink, site: usize, n: u64) -> fmt::Result {
    write!(
        line,
        "{{\n  \"event\": {},\n  \"milliseconds_since_start\": {:.3},\n  \"call_site\": ",
        SEQUENCE.fetch_add(1, Ordering::Relaxed),
        elapsed_ms(sink)
    )?;
    address(line, site)?;
    writeln!(line, ",\n  \"times_seen\": {n}\n}}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn sink(dir: &Path, read_only: bool) -> Sink {
        let primary = dir.join("primary.log");
        std::fs::write(&primary, "").unwrap();
        Sink {
            file: if read_only {
                File::open(primary).unwrap()
            } else {
                OpenOptions::new().append(true).open(primary).unwrap()
            },
            emergency: OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(dir.join("emergency.log"))
                .unwrap(),
            stderr: std::io::stderr().as_raw_handle() as usize,
            pid: std::process::id(),
            run: counter(),
            frequency: 10_000_000,
        }
    }

    fn sample(site: usize) -> Call {
        Call {
            wrapper: 1,
            channel: 0x1234,
            level: 4,
            line: 0xD9F,
            hash: 0x85090F04,
            types: Some(0x82),
            argv: [0xFFFF_FFFF_0000_0007, 8, 0, 0],
            site,
        }
    }

    #[test]
    fn thread_identity_reader_requires_a_matching_published_record() {
        let slot = Thread::new();
        slot.tid.store(42, Ordering::SeqCst);
        assert_eq!(snapshot_thread_identity(&slot, 42), None);

        slot.instance.store(11, Ordering::SeqCst);
        assert_eq!(snapshot_thread_identity(&slot, 43), None);
        assert_eq!(snapshot_thread_identity(&slot, 42).unwrap().guest_entry, None);

        let at = Location { hash: [0x31; 32], rva: 0x120 };
        let role_hash = *role(Some(at), 2).unwrap().as_bytes();
        slot.kind.store(2, Ordering::SeqCst);
        slot.entry.store(at.rva as u64, Ordering::SeqCst);
        store_hash(&slot.hash, at.hash);
        assert_eq!(snapshot_thread_identity(&slot, 42), None);
        store_hash(&slot.role, role_hash);
        assert_eq!(snapshot_thread_identity(&slot, 42).unwrap().guest_entry,
            Some(GuestThreadEntry {
                kind: GuestThreadEntryKind::MainGuest,
                module_hash: at.hash,
                rva: at.rva,
                role_hash,
            }));
        slot.instance.store(0, Ordering::SeqCst);
        assert_eq!(snapshot_thread_identity(&slot, 42), None);
    }

    #[test]
    fn original_build_rva_and_role_survive_aslr() {
        let hash = [0x31; 32];
        mapped(0x10000000, 0x1000, hash);
        mapped(0x20000000, 0x1000, hash);
        let a = locate(0x10000123).unwrap();
        let b = locate(0x20000123).unwrap();
        assert_eq!(a, b);
        assert_eq!(role(Some(a), 1), role(Some(b), 1));
        assert_ne!(role(Some(a), 1), role(Some(Location { rva: 0x124, ..b }), 1));
        assert_ne!(role(Some(a), 1), role(Some(Location { hash: [0x32; 32], ..b }), 1));
        assert_eq!(role(None, 1), None);
        assert_eq!(role(Some(a), 0), None);
        unmapped(0x10000000);
        unmapped(0x20000000);
    }

    #[test]
    fn remapped_base_replaces_original_build_identity() {
        mapped(0x50000000, 0x1000, [0x51; 32]);
        assert_eq!(locate(0x50000123).unwrap().hash, [0x51; 32]);
        mapped(0x50000000, 0x1000, [0x52; 32]);
        assert_eq!(locate(0x50000123).unwrap().hash, [0x52; 32]);
        unmapped(0x50000000);
        assert_eq!(locate(0x50000123), None);
    }

    #[test]
    fn shared_entry_workers_have_distinct_instances_and_reused_tid_has_new_generation() {
        let hash = [0x42; 32];
        mapped(0x30000000, 0x1000, hash);
        let slots = [Thread::new(), Thread::new()];
        cache_thread(&slots, 77, 0x30000123, None);
        cache_thread(&slots, 78, 0x30000123, None);
        assert_eq!(load_hash(&slots[0].role), load_hash(&slots[1].role));
        let first = slots[0].instance.load(Ordering::SeqCst);
        assert_ne!(first, slots[1].instance.load(Ordering::SeqCst));
        assert_eq!(snapshot_thread_identity(&slots[0], 77).unwrap().instance, first);
        slots[0].instance.store(0, Ordering::SeqCst);
        slots[0].tid.store(0, Ordering::SeqCst);
        assert_eq!(snapshot_thread_identity(&slots[0], 77), None);
        cache_thread(&slots, 77, 0x30000123, None);
        assert_ne!(first, slots[0].instance.load(Ordering::SeqCst));
        let before_missing_detach = slots[0].instance.load(Ordering::SeqCst);
        // Simulate an abrupt end without retiring metadata, then a fresh attach
        // reusing that OS TID. No thread/process is terminated by this test.
        cache_thread(&slots, 77, 0x30000123, None);
        assert_ne!(before_missing_detach, slots[0].instance.load(Ordering::SeqCst));
        unmapped(0x30000000);
    }

    #[test]
    fn native_trampolines_stay_unknown_and_main_uses_explicit_guest_entry() {
        let slots = [Thread::new()];
        cache_thread(&slots, 90, 0xabcdef, None);
        assert_eq!(slots[0].kind.load(Ordering::SeqCst), 0);
        assert_eq!(load_hash(&slots[0].role), [0; 32]);
        mapped(0x40000000, 0x1000, [0x43; 32]);
        let before = slots[0].instance.load(Ordering::SeqCst);
        cache_thread(&slots, 90, 0xabcdef, Some(0x40000234));
        assert_eq!(slots[0].kind.load(Ordering::SeqCst), 2);
        assert_eq!(slots[0].entry.load(Ordering::SeqCst), 0x234);
        assert_eq!(slots[0].win32_start.load(Ordering::SeqCst), 0xabcdef);
        assert_eq!(slots[0].instance.load(Ordering::SeqCst), before);
        let entry = snapshot_thread_identity(&slots[0], 90).unwrap().guest_entry.unwrap();
        assert_eq!(entry.kind, GuestThreadEntryKind::MainGuest);
        assert_eq!(entry.module_hash, [0x43; 32]);
        assert_eq!(entry.rva, 0x234);
        unmapped(0x40000000);
    }

    #[test]
    fn exhausted_identity_storage_counts_loss_without_inventing_role() {
        let before = THREAD_LOSS.load(Ordering::Relaxed);
        cache_thread(&[], 91, 0, None);
        assert!(THREAD_LOSS.load(Ordering::Relaxed) > before);
    }

    /// The records in a file: indented objects, each closed by a `}` line.
    fn records(text: &str) -> Vec<&str> {
        text.split_inclusive("\n}\n").collect()
    }

    #[test]
    fn records_are_indented_objects_with_plain_keys() {
        let dir = tempfile::tempdir().unwrap();
        let sink = sink(dir.path(), false);
        let mut line = Line::new();
        write_call(&mut line, &sink, &sample(0x7000_0000), 5, None, &[0; STACK], 1).unwrap();
        let text = std::str::from_utf8(line.bytes()).unwrap();
        assert!(text.starts_with("{\n  \"event\": ") && text.ends_with("\n}\n"), "{text}");
        assert!(text.lines().all(|l| l.len() <= 80), "{text}");
        assert!(text.contains("  \"logged_by\": \"0x1402675a0\",\n  \"level\": 4,\n  \"source_line\": 3487,\n  \"message_hash\": \"0x85090f04\","), "{text}");
        assert!(text.contains("    { \"type\": \"32-bit\", \"value\": \"0x7\" },\n    { \"type\": \"64-bit\", \"value\": \"0x8\" }"), "{text}");
        assert!(text.contains("  \"call_site\": \"outside game: 0x70000000\",\n  \"stack_trace\": [],\n  \"times_seen\": 1\n}"), "{text}");
    }

    #[test]
    fn failed_primary_write_preserves_full_record_in_emergency_stream() {
        let dir = tempfile::tempdir().unwrap();
        let sink = sink(dir.path(), true);
        let before = WRITE_ERRORS.load(Ordering::Relaxed);
        let mut line = Line::new();
        write_call(&mut line, &sink, &sample(0x7000_0010), 92, None, &[0; STACK], 1).unwrap();
        assert!(!sink.write(line.bytes()));
        let text = std::fs::read_to_string(dir.path().join("emergency.log")).unwrap();
        assert!(text.starts_with("{\n  \"write_error_code\": "), "{text}");
        assert!(text.contains("\"message_hash\": \"0x85090f04\""), "{text}");
        assert!(WRITE_ERRORS.load(Ordering::Relaxed) > before);
    }

    #[test]
    fn concurrent_records_are_complete_and_have_unique_event_ids() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(sink(dir.path(), false));
        let handles: Vec<_> = (0..8)
            .map(|id| {
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || {
                    for _ in 0..32 {
                        let mut line = Line::new();
                        write_call(&mut line, &sink, &sample(usize::MAX), id, None, &[0; STACK], 1).unwrap();
                        sink.write(line.bytes());
                    }
                })
            })
            .collect();
        for thread in handles {
            thread.join().unwrap();
        }
        let text = std::fs::read_to_string(dir.path().join("primary.log")).unwrap();
        let all = records(&text);
        assert_eq!(all.len(), 256);
        let ids: std::collections::HashSet<_> = all.iter().map(|r| r.lines().nth(1).unwrap()).collect();
        assert_eq!(ids.len(), 256);
        assert!(all.iter().all(|r| r.starts_with("{\n  \"event\": ") && r.ends_with("\"times_seen\": 1\n}\n")));
    }

    #[test]
    fn argument_types_give_the_variadic_arity() {
        assert_eq!(arity(0), 0);
        assert_eq!(arity(0x2), 1);
        assert_eq!(arity(0x28), 2);
        assert_eq!(arity(0x282), 3);
    }

    #[test]
    fn repeat_counts_are_per_site() {
        assert_eq!(bump(0xDEAD_0001), Some(1));
        assert_eq!(bump(0xDEAD_0001), Some(2));
        assert_eq!(bump(0xDEAD_0002), Some(1));
        assert_eq!(bump(0xDEAD_0001), Some(3));
    }

    #[test]
    fn a_wrong_prologue_or_a_span_that_is_not_code_is_left_untouched() {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, PAGE_NOACCESS, VirtualFree};
        // SAFETY: private pages that are never executed.
        unsafe {
            let code = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            std::ptr::write_bytes(code as *mut u8, 0xC3, PATCH);
            assert_eq!(install(0, code, code), Err(HookError::Mismatch));
            assert!(std::slice::from_raw_parts(code as *const u8, PATCH).iter().all(|b| *b == 0xC3));
            let data = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as usize;
            assert_eq!(install(0, data, data), Err(HookError::NotCode));
            let gap = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_NOACCESS) as usize;
            assert_eq!(install(0, gap, gap), Err(HookError::NotCode));
            for page in [code, data, gap] {
                VirtualFree(page as _, 0, MEM_RELEASE);
            }
        }
    }

    /// Both wrapper shapes, hooked for real in executable memory: arguments,
    /// stack arguments and return values reach the original code unchanged, and
    /// the records carry what the call passed.
    #[test]
    fn hooked_wrappers_record_calls_and_run_their_original_code() {
        let dir = tempfile::tempdir().unwrap();
        initialize(&dir.path().join("crashes.log")).unwrap();
        // SAFETY: a private page for two fake wrappers and a channel.
        let page = unsafe { VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) } as usize;
        assert_ne!(page, 0);
        let plain: Vec<u8> = WRAPPERS[0].prologue.iter().copied()
            // mov rax, r9; add rsp, 178h; pop rbx; pop rdi; pop rsi; pop r12; pop r14; pop r15; ret
            .chain([0x4C, 0x89, 0xC8, 0x48, 0x81, 0xC4, 0x78, 0x01, 0x00, 0x00, 0x5B, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5E, 0x41, 0x5F, 0xC3])
            .collect();
        // eax holds the 6th argument after the prologue; add rsp, 38h; ret
        let variadic: Vec<u8> = WRAPPERS[1].prologue.iter().copied().chain([0x48, 0x83, 0xC4, 0x38, 0xC3]).collect();
        // SAFETY: inside the page allocated above.
        unsafe {
            std::ptr::copy_nonoverlapping(plain.as_ptr(), page as *mut u8, plain.len());
            std::ptr::copy_nonoverlapping(variadic.as_ptr(), (page + 0x100) as *mut u8, variadic.len());
            ((page + 0x200) as *mut u32).write(0x00C0FFEE);
            ((page + 0x204) as *mut u8).write(3);
        }
        mapped(page, 0x1000, [0x66; 32]);
        // SAFETY: the fake wrappers are in place and not running.
        unsafe {
            install(0, page, page).unwrap();
            install(1, page + 0x100, page).unwrap();
        }
        // SAFETY: the hooked fake wrappers, called with their real shapes.
        let (a, b): (
            extern "C" fn(usize, u32, u32, u32) -> u64,
            extern "C" fn(usize, u32, u64, u32, u32, u32, u64, u64) -> u32,
        ) = unsafe { (std::mem::transmute(page), std::mem::transmute(page + 0x100)) };
        let mut results = Vec::new();
        for _ in 0..4 {
            results.push(std::hint::black_box(a)(page + 0x200, 4, 0x24, 0xFE97_B60B));
        }
        let types = std::hint::black_box(b)(page + 0x200, 1, 0, 0x2B6, 0xE9C0_D73E, 0x22, 7, 8);
        assert!(results.iter().all(|r| *r == 0xFE97_B60B));
        assert_eq!(types, 0x22);
        let file = std::fs::read_dir(dir.path()).unwrap().flatten()
            .find(|e| { let n = e.file_name(); let n = n.to_string_lossy(); n.starts_with("failure-events-") && !n.contains("emergency") })
            .unwrap();
        let text = std::fs::read_to_string(file.path()).unwrap();
        let all = records(&text);
        assert!(all[0].starts_with("{\n  \"format_version\": 3,") && all[0].contains("  \"source\": \"title log wrappers\","), "{text}");
        let full: Vec<_> = all.iter().filter(|r| r.contains("\"logged_by\"")).collect();
        assert_eq!(full.len(), 2, "{text}");
        assert!(full[0].contains("  \"logged_by\": \"0x1457d1ec0\",\n  \"level\": 4,\n  \"source_line\": 36,\n  \"message_hash\": \"0xfe97b60b\","), "{text}");
        assert!(full[0].contains(&format!("    \"address\": \"{:#x}\",\n    \"id\": \"0x00c0ffee\",\n    \"level_limit\": 3", IDA_BASE + 0x200)), "{text}");
        assert!(full[0].ends_with("\"times_seen\": 1\n}\n"), "{text}");
        // The trace starts at the log call in this test and walks on into
        // the test harness, one frame per line.
        let trace = full[0].split("\"stack_trace\": [\n").nth(1).unwrap().split("\n  ]").next().unwrap();
        let frames: Vec<_> = trace.lines().collect();
        assert!(frames.len() >= 2, "{text}");
        assert!(frames.iter().all(|f| f.starts_with("    \"") && f.trim_end_matches(',').ends_with('"')), "{text}");
        assert!(frames.iter().any(|f| f.contains(".exe+0x")), "{text}");
        assert!(full[1].contains("  \"logged_by\": \"0x1402675a0\",\n  \"level\": 1,\n  \"source_line\": 694,\n  \"message_hash\": \"0xe9c0d73e\","), "{text}");
        assert!(full[1].contains("  \"argument_types\": \"0x22\",\n  \"arguments\": [\n    { \"type\": \"32-bit\", \"value\": \"0x7\" },\n    { \"type\": \"32-bit\", \"value\": \"0x8\" }\n  ]"), "{text}");
        let repeats: Vec<_> = all.iter().filter(|r| !r.contains("\"logged_by\"") && r.contains("\"call_site\"")).collect();
        assert_eq!(repeats.len(), 2, "{text}");
        assert!(repeats[0].ends_with("\"times_seen\": 2\n}\n") && repeats[1].ends_with("\"times_seen\": 4\n}\n"), "{text}");
        assert!(text.lines().all(|l| l.len() <= 100), "{text}");

        // A second image with the same wrapper cannot take the hook over; once
        // the owner is unmapped, it can.
        // SAFETY: a second private page holding another copy of the wrapper.
        let second = unsafe { VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) } as usize;
        // SAFETY: inside the page allocated above, not running.
        unsafe {
            std::ptr::copy_nonoverlapping(plain.as_ptr(), second as *mut u8, plain.len());
            assert_eq!(install(0, second, second), Err(HookError::Owned));
        }
        assert_eq!(std::hint::black_box(a)(page + 0x200, 4, 0x24, 0x1234), 0x1234);
        unmapped(page);
        assert_eq!(HOOK_OWNER[0].load(Ordering::SeqCst), 0);
        // SAFETY: as above.
        unsafe { install(0, second, second).unwrap() };
        assert_eq!(HOOK_OWNER[0].load(Ordering::SeqCst), second as u64);

        // Two images hooked at the same moment: exactly one owns the hook.
        unmapped(second);
        let racers: Vec<usize> = (0..2)
            .map(|_| {
                // SAFETY: private pages holding copies of the wrapper.
                unsafe {
                    let at = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                    std::ptr::copy_nonoverlapping(plain.as_ptr(), at as *mut u8, plain.len());
                    at
                }
            })
            .collect();
        let start = Arc::new(std::sync::Barrier::new(2));
        let results: Vec<_> = racers
            .iter()
            .map(|&at| {
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    // SAFETY: the copy at `at` is not running.
                    unsafe { install(0, at, at) }
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
        assert!(results.contains(&Err(HookError::Owned)), "{results:?}");
        let winner = racers[results.iter().position(Result::is_ok).unwrap()];
        assert_eq!(HOOK_OWNER[0].load(Ordering::SeqCst), winner as u64);
    }
}
