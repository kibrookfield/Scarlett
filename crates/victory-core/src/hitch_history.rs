use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, TryLockError};

use serde::Serialize;

const DEFAULT_RECORDS: usize = 32768;
const MAX_RECORDS: usize = 65536;
const MAX_FILES: usize = 512;
const MAX_PATH_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Event {
    pub domain: u16,
    pub stage: u16,
    pub request_id: u64,
    pub file_id: u64,
    pub known: u64,
    pub values: [u64; 8],
    pub status: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Record {
    pub sequence: u64,
    pub qpc: u64,
    pub qpc_frequency: u64,
    pub tid: u32,
    pub qpc_valid: bool,
    pub tid_valid: bool,
    pub event: Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathEncoding {
    WindowsUtf16Le,
    PlatformBytes,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FileMetadata {
    pub file_id: u64,
    pub generation: u64,
    pub encoding: PathEncoding,
    pub path_bytes: Vec<u8>,
    pub original_bytes_len: usize,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct QpcRange {
    pub first: u64,
    pub last: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SequenceRange {
    pub first: u64,
    pub last: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub overwritten: u64,
    pub contention_dropped: u64,
    pub invalid_clock: u64,
    pub sequence_exhausted: u64,
    pub poisoned_dropped: u64,
    pub file_contention_dropped: u64,
    pub file_truncations: u64,
    pub file_evictions: u64,
    pub file_conflicts: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Coverage {
    pub disabled: bool,
    pub history_overwritten: bool,
    pub since_precedes_retained: bool,
    pub budget_censored: bool,
    pub clock_censored: bool,
    pub contention_loss: bool,
    pub metadata_censored: bool,
    pub poisoned: bool,
    pub sequence_exhausted: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub enabled: bool,
    pub capacity: usize,
    pub requested_since_qpc: Option<u64>,
    pub requested_max_records: usize,
    pub effective_max_records: usize,
    pub retained_records: usize,
    pub eligible_records: usize,
    pub filtered_before_since: usize,
    pub omitted_by_budget: usize,
    pub unplaced_records: usize,
    pub retained_qpc_range: Option<QpcRange>,
    pub actual_qpc_range: Option<QpcRange>,
    pub sequence_range: Option<SequenceRange>,
    pub records: Vec<Record>,
    pub files: Vec<FileMetadata>,
    pub counts: Counts,
    pub coverage: Coverage,
}

#[derive(Clone, Copy, Default)]
struct Stamp {
    qpc: u64,
    frequency: u64,
    tid: u32,
    qpc_valid: bool,
    tid_valid: bool,
}

struct State {
    records: Box<[Option<Record>]>,
    next: usize,
    len: usize,
    next_sequence: Option<u64>,
    last_valid_qpc: Option<u64>,
    overwritten: u64,
    files: Vec<FileMetadata>,
    file_capacity: usize,
    next_file: usize,
    file_truncations: u64,
    file_evictions: u64,
    file_conflicts: u64,
}

impl State {
    fn records(&self) -> impl Iterator<Item = &Record> {
        let capacity = self.records.len();
        let first = (self.next + capacity - self.len) % capacity;
        (0..self.len).filter_map(move |i| self.records[(first + i) % capacity].as_ref())
    }
}

struct History {
    state: Mutex<State>,
    contention_dropped: AtomicU64,
    invalid_clock: AtomicU64,
    sequence_exhausted: AtomicU64,
    poisoned_dropped: AtomicU64,
    file_contention_dropped: AtomicU64,
}

impl History {
    fn new(capacity: usize, file_capacity: usize) -> Self {
        Self {
            state: Mutex::new(State {
                records: vec![None; capacity.clamp(1, MAX_RECORDS)].into_boxed_slice(),
                next: 0,
                len: 0,
                next_sequence: Some(1),
                last_valid_qpc: None,
                overwritten: 0,
                files: Vec::with_capacity(file_capacity.clamp(1, MAX_FILES)),
                file_capacity: file_capacity.clamp(1, MAX_FILES),
                next_file: 0,
                file_truncations: 0,
                file_evictions: 0,
                file_conflicts: 0,
            }),
            contention_dropped: AtomicU64::new(0),
            invalid_clock: AtomicU64::new(0),
            sequence_exhausted: AtomicU64::new(0),
            poisoned_dropped: AtomicU64::new(0),
            file_contention_dropped: AtomicU64::new(0),
        }
    }

    fn record_with(&self, event: Event, clock: impl FnOnce() -> Stamp) -> Option<u64> {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
                self.contention_dropped.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            Err(TryLockError::Poisoned(_)) => {
                self.poisoned_dropped.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let Some(sequence) = state.next_sequence else {
            self.sequence_exhausted.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let stamp = clock();
        let valid = stamp.qpc_valid && stamp.qpc > 0 && stamp.frequency > 0
            && state.last_valid_qpc.is_none_or(|last| stamp.qpc >= last);
        if valid {
            state.last_valid_qpc = Some(stamp.qpc);
        } else {
            self.invalid_clock.fetch_add(1, Ordering::Relaxed);
        }
        let record = Record {
            sequence,
            qpc: stamp.qpc,
            qpc_frequency: stamp.frequency,
            tid: stamp.tid,
            qpc_valid: valid,
            tid_valid: stamp.tid_valid && stamp.tid != 0,
            event,
        };
        let at = state.next;
        state.records[at] = Some(record);
        state.next = (at + 1) % state.records.len();
        if state.len == state.records.len() {
            state.overwritten += 1;
        } else {
            state.len += 1;
        }
        state.next_sequence = sequence.checked_add(1);
        Some(sequence)
    }

    fn note_file(&self, file_id: u64, generation: u64, path: &Path) -> bool {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
                self.file_contention_dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            Err(TryLockError::Poisoned(_)) => {
                self.poisoned_dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        };
        let metadata = path_metadata(file_id, generation, path);
        if let Some(existing) = state.files.iter().find(|f| f.file_id == file_id) {
            if existing == &metadata {
                return true;
            }
            state.file_conflicts += 1;
            return false;
        }
        state.file_truncations += u64::from(metadata.truncated);
        if state.files.len() < state.file_capacity {
            state.files.push(metadata);
        } else {
            let at = state.next_file;
            state.files[at] = metadata;
            state.next_file = (at + 1) % state.file_capacity;
            state.file_evictions += 1;
        }
        true
    }

    fn snapshot(&self, since: Option<u64>, maximum: usize) -> Snapshot {
        let (state, poisoned) = match self.state.lock() {
            Ok(state) => (state, false),
            Err(error) => (error.into_inner(), true),
        };
        let eligible = |r: &&Record| !r.qpc_valid || since.is_none_or(|since| r.qpc >= since);
        let eligible_records = state.records().filter(eligible).count();
        let effective = maximum.min(state.records.len());
        let omitted = eligible_records.saturating_sub(effective);
        let records: Vec<Record> = state.records().filter(eligible).skip(omitted).copied().collect();
        let retained_qpc_range = qpc_range(state.records());
        let actual_qpc_range = qpc_range(records.iter());
        let sequence_range = records.first().zip(records.last()).map(|(a, b)| SequenceRange { first: a.sequence, last: b.sequence });
        let counts = Counts {
            overwritten: state.overwritten,
            contention_dropped: self.contention_dropped.load(Ordering::Relaxed),
            invalid_clock: self.invalid_clock.load(Ordering::Relaxed),
            sequence_exhausted: self.sequence_exhausted.load(Ordering::Relaxed),
            poisoned_dropped: self.poisoned_dropped.load(Ordering::Relaxed),
            file_contention_dropped: self.file_contention_dropped.load(Ordering::Relaxed),
            file_truncations: state.file_truncations,
            file_evictions: state.file_evictions,
            file_conflicts: state.file_conflicts,
        };
        Snapshot {
            enabled: true,
            capacity: state.records.len(),
            requested_since_qpc: since,
            requested_max_records: maximum,
            effective_max_records: effective,
            retained_records: state.len,
            eligible_records,
            filtered_before_since: state.len - eligible_records,
            omitted_by_budget: omitted,
            unplaced_records: records.iter().filter(|r| !r.qpc_valid).count(),
            retained_qpc_range,
            actual_qpc_range,
            sequence_range,
            files: state.files.clone(),
            coverage: Coverage {
                disabled: false,
                history_overwritten: counts.overwritten > 0,
                since_precedes_retained: counts.overwritten > 0 && match (since, retained_qpc_range) {
                    (Some(since), Some(range)) => since < range.first,
                    _ => true,
                },
                budget_censored: omitted > 0,
                clock_censored: counts.invalid_clock > 0,
                contention_loss: counts.contention_dropped > 0,
                metadata_censored: counts.file_truncations > 0 || counts.file_evictions > 0
                    || counts.file_conflicts > 0 || counts.file_contention_dropped > 0,
                poisoned: poisoned || counts.poisoned_dropped > 0,
                sequence_exhausted: counts.sequence_exhausted > 0,
            },
            counts,
            records,
        }
    }
}

fn qpc_range<'a>(records: impl Iterator<Item = &'a Record>) -> Option<QpcRange> {
    records.filter(|r| r.qpc_valid).fold(None, |range, r| {
        Some(match range {
            Some(QpcRange { first, last }) => QpcRange { first: first.min(r.qpc), last: last.max(r.qpc) },
            None => QpcRange { first: r.qpc, last: r.qpc },
        })
    })
}

fn path_metadata(file_id: u64, generation: u64, path: &Path) -> FileMetadata {
    #[cfg(windows)]
    let (encoding, bytes, original_bytes_len) = {
        use std::os::windows::ffi::OsStrExt;
        let mut bytes = Vec::with_capacity(MAX_PATH_BYTES);
        let mut len = 0;
        for word in path.as_os_str().encode_wide() {
            len += 2;
            if bytes.len() < MAX_PATH_BYTES {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
        }
        (PathEncoding::WindowsUtf16Le, bytes, len)
    };
    #[cfg(not(windows))]
    let (encoding, bytes, original_bytes_len) = {
        let bytes = path.as_os_str().as_encoded_bytes();
        (PathEncoding::PlatformBytes, bytes[..bytes.len().min(MAX_PATH_BYTES)].to_vec(), bytes.len())
    };
    FileMetadata { file_id, generation, truncated: original_bytes_len > bytes.len(), path_bytes: bytes, original_bytes_len, encoding }
}

fn configured_capacity(value: Option<&str>) -> usize {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(DEFAULT_RECORDS).clamp(1, MAX_RECORDS)
}

fn history() -> Option<&'static History> {
    static HISTORY: OnceLock<Option<History>> = OnceLock::new();
    HISTORY.get_or_init(|| {
        if std::env::var_os("VICTORY_HITCH_TRACE").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return None;
        }
        let capacity = std::env::var("VICTORY_HITCH_TRACE_RECORDS").ok();
        Some(History::new(configured_capacity(capacity.as_deref()), MAX_FILES))
    }).as_ref()
}

pub fn record(event: Event) -> Option<u64> {
    history()?.record_with(event, stamp)
}

pub fn note_file(file_id: u64, generation: u64, path: &Path) -> bool {
    history().is_some_and(|history| history.note_file(file_id, generation, path))
}

pub fn snapshot(since_qpc: Option<u64>, max_records: usize) -> Snapshot {
    if let Some(history) = history() {
        return history.snapshot(since_qpc, max_records);
    }
    Snapshot {
        enabled: false, capacity: 0, requested_since_qpc: since_qpc, requested_max_records: max_records,
        effective_max_records: 0, retained_records: 0, eligible_records: 0, filtered_before_since: 0,
        omitted_by_budget: 0, unplaced_records: 0, retained_qpc_range: None, actual_qpc_range: None,
        sequence_range: None, records: Vec::new(), files: Vec::new(), counts: Counts::default(),
        coverage: Coverage { disabled: true, ..Coverage::default() },
    }
}

#[cfg(windows)]
fn stamp() -> Stamp {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(value: *mut i64) -> i32;
        fn QueryPerformanceFrequency(value: *mut i64) -> i32;
        fn GetCurrentThreadId() -> u32;
    }
    static FREQUENCY: OnceLock<Option<u64>> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut value = 0;
        (unsafe { QueryPerformanceFrequency(&mut value) } != 0 && value > 0).then_some(value as u64)
    });
    let mut value = 0;
    let (valid, tid) = unsafe { (QueryPerformanceCounter(&mut value) != 0, GetCurrentThreadId()) };
    Stamp { qpc: value.max(0) as u64, frequency: frequency.unwrap_or(0), tid,
        qpc_valid: valid && value > 0 && frequency.is_some(), tid_valid: tid != 0 }
}

#[cfg(not(windows))]
fn stamp() -> Stamp {
    Stamp::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> Event {
        Event { domain: u16::MAX, stage: 7, request_id: 91, file_id: 42, known: u64::MAX,
            values: [0, 1, 2, 3, 4, 5, 6, u64::MAX], status: 0x8000_4001u32 as i32 }
    }

    fn clock(qpc: u64) -> Stamp {
        Stamp { qpc, frequency: 10_000_000, tid: 31, qpc_valid: true, tid_valid: true }
    }

    #[test]
    fn wrap_budget_filter_and_payload_are_explicit() {
        let history = History::new(3, 2);
        for qpc in 1..=5 { assert_eq!(history.record_with(event(), || clock(qpc)), Some(qpc)); }
        let all = history.snapshot(None, usize::MAX);
        assert_eq!(all.records.iter().map(|r| r.sequence).collect::<Vec<_>>(), [3, 4, 5]);
        assert_eq!(all.counts.overwritten, 2);
        assert_eq!(all.capacity, 3);
        assert!(all.coverage.since_precedes_retained);
        assert_eq!(all.records[0].event, event());
        assert_eq!(all.retained_qpc_range, Some(QpcRange { first: 3, last: 5 }));
        let filtered = history.snapshot(Some(4), 1);
        assert_eq!(filtered.records[0].sequence, 5);
        assert_eq!(filtered.eligible_records, 2);
        assert_eq!(filtered.filtered_before_since, 1);
        assert_eq!(filtered.omitted_by_budget, 1);
        assert!(filtered.coverage.budget_censored);
        assert!(!filtered.coverage.since_precedes_retained);
        assert_eq!(filtered.actual_qpc_range, Some(QpcRange { first: 5, last: 5 }));
        let empty = history.snapshot(Some(9), 0);
        assert!(empty.records.is_empty());
        assert_eq!(empty.actual_qpc_range, None);
        assert_eq!(empty.requested_since_qpc, Some(9));
        assert_eq!(empty.requested_max_records, 0);
        let zero_budget = history.snapshot(None, 0);
        assert!(zero_budget.records.is_empty());
        assert_eq!(zero_budget.omitted_by_budget, 3);
        assert!(zero_budget.coverage.budget_censored);
    }

    #[test]
    fn unknown_clock_is_not_silently_time_filtered_or_marked_known() {
        let history = History::new(4, 1);
        history.record_with(event(), Stamp::default);
        history.record_with(event(), || clock(10));
        history.record_with(event(), || clock(9));
        let snapshot = history.snapshot(Some(11), 4);
        assert_eq!(snapshot.records.len(), 2);
        assert_eq!(snapshot.unplaced_records, 2);
        assert_eq!(snapshot.counts.invalid_clock, 2);
        assert!(snapshot.coverage.clock_censored);
        assert_eq!(snapshot.actual_qpc_range, None);
        assert!(!snapshot.records[0].qpc_valid);
        assert!(!snapshot.records[0].tid_valid);
        assert_eq!(snapshot.records[1].qpc, 9);
        assert!(snapshot.records[1].tid_valid);
        assert_eq!(snapshot.records[0].event.known, u64::MAX);
    }

    #[test]
    fn contended_producers_drop_without_reading_clock_or_path() {
        let history = History::new(1, 1);
        let guard = history.state.lock().unwrap();
        assert_eq!(history.record_with(event(), || panic!("clock called while contended")), None);
        assert!(!history.note_file(1, 0, Path::new("unused")));
        drop(guard);
        let snapshot = history.snapshot(None, 1);
        assert_eq!(snapshot.counts.contention_dropped, 1);
        assert_eq!(snapshot.counts.file_contention_dropped, 1);
        assert!(snapshot.coverage.contention_loss);
        assert!(snapshot.coverage.metadata_censored);
    }

    #[test]
    fn metadata_is_bounded_and_identity_rebinding_is_rejected() {
        let history = History::new(1, 2);
        assert!(history.note_file(1, 7, Path::new("first")));
        assert!(history.note_file(1, 7, Path::new("first")));
        assert!(!history.note_file(1, 8, Path::new("different")));
        assert!(history.note_file(2, 0, Path::new("second")));
        assert!(history.note_file(3, 0, Path::new("third")));
        let snapshot = history.snapshot(None, 1);
        assert_eq!(snapshot.files.len(), 2);
        assert!(!snapshot.files.iter().any(|f| f.file_id == 1));
        assert_eq!(snapshot.counts.file_evictions, 1);
        assert_eq!(snapshot.counts.file_conflicts, 1);
        assert!(snapshot.coverage.metadata_censored);
    }

    #[test]
    fn path_prefix_is_byte_exact_and_truncation_is_counted() {
        let history = History::new(1, 1);
        let path = "x".repeat(MAX_PATH_BYTES + 1);
        assert!(history.note_file(42, 99, Path::new(&path)));
        let snapshot = history.snapshot(None, 1);
        let file = &snapshot.files[0];
        assert_eq!(file.path_bytes.len(), MAX_PATH_BYTES);
        assert!(file.truncated);
        assert_eq!(file.generation, 99);
        assert_eq!(snapshot.counts.file_truncations, 1);
        #[cfg(windows)] {
            assert_eq!(file.encoding, PathEncoding::WindowsUtf16Le);
            assert_eq!(file.original_bytes_len, 2 * path.len());
            assert!(file.path_bytes.chunks_exact(2).all(|w| w == [b'x', 0]));
        }
        #[cfg(not(windows))] {
            assert_eq!(file.encoding, PathEncoding::PlatformBytes);
            assert_eq!(file.original_bytes_len, path.len());
            assert!(file.path_bytes.iter().all(|&b| b == b'x'));
        }
    }

    #[cfg(windows)]
    #[test]
    fn unpaired_windows_surrogates_are_retained_without_replacement() {
        use std::os::windows::ffi::OsStringExt;
        let path = std::ffi::OsString::from_wide(&[b'a' as u16, 0xd800, b'b' as u16]);
        let metadata = path_metadata(1, 0, Path::new(&path));
        assert_eq!(metadata.path_bytes, [b'a', 0, 0, 0xd8, b'b', 0]);
        assert!(!metadata.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn invalid_utf8_path_bytes_are_retained_without_replacement() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(&[b'a', 0xff, b'b']));
        assert_eq!(path_metadata(1, 0, path).path_bytes, [b'a', 0xff, b'b']);
    }

    #[test]
    fn capacity_and_sequence_exhaustion_never_grow_or_wrap() {
        assert_eq!(configured_capacity(None), DEFAULT_RECORDS);
        assert_eq!(configured_capacity(Some("invalid")), DEFAULT_RECORDS);
        assert_eq!(configured_capacity(Some("0")), 1);
        assert_eq!(configured_capacity(Some("999999")), MAX_RECORDS);
        let history = History::new(1, 1);
        history.state.lock().unwrap().next_sequence = Some(u64::MAX);
        assert_eq!(history.record_with(event(), || clock(1)), Some(u64::MAX));
        assert_eq!(history.record_with(event(), || clock(2)), None);
        let snapshot = history.snapshot(None, usize::MAX);
        assert_eq!(snapshot.capacity, 1);
        assert_eq!(snapshot.effective_max_records, 1);
        assert_eq!(snapshot.counts.sequence_exhausted, 1);
        assert!(snapshot.coverage.sequence_exhausted);
        assert_eq!(snapshot.records[0].event, event());
    }
}
