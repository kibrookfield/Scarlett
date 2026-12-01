//! List calls that only write down their arguments (`VICTORY_THIN=1`); what
//! they mean is worked out by threads of ours, beside the title's.
//!
//! Why: the title makes 45,000 to 60,000 list calls a frame. Each was
//! translated inside the call, 3.5 us of it, 160 to 190 ms of processor time a
//! frame on the title's five recording threads; its own code between the calls
//! is a tenth of that. Nothing else of the title's frame could go on
//! meanwhile: recording took 55 of 65 ms, and behind it the card stood idle
//! for half the frame (timeline waits-3). On the console such a call writes a
//! few words into the list's memory and the card reads them when the list
//! runs. So it is here now: a call appends its arguments (and copies of what
//! they point at) to a stream of words; threads of ours run the stream, call
//! by call and in order, through the list methods there were before, on a list
//! of ours ([`Recording::back`]) that the title never sees. They begin while
//! the title still records (every [`CHUNK`] words are handed over), several
//! lists at a time. A submission goes into the line of submissions
//! (`crate::queue::behind`) as it was made, by the recordings' names; the
//! thread that serves the line goes on with it when they are translated.
//!
//! What may be looked at later than before, and why that is all right: all
//! that the card of the console looks at when the list runs (descriptor heaps,
//! constants, upload memory, indirect arguments): it must stay as it is until
//! the list has run, and no fence behind the list is set before. What D3D12
//! reads at the call is copied at the call: the arrays and structures passed,
//! and the render target, depth and UAV-clear CPU views, whose slots may be
//! written again right after. Objects named (pipelines, resources) must live until the list
//! has run; a recording the title resets or releases without submitting it is
//! not run any further.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::descriptor::RtvRecord;
use crate::draw::{IndexView, VertexView};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

/// Words after which a stream is handed to the translating threads.
const CHUNK: usize = 1024;

/// Whether list calls are only written down (`VICTORY_THIN=1`; needs the line
/// of submissions, which it turns on).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wanted() && crate::host::host().is_some() && crate::queue::line_on() && {
            start();
            true
        }
    })
}

/// Whether it is asked for.
pub(crate) fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN").is_some_and(|v| v == "1"))
}

/// What a title list keeps: the recording being written and the words of it
/// not handed over yet.
#[derive(Default)]
pub(super) struct Front {
    recording: Option<Arc<Recording>>,
    words: Vec<u64>,
    closed: bool,
    submitted: bool,
}

impl Drop for Front {
    fn drop(&mut self) {
        self.leave();
    }
}

impl Front {
    /// Lets go of the recording there is: one never submitted is not run any
    /// further.
    fn leave(&mut self) {
        if let Some(recording) = self.recording.take()
            && !self.submitted
        {
            recording.abandoned.store(true, Release);
        }
        self.words.clear();
    }

    /// Begins a recording, with `pipeline` bound.
    pub(super) fn begin(&mut self, kind: u32, pipeline: This) {
        self.leave();
        self.recording = Some(Arc::new(Recording::new(kind)));
        self.closed = false;
        self.submitted = false;
        self.put(RESET, &[pipeline as u64]);
    }

    #[inline]
    fn put(&mut self, op: u64, args: &[u64]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        self.words.push(op | (args.len() as u64) << 16);
        self.words.extend_from_slice(args);
        if self.words.len() >= CHUNK {
            self.hand_over();
        }
    }

    /// [`Self::put`] of some words and then the bytes of some things.
    fn put_with(&mut self, op: u64, args: &[u64], blobs: &[&[u8]]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        let at = self.words.len();
        self.words.push(0);
        self.words.extend_from_slice(args);
        for blob in blobs {
            let from = self.words.len();
            self.words.resize(from + blob.len().div_ceil(8), 0);
            // SAFETY: the words just made hold the bytes; plain data.
            unsafe {
                std::ptr::copy_nonoverlapping(blob.as_ptr(), self.words.as_mut_ptr().add(from).cast(), blob.len())
            };
        }
        let len = (self.words.len() - at - 1) as u64;
        self.words[at] = op | len << 16;
        if self.words.len() >= CHUNK {
            self.hand_over();
        }
    }

    fn hand_over(&mut self) {
        let Some(recording) = &self.recording else { return };
        if self.words.is_empty() {
            return;
        }
        let fresh = held(&WORDS).pop().unwrap_or_else(|| Vec::with_capacity(CHUNK + 256));
        let words = std::mem::replace(&mut self.words, fresh);
        CHUNKS.fetch_add(1, Relaxed);
        let schedule = {
            let mut inner = held(&recording.inner);
            inner.chunks.push_back(words);
            !std::mem::replace(&mut inner.scheduled, true)
        };
        if schedule {
            held(&READY).push_back(recording.clone());
            WORK.notify_one();
        }
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.put(CLOSE, &[]);
        self.closed = true;
        self.hand_over();
    }
}

/// Streams' memory to use again.
static WORDS: Mutex<Vec<Vec<u64>>> = Mutex::new(Vec::new());
/// Recordings with words to translate.
static READY: Mutex<VecDeque<Arc<Recording>>> = Mutex::new(VecDeque::new());
static WORK: Condvar = Condvar::new();
/// Lists of ours nobody uses, closed.
static BACKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Since the last line of the log: streams handed over; calls translated and
/// the microseconds that took (all threads), recordings translated, and
/// recordings let go of in the middle.
static CHUNKS: AtomicU64 = AtomicU64::new(0);
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One recording of a title list: what was written of it and not translated
/// yet, and the list of ours it goes to.
pub(crate) struct Recording {
    kind: u32,
    inner: Mutex<Inner>,
    /// Translated to its end.
    done: AtomicBool,
    moved: Condvar,
    abandoned: AtomicBool,
}

#[derive(Default)]
struct Inner {
    chunks: VecDeque<Vec<u64>>,
    /// Streams translated (commands may name places in them until the end).
    kept: Vec<Vec<u64>>,
    /// It is among [`READY`] or being translated.
    scheduled: bool,
    /// The list of ours (0: none yet).
    back: usize,
    /// That list was closed by the stream.
    closed: bool,
}

