#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <intrin.h>

#include "vd_copy_hook.h"

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <stdexcept>

extern "C" {
uint32_t vd_copy_test_avx512 = 0;
uint8_t vd_copy_test_pattern[32][64]{};
alignas(64) uint8_t vd_ring_entry_state[3776]{};
}

namespace {

[[noreturn]] void fail(const char* expression, int line) {
    std::fprintf(stderr, "FAIL line %d: %s\n", line, expression);
    std::abort();
}
#define CHECK(expression) do { if (!(expression)) fail(#expression, __LINE__); } while (false)

struct CpuState {
    uint64_t gpr[16]{};
    uint64_t flags{};
    uint64_t padding[3]{};
    uint8_t vectors[16][32]{};
    uint8_t xstate_padding[32]{};
    alignas(64) std::array<uint8_t, 3072> xstate{};
};
static_assert(offsetof(CpuState, vectors) == 160);
static_assert(offsetof(CpuState, xstate) == 0x2C0);

extern "C" void VdCopyHook_TestState(void* code, const CpuState* input, CpuState* output);
extern "C" void VdCopyHook_TestClobber();
extern "C" void VdCopyHook_Thunk();
extern "C" void VdRingHook_P1Thunk();
extern "C" void VdRingHook_P2Thunk();
extern "C" char VdCopyHook_Thunk_RdiClobbered;
extern "C" char VdCopyHook_Thunk_BeforeRdiSave;
extern "C" char VdCopyHook_Thunk_BeforeReport;
extern "C" char VdCopyHook_Thunk_AfterReport;
extern "C" char VdRingHook_P1Thunk_RdiClobbered;
extern "C" char VdRingHook_P1Thunk_BeforeRdiSave;
extern "C" char VdRingHook_P1Thunk_BeforeReport;
extern "C" char VdRingHook_P1Thunk_AfterReport;
extern "C" char VdRingHook_P2Thunk_RdiClobbered;
extern "C" char VdRingHook_P2Thunk_BeforeRdiSave;
extern "C" char VdRingHook_P2Thunk_BeforeReport;
extern "C" char VdRingHook_P2Thunk_AfterReport;
extern "C" void VdCopyHook_TestPostState();
extern "C" void VdCopyHook_TestCaptureEntry();

uint64_t calls = 0;
uint64_t notifications = 0;
void* observed_destination = nullptr;
const void* observed_source = nullptr;
size_t observed_length = 0;
uint64_t original_entry_flags = 0;
uint64_t original_entry_rsp = 0;
uint64_t original_entry_return = 0;
uint32_t active_role = 0;
uint64_t expected_helper_notifications = 0;
std::array<CpuState, 5> expected_ring_entries{};
std::array<uint64_t, 4> helper_arguments{};
uint8_t* expected_ring_destination = nullptr;
const uint8_t* expected_ring_source = nullptr;
size_t expected_ring_length = 0;
VdInterceptEvent last_event{};
std::array<VdInterceptEvent, 8> phase_events{};
size_t phase_event_count = 0;
bool phase_observed = false;
bool phase_throw = false;
bool phase_nested = false;
uintptr_t nested_phase_function = 0;
uint64_t expected_throw_return = 0;

extern "C" void* original(void* destination, const void* source, size_t length) {
    ++calls;
    observed_destination = destination;
    observed_source = source;
    observed_length = length;
    std::memcpy(destination, source, length);
    return destination;
}

extern "C" uint64_t ring_original(uint64_t owner, uint64_t binding, uint64_t data, uint64_t fourth) {
    ++calls;
    CHECK(notifications == expected_helper_notifications);
    helper_arguments = {owner, binding, data, fourth};
    CHECK(data == reinterpret_cast<uintptr_t>(expected_ring_destination));
    CHECK(std::memcmp(expected_ring_destination, expected_ring_source, expected_ring_length) == 0);
    return 0x123456789ABCDEF0;
}

uint64_t phase_original(uint64_t owner, uint64_t phase, uint64_t third, uint64_t fourth) {
    CHECK(GetLastError() == 0x5151);
    ++calls;
    helper_arguments = {owner, phase, third, fourth};
    if (!phase_nested) CHECK(phase_event_count == (phase_observed ? 1u : 0u));
    else CHECK(phase_event_count == (phase == 1 ? 1u : 2u));
    SetLastError(0x6666);
    if (phase_throw) throw std::runtime_error("synthetic ring helper failure");
    if (phase_nested && phase == 1) {
        using Nested = uint64_t (*)(uint64_t,uint64_t,uint64_t,uint64_t);
        SetLastError(0x5151);
        CHECK(reinterpret_cast<Nested>(nested_phase_function)(owner,2,third,fourth) == 0x123456789ABCDEF0);
        CHECK(phase_event_count == 3 && GetLastError() == 0x6666);
    }
    return 0x123456789ABCDEF0;
}

__declspec(noinline) uint64_t throwing_ring_original(uint64_t owner, uint64_t binding,
    uint64_t data, uint64_t fourth) {
    ++calls;
    CHECK(owner == 11 && fourth == 0);
    CHECK(binding == reinterpret_cast<uintptr_t>(expected_ring_source));
    CHECK(data == reinterpret_cast<uintptr_t>(expected_ring_destination));
    CHECK(notifications == 1 && calls == 1);
    CHECK(reinterpret_cast<uintptr_t>(_ReturnAddress()) == expected_throw_return);
    throw std::runtime_error("synthetic ring helper failure");
}

std::array<uint8_t, 4096> fixture(bool ring = false, uintptr_t phase_target = 0) {
    std::array<uint8_t, 4096> bytes{};
    // A real Win64 caller with shadow space. LEA leaves status flags alone.
    const uint8_t function[] = {0x48,0x8D,0x64,0x24,0xD8,0xE8,0,0,0,0,
        0x48,0x8D,0x64,0x24,0x28,0xC3};
    std::memcpy(bytes.data() + 0x100, function, sizeof(function));
    const int32_t displacement = 0x300 - (0x105 + 5);
    std::memcpy(bytes.data() + 0x106, &displacement, sizeof(displacement));
    // Record entry flags without changing them, call the C++ copy producer,
    // then establish deterministic post-call flags. A compiled producer's
    // ADD-RSP epilogue otherwise varies PF with its different stack address.
    const uint8_t record[] = {0x50,0x48,0xB8,0,0,0,0,0,0,0,0,0x9C,0x8F,0,0x58};
    std::memcpy(bytes.data() + 0x300, record, sizeof(record));
    const auto flags_address = reinterpret_cast<uintptr_t>(&original_entry_flags);
    std::memcpy(bytes.data() + 0x303, &flags_address, sizeof(flags_address));
    const uint8_t stack_record[] = {0x50,0x52,0x48,0xB8,0,0,0,0,0,0,0,0,
        0x48,0x8D,0x54,0x24,0x10,0x48,0x89,0x10,0x48,0x8B,0x54,0x24,0x10,
        0x48,0xB8,0,0,0,0,0,0,0,0,0x48,0x89,0x10,0x5A,0x58};
    const size_t stack_offset = 0x300 + sizeof(record);
    std::memcpy(bytes.data() + stack_offset, stack_record, sizeof(stack_record));
    const auto rsp_address = reinterpret_cast<uintptr_t>(&original_entry_rsp);
    const auto return_address = reinterpret_cast<uintptr_t>(&original_entry_return);
    std::memcpy(bytes.data() + stack_offset + 4, &rsp_address, sizeof(rsp_address));
    std::memcpy(bytes.data() + stack_offset + 27, &return_address, sizeof(return_address));
    const uint8_t produce[] = {0x48,0x8D,0x64,0x24,0xD8,0xFF,0x15,0x18,0,0,0,
        0xFF,0x15,0x1A,0,0,0,0xFF,0x15,0x1C,0,0,0,
        0x48,0x8D,0x64,0x24,0x28,0x68,0xC3,0x02,0,0,0x9D,0xC3};
    const size_t produce_offset = stack_offset + sizeof(stack_record);
    std::memcpy(bytes.data() + produce_offset, produce, sizeof(produce));
    const auto capture = reinterpret_cast<uintptr_t>(&VdCopyHook_TestCaptureEntry);
    std::memcpy(bytes.data() + produce_offset + sizeof(produce), &capture, sizeof(capture));
    const auto target = phase_target ? phase_target : ring ? reinterpret_cast<uintptr_t>(&ring_original)
        : reinterpret_cast<uintptr_t>(&original);
    std::memcpy(bytes.data() + produce_offset + sizeof(produce) + sizeof(capture), &target, sizeof(target));
    const auto post_state = reinterpret_cast<uintptr_t>(&VdCopyHook_TestPostState);
    std::memcpy(bytes.data() + produce_offset + sizeof(produce) + sizeof(capture) + sizeof(target),
        &post_state, sizeof(post_state));
    return bytes;
}

uint8_t* executable(const std::array<uint8_t, 4096>& bytes) {
    auto* image = static_cast<uint8_t*>(VirtualAlloc(nullptr, bytes.size(),
        MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE));
    CHECK(image != nullptr);
    std::memcpy(image, bytes.data(), bytes.size());
    DWORD old = 0;
    CHECK(VirtualProtect(image, bytes.size(), PAGE_EXECUTE_READ, &old) != 0);
    CHECK(FlushInstructionCache(GetCurrentProcess(), image, bytes.size()) != 0);
    return image;
}

std::wstring hash_fixture() {
    std::array<wchar_t, MAX_PATH> temporary{};
    CHECK(GetTempPathW(static_cast<DWORD>(temporary.size()), temporary.data()) != 0);
    std::array<wchar_t, MAX_PATH> path{};
    CHECK(GetTempFileNameW(temporary.data(), L"vdh", 0, path.data()) != 0);
    HANDLE file = CreateFileW(path.data(), GENERIC_WRITE, 0, nullptr, TRUNCATE_EXISTING,
        FILE_ATTRIBUTE_TEMPORARY, nullptr);
    CHECK(file != INVALID_HANDLE_VALUE);
    DWORD written = 0;
    CHECK(WriteFile(file, "abc", 3, &written, nullptr) != 0 && written == 3);
    CHECK(CloseHandle(file) != 0);
    return path.data();
}

void check_state(const CpuState& expected, const CpuState& actual) {
    for (size_t i = 0; i < 16; ++i) {
        if (i != 4) CHECK(expected.gpr[i] == actual.gpr[i]);
    }
    constexpr uint64_t status_flags = 0xCD5;
    if ((expected.flags & status_flags) != (actual.flags & status_flags))
        std::fprintf(stderr, "flags expected=%llX actual=%llX\n",
            static_cast<unsigned long long>(expected.flags),
            static_cast<unsigned long long>(actual.flags));
    CHECK((expected.flags & status_flags) == (actual.flags & status_flags));
    CHECK(expected.padding[0] == actual.padding[0]);
    CHECK(expected.padding[1] == actual.padding[1]);
    CHECK(std::memcmp(expected.vectors, actual.vectors, sizeof(expected.vectors)) == 0);
    const uint64_t mask = _xgetbv(0);
    // Legacy fields cover x87 controls/data/full instruction/data pointers,
    // MXCSR and XMM registers; reserved bytes are not architectural state.
    CHECK(std::memcmp(expected.xstate.data(), actual.xstate.data(), 416) == 0);
    for (uint32_t feature = 2; feature < 64; ++feature) {
        if ((mask & (uint64_t{1} << feature)) == 0) continue;
        int leaf[4]{};
        __cpuidex(leaf, 0xD, static_cast<int>(feature));
        const auto length = static_cast<uint32_t>(leaf[0]);
        const auto offset = static_cast<uint32_t>(leaf[1]);
        CHECK(uint64_t{offset} + length <= expected.xstate.size());
        CHECK(std::memcmp(expected.xstate.data() + offset,
            actual.xstate.data() + offset, length) == 0);
    }
}

__declspec(noinline) void run_case(uint8_t* image, size_t length, const CpuState* expected, CpuState& output) {
    std::array<uint8_t, 96> source{};
    std::array<uint8_t, 96> destination{};
    for (size_t i = 0; i < source.size(); ++i) source[i] = static_cast<uint8_t>(i + 1);
    CpuState input{};
    for (size_t i = 0; i < 16; ++i) input.gpr[i] = 0x1234000000000000 + i * 0x100;
    input.gpr[1] = reinterpret_cast<uintptr_t>(destination.data());
    input.gpr[2] = reinterpret_cast<uintptr_t>(source.data());
    input.gpr[8] = length;
    input.flags = 0x2C3;
    input.padding[0] = 0x3F80;
    input.padding[1] = 0x77F;
    for (size_t r = 0; r < 16; ++r)
        for (size_t b = 0; b < 32; ++b) input.vectors[r][b] = static_cast<uint8_t>(r * 32 + b);
    calls = 0;
    active_role = 0;
    const auto before_notifications = notifications;
    VdCopyHook_TestState(image + 0x100, &input, &output);
    CHECK(calls == 1);
    CHECK(observed_destination == destination.data() && observed_source == source.data());
    CHECK(observed_length == length);
    CHECK((original_entry_flags & 0xCD5) == (input.flags & 0xCD5));
    CHECK(output.gpr[0] == reinterpret_cast<uintptr_t>(destination.data()));
    CHECK(std::memcmp(destination.data(), source.data(), length) == 0);
    for (size_t i = length; i < destination.size(); ++i) CHECK(destination[i] == 0);
    if (expected) {
        // Source/destination stack buffers are the same local addresses across
        // calls to this helper; the callback is the only changed instruction path.
        check_state(*expected, output);
        CHECK(notifications == before_notifications + 1);
        CHECK(last_event.kind == VD_CPU_WRITE_END && last_event.address == input.gpr[1]);
        CHECK(last_event.arg0 == input.gpr[2] && last_event.length == length);
        CHECK(last_event.context == 0x105
            && last_event.flags == (VD_FLAG_END | VD_FLAG_WRITE | VD_FLAG_COPY_SITE));
    } else {
        CHECK(notifications == before_notifications);
    }
}

void unwind_frame(const char* name, const void* before_save,
    const std::array<const void*, 3>& body_probes) {
    const std::array<const void*, 4> probes{before_save,
        body_probes[0], body_probes[1], body_probes[2]};
    for (size_t i = 0; i < probes.size(); ++i) {
        const auto probe = probes[i];
        const bool save_executed = i != 0;
        DWORD64 module = 0;
        const auto pc = reinterpret_cast<DWORD64>(probe);
        const auto function = RtlLookupFunctionEntry(pc, &module, nullptr);
        CHECK(function != nullptr);
        alignas(16) std::array<uint64_t, 512> stack{};
        const auto frame = reinterpret_cast<DWORD64>(stack.data());
        constexpr uint64_t original_rdi = 0x123456789ABCDEF0;
        // Before the store's instruction executes, this slot is still
        // uninitialized. Its unwind code must be skipped for that PC.
        stack[0x70 / 8] = save_executed ? original_rdi : 0xBADBADBADBADBAD;
        stack[0xE00 / 8] = 0x12345678;
        stack[0xE08 / 8] = 0x87654321;
        CONTEXT context{};
        context.ContextFlags = CONTEXT_FULL;
        context.Rip = pc;
        context.Rsp = frame;
        context.Rbp = frame;
        // Model RDI after it has become an XSAVE/zero-fill pointer. A
        // missing SAVE_NONVOL record must not accidentally pass this probe.
        context.Rdi = save_executed ? frame + 0x100 : original_rdi;
        CHECK(!save_executed || context.Rdi != original_rdi);
        PVOID handler = nullptr;
        DWORD64 establisher = 0;
        RtlVirtualUnwind(UNW_FLAG_NHANDLER, module, pc, function, &context,
            &handler, &establisher, nullptr);
        CHECK(context.Rsp == frame + 0xE10);
        CHECK(context.Rbp == 0x12345678 && context.Rip == 0x87654321);
        CHECK(context.Rdi == original_rdi);
    }
    std::printf("unwind %s: RDI/RSP/RBP/RIP correct before prologue RDI save, after clobber and before/after report\n", name);
}

__declspec(noinline) void run_ring_case(uint8_t* image, uint32_t role, size_t length,
    const CpuState* expected, CpuState& output) {
    std::array<uint8_t, 160> source{};
    std::array<uint8_t, 160> destination{};
    for (size_t i = 0; i < source.size(); ++i) source[i] = static_cast<uint8_t>(i + 1);
    // Model the two confirmed P2 branches reaching one post-copy helper:
    // four32-byte writes versus the general memcpy path. The wrapper observes
    // only the helper call, not a fabricated allocation/publication boundary.
    if (role == 2 && length == 128) {
        for (size_t i = 0; i < 4; ++i)
            std::memcpy(destination.data() + 32 * i, source.data() + 32 * i, 32);
    } else {
        std::memcpy(destination.data(), source.data(), length);
    }
    expected_ring_destination = destination.data();
    expected_ring_source = source.data();
    expected_ring_length = length;
    CpuState input{};
    for (size_t i = 0; i < 16; ++i) input.gpr[i] = 0x1234000000000000 + i * 0x100;
    if (role == 1) {
        input.gpr[14] = reinterpret_cast<uintptr_t>(destination.data());
        input.gpr[15] = reinterpret_cast<uintptr_t>(source.data());
        input.gpr[3] = length;
        input.gpr[1] = input.gpr[12];
    } else {
        input.gpr[3] = reinterpret_cast<uintptr_t>(destination.data());
        input.gpr[12] = reinterpret_cast<uintptr_t>(source.data());
        input.gpr[14] = length;
        input.gpr[1] = input.gpr[15];
    }
    input.gpr[2] = input.gpr[6];
    input.gpr[8] = reinterpret_cast<uintptr_t>(destination.data());
    input.gpr[9] = 0;
    input.flags = 0x2C3;
    input.padding[0] = 0x3F80;
    input.padding[1] = 0x77F;
    for (size_t r = 0; r < 16; ++r)
        for (size_t b = 0; b < 32; ++b) input.vectors[r][b] = static_cast<uint8_t>(r * 32 + b);
    calls = 0;
    active_role = role;
    const auto before_notifications = notifications;
    expected_helper_notifications = before_notifications + (expected ? 1 : 0);
    const uint32_t function = role == 1 ? 0x100 : 0x500;
    VdCopyHook_TestState(image + function, &input, &output);
    output.gpr[4] = original_entry_rsp;
    output.padding[2] = original_entry_return;
    CHECK(calls == 1 && output.gpr[0] == 0x123456789ABCDEF0);
    CHECK(helper_arguments[0] == input.gpr[1] && helper_arguments[1] == input.gpr[2]);
    CHECK(helper_arguments[2] == input.gpr[8] && helper_arguments[3] == 0);
    CHECK((original_entry_flags & 0xCD5) == (input.flags & 0xCD5));
    CHECK(original_entry_return == reinterpret_cast<uintptr_t>(image + function + 10));
    CpuState helper_entry{};
    std::memcpy(&helper_entry, vd_ring_entry_state, sizeof(helper_entry));
    const size_t scenario = role == 1 ? (length == 0 ? 1u : 0u)
        : length == 128 ? 2u : length == 0 ? 4u : 3u;
    for (size_t i = length; i < destination.size(); ++i) CHECK(destination[i] == 0);
    if (expected) {
        check_state(*expected, output);
        check_state(expected_ring_entries[scenario], helper_entry);
        CHECK(original_entry_rsp == expected->gpr[4]);
        CHECK(original_entry_return == expected->padding[2]);
        CHECK(notifications == before_notifications + 1);
        CHECK(last_event.kind == VD_CPU_WRITE_END);
        CHECK(last_event.object == input.gpr[1] && last_event.arg1 == input.gpr[2]);
        CHECK(last_event.address == reinterpret_cast<uintptr_t>(destination.data()));
        CHECK(last_event.arg0 == reinterpret_cast<uintptr_t>(source.data()) && last_event.length == length);
        CHECK(last_event.context == function + 5);
        CHECK(last_event.flags == (VD_FLAG_END | VD_FLAG_WRITE | VD_FLAG_COPY_SITE));
    } else {
        expected_ring_entries[scenario] = helper_entry;
        CHECK(notifications == before_notifications);
    }
}

void ring_test(const uint16_t* path, bool partial) {
    auto bytes = fixture(true);
    std::memcpy(bytes.data() + 0x500, bytes.data() + 0x100, 0x40);
    std::memcpy(bytes.data() + 0x700, bytes.data() + 0x300, 0x80);
    auto* image = executable(bytes);
    std::array<VdCopyHookTestSpec, 2> specs{{
        {0x105,0x300,{}, {
            0xBA,0x78,0x16,0xBF,0x8F,0x01,0xCF,0xEA,0x41,0x41,0x40,0xDE,0x5D,0xAE,0x22,0x23,
            0xB0,0x03,0x61,0xA3,0x96,0x17,0x7A,0x9C,0xB4,0x10,0xFF,0x61,0xF2,0x00,0x15,0xAD},1},
        {0x505,0x700,{}, {},2}}};
    std::memcpy(specs[0].expected, image + 0x105, 5);
    std::memcpy(specs[1].expected, image + 0x505, 5);
    std::memcpy(specs[1].sha256, specs[0].sha256, sizeof(specs[0].sha256));
    CHECK(VdIntercept_InstallRingHooks(image, 0x6000000, path) == VD_COPY_HASH);
    CHECK(std::memcmp(image, bytes.data(), bytes.size()) == 0);
    if (partial) {
        VdCopyHook_TestFailure(0x201);
        CHECK(VdCopyHook_TestInstallRingHooks(image, bytes.size(), path, specs.data()) == VD_COPY_ALLOCATE);
        CHECK(std::memcmp(image + 0x105, bytes.data() + 0x105, 5) != 0);
        CHECK(std::memcmp(image + 0x505, bytes.data() + 0x505, 5) == 0);
        CHECK(calls == 0 && notifications == 0);
        std::puts("PASS: ring-set later failure returns negative with resident prefix; startup must abort");
        return;
    }
    std::array<CpuState, 5> before{}, after{};
    run_ring_case(image, 1, 73, nullptr, before[0]);
    run_ring_case(image, 1, 0, nullptr, before[1]);
    run_ring_case(image, 2, 128, nullptr, before[2]);
    run_ring_case(image, 2, 73, nullptr, before[3]);
    run_ring_case(image, 2, 0, nullptr, before[4]);
    CHECK(VdCopyHook_TestInstallRingHooks(image, bytes.size(), path, specs.data()) == VD_COPY_INSTALLED);
    CHECK(VdCopyHook_TestInstallRingHooks(image, bytes.size(), path, specs.data()) == VD_COPY_ALREADY_INSTALLED);
    run_ring_case(image, 1, 73, &before[0], after[0]);
    run_ring_case(image, 1, 0, &before[1], after[1]);
    run_ring_case(image, 2, 128, &before[2], after[2]);
    run_ring_case(image, 2, 73, &before[3], after[3]);
    run_ring_case(image, 2, 0, &before[4], after[4]);
    std::puts("PASS: P1/P2 saved payload metadata, helper ABI/result/state and simulated copy convergence");
}

extern "C" uint32_t VdPhase_InitializeClock() noexcept;
void ring_throw_test(const uint16_t* path, bool phase = false) {
    std::array<uint8_t, 4096> bytes{};
    // A synthetic original caller with valid registered unwind data. The
    // ring wrapper must tail-jump to its helper with this call's own return
    // address and stack, so a helper exception reaches the C++ caller.
    const uint8_t caller[] = {
        0x41,0x56,0x41,0x57,0x53,0x48,0x8D,0x64,0x24,0xE0,
        0x4D,0x89,0xC6,0x49,0x89,0xD7,0x48,0xC7,0xC3,0x49,0,0,0,
        0xE8,0,0,0,0,0x48,0x8D,0x64,0x24,0x20,0x5B,0x41,0x5F,0x41,0x5E,0xC3};
    std::memcpy(bytes.data() + 0x100, caller, sizeof(caller));
    const int32_t displacement = 0x300 - (0x117 + 5);
    std::memcpy(bytes.data() + 0x118, &displacement, sizeof(displacement));
    const uint8_t jump[] = {0xFF,0x25,0,0,0,0};
    std::memcpy(bytes.data() + 0x300, jump, sizeof(jump));
    const auto original_target = phase ? reinterpret_cast<uintptr_t>(&phase_original)
        : reinterpret_cast<uintptr_t>(&throwing_ring_original);
    std::memcpy(bytes.data() + 0x306, &original_target, sizeof(original_target));
    // Version1, ten-byte prolog, four unwind codes: alloc32, pushRBX,
    // pushR15, pushR14, listed in reverse prolog order.
    const uint8_t unwind[] = {1,10,4,0,10,0x32,5,0x30,4,0xF0,2,0xE0};
    std::memcpy(bytes.data() + 0xF00, unwind, sizeof(unwind));
    auto* image = executable(bytes);
    RUNTIME_FUNCTION function{};
    function.BeginAddress = 0x100;
    function.EndAddress = 0x100 + sizeof(caller);
    function.UnwindData = 0xF00;
    CHECK(RtlAddFunctionTable(&function, 1, reinterpret_cast<DWORD64>(image)) != 0);
    VdCopyHookTestSpec spec{0x117,0x300,{}, {
        0xBA,0x78,0x16,0xBF,0x8F,0x01,0xCF,0xEA,0x41,0x41,0x40,0xDE,0x5D,0xAE,0x22,0x23,
        0xB0,0x03,0x61,0xA3,0x96,0x17,0x7A,0x9C,0xB4,0x10,0xFF,0x61,0xF2,0x00,0x15,0xAD},1};
    std::memcpy(spec.expected, image + 0x117, sizeof(spec.expected));
    if (phase) {
        spec.role = 3;
        CHECK(VdPhase_InitializeClock() == 1);
        phase_throw = true;
        phase_observed = true;
    }
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), path, &spec) == VD_COPY_INSTALLED);
    std::array<uint8_t, 73> source{}, destination{};
    source.fill(0x7A);
    destination = source;
    expected_ring_source = source.data();
    expected_ring_destination = destination.data();
    expected_throw_return = reinterpret_cast<uintptr_t>(image + 0x11C);
    active_role = 1;
    bool caught = false;
    using Helper = uint64_t (*)(uint64_t, uint64_t, uint64_t, uint64_t);
    try {
        SetLastError(0x5151);
        reinterpret_cast<Helper>(image + 0x100)(11,
            reinterpret_cast<uintptr_t>(source.data()),
            reinterpret_cast<uintptr_t>(destination.data()), 0);
        CHECK(false);
    } catch (const std::runtime_error& error) {
        CHECK(std::strcmp(error.what(), "synthetic ring helper failure") == 0);
        caught = true;
    }
    CHECK(caught && calls == 1 && notifications == 1);
    if (phase) {
        CHECK(phase_event_count == 1 && phase_events[0].kind == VD_PHASE);
        CHECK(phase_events[0].status == 0 && phase_events[0].flags == VD_FLAG_BEGIN);
        CHECK(RtlDeleteFunctionTable(&function) != 0);
        std::puts("PASS: phase BEGIN survives throwing original, no fabricated END, native unwind");
        return;
    }
    CHECK(last_event.address == reinterpret_cast<uintptr_t>(destination.data()));
    CHECK(last_event.arg0 == reinterpret_cast<uintptr_t>(source.data()) && last_event.length == source.size());
    CHECK(last_event.object == 11 && last_event.context == 0x117);
    CHECK(last_event.flags == (VD_FLAG_END | VD_FLAG_WRITE | VD_FLAG_COPY_SITE));
    CHECK(RtlDeleteFunctionTable(&function) != 0);
    std::puts("PASS: ring write reported before throwing helper; original return address and native exception propagation");
}

