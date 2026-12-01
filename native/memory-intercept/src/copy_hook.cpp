#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <bcrypt.h>
#include <intrin.h>

#include "vd_copy_hook.h"

#include <array>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <limits>
#include <vector>

extern "C" {
void VdCopyHook_Thunk();
void VdRingHook_P1Thunk();
void VdRingHook_P2Thunk();
void VdPhase_OneThunk();
void VdPhase_TwoThunk();
uint32_t VdPhase_InitializeClock() noexcept;
void VdIntercept_ObserveResident(const VdInterceptEvent* event) noexcept;
void* vd_copy_original = nullptr;
void* vd_ring_p1_original = nullptr;
void* vd_ring_p2_original = nullptr;
void* vd_phase_one_original = nullptr;
void* vd_phase_two_original = nullptr;
uint32_t vd_copy_xsave = 0;
uint32_t vd_copy_mask_low = 0;
uint32_t vd_copy_mask_high = 0;
uint32_t vd_copy_state_bytes = 512;
}

namespace {

constexpr uint32_t p6_site_rva = 0x6DD0B;
constexpr uint32_t p6_target_rva = 0x5F40560;
constexpr std::array<uint8_t, 5> p6_call{0xE8, 0x50, 0x28, 0xED, 0x05};
constexpr std::array<uint8_t, 32> p6_sha{
    0xE9,0x50,0x20,0xB2,0xFA,0x4A,0x72,0x1D,0xB3,0xDF,0x59,0xFD,0xEC,0xF7,0x56,0x21,
    0x73,0x0A,0xC5,0x59,0xD8,0x83,0x52,0x52,0xF6,0xC3,0xB6,0x58,0xD5,0xA0,0x89,0x93};
constexpr std::array<uint8_t, 7> p6_before{0x4C,0x8B,0x43,0x08,0x48,0x89,0xF9};
constexpr std::array<uint8_t, 7> p6_after{0x48,0x89,0xF1,0x48,0x8D,0x5E,0x20};
constexpr std::array<uint8_t, 6> p6_target{0xFF,0x25,0xF2,0x3D,0x85,0x00};
constexpr uint32_t p1_site_rva = 0x4D9F55D;
constexpr uint32_t p2_site_rva = 0x4D9F281;
constexpr std::array<uint8_t, 5> p1_call{0xE8,0xAE,0x75,0x26,0xFB};
constexpr std::array<uint8_t, 5> p2_call{0xE8,0xAA,0x51,0x26,0xFB};
constexpr std::array<uint8_t, 12> p1_before{
    0x4C,0x89,0xE1,0x48,0x89,0xF2,0x4D,0x89,0xF0,0x45,0x31,0xC9};
constexpr std::array<uint8_t, 15> p2_before{
    0x4C,0x89,0xF9,0x48,0x89,0xF2,0x49,0x89,0xD8,0x45,0x31,0xC9,0xC5,0xF8,0x77};
constexpr std::array<uint8_t, 7> p1_after{0x48,0x89,0xD9,0x48,0xC1,0xE6,0x06};
constexpr std::array<uint8_t, 8> p2_after{0xC5,0xFB,0x12,0x05,0xF2,0xCD,0x3B,0x01};
constexpr std::array<uint8_t, 16> ring_target{
    0x41,0x56,0x56,0x57,0x55,0x53,0x48,0x83,0xEC,0x20,0x48,0x89,0xD7,0x48,0x8B,0x94};

constexpr std::array<uint8_t, 16> phase1_before{0xFF,0x48,0x8D,0x35,0x90,0x07,0xF7,0x04,0xBA,0x01,0x00,0x00,0x00,0x48,0x89,0xF1};
constexpr std::array<uint8_t, 16> phase1_after{0xE8,0xC6,0x57,0x70,0x00,0x48,0x89,0xF1,0xBA,0x02,0x00,0x00,0x00,0xC6,0x05,0x5D};
constexpr std::array<uint8_t, 16> phase2_before{0x00,0x48,0x89,0xF1,0xBA,0x02,0x00,0x00,0x00,0xC6,0x05,0x5D,0x2C,0xAB,0x04,0x01};
constexpr std::array<uint8_t, 16> phase2_after{0x31,0xC9,0xBA,0x01,0x00,0x00,0x00,0x31,0xF6,0xE8,0xC4,0x57,0x06,0x00,0xB9,0x01};
constexpr std::array<uint8_t, 16> phase_target{0x41,0x56,0x56,0x57,0x53,0x48,0x83,0xEC,0x28,0x48,0x8B,0x81,0x40,0x01,0x00,0x00};

struct Spec {
    uint32_t site;
    uint32_t target;
    std::array<uint8_t, 5> call;
    std::array<uint8_t, 32> hash;
    bool production;
    uint32_t role = 0;
};

SRWLOCK install_lock = SRWLOCK_INIT;
struct Installation {
    uintptr_t base = 0;
    uint32_t site = 0;
    int32_t status = 0;
    void* cave = nullptr;
    void** original;
    void (*thunk)();
    uint64_t observed_site;
};
Installation installations[] = {
    {0,0,0,nullptr,&vd_copy_original,VdCopyHook_Thunk,p6_site_rva},
    {0,0,0,nullptr,&vd_ring_p1_original,VdRingHook_P1Thunk,p1_site_rva},
    {0,0,0,nullptr,&vd_ring_p2_original,VdRingHook_P2Thunk,p2_site_rva},
    {0,0,0,nullptr,&vd_phase_one_original,VdPhase_OneThunk,0x021B6CD0},
    {0,0,0,nullptr,&vd_phase_two_original,VdPhase_TwoThunk,0x021B6CE9}};
#if defined(VD_COPY_HOOK_TESTING)
uint32_t failure_stage = 0;
bool fail(uint32_t stage, uint32_t role) noexcept {
    return failure_stage == stage || failure_stage == stage + (role << 8);
}
#else
bool fail(uint32_t, uint32_t) noexcept { return false; }
#endif

struct Lock {
    Lock() noexcept { AcquireSRWLockExclusive(&install_lock); }
    ~Lock() { ReleaseSRWLockExclusive(&install_lock); }
};
struct File {
    HANDLE value = INVALID_HANDLE_VALUE;
    ~File() { if (value != INVALID_HANDLE_VALUE) CloseHandle(value); }
};
struct Algorithm {
    BCRYPT_ALG_HANDLE value = nullptr;
    ~Algorithm() { if (value) BCryptCloseAlgorithmProvider(value, 0); }
};
struct Hash {
    BCRYPT_HASH_HANDLE value = nullptr;
    ~Hash() { if (value) BCryptDestroyHash(value); }
};

bool absolute(const uint16_t* path) noexcept {
    if (!path) return false;
    size_t length = 0;
    while (length < 32768 && path[length] != 0) ++length;
    if (length < 3 || length == 32768) return false;
    const bool drive = ((path[0] >= 'A' && path[0] <= 'Z') ||
        (path[0] >= 'a' && path[0] <= 'z')) && path[1] == ':' &&
        (path[2] == '\\' || path[2] == '/');
    return drive || (path[0] == '\\' && path[1] == '\\');
}

bool hash_file(HANDLE file, std::array<uint8_t, 32>& digest) {
    Algorithm algorithm;
    if (BCryptOpenAlgorithmProvider(&algorithm.value, BCRYPT_SHA256_ALGORITHM,
            nullptr, 0) < 0) return false;
    DWORD object_length = 0;
    DWORD received = 0;
    if (BCryptGetProperty(algorithm.value, BCRYPT_OBJECT_LENGTH,
            reinterpret_cast<PUCHAR>(&object_length), sizeof(object_length),
            &received, 0) < 0 || received != sizeof(object_length)) return false;
    std::vector<uint8_t> object(object_length);
    Hash hash;
    if (BCryptCreateHash(algorithm.value, &hash.value, object.data(), object_length,
            nullptr, 0, 0) < 0) return false;
    std::array<uint8_t, 65536> bytes{};
    for (;;) {
        DWORD taken = 0;
        if (!ReadFile(file, bytes.data(), static_cast<DWORD>(bytes.size()), &taken, nullptr))
            return false;
        if (taken == 0) break;
        if (BCryptHashData(hash.value, bytes.data(), taken, 0) < 0) return false;
    }
    return BCryptFinishHash(hash.value, digest.data(), static_cast<ULONG>(digest.size()), 0) >= 0;
}

bool region(uintptr_t address, size_t length, bool executable) noexcept {
    if (length == 0 || address > std::numeric_limits<uintptr_t>::max() - length) return false;
    const uintptr_t end = address + length;
    while (address < end) {
        MEMORY_BASIC_INFORMATION info{};
        if (VirtualQuery(reinterpret_cast<void*>(address), &info, sizeof(info)) != sizeof(info)
            || info.State != MEM_COMMIT || (info.Protect & (PAGE_GUARD | PAGE_NOACCESS)) != 0)
            return false;
        const DWORD readable = PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY |
            PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
        const DWORD execution = PAGE_EXECUTE | PAGE_EXECUTE_READ |
            PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
        if ((info.Protect & readable) == 0 || (executable && (info.Protect & execution) == 0))
            return false;
        const uintptr_t next = reinterpret_cast<uintptr_t>(info.BaseAddress) + info.RegionSize;
        if (next <= address) return false;
        address = next;
    }
    return true;
}

bool image_header(uintptr_t base, uint64_t extent, const Spec& spec) noexcept {
    if (extent < sizeof(IMAGE_DOS_HEADER) || !region(base, sizeof(IMAGE_DOS_HEADER), false))
        return false;
    const auto* dos = reinterpret_cast<const IMAGE_DOS_HEADER*>(base);
    if (dos->e_magic != IMAGE_DOS_SIGNATURE || dos->e_lfanew < 0) return false;
    const uint64_t offset = static_cast<uint32_t>(dos->e_lfanew);
    if (offset > extent || extent - offset < sizeof(IMAGE_NT_HEADERS64)
        || !region(base + offset, sizeof(IMAGE_NT_HEADERS64), false)) return false;
    const auto* nt = reinterpret_cast<const IMAGE_NT_HEADERS64*>(base + offset);
    return nt->Signature == IMAGE_NT_SIGNATURE && nt->FileHeader.Machine == IMAGE_FILE_MACHINE_AMD64
        && nt->OptionalHeader.Magic == IMAGE_NT_OPTIONAL_HDR64_MAGIC
        && nt->OptionalHeader.SizeOfImage <= extent
        && nt->OptionalHeader.SizeOfImage >= uint64_t{spec.site} + 21
        && nt->OptionalHeader.SizeOfImage >= uint64_t{spec.target} + 16;
}

template<size_t Before, size_t After, size_t Target>
bool qualified(uint8_t* site, uintptr_t target, const std::array<uint8_t, Before>& before,
    const std::array<uint8_t, After>& after, const std::array<uint8_t, Target>& expected_target) noexcept {
    return std::memcmp(site - Before, before.data(), Before) == 0
        && std::memcmp(site + 5, after.data(), After) == 0
        && std::memcmp(reinterpret_cast<void*>(target), expected_target.data(), Target) == 0;
}

struct State {
    uint32_t xsave = 0;
    uint32_t mask_low = 0;
    uint32_t mask_high = 0;
    uint32_t bytes = 512;
};

int32_t cpu_state(State& state) noexcept {
    int words[4]{};
    __cpuid(words, 1);
    const bool has_xsave = (static_cast<uint32_t>(words[2]) & (1u << 26)) != 0;
    const bool osxsave = (static_cast<uint32_t>(words[2]) & (1u << 27)) != 0;
    if (!has_xsave || !osxsave) return 0;
    const uint64_t xcr = _xgetbv(0);
    __cpuidex(words, 0xD, 0);
    const uint64_t supported = static_cast<uint32_t>(words[0])
        | (uint64_t{static_cast<uint32_t>(words[3])} << 32);
    const auto required = static_cast<uint32_t>(words[1]);
    if ((xcr & ~supported) != 0 || (xcr & 3) != 3 || required < 576) return VD_COPY_CPU;
    // 0xE00 fixed frame: <=0x130 prefix/alignment plus <=0xC00 enabled
    // standard-format state bytes, leaving the entire frame below one page.
    if (required > 0xC00) return VD_COPY_STATE_SIZE;
    state.xsave = 1;
    state.mask_low = static_cast<uint32_t>(xcr);
    state.mask_high = static_cast<uint32_t>(xcr >> 32);
    state.bytes = required;
    return 0;
}

void* near_cave(uintptr_t site) noexcept {
    SYSTEM_INFO info{};
    GetSystemInfo(&info);
    const uintptr_t granularity = info.dwAllocationGranularity;
    const uintptr_t center = site - site % granularity;
    constexpr uintptr_t reach = 0x7FFF0000;
    for (uintptr_t delta = granularity; delta < reach; delta += granularity) {
        const uintptr_t candidates[] = {
            center >= delta ? center - delta : 0,
            center <= std::numeric_limits<uintptr_t>::max() - delta ? center + delta : 0};
        for (const auto candidate : candidates) {
            if (candidate < granularity) continue;
            if (void* cave = VirtualAlloc(reinterpret_cast<void*>(candidate), granularity,
                    MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)) return cave;
        }
    }
    return nullptr;
}

int32_t install(void* image_base, uint64_t extent, const uint16_t* path, const Spec& spec) {
    const auto base = reinterpret_cast<uintptr_t>(image_base);
    if (!base || !absolute(path) || extent > std::numeric_limits<uintptr_t>::max() - base
        || spec.site < 16 || extent < uint64_t{spec.site} + 21
        || extent < uint64_t{spec.target} + 16 || spec.role >= std::size(installations))
        return VD_COPY_ARGUMENT;
    Lock lock;
    auto& installation = installations[spec.role];
    if (installation.base != 0)
        return installation.base == base && installation.site == spec.site
            ? (installation.status == VD_COPY_INSTALLED ? VD_COPY_ALREADY_INSTALLED : installation.status)
            : VD_COPY_CONFLICT;
    State state;
    if (const int32_t status = cpu_state(state); status != 0) return status;
    File file;
    file.value = CreateFileW(reinterpret_cast<const wchar_t*>(path), GENERIC_READ,
        FILE_SHARE_READ, nullptr, OPEN_EXISTING, FILE_FLAG_SEQUENTIAL_SCAN, nullptr);
    if (file.value == INVALID_HANDLE_VALUE) return VD_COPY_FILE;
    std::array<uint8_t, 32> digest{};
    if (!hash_file(file.value, digest)) return VD_COPY_FILE;
    if (digest != spec.hash) return VD_COPY_HASH;
    if (spec.production && !image_header(base, extent, spec)) return VD_COPY_IMAGE;
    auto* site = reinterpret_cast<uint8_t*>(base + spec.site);
    const uintptr_t target = base + spec.target;
    if (!region(reinterpret_cast<uintptr_t>(site - 16), 37, true) || !region(target, 16, true))
        return VD_COPY_IMAGE;
    if (spec.call[0] != 0xE8 || std::memcmp(site, spec.call.data(), spec.call.size()) != 0)
        return VD_COPY_BYTES;
    int32_t original_displacement = 0;
    std::memcpy(&original_displacement, site + 1, sizeof(original_displacement));
    if (static_cast<int64_t>(spec.site) + 5 + original_displacement != spec.target)
        return VD_COPY_BYTES;
    if (spec.production) {
        const bool okay = spec.role == 0 ? qualified(site, target, p6_before, p6_after, p6_target)
            : spec.role == 1 ? qualified(site, target, p1_before, p1_after, ring_target)
            : spec.role == 2 ? qualified(site, target, p2_before, p2_after, ring_target)
            : spec.role == 3 ? qualified(site, target, phase1_before, phase1_after, phase_target)
            : qualified(site, target, phase2_before, phase2_after, phase_target);
        if (!okay) return VD_COPY_BYTES;
    }
    if (fail(1, spec.role)) return VD_COPY_ALLOCATE;
    auto* cave = static_cast<uint8_t*>(near_cave(reinterpret_cast<uintptr_t>(site)));
    if (!cave) return VD_COPY_ALLOCATE;
    const int64_t distance = reinterpret_cast<int64_t>(cave) - (reinterpret_cast<int64_t>(site) + 5);
    if (distance < INT32_MIN || distance > INT32_MAX) {
        VirtualFree(cave, 0, MEM_RELEASE);
        return VD_COPY_ALLOCATE;
    }
    const uint8_t jump[] = {0xFF, 0x25, 0, 0, 0, 0};
    std::memcpy(cave, jump, sizeof(jump));
    const auto thunk = reinterpret_cast<uintptr_t>(installation.thunk);
    std::memcpy(cave + sizeof(jump), &thunk, sizeof(thunk));
    DWORD prior = 0;
    if (fail(2, spec.role) || !VirtualProtect(cave, 14, PAGE_EXECUTE_READ, &prior)
        || !FlushInstructionCache(GetCurrentProcess(), cave, 14)) {
        VirtualFree(cave, 0, MEM_RELEASE);
        return VD_COPY_SEAL;
    }
    if (fail(3, spec.role) || !VirtualProtect(site, 5, PAGE_EXECUTE_READWRITE, &prior)) {
        VirtualFree(cave, 0, MEM_RELEASE);
        return VD_COPY_PROTECT;
    }
    *installation.original = reinterpret_cast<void*>(target);
    vd_copy_xsave = state.xsave;
    vd_copy_mask_low = state.mask_low;
    vd_copy_mask_high = state.mask_high;
    vd_copy_state_bytes = state.bytes;
    installation.observed_site = spec.site;
    std::array<uint8_t, 5> patch{0xE8, 0, 0, 0, 0};
    const auto displacement = static_cast<int32_t>(distance);
    std::memcpy(patch.data() + 1, &displacement, sizeof(displacement));
    std::memcpy(site, patch.data(), patch.size());
    DWORD ignored = 0;
    const bool restored = !fail(4, spec.role) && VirtualProtect(site, 5, prior, &ignored) != 0;
    const bool flushed = restored && FlushInstructionCache(GetCurrentProcess(), site, 5) != 0;
    if (!flushed) {
        // No title execution is allowed yet. Restore the exact original call
        // before returning failure; retain storage if OS rollback is uncertain.
        DWORD rollback_protection = 0;
        if (VirtualProtect(site, 5, PAGE_EXECUTE_READWRITE, &rollback_protection)) {
            std::memcpy(site, spec.call.data(), spec.call.size());
            const bool rollback_restored = VirtualProtect(site, 5, prior, &ignored) != 0;
            const bool rollback_flushed = FlushInstructionCache(GetCurrentProcess(), site, 5) != 0;
            if (rollback_restored && rollback_flushed) {
                *installation.original = nullptr;
                VirtualFree(cave, 0, MEM_RELEASE);
                return restored ? VD_COPY_CACHE : VD_COPY_PROTECT;
            }
        }
        installation.cave = cave;
        installation.base = base;
        installation.site = spec.site;
        installation.status = VD_COPY_ROLLBACK;
        return VD_COPY_ROLLBACK;
    }
    installation.cave = cave;
    installation.base = base;
    installation.site = spec.site;
    installation.status = VD_COPY_INSTALLED;
    return VD_COPY_INSTALLED;
}

int32_t install_ring_set(void* image, uint64_t extent, const uint16_t* path,
    const std::array<Spec, 2>& specs) {
    bool changed = false;
    for (const auto& spec : specs) {
        const int32_t status = install(image, extent, path, spec);
        if (status < 0) return status;
        changed |= status == VD_COPY_INSTALLED;
    }
    return changed ? VD_COPY_INSTALLED : VD_COPY_ALREADY_INSTALLED;
}

}

