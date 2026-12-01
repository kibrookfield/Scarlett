use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F3};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::font::{colours, glyph};
use super::{Host, HostList, transition};

const EVERY: Duration = Duration::from_millis(500);

const GLYPH: (u32, u32) = (5, 7);
const CELL: (u32, u32) = (6, 9);
const COLUMNS: u32 = 40;
const LINES: u32 = 10;
const RIM: u32 = 3;

const UPLOADS: usize = 4;

fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PANEL"))
}

pub(super) fn shown() -> &'static AtomicBool {
    static SHOWN: OnceLock<AtomicBool> = OnceLock::new();
    SHOWN.get_or_init(|| AtomicBool::new(asked()))
}

pub(super) fn graph_on() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(std::env::var_os("VICTORY_PERF_GRAPH").is_none_or(|v| v != "0")))
}

fn pressed() -> bool {
    static DOWN: AtomicBool = AtomicBool::new(false);
    let down = unsafe { GetAsyncKeyState(i32::from(VK_F3)) } < 0;
    if DOWN.swap(down, Ordering::Relaxed) || !down {
        return false;
    }
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Shape {
    columns: u32,
    lines: u32,
}

const PANEL: Shape = Shape { columns: COLUMNS, lines: LINES };

const fn size(shape: Shape, scale: u32) -> (u32, u32) {
    ((shape.columns * CELL.0 + 2 * RIM) * scale, (shape.lines * CELL.1 + 2 * RIM) * scale)
}

fn scale(height: u32) -> u32 {
    (height / 540).max(1)
}

fn lit(lines: &[String], shape: Shape, x: u32, y: u32) -> bool {
    let (Some(x), Some(y)) = (x.checked_sub(RIM), y.checked_sub(RIM)) else {
        return false;
    };
    if x % CELL.0 >= GLYPH.0 || y % CELL.1 >= GLYPH.1 || x / CELL.0 >= shape.columns {
        return false;
    }
    let Some(&c) = lines.get((y / CELL.1) as usize).and_then(|l| l.as_bytes().get((x / CELL.0) as usize)) else {
        return false;
    };
    (glyph(c.to_ascii_uppercase())[(y % CELL.1) as usize] >> (GLYPH.0 - 1 - x % CELL.0)) & 1 != 0
}

fn painted(lines: &[String], shape: Shape, scale: u32, colours: [&[u8]; 2], pitch: usize) -> Vec<u8> {
    let (width, height) = size(shape, scale);
    let bytes = colours[0].len();
    let mut out = vec![0; pitch * height as usize];
    for y in 0..height / scale {
        let top = pitch * (y * scale) as usize;
        for x in 0..width / scale {
            let colour = colours[usize::from(lit(lines, shape, x, y))];
            for i in 0..scale {
                let at = top + (x * scale + i) as usize * bytes;
                out[at..at + bytes].copy_from_slice(colour);
            }
        }
        for i in 1..scale as usize {
            out.copy_within(top..top + pitch, top + i * pitch);
        }
    }
    out
}

#[derive(Clone, Copy, Default)]
struct Counters([u64; COUNTERS]);

const COUNTERS: usize = 11;

impl Counters {
    fn now() -> Counters {
        use super::{CARD_CLOCK_US, COPY_BACK, PREPARING};
        #[cfg(feature = "diagnostics")]
        let recording = crate::copystat::peek(crate::copystat::C::RecordNs);
        #[cfg(not(feature = "diagnostics"))]
        let recording = 0;
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        Counters([
            super::worked(),
            get(&CARD_CLOCK_US[0]),
            get(&CARD_CLOCK_US[1]),
            get(&CARD_CLOCK_US[2]),
            get(&PREPARING[3]),
            get(&COPY_BACK[0]),
            get(&COPY_BACK[1]),
            get(&crate::shadow::CARD_STATS[0]),
            crate::draw::dropped_now(),
            recording,
            crate::draw::drawn(),
        ])
    }

    fn since(self, before: Counters, frames: f64) -> [f64; COUNTERS] {
        let mut out = [0.0; COUNTERS];
        for (i, out) in out.iter_mut().enumerate() {
            let (was, is) = (before.0[i], self.0[i]);
            *out = if is >= was { is - was } else { is } as f64 / frames;
        }
        out
    }
}

fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

fn generated(fps: f64, per: u32) -> String {
    match per {
        0 | 1 => "FRAME GEN OFF".to_owned(),
        per => format!("FRAME GEN {per}X  SHOWN {:.1} FPS", fps * f64::from(per)),
    }
}

fn text(c: &[f64; COUNTERS], ms: f64, worst: f64, cost: f64, host: &Host) -> Vec<String> {
    let gb = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
    let (working, private) = process_memory();
    let [budget, used, _, shared] = host.video_memory().unwrap_or_default();
    let idle = (c[1] / 1e3).min(ms);
    let fps = 1e3 / ms.max(0.001);
    vec![
        format!("FPS {fps:.1}  FRAME {ms:.1} MS  LONGEST {worst:.0}"),
        generated(fps, crate::streamline::shown_per_frame()),
        format!("DRAWS {:.0}  DROPPED {:.0}", c[10], c[8]),
        format!("SUBMIT BUSY {:.1}  WAITS FOR GPU {:.1}", c[0] / 1e3, c[3] / 1e3),
        format!("GPU BUSY {:.1}  IDLE BEHIND US {:.1}", ms - idle, c[2] / 1e3),
        if cfg!(feature = "diagnostics") {
            format!("RECORDING {:.0} MS  COPY BACK {:.1}", c[9] / 1e6, c[5] / 1e3)
        } else {
            format!("COPY BACK {:.1} MS", c[5] / 1e3)
        },
        format!("MB UP {:.0}  TEXTURES {:.0}  BACK {:.0}", c[7] / 1e6, c[4] / 1e6, c[6] / 1e6),
        format!("RAM {:.1} GB  IN MEMORY {:.1}", gb(private), gb(working)),
        format!("VRAM {:.1}/{:.1} GB  SHARED {:.1}", gb(used), gb(budget), gb(shared)),
        format!("THIS PANEL {:.0} US A FRAME", cost),
    ]
}

struct Buffers {
    shape: Shape,
    format: DXGI_FORMAT,
    scale: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    turn: usize,
    fresh: bool,
}

unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, shape: Shape, format: DXGI_FORMAT, scale: u32) -> Option<Buffers> {
        let (width, height) = size(shape, scale);
        let pitch = (width * colours(format)?[0].len() as u32).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Buffers { shape, format, scale, pitch, uploads, card: card?, turn: 0, fresh: false })
    }

    fn write(&mut self, lines: &[String]) {
        let Some(colours) = colours(self.format) else { return };
        let picture = painted(lines, self.shape, self.scale, colours, self.pitch as usize);
        self.write_picture(&picture);
    }

    fn write_picture(&mut self, picture: &[u8]) {
        self.turn = (self.turn + 1) % UPLOADS;
        unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), self.uploads[self.turn].1, picture.len()) };
        self.fresh = true;
    }

    fn copy(&mut self, list: &ID3D12GraphicsCommandList, back: &ID3D12Resource, at: (u32, u32), (width, height): (u32, u32)) {
        let (w, h) = size(self.shape, self.scale);
        if at.0 >= width || at.1 >= height {
            return;
        }
        unsafe {
            if std::mem::take(&mut self.fresh) {
                list.CopyResource(&self.card, &self.uploads[self.turn].0);
                list.ResourceBarrier(&[transition(&self.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&self.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: self.format,
                            Width: w,
                            Height: h,
                            Depth: 1,
                            RowPitch: self.pitch,
                        },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w.min(width - at.0), bottom: h.min(height - at.1), back: 1 };
            list.CopyTextureRegion(&to, at.0, at.1, 0, &from, Some(&part));
        }
    }
}

const GRAPH: Shape = Shape { columns: 48, lines: 17 };
const HISTORY: usize = 240;

fn graph_position((width, height): (u32, u32), scale: u32) -> (u32, u32) {
    let (w, h) = size(GRAPH, scale);
    let footer = (height / 14).max(48 * scale);
    (width.saturating_sub(w + 8 * scale), height.saturating_sub(h + footer))
}

struct Graph {
    last: Option<Instant>,
    since: Instant,
    frames: u32,
    before: Counters,
    history: std::collections::VecDeque<f64>,
    intervals: u64,
    counters: [f64; COUNTERS],
    accumulated: [f64; COUNTERS],
    buffers: Option<Buffers>,
    changed: bool,
    failed: bool,
    cost: Duration,
    cost_us: f64,
}

impl Graph {
    fn new(now: Instant) -> Self {
        Self {
            last: None, since: now, frames: 0, before: Counters::default(),
            history: std::collections::VecDeque::with_capacity(HISTORY),
            intervals: 0,
            counters: [0.0; COUNTERS], accumulated: [0.0; COUNTERS], buffers: None, changed: false,
            failed: false, cost: Duration::ZERO, cost_us: 0.0,
        }
    }

    fn push_interval(&mut self, ms: f64) {
        if self.history.len() == HISTORY { self.history.pop_front(); }
        self.history.push_back(ms);
        self.intervals += 1;
    }

    fn observe(&mut self, counters: Counters, line: bool) {
        for (total, delta) in self.accumulated.iter_mut().zip(counters.since(self.before, 1.0)) {
            *total += delta;
        }
        self.before = counters;
        if line {
            for index in [3, 5, 6, 8] { self.before.0[index] = 0; }
        }
    }

    fn frame(&mut self, line: bool, now: Instant) {
        if !graph_on().load(Ordering::Relaxed) {
            self.last = None;
            self.frames = 0;
            self.history.clear();
            self.accumulated = [0.0; COUNTERS];
            self.cost = Duration::ZERO;
            self.cost_us = 0.0;
            return;
        }
        let Some(last) = self.last.replace(now) else {
            self.since = now;
            self.before = Counters::now();
            if line {
                for index in [3, 5, 6, 8] { self.before.0[index] = 0; }
            }
            self.counters = [0.0; COUNTERS];
            self.changed = true;
            return;
        };
        self.push_interval((now - last).as_secs_f64() * 1e3);
        if line {
            static RAW_TIMES: OnceLock<bool> = OnceLock::new();
            if *RAW_TIMES.get_or_init(|| crate::switch::on("VICTORY_PRESENT_TIMES")) {
                tracing::info!(target: "present_times",
                    first_interval = self.intervals - self.history.len() as u64 + 1,
                    last_interval = self.intervals, ms = ?self.history,
                    "raw host-present intervals; overlapping retained history");
            }
        }
        self.frames += 1;
        let elapsed = now - self.since;
        if elapsed < EVERY && !line { return; }
        let began = Instant::now();
        self.observe(Counters::now(), line);
        if elapsed < EVERY {
            self.cost += began.elapsed();
            return;
        }
        self.counters = self.accumulated.map(|value| value / f64::from(self.frames));
        self.accumulated = [0.0; COUNTERS];
        self.cost_us = self.cost.as_secs_f64() * 1e6 / f64::from(self.frames);
        self.cost = began.elapsed();
        self.frames = 0;
        self.since = now;
        self.changed = true;
    }

    fn summary(&self) -> (f64, f64, f64) {
        let mut sorted: Vec<f64> = self.history.iter().copied().collect();
        if sorted.is_empty() { return (0.0, 0.0, 0.0); }
        sorted.sort_unstable_by(f64::total_cmp);
        let p95 = sorted[(sorted.len() * 95).div_ceil(100).saturating_sub(1)];
        (sorted.iter().sum::<f64>() / sorted.len() as f64, p95, *sorted.last().unwrap())
    }

    fn picture(&self, format: DXGI_FORMAT, scale: u32, pitch: usize) -> Option<Vec<u8>> {
        let colours = colours(format)?;
        let (avg, p95, worst) = self.summary();
        let ceiling = (worst / (1000.0 / 60.0)).ceil().max(2.0) * (1000.0 / 60.0);
        let c = &self.counters;
        let mut lines = vec![String::new(); GRAPH.lines as usize];
        lines[0] = format!("PRESENT MS / LAST {} FRAMES", self.history.len());
        lines[1] = format!("AVG {avg:.1}  P95 {p95:.1}  MAX {worst:.1}");
        lines[2] = format!("SUBMIT WORK {:.1}  GPU WAIT {:.1} MS", c[0] / 1e3, c[3] / 1e3);
        lines[3] = format!("COPY BACK {:.1} MS  {:.1} MB", c[5] / 1e3, c[6] / 1e6);
        lines[4] = format!("DRAWS {:.0}  DROPPED {:.0} / FRAME", c[10], c[8]);
        lines[5] = format!("SCALE 0-{ceiling:.1} MS");
        lines[15] = "GRID 16.7 / 33.3 MS   NEWEST RIGHT".into();
        lines[16] = format!("HOST INTERVALS / GRAPH {:.0} US/FRAME", self.cost_us);
        let mut picture = painted(&lines, GRAPH, scale, colours, pitch);
        let bytes = colours[0].len();
        let mut dot = |x: u32, y: u32| {
            for row in 0..scale {
                for column in 0..scale {
                    let at = (y * scale + row) as usize * pitch + (x * scale + column) as usize * bytes;
                    picture[at..at + bytes].copy_from_slice(colours[1]);
                }
            }
        };
        let left = RIM + 2;
        let right = GRAPH.columns * CELL.0 + RIM - 2;
        let top = RIM + 6 * CELL.1;
        let bottom = RIM + 14 * CELL.1;
        let y = |ms: f64| bottom - ((ms / ceiling).clamp(0.0, 1.0) * f64::from(bottom - top)).round() as u32;
        for reference in [1000.0 / 60.0, 1000.0 / 30.0] {
            for x in (left..=right).step_by(4) { dot(x, y(reference)); }
        }
        let mut previous: Option<(u32, u32)> = None;
        for (i, &ms) in self.history.iter().enumerate() {
            let x = right - ((self.history.len() - 1 - i) as u32 * (right - left) / (HISTORY - 1) as u32);
            let row = y(ms);
            if let Some((old_x, old_y)) = previous {
                for column in old_x..=x {
                    let at_y = if x == old_x { row } else {
                        (f64::from(old_y) + (f64::from(row) - f64::from(old_y)) * f64::from(column - old_x) / f64::from(x - old_x)).round() as u32
                    };
                    dot(column, at_y);
                }
                for at_y in old_y.min(row)..=old_y.max(row) { dot(x, at_y); }
            } else { dot(x, row); }
            previous = Some((x, row));
        }
        Some(picture)
    }

    fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, dimensions: (u32, u32), format: DXGI_FORMAT) {
        if !graph_on().load(Ordering::Relaxed) || crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
            || self.history.is_empty() || self.failed { return; }
        let began = Instant::now();
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = scale(dimensions.1);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, GRAPH, format, scale);
            self.failed = self.buffers.is_none();
            self.changed = true;
        }
        if self.changed {
            let Some(buffers) = &self.buffers else { return };
            if let Some(picture) = self.picture(format, scale, buffers.pitch as usize) {
                self.buffers.as_mut().unwrap().write_picture(&picture);
            }
            self.changed = false;
        }
        if let Some(buffers) = &mut self.buffers {
            let at = graph_position(dimensions, scale);
            buffers.copy(&list.list, back, at, dimensions);
        }
        self.cost += began.elapsed();
    }
}