std::array<CpuState, 2> phase_entry_expected{}, phase_exit_expected{};
void phase_case(uint8_t* image, uint32_t phase, bool observed) {
    CpuState input{}, output{};
    for (size_t i = 0; i < 16; ++i) input.gpr[i] = 0x1234000000000000 + i * 0x100;
    input.gpr[1] = 0x1111;
    input.gpr[2] = phase;
    input.flags = 0x2C3;
    input.padding[0] = 0x3F80;
    input.padding[1] = 0x77F;
    for (size_t r = 0; r < 16; ++r)
        for (size_t b = 0; b < 32; ++b) input.vectors[r][b] = static_cast<uint8_t>(r * 32 + b);
    calls = 0;
    phase_event_count = 0;
    phase_observed = observed;
    LARGE_INTEGER start{}, end{};
    CHECK(QueryPerformanceCounter(&start) != 0);
    SetLastError(0x5151);
    VdCopyHook_TestState(image + (phase == 1 ? 0x100 : 0x500), &input, &output);
    CHECK(GetLastError() == 0x6666);
    CHECK(QueryPerformanceCounter(&end) != 0);
    CHECK(calls == 1 && output.gpr[0] == 0x123456789ABCDEF0);
    CHECK(helper_arguments[0] == input.gpr[1] && helper_arguments[1] == input.gpr[2]);
    CHECK(helper_arguments[2] == input.gpr[8] && helper_arguments[3] == input.gpr[9]);
    CpuState entry{};
    std::memcpy(&entry, vd_ring_entry_state, sizeof(entry));
    if (!observed) {
        phase_entry_expected[phase - 1] = entry;
        phase_exit_expected[phase - 1] = output;
        return;
    }
    check_state(phase_entry_expected[phase - 1], entry);
    check_state(phase_exit_expected[phase - 1], output);
    CHECK(phase_event_count == 2);
    const auto& begin = phase_events[0];
    const auto& finish = phase_events[1];
    CHECK(begin.kind == VD_PHASE && begin.object == input.gpr[1]);
    CHECK(begin.status == 0 && begin.flags == VD_FLAG_BEGIN && begin.length == 0);
    CHECK(finish.status == 1 && finish.flags == VD_FLAG_END);
    CHECK(begin.address != 0 && begin.address == finish.address);
    CHECK(begin.arg0 == finish.arg0 && uint32_t(begin.arg0) == phase);
    CHECK((begin.arg0 >> 32) == GetCurrentThreadId());
    LARGE_INTEGER frequency{};
    CHECK(QueryPerformanceFrequency(&frequency) != 0);
    CHECK(begin.arg1 == static_cast<uint64_t>(frequency.QuadPart) && finish.arg1 == begin.arg1);
    CHECK(begin.context == (phase == 1 ? 0x021B6CD0u : 0x021B6CE9u));
    CHECK(finish.context == begin.context && finish.object == begin.object);
    CHECK(finish.length <= static_cast<uint64_t>(end.QuadPart - start.QuadPart));
}

