#define WIN32_LEAN_AND_MEAN
#include <Windows.h>
#include <stdint.h>

extern "C" __declspec(dllimport) int32_t __stdcall XGameRuntimeInitialize();
extern "C" uint32_t __stdcall RunnerFixtureEntry(void*);
static decltype(&RunnerFixtureEntry) volatile entry_address = &RunnerFixtureEntry;

static char* append(char* out, const char* text) {
    while (*text) *out++ = *text++;
    return out;
}

static char* number(char* out, uint64_t value) {
    char reversed[24];
    unsigned count = 0;
    do {
        reversed[count++] = static_cast<char>('0' + value % 10);
        value /= 10;
    } while (value);
    while (count) *out++ = reversed[--count];
    return out;
}

static bool emit(uint32_t pid, uint32_t sequence, uint64_t tick,
    uint32_t imported, uint32_t cached, uintptr_t gate) {
    char line[256];
    char* end = append(line, "RELOAD_SAMPLE pid=");
    end = number(end, pid);
    end = append(end, " seq=");
    end = number(end, sequence);
    end = append(end, " tick=");
    end = number(end, tick);
    end = append(end, " imported=");
    end = number(end, imported);
    end = append(end, " cached=");
    end = number(end, cached);
    end = append(end, " gate=");
    end = number(end, gate);
    *end++ = '\n';
    DWORD written = 0;
    const DWORD length = static_cast<DWORD>(end - line);
    return WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), line, length, &written, nullptr)
        && written == length;
}

extern "C" uint32_t __stdcall RunnerFixtureEntry(void*) {
    if (entry_address != &RunnerFixtureEntry) return 94;
    wchar_t stop_file[MAX_PATH];
    const DWORD length = GetEnvironmentVariableW(
        L"VICTORY_RUNNER_FIXTURE_STOP", stop_file, MAX_PATH);
    if (length == 0 || length >= MAX_PATH) return 90;
    auto volatile cached = &XGameRuntimeInitialize;
    const auto start = GetTickCount64();
    const auto pid = GetCurrentProcessId();
    uint32_t sequence = 0;
    while (GetTickCount64() - start < 35000) {
        const auto imported = static_cast<uint32_t>(XGameRuntimeInitialize());
        const auto retained = static_cast<uint32_t>(cached());
        if (!emit(pid, ++sequence, GetTickCount64() - start,
                imported, retained, reinterpret_cast<uintptr_t>(cached))) return 91;
        if (GetFileAttributesW(stop_file) != INVALID_FILE_ATTRIBUTES) {
            static const char done[] = "RELOAD_DONE reason=stop\n";
            DWORD written = 0;
            if (!WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), done,
                    sizeof(done) - 1, &written, nullptr)) return 93;
            return 0;
        }
        Sleep(100);
    }
    static const char timeout[] = "RELOAD_DONE reason=deadline\n";
    DWORD written = 0;
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), timeout, sizeof(timeout) - 1,
        &written, nullptr);
    return 92;
}
