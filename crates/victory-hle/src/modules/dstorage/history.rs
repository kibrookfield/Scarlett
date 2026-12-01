use std::cell::Cell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use victory_core::hitch_history::{self, Event};

use super::{HRESULT, MEMORY_SOURCE, PAGE_DESTINATION, Request};

const DOMAIN: u16 = 1;
pub(super) const FILE_OPEN: u16 = 1;
pub(super) const FILE_CLOSE: u16 = 2;
pub(super) const ENQUEUE_CALL: u16 = 3;
pub(super) const ACCEPTED: u16 = 4;
pub(super) const SUBMIT: u16 = 5;
const START: u16 = 6;
const COMPLETE: u16 = 7;
const DROPPED: u16 = 8;
const FILE_ACCESS: u16 = 9;

const REQUEST_ID: u64 = 1 << 0;
const FILE_ID: u64 = 1 << 1;
const QUEUE_ID: u64 = 1 << 2;
const FILE_OFFSET: u64 = 1 << 3;
const REQUESTED_SIZES: u64 = 1 << 4;
const DESTINATION: u64 = 1 << 5;
const OPTIONS: u64 = 1 << 6;
const PAGE_OFFSET: u64 = 1 << 7;
const FILE_BYTES: u64 = 1 << 8;
const OUTPUT_BYTES: u64 = 1 << 9;
const STATUS: u64 = 1 << 10;
const SUBMIT_SEQUENCE: u64 = 1 << 11;
const DROP_REASON: u64 = 1 << 12;
const FILE_GENERATION: u64 = 1 << 13;
const HOST_HANDLE: u64 = 1 << 14;

pub(super) const NULL_REQUEST: u64 = 1;
pub(super) const NO_SCHEDULER: u64 = 2;
pub(super) const CLOSED_QUEUE: u64 = 3;
pub(super) const CLOSE_UNSUBMITTED: u64 = 4;
pub(super) const CLOSE_SUBMITTED: u64 = 5;
pub(super) const MISSING_QUEUE: u64 = 6;

static ENABLED: OnceLock<bool> = OnceLock::new();
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
static NEXT_FILE: AtomicU64 = AtomicU64::new(1);

pub(super) fn initialize() {
    ENABLED.get_or_init(|| hitch_history::snapshot(None, 0).enabled);
}

#[inline]
fn enabled() -> bool {
    ENABLED.get().copied().unwrap_or(false)
}

fn next(counter: &AtomicU64) -> u64 {
    counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1)).unwrap_or(0)
}

pub(super) fn request_id() -> u64 {
    if enabled() { next(&NEXT_REQUEST) } else { 0 }
}

#[derive(Clone, Copy, Default)]
pub(super) struct FileId(u64);

fn path_from_units(units: &[u16]) -> PathBuf {
    PathBuf::from(OsString::from_wide(units))
}

fn file_event(stage: u16, file: FileId, handle: Option<u64>, status: Option<HRESULT>) -> Event {
    let mut event = Event {
        domain: DOMAIN, stage, request_id: 0, file_id: file.0,
        known: FILE_ID | FILE_GENERATION, values: [0; 8], status: status.unwrap_or(0),
    };
    event.values[0] = file.0;
    if let Some(handle) = handle {
        event.values[1] = handle;
        event.known |= HOST_HANDLE;
    }
    if status.is_some() { event.known |= STATUS; }
    event
}

pub(super) fn opened(units: &[u16], handle: Option<u64>, status: HRESULT) -> FileId {
    if !enabled() { return FileId::default(); }
    let file = FileId(next(&NEXT_FILE));
    if file.0 != 0 {
        let path = path_from_units(units);
        let _ = hitch_history::note_file(file.0, file.0, &path);
        let _ = hitch_history::record(file_event(FILE_OPEN, file, handle, Some(status)));
    }
    file
}