extern "C" void VdPhase_SaveFlags();
extern "C" void VdPhase_RestoreFlags();
extern "C" char VdPhase_OneThunk_BeforeOriginal;
extern "C" char VdPhase_OneThunk_AfterOriginal;
extern "C" char VdPhase_OneThunk_BeforeDeallocate;
extern "C" char VdPhase_OneThunk_Return;
extern "C" char VdPhase_TwoThunk_BeforeOriginal;
extern "C" char VdPhase_TwoThunk_AfterOriginal;
extern "C" char VdPhase_TwoThunk_BeforeDeallocate;
extern "C" char VdPhase_TwoThunk_Return;
void phase_unwind_probes() {
    const std::array<const void*,8> pcs{
        &VdPhase_OneThunk_BeforeOriginal,&VdPhase_OneThunk_AfterOriginal,
        &VdPhase_OneThunk_BeforeDeallocate,&VdPhase_OneThunk_Return,
        &VdPhase_TwoThunk_BeforeOriginal,&VdPhase_TwoThunk_AfterOriginal,
        &VdPhase_TwoThunk_BeforeDeallocate,&VdPhase_TwoThunk_Return};
    for (size_t i=0;i<pcs.size();++i) {
        alignas(16) std::array<uint64_t,512> stack{};
        const auto frame=reinterpret_cast<DWORD64>(stack.data());
        stack[0x70/8]=0x12345678;
        stack[0xE08/8]=0x87654321;
        CONTEXT context{};
        context.Rip=reinterpret_cast<DWORD64>(pcs[i]);
        context.Rsp=frame+(i%4==3?0xE08:0);
        context.Rbp=0x24681357;
        context.Rdi=i%4==3?0x12345678:frame+0x100;
        DWORD64 module=0,establisher=0;
        PVOID handler=nullptr;
        auto function=RtlLookupFunctionEntry(context.Rip,&module,nullptr);
        CHECK(function!=nullptr);
        RtlVirtualUnwind(UNW_FLAG_NHANDLER,module,context.Rip,function,&context,&handler,&establisher,nullptr);
        CHECK(context.Rsp==frame+0xE10 && context.Rip==0x87654321);
        CHECK(context.Rdi==0x12345678 && context.Rbp==0x24681357);
    }
    const std::array<uintptr_t,4> helper_pcs{
        reinterpret_cast<uintptr_t>(&VdPhase_SaveFlags)+1,
        reinterpret_cast<uintptr_t>(&VdPhase_SaveFlags)+9,
        reinterpret_cast<uintptr_t>(&VdPhase_RestoreFlags)+1,
        reinterpret_cast<uintptr_t>(&VdPhase_RestoreFlags)+2};
    for(size_t i=0;i<helper_pcs.size();++i) {
        std::array<uint64_t,4> stack{0x2C3,0x87654321,0,0};
        const auto frame=reinterpret_cast<DWORD64>(stack.data());
        CONTEXT context{};
        context.Rip=helper_pcs[i];
        context.Rsp=frame+(i%2?8:0);
        DWORD64 module=0,establisher=0; PVOID handler=nullptr;
        auto function=RtlLookupFunctionEntry(context.Rip,&module,nullptr);
        CHECK(function!=nullptr);
        RtlVirtualUnwind(UNW_FLAG_NHANDLER,module,context.Rip,function,&context,&handler,&establisher,nullptr);
        CHECK(context.Rsp==frame+16 && context.Rip==0x87654321);
    }
    std::puts("PASS: phase original-call/deallocation/RET and flags-helper unwind PCs");
}

