#define WIN32_LEAN_AND_MEAN
#include <Windows.h>
#include <cstdio>
#include "victory-plugin-reload.h"
#include "vd_intercept.h"

#ifndef VARIANT
#define VARIANT 1
#endif

static int32_t __stdcall process_events(const VdInterceptEvent* events, uint32_t count, uint64_t batch) {
    if (!events || !count || !batch) return 91;
    for (uint32_t i = 0; i < count; ++i) {
        const auto& e = events[i];
        if (e.size != sizeof(e) || e.kind != VD_RESOURCE_MAP || e.object != e.arg0 + 10 ||
            e.address != e.arg0 + 20 || e.length != e.arg0 + 30 || e.arg1 != e.arg0 + 40 ||
            e.context != e.arg0 + 50 || e.status != -7 || e.flags != 5) return 92;
    }
    if (VARIANT == 1) {
        wchar_t entered_name[80], release_name[80];
        swprintf_s(entered_name, L"Local\\VdObserverFixtureEntered-%lu", GetCurrentProcessId());
        swprintf_s(release_name, L"Local\\VdObserverFixtureRelease-%lu", GetCurrentProcessId());
        HANDLE entered = OpenEventW(EVENT_MODIFY_STATE, FALSE, entered_name);
        HANDLE release = OpenEventW(SYNCHRONIZE, FALSE, release_name);
        if (entered && release) {
            SetEvent(entered);
            const DWORD status = WaitForSingleObject(release, 10000);
            CloseHandle(entered);
            CloseHandle(release);
            if (status != WAIT_OBJECT_0) return 93;
        } else {
            if (entered) CloseHandle(entered);
            if (release) CloseHandle(release);
        }
    }
    return VARIANT == 5 ? 17 : 0;
}

static const VictoryOverrideV1 overrides[] = {
    {"vd-observer-processing.dll", "ProcessEvents", reinterpret_cast<void*>(&process_events)}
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
