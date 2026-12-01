//! Ignored, serial GPU regressions for the title's unordered clear methods.
//! Run with diagnostics, VICTORY_D3D12_DEBUG=1 and VICTORY_THIN=0.

use super::*;
use crate::object::{IUNKNOWN, slot};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, PCSTR};

const WORDS: usize = 64;
const BYTES: u64 = (WORDS * 4) as u64;
const SENTINEL: u32 = 0x5aa5_f00d;
static SERIAL: Mutex<()> = Mutex::new(());

struct TitleObject(This);

impl Drop for TitleObject {
    fn drop(&mut self) {
        if !self.0.is_null() {
            slot::<extern "system" fn(This) -> u32>(self.0, 0x10)(self.0);
        }
    }
}

/// Host::execute drains its info queue. A callback keeps errors observable
/// even when that drain happens before the test can inspect the queue.
pub(super) struct DebugErrors {
    queue: ID3D12InfoQueue1,
    cookie: u32,
    errors: Box<AtomicU32>,
}

unsafe extern "system" fn debug_message(
    _: D3D12_MESSAGE_CATEGORY,
    severity: D3D12_MESSAGE_SEVERITY,
    _: D3D12_MESSAGE_ID,
    _: PCSTR,
    context: *mut c_void,
) {
    if severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 {
        // SAFETY: DebugErrors keeps this allocation alive until unregister.
        unsafe { &*context.cast::<AtomicU32>() }.fetch_add(1, Ordering::Relaxed);
    }
}

impl DebugErrors {
    pub(super) fn new(host: &crate::host::Host) -> Self {
        let queue: ID3D12InfoQueue1 = host.device.cast().expect(
            "requires a diagnostics build and VICTORY_D3D12_DEBUG=1 on a host with the debug layer",
        );
        let mut errors = Box::new(AtomicU32::new(0));
        let mut cookie = 0;
        // SAFETY: the callback owns no API state and its context stays live.
        unsafe {
            queue
                .RegisterMessageCallback(
                    Some(debug_message),
                    D3D12_MESSAGE_CALLBACK_IGNORE_FILTERS,
                    (&mut *errors as *mut AtomicU32).cast(),
                    &mut cookie,
                )
                .expect("register D3D12 debug callback");
        }
        Self {
            queue,
            cookie,
            errors,
        }
    }

    pub(super) fn assert_clean(&self) {
        assert_eq!(
            self.errors.load(Ordering::Relaxed),
            0,
            "D3D12 error; inspect captured test output"
        );
    }
}

impl Drop for DebugErrors {
    fn drop(&mut self) {
        // SAFETY: this cookie belongs to this still-live queue and context.
        let _ = unsafe { self.queue.UnregisterMessageCallback(self.cookie) };
    }
}

#[derive(Clone, Copy)]
pub(super) enum Validation {
    Required,
    DataOnly,
}

pub(super) fn errors_for(host: &crate::host::Host, validation: Validation) -> Option<DebugErrors> {
    match validation {
        Validation::Required => Some(DebugErrors::new(host)),
        Validation::DataOnly => {
            // These separately named cases assert data/landing only. They do
            // not manufacture a zero debug-error count on hosts without it.
            let luid = unsafe { host.device.GetAdapterLuid() };
            eprintln!("UAV data-only: adapterLuid={:08x}:{:08x}; debug validation NOT performed",
                luid.HighPart as u32, luid.LowPart);
            None
        }
    }
}

#[repr(C)]
struct HeapInput {
    desc: [u32; 4],
    placement: [u64; 2],
}

fn heap(visible: bool) -> TitleObject {
    let input = HeapInput {
        desc: [0, 8, u32::from(visible), 0],
        placement: [0; 2],
    };
    let mut out = std::ptr::null();
    assert_eq!(
        crate::descriptor::create_heap(
            std::ptr::null(),
            std::ptr::from_ref(&input).cast(),
            &IUNKNOWN,
            &mut out,
        ),
        S_OK
    );
    TitleObject(out)
}