void phase_test(const uint16_t* path, bool partial, bool nested = false) {
    phase_unwind_probes();
    auto bytes = fixture(false, reinterpret_cast<uintptr_t>(&phase_original));
    std::memcpy(bytes.data() + 0x500, bytes.data() + 0x100, 0x40);
    std::memcpy(bytes.data() + 0x700, bytes.data() + 0x300, 0x80);
    auto* image = executable(bytes);
    VdCopyHookTestSpec spec{0x105,0x300,{}, {
        0xBA,0x78,0x16,0xBF,0x8F,0x01,0xCF,0xEA,0x41,0x41,0x40,0xDE,0x5D,0xAE,0x22,0x23,
        0xB0,0x03,0x61,0xA3,0x96,0x17,0x7A,0x9C,0xB4,0x10,0xFF,0x61,0xF2,0x00,0x15,0xAD},3};
    std::memcpy(spec.expected, image + 0x105, 5);
    CHECK(VdIntercept_InstallPhaseHooks(image, 0x6000000, path) == VD_COPY_HASH);
    CHECK(std::memcmp(image, bytes.data(), bytes.size()) == 0);
    phase_case(image, 1, false);
    phase_case(image, 2, false);
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), path, &spec) == VD_COPY_INSTALLED);
    auto second = spec;
    second.site_rva = 0x505;
    second.target_rva = 0x700;
    second.role = 4;
    if (partial) VdCopyHook_TestFailure(0x401);
    const int32_t second_status = VdCopyHook_TestInstall(image, bytes.size(), path, &second);
    if (partial) {
        CHECK(second_status == VD_COPY_ALLOCATE);
        CHECK(std::memcmp(image + 0x105, bytes.data() + 0x105, 5) != 0);
        CHECK(std::memcmp(image + 0x505, bytes.data() + 0x505, 5) == 0);
        std::puts("PASS: phase second-site failure retains first patch and requires startup abort");
        return;
    }
    CHECK(second_status == VD_COPY_INSTALLED);
    if (nested) {
        phase_nested = true;
        phase_observed = true;
        nested_phase_function = reinterpret_cast<uintptr_t>(image + 0x500);
        phase_event_count = 0;
        calls = 0;
        SetLastError(0x5151);
        using Entry = uint64_t (*)(uint64_t,uint64_t,uint64_t,uint64_t);
        CHECK(reinterpret_cast<Entry>(image + 0x100)(0x1111,1,55,66) == 0x123456789ABCDEF0);
        CHECK(GetLastError() == 0x6666 && calls == 2 && phase_event_count == 4);
        CHECK(phase_events[0].address != phase_events[1].address);
        CHECK(phase_events[0].address == phase_events[3].address);
        CHECK(phase_events[1].address == phase_events[2].address);
        CHECK(phase_events[0].flags == VD_FLAG_BEGIN && phase_events[1].flags == VD_FLAG_BEGIN);
        CHECK(phase_events[2].flags == VD_FLAG_END && phase_events[3].flags == VD_FLAG_END);
        CHECK(phase_events[3].length >= phase_events[2].length);
        std::puts("PASS: nested phase spans retain independent stack timing and pair in inclusive order");
        return;
    }
    phase_case(image, 1, true);
    const uint64_t first_span = phase_events[0].address;
    phase_case(image, 2, true);
    CHECK(phase_events[0].address != first_span);
    std::puts("PASS: phase forwarding/entry/return/full XSTATE/LastError/span/thread/frequency/duration");
}

}