const STACKS: Shape = Shape { columns: 110, lines: 27 };
struct StackPaintJob {
    page: std::sync::Arc<victory_core::stack_replay::Page>,
    format: DXGI_FORMAT, scale: u32, pitch: u32,
}
struct StackPicture { job: StackPaintJob, pixels: Vec<u8> }
struct StackPanel {
    send: Option<std::sync::mpsc::SyncSender<StackPaintJob>>,
    receive: Option<std::sync::mpsc::Receiver<StackPicture>>,
    requested: Option<(u64, victory_core::stack_replay::Phase, DXGI_FORMAT, u32)>,
    page: Option<std::sync::Arc<victory_core::stack_replay::Page>>, has_picture: bool,
    buffers: Option<Buffers>, failed: bool,
}
fn stack_text(line: &str) -> String {
    const WIDTH: usize = 53;
    let ascii: String = line.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '?' }).collect();
    if ascii.len() <= WIDTH { ascii } else { format!("{}...{}", &ascii[..25], &ascii[ascii.len()-25..]) }
}
fn stack_lines(page: &victory_core::stack_replay::Page) -> Vec<String> {
    let mut lines = vec![String::new(); STACKS.lines as usize];
    lines[0] = format!("HITCH {} / {} / 4.5S HOLD / CTRL+SHIFT+F8 MANUAL", page.hitch_id, page.phase.label());
    lines[1] = "DELAYED SAMPLED STACKS - NOT A CONTINUOUS EXECUTION TRACE".into();
    lines[2] = "TOP SIX FRAMES / GAME=RVA / NATIVE=CACHED SYMBOL".into();
    if page.threads().is_empty() { lines[3] = "NO SELECTED STACKS - CHECK JSON COVERAGE / REFUSAL".into(); }
    for (i, thread) in page.threads().iter().enumerate() {
        let base = 3 + (i / 2) * 8;
        let mut rows = vec![format!("{} T{} {}", thread.role.label(), thread.tid, thread.status.label())];
        rows.extend(thread.frames().iter().map(|frame| stack_text(frame.label())));
        for (line, text) in rows.into_iter().enumerate() {
            if i % 2 == 0 { lines[base+line] = format!("{:<55}", stack_text(&text)); }
            else { let left = lines[base+line].clone(); lines[base+line] = format!("{left:<55}{}", stack_text(&text)); }
        }
    }
    lines[26] = "FULL RAW/READABLE STACKS + STATE: EFFECTIVE LOG ROOT/HITCHES".into();
    lines
}
impl StackPanel {
    fn new() -> Self {
        let mut panel = Self { send: None, receive: None, requested: None, page: None, has_picture: false, buffers: None, failed: false };
        if std::env::var_os("VICTORY_STACK_REPLAY").is_none_or(|v| v != "1") { return panel; }
        let (send, work) = std::sync::mpsc::sync_channel::<StackPaintJob>(1);
        let (done, receive) = std::sync::mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new().name("victory-stack-ui".into()).spawn(move || {
            while let Ok(job) = work.recv() {
                let Some(colours) = colours(job.format) else { break; };
                let pixels = painted(&stack_lines(&job.page), STACKS, job.scale, colours, job.pitch as usize);
                if done.send(StackPicture { job, pixels }).is_err() { break; }
            }
        });
        if spawned.is_ok() { panel.send = Some(send); panel.receive = Some(receive); }
        else { tracing::warn!("thread_stack_ui=disabled reason=paint_worker_start"); panel.failed = true; }
        panel
    }
    fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, dimensions: (u32,u32), format: DXGI_FORMAT) {
        if self.send.is_none() || crate::SETTINGS_MENU_OPEN.load(Ordering::Relaxed) || self.failed { return; }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = scale(dimensions.1);
        if self.buffers.as_ref().is_none_or(|b| (b.format,b.scale)!=(format,scale)) {
            std::mem::forget(self.buffers.take()); self.buffers = Buffers::new(host,STACKS,format,scale);
            self.failed = self.buffers.is_none(); self.requested = None; self.has_picture = false;
        }
        let Some(buffers) = &mut self.buffers else { return; };
        static ORIGIN: OnceLock<Instant> = OnceLock::new();
        let now = ORIGIN.get_or_init(Instant::now).elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        if let Ok(next) = victory_core::stack_replay::current(now) { self.page = next; }
        let Some(page) = &self.page else { return; };
        let key = (page.hitch_id,page.phase,format,scale);
        if self.requested != Some(key) {
            let job = StackPaintJob { page: page.clone(), format, scale, pitch: buffers.pitch };
            if self.send.as_ref().unwrap().try_send(job).is_ok() { self.requested = Some(key); }
        }
        let mut ready = false;
        if let Some(receive) = &self.receive {
            for _ in 0..2 {
                match receive.try_recv() {
                    Ok(picture) if (picture.job.page.hitch_id,picture.job.page.phase,picture.job.format,picture.job.scale)==key => { buffers.write_picture(&picture.pixels); ready = true; }
                    Ok(_) => {},
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.failed = true; break; }
                }
            }
        }
        if ready { self.has_picture = true; }
        let (w,_) = size(STACKS,scale);
        if self.has_picture && !self.failed {
            buffers.copy(&list.list,back,(dimensions.0.saturating_sub(w+8*scale),8*scale),dimensions);
        }
    }
}

