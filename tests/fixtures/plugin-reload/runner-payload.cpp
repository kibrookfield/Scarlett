#include "victory-plugin-reload.h"

#ifndef RUNNER_VARIANT
#define RUNNER_VARIANT 1
#endif

static int32_t __stdcall initialize() {
    return RUNNER_VARIANT == 1 ? 101 : 202;
}

static const VictoryOverrideV1 overrides[] = {
    {"xgameruntime.dll", "XGameRuntimeInitialize", reinterpret_cast<void*>(&initialize)}
};

extern "C" __declspec(dllexport) int32_t __stdcall VictoryPluginQueryV1(
    const VictoryReloadHostV1* host, VictoryReloadPluginV1* result) {
    if (!host || !result || host->size != sizeof(*host) || host->version != 1
        || !host->resolve_original
        || !host->resolve_original("xgameruntime.dll", "XGameRuntimeInitialize")) return -1;
    result->size = sizeof(*result);
    result->version = 1;
    result->override_count = RUNNER_VARIANT == 3 ? 0 : 1;
    result->overrides = RUNNER_VARIANT == 3 ? nullptr : overrides;
    return 0;
}