fn title_resource(desc: &D3D12_RESOURCE_DESC) -> TitleObject {
    let properties = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut out = std::ptr::null();
    assert_eq!(
        crate::resource::create_committed(
            std::ptr::null(),
            std::ptr::from_ref(&properties).cast(),
            0,
            std::ptr::from_ref(desc).cast(),
            0,
            std::ptr::null(),
            &IUNKNOWN,
            &mut out,
        ),
        S_OK
    );
    TitleObject(out)
}

fn buffer() -> TitleObject {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: BYTES,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    title_resource(&desc)
}

/// A fully initialized console UAV description, including its padding.
fn view(format: DXGI_FORMAT, first: u64, count: u32, stride: u32, raw: bool) -> [u32; 10] {
    [
        format.0 as u32,
        1,
        first as u32,
        (first >> 32) as u32,
        count,
        stride,
        0,
        0,
        u32::from(raw),
        0,
    ]
}

struct Fixture {
    // Lists release their descriptor slots before the heaps disappear.
    list: TitleObject,
    allocator: TitleObject,
    cpu_heap: TitleObject,
    gpu_heap: TitleObject,
    resource: TitleObject,
    data: *mut u32,
}

impl Fixture {
    fn new() -> Self {
        Self::with_resource(buffer())
    }

    fn with_resource(resource: TitleObject) -> Self {
        assert!(
            !thin::wanted(),
            "run these direct-wrapper cases with VICTORY_THIN=0"
        );
        let mut allocator = std::ptr::null();
        assert_eq!(
            create_allocator(std::ptr::null(), 0, &IUNKNOWN, &mut allocator),
            S_OK
        );
        let mut list = std::ptr::null();
        assert_eq!(
            create_list(
                std::ptr::null(),
                0,
                0,
                allocator,
                std::ptr::null(),
                &IUNKNOWN,
                &mut list
            ),
            S_OK
        );
        assert!(
            host_list_held(list).is_some(),
            "expected a direct host recording"
        );
        let data = match crate::resource::buffer_bytes(resource.0) {
            Some((data, len)) => {
                assert_eq!(len, BYTES);
                data.cast()
            }
            None => std::ptr::null_mut(),
        };
        let fixture = Self {
            list: TitleObject(list),
            allocator: TitleObject(allocator),
            cpu_heap: heap(false),
            gpu_heap: heap(true),
            resource,
            data,
        };
        if !fixture.data.is_null() {
            fixture.initialize();
        }
        fixture.bind_heap();
        fixture
    }

    fn initialize(&self) {
        assert!(
            !self.data.is_null(),
            "only buffer fixtures have a CPU word mapping"
        );
        // SAFETY: the title buffer owns this entire mapping until release.
        unsafe { std::slice::from_raw_parts_mut(self.data, WORDS).fill(SENTINEL) };
    }

    fn bind_heap(&self) {
        type SetHeaps = extern "system" fn(This, u32, *const This);
        slot::<SetHeaps>(self.list.0, 0x100)(self.list.0, 1, &self.gpu_heap.0);
    }

    fn cpu(&self) -> u64 {
        crate::descriptor::heap(self.cpu_heap.0).start
    }
    fn gpu(&self) -> u64 {
        crate::descriptor::heap(self.gpu_heap.0).start
    }

    fn install(&self, desc: &[u32; 10]) {
        for handle in [self.cpu(), self.gpu()] {
            crate::descriptor::create_uav(
                std::ptr::null(),
                self.resource.0,
                std::ptr::null(),
                desc,
                handle,
            );
        }
        assert_ne!(
            self.cpu(),
            self.gpu(),
            "CPU and GPU descriptors must come from different heaps"
        );
    }

