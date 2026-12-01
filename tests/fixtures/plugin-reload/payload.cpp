#define WIN32_LEAN_AND_MEAN
#include <Windows.h>
#include "victory-plugin-reload.h"

#ifndef RELOAD_VARIANT
#define RELOAD_VARIANT 1
#endif

using Value = uint32_t (__stdcall *)(uint32_t);
extern "C" __declspec(dllimport) int ReloadFixtureDependency();
static Value original_value = nullptr;
static const VictoryReloadHostV1 *retained_host = nullptr;
static HANDLE entered = nullptr;
static HANDLE release_call = nullptr;

extern "C" __declspec(dllexport) void __stdcall ReloadFixtureSetBlock(
    HANDLE enter_event, HANDLE release_event) {
    entered = enter_event;
    release_call = release_event;
}

static uint32_t __stdcall value(uint32_t input) {
    const auto error = GetLastError();
    if (RELOAD_VARIANT == 1 && entered && release_call) {
        SetEvent(entered);
        WaitForSingleObject(release_call, INFINITE);
    }
    uint32_t result;
    if (input == 0xf0000000u && retained_host) {
        // Exercise the retained host table after query and its thread exit,
        // rather than only retaining the callback value copied during query.
        const auto baseline = reinterpret_cast<Value>(retained_host->resolve_original(
            "test-reload.dll", "ProbeValue"));
        result = baseline ? baseline(input) : 0;
    } else {
        result = input + (RELOAD_VARIANT == 1 ? 100 : 200);
    }
    SetLastError(error);
    return result;
}

static double __stdcall floating(double a, float b, double c, float d, double e) {
    return a + b + c + d + e + (RELOAD_VARIANT == 1 ? 100 : 200);
}

static uint64_t __stdcall many(uint64_t a, uint64_t b, uint64_t c,
    uint64_t d, uint64_t e, uint64_t f) {
    return a + b + c + d + e + f + (RELOAD_VARIANT == 1 ? 100 : 200);
}

static const VictoryOverrideV1 overrides[] = {
#if RELOAD_VARIANT == 3
    {"test-reload.dll", "ProbeValue", reinterpret_cast<void *>(&value)},
    {"test-reload.dll", "#4", reinterpret_cast<void *>(&value)},
#elif RELOAD_VARIANT == 5
    {"test-reload.dll", "ProbeData", reinterpret_cast<void *>(&value)},
#elif RELOAD_VARIANT == 6
    {"test-reload.dll", "ProbeValue", nullptr},
#elif RELOAD_VARIANT == 7
    {"test-reload.dll", "ProbeValue", reinterpret_cast<void *>(&GetLastError)},
#elif RELOAD_VARIANT == 8
    {"test-reload.dll", "ProbeValue", reinterpret_cast<void *>(&original_value)},
#elif RELOAD_VARIANT == 9
    {"test-reload.dll", "NoSuchApi", reinterpret_cast<void *>(&value)},
#else
    {"test-reload.dll", RELOAD_VARIANT == 2 ? "#4" : "ProbeValue", reinterpret_cast<void *>(&value)},
    {"test-reload.dll", "ProbeFloat", reinterpret_cast<void *>(&floating)},
    {"test-reload.dll", "ProbeMany", reinterpret_cast<void *>(&many)},
#endif
};

extern "C" __declspec(dllexport) int32_t __stdcall VictoryPluginQueryV1(
    const VictoryReloadHostV1 *host, VictoryReloadPluginV1 *result) {
    if (!host || !result || host->size != sizeof(*host) || host->version != 1 ||
        !host->resolve_original) return -1;
    if (ReloadFixtureDependency() != 123) return -3;
    retained_host = host;
    original_value = reinterpret_cast<Value>(
        host->resolve_original("test-reload.dll", "ProbeValue"));
    if (reinterpret_cast<Value>(host->resolve_original("test-reload.dll", "#4")) != original_value) return -4;
    result->size = sizeof(*result);
    result->version = 1;
    result->override_count = RELOAD_VARIANT == 4 ? 0 : sizeof(overrides) / sizeof(overrides[0]);
    result->overrides = overrides;
    return original_value ? 0 : -2;
}
