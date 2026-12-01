#define WIN32_LEAN_AND_MEAN
#include <Windows.h>
#include <stdint.h>
extern "C" __declspec(dllimport) int __stdcall XMemAllocatePhysicalPages(uint64_t, uintptr_t*, uintptr_t*);
extern "C" __declspec(dllimport) int __stdcall XMemFreePhysicalPages(uintptr_t, const uintptr_t*);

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
    wchar_t stop[MAX_PATH];
    DWORD n = GetEnvironmentVariableW(L"VICTORY_RUNNER_FIXTURE_STOP", stop, MAX_PATH);
    if (!n || n >= MAX_PATH) return 93;
    const auto start = GetTickCount64();
    uint64_t seq = 0;
    while (GetTickCount64() - start < 60000) {
        ++seq;
        uintptr_t count = 1, page = 0;
        if (!XMemAllocatePhysicalPages(0, &count, &page) || count != 1) return 94;
        if (!XMemFreePhysicalPages(1, &page)) return 95;
        char line[256]; char* end = append(line, "OBSERVER_SAMPLE pid=");
        end = number(end, GetCurrentProcessId()); end = append(end, " seq=");
        end = number(end, seq); *end++ = '\n';
        DWORD written = 0; DWORD size = static_cast<DWORD>(end - line);
        if (!WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), line, size, &written, nullptr) || written != size) return 95;
        if (GetFileAttributesW(stop) != INVALID_FILE_ATTRIBUTES) return 0;
        Sleep(100);
    }
    return 96;
}