impl Recording {
    fn new(kind: u32) -> Self {
        Recording {
            kind,
            inner: Mutex::default(),
            done: AtomicBool::new(false),
            moved: Condvar::new(),
            abandoned: AtomicBool::new(false),
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.done.load(Acquire)
    }

    /// Waits until it is translated.
    pub(crate) fn wait(&self) {
        let mut inner = held(&self.inner);
        while !self.done() {
            inner = self.moved.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The list of ours it went to (null: it was never begun).
    pub(crate) fn back(&self) -> This {
        held(&self.inner).back as This
    }

    /// Translates what there is.
    fn run(&self) {
        loop {
            let (chunk, back) = {
                let mut inner = held(&self.inner);
                let Some(chunk) = inner.chunks.pop_front() else {
                    inner.scheduled = false;
                    return;
                };
                if inner.back == 0 {
                    inner.back = back_list(self.kind) as usize;
                }
                (chunk, inner.back as This)
            };
            let began = std::time::Instant::now();
            let (calls, closed) = translate(back, &chunk, || self.abandoned.load(Acquire));
            STATS[0].fetch_add(calls, Relaxed);
            STATS[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
            let mut inner = held(&self.inner);
            inner.kept.push(chunk);
            if closed {
                inner.closed = true;
                let kept = std::mem::take(&mut inner.kept);
                self.done.store(true, Release);
                self.moved.notify_all();
                drop(inner);
                give_back(kept);
                STATS[2].fetch_add(1, Relaxed);
                crate::queue::line_moved();
            }
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        give_back(inner.chunks.drain(..).chain(std::mem::take(&mut inner.kept)).collect());
        if inner.back != 0 {
            if !inner.closed {
                // Left in the middle.
                STATS[3].fetch_add(1, Relaxed);
                super::close(inner.back as This);
            }
            held(&BACKS).push(inner.back);
        }
    }
}

fn give_back(streams: Vec<Vec<u64>>) {
    let mut words = held(&WORDS);
    for mut s in streams {
        if words.len() < 1024 && s.capacity() <= 16 * CHUNK {
            s.clear();
            words.push(s);
        }
    }
}

/// A list of ours, closed.
fn back_list(kind: u32) -> This {
    if let Some(back) = held(&BACKS).pop() {
        // SAFETY: a list of ours nobody uses.
        unsafe { (*(back as *mut List)).kind = kind };
        return back as This;
    }
    let list: This = Box::into_raw(super::boxed(kind, std::ptr::null(), false)).cast_const().cast();
    super::close(list);
    list
}

fn start() {
    let threads = std::env::var("VICTORY_THIN_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8usize).clamp(1, 32);
    for i in 0..threads {
        let worker = move || {
            crate::cores::keep_many_on_fast_cores("victory-list");
            crate::queue::no_drain_here();
            loop {
                let recording = {
                    let mut ready = held(&READY);
                    loop {
                        match ready.pop_front() {
                            Some(r) => break r,
                            None => ready = WORK.wait(ready).unwrap_or_else(|e| e.into_inner()),
                        }
                    }
                };
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| recording.run())).is_err() {
                    crate::host::fail(format_args!("a thread that translates lists panicked"));
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name(format!("victory-list-{i}")).spawn(worker) {
            tracing::warn!(error = %e, "a thread less to translate lists");
        }
    }
    tracing::info!(threads, "list calls are written down and translated by threads of ours (VICTORY_THIN=1)");
}

/// The recordings of submitted lists, in order (one that was not begun is left
/// out).
pub(crate) fn submitted(lists: &[This]) -> Arc<[Arc<Recording>]> {
    lists
        .iter()
        .filter(|l| !l.is_null())
        .filter_map(|&l| {
            // SAFETY: the title passes its lists, which nobody records into now.
            let front = unsafe { &mut (*l.cast_mut().cast::<List>()).thin };
            front.close();
            front.submitted = true;
            front.recording.clone()
        })
        .collect()
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    if !wanted() || !on() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64 / frames).collect();
    let chunks = CHUNKS.swap(0, Relaxed) as f64 / frames;
    tracing::info!(
        target: "stats",
        calls = s[0].round(),
        ms = (s[1] / 1000.0 * 10.0).round() / 10.0,
        lists = (s[2] * 10.0).round() / 10.0,
        chunks = (chunks * 10.0).round() / 10.0,
        split = (s[3] * 100.0).round() / 100.0,
        "list.thin"
    );
}

#[inline]
fn front<'a>(this: This) -> &'a mut Front {
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time.
    unsafe { &mut (*this.cast_mut().cast::<List>()).thin }
}

/// An argument as a word.
trait Word: Copy {
    fn word(self) -> u64;
    fn unword(w: u64) -> Self;
}
macro_rules! words {
    ($($t:ty),*) => { $(impl Word for $t {
        #[inline]
        fn word(self) -> u64 { self as u64 }
        #[inline]
        fn unword(w: u64) -> Self { w as $t }
    })* };
}
words!(u8, u32, i32, u64, This);
impl Word for f32 {
    #[inline]
    fn word(self) -> u64 {
        u64::from(self.to_bits())
    }
    #[inline]
    fn unword(w: u64) -> Self {
        f32::from_bits(w as u32)
    }
}

/// The methods whose arguments are all plain values: the one the title calls,
/// and the call made of it later.
macro_rules! plain {
    ($($op:ident $name:ident = $was:path, ($($a:ident: $t:ty),*);)*) => {
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        #[repr(u64)]
        enum Plain { $($op),* , END }
        $(extern "system" fn $name(this: This $(, $a: $t)*) {
            front(this).put(Plain::$op as u64, &[$(Word::word($a)),*]);
        })*
        /// Whether `op` was one of them; done on `list`.
        #[inline]
        fn run_plain(op: u64, list: This, w: &[u64]) -> bool {
            match op {
                $(n if n == Plain::$op as u64 => {
                    let mut words = w.iter();
                    $(let $a: $t = Word::unword(words.next().copied().unwrap_or(0));)*
                    let _ = words;
                    $was(list $(, $a)*);
                })*
                _ => return false,
            }
            true
        }
    };
}

plain! {
    TOPOLOGY topology = state::topology, (v: u32);
    STENCIL_REF stencil_ref = state::stencil_ref, (v: u32);
    DEPTH_BOUNDS depth_bounds = state::depth_bounds, (min: f32, max: f32);
    COMPUTE_TABLE compute_table = state::compute_table, (slot: u32, handle: u64);
    GRAPHICS_TABLE graphics_table = state::graphics_table, (slot: u32, handle: u64);
    COMPUTE_CONSTANT compute_constant = state::compute_constant, (slot: u32, value: u32, offset: u32);
    GRAPHICS_CONSTANT graphics_constant = state::graphics_constant, (slot: u32, value: u32, offset: u32);
    COMPUTE_VIEW compute_view = state::compute_view, (slot: u32, address: u64);
    GRAPHICS_VIEW graphics_view = state::graphics_view, (slot: u32, address: u64);
    SET_PIPELINE set_pipeline = super::set_pipeline, (pipeline: This);
    DRAW draw = state::draw, (vertices: u32, instances: u32, first: u32, first_instance: u32);
    DRAW_INDEXED draw_indexed = state::draw_indexed, (indices: u32, instances: u32, first: u32, base: i32, first_instance: u32);
    DISPATCH dispatch = state::dispatch, (x: u32, y: u32, z: u32);
    DISPATCH_X dispatch_x = super::dispatch_x, (x: u32, y: u32, z: u32, flags: u32);
    DISPATCH_MESH dispatch_mesh = state::dispatch_mesh, (x: u32, y: u32, z: u32);
    DISPATCH_MESH_X dispatch_mesh_x = state::dispatch_mesh_x, (x: u32, flags: u64, indirect: u64, payload: u64);
    COPY_BUFFER copy_buffer_region = super::copy_buffer_region, (dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64);
    COPY_RESOURCE copy_resource = super::copy_resource, (dst: This, src: This);
    COPY_RESOURCE_X copy_resource_x = super::copy_resource_x, (dst: This, src: This, flags: u32);
    COPY_MEMORY copy_memory = super::copy_memory, (dst: u64, src: u64, len: u64, flags: u32);
    RESOLVE resolve = super::resolve, (dst: This, dst_sub: u32, src: This, src_sub: u32, format: u32);
    RESOLVE_QUERIES resolve_queries = super::resolve_queries, (heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64);
    EXECUTE_INDIRECT execute_indirect = super::execute_indirect, (signature: This, max: u32, arguments: This, offset: u64, count: This, count_offset: u64);
    WRITE32 write32 = super::write32, (address: u64, value: u32, flush: u32, flags: u32);
    WRITE64 write64 = super::write64, (address: u64, value: u64, flush: u32, flags: u32);
    WAIT_VALUE wait_value = super::wait_value, (address: u64, comparison: u32, reference: u64);
    WAIT_VALUE64 wait_value64 = super::wait_value64, (address: u64, comparison: u32, reference: u64);
    SYNC sync = super::sync, (flags: u32, control: u32, address: u64, size: u64);
}

const fn after(n: u64) -> u64 {
    Plain::END as u64 + n
}
const RESET: u64 = after(0);
const CLOSE: u64 = after(1);
const UPLOAD: u64 = after(2);
const BARRIER: u64 = after(3);
const BARRIER_GROUPS: u64 = after(4);
const VIEWPORTS: u64 = after(5);
const SCISSORS: u64 = after(6);
const BLEND_FACTOR: u64 = after(7);
const HEAPS: u64 = after(8);
const COMPUTE_CONSTANTS: u64 = after(9);
const GRAPHICS_CONSTANTS: u64 = after(10);
const INDEX_BUFFER: u64 = after(11);
const VERTEX_BUFFERS: u64 = after(12);
const TARGETS: u64 = after(13);
const CLEAR_RTV: u64 = after(14);
const CLEAR_DSV: u64 = after(15);
const COPY_TEXTURE: u64 = after(16);
/// Work of ours (`super::external`), boxed.
const EXTERNAL: u64 = after(17);
const CLEAR_UAV_UINT: u64 = after(18);
const CLEAR_UAV_FLOAT: u64 = after(19);

/// Writes down work of ours at this place of a title list's stream
/// ([`super::external`]); gives it back if the list is not written down.
pub(super) fn put_external(this: This, work: super::External) -> Result<(), super::External> {
    if !wanted() || !on() {
        return Err(work);
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return Err(work);
    }
    front.put(EXTERNAL, &[Box::into_raw(Box::new(work)) as u64]);
    Ok(())
}

/// The bytes of `count` things at `items` (none if null).
fn bytes_of<'a, T>(items: *const T, count: usize) -> &'a [u8] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the title passes `count` items.
    unsafe { std::slice::from_raw_parts(items.cast(), count * size_of::<T>()) }
}

/// Where the things are in a stream (null for none).
fn at<T>(w: &[u64], from: usize, count: usize) -> *const T {
    if count == 0 || from >= w.len() { std::ptr::null() } else { w[from..].as_ptr().cast() }
}

/// [`at`] where an empty array is not null.
fn at_or<T>(w: &[u64], from: usize) -> *const T {
    // SAFETY: at most one past the end.
    unsafe { w.as_ptr().add(from.min(w.len())).cast() }
}

/// A view's record as it is now (zeros for no view), so that its slot may be
/// written again: the copy stands for the handle.
fn record(handle: u64) -> [u64; RECORD] {
    let mut words = [0u64; RECORD];
    if handle != 0 {
        // SAFETY: a descriptor slot the title passes (they are larger).
        unsafe {
            std::ptr::copy_nonoverlapping(handle as *const u8, words.as_mut_ptr().cast(), size_of::<RtvRecord>())
        };
    }
    words
}
const RECORD: usize = size_of::<RtvRecord>().div_ceil(8);
const UAV_RECORD: usize = size_of::<[u32; 3]>().div_ceil(8);

extern "system" fn list_close(this: This) -> HRESULT {
    front(this).close();
    S_OK
}
extern "system" fn list_reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our lists.
    let kind = unsafe { (*this.cast::<List>()).kind };
    front(this).begin(kind, pipeline);
    S_OK
}
extern "system" fn list_reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    list_reset(this, allocator, pipeline)
}
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let place = unsafe { start.add(start.align_offset(align)) };
    front.put(UPLOAD, &[Box::into_raw(Box::new(block)) as u64]);
    place
}
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    if !barriers.is_null() {
        front(this).put_with(BARRIER, &[u64::from(count)], &[bytes_of(barriers, count as usize)]);
    }
    0
}
extern "system" fn barrier_groups(this: This, count: u32, _groups: *const u8) {
    front(this).put(BARRIER_GROUPS, &[u64::from(count)]);
}
extern "system" fn viewports(this: This, count: u32, items: *const D3D12_VIEWPORT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(VIEWPORTS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn scissors(this: This, count: u32, items: *const RECT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(SCISSORS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    let given = !factor.is_null();
    front(this).put_with(BLEND_FACTOR, &[u64::from(given)], &[bytes_of(factor, usize::from(given))]);
}
extern "system" fn heaps(this: This, count: u32, items: *const This) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(HEAPS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
fn constants(this: This, op: u64, slot: u32, count: u32, values: *const u32, offset: u32) {
    let count = if values.is_null() { 0 } else { count };
    front(this).put_with(
        op,
        &[u64::from(slot) | u64::from(offset) << 32, u64::from(count)],
        &[bytes_of(values, count as usize)],
    );
}
extern "system" fn compute_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, COMPUTE_CONSTANTS, slot, count, values, offset);
}
extern "system" fn graphics_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, GRAPHICS_CONSTANTS, slot, count, values, offset);
}
extern "system" fn index_buffer(this: This, view: *const IndexView) {
    let given = !view.is_null();
    front(this).put_with(INDEX_BUFFER, &[u64::from(given)], &[bytes_of(view, usize::from(given))]);
}
extern "system" fn vertex_buffers(this: This, start: u32, count: u32, views: *const VertexView) {
    let given = !views.is_null();
    front(this).put_with(
        VERTEX_BUFFERS,
        &[u64::from(start) | u64::from(count) << 32, u64::from(given)],
        &[bytes_of(views, count as usize)],
    );
}
extern "system" fn targets(this: This, count: u32, handles: *const u64, one_range: i32, depth: *const u64) {
    let count = if handles.is_null() { 0 } else { (count as usize).min(8) };
    // SAFETY: the title passes a handle or null.
    let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
    let mut records = [0u64; RECORD * 9];
    let mut present = 0u64;
    for i in 0..count {
        // SAFETY: the title passes `count` handles, or the first of a range
        // of views of 128 bytes.
        let handle = unsafe { if one_range != 0 { *handles + 128 * i as u64 } else { *handles.add(i) } };
        present |= u64::from(handle != 0) << i;
        records[i * RECORD..(i + 1) * RECORD].copy_from_slice(&record(handle));
    }
    records[count * RECORD..(count + 1) * RECORD].copy_from_slice(&record(depth));
    let records = &records[..(count + 1) * RECORD];
    front(this).put_with(
        TARGETS,
        &[count as u64, present, u64::from(depth != 0)],
        &[bytes_of(records.as_ptr(), records.len())],
    );
}
extern "system" fn clear_rtv(this: This, handle: u64, color: *const [f32; 4], count: u32, rects: *const Rect) {
    if handle == 0 || color.is_null() {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_RTV,
        &[u64::from(count)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(color, 1), bytes_of(rects, count as usize)],
    );
}
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    if handle == 0 {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_DSV,
        &[u64::from(count), u64::from(flags) | u64::from(stencil) << 32, Word::word(depth)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(rects, count as usize)],
    );
}