pub(super) fn closed(file: FileId) {
    if file.0 != 0 {
        let _ = hitch_history::record(file_event(FILE_CLOSE, file, None, None));
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Identity {
    request: u64,
}

impl Identity {
    pub(super) fn new(id: u64) -> Self {
        Self { request: id }
    }

    pub(super) fn active(self) -> bool { self.request != 0 }

    pub(super) fn record(self, stage: u16, queue: u64, request: &Request) {
        if self.active() {
            let _ = hitch_history::record(encode(self, stage, queue, request));
        }
    }

    pub(super) fn submitted(self, queue: u64, request: &Request, sequence: u64) {
        if self.active() {
            let _ = hitch_history::record(submitted_event(self, queue, request, sequence));
        }
    }

    pub(super) fn dropped(self, queue: u64, request: &Request, reason: u64) {
        if self.active() {
            let _ = hitch_history::record(dropped_event(self, queue, request, reason));
        }
    }
}

pub(super) fn null_request(id: u64) {
    if id == 0 { return; }
    let mut event = Event {
        domain: DOMAIN, stage: ENQUEUE_CALL, request_id: id, file_id: 0,
        known: REQUEST_ID, values: [0; 8], status: 0,
    };
    let _ = hitch_history::record(event);
    event.stage = DROPPED;
    event.values[7] = NULL_REQUEST;
    event.known |= DROP_REASON;
    let _ = hitch_history::record(event);
}

fn encode(id: Identity, stage: u16, queue: u64, request: &Request) -> Event {
    let memory = request.options & MEMORY_SOURCE != 0;
    let pages = request.options & PAGE_DESTINATION != 0;
    Event {
        domain: DOMAIN, stage, request_id: id.request, file_id: 0,
        known: REQUEST_ID | QUEUE_ID | REQUESTED_SIZES | DESTINATION | OPTIONS
            | if !memory { FILE_OFFSET } else { 0 }
            | if pages { PAGE_OFFSET } else { 0 },
        values: [queue, request.offset,
            u64::from(request.source_size) | (u64::from(request.destination_size) << 32),
            request.destination as u64, request.options,
            if pages { request.page_offset & 0xffff } else { 0 }, 0, 0],
        status: 0,
    }
}

fn submitted_event(id: Identity, queue: u64, request: &Request, sequence: u64) -> Event {
    let mut event = encode(id, SUBMIT, queue, request);
    event.values[6] = sequence;
    event.known |= SUBMIT_SEQUENCE;
    event
}

fn dropped_event(id: Identity, queue: u64, request: &Request, reason: u64) -> Event {
    let mut event = encode(id, DROPPED, queue, request);
    event.values[7] = reason;
    event.known |= DROP_REASON;
    event
}

#[derive(Clone, Copy)]
struct Accounting {
    base: Event,
    file: u64,
    file_bytes: Option<u64>,
    fill_attempted: bool,
    filled: Option<u64>,
}

impl Accounting {
    fn new(memory: bool, base: Event) -> Self {
        Self { base, file: 0, file_bytes: if memory { None } else { Some(0) }, fill_attempted: false, filled: None }
    }

    fn completed(self, success: bool) -> (u64, Option<u64>, Option<u64>) {
        let output = if success { self.filled.or(Some(0)) }
            else if self.fill_attempted { None } else { Some(0) };
        (self.file, self.file_bytes, output)
    }
}

thread_local! {
    static ACCOUNTING: Cell<Option<Accounting>> = const { Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    static ACCESS_TEST_SINK: std::cell::RefCell<Option<Vec<Event>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
struct AccessCapture {
    previous: Option<Vec<Event>>,
    active: bool,
}

#[cfg(test)]
impl AccessCapture {
    fn new() -> Self {
        Self { previous: ACCESS_TEST_SINK.with(|slot| slot.replace(Some(Vec::new()))), active: true }
    }

    fn finish(mut self) -> Vec<Event> {
        let events = ACCESS_TEST_SINK.with(|slot| slot.replace(self.previous.take())).unwrap();
        self.active = false;
        events
    }
}

#[cfg(test)]
impl Drop for AccessCapture {
    fn drop(&mut self) {
        if self.active {
            let _ = ACCESS_TEST_SINK.with(|slot| slot.replace(self.previous.take()));
        }
    }
}

struct Scope(Option<Accounting>);

impl Drop for Scope {
    fn drop(&mut self) {
        ACCOUNTING.with(|slot| slot.set(self.0));
    }
}

#[inline]
fn account(mut change: impl FnMut(&mut Accounting)) {
    #[cfg(not(test))]
    if !enabled() { return; }
    #[cfg(test)]
    if !enabled() && ACCOUNTING.with(|slot| slot.get().is_none()) { return; }
    ACCOUNTING.with(|slot| {
        if let Some(mut counts) = slot.get() {
            change(&mut counts);
            slot.set(Some(counts));
        }
    });
}

pub(super) fn read_bytes(bytes: usize) {
    account(|counts| counts.file_bytes = counts.file_bytes.and_then(|n| n.checked_add(bytes as u64)));
}

pub(super) fn reading_file(file: FileId) {
    let mut access = None;
    account(|counts| {
        if counts.file != file.0 {
            counts.file = file.0;
            if file.0 != 0 {
                let mut event = counts.base;
                event.stage = FILE_ACCESS;
                event.file_id = file.0;
                event.known |= FILE_ID;
                access = Some(event);
            }
        }
    });
    if let Some(event) = access {
        #[cfg(test)]
        if ACCESS_TEST_SINK.with(|slot| {
            let mut sink = slot.borrow_mut();
            if let Some(events) = sink.as_mut() { events.push(event); true } else { false }
        }) { return; }
        let _ = hitch_history::record(event);
    }
}

pub(super) fn fill_started() {
    account(|counts| {
        counts.fill_attempted = true;
        counts.filled = None;
    });
}

pub(super) fn fill_finished(result: &Result<usize, HRESULT>) {
    account(|counts| counts.filled = result.as_ref().ok().map(|&n| n as u64));
}

fn run_to(
    id: Identity, queue: u64, request: &Request,
    mut sink: impl FnMut(Event), execute: impl FnOnce() -> Result<(), HRESULT>,
) -> Result<(), HRESULT> {
    if !id.active() { return execute(); }
    let start = encode(id, START, queue, request);
    sink(start);
    #[cfg(test)]
    let access = AccessCapture::new();
    let scope = Scope(ACCOUNTING.with(|slot| slot.replace(Some(Accounting::new(request.options & MEMORY_SOURCE != 0, start)))));
    let result = execute();
    let (file_id, file, output) = ACCOUNTING.with(|slot| slot.get().unwrap().completed(result.is_ok()));
    drop(scope);
    #[cfg(test)]
    for event in access.finish() { sink(event); }
    let mut event = encode(id, COMPLETE, queue, request);
    event.status = result.err().unwrap_or(0);
    event.known |= STATUS;
    if file_id != 0 { event.file_id = file_id; event.known |= FILE_ID; }
    if let Some(bytes) = file { event.values[6] = bytes; event.known |= FILE_BYTES; }
    if let Some(bytes) = output { event.values[7] = bytes; event.known |= OUTPUT_BYTES; }
    sink(event);
    result
}

pub(super) fn run(
    id: Identity, queue: u64, request: &Request, execute: impl FnOnce() -> Result<(), HRESULT>,
) -> Result<(), HRESULT> {
    run_to(id, queue, request, |event| { let _ = hitch_history::record(event); }, execute)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use super::super::{BCPACK, END_OF_FILE, E_INVALIDARG, E_NOTIMPL, FILE_VTABLE,
        File, Files, INVALID_DATA, Instance, Io, Object, S_OK, ZLIB, execute};

    fn request(options: u64, source: *const u8, source_size: u32, out: &mut [u8]) -> Request {
        Request { options, destination: out.as_mut_ptr().cast(), page_offset: 0,
            destination_size: out.len() as u32, source: source.cast(), offset: 0, source_size,
            intermediate_size: 0, tag: 0, name: std::ptr::null() }
    }

    fn observed(request: &Request) -> (Result<(), HRESULT>, Vec<Event>) {
        let mut events = Vec::new();
        let result = run_to(Identity::new(71), 8, request,
            |event| events.push(event), || execute(request));
        (result, events)
    }

    #[test]
    fn history_raw_short_output_is_not_destination_capacity() {
        let source = b"hello";
        let mut out = [0xa5; 16];
        let r = request(MEMORY_SOURCE, source.as_ptr(), source.len() as u32, &mut out);
        let (result, events) = observed(&r);
        assert_eq!(result, Ok(()));
        assert_eq!(&out[..5], source);
        assert!(out[5..].iter().all(|&b| b == 0xa5));
        let done = events.last().unwrap();
        assert_eq!(done.values[7], 5);
        assert_ne!(done.known & OUTPUT_BYTES, 0);
        assert_eq!(done.known & FILE_BYTES, 0, "memory copies are not file reads");
    }

    #[test]
    fn history_valid_short_zlib_reports_produced_length() {
        let source = [0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00, 0x06, 0x2c, 0x02, 0x15];
        let mut out = [0xa5; 32];
        let r = request(MEMORY_SOURCE | ZLIB, source.as_ptr(), source.len() as u32, &mut out);
        let (result, events) = observed(&r);
        assert_eq!(result, Ok(()));
        assert_eq!(&out[..5], b"hello");
        let done = events.last().unwrap();
        assert_eq!((done.values[7], done.status), (5, S_OK));
        assert_ne!(done.known & OUTPUT_BYTES, 0);
    }

    #[test]
    fn history_partial_eof_counts_payload_but_leaves_commit_unknown() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"abc").unwrap();
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE),
            File { files: Files::new(file, Io::One), history: FileId(19) });
        let mut out = [0xa5; 5];
        let mut r = request(0, file.cast(), 5, &mut out);
        let (result, events) = observed(&r);
        assert_eq!(result, Err(END_OF_FILE));
        assert_eq!(&out[..3], b"abc");
        let done = events.last().unwrap();
        assert_eq!(done.values[6], 3);
        assert_ne!(done.known & FILE_BYTES, 0);
        assert_eq!(done.file_id, 19);
        assert_ne!(done.known & FILE_ID, 0);
        assert_eq!(done.known & OUTPUT_BYTES, 0);
        assert_eq!(done.status, END_OF_FILE);
        r.source_size = 3;
        let (result, events) = observed(&r);
        assert_eq!(result, Ok(()));
        let done = events.last().unwrap();
        assert_eq!((done.file_id, done.values[6], done.values[7]), (19, 3, 3));
        assert_eq!(done.known & (FILE_BYTES | OUTPUT_BYTES), FILE_BYTES | OUTPUT_BYTES);
        drop(unsafe { Box::from_raw(file.cast::<Instance<File>>()) });
    }

    #[test]
    fn history_failure_before_fill_establishes_zero_output() {
        let mut out = [0xa5; 5];
        let r = request(MEMORY_SOURCE | (1 << 63), b"abc".as_ptr(), 3, &mut out);
        let (result, events) = observed(&r);
        assert_eq!(result, Err(E_NOTIMPL));
        assert_eq!(out, [0xa5; 5]);
        assert_eq!(events.last().unwrap().values[7], 0);
        assert_ne!(events.last().unwrap().known & OUTPUT_BYTES, 0);
    }

    #[test]
    fn history_failed_commit_and_repeated_fills_keep_distinct_counts() {
        let mut out = [0; 4];
        let r = request(0, std::ptr::null(), 4, &mut out);
        for success in [false, true] {
            let mut events = Vec::new();
            let result = run_to(Identity::new(91), 8, &r, |e| events.push(e), || {
                for _ in 0..3 {
                    reading_file(FileId(19));
                    read_bytes(4);
                    fill_started();
                    fill_finished(&Ok(4));
                }
                if success { Ok(()) } else { Err(E_INVALIDARG) }
            });
            assert_eq!(result.is_ok(), success);
            let done = events.last().unwrap();
            assert_eq!((done.file_id, done.values[6]), (19, 12));
            assert_ne!(done.known & FILE_BYTES, 0);
            assert_eq!(done.known & OUTPUT_BYTES != 0, success);
            if success { assert_eq!(done.values[7], 4); }
        }
    }

    #[test]
    fn history_request_value_layout_preserves_full_width_fields() {
        let mut out = [0; 1];
        let mut r = request(PAGE_DESTINATION | (1 << 63), std::ptr::null(), u32::MAX, &mut out);
        r.offset = u64::MAX - 3;
        r.page_offset = 0xabc1_2345;
        r.destination_size = 0x8765_4321;
        let event = encode(Identity::new(17), ACCEPTED, 3, &r);
        assert_eq!((event.domain, event.stage, event.request_id, event.file_id), (1, 4, 17, 0));
        assert_eq!(event.values, [3, u64::MAX - 3, 0x8765_4321_ffff_ffff,
            out.as_ptr() as u64, PAGE_DESTINATION | (1 << 63), 0x2345, 0, 0]);
        assert_eq!(event.known & (FILE_BYTES | OUTPUT_BYTES | STATUS | SUBMIT_SEQUENCE), 0);
        assert_eq!(event.known & FILE_ID, 0, "the File has not been accessed");
    }

    #[test]
    fn history_submit_and_drop_do_not_invent_actual_bytes_or_success() {
        assert_eq!([FILE_OPEN, FILE_CLOSE, ENQUEUE_CALL, ACCEPTED, SUBMIT, START, COMPLETE, DROPPED, FILE_ACCESS],
            [1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let mut out = [0; 1];
        let r = request(0, std::ptr::null(), 0, &mut out);
        let id = Identity::new(81);
        let submit = submitted_event(id, 9, &r, u64::MAX - 1);
        assert_eq!((submit.stage, submit.values[6]), (5, u64::MAX - 1));
        assert_ne!(submit.known & SUBMIT_SEQUENCE, 0);
        assert_eq!(submit.known & (FILE_BYTES | OUTPUT_BYTES | STATUS), 0);
        let drop = dropped_event(id, 9, &r, CLOSE_SUBMITTED);
        assert_eq!((drop.stage, drop.values[7]), (8, CLOSE_SUBMITTED));
        assert_ne!(drop.known & DROP_REASON, 0);
        assert_eq!(drop.known & (FILE_BYTES | OUTPUT_BYTES | STATUS), 0);
    }

    #[test]
    fn history_does_not_access_invalid_source_before_existing_rejections() {
        let mut out = [0xa5; 4];
        let bad = std::ptr::without_provenance::<u8>(1);
        let mut r = request(0, bad, 4, &mut out);
        r.destination = std::ptr::null_mut();
        let (result, events) = observed(&r);
        assert_eq!(result, Err(E_INVALIDARG));
        assert_eq!(events.last().unwrap().known & FILE_ID, 0);
        r.destination = out.as_mut_ptr().cast();
        r.options = 1 << 63;
        let (result, events) = observed(&r);
        assert_eq!(result, Err(E_NOTIMPL));
        assert_eq!(events.last().unwrap().known & FILE_ID, 0);
        assert_eq!(out, [0xa5; 4]);
    }

    #[test]
    fn history_pre_read_table_failure_keeps_file_unknown_without_dereference() {
        let mut out = [0xa5; 4];
        let r = request(BCPACK & 2, std::ptr::without_provenance(1), 4, &mut out);
        let mut events = Vec::new();
        let result = run_to(Identity::new(77), 8, &r, |e| events.push(e), || Err(INVALID_DATA));
        assert_eq!(result, Err(INVALID_DATA));
        let done = events.last().unwrap();
        assert_eq!(done.known & FILE_ID, 0);
        assert_ne!(done.known & OUTPUT_BYTES, 0);
        assert_eq!((done.values[6], done.values[7]), (0, 0));
        assert_eq!(out, [0xa5; 4]);
    }

    #[test]
    fn history_file_identity_is_published_before_injected_read_failure() {
        let mut out = [0; 4];
        let r = request(0, std::ptr::without_provenance(1), 4, &mut out);
        let mut events = Vec::new();
        let result = run_to(Identity::new(71), 8, &r, |e| events.push(e), || {
            reading_file(FileId(19));
            reading_file(FileId(19));
            ACCESS_TEST_SINK.with(|slot| {
                let sink = slot.borrow();
                let access = sink.as_ref().unwrap();
                assert_eq!(access.len(), 1);
                assert_eq!((access[0].stage, access[0].request_id, access[0].file_id), (9, 71, 19));
                assert_ne!(access[0].known & FILE_ID, 0);
                assert_eq!(access[0].known & (FILE_BYTES | OUTPUT_BYTES | STATUS), 0);
            });
            Err(E_INVALIDARG)
        });
        assert_eq!(result, Err(E_INVALIDARG));
        assert_eq!(events.iter().map(|e| e.stage).collect::<Vec<_>>(), [START, FILE_ACCESS, COMPLETE]);
        assert_eq!(events.last().unwrap().file_id, 19);
    }

    #[test]
    fn history_ids_and_exact_path_generation_do_not_follow_addresses() {
        let counter = AtomicU64::new(1);
        let first = FileId(next(&counter));
        let second = FileId(next(&counter));
        let a = file_event(FILE_OPEN, first, Some(0x1234), Some(S_OK));
        let b = file_event(FILE_OPEN, second, Some(0x1234), Some(S_OK));
        assert_ne!(a.file_id, b.file_id);
        assert_eq!((a.values[0], b.values[0]), (a.file_id, b.file_id));
        assert_eq!(file_event(FILE_CLOSE, first, None, None).known & STATUS, 0);
        let units = [b'C' as u16, b':' as u16, b'\\' as u16, 0xd800, b'x' as u16];
        assert_eq!(path_from_units(&units).as_os_str().encode_wide().collect::<Vec<_>>(), units);
        let exhausted = AtomicU64::new(u64::MAX);
        assert_eq!((next(&exhausted), next(&exhausted)), (0, 0));
    }

    #[test]
    fn history_disabled_identity_executes_without_events_or_tls_scope() {
        let mut out = [0; 1];
        let r = request(MEMORY_SOURCE, b"x".as_ptr(), 1, &mut out);
        let mut events = Vec::new();
        let result = run_to(Identity::default(), 1, &r, |event| events.push(event), || {
            assert!(ACCOUNTING.with(|slot| slot.get().is_none()));
            execute(&r)
        });
        assert_eq!(result, Ok(()));
        assert_eq!(out, *b"x");
        assert!(events.is_empty());
    }
}
