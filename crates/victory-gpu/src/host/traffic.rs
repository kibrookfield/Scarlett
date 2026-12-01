use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
struct Moved {
    bytes: [u64; 2],
    pieces: [HashSet<u32>; 2],
}

pub(super) const UP: usize = 0;
pub(super) const FETCHED: usize = 1;

static MOVED: Mutex<Option<HashMap<(u64, u64), Moved>>> = Mutex::new(None);
static ENABLED: OnceLock<bool> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);
const MAX_SPANS: usize = 4096;

pub(super) fn enabled() -> bool {
    *ENABLED.get_or_init(|| cfg!(feature = "diagnostics")
        || std::env::var_os("VICTORY_BUFFER_TRAFFIC").is_some_and(|v| v == "1"))
}

pub(super) fn moved(way: usize, span: (u64, u64), ranges: impl Iterator<Item = (usize, usize)>) {
    if !enabled() { return; }
    let mut all = MOVED.lock().unwrap_or_else(|e| e.into_inner());
    let all = all.get_or_insert_with(Default::default);
    if all.len() >= MAX_SPANS && !all.contains_key(&span) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let m = all.entry(span).or_default();
    let mut last = u32::MAX;
    for (from, to) in ranges.filter(|r| r.0 < r.1) {
        m.bytes[way] += (to - from) as u64;
        let (first, end) = ((from >> 16) as u32, ((to - 1) >> 16) as u32);
        if (first, end) != (last, last) {
            m.pieces[way].extend(first..=end);
        }
        last = end;
    }
}

pub(super) fn line(frames: f64) {
    if !enabled() { return; }
    tracing::info!(target: "buffer_traffic", dropped_observations = DROPPED.swap(0, Ordering::Relaxed),
        "bounded span attribution; addresses are not physical ownership proof");
    let all = MOVED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_by_key(|(_, m)| std::cmp::Reverse(m.bytes[0] + m.bytes[1]));
    let mb = |b: u64| b as f64 / 1e6 / frames.max(1.0);
    let sum = |way: usize| all.iter().map(|(_, m)| m.bytes[way]).sum::<u64>();
    let family = |way: usize| all.iter()
        .filter(|((_, bytes), _)| (21_045_760..21_111_296).contains(bytes))
        .map(|(_, m)| m.bytes[way]).sum::<u64>();
    tracing::info!(target: "buffer_traffic", upload_bytes = family(UP),
        fetched_bytes = family(FETCHED), interval_frames = frames,
        "FidelityFX-sized spans; join creator records to establish class identity");
    let only = |way: usize| all.iter().filter(|(_, m)| m.bytes[1 - way] == 0).map(|(_, m)| m.bytes[way]).sum::<u64>();
    tracing::info!(
        "landings in title memory looked at by refreshes per frame (VICTORY_LAND_ECHO=0: sent up): {:.1} MB held already and left, \
         {:.1} MB the title's too",
        mb(crate::shadow::ECHO[0].swap(0, std::sync::atomic::Ordering::Relaxed)),
        mb(crate::shadow::ECHO[1].swap(0, std::sync::atomic::Ordering::Relaxed)),
    );
    tracing::info!(
        "bytes of host copies over the bus per frame: {:.1} MB up ({:.1} of copies nothing was fetched from), {:.1} MB fetched \
         ({:.1} of copies nothing was sent up to), {} copies; the most:",
        mb(sum(UP)),
        mb(only(UP)),
        mb(sum(FETCHED)),
        mb(only(FETCHED)),
        all.len()
    );
    for ((start, len), m) in all.into_iter().take(8) {
        let both = m.pieces[0].intersection(&m.pieces[1]).count();
        tracing::info!(target: "buffer_traffic", span_start = start, span_bytes = len,
            upload_bytes = m.bytes[UP], fetched_bytes = m.bytes[FETCHED], observed_frames = frames,
            upload_pieces = m.pieces[UP].len(), fetched_pieces = m.pieces[FETCHED].len(),
            "recorded native buffer transfer bytes in this interval");
        tracing::info!(
            "  {start:#x}+{len:#x}: {:.2} MB up in {} different pieces, {:.2} MB fetched in {}, {both} of them both ways",
            mb(m.bytes[0]),
            m.pieces[0].len(),
            mb(m.bytes[1]),
            m.pieces[1].len()
        );
    }
}
