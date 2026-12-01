#define WIN32_LEAN_AND_MEAN
#include <Windows.h>
#include <stdint.h>
#include "vd_intercept.h"

typedef const VdInterceptInterface* (VD_CALL *GetInterface)(uint32_t, uint32_t) noexcept;

static char* append(char* out, const char* text) {
    while (*text) *out++ = *text++;
    return out;
}

static char* number(char* out, uint64_t value) {
    char digits[24];
    unsigned n = 0;
    do { digits[n++] = static_cast<char>('0' + value % 10); value /= 10; } while (value);
    while (n) *out++ = digits[--n];
    return out;
}

extern "C" uint32_t __stdcall ObserverFixtureEntry(void*) {
    HMODULE module = GetModuleHandleW(L"vd_memory_intercept.dll");
    if (!module) return 90;
    auto query = reinterpret_cast<GetInterface>(GetProcAddress(module, "VdIntercept_GetInterface"));
    if (!query) return 91;
    const auto api = query(1, sizeof(VdInterceptInterface));
    if (!api || !api->notify_event || !api->get_stats) return 92;
    wchar_t stop[MAX_PATH];
    DWORD n = GetEnvironmentVariableW(L"VICTORY_RUNNER_FIXTURE_STOP", stop, MAX_PATH);
    if (!n || n >= MAX_PATH) return 93;
    const auto start = GetTickCount64();
    uint64_t seq = 0;
    while (GetTickCount64() - start < 60000) {
        ++seq;
        VdInterceptEvent event;
        event.size = sizeof(event); event.kind = VD_RESOURCE_MAP;
        event.arg0 = seq; event.object = seq + 10; event.address = seq + 20;
        event.length = seq + 30; event.arg1 = seq + 40; event.context = seq + 50;
        event.status = -7; event.flags = 5;
        api->notify_event(&event);
        VdInterceptStats stats;
        if (!api->get_stats(&stats, sizeof(stats))) return 94;
        char line[256]; char* end = append(line, "OBSERVER_SAMPLE pid=");
        end = number(end, GetCurrentProcessId()); end = append(end, " seq=");
        end = number(end, seq); end = append(end, " total="); end = number(end, stats.total);
        end = append(end, " invalid="); end = number(end, stats.invalid);
        end = append(end, " dropped="); end = number(end, stats.dropped); *end++ = '\n';
        DWORD written = 0; DWORD size = static_cast<DWORD>(end - line);
        if (!WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), line, size, &written, nullptr) || written != size) return 95;
        if (GetFileAttributesW(stop) != INVALID_FILE_ATTRIBUTES) return 0;
        Sleep(100);
    }
    return 96;
}