/// CPU descriptor contents and pointed-to arrays are call-time inputs.
/// Keep only the registry's three plain record words, never a Rust View or
/// a pointer into the title's descriptor slot, which it may overwrite now.
#[allow(clippy::too_many_arguments)] // the method's arguments plus the stream opcode
fn record_uav_clear(
    front: &mut Front,
    op: u64,
    gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [u32; 4],
    count: u32,
    rects: *const Rect,
) {
    if values.is_null() {
        return;
    }
    let Some(view) = crate::descriptor::record_at(cpu) else { return };
    let count = if rects.is_null() { 0 } else { count };
    front.put_with(
        op,
        &[u64::from(count), gpu, resource as u64],
        &[bytes_of(view.as_ptr(), view.len()), bytes_of(values, 1), bytes_of(rects, count as usize)],
    );
}

extern "system" fn clear_uav_uint(
    this: This,
    gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [u32; 4],
    count: u32,
    rects: *const Rect,
) {
    if !values.is_null() && cpu != 0 {
        record_uav_clear(front(this), CLEAR_UAV_UINT, gpu, cpu, resource, values, count, rects);
    }
}

extern "system" fn clear_uav_float(
    this: This,
    gpu: u64,
    cpu: u64,
    resource: This,
    values: *const [u32; 4],
    count: u32,
    rects: *const Rect,
) {
    if !values.is_null() && cpu != 0 {
        record_uav_clear(front(this), CLEAR_UAV_FLOAT, gpu, cpu, resource, values, count, rects);
    }
}

extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let boxed = !source_box.is_null();
    front(this).put_with(
        COPY_TEXTURE,
        &[u64::from(x) | u64::from(y) << 32, u64::from(z) | u64::from(boxed) << 32],
        &[bytes_of(dst, 1), bytes_of(src, 1), bytes_of(source_box, usize::from(boxed))],
    );
}
#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

/// Makes the calls of a stream on `list`: how many, and whether the last one
/// closed it. Once `left` says so only what must not be lost is done.
fn translate(list: This, stream: &[u64], left: impl Fn() -> bool) -> (u64, bool) {
    let (mut i, mut calls, mut closed) = (0, 0, false);
    let mut skip = left();
    while i < stream.len() {
        let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
        let w = &stream[i + 1..i + 1 + len];
        i += 1 + len;
        calls += 1;
        if calls % 64 == 0 {
            skip = left();
        }
        if op == UPLOAD {
            // SAFETY: made by `allocate_upload`, named once.
            let block = *unsafe { Box::from_raw(w[0] as *mut Upload) };
            // SAFETY: a list of ours.
            let uploads = unsafe { &(*list.cast::<List>()).uploads };
            held(uploads).push(block);
            continue;
        }
        if op == EXTERNAL {
            // SAFETY: made by `put_external`, named once.
            let work = *unsafe { Box::from_raw(w[0] as *mut super::External) };
            // (A recording let go of drops it unrun.)
            if !skip {
                super::run_external(list, work);
            }
            continue;
        }
        if skip && op != CLOSE && op != RESET {
            continue;
        }
        if run_plain(op, list, w) {
            continue;
        }
        let n = w.first().map_or(0, |&n| n as usize);
        match op {
            RESET => {
                // (Only whether there is an allocator is looked at.)
                let allocator: This = std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast();
                super::reset(list, allocator, w[0] as This);
            }
            CLOSE => {
                super::close(list);
                closed = true;
            }
            BARRIER => {
                super::barrier(list, n as u32, at_or(w, 1));
            }
            BARRIER_GROUPS => super::barrier_groups(list, n as u32, std::ptr::null()),
            VIEWPORTS => state::viewports(list, n as u32, at(w, 1, n)),
            SCISSORS => state::scissors(list, n as u32, at(w, 1, n)),
            BLEND_FACTOR => state::blend_factor(list, at(w, 1, n)),
            HEAPS => state::heaps(list, n as u32, at(w, 1, n)),
            COMPUTE_CONSTANTS => {
                state::compute_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            GRAPHICS_CONSTANTS => {
                state::graphics_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            INDEX_BUFFER => state::index_buffer(list, at(w, 1, n)),
            VERTEX_BUFFERS => {
                let views = if w[1] != 0 { at_or(w, 2) } else { std::ptr::null() };
                state::vertex_buffers(list, w[0] as u32, (w[0] >> 32) as u32, views);
            }
            TARGETS => {
                let mut handles = [0u64; 8];
                let place = |k: usize| w[3 + k * RECORD..].as_ptr() as u64;
                for (k, h) in handles.iter_mut().enumerate().take(n) {
                    if w[1] >> k & 1 != 0 {
                        *h = place(k);
                    }
                }
                let depth = if w[2] != 0 { place(n) } else { 0 };
                state::targets(list, n as u32, handles.as_ptr(), 0, &depth);
            }
            CLEAR_RTV => {
                super::clear_rtv(
                    list,
                    w[1..].as_ptr() as u64,
                    at_or(w, 1 + RECORD),
                    n as u32,
                    at(w, 1 + RECORD + 2, n),
                );
            }
            CLEAR_DSV => {
                super::clear_dsv(
                    list,
                    w[3..].as_ptr() as u64,
                    w[1] as u32,
                    Word::unword(w[2]),
                    (w[1] >> 32) as u8,
                    n as u32,
                    at(w, 3 + RECORD, n),
                );
            }
            CLEAR_UAV_UINT | CLEAR_UAV_FLOAT => {
                let method = if op == CLEAR_UAV_FLOAT { super::clear_uav_float } else { super::clear_uav_uint };
                method(
                    list,
                    w[1],
                    w[3..].as_ptr() as u64,
                    w[2] as This,
                    at_or(w, 3 + UAV_RECORD),
                    n as u32,
                    at(w, 3 + UAV_RECORD + 2, n),
                );
            }
            COPY_TEXTURE => {
                let step = size_of::<CopyLocation>().div_ceil(8);
                let boxed = (w[1] >> 32) as usize;
                super::copy_texture_region(
                    list,
                    at_or(w, 2),
                    w[0] as u32,
                    (w[0] >> 32) as u32,
                    w[1] as u32,
                    at_or(w, 2 + step),
                    at(w, 2 + 2 * step, boxed),
                );
            }
            _ => {}
        }
    }
    (calls, closed)
}

/// The table of a list whose calls are written down: that of the others with
/// the methods that record replaced (slots as in [`super::METHODS`]).
pub(super) const fn table(newer: bool) -> [*const (); 160] {
    let mut f = super::list_table(newer);
    let mut i = 0;
    while i < MINE.len() {
        let (slot, method) = MINE[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    if newer {
        f[146] = barrier_groups as *const ();
        f[148] = allocate_upload as *const ();
    }
    f
}

const MINE: [(usize, *const ()); 52] = [
    (9, list_close as *const ()),
    (10, list_reset as *const ()),
    (12, draw as *const ()),
    (13, draw_indexed as *const ()),
    (14, dispatch as *const ()),
    (15, copy_buffer_region as *const ()),
    (16, copy_texture_region as *const ()),
    (17, copy_resource as *const ()),
    (19, resolve as *const ()),
    (20, topology as *const ()),
    (21, viewports as *const ()),
    (22, scissors as *const ()),
    (23, blend_factor as *const ()),
    (24, stencil_ref as *const ()),
    (25, set_pipeline as *const ()),
    (26, barrier as *const ()),
    (30, resolve_queries as *const ()),
    (32, heaps as *const ()),
    (35, compute_table as *const ()),
    (36, graphics_table as *const ()),
    (37, compute_constant as *const ()),
    (38, graphics_constant as *const ()),
    (39, compute_constants as *const ()),
    (40, graphics_constants as *const ()),
    (41, compute_view as *const ()),
    (42, graphics_view as *const ()),
    (43, compute_view as *const ()),
    (44, graphics_view as *const ()),
    (45, compute_view as *const ()),
    (46, graphics_view as *const ()),
    (47, index_buffer as *const ()),
    (48, vertex_buffers as *const ()),
    (50, targets as *const ()),
    (51, clear_dsv as *const ()),
    (52, clear_rtv as *const ()),
    (53, clear_uav_uint as *const ()),
    (54, clear_uav_float as *const ()),
    (59, execute_indirect as *const ()),
    (60, copy_memory as *const ()),
    (68, depth_bounds as *const ()),
    (69, write32 as *const ()),
    (70, write64 as *const ()),
    (71, wait_value as *const ()),
    (72, wait_value64 as *const ()),
    (78, dispatch_x as *const ()),
    (83, copy_texture_region_x as *const ()),
    (84, copy_resource_x as *const ()),
    (98, dispatch_mesh_x as *const ()),
    (127, dispatch_mesh as *const ()),
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, list_reset_x as *const ()),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Every method of the tables that records is written down too: what is
    /// left in both tables alike records nothing.
    #[test]
    fn every_recording_method_is_written_down() {
        const NOTHING: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 28, 29, 33, 34, 73, 99, 124];
        let mine: Vec<usize> = MINE.iter().map(|m| m.0).collect();
        for (slot, _) in METHODS.iter().chain(MORE_METHODS.iter()) {
            assert!(mine.contains(slot) != NOTHING.contains(slot), "slot {slot}");
        }
        for &slot in &mine {
            assert!(
                METHODS.iter().chain(MORE_METHODS.iter()).any(|m| m.0 == slot),
                "slot {slot} is written down and not there"
            );
        }
    }

    /// Arguments come out of a stream as they went in.
    #[test]
    fn a_stream_gives_back_what_was_written() {
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(Plain::DRAW_INDEXED as u64, &[3, 1, 0, Word::word(-7i32), 5]);
        let viewport = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0];
        f.put_with(VIEWPORTS, &[1], &[bytes_of(viewport.as_ptr(), 6)]);
        f.put_with(COMPUTE_CONSTANTS, &[4 | 2 << 32, 3], &[bytes_of([7u32, 8, 9].as_ptr(), 3)]);
        let s = std::mem::take(&mut f.words);
        assert_eq!((s[0] & 0xffff, s[0] >> 16), (Plain::DRAW_INDEXED as u64, 5));
        assert_eq!(<i32 as Word>::unword(s[4]), -7);
        let w = &s[6..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16, w[1]), (VIEWPORTS, 4, 1));
        // SAFETY: what was written just now.
        assert_eq!(unsafe { *at::<[f32; 6]>(&w[1..], 1, 1) }, viewport);
        let w = &w[5..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16), (COMPUTE_CONSTANTS, 4));
        // SAFETY: as above.
        assert_eq!(unsafe { *at::<[u32; 3]>(&w[1..], 2, 3) }, [7, 8, 9]);
        assert!(at::<u32>(&w[1..], 2, 0).is_null());
    }

    /// Work of ours written down in a stream is taken out of it once: run
    /// on the list the stream is translated on, or dropped unrun when the
    /// recording was let go of (or there is no host list).
    #[test]
    fn external_work_is_taken_out_once() {
        use std::sync::atomic::AtomicUsize;
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(AtomicUsize::new(0));
        let make = || -> super::super::External {
            let guard = Counted(dropped.clone());
            let ran = ran.clone();
            Box::new(move |_| {
                let _kept = &guard;
                ran.fetch_add(1, Relaxed);
                true
            })
        };
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        f.put(Plain::TOPOLOGY as u64, &[4]);
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        let (calls, closed) = translate(std::ptr::null(), &s, || true);
        assert_eq!((calls, closed), (3, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 2));
        // Not let go of, but without a host list behind it: dropped unrun.
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        assert_eq!(translate(std::ptr::null(), &s, || false), (1, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 3));
        f.recording = None;
    }

    /// A view's record is the one at the call, also if its slot is written
    /// again right after.
    #[test]
    fn a_target_is_the_one_at_the_call() {
        let mut slot = [0x5256_5476u64, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let kept = record(slot.as_ptr() as u64);
        slot[1] = 99;
        assert_eq!(kept[1], 2);
        assert_eq!(record(0), [0; RECORD]);
    }

    #[test]
    fn uav_clear_tables_cover_old_and_new_lists() {
        for newer in [false, true] {
            let direct = super::super::list_table(newer);
            let thin = table(newer);
            assert_eq!(direct[53], super::super::clear_uav_uint as *const ());
            assert_eq!(direct[54], super::super::clear_uav_float as *const ());
            assert_eq!(thin[53], clear_uav_uint as *const ());
            assert_eq!(thin[54], clear_uav_float as *const ());
        }
    }

    /// A CPU descriptor slot, values and rectangles may all change after
    /// the clear call. Replay reads only their packed call-time copies.
    #[test]
    fn uav_clear_keeps_call_time_inputs() {
        let null = std::ptr::null();
        let resource = 0x5c1e_0100usize as This;
        let replacement = 0x5c1e_0200usize as This;
        for op in [CLEAR_UAV_UINT, CLEAR_UAV_FLOAT] {
            let mut f = Front::default();
            f.recording = Some(Arc::new(Recording::new(0)));
            let mut slot = [0u64; 4];
            let cpu = slot.as_mut_ptr() as u64;
            crate::descriptor::create_uav(null, resource, null, std::ptr::null(), cpu);
            let recorded = crate::descriptor::record_at(cpu).unwrap();
            let expected = [0x7fc1_2345u32, 0x8000_0000, u32::MAX, 0x3f80_0000];
            let mut values = expected;
            let mut rects = [
                Rect { left: 1, top: 2, right: 7, bottom: 8 },
                Rect { left: 9, top: 10, right: 15, bottom: 16 },
            ];
            let gpu = 0xa0b0_c0d0u64;
            let raw_resource = 0x1234usize as This;
            record_uav_clear(&mut f, op, gpu, cpu, raw_resource, &values, 2, rects.as_ptr());
            crate::descriptor::create_uav(null, replacement, null, std::ptr::null(), cpu);
            values.fill(0);
            rects[0].right = 99;
            rects[1].bottom = 100;
            std::hint::black_box((&values, &rects));
            let stream = std::mem::take(&mut f.words);
            assert_eq!((stream[0] & 0xffff, stream[0] >> 16), (op, 11));
            let w = &stream[1..];
            assert_eq!(&w[..3], &[2, gpu, raw_resource as u64]);
            // SAFETY: these argument copies were packed into the stream above.
            unsafe {
                assert_eq!(*at::<[u32; 3]>(w, 3, 1), recorded);
                assert_eq!(*at::<[u32; 4]>(w, 3 + UAV_RECORD, 1), expected);
                let saved = at::<Rect>(w, 3 + UAV_RECORD + 2, 2);
                assert_eq!(((*saved).left, (*saved).top, (*saved).right, (*saved).bottom), (1, 2, 7, 8));
                assert_eq!(((*saved.add(1)).right, (*saved.add(1)).bottom), (15, 16));
            }
            assert_eq!(
                crate::descriptor::view(w[3..].as_ptr() as u64),
                Some(crate::descriptor::View::Unordered(resource as usize, 0, None))
            );
            assert_ne!(crate::descriptor::record_at(cpu).unwrap(), recorded);
        }
        crate::descriptor::forget(resource as usize);
        crate::descriptor::forget(replacement as usize);
    }

    #[test]
    fn uav_clear_null_values_are_omitted_and_null_rectangles_mean_whole_view() {
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        let null = std::ptr::null();
        record_uav_clear(&mut f, CLEAR_UAV_UINT, 0, 0, null, std::ptr::null(), 3, std::ptr::null());
        assert!(f.words.is_empty());
        let mut slot = [0u64; 4];
        let cpu = slot.as_mut_ptr() as u64;
        crate::descriptor::create_cbv(null, &[0x1000, 0, 256, 0], cpu);
        record_uav_clear(&mut f, CLEAR_UAV_FLOAT, 0, cpu, null, &[1; 4], 3, std::ptr::null());
        assert_eq!((f.words[0] & 0xffff, f.words[0] >> 16, f.words[1]), (CLEAR_UAV_FLOAT, 7, 0));
        assert!(at::<Rect>(&f.words[1..], 3 + UAV_RECORD + 2, 0).is_null());
    }

    #[test]
    fn abandoned_uav_clear_recordings_are_not_replayed() {
        let mut f = Front::default();
        let recording = Arc::new(Recording::new(0));
        f.recording = Some(recording.clone());
        let null = std::ptr::null();
        let mut slot = [0u64; 4];
        let cpu = slot.as_mut_ptr() as u64;
        crate::descriptor::create_cbv(null, &[0x2000, 0, 256, 0], cpu);
        record_uav_clear(&mut f, CLEAR_UAV_UINT, 0, cpu, null, &[2; 4], 0, std::ptr::null());
        let stream = f.words.clone();
        f.leave();
        assert!(f.words.is_empty());
        assert!(recording.abandoned.load(Acquire));
        assert_eq!(translate(null, &stream, || recording.abandoned.load(Acquire)), (1, false));
    }

    /// These cases need their own process with thin recording enabled. They
    /// submit title lists, rather than translating captured words directly.
    mod gpu_clear {
        use super::*;
        use crate::list::{self as direct, uav_tests::{Validation, errors_for}};
        use crate::object::{IUNKNOWN, slot};
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

        const WORDS: usize = 64;
        const BYTES: u64 = (WORDS * 4) as u64;
        const SENTINEL: u32 = 0x5aa5_f00d;
        static SERIAL: Mutex<()> = Mutex::new(());

        struct Title(This);

        impl Drop for Title {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    slot::<extern "system" fn(This) -> u32>(self.0, 0x10)(self.0);
                }
            }
        }

        struct Event(HANDLE);

        impl Drop for Event {
            fn drop(&mut self) {
                // SAFETY: this test created and still owns the event.
                unsafe { CloseHandle(self.0) };
            }
        }

        #[repr(C)]
        struct HeapInput {
            desc: [u32; 4],
            placement: [u64; 2],
        }

        fn heap(visible: bool) -> Title {
            let input = HeapInput {
                desc: [0, 8, u32::from(visible), 0],
                placement: [0; 2],
            };
            let mut out = std::ptr::null();
            assert_eq!(
                crate::descriptor::create_heap(std::ptr::null(), std::ptr::from_ref(&input).cast(), &IUNKNOWN, &mut out),
                S_OK
            );
            Title(out)
        }

        fn buffer() -> Title {
            let properties = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: BYTES,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut out = std::ptr::null();
            assert_eq!(
                crate::resource::create_committed(
                    std::ptr::null(), std::ptr::from_ref(&properties).cast(), 0,
                    std::ptr::from_ref(&desc).cast(), 0, std::ptr::null(), &IUNKNOWN, &mut out,
                ),
                S_OK
            );
            Title(out)
        }

        fn view(format: DXGI_FORMAT, first: u64, count: u32) -> [u32; 10] {
            [format.0 as u32, 1, first as u32, (first >> 32) as u32, count, 0, 0, 0, 0, 0]
        }

        struct Fixture {
            // Lists release dynamic view slots before their title heaps.
            list: Title,
            allocator: Title,
            queue: Title,
            fence: Title,
            cpu_heap: Title,
            gpu_heap: Title,
            resource: Title,
            readback: ID3D12Resource,
            shadow: Arc<crate::shadow::Shadow>,
            data: *mut u32,
            replayed: Arc<std::sync::atomic::AtomicU32>,
            signal_value: u64,
            signal_slot: usize,
        }

        impl Fixture {
            fn new(host: &crate::host::Host) -> Self {
                assert_eq!(std::env::var("VICTORY_THIN").as_deref(), Ok("1"));
                assert_eq!(std::env::var("VICTORY_D3D12_DEBUG").as_deref(), Ok("1"));
                // The relay defaults off in cfg(test), so request it before
                // process-wide submission settings are first initialized.
                assert_eq!(std::env::var("VICTORY_RELAY").as_deref(), Ok("2"));
                assert!(on(), "requires the resident host GPU, thin workers and submission line");
                let mut allocator = std::ptr::null();
                assert_eq!(direct::create_allocator(std::ptr::null(), 0, &IUNKNOWN, &mut allocator), S_OK);
                let mut list = std::ptr::null();
                assert_eq!(direct::create_list(std::ptr::null(), 0, 0, allocator, std::ptr::null(), &IUNKNOWN, &mut list), S_OK);
                // SAFETY: this is the title list just created above.
                let recording = unsafe { &(*list.cast::<List>()).thin };
                assert!(recording.recording.is_some(), "a real thin front is required");
                assert!(direct::host_list_held(list).is_none(), "the title must not record directly on a host list");
                let mut queue = std::ptr::null();
                let desc = [0u32, 0, 0, 1];
                assert_eq!(crate::queue::create(std::ptr::null(), desc.as_ptr().cast(), &IUNKNOWN, &mut queue), S_OK);
                let mut fence = std::ptr::null();
                assert_eq!(crate::fence::create(std::ptr::null(), 0, 0, &IUNKNOWN, &mut fence), S_OK);
                let resource = buffer();
                let (data, len) = crate::resource::buffer_bytes(resource.0).expect("title buffer mapping");
                assert_eq!(len, BYTES);
                // SAFETY: this live title buffer owns the full writable mapping.
                unsafe { std::slice::from_raw_parts_mut(data.cast::<u32>(), WORDS).fill(SENTINEL) };
                let cpu_heap = heap(false);
                let gpu_heap = heap(true);
                let cpu = crate::descriptor::heap(cpu_heap.0).start;
                let gpu = crate::descriptor::heap(gpu_heap.0).start;
                assert_ne!(cpu, gpu);
                for handle in [cpu, gpu] {
                    crate::descriptor::create_uav(std::ptr::null(), resource.0, std::ptr::null(), &view(DXGI_FORMAT_R32_UINT, 0, WORDS as u32), handle);
                }
                let saved = crate::descriptor::view(cpu).expect("full-buffer UAV");
                let (shadow, _, _) = crate::descriptor::host::buffer_copy(&saved).expect("resident host copy");
                assert!(shadow.offset_in(data as u64).is_some());
                assert!(shadow.left(data as u64) >= BYTES);
                let fixture = Self {
                    list: Title(list), allocator: Title(allocator), queue: Title(queue), fence: Title(fence),
                    cpu_heap, gpu_heap, resource, readback: host.read_back_buffer(BYTES).expect("native GPU readback"),
                    shadow, data: data.cast(), replayed: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                    signal_value: 0, signal_slot: if crate::device::newer() { 0x80 } else { 0x70 },
                };
                fixture.bind_heap();
                fixture
            }

            fn bind_heap(&self) {
                type Bind = extern "system" fn(This, u32, *const This);
                slot::<Bind>(self.list.0, 0x100)(self.list.0, 1, &self.gpu_heap.0);
            }

            fn cpu(&self) -> u64 {
                crate::descriptor::heap(self.cpu_heap.0).start
            }

            fn install(&self, desc: &[u32; 10]) {
                for handle in [self.cpu(), crate::descriptor::heap(self.gpu_heap.0).start] {
                    crate::descriptor::create_uav(std::ptr::null(), self.resource.0, std::ptr::null(), desc, handle);
                }
            }

            fn seed(&self) {
                let shadow = self.shadow.clone();
                let address = self.data as usize;
                let replayed = self.replayed.clone();
                assert!(direct::external(self.list.0, Box::new(move |list| {
                    shadow.refresh(list, address as u64, BYTES);
                    replayed.fetch_add(1, Relaxed);
                    true
                })));
            }

            fn clear(&self, desc: [u32; 10], mut values: [u32; 4], float: bool, mutate: bool) {
                self.install(&desc);
                let saved = crate::descriptor::view(self.cpu()).expect("call-time CPU UAV");
                let (shadow, _, _) = crate::descriptor::host::buffer_copy(&saved).expect("clear's actual host buffer");
                assert!(Arc::ptr_eq(&self.shadow, &shadow), "seed/readback must name the exact clear buffer");
                let mut rect = Rect { left: 2, top: 0, right: 7, bottom: 1 };
                if float {
                    rect.left = 1;
                    rect.right = 3;
                }
                type Clear = extern "system" fn(This, u64, u64, This, *const [u32; 4], u32, *const Rect);
                slot::<Clear>(self.list.0, if float { 0x1b0 } else { 0x1a8 })(
                    self.list.0, crate::descriptor::heap(self.gpu_heap.0).start, self.cpu(), self.resource.0, &values, 1, &rect,
                );
                if mutate {
                    crate::descriptor::create_uav(std::ptr::null(), self.resource.0, std::ptr::null(), &view(DXGI_FORMAT_R32_UINT, 0, 1), self.cpu());
                    values.fill(0xdead_beef);
                    rect.left = 0;
                    rect.right = 1;
                    std::hint::black_box((&values, &rect));
                }
                self.assert_not_handed_over();
            }

            fn read_back(&self, after_clear: bool) {
                let shadow = self.shadow.clone();
                let address = self.data as usize;
                let readback = self.readback.clone();
                let replayed = self.replayed.clone();
                assert!(direct::external(self.list.0, Box::new(move |list| {
                    let before = if after_clear { D3D12_RESOURCE_STATE_UNORDERED_ACCESS } else { D3D12_RESOURCE_STATE_COMMON };
                    list.keep(&readback);
                    // SAFETY: the preceding clear (or initial refresh) owns this
                    // buffer state; leave it unchanged for the ordinary landing.
                    unsafe {
                        list.list.ResourceBarrier(&[crate::host::transition(&shadow.buffer, before, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        list.list.CopyBufferRegion(&readback, 0, &shadow.buffer, shadow.offset(address as u64), BYTES);
                        list.list.ResourceBarrier(&[crate::host::transition(&shadow.buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, before)]);
                    }
                    replayed.fetch_add(1, Relaxed);
                    true
                })));
                self.assert_not_handed_over();
            }

            fn assert_not_handed_over(&self) {
                // SAFETY: the title test owns recording until close/submission.
                let front = unsafe { &(*self.list.0.cast::<List>()).thin };
                assert!(front.words.len() < CHUNK);
                let recording = front.recording.as_ref().expect("current recording");
                assert!(held(&recording.inner).chunks.is_empty(), "mutation must precede chunk handoff");
            }

            fn submit(mut self) -> Self {
                self.signal_value += 1;
                let value = self.signal_value;
                // SAFETY: this process owns the new auto-reset event.
                let event = Event(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) });
                assert!(!event.0.is_null());
                type OnCompletion = extern "system" fn(This, u64, *mut std::ffi::c_void) -> HRESULT;
                assert_eq!(slot::<OnCompletion>(self.fence.0, 0x48)(self.fence.0, value, event.0), S_OK);
                type Close = extern "system" fn(This) -> HRESULT;
                assert_eq!(slot::<Close>(self.list.0, 0x48)(self.list.0), S_OK);
                type Execute = extern "system" fn(This, u32, *const This);
                type Signal = extern "system" fn(This, This, u64) -> HRESULT;
                slot::<Execute>(self.queue.0, 0x50)(self.queue.0, 1, &self.list.0);
                assert_eq!(slot::<Signal>(self.queue.0, self.signal_slot)(self.queue.0, self.fence.0, value), S_OK);
                let started = std::time::Instant::now();
                // SAFETY: a live owned event, with a finite completion deadline.
                let waited = unsafe { WaitForSingleObject(event.0, 15_000) };
                if waited != WAIT_OBJECT_0 {
                    // A failed asynchronous submission may still name these
                    // objects. Keep them alive until this dedicated test process
                    // exits instead of freeing memory a late worker could use.
                    std::mem::forget(event);
                    std::mem::forget(self);
                    panic!("thin UAV queue/fence completion failed within 15s: wait status {waited:#x}");
                }
                assert!(crate::fence::completed(self.fence.0) >= value);
                eprintln!("thin UAV submission {value}: fence/landing completed in {:.3} ms", started.elapsed().as_secs_f64() * 1000.0);
                self
            }

            fn words(&self) -> Vec<u32> {
                // SAFETY: submit() observed the ordered queue fence after GPU
                // completion and landing; only this readback range is mapped.
                let words = unsafe {
                    let mut mapped = std::ptr::null_mut();
                    self.readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: BYTES as usize }), Some(&mut mapped)).expect("map completed GPU readback");
                    assert!(!mapped.is_null());
                    let words = std::slice::from_raw_parts(mapped.cast::<u32>(), WORDS).to_vec();
                    self.readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                    words
                };
                // SAFETY: this resource owns the still-live title mapping.
                let title = unsafe { std::slice::from_raw_parts(self.data, WORDS).to_vec() };
                assert_eq!(title, words, "thin GPU result did not land in title memory");
                words
            }

            fn reset(&self) {
                type Reset = extern "system" fn(This, This, This) -> HRESULT;
                assert_eq!(slot::<Reset>(self.list.0, 0x50)(self.list.0, self.allocator.0, std::ptr::null()), S_OK);
                self.bind_heap();
            }
        }

        #[test]
        #[ignore = "requires its own GPU process, diagnostics/debug layer and VICTORY_THIN=1; run serially"]
        fn gpu_thin_uav_uint_snapshots_replay_and_land() {
            uint_case(Validation::Required);
        }

        #[test]
        #[ignore = "hardware data/landing only; debug validation not performed; VICTORY_THIN=1"]
        fn gpu_functional_thin_uav_uint_snapshots_replay_and_land() {
            uint_case(Validation::DataOnly);
        }

        fn uint_case(validation: Validation) {
            let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let host = crate::host::host().expect("resident host GPU required");
            let errors = errors_for(host, validation);
            let fixture = Fixture::new(host);
            fixture.seed();
            let value = 0x81ab_02f3;
            fixture.clear(view(DXGI_FORMAT_R32_UINT, 5, 16), [value, 2, 3, 4], false, true);
            fixture.read_back(true);
            let fixture = fixture.submit();
            assert_eq!(fixture.replayed.load(Acquire), 2);
            let mut expected = vec![SENTINEL; WORDS];
            expected[7..12].fill(value);
            assert_eq!(fixture.words(), expected, "thin integer clear, snapshot or sentinel mismatch");
            drop(fixture);
            if let Some(errors) = &errors { errors.assert_clean(); }
        }

        #[test]
        #[ignore = "requires its own GPU process, diagnostics/debug layer and VICTORY_THIN=1; run serially"]
        fn gpu_thin_uav_float_snapshots_replay_and_land() {
            float_case(Validation::Required);
        }

        #[test]
        #[ignore = "hardware data/landing only; debug validation not performed; VICTORY_THIN=1"]
        fn gpu_functional_thin_uav_float_snapshots_replay_and_land() {
            float_case(Validation::DataOnly);
        }

        fn float_case(validation: Validation) {
            let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let host = crate::host::host().expect("resident host GPU required");
            let errors = errors_for(host, validation);
            let fixture = Fixture::new(host);
            fixture.seed();
            let bits = [-0.0f32, 1.25, -2.5, 4.0].map(f32::to_bits);
            fixture.clear(view(DXGI_FORMAT_R32G32B32A32_FLOAT, 2, 5), bits, true, true);
            fixture.read_back(true);
            let fixture = fixture.submit();
            assert_eq!(fixture.replayed.load(Acquire), 2);
            let mut expected = vec![SENTINEL; WORDS];
            for texel in expected[12..20].chunks_exact_mut(4) {
                texel.copy_from_slice(&bits);
            }
            assert_eq!(fixture.words(), expected, "thin float clear, snapshot or sentinel mismatch");
            drop(fixture);
            if let Some(errors) = &errors { errors.assert_clean(); }
        }

        #[test]
        #[ignore = "requires its own GPU process, diagnostics/debug layer and VICTORY_THIN=1; run serially"]
        fn gpu_thin_uav_reset_abandons_old_clear_before_new_submission() {
            reset_case(Validation::Required);
        }

        #[test]
        #[ignore = "hardware data/landing only; debug validation not performed; VICTORY_THIN=1"]
        fn gpu_functional_thin_uav_reset_abandons_old_clear_before_new_submission() {
            reset_case(Validation::DataOnly);
        }

        fn reset_case(validation: Validation) {
            let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let host = crate::host::host().expect("resident host GPU required");
            let errors = errors_for(host, validation);
            let fixture = Fixture::new(host);
            // Establish sentinel bytes on the native GPU before the abandoned
            // clear. The later recording does not reseed and mask a stale clear.
            fixture.seed();
            fixture.read_back(false);
            let fixture = fixture.submit();
            assert_eq!(fixture.words(), vec![SENTINEL; WORDS]);
            fixture.reset();
            fixture.clear(view(DXGI_FORMAT_R32_UINT, 0, WORDS as u32), [0xdead_beef; 4], false, false);
            // SAFETY: no chunk has been handed off and this test owns the front.
            let abandoned = unsafe { (*fixture.list.0.cast::<List>()).thin.recording.as_ref().unwrap().clone() };
            fixture.reset();
            assert!(abandoned.abandoned.load(Acquire));
            let value = 0x3141_5926;
            fixture.clear(view(DXGI_FORMAT_R32_UINT, 16, 8), [value; 4], false, true);
            fixture.read_back(true);
            let fixture = fixture.submit();
            assert_eq!(fixture.replayed.load(Acquire), 3);
            let mut expected = vec![SENTINEL; WORDS];
            expected[18..23].fill(value);
            assert_eq!(fixture.words(), expected, "reset replayed an abandoned clear or lost the new one");
            drop(fixture);
            if let Some(errors) = &errors { errors.assert_clean(); }
        }
    }
}