pub(super) struct Panel {
    graph: Graph,
    stacks: StackPanel,
    since: Instant,
    frames: u32,
    last: Instant,
    worst: f64,
    cost: Duration,
    before: Counters,
    lines: Vec<String>,
    changed: bool,
    buffers: Option<Buffers>,
    failed: bool,
}

impl Panel {
    pub(super) fn new() -> Panel {
        let now = Instant::now();
        Panel {
            graph: Graph::new(now),
            stacks: StackPanel::new(),
            since: now,
            frames: 0,
            last: now,
            worst: 0.0,
            cost: Duration::ZERO,
            before: Counters::default(),
            lines: Vec::new(),
            changed: false,
            buffers: None,
            failed: false,
        }
    }

    pub(super) fn frame(&mut self, line: bool) {
        self.graph.frame(line, Instant::now());
        if pressed() {
            shown().fetch_xor(true, Ordering::Relaxed);
        }
        if !shown().load(Ordering::Relaxed) {
            self.frames = 0;
            return;
        }
        let now = Instant::now();
        if self.frames == 0 && now - self.last > 2 * EVERY {
            (self.since, self.last, self.worst, self.before) = (now, now, 0.0, Counters::now());
            self.frames = 0;
        }
        self.frames += 1;
        self.worst = self.worst.max((now - self.last).as_secs_f64() * 1e3);
        self.last = now;
        let elapsed = now - self.since;
        if elapsed < EVERY && !(line && elapsed * 2 >= EVERY) {
            return;
        }
        let Some(host) = super::host() else { return };
        let frames = f64::from(self.frames);
        let counters = Counters::now();
        let c = counters.since(self.before, frames);
        self.before = counters;
        let cost = self.cost.as_secs_f64() * 1e6 / frames;
        self.lines = text(&c, elapsed.as_secs_f64() * 1e3 / frames, self.worst, cost, host);
        self.changed = true;
        (self.since, self.frames, self.worst) = (now, 0, 0.0);
        self.cost = now.elapsed();
    }