    fn clear_and_read(
        &self,
        host: &crate::host::Host,
        desc: [u32; 10],
        mut values: [u32; 4],
        float: bool,
        rects: &[Rect],
        mutate_after_call: bool,
    ) -> Vec<u32> {
        self.install(&desc);
        let recorded_view = crate::descriptor::view(self.cpu()).expect("recorded CPU UAV");
        let (shadow, _, _) =
            crate::descriptor::host::buffer_copy(&recorded_view).expect("UAV host copy");
        let list = host_list_held(self.list.0).unwrap();
        assert!(shadow.offset_in(self.data as u64).is_some());
        assert!(shadow.left(self.data as u64) >= BYTES);
        // Seed the entire resource so GPU readback can check sentinels
        // outside the UAV. The clear itself refreshes only the view range.
        shadow.refresh(list, self.data as u64, BYTES);
        type Clear = extern "system" fn(This, u64, u64, This, *const [u32; 4], u32, *const Rect);
        let clear = slot::<Clear>(self.list.0, if float { 0x1b0 } else { 0x1a8 });
        clear(
            self.list.0,
            self.gpu(),
            self.cpu(),
            self.resource.0,
            &values,
            rects.len() as u32,
            rects.as_ptr(),
        );
        if mutate_after_call {
            let replacement = view(DXGI_FORMAT_R32_UINT, 0, 1, 0, false);
            crate::descriptor::create_uav(
                std::ptr::null(),
                self.resource.0,
                std::ptr::null(),
                &replacement,
                self.cpu(),
            );
            values.fill(0xdead_beef);
            std::hint::black_box(&values);
        }
        let back = host.read_back_buffer(BYTES).expect("readback buffer");
        list.keep(&back);
        // SAFETY: the clear promoted this buffer to UAV. The copy observes
        // its GPU result and leaves it in the state expected by writeback.
        unsafe {
            list.list.ResourceBarrier(&[crate::host::transition(
                &shadow.buffer,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(
                &back,
                0,
                &shadow.buffer,
                shadow.offset(self.data as u64),
                BYTES,
            );
            list.list.ResourceBarrier(&[crate::host::transition(
                &shadow.buffer,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
        assert_eq!(close(self.list.0), S_OK);
        assert_eq!(
            host.log_messages(),
            None,
            "record-time D3D12 validation failed"
        );
        host.execute(&[list]);
        // SAFETY: synchronous execution has completed; map only this range.
        let gpu = unsafe {
            let mut mapped = std::ptr::null_mut();
            let range = D3D12_RANGE {
                Begin: 0,
                End: BYTES as usize,
            };
            back.Map(0, Some(&range), Some(&mut mapped))
                .expect("map GPU result");
            assert!(!mapped.is_null());
            let words = std::slice::from_raw_parts(mapped.cast::<u32>(), WORDS).to_vec();
            back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            words
        };
        // gpu_writes must also land the result back in the title mapping.
        let cpu = unsafe { std::slice::from_raw_parts(self.data, WORDS).to_vec() };
        assert_eq!(cpu, gpu, "GPU clear was not reflected in title CPU memory");
        gpu
    }

    fn reset(&self) {
        assert_eq!(reset(self.list.0, self.allocator.0, std::ptr::null()), S_OK);
        self.initialize();
        self.bind_heap();
    }
}

#[test]
#[ignore = "requires GPU + diagnostics/debug layer; run serially with VICTORY_THIN=0"]
fn gpu_uav_uint_clears_typed_raw_and_structured_subviews() {
    uint_case(Validation::Required);
}

#[test]
#[ignore = "hardware data/readback only; debug validation not performed; VICTORY_THIN=0"]
fn gpu_functional_uav_uint_clears_typed_raw_and_structured_subviews() {
    uint_case(Validation::DataOnly);
}

fn uint_case(validation: Validation) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let host = crate::host::host().expect("host GPU required");
    let errors = errors_for(host, validation);
    for (name, desc, first_word, words) in [
        ("typed", view(DXGI_FORMAT_R32_UINT, 5, 12, 0, false), 5, 12),
        ("raw", view(DXGI_FORMAT_R32_TYPELESS, 8, 10, 0, true), 8, 10),
        (
            "structured",
            view(DXGI_FORMAT_UNKNOWN, 2, 4, 16, false),
            8,
            16,
        ),
    ] {
        let fixture = Fixture::new();
        let value = 0x81ab_02f3;
        let gpu = fixture.clear_and_read(host, desc, [value, 2, 3, 4], false, &[], true);
        let mut expected = vec![SENTINEL; WORDS];
        expected[first_word..first_word + words].fill(value);
        assert_eq!(gpu, expected, "{name}: clear/subview or sentinel mismatch");
        drop(fixture);
        if let Some(errors) = &errors { errors.assert_clean(); }
    }
}

#[test]
#[ignore = "requires GPU + diagnostics/debug layer; run serially with VICTORY_THIN=0"]
fn gpu_uav_float_preserves_value_bits_and_reset_starts_new_recording() {
    float_case(Validation::Required);
}

#[test]
#[ignore = "hardware data/readback only; debug validation not performed; VICTORY_THIN=0"]
fn gpu_functional_uav_float_preserves_value_bits_and_reset_starts_new_recording() {
    float_case(Validation::DataOnly);
}

fn float_case(validation: Validation) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let host = crate::host::host().expect("host GPU required");
    let errors = errors_for(host, validation);
    let fixture = Fixture::new();
    for values in [[-0.0f32, 1.25, -2.5, 4.0], [0.5, -1.75, 2.0, 8.0]] {
        let bits = values.map(f32::to_bits);
        let gpu = fixture.clear_and_read(
            host,
            view(DXGI_FORMAT_R32G32B32A32_FLOAT, 2, 5, 0, false),
            bits,
            true,
            &[],
            true,
        );
        let mut expected = vec![SENTINEL; WORDS];
        for pixel in expected[8..28].chunks_exact_mut(4) {
            pixel.copy_from_slice(&bits);
        }
        assert_eq!(
            gpu, expected,
            "float clear must preserve lane values and untouched texels"
        );
        fixture.reset();
    }
    drop(fixture);
    if let Some(errors) = &errors { errors.assert_clean(); }
}

#[test]
#[ignore = "requires GPU + diagnostics/debug layer; run serially with VICTORY_THIN=0"]
fn gpu_uav_partial_rect_preserves_untouched_elements() {
    buffer_rect_case(Validation::Required);
}

#[test]
#[ignore = "hardware data/readback only; debug validation not performed; VICTORY_THIN=0"]
fn gpu_functional_uav_partial_rect_preserves_untouched_elements() {
    buffer_rect_case(Validation::DataOnly);
}

fn buffer_rect_case(validation: Validation) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let host = crate::host::host().expect("host GPU required");
    let errors = errors_for(host, validation);
    let fixture = Fixture::new();
    let rect = Rect {
        left: 2,
        top: 0,
        right: 7,
        bottom: 1,
    };
    let gpu = fixture.clear_and_read(
        host,
        view(DXGI_FORMAT_R32_UINT, 4, 12, 0, false),
        [17, 18, 19, 20],
        false,
        &[rect],
        false,
    );
    let mut expected = vec![SENTINEL; WORDS];
    expected[6..11].fill(17);
    assert_eq!(
        gpu, expected,
        "rectangle coordinates are relative to the UAV subview"
    );
    drop(fixture);
    if let Some(errors) = &errors { errors.assert_clean(); }
}

#[test]
#[ignore = "requires GPU + diagnostics/debug layer; run serially with VICTORY_THIN=0"]
fn gpu_uav_structured_partial_rect_scales_element_coordinates() {
    structured_rect_case(Validation::Required);
}

#[test]
#[ignore = "hardware data/readback only; debug validation not performed; VICTORY_THIN=0"]
fn gpu_functional_uav_structured_partial_rect_scales_element_coordinates() {
    structured_rect_case(Validation::DataOnly);
}

fn structured_rect_case(validation: Validation) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let host = crate::host::host().expect("host GPU required");
    let errors = errors_for(host, validation);
    let fixture = Fixture::new();
    let rect = Rect {
        left: 1,
        top: 0,
        right: 4,
        bottom: 1,
    };
    let value = 0xa123_4567;
    let gpu = fixture.clear_and_read(
        host,
        view(DXGI_FORMAT_UNKNOWN, 2, 6, 16, false),
        [value, 2, 3, 4],
        false,
        &[rect],
        true,
    );
    let mut expected = vec![SENTINEL; WORDS];
    // Structure 2 starts the view. Rectangle [1,4) clears structures 3..6,
    // four dwords apiece, after the clear producer's raw-view conversion.
    expected[12..24].fill(value);
    assert_eq!(
        gpu, expected,
        "structured rectangles must scale by stride/4"
    );
    drop(fixture);
    if let Some(errors) = &errors { errors.assert_clean(); }
}

fn texture_view(format: DXGI_FORMAT, mip: u32, slice: u32, layers: u16) -> [u32; 10] {
    let mut desc = [0; 10];
    desc[0] = format.0 as u32;
    desc[1] = if layers == 1 {
        D3D12_UAV_DIMENSION_TEXTURE2D.0 as u32
    } else {
        D3D12_UAV_DIMENSION_TEXTURE2DARRAY.0 as u32
    };
    desc[2] = mip;
    if layers > 1 {
        desc[3] = slice;
        desc[4] = 1;
    }
    desc
}

fn record_texture_clear(
    fixture: &Fixture,
    desc: [u32; 10],
    values: [u32; 4],
    float: bool,
    rects: &[Rect],
) {
    fixture.install(&desc);
    type Clear = extern "system" fn(This, u64, u64, This, *const [u32; 4], u32, *const Rect);
    slot::<Clear>(fixture.list.0, if float { 0x1b0 } else { 0x1a8 })(
        fixture.list.0,
        fixture.gpu(),
        fixture.cpu(),
        fixture.resource.0,
        &values,
        rects.len() as u32,
        rects.as_ptr(),
    );
}

fn texture_words(host: &crate::host::Host, fixture: &Fixture, channels: usize) -> Vec<Vec<u32>> {
    let list = host_list_held(fixture.list.0).unwrap();
    let texture = crate::resource::host_resource(fixture.resource.0).expect("host texture");
    // SAFETY: the fixture owns the title resource and this host copy.
    let desc = unsafe { texture.GetDesc() };
    let count = u32::from(desc.MipLevels) * u32::from(desc.DepthOrArraySize);
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut bytes = 0;
    // SAFETY: outputs hold one footprint for each of these single-plane subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &desc,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            None,
            None,
            Some(&mut bytes),
        );
    }
    assert!(bytes > 0);
    let back = host
        .read_back_buffer(bytes)
        .expect("texture readback buffer");
    list.keep(&back);
    list.keep(texture);
    ensure_state(list, fixture.resource.0, 0x800);
    for (subresource, &footprint) in footprints.iter().enumerate() {
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed pointers; these locations never release them.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: subresource as u32,
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above; the test and list keep the buffer alive.
            pResource: unsafe { std::mem::transmute_copy(&back) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        // SAFETY: live resources, valid queried footprint and source state.
        unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    assert_eq!(close(fixture.list.0), S_OK);
    assert_eq!(
        host.log_messages(),
        None,
        "record-time texture validation failed"
    );
    host.execute(&[list]);
    let mut mapped = std::ptr::null_mut();
    // SAFETY: execution is complete and the queried footprint range is valid.
    unsafe {
        back.Map(
            0,
            Some(&D3D12_RANGE {
                Begin: 0,
                End: bytes as usize,
            }),
            Some(&mut mapped),
        )
        .expect("map texture result");
    }
    assert!(!mapped.is_null());
    let mut result = Vec::with_capacity(footprints.len());
    for footprint in footprints {
        assert_eq!(footprint.Footprint.Depth, 1);
        let row_words = footprint.Footprint.Width as usize * channels;
        assert!(footprint.Footprint.RowPitch as usize >= row_words * 4);
        let mut words = Vec::with_capacity(row_words * footprint.Footprint.Height as usize);
        for y in 0..footprint.Footprint.Height as usize {
            let offset = footprint.Offset as usize + y * footprint.Footprint.RowPitch as usize;
            // SAFETY: each packed row lies in its queried footprint.
            let row = unsafe {
                std::slice::from_raw_parts(mapped.cast::<u8>().add(offset).cast::<u32>(), row_words)
            };
            words.extend_from_slice(row);
        }
        result.push(words);
    }
    // SAFETY: matching map above; no bytes were written by this CPU mapping.
    unsafe { back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
    result
}

fn texture_case(format: DXGI_FORMAT, layers: u16, float: bool, validation: Validation) {
    let host = crate::host::host().expect("host GPU required");
    let errors = errors_for(host, validation);
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 8,
        Height: 4,
        DepthOrArraySize: layers,
        MipLevels: 2,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let fixture = Fixture::with_resource(title_resource(&desc));
    let channels = if float { 4 } else { 1 };
    let (base, changed) = if float {
        (
            [0.125f32, 1.5, -2.25, 4.0].map(f32::to_bits),
            [-0.0f32, 2.5, 8.0, -1.25].map(f32::to_bits),
        )
    } else {
        ([0x1234_5678, 9, 10, 11], [0x8123_4567, 21, 22, 23])
    };
    // Full clears establish independent nonzero sentinels in every mip
    // and slice through the original title wrapper, before the partial clear.
    for slice in 0..u32::from(layers) {
        for mip in 0..2 {
            record_texture_clear(
                &fixture,
                texture_view(format, mip, slice, layers),
                base,
                float,
                &[],
            );
        }
    }
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    };
    // SAFETY: the caller orders its full clears before overlapping writes.
    unsafe {
        host_list_held(fixture.list.0)
            .unwrap()
            .list
            .ResourceBarrier(&[barrier])
    };
    let target_slice = u32::from(layers) - 1;
    let rect = Rect {
        left: 1,
        top: 0,
        right: 3,
        bottom: 2,
    };
    record_texture_clear(
        &fixture,
        texture_view(format, 1, target_slice, layers),
        changed,
        float,
        &[rect],
    );
    // Rewriting the CPU descriptor must not redirect the recorded GPU clear.
    let replacement = texture_view(format, 0, 0, layers);
    crate::descriptor::create_uav(
        std::ptr::null(),
        fixture.resource.0,
        std::ptr::null(),
        &replacement,
        fixture.cpu(),
    );
    let result = texture_words(host, &fixture, channels);
    assert_eq!(result.len(), 2 * layers as usize);
    for slice in 0..u32::from(layers) {
        for mip in 0..2 {
            let width = 8usize >> mip;
            let height = 4usize >> mip;
            let mut expected = Vec::with_capacity(width * height * channels);
            for y in 0..height {
                for x in 0..width {
                    let values =
                        if slice == target_slice && mip == 1 && (1..3).contains(&x) && y < 2 {
                            &changed
                        } else {
                            &base
                        };
                    expected.extend_from_slice(&values[..channels]);
                }
            }
            let subresource = (mip + 2 * slice) as usize;
            assert_eq!(
                result[subresource], expected,
                "texture mip {mip}, slice {slice}"
            );
        }
    }
    drop(fixture);
    if let Some(errors) = &errors { errors.assert_clean(); }
}

#[test]
#[ignore = "requires GPU + diagnostics/debug layer; run serially with VICTORY_THIN=0"]
fn gpu_uav_texture_uint_clears_mips_slices_and_partial_rect() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    texture_case(DXGI_FORMAT_R32_UINT, 2, false, Validation::Required);
}

#[test]
#[ignore = "requires GPU + diagnostics/debug layer; run serially with VICTORY_THIN=0"]
fn gpu_uav_texture_float_clears_full_mips_and_partial_rect() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    texture_case(DXGI_FORMAT_R32G32B32A32_FLOAT, 1, true, Validation::Required);
}

#[test]
#[ignore = "hardware data/readback only; debug validation not performed; VICTORY_THIN=0"]
fn gpu_functional_uav_texture_uint_clears_mips_slices_and_partial_rect() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    texture_case(DXGI_FORMAT_R32_UINT, 2, false, Validation::DataOnly);
}

#[test]
#[ignore = "hardware data/readback only; debug validation not performed; VICTORY_THIN=0"]
fn gpu_functional_uav_texture_float_clears_full_mips_and_partial_rect() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    texture_case(DXGI_FORMAT_R32G32B32A32_FLOAT, 1, true, Validation::DataOnly);
}