extern "C" void VdIntercept_ObserveResident(const VdInterceptEvent* event) noexcept {
    if (event->kind == VD_PHASE) {
        CHECK(phase_event_count < phase_events.size());
        phase_events[phase_event_count++] = *event;
        ++notifications;
        VdCopyHook_TestClobber();
        SetLastError(0xABAD);
        return;
    }
    CHECK(calls == (active_role == 0 ? 1u : 0u));
    ++notifications;
    last_event = *event;
    VdCopyHook_TestClobber();
}

int main(int argc, char** argv) {
    std::setvbuf(stdout, nullptr, _IONBF, 0);
    unwind_frame("P6", &VdCopyHook_Thunk_BeforeRdiSave, {&VdCopyHook_Thunk_RdiClobbered,
        &VdCopyHook_Thunk_BeforeReport, &VdCopyHook_Thunk_AfterReport});
    unwind_frame("P1", &VdRingHook_P1Thunk_BeforeRdiSave, {&VdRingHook_P1Thunk_RdiClobbered,
        &VdRingHook_P1Thunk_BeforeReport, &VdRingHook_P1Thunk_AfterReport});
    unwind_frame("P2", &VdRingHook_P2Thunk_BeforeRdiSave, {&VdRingHook_P2Thunk_RdiClobbered,
        &VdRingHook_P2Thunk_BeforeReport, &VdRingHook_P2Thunk_AfterReport});
    int cpu[4]{};
    __cpuid(cpu, 1);
    const auto ecx = static_cast<uint32_t>(cpu[2]);
    const bool osxsave = (ecx & (1u << 27)) != 0;
    const uint64_t xcr0 = osxsave ? _xgetbv(0) : 0;
    int enabled[4]{};
    if (osxsave) __cpuidex(enabled, 0xD, 0);
    const auto enabled_bytes = static_cast<uint32_t>(enabled[1]);
    std::printf("CPU qualification: CPUID.1:ECX=%08X OSXSAVE=%u XCR0=%016llX extra=%016llX\n",
        ecx, osxsave ? 1u : 0u, static_cast<unsigned long long>(xcr0),
        static_cast<unsigned long long>(xcr0 & ~uint64_t{7}));
    std::printf("CPUID.D.0 enabled_bytes=%u supported=%08X:%08X\n", enabled_bytes,
        static_cast<uint32_t>(enabled[3]), static_cast<uint32_t>(enabled[0]));
    if ((ecx & ((1u << 27) | (1u << 28))) != ((1u << 27) | (1u << 28))
        || (xcr0 & 7) != 7 || enabled_bytes < 576 || enabled_bytes > 3072) {
        std::puts("SKIP: state fixture needs enabled AVX and <=3072-byte standard XSAVE area");
        return 77;
    }
    int extended[4]{};
    __cpuidex(extended, 7, 0);
    vd_copy_test_avx512 = (xcr0 & 0xE0) == 0xE0
        && (static_cast<uint32_t>(extended[1]) & (1u << 16)) != 0 ? 1u : 0u;
    std::printf("State fixture: AVX512 ZMM0-31/opmask clobber=%u\n", vd_copy_test_avx512);
    for (size_t r = 0; r < 32; ++r)
        for (size_t b = 0; b < 64; ++b)
            vd_copy_test_pattern[r][b] = static_cast<uint8_t>(1 + (r * 64 + b) % 254);
    const auto path = hash_fixture();
    const auto* wide = reinterpret_cast<const uint16_t*>(path.c_str());
    if (argc == 2 && std::strcmp(argv[1], "--phase-throw") == 0) {
        ring_throw_test(wide, true);
        CHECK(DeleteFileW(path.c_str()) != 0);
        return 0;
    }
    if (argc == 2 && (std::strcmp(argv[1], "--phase") == 0
        || std::strcmp(argv[1], "--phase-partial") == 0 || std::strcmp(argv[1], "--phase-nested") == 0)) {
        phase_test(wide, std::strcmp(argv[1], "--phase-partial") == 0,
            std::strcmp(argv[1], "--phase-nested") == 0);
        CHECK(DeleteFileW(path.c_str()) != 0);
        return 0;
    }
    if (argc == 2 && std::strcmp(argv[1], "--ring-partial") == 0) {
        ring_test(wide, true);
        CHECK(DeleteFileW(path.c_str()) != 0);
        return 0;
    }
    if (argc == 2 && std::strcmp(argv[1], "--ring-throw") == 0) {
        ring_throw_test(wide);
        CHECK(DeleteFileW(path.c_str()) != 0);
        return 0;
    }
    const auto bytes = fixture();
    auto* image = executable(bytes);
    VdCopyHookTestSpec spec{0x105, 0x300, {}, {
        0xBA,0x78,0x16,0xBF,0x8F,0x01,0xCF,0xEA,0x41,0x41,0x40,0xDE,0x5D,0xAE,0x22,0x23,
        0xB0,0x03,0x61,0xA3,0x96,0x17,0x7A,0x9C,0xB4,0x10,0xFF,0x61,0xF2,0x00,0x15,0xAD}};
    std::memcpy(spec.expected, image + spec.site_rva, sizeof(spec.expected));
    CHECK(VdIntercept_InstallCopyHook(image, 0x6000000, wide) == VD_COPY_HASH);
    CHECK(std::memcmp(image, bytes.data(), bytes.size()) == 0);
    auto wrong = spec;
    wrong.sha256[0] ^= 1;
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), wide, &wrong) == VD_COPY_HASH);
    wrong = spec;
    wrong.expected[1] ^= 1;
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), wide, &wrong) == VD_COPY_BYTES);
    wrong = spec;
    wrong.target_rva += 16;
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), wide, &wrong) == VD_COPY_BYTES);
    CHECK(VdCopyHook_TestInstall(nullptr, bytes.size(), wide, &spec) == VD_COPY_ARGUMENT);
    const uint16_t relative[] = {'a','b','c',0};
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), relative, &spec) == VD_COPY_ARGUMENT);
    for (uint32_t stage = 1; stage <= 4; ++stage) {
        VdCopyHook_TestFailure(stage);
        CHECK(VdCopyHook_TestInstall(image, bytes.size(), wide, &spec) < 0);
        CHECK(std::memcmp(image, bytes.data(), bytes.size()) == 0);
        CHECK(calls == 0 && notifications == 0);
        MEMORY_BASIC_INFORMATION info{};
        CHECK(VirtualQuery(image, &info, sizeof(info)) == sizeof(info));
        CHECK(info.Protect == PAGE_EXECUTE_READ);
    }
    VdCopyHook_TestFailure(0);
    CpuState before{}, before_zero{}, after{}, after_zero{};
    run_case(image, 73, nullptr, before);
    run_case(image, 0, nullptr, before_zero);
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), wide, &spec) == VD_COPY_INSTALLED);
    CHECK(VdCopyHook_TestInstall(image, bytes.size(), wide, &spec) == VD_COPY_ALREADY_INSTALLED);
    run_case(image, 73, &before, after);
    run_case(image, 0, &before_zero, after_zero);
    ring_test(wide, false);
    CHECK(DeleteFileW(path.c_str()) != 0);
    // The installed image and cave remain resident until process exit.
    std::puts("PASS: P6 synthetic arguments/result/state, zero length, file/bytes rejection and rollback");
    return 0;
}