    pub(super) fn draw(
        &mut self,
        host: &Host,
        list: &HostList,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
    ) {
        self.graph.draw(host, list, back, (width, height), format);
        self.stacks.draw(host, list, back, (width, height), format);
        if !shown().load(Ordering::Relaxed) || self.lines.is_empty() || self.failed {
            return;
        }
        let began = Instant::now();
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = scale(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, PANEL, format, scale);
            self.failed = self.buffers.is_none();
            self.changed = true;
        }
        let Some(buffers) = &mut self.buffers else { return };
        if std::mem::take(&mut self.changed) {
            buffers.write(&self.lines);
        }
        buffers.copy(&list.list, back, (0, 0), (width, height));
        self.cost += began.elapsed();
    }
}

const NOTICE_FOR: Duration = Duration::from_secs(30);
const NOTICE_COLUMNS: u32 = 52;

pub(super) struct Notice {
    lines: Vec<String>,
    shape: Shape,
    since: Option<Instant>,
    buffers: Option<Buffers>,
    written: bool,
    done: bool,
}

impl Notice {
    pub(super) fn new() -> Notice {
        let warmup = super::menu::warmup_seconds().map(super::menu::warmup_notice).unwrap_or_default();
        let lines: Vec<String> =
            warmup.into_iter().chain(crate::streamline::notice()).map(|l| l.to_ascii_uppercase()).collect();
        let columns = lines.iter().map(|l| l.len() as u32).max().unwrap_or(0).min(NOTICE_COLUMNS);
        let shape = Shape { columns, lines: lines.len() as u32 };
        Notice { done: lines.is_empty(), lines, shape, since: None, buffers: None, written: false }
    }

    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) {
        if self.done {
            return;
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() > NOTICE_FOR {
            std::mem::forget(self.buffers.take());
            self.done = true;
            return;
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = scale(height);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, self.shape, format, scale);
            self.written = false;
            if self.buffers.is_none() {
                self.done = true;
                return;
            }
        }
        let Some(buffers) = &mut self.buffers else { return };
        if !std::mem::replace(&mut self.written, true) {
            buffers.write(&self.lines);
        }
        let (w, _) = size(self.shape, scale);
        let at = (width.saturating_sub(w) / 2, 24 * scale);
        buffers.copy(&list.list, back, at, (width, height));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_leaves_the_bottom_prompt_visible_across_font_scale_boundaries() {
        for height in [540, 720, 1041, 1079, 1080, 1440, 2160] {
            let dimensions = (height * 16 / 9, height);
            let scale = scale(height);
            let (x, y) = graph_position(dimensions, scale);
            let (w, h) = size(GRAPH, scale);
            assert!(x + w <= dimensions.0);
            assert!((y + h) * 1041 <= height * (1041 - 59));
        }
    }

    #[test]
    fn graph_retains_recent_intervals_and_exposes_hitches() {
        let mut graph = Graph::new(Instant::now());
        for _ in 0..HISTORY + 10 { graph.push_interval(16.0); }
        graph.push_interval(200.0);
        assert_eq!(graph.history.len(), HISTORY);
        let (average, p95, worst) = graph.summary();
        assert!((average - (239.0 * 16.0 + 200.0) / 240.0).abs() < 1e-8);
        assert_eq!((p95, worst), (16.0, 200.0));
        for format in [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT] {
            let (width, height) = size(GRAPH, 2);
            let pitch = (width * colours(format).unwrap()[0].len() as u32).next_multiple_of(256);
            let image = graph.picture(format, 2, pitch as usize).unwrap();
            assert_eq!(image.len(), pitch as usize * height as usize);
        }
        if let Some(path) = std::env::var_os("VICTORY_GRAPH_PREVIEW") {
            graph.counters[0] = 35000.0;
            graph.counters[3] = 2000.0;
            graph.counters[5] = 10000.0;
            graph.counters[6] = 21e6;
            graph.counters[8] = 2500.0;
            graph.counters[10] = 3000.0;
            let (width, height) = size(GRAPH, 2);
            let pixels = graph.picture(DXGI_FORMAT_B8G8R8A8_UNORM, 2, width as usize * 4).unwrap();
            let mut bmp = b"BM".to_vec();
            bmp.extend_from_slice(&(54 + pixels.len() as u32).to_le_bytes());
            bmp.extend_from_slice(&[0; 4]);
            bmp.extend_from_slice(&54u32.to_le_bytes());
            bmp.extend_from_slice(&40u32.to_le_bytes());
            bmp.extend_from_slice(&(width as i32).to_le_bytes());
            bmp.extend_from_slice(&(-(height as i32)).to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&32u16.to_le_bytes());
            bmp.extend_from_slice(&[0; 24]);
            bmp.extend_from_slice(&pixels);
            std::fs::write(path, bmp).unwrap();
        }
    }

    #[test]
    fn graph_splits_reset_counters_without_resetting_cumulative_work() {
        let mut graph = Graph::new(Instant::now());
        for (work, wait, line) in [(100, 30, false), (140, 40, true), (180, 20, false), (200, 28, false)] {
            let mut counters = Counters::default();
            counters.0[0] = work;
            counters.0[3] = wait;
            graph.observe(counters, line);
        }
        assert_eq!(graph.accumulated[0], 200.0);
        assert_eq!(graph.accumulated[3], 68.0);
    }

    #[test]
    fn characters_differ() {
        let used: Vec<u8> = (b'0'..=b'9').chain(b'A'..=b'Z').chain(*b"./- ").collect();
        for (i, a) in used.iter().enumerate() {
            assert_ne!(glyph(*a), glyph(b'#'), "{} has a picture", *a as char);
            assert!(glyph(*a).iter().all(|row| row >> GLYPH.0 == 0));
            for b in &used[i + 1..] {
                assert_ne!(glyph(*a), glyph(*b), "{} {}", *a as char, *b as char);
            }
        }
    }

    #[test]
    fn generated_frames_are_told() {
        assert_eq!(generated(27.5, 1), "FRAME GEN OFF");
        assert_eq!(generated(27.5, 6), "FRAME GEN 6X  SHOWN 165.0 FPS");
        assert!(generated(999.9, 6).len() <= COLUMNS as usize);
    }

    #[test]
    fn a_box_is_painted() {
        let lines = vec!["I".to_owned(), " i".to_owned()];
        for scale in [1, 2, 4] {
            let (width, height) = size(PANEL, scale);
            let pitch = (width * 4).next_multiple_of(256) as usize;
            let colours = colours(DXGI_FORMAT_R10G10B10A2_UNORM).unwrap();
            let picture = painted(&lines, PANEL, scale, colours, pitch);
            assert_eq!(picture.len(), pitch * height as usize);
            let at = |x: u32, y: u32| &picture[y as usize * pitch + x as usize * 4..][..4];
            assert_eq!(at(0, 0), colours[0]);
            assert_eq!(at((RIM + 2) * scale, RIM * scale), colours[1]);
            assert_eq!(at((RIM + 2) * scale + scale - 1, RIM * scale + scale - 1), colours[1]);
            assert_eq!(at(RIM * scale, RIM * scale), colours[0]);
            assert_eq!(at((RIM + CELL.0 + 2) * scale, (RIM + CELL.1) * scale), colours[1]);
            assert_eq!(at((RIM + CELL.0 * 2 + 2) * scale, (RIM + CELL.1) * scale), colours[0]);
        }
    }

    #[test]
    fn counters_that_went_back_to_nothing_count_from_there() {
        let (mut a, mut b) = (Counters::default(), Counters::default());
        (a.0[0], b.0[0]) = (10, 30);
        (a.0[1], b.0[1]) = (50, 20);
        let c = b.since(a, 10.0);
        assert_eq!((c[0], c[1]), (2.0, 2.0));
    }
}