extern "C" void VdCopyHook_Report(uint64_t destination, uint64_t source, uint64_t length) noexcept {
    const VdInterceptEvent event{
        sizeof(VdInterceptEvent), VD_CPU_WRITE_END, 0, destination, length,
        source, 0, installations[0].observed_site, 0, VD_FLAG_END | VD_FLAG_WRITE | VD_FLAG_COPY_SITE};
    VdIntercept_ObserveResident(&event);
}

extern "C" void VdRingHook_Report(uint64_t role, uint64_t destination, uint64_t source,
    uint64_t length, uint64_t owner, uint64_t binding) noexcept {
    const VdInterceptEvent event{
        sizeof(VdInterceptEvent), VD_CPU_WRITE_END, owner, destination, length,
        source, binding, installations[role].observed_site, 0, VD_FLAG_END | VD_FLAG_WRITE | VD_FLAG_COPY_SITE};
    VdIntercept_ObserveResident(&event);
}

extern "C" VD_API int32_t VD_CALL VdIntercept_InstallCopyHook(
    void* image_base, uint64_t image_extent, const uint16_t* absolute_image_path) noexcept {
    try {
        return install(image_base, image_extent, absolute_image_path,
            Spec{p6_site_rva, p6_target_rva, p6_call, p6_sha, true});
    } catch (...) {
        return VD_COPY_FILE;
    }
}

