#define WIN32_LEAN_AND_MEAN
#include <Windows.h>
#include "victory-plugin-reload.h"
#include "vd_intercept.h"

#ifndef VARIANT
#define VARIANT 1
#endif

static uint64_t __stdcall process_batch(const VdInterceptEvent* events, uint32_t count,
    HANDLE entered, HANDLE release) {
    if (VARIANT == 1 && entered && release) {
        SetEvent(entered);
        if (WaitForSingleObject(release, 10000) != WAIT_OBJECT_0) return 0;
    }
    uint64_t digest = VARIANT * 100000;
    for (uint32_t i = 0; i < count; ++i) {
        const auto& e = events[i];
        digest += e.size + e.kind + e.object + e.address + e.length + e.arg0
            + e.arg1 + e.context + static_cast<uint32_t>(e.status) + e.flags;
    }
    return digest;
}

static const VictoryOverrideV1 overrides[] = {
    {"observer-fixture.dll", "ProcessBatch", reinterpret_cast<void*>(&process_batch)}
};

extern "C" __declspec(dllexport) int32_t __stdcall VictoryPluginQueryV1(
    const VictoryReloadHostV1* host, VictoryReloadPluginV1* result) {
    if (!host || !result || host->version != 1 || host->size != sizeof(*host)) return -1;
    result->size = sizeof(*result);
    result->version = VARIANT == 3 ? 999 : 1;
    result->override_count = VARIANT == 4 ? 0 : 1;
    result->overrides = overrides;
    return 0;
}
