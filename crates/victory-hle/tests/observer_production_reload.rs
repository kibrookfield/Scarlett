//! Disposable production-consumer exercise. Requires the production HLE adapter.
#![cfg(windows)]

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use victory_gpu::intercept::{self, ProcessingStats};
use victory_loader::plugins;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

#[path = "../../../tests/fixtures/observer-reload/common.rs"]
mod common;

fn wait_for(label: &str, predicate: impl Fn(&ProcessingStats) -> bool) -> ProcessingStats {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let stats = intercept::processing_stats();
        if predicate(&stats) {
            return stats;
        }
        assert!(Instant::now() < deadline, "timed out: {label}: {stats:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn publish(host: &mut plugins::Plugins, fixtures: &Path, source: &Path, variant: u32) {
    std::fs::copy(fixtures.join(format!("production-{variant}.dll")), source).unwrap();
    host.poll();
}

fn report_and_wait(sequence: u64, prior_batches: u64) -> ProcessingStats {
    intercept::report(common::sample(sequence));
    wait_for("processed next batch", |s| {
        s.batches > prior_batches && s.inflight_batch == 0
    })
}

fn expected_image(name: &str) -> [u8; 32] {
    let text = std::env::var(name).expect("expected publication image hash");
    assert_eq!(text.len(), 64);
    let mut image = [0; 32];
    for (index, byte) in image.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).unwrap();
    }
    image
}

#[test]
#[ignore = "requires production observer fixture DLLs and image hashes"]
fn production_consumer_handoff_and_failure_retention() {
    let fixtures =
        PathBuf::from(std::env::var_os("OBSERVER_PRODUCTION_FIXTURES").expect("fixture directory"));
    let expected_v1 = expected_image("OBSERVER_PRODUCTION_V1_IMAGE_ID");
    let expected_v2 = expected_image("OBSERVER_PRODUCTION_V2_IMAGE_ID");
    let expected_failure = expected_image("OBSERVER_PRODUCTION_V5_IMAGE_ID");
    assert_ne!(expected_v1, expected_v2);
    assert!(
        std::env::var_os("VIDISCRETE_INTERCEPT_DLL").is_some(),
        "absolute observer path required"
    );
    unsafe { std::env::set_var("VICTORY_PLUGIN_RELOAD", "1") };
    common::install_capture();
    victory_hle::initialize_plugin_reload()
        .expect("production HLE reload registration and adapter");
    let directory = tempfile::tempdir().unwrap();
    let roots = [directory.path().join("plugins")];
    std::fs::create_dir(&roots[0]).unwrap();
    let source = roots[0].join("batch.reload.dll");
    let mut host = unsafe { plugins::load(&roots, 0, 0, [0; 32]) }.unwrap();
    publish(&mut host, &fixtures, &source, 1);

    let name = |suffix: &str| -> Vec<u16> {
        std::ffi::OsString::from(format!(
            "Local\\VdObserverFixture{suffix}-{}",
            std::process::id()
        ))
        .encode_wide()
        .chain(Some(0))
        .collect()
    };
    let entered = unsafe { CreateEventW(std::ptr::null(), 1, 0, name("Entered").as_ptr()) };
    let release = unsafe { CreateEventW(std::ptr::null(), 1, 0, name("Release").as_ptr()) };
    assert!(!entered.is_null() && !release.is_null());
    intercept::report(common::sample(11));
    assert_eq!(
        unsafe { WaitForSingleObject(entered, 10000) },
        WAIT_OBJECT_0,
        "v1 callback never entered"
    );
    let inflight = intercept::processing_stats();
    assert_ne!(inflight.inflight_batch, 0);
    assert_eq!(inflight.batches, 0);
    publish(&mut host, &fixtures, &source, 2);
    let published = victory_loader::reload::selected(
        "vd-observer-processing.dll",
        "ProcessEvents",
        intercept::baseline_address(),
    );
    assert_eq!(published.image_id, expected_v2, "v2 was not published");
    std::thread::sleep(Duration::from_millis(25));
    assert_eq!(
        intercept::processing_stats().batches,
        0,
        "consumer overlapped held v1 call"
    );
    unsafe { SetEvent(release) };
    let v1 = wait_for("v1 batch", |s| s.batches == 1 && s.inflight_batch == 0);
    assert_eq!(
        v1.receipt.image_id, expected_v1,
        "held call receipt must identify the v1 image"
    );
    assert_ne!(v1.receipt.generation, 0);
    assert_eq!(v1.receipt.status, 0);
    let done = report_and_wait(12, v1.batches);
    assert_eq!(done.events, 2);
    assert_eq!(done.failed_events, 0);
    assert_eq!(done.receipt.status, 0);
    let v2 = done.receipt;
    assert_ne!(v2.generation, 0);
    assert_eq!(
        v2.image_id, expected_v2,
        "v2 receipt must identify the published v2 image"
    );
    assert!(v2.generation > v1.receipt.generation);
    assert_eq!(
        done.last[intercept::RESOURCE_MAP as usize],
        common::sample(12)
    );
    unsafe {
        CloseHandle(entered);
        CloseHandle(release);
    }

    publish(&mut host, &fixtures, &source, 3);
    assert_eq!(
        common::REJECTIONS.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let retained = report_and_wait(13, done.batches);
    assert_eq!(
        retained.receipt, v2,
        "invalid descriptor changed selected generation"
    );

    publish(&mut host, &fixtures, &source, 5);
    let failed = report_and_wait(14, retained.batches);
    assert_eq!(failed.receipt.status, 17);
    assert_eq!(failed.events, retained.events + 1);
    assert_eq!(failed.failed_events, retained.failed_events + 1);
    assert_eq!(failed.receipt.image_id, expected_failure);
    let fallback = report_and_wait(15, failed.batches);
    assert_eq!(
        fallback.failed_events, failed.failed_events,
        "failed batch was retried"
    );
    assert_eq!(fallback.receipt.status, 0);
    assert_eq!(
        fallback.receipt.image_id, v2.image_id,
        "last healthy generation not restored"
    );
    assert!(fallback.receipt.generation > failed.receipt.generation);

    publish(&mut host, &fixtures, &source, 5);
    let quarantined = report_and_wait(16, fallback.batches);
    assert_eq!(
        quarantined.failed_events, failed.failed_events,
        "unchanged bad hash retried"
    );
    assert_eq!(quarantined.receipt.image_id, v2.image_id);
    publish(&mut host, &fixtures, &source, 4);
    let baseline = report_and_wait(17, quarantined.batches);
    assert_eq!(baseline.receipt.status, 0);
    assert_eq!(baseline.receipt.image_id, [0; 32]);
    assert!(baseline.receipt.generation > quarantined.receipt.generation);
    let native = intercept::stats().expect("native observer stats");
    assert_eq!(native.total, 7);
    assert_eq!(native.dropped, 0);
    println!(
        "production-consumer fixture passed; manually polled; no observer image replacement claimed"
    );
}