extern "C" VD_API int32_t VD_CALL VdIntercept_InstallRingHooks(
    void* image_base, uint64_t image_extent, const uint16_t* absolute_image_path) noexcept {
    try {
        return install_ring_set(image_base, image_extent, absolute_image_path, {{
            {p1_site_rva,0x6B10,p1_call,p6_sha,true,1},
            {p2_site_rva,0x4430,p2_call,p6_sha,true,2}}});
    } catch (...) { return VD_COPY_FILE; }
}

extern "C" VD_API int32_t VD_CALL VdIntercept_InstallPhaseHooks(
    void* image_base, uint64_t image_extent, const uint16_t* path) noexcept {
    if (!VdPhase_InitializeClock()) return VD_COPY_CLOCK;
    try {
        return install_ring_set(image_base, image_extent, path, {{
            {0x021B6CD0,0x054267A0,{0xE8,0xCB,0xFA,0x26,0x03},p6_sha,true,3},
            {0x021B6CE9,0x054267A0,{0xE8,0xB2,0xFA,0x26,0x03},p6_sha,true,4}}});
    } catch (...) { return VD_COPY_FILE; }
}

#if defined(VD_COPY_HOOK_TESTING)
extern "C" int32_t VD_CALL VdCopyHook_TestInstall(void* image_base, uint64_t extent,
    const uint16_t* path, const VdCopyHookTestSpec* specification) noexcept {
    if (!specification) return VD_COPY_ARGUMENT;
    Spec spec{specification->site_rva, specification->target_rva, {}, {}, false, specification->role};
    std::memcpy(spec.call.data(), specification->expected, spec.call.size());
    std::memcpy(spec.hash.data(), specification->sha256, spec.hash.size());
    try { return install(image_base, extent, path, spec); }
    catch (...) { return VD_COPY_FILE; }
}
extern "C" void VD_CALL VdCopyHook_TestFailure(uint32_t stage) noexcept {
    failure_stage = stage;
}
extern "C" int32_t VD_CALL VdCopyHook_TestInstallRingHooks(void* image_base, uint64_t extent,
    const uint16_t* path, const VdCopyHookTestSpec* specifications) noexcept {
    if (!specifications) return VD_COPY_ARGUMENT;
    std::array<Spec, 2> specs{};
    for (size_t i = 0; i < specs.size(); ++i) {
        specs[i] = Spec{specifications[i].site_rva, specifications[i].target_rva, {}, {}, false,
            static_cast<uint32_t>(i + 1)};
        std::memcpy(specs[i].call.data(), specifications[i].expected, specs[i].call.size());
        std::memcpy(specs[i].hash.data(), specifications[i].sha256, specs[i].hash.size());
    }
    try { return install_ring_set(image_base, extent, path, specs); }
    catch (...) { return VD_COPY_FILE; }
}
#endif
