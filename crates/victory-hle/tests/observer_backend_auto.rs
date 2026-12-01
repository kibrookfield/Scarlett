//! Disposable timed host loop; it is not the production runner.
#![cfg(windows)]

use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use victory_gpu::intercept::{self, Event};
use victory_loader::{plugins, reload};
#[path = "../../../tests/fixtures/observer-reload/common.rs"]
mod common;

type Batch = extern "system" fn(*const Event, u32, *mut c_void, *mut c_void) -> u64;

extern "system" fn baseline(events: *const Event, count: u32, _: *mut c_void, _: *mut c_void) -> u64 {
    let values = unsafe { std::slice::from_raw_parts(events, count as usize) };
    values.iter().map(common::digest).sum()
}

#[test]
#[ignore = "requires observer fixtures and the timed reload controller"]
fn timed_host_polls_and_processes_real_observer_batches() {
    let root = PathBuf::from(std::env::var_os("OBSERVER_RELOAD_WATCH_DIR").expect("watch directory"));
    assert!(root.is_dir());
    assert!(std::env::var_os("VIDISCRETE_INTERCEPT_DLL").is_some(), "absolute observer path required");
    unsafe { std::env::set_var("VICTORY_PLUGIN_RELOAD", "1") };
    common::install_capture();
    assert!(intercept::initialize().expect("observer initialization"));
    let initial = intercept::stats().expect("observer stats");
    reload::initialize(vec![reload::Api {
        dlls: &["observer-fixture.dll"], symbol: "ProcessBatch", aliases: &[],
        original: baseline as *const () as usize,
    }]).unwrap();
    let gate = reload::address("observer-fixture.dll", "ProcessBatch", baseline as *const () as usize);
    let call: Batch = unsafe { std::mem::transmute(gate) };
    let mut host = unsafe { plugins::load(&[root.clone()], 0, 0, [0; 32]) }.unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut sequence = 0u64;
    println!("READY pid={} gate={gate}", std::process::id());
    std::io::stdout().flush().unwrap();
    while Instant::now() < deadline {
        host.poll();
        sequence += 1;
        let event = common::sample(sequence);
        intercept::report(event);
        let mut batch = [Event::default(); 1];
        assert_eq!(intercept::drain(&mut batch), 1, "single consumer must receive its record");
        assert_eq!(batch[0], event);
        let value = call(batch.as_ptr(), 1, std::ptr::null_mut(), std::ptr::null_mut());
        println!("SAMPLE pid={} seq={sequence} value={value} gate={gate}", std::process::id());
        std::io::stdout().flush().unwrap();
        if root.join("STOP").is_file() {
            let end = intercept::stats().expect("observer stats");
            assert_eq!(end.total - initial.total, sequence);
            assert_eq!(end.dropped - initial.dropped, 0);
            println!("STOPPED pid={} total={sequence}", std::process::id());
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("controller did not finish within 45 seconds");
}
