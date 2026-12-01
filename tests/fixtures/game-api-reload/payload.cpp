#define WIN32_LEAN_AND_MEAN
#include <Windows.h>
#include "victory-plugin-reload.h"

#ifndef GAME_API_GENERATION
#define GAME_API_GENERATION 1
#endif
#if GAME_API_GENERATION != 1 && GAME_API_GENERATION != 2
#error GAME_API_GENERATION must be 1 or 2
#endif

using MapPhysicalPages = void *(__stdcall *)(void *, size_t, const size_t *);
using DebugOutput = void (__stdcall *)(const char *);

static MapPhysicalPages baseline_map = nullptr;
static DebugOutput baseline_debug = nullptr;
static volatile LONG64 completed_calls = 0;

#if GAME_API_GENERATION == 1
static const char consumed_marker[] = "VD_GAME_API_RELOAD generation=1 XMemMapPhysicalPages completed";
#else
static const char consumed_marker[] = "VD_GAME_API_RELOAD generation=2 XMemMapPhysicalPages completed";
#endif

static void *__stdcall forward_map(void *address, size_t n, const size_t *pages) {
    const DWORD entry_error = GetLastError();
    const auto original = baseline_map;
    SetLastError(entry_error);
    void *const result = original(address, n, pages);
    const DWORD baseline_error = GetLastError();
    if (InterlockedIncrement64(&completed_calls) == 1) {
        baseline_debug(consumed_marker);
    }
    SetLastError(baseline_error);
    return result;
}

static const VictoryOverrideV1 overrides[] = {
    {"xmem.dll", "XMemMapPhysicalPages", reinterpret_cast<void *>(&forward_map)}
};

// Read only by the native fixture. No getter is registered with the title.
extern "C" __declspec(dllexport) uint64_t __stdcall VictoryGameApiCompletedCalls() {
    return static_cast<uint64_t>(InterlockedCompareExchange64(&completed_calls, 0, 0));
}

extern "C" __declspec(dllexport) uint32_t __stdcall VictoryGameApiGeneration() {
    return GAME_API_GENERATION;
}

extern "C" __declspec(dllexport) int32_t __stdcall VictoryPluginQueryV1(
    const VictoryReloadHostV1 *host, VictoryReloadPluginV1 *result) {
    if (!host || !result || host->size != sizeof(*host) || host->version != 1 ||
        !host->resolve_original) return -1;
    const auto map = reinterpret_cast<MapPhysicalPages>(
        host->resolve_original("xmem.dll", "XMemMapPhysicalPages"));
    const auto debug = reinterpret_cast<DebugOutput>(
        host->resolve_original("kernel32.dll", "OutputDebugStringA"));
    if (!map || !debug) return -2;

    // Query changes only this generation's private state. The marker is
    // emitted after the first completed override, never during query.
    baseline_map = map;
    baseline_debug = debug;
    result->size = sizeof(*result);
    result->version = 1;
    result->override_count = sizeof(overrides) / sizeof(overrides[0]);
    result->overrides = overrides;
    return 0;
}
