//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VICTORY_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VICTORY_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;

pub(super) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at % 4 == 0 && len % 4 == 0 && at.checked_add(len).is_some_and(|end| end <= u32::MAX as usize)
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`VICTORY_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("VICTORY_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let code = compile(SCATTER, windows::core::s!("main"), windows::core::s!("cs_5_1")).ok()?;
        // SAFETY: the code lives through the calls; the root signature is
        // inside it.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            name(&pso, || "victory: changed words sent to the card".into());
            Some(Pass { root, pso })
        }
    })
    .as_ref()
}

/// Memory a submission's sends come from, mapped.
struct Chunk {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Chunk {}

/// Upload storage owned by one submission until its completion.
pub(super) struct Memory {
    chunks: Vec<Chunk>,
}

/// What submissions that have run gave back.
static SPARE: Mutex<Vec<Chunk>> = Mutex::new(Vec::new());

/// A large update is split rather than requiring one contiguous allocation.
const CHUNK: u64 = 16 << 20;

/// At most this much is kept (of the card's memory, with [`on_card`]).
fn kept() -> u64 {
    if on_card() { 256 << 20 } else { 768 << 20 }
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VICTORY_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_BAR").is_some_and(|v| v == "1"))
}

fn chunk_memory(host: &Host, size: u64) -> Option<Chunk> {
    if size == 0 || size > CHUNK {
        return None;
    }
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let fit = spare.iter().enumerate().filter(|(_, m)| m.size >= size && m.size <= CHUNK).min_by_key(|(_, m)| m.size).map(|(i, _)| i);
        if let Some(i) = fit {
            return Some(spare.swap_remove(i));
        }
    }
    // By doubles, so that the next of about this size finds it: what
    // submissions send differs from frame to frame.
    let size = size.max(8 << 20).next_power_of_two();
    let mapped = if on_card() { host.mapped_card_buffer(size, false) } else { None };
    let (buffer, data) = match mapped {
        Some(made) => made,
        None => host.upload_buffer(size)?,
    };
    name(&buffer, || "bytes a submission sends up".into());
    Some(Chunk {
        buffer,
        data: data as usize,
        size,
    })
}

/// The submission has run.
pub(super) fn give_back(memory: Memory) {
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    spare.extend(memory.chunks);
    spare.sort_by_key(|m| std::cmp::Reverse(m.size));
    while spare.iter().map(|m| m.size).sum::<u64>() > kept() {
        spare.remove(0);
    }
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: ranges copied (offset in the copy, in the memory,
/// bytes), and its pairs (where in the memory, how many).
struct Copy {
    runs: Vec<(usize, Slot, usize)>,
    pairs: Vec<(Slot, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    chunk: usize,
    at: u64,
}

#[derive(Default)]
struct Layout {
    sizes: Vec<u64>,
}

impl Layout {
    /// Reserves at most one bounded chunk. Every reservation is 16-byte aligned.
    fn reserve(&mut self, bytes: u64) -> Option<Slot> {
        if bytes == 0 || bytes > CHUNK {
            return None;
        }
        let bytes = bytes.checked_add(15)? & !15;
        if self.sizes.last().is_none_or(|used| *used + bytes > CHUNK) {
            self.sizes.push(0);
        }
        let chunk = self.sizes.len() - 1;
        let at = self.sizes[chunk];
        self.sizes[chunk] += bytes;
        Some(Slot { chunk, at })
    }
}

impl Copy {
    /// Validates the source extent before any dirty bytes are captured.
    fn plan(layout: &mut Layout, ranges: &[(usize, usize)], len: usize, scatter: bool) -> Option<Self> {
        let mut runs = Vec::new();
        let mut pairs = Vec::new();
        let mut words = 0u64;
        let mut end = 0;
        for &(a, b) in ranges {
            if a >= b || b > len || a < end {
                return None;
            }
            end = b;
            if scatter && short(a, b - a) {
                words = words.checked_add(((b - a) / 4) as u64)?;
            } else {
                let mut at = a;
                while at < b {
                    let n = (b - at).min(CHUNK as usize);
                    runs.push((at, layout.reserve(n as u64)?, n));
                    at += n;
                }
            }
        }
        while words > 0 {
            let n = words.min(CHUNK / 8);
            pairs.push((layout.reserve(n * 8)?, n as u32));
            words -= n;
        }
        Some(Self { runs, pairs })
    }
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    copies: Vec<Copy>,
    pass: Option<&'static Pass>,
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)]) -> Result<Option<Own>, &'static str> {
    take_with_pass(host, dirty, pass(host))
}

fn take_with_pass(host: &Host, dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)], pass: Option<&'static Pass>) -> Result<Option<Own>, &'static str> {
    let began = std::time::Instant::now();
    // The optional scatter pass is an optimization. If unavailable, capture
    // the same exact ranges for CopyBufferRegion, never mutable staging.
    let mut layout = Layout::default();
    let mut copies = Vec::with_capacity(dirty.len());
    for (shadow, ranges) in dirty {
        copies.push(Copy::plan(&mut layout, ranges, shadow.span().1 as usize, pass.is_some()).ok_or("invalid upload source extent")?);
    }
    if layout.sizes.is_empty() {
        return Ok(None);
    }
    let mut memory = Memory { chunks: Vec::with_capacity(layout.sizes.len()) };
    for size in layout.sizes {
        let Some(chunk) = chunk_memory(host, size) else {
            // Nothing has been submitted. These chunks can be reused; the
            // caller must stop instead of submitting an unstable source.
            give_back(memory);
            return Err("could not allocate bounded submission upload storage");
        };
        memory.chunks.push(chunk);
    }
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    let mut work: Vec<(usize, usize, usize, usize)> = Vec::new();
    for ((shadow, ranges), copy) in dirty.iter().zip(&copies) {
        let from = shadow.card_data() as usize;
        moves.extend(copy.runs.iter().map(|&(a, to, n)| (from + a, memory.chunks[to.chunk].data + to.at as usize, n)));
        let mut blocks = copy.pairs.iter();
        let mut current = blocks.next();
        let mut done = 0u32;
        for &(a, b) in ranges.iter().filter(|r| pass.is_some() && short(r.0, r.1 - r.0)) {
            let mut at = a;
            while at < b {
                let &(slot, count) = current.ok_or("missing scatter upload extent")?;
                let n = ((b - at) / 4).min((count - done) as usize);
                let to = memory.chunks[slot.chunk].data + slot.at as usize + done as usize * 8;
                work.push((from + at, to, n, at));
                at += n * 4;
                done += n as u32;
                if done == count {
                    current = blocks.next();
                    done = 0;
                }
            }
        }
    }
    let one = |i: usize| {
        for &(from, to, n, at) in &work[i * RUNS_AT_A_TIME..work.len().min((i + 1) * RUNS_AT_A_TIME)] {
            let mut to = to as *mut [u32; 2];
            for word in 0..n {
                // SAFETY: inside the copy's mapping (its CPU side, which
                // the thread that asked, and waits, alone writes in these
                // ranges) and inside the memory, which has room for every
                // pair, a piece of work's behind the last one's.
                unsafe {
                    let value = ((from + word * 4) as *const u32).read_unaligned();
                    to.write([(at + word * 4) as u32, value]);
                    to = to.add(1);
                }
            }
        }
    };
    crate::land::each_under(work.len().div_ceil(RUNS_AT_A_TIME), &one);
    STATS[0].fetch_add(moves.iter().map(|m| m.2 as u64).sum(), Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64, Ordering::Relaxed);
    STATS[2].fetch_add(copies.iter().flat_map(|c| &c.pairs).map(|p| u64::from(p.1)).sum(), Ordering::Relaxed);
    crate::shadow::copy_all(moves);
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Ok(Some(Own { memory, copies, pass }))
}

impl Own {
    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        _host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
        looked: impl Fn(&Shadow) -> bool,
    ) {
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
            for &(a, from, n) in &copy.runs {
                // SAFETY: the caller's; live buffers, ranges inside them.
                unsafe { list.CopyBufferRegion(&shadow.buffer, shadow.buffer_offset(a as u64), &self.memory.chunks[from.chunk].buffer, from.at, n as u64) };
            }
            let mut state = (looked(shadow) || !copy.runs.is_empty()).then_some(dest);
            if !copy.pairs.is_empty() {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_sides().is_some_and(|(_, before, _)| before.is_some());
            if let Some(was) = state
                && hashed
                && (!copy.runs.is_empty() || !copy.pairs.is_empty())
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                list.ResourceBarrier(&first);
            }
            if let Some(pass) = self.pass
                && self.copies.iter().any(|c| !c.pairs.is_empty())
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                for ((shadow, _), copy) in dirty.iter().zip(&self.copies).filter(|(_, c)| !c.pairs.is_empty()) {
                    list.SetComputeRootUnorderedAccessView(2, shadow.gpu(shadow.span().0));
                    const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    for &(slot, words) in &copy.pairs {
                        list.SetComputeRootShaderResourceView(1, self.memory.chunks[slot.chunk].buffer.GetGPUVirtualAddress());
                        let mut done = 0;
                        while done < words {
                            let n = (words - done).min(MOST);
                            let constants = [slot.at as u32 + done * 8, n];
                            list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                            list.Dispatch(n.div_ceil(64), 1, 1);
                            done += n;
                        }
                    }
                }
            }
            if !last.is_empty() {
                list.ResourceBarrier(&last);
            }
        }
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Memory {
        self.memory
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exercises real upload, scatter, readback and reuse on the selected GPU.
    /// Failure to create the device is a failure, never a skipped success.
    #[test]
    #[ignore = "requires an exclusive bounded GPU test window"]
    fn submission_upload_gpu_generations() {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        let host = host().expect("GPU test requires a D3D12 device");
        let size = CHUNK as usize + 137;
        let source = vec![0u8; size];
        let ranges = vec![(1, 4), (8, 12), (64, size - 3)];
        let fence: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
        let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();
        let mut submitted = 0;
        for prefix in [0, 256usize] {
            let total = prefix + size + 256;
            let native = host.uav_buffer(total as u64).unwrap();
            let staging = host.shared_buffer(size as u64).unwrap();
            let staged_at = staging.1;
            // SAFETY: the staging resource retains its full writable mapping;
            // this test alone accesses it until the exact GPU wait below.
            let shadow = unsafe {
                for (start, len, bias, data) in [
                    (0, size as u64, (total - size + 1) as u64, staging.1),
                    (0, u64::MAX, 1, staging.1),
                    (u64::MAX - 1, size as u64, 0, staging.1),
                    (0, size as u64 + 1, 0, staging.1),
                    (0, size as u64, 0, std::ptr::null_mut()),
                ] {
                    assert!(crate::shadow::by_address_view(start, len, native.clone(), bias, (staging.0.clone(), data)).is_none());
                }
                crate::shadow::by_address_view(source.as_ptr() as u64, size as u64, native.clone(), prefix as u64, staging)
            }.expect("explicit two-sided GPU view");
            assert_eq!(shadow.offset(source.as_ptr() as u64), prefix as u64);
            assert_eq!(shadow.gpu(source.as_ptr() as u64), unsafe { native.GetGPUVirtualAddress() } + prefix as u64);
            assert_eq!(shadow.card_data().cast_mut(), staged_at, "CPU staging stays at logical offset zero");
            assert!(shadow.carded());
            assert!(!shadow.in_place());
            let dirty = vec![(shadow.clone(), ranges.clone())];
            for scatter in [false, true] {
                let pass = scatter.then(|| pass(host).expect("GPU scatter pipeline"));
                for round in 0..8u8 {
                    let values = [round * 2 + 31, round * 2 + 32];
                    let mut owns = Vec::new();
                    for value in values {
                        // SAFETY: this test alone owns/writes the staging extent.
                        unsafe { (shadow.card_data() as *mut u8).write_bytes(value, size) };
                        owns.push(take_with_pass(host, &dirty, pass).unwrap().unwrap());
                    }
                    // Both inputs have been captured before either GPU consumer.
                    unsafe { (shadow.card_data() as *mut u8).write_bytes(0xee, size) };
                    let readback_size = total * 2 + size * 2;
                    let readback = host.read_back_buffer(readback_size as u64).unwrap();
                    let (zero, zero_data) = host.upload_buffer(total as u64).unwrap();
                    // The entire native resource starts with guards around a
                    // zero logical view. Both delayed consumers must preserve them.
                    unsafe {
                        zero_data.write_bytes(0xa5, total);
                        zero_data.add(prefix).write_bytes(0, size);
                    }
                    let mut lists = Vec::new();
                    let mut allocators = Vec::new();
                    for (i, own) in owns.iter().enumerate() {
                        let allocator: ID3D12CommandAllocator = unsafe { host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.unwrap();
                        let list: ID3D12GraphicsCommandList = unsafe { host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None) }.unwrap();
                        // SAFETY: test-owned, open lists and live bounded buffers.
                        unsafe {
                            if i == 0 {
                                list.CopyBufferRegion(&shadow.buffer, 0, &zero, 0, total as u64);
                            }
                            own.record(host, &list, &dirty, |_| false);
                            let state = if scatter { D3D12_RESOURCE_STATE_UNORDERED_ACCESS } else { D3D12_RESOURCE_STATE_COPY_DEST };
                            list.ResourceBarrier(&[transition(&shadow.buffer, state, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                            list.CopyBufferRegion(&readback, (i * total) as u64, &shadow.buffer, 0, total as u64);
                            list.CopyBufferRegion(&readback, (total * 2 + i * size) as u64, &shadow.buffer, shadow.buffer_offset(0), size as u64);
                            list.ResourceBarrier(&[transition(&shadow.buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                            list.Close().unwrap();
                        }
                        lists.push(list);
                        allocators.push(allocator);
                    }
                    submitted += 1;
                    let value = submitted;
                    unsafe {
                        host.queue.ExecuteCommandLists(&lists.iter().map(|l| Some(l.cast().unwrap())).collect::<Vec<_>>());
                        host.queue.Signal(&fence, value).unwrap();
                        fence.SetEventOnCompletion(value, event).unwrap();
                        assert_eq!(WaitForSingleObject(event, 30_000), WAIT_OBJECT_0, "bounded GPU wait");
                        let completed = fence.GetCompletedValue();
                        assert!(completed != u64::MAX && completed >= value, "actual GPU completion");
                        let mut data = std::ptr::null_mut();
                        readback.Map(0, None, Some(&mut data)).unwrap();
                        let bytes = std::slice::from_raw_parts(data.cast::<u8>(), readback_size);
                        for (i, value) in values.into_iter().enumerate() {
                            assert_eq!(
                                &bytes[total * 2 + i * size..total * 2 + (i + 1) * size],
                                &bytes[i * total + prefix..i * total + prefix + size],
                                "logical readback uses the native prefix"
                            );
                            for at in 0..total {
                                let expected = match at.checked_sub(prefix).filter(|&logical| logical < size) {
                                    Some(logical) => if ranges.iter().any(|&(a, b)| a <= logical && logical < b) { value } else { 0 },
                                    None => 0xa5,
                                };
                                assert_eq!(bytes[i * total + at], expected, "prefix={prefix}, scatter={scatter}, round={round}, generation={i}, byte={at}");
                            }
                        }
                        readback.Unmap(0, None);
                    }
                    // The fence, not preparation or recording, authorizes reuse.
                    for own in owns {
                        give_back(own.memory());
                    }
                    assert!(host.log_messages().is_none(), "D3D12 debug layer error");
                }
            }
        }
        unsafe { CloseHandle(event) }.unwrap();
        println!("GPU upload generations: 32 rounds, prefixes 0/256, copy and scatter, two delayed consumers per round, logical bytes and native guards exact");
    }

    #[test]
    fn upload_layout_splits_large_runs_without_losing_partial_bytes() {
        let mut layout = Layout::default();
        let len = CHUNK as usize * 2 + 37;
        let copy = Copy::plan(&mut layout, &[(3, len)], len, true).unwrap();
        assert_eq!(layout.sizes, [CHUNK, CHUNK, 48]);
        assert!(copy.pairs.is_empty());
        let mut next = 3;
        for (at, slot, n) in copy.runs {
            assert_eq!(at, next);
            assert_eq!(slot.at % 16, 0);
            assert!(slot.at + n as u64 <= layout.sizes[slot.chunk]);
            next += n;
        }
        assert_eq!(next, len);
    }

    #[test]
    fn upload_layout_rejects_invalid_and_overlapping_sources() {
        for ranges in [vec![(4, 3)], vec![(0, 17)], vec![(1, 5), (4, 8)], vec![(0, 0)]] {
            assert!(Copy::plan(&mut Layout::default(), &ranges, 16, true).is_none());
        }
        assert!(Layout::default().reserve(CHUNK + 1).is_none());
        assert!(Layout::default().reserve(0).is_none());
    }

    #[test]
    fn upload_layout_copy_fallback_preserves_short_and_unaligned_ranges() {
        let ranges = [(1, 3), (4, 8), (12, 20)];
        let mut layout = Layout::default();
        let copy = Copy::plan(&mut layout, &ranges, 32, false).unwrap();
        assert!(copy.pairs.is_empty());
        assert_eq!(copy.runs.iter().map(|r| (r.0, r.2)).collect::<Vec<_>>(), [(1, 2), (4, 4), (12, 8)]);
        let scatter = Copy::plan(&mut Layout::default(), &ranges, 32, true).unwrap();
        assert_eq!(scatter.runs.iter().map(|r| (r.0, r.2)).collect::<Vec<_>>(), [(1, 2)]);
        assert_eq!(scatter.pairs.iter().map(|r| r.1).sum::<u32>(), 3);
    }

    #[test]
    fn upload_layout_keeps_offsets_bounded_above_four_gibibytes() {
        let mut layout = Layout::default();
        for _ in 0..300 {
            let copy = Copy::plan(&mut layout, &[(0, CHUNK as usize)], CHUNK as usize, true).unwrap();
            assert!(copy.runs[0].1.at + copy.runs[0].2 as u64 <= CHUNK);
        }
        assert_eq!(layout.sizes.len(), 300);
        assert!(layout.sizes.iter().sum::<u64>() > u32::MAX as u64);
        let at = u32::MAX as usize + 1;
        let copy = Copy::plan(&mut layout, &[(at, at + 4)], at + 4, true).unwrap();
        assert!(copy.pairs.is_empty());
        assert_eq!(copy.runs[0].0, at);
    }

    #[test]
    fn upload_layout_splits_scatter_pair_storage() {
        let ranges: Vec<_> = (0..(CHUNK as usize / 8 + 3)).map(|i| (i * 8, i * 8 + 4)).collect();
        let mut layout = Layout::default();
        let copy = Copy::plan(&mut layout, &ranges, ranges.last().unwrap().1, true).unwrap();
        assert!(copy.runs.is_empty());
        assert_eq!(copy.pairs.len(), 2);
        assert_eq!(copy.pairs[0].1, CHUNK as u32 / 8);
        assert_eq!(copy.pairs[1].1, 3);
        assert!(layout.sizes.iter().all(|size| *size <= CHUNK));
    }
}
