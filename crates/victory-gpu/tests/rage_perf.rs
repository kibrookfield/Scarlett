use victory_gpu::intercept;

use intercept::{BEGIN, END, Event};
use victory_gpu::intercept::rage_perf::Reporter;
use std::time::{Duration, Instant};

fn event(span: u64, end: bool) -> Event {
    Event {
        kind: 20, object: 42, address: span, length: if end { 37 } else { 0 },
        arg0: (99 << 32) | 1, arg1: 10_000_000, context: 0x021b6cd0,
        status: i32::from(end), flags: if end { END } else { BEGIN },
        ..Event::default()
    }
}

#[test]
fn cross_interval_span_and_loss_remain_distinct() {
    let now = Instant::now();
    let mut reporter = Reporter::new(7, 8, now);
    reporter.record(&event(1, false));
    assert!(reporter.poll(now + Duration::from_millis(999), 0).is_none());
    let first = reporter.poll(now + Duration::from_secs(1), 2).unwrap();
    assert_eq!((first.phases[0].starts, first.pending, first.native_loss), (1, 1, 2));
    reporter.record(&event(1, true));
    reporter.record(&event(2, true));
    let next = reporter.poll(now + Duration::from_secs(2), 2).unwrap();
    assert_eq!((next.instance, next.pid, next.interval.as_secs()), (7, 8, 1));
    assert_eq!(next.qpc_frequency, 10_000_000);
    assert_eq!((next.pending, next.phases[0].completions), (0, 2));
    assert_eq!((next.phases[0].wall_ticks, next.phases[0].max_ticks), (74, 37));
    assert_eq!(next.phases[0].unmatched_ends, 1);
    assert_eq!(next.phases[0].thread_ids, [99]);
}

#[test]
fn rejects_contract_drift_but_allows_provenance_bits() {
    let now = Instant::now();
    let mut reporter = Reporter::new(1, 2, now);
    let mut start = event(1, false);
    start.flags |= 1024;
    reporter.record(&start);
    for change in 0..7 {
        let mut bad = event(2, true);
        match change {
            0 => bad.flags = BEGIN | END,
            1 => bad.status = 0,
            2 => bad.arg1 = 0,
            3 => bad.arg1 += 1,
            4 => bad.context += 1,
            5 => bad.object += 1,
            _ => bad.size = 0,
        }
        reporter.record(&bad);
    }
    reporter.record(&start);
    let report = reporter.poll(now + Duration::from_secs(1), 0).unwrap();
    assert_eq!((report.invalid, report.pending, report.phases[0].starts), (8, 1, 1));
}

#[test]
fn uncompleted_spans_have_bounded_storage() {
    let now = Instant::now();
    let mut reporter = Reporter::new(1, 2, now);
    for span in 1..=4100 { reporter.record(&event(span, false)); }
    reporter.record(&event(4100, true));
    let report = reporter.poll(now + Duration::from_secs(1), 0).unwrap();
    assert_eq!((report.pending, report.tracking_overflow), (4096, 4));
    assert_eq!(report.phases[0].unmatched_ends, 1);
}

#[test]
fn thread_identity_is_required_and_pairing_is_checked() {
    let now = Instant::now();
    let mut reporter = Reporter::new(1, 2, now);
    let mut begin = event(1, false);
    begin.arg0 = 1;
    reporter.record(&begin);
    reporter.record(&event(1, false));
    let mut end = event(1, true);
    end.arg0 = (100 << 32) | 1;
    reporter.record(&end);
    reporter.record(&event(1, true));
    let report = reporter.poll(now + Duration::from_secs(1), 0).unwrap();
    assert_eq!((report.invalid, report.pending, report.phases[0].completions), (2, 0, 1));
    assert_eq!(report.phases[0].thread_ids, [99]);
}

#[test]
fn phase_two_thread_summary_is_bounded_independently() {
    let now = Instant::now();
    let mut reporter = Reporter::new(1, 2, now);
    for thread in 1..=65 {
        let mut end = event(thread, true);
        end.arg0 = (thread << 32) | 2;
        end.context = 0x021b6ce9;
        reporter.record(&end);
    }
    let report = reporter.poll(now + Duration::from_secs(1), 65).unwrap();
    assert_eq!(report.phases[0].completions, 0);
    assert_eq!(report.phases[1].completions, 65);
    assert_eq!(report.phases[1].thread_ids.len(), 64);
    assert_eq!(report.phases[1].thread_id_overflow, 1);
    assert_eq!(report.phases[1].call_rva, 0x021b6ce9);
}
