use std::io;
use std::path::PathBuf;
use std::time::{Duration,Instant};

#[cfg(windows)]
fn main()->io::Result<()> {
    let _logging=victory_core::logging::init("info");
    #[link(name="kernel32")]
    unsafe extern "system" { fn QueryPerformanceCounter(value:*mut i64)->i32; fn GetCurrentThreadId()->u32; }
    let path=std::env::args_os().nth(1).map(PathBuf::from).ok_or_else(||io::Error::other("config JSON path required"))?;
    let until=Instant::now()+Duration::from_secs(10);
    while !path.is_file() { if Instant::now()>=until { return Err(io::Error::other("configuration not supplied")); } std::thread::sleep(Duration::from_millis(20)); }
    let config:victory_core::hitches::Config=serde_json::from_reader(std::fs::File::open(path)?).map_err(io::Error::other)?;
    let root=config.log_root.join("hitches");
    if !victory_core::hitches::start(config)? { return Err(io::Error::other("trace must be explicitly enabled")); }
    let until=Instant::now()+Duration::from_secs(25);
    while !victory_core::hitches::worker_ready() { if Instant::now()>=until { return Err(io::Error::other("snapshot worker not ready")); } std::thread::sleep(Duration::from_millis(20)); }
    let tid=unsafe { GetCurrentThreadId() };
    let mut marker_costs=Vec::with_capacity(120);
    for frame in 1..=120 {
        let mut qpc=0;
        if unsafe { QueryPerformanceCounter(&mut qpc) }==0 || qpc<=0 { return Err(io::Error::last_os_error()); }
        victory_core::hitches::frame(frame,qpc as u64,tid);
        let mut returned=0;
        unsafe { QueryPerformanceCounter(&mut returned); }
        marker_costs.push(serde_json::json!({"frame":frame,"before_qpc":qpc,"after_qpc":returned,"limits":"includes second QPC query and any scheduling; self-owned synthetic marker, not game overhead"}));
        std::thread::sleep(if frame==60 {Duration::from_millis(250)} else {Duration::from_millis(8)});
    }
    serde_json::to_writer(std::fs::File::create(root.parent().unwrap().join("probe-marker-costs.json"))?,&marker_costs).map_err(io::Error::other)?;
    let until=Instant::now()+Duration::from_secs(75);
    loop {
        for entry in std::fs::read_dir(&root)? {
            let path=entry?.path();
            if path.extension().is_some_and(|v|v=="json") {
                let snapshot:serde_json::Value=serde_json::from_reader(std::fs::File::open(&path)?).map_err(io::Error::other)?;
                if snapshot["threads"].as_array().is_some_and(|v|!v.is_empty()) {
                    println!("hitch_probe=completed snapshot={} domain=self_owned_synthetic_present_markers",path.display());
                    return Ok(());
                }
                return Err(io::Error::other("thread snapshot failed; inspect JSON summary"));
            }
        }
        if Instant::now()>=until { return Err(io::Error::other("bundle completion timed out")); }
        std::thread::sleep(Duration::from_millis(100));
    }
}
#[cfg(not(windows))]
fn main()->io::Result<()> { Err(io::Error::other("Windows only")) }
