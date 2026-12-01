//! Disposable fixture: reload batch processing, not the observer itself.
#![cfg(windows)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use victory_gpu::intercept::{self, Event};
use victory_loader::{plugins, reload};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
#[path = "../../../tests/fixtures/observer-reload/common.rs"]
mod common;

type Batch = extern "system" fn(*const Event, u32, *mut c_void, *mut c_void) -> u64;

extern "system" fn baseline(events: *const Event, count: u32, _: *mut c_void, _: *mut c_void) -> u64 {
    let values = unsafe { std::slice::from_raw_parts(events, count as usize) };
    values.iter().map(common::digest).sum()
}

fn sample(sequence: u64) -> Event {
    common::sample(sequence)
}

#[test]
#[ignore = "requires observer and reload fixture DLLs"]
fn resident_observer_with_reloadable_processing() {
    let fixtures = PathBuf::from(std::env::var_os("OBSERVER_RELOAD_FIXTURES").expect("fixture directory"));
    assert!(std::env::var_os("VIDISCRETE_INTERCEPT_DLL").is_some(), "absolute observer path required");
    unsafe { std::env::set_var("VICTORY_PLUGIN_RELOAD", "1") };
    common::install_capture();
    assert!(intercept::initialize().expect("observer initialization"));
    let before = intercept::stats().expect("observer stats");
    reload::initialize(vec![reload::Api {
        dlls: &["observer-fixture.dll"], symbol: "ProcessBatch", aliases: &[],
        original: baseline as *const () as usize,
    }]).unwrap();
    let gate = reload::address("observer-fixture.dll", "ProcessBatch", baseline as *const () as usize);
    let call: Batch = unsafe { std::mem::transmute(gate) };
    let directory = tempfile::tempdir().unwrap();
    let roots = [directory.path().join("plugins")];
    std::fs::create_dir(&roots[0]).unwrap();
    let source = roots[0].join("batch.reload.dll");
    let mut host = unsafe { plugins::load(&roots, 0, 0, [0; 32]) }.unwrap();

    intercept::report(sample(17));
    intercept::report(sample(29));
    let mut events = [Event::default(); 4];
    let n = intercept::drain(&mut events);
    assert_eq!(n, 2);
    assert_eq!(events[..n], [sample(17), sample(29)]);
    let expected = common::digest(&sample(17)) + common::digest(&sample(29));
    assert_eq!(call(events.as_ptr(), n as u32, std::ptr::null_mut(), std::ptr::null_mut()), expected);

    std::fs::copy(fixtures.join("payload-1.dll"), &source).unwrap();
    host.poll();
    assert_eq!(call(events.as_ptr(), n as u32, std::ptr::null_mut(), std::ptr::null_mut()), 100000 + expected);
    let entered = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let release = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    assert!(!entered.is_null() && !release.is_null());
    let entered_addr = entered as usize;
    let release_addr = release as usize;
    let old = std::thread::spawn(move || {
        let event = sample(42);
        call(&raw const event, 1, entered_addr as *mut c_void, release_addr as *mut c_void)
    });
    assert_eq!(unsafe { WaitForSingleObject(entered, 10000) }, WAIT_OBJECT_0);
    std::fs::copy(fixtures.join("payload-2.dll"), &source).unwrap();
    host.poll();
    assert!(!old.is_finished(), "old callback must remain in flight across polling");
    unsafe { SetEvent(release) };
    assert_eq!(old.join().unwrap(), 100000 + common::digest(&sample(42)));
    assert_eq!(call(events.as_ptr(), n as u32, std::ptr::null_mut(), std::ptr::null_mut()), 200000 + expected);
    unsafe { CloseHandle(entered); CloseHandle(release); }

    std::fs::copy(fixtures.join("payload-3.dll"), &source).unwrap();
    host.poll();
    assert_eq!(common::REJECTIONS.load(std::sync::atomic::Ordering::SeqCst), 1, "invalid descriptor must reach watcher validation");
    assert_eq!(call(events.as_ptr(), n as u32, std::ptr::null_mut(), std::ptr::null_mut()), 200000 + expected);
    std::fs::copy(fixtures.join("payload-4.dll"), &source).unwrap();
    host.poll();
    assert_eq!(call(events.as_ptr(), n as u32, std::ptr::null_mut(), std::ptr::null_mut()), expected);
    intercept::report(sample(91));
    let deadline = Instant::now() + Duration::from_secs(2);
    let n = loop {
        let n = intercept::drain(&mut events);
        if n != 0 { break n; }
        assert!(Instant::now() < deadline, "observer drain stalled");
        std::thread::yield_now();
    };
    assert_eq!(n, 1);
    assert_eq!(events[0], sample(91));
    let after = intercept::stats().expect("observer stats");
    assert_eq!(after.total - before.total, 3);
    assert_eq!(after.dropped - before.dropped, 0);
    println!("resident observer fixture passed; publication was manually polled; no observer reload claimed");
}
