#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <atomic>
#include "vd_intercept.h"

extern "C" void VdIntercept_ObserveResident(const VdInterceptEvent*) noexcept;
namespace {
std::atomic<uint64_t> next_span{1};
uint64_t frequency = 0;
}

struct PhaseState {
    uint64_t owner;
    uint64_t span;
    uint64_t start;
    uint64_t packed;
    uint64_t valid;
};
static_assert(sizeof(PhaseState) == 40);

extern "C" uint32_t VdPhase_InitializeClock() noexcept {
    LARGE_INTEGER value{};
    if (!QueryPerformanceFrequency(&value) || value.QuadPart <= 0) return 0;
    frequency = static_cast<uint64_t>(value.QuadPart);
    return 1;
}

extern "C" void VdPhase_Begin(uint64_t owner, uint64_t phase, PhaseState* state) noexcept {
    const DWORD error = GetLastError();
    state->owner = owner;
    state->span = next_span.fetch_add(1, std::memory_order_relaxed);
    state->packed = (uint64_t{GetCurrentThreadId()} << 32) | phase;
    state->valid = 0;
    const VdInterceptEvent event{sizeof(VdInterceptEvent), VD_PHASE, owner, state->span, 0,
        state->packed, frequency, phase == 1 ? 0x021B6CD0u : 0x021B6CE9u, 0, VD_FLAG_BEGIN};
    VdIntercept_ObserveResident(&event);
    LARGE_INTEGER value{};
    if (QueryPerformanceCounter(&value)) {
        state->start = static_cast<uint64_t>(value.QuadPart);
        state->valid = 1;
    }
    SetLastError(error);
}

extern "C" void VdPhase_End(const PhaseState* state) noexcept {
    const DWORD error = GetLastError();
    LARGE_INTEGER value{};
    if (state->valid && QueryPerformanceCounter(&value)
        && static_cast<uint64_t>(value.QuadPart) >= state->start) {
        const uint64_t phase = state->packed & 0xFFFFFFFFu;
        const VdInterceptEvent event{sizeof(VdInterceptEvent), VD_PHASE, state->owner,
            state->span, static_cast<uint64_t>(value.QuadPart) - state->start,
            state->packed, frequency, phase == 1 ? 0x021B6CD0u : 0x021B6CE9u, 1, VD_FLAG_END};
        VdIntercept_ObserveResident(&event);
    }
    SetLastError(error);
}
