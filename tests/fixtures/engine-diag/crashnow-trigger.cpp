// Test-only plugin: after a delay, calls the title's own CrashNow routine
// (GTA VI master, RVA 0x3CE99E0) so the crash passes through VIctory's
// report and the title's Breakpad handler. Never install outside a bounded test.
#include <windows.h>

#include <cstdint>
#include <cstdio>
#include <cstring>

namespace {

struct ControlsContext {
    uint32_t size;
    uint32_t version;
    uint8_t* game_base;
    size_t game_size;
    uint8_t original_hash[32];
    const wchar_t* ini_path;
};

constexpr size_t kCrashNowRva = 0x3CE99E0;
constexpr uint8_t kCrashNowBytes[] = {
    0x48, 0x83, 0xEC, 0x28, 0x48, 0x8D, 0x15, 0xA3, 0x09, 0xAA, 0x02, 0x49, 0x89,
    0xC8, 0xE8, 0x4D, 0x34, 0x54, 0xFE, 0xCC, 0x48, 0x83, 0xC4, 0x28, 0xC3,
};

uint8_t* g_base = nullptr;
DWORD g_delay_ms = 180000;
SRWLOCK g_status_lock = SRWLOCK_INIT;
char g_status[256] = "idle";

template <typename... Args>
void SetStatus(const char* format, Args... args) {

    AcquireSRWLockExclusive(&g_status_lock);
    sprintf_s(g_status, format, args...);
    ReleaseSRWLockExclusive(&g_status_lock);
}

void LoadDelay(HMODULE self) {

    wchar_t path[MAX_PATH];
    const DWORD length = GetModuleFileNameW(self, path, MAX_PATH);
    if (length == 0 || length + 8 >= MAX_PATH) return;
    wcscat_s(path, L".seconds");

    FILE* file = nullptr;
    if (_wfopen_s(&file, path, L"r") != 0 || file == nullptr) return;
    unsigned seconds = 0;
    if (fscanf_s(file, "%u", &seconds) == 1 && seconds > 0 && seconds < 3600) g_delay_ms = seconds * 1000;
    fclose(file);
}

DWORD WINAPI Trigger(void*) {

    Sleep(g_delay_ms);

    using CrashNow = void (*)(const char*);
    const auto crash_now = reinterpret_cast<CrashNow>(g_base + kCrashNowRva);
    SetStatus("calling CrashNow at %p", reinterpret_cast<void*>(crash_now));
    crash_now("engine-diagnostics crash-path test");

    return 0;
}

}  // namespace

extern "C" __declspec(dllexport) int32_t VictoryControlsInitialize(const ControlsContext* context) {

    if (context == nullptr || context->size < sizeof(ControlsContext) || context->version != 1) return 1;
    if (context->game_size < kCrashNowRva + sizeof(kCrashNowBytes)) return 2;
    if (memcmp(context->game_base + kCrashNowRva, kCrashNowBytes, sizeof(kCrashNowBytes)) != 0) {
        SetStatus("CrashNow bytes differ: unqualified title");
        return 3;
    }

    HMODULE self = nullptr;
    GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
        reinterpret_cast<LPCWSTR>(&VictoryControlsInitialize), &self);
    LoadDelay(self);
    g_base = context->game_base;
    SetStatus("armed delay_ms=%lu", g_delay_ms);

    const HANDLE thread = CreateThread(nullptr, 0, Trigger, nullptr, 0, nullptr);
    if (thread == nullptr) return 4;
    CloseHandle(thread);

    return 0;
}

extern "C" __declspec(dllexport) size_t VictoryControlsGetStatus(uint8_t* output, size_t capacity) {

    AcquireSRWLockShared(&g_status_lock);
    const size_t bytes = strlen(g_status) + 1;
    if (output != nullptr && capacity >= bytes) memcpy(output, g_status, bytes);
    ReleaseSRWLockShared(&g_status_lock);

    return bytes;
}
