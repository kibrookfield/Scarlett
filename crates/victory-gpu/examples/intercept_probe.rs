//! Synthetic native bridge check: no game, GPU or instruction patching.
use victory_gpu::intercept::{self, Event};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if !intercept::initialize().map_err(std::io::Error::other)? {
        return Err("set VIDISCRETE_INTERCEPT_DLL to the absolute observation DLL path".into());
    }
    let before = intercept::stats().ok_or("native stats unavailable")?;
    let event = Event {
        kind: intercept::CPU_WRITE_END,
        object: 0x1234,
        address: 0x5678,
        length: 73,
        arg0: 11,
        arg1: 22,
        context: 33,
        flags: intercept::END | intercept::WRITE,
        ..Default::default()
    };
    if intercept::diagnostics().is_some_and(|d| d.mode == 1) {
        for _ in 0..10000 { intercept::report(event); }
        let after = intercept::stats().unwrap();
        let d = intercept::diagnostics().unwrap();
        assert_eq!(after.total - before.total, 10000);
        assert_eq!(d.counted_only, 10000);
        assert_eq!(d.admitted, 0);
        assert_eq!(after.dropped, 0);
        let mut out = [Event::default(); 1];
        assert_eq!(intercept::drain(&mut out), 0);
        println!("PASS: explicit counters-only startup burst; 10000 observations, no metadata admission");
        return Ok(());
    }
    if std::env::args().any(|arg| arg == "--startup") {
        fn process(events: &[Event], batch: u64) -> intercept::ProcessingReceipt {
            assert!(!events.is_empty());
            assert!(batch > 0);
            intercept::ProcessingReceipt { generation: 7, image_id: [0xA5; 32], status: 0 }
        }
        intercept::install_processor(process).map_err(std::io::Error::other)?;
        intercept::start_consumer().map_err(std::io::Error::other)?;
        assert!(intercept::install_processor(process).is_err());
        for _ in 0..10000 { intercept::report(event); }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let d = loop {
            let d = intercept::diagnostics().ok_or("startup check requires v2")?;
            if d.admitted == d.drained { break d; }
            assert!(std::time::Instant::now() < deadline, "startup consumer did not drain before Present");
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        let after = intercept::stats().unwrap();
        assert!(d.drained > 0);
        assert_eq!(after.total - before.total, 10000);
        assert_eq!(d.admitted + d.dropped_full + d.dropped_contention, 10000);
        assert_eq!(d.pending, 0);
        assert_eq!(d.dropped_by_kind[intercept::CPU_WRITE_END as usize], after.dropped);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let processed = loop {
            let p = intercept::processing_stats();
            if p.events == d.drained && p.inflight_batch == 0 { break p; }
            assert!(std::time::Instant::now() < deadline, "consumer did not complete processing");
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert_eq!(processed.receipt.generation, 7);
        assert_eq!(processed.receipt.image_id, [0xA5; 32]);
        assert_eq!(processed.kinds[intercept::CPU_WRITE_END as usize], d.drained);
        assert_eq!(processed.failed_events, 0);
        println!("PASS: pre-Present startup consumer; {d:?}");
        return Ok(());
    }
    intercept::report(event);
    let after = intercept::stats().ok_or("native stats unavailable")?;
    assert_eq!(after.total, before.total + 1);
    assert_eq!(after.invalid, before.invalid);
    assert_eq!(after.dropped, before.dropped);
    assert_eq!(
        after.events[intercept::CPU_WRITE_END as usize],
        before.events[intercept::CPU_WRITE_END as usize] + 1
    );
    let mut taken = [Event::default(); 4];
    assert_eq!(intercept::drain(&mut taken), 1);
    assert_eq!(taken[0], event);
    for _ in 0..400 { intercept::report(event); }
    intercept::frame_report(2);
    assert_eq!(intercept::drain(&mut taken), 0);
    intercept::report(event);
    assert_eq!(intercept::drain(&mut taken), 1);
    assert_eq!(taken[0], event);
    assert_eq!(intercept::stats().unwrap().dropped, before.dropped);
    if let Some(d) = intercept::diagnostics() {
        assert_eq!(d.admitted, d.drained);
        assert_eq!(d.pending, 0);
        assert_eq!(d.dropped_full + d.dropped_contention, 0);
    }
    println!(
        "native bridge passed: event=64 interface=40 stats=544; payload preserved; observation only"
    );
    Ok(())
}
