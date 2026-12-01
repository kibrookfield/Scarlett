// SPDX-License-Identifier: GPL-3.0-or-later
#ifdef NDEBUG
#undef NDEBUG
#endif
#include "native_input.h"
#include "input.h"
#include "raw_input.h"
#include "control.h"
#include "runtime.h"
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include "MinHook.h"
#include <algorithm>
#include <array>
#include <cassert>
#include <cstring>
#include <iostream>
#include <limits>
#include <stdexcept>
#include <string>
#include <vector>

namespace fixture {
struct State {
    int mh_init = 0, mh_uninit = 0, creates = 0, enables = 0, removes = 0;
    int raw_starts = 0, raw_stops = 0, input_initializes = 0, disable_requests = 0;
    int fail_create = 0, fail_enable = 0, control_starts = 0, expected_hooks = 2;
    size_t manifest_size = 2;
    bool control_start_ok = true, drain_immediate = false;
    bool raw_start_ok = true, raw_stop_ok = true, drain = true;
    bool raw_enabled = false, empty_hooks = false, duplicate_hook = false;
    bool bad_prefix = false, omit_helper = false, unknown_native_call = false, reenter_status = false;
    std::string extra_status;
    void* watchdog_target = nullptr;
    void* watchdog_detour = nullptr;
} state;
void* original_a = nullptr;
void* original_b = nullptr;
std::array<void*, controls::input::max_hook_count + 1> manifest_originals{};
void original() {}
void detour() {}

struct Image {
    void* base = nullptr;
    VictoryControlsContext context{};
    explicit Image(bool real_manifest = false) {
        const size_t extent = controls::input::data_end + 0x10000;
        base = VirtualAlloc(nullptr, extent, MEM_RESERVE, PAGE_NOACCESS);
        if (!base || !VirtualAlloc(base, 4096, MEM_COMMIT, PAGE_READWRITE))
            throw std::runtime_error("private fixture allocation failed");
        std::memset(base, 0x90, 4096);
        protect(PAGE_EXECUTE_READ);
        context.size = sizeof(context);
        context.version = 1;
        context.game_base = base;
        context.game_size = extent;
        const uint8_t hash[] = {
            0xb9,0x9f,0x87,0x6b,0x74,0xd4,0xa7,0x7f,0x03,0xaf,0x5f,0x87,0x82,0x23,0xb2,0x7b,
            0xd6,0x47,0xb5,0xc3,0x5a,0x79,0xd5,0xde,0xcd,0x9f,0x71,0x65,0x04,0x23,0x9e,0x93};
        std::memcpy(context.original_hash, hash, sizeof(hash));
        if (real_manifest) {
            protect(PAGE_READWRITE);
            IMAGE_DOS_HEADER dos{};
            dos.e_magic = IMAGE_DOS_SIGNATURE; dos.e_lfanew = 0x80;
            IMAGE_NT_HEADERS64 nt{};
            nt.Signature = IMAGE_NT_SIGNATURE;
            nt.FileHeader.SizeOfOptionalHeader = sizeof(IMAGE_OPTIONAL_HEADER64);
            nt.OptionalHeader.Magic = IMAGE_NT_OPTIONAL_HDR64_MAGIC;
            nt.OptionalHeader.SizeOfHeaders = 4096;
            nt.OptionalHeader.SizeOfImage = static_cast<DWORD>(extent);
            std::memcpy(base, &dos, sizeof(dos));
            std::memcpy(static_cast<uint8_t*>(base) + 0x80, &nt, sizeof(nt));
            protect(PAGE_EXECUTE_READ);
            for (const auto& hook : controls::input::hooks()) write_prefix(hook);
            for (const auto& helper : controls::input::native_prefixes()) write_prefix(helper);
        }
    }
    void write_prefix(const controls::input::Hook& descriptor) {
        const auto page = descriptor.rva & ~size_t{4095};
        const auto required = (std::max)(size_t{32}, descriptor.prefix.size());
        const auto length = ((descriptor.rva - page) + required + 4095) & ~size_t{4095};
        assert(page <= context.game_size && length <= context.game_size - page);
        auto* address = static_cast<uint8_t*>(base) + page;
        DWORD previous = 0;
        if (!VirtualAlloc(address, length, MEM_COMMIT, PAGE_READWRITE)
            || !VirtualProtect(address, length, PAGE_READWRITE, &previous))
            throw std::runtime_error("fixture prefix page commit failed");
        std::memcpy(static_cast<uint8_t*>(base) + descriptor.rva, descriptor.prefix.data(), descriptor.prefix.size());
        if (!VirtualProtect(address, length, PAGE_EXECUTE_READ, &previous))
            throw std::runtime_error("fixture prefix page protection failed");
    }
    void protect(DWORD protection) {
        DWORD previous = 0;
        if (!VirtualProtect(base, 4096, protection, &previous))
            throw std::runtime_error("fixture protection failed");
    }
    ~Image() { if (base) VirtualFree(base, 0, MEM_RELEASE); }
};

std::string status() {
    const size_t size = NativeInputGetStatus(nullptr, 0);
    assert(size > 1 && size < 64 * 1024);
    std::vector<uint8_t> text(size);
    assert(NativeInputGetStatus(text.data(), text.size()) == size);
    assert(text.back() == 0);
    return reinterpret_cast<const char*>(text.data());
}

void config() {
    controls::Settings settings;
    assert(!settings.enabled && settings.input.native_mouse && settings.input.automatic_source);
    std::string error;
    assert(controls::validate_settings(settings, error));
    for (float invalid : {0.0f, 101.0f, std::numeric_limits<float>::infinity(), std::numeric_limits<float>::quiet_NaN()}) {
        settings.input.sensitivity = invalid;
        assert(!controls::validate_settings(settings, error) && !error.empty());
    }
    settings.input.sensitivity = 1;
    settings.input.native_mouse = false;
    assert(!controls::validate_settings(settings, error));
    assert(NativeInputSetEnabled(2) == NATIVE_INPUT_INVALID_SETTING);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
    assert(NativeInputShutdown() == NATIVE_INPUT_NOT_READY);
    assert(!controls::current_settings());
    state.reenter_status = true;
    state.extra_status = "\xc3\xa9";
    const auto text = status();
    assert(text.find("phase=uninitialized") != std::string::npos);
    const auto accent = text.find("\xc3\xa9");
    assert(accent != std::string::npos);
    std::vector<uint8_t> short_text(accent + 2, 0xff);
    assert(NativeInputGetStatus(short_text.data(), short_text.size()) == text.size() + 1);
    assert(short_text[accent] == 0);
    uint8_t one = 0xff;
    assert(VictoryControlsGetStatus(&one, 1) == text.size() + 1 && one == 0);
}

void validation() {
    Image image;
    assert(VictoryControlsInitialize(nullptr) == NATIVE_INPUT_INVALID_CONTEXT);
    assert(VictoryControlsInitialize(reinterpret_cast<const VictoryControlsContext*>(1)) == NATIVE_INPUT_INVALID_CONTEXT);
    auto changed = image.context;
    changed.size = 8;
    assert(VictoryControlsInitialize(&changed) == NATIVE_INPUT_INVALID_CONTEXT);
    changed = image.context;
    changed.version = 2;
    assert(VictoryControlsInitialize(&changed) == NATIVE_INPUT_INVALID_CONTEXT);
    changed = image.context;
    changed.ini_path = L"unused.ini";
    assert(VictoryControlsInitialize(&changed) == NATIVE_INPUT_INVALID_CONTEXT);
    changed = image.context;
    changed.original_hash[0] ^= 1;
    assert(VictoryControlsInitialize(&changed) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    changed = image.context;
    changed.game_size = 64;
    assert(VictoryControlsInitialize(&changed) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    changed = image.context;
    changed.game_size = (std::numeric_limits<size_t>::max)();
    assert(VictoryControlsInitialize(&changed) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    state.empty_hooks = true;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    state.empty_hooks = false;
    state.duplicate_hook = true;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    state.duplicate_hook = false;
    state.bad_prefix = true;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    state.bad_prefix = false;
    state.omit_helper = true;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    state.omit_helper = false;
    state.unknown_native_call = true;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    state.unknown_native_call = false;
    original_a = reinterpret_cast<void*>(&original);
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    original_a = nullptr;
    image.protect(PAGE_READWRITE);
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    assert(state.raw_starts == 0 && state.mh_init == 0 && state.creates == 0 && state.enables == 0);
    assert(!controls::current_settings());
}

void manifest_limit() {
    Image image;
    state.manifest_size = controls::input::max_hook_count + 1;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    assert(status().find("invalid input hook manifest") != std::string::npos);
    assert(state.raw_starts == 0 && state.mh_init == 0 && state.creates == 0 && state.enables == 0);
    assert(!controls::current_settings() && NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
    state.manifest_size = controls::input::max_hook_count;
    state.expected_hooks = static_cast<int>(state.manifest_size);
    state.drain_immediate = true;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_OK);
    assert(state.creates == state.expected_hooks && state.enables == state.expected_hooks);
    assert(status().find("hooks_prepared=32 hooks_enabled=32") != std::string::npos);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
}

#ifdef NATIVE_INPUT_REAL_MANIFEST_TEST
void real_manifest() {
    const auto manifest = controls::input::hooks();
    assert(manifest.size() > 16 && manifest.size() <= controls::input::max_hook_count);
    state.expected_hooks = static_cast<int>(manifest.size());
    Image image(true);
    auto corrupted = manifest.back();
    corrupted.prefix[0] ^= 0xff;
    image.write_prefix(corrupted);
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    assert(status().find("title code prefix mismatch") != std::string::npos);
    assert(!controls::current_settings() && state.raw_starts == 0 && state.mh_init == 0);
    image.write_prefix(manifest.back());
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_OK);
    assert(state.creates == state.expected_hooks && state.enables == state.expected_hooks && state.control_starts == 1);
    assert(!controls::current_settings()->settings.enabled);
    const auto text = status();
    assert(text.find("phase=ready") != std::string::npos
        && text.find("hooks_prepared=" + std::to_string(manifest.size()) + " hooks_enabled=" + std::to_string(manifest.size())) != std::string::npos);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
    std::cout << "actual manifest hooks=" << manifest.size() << " helpers=" << controls::input::native_prefixes().size() << '\n';
}
#endif

void raw_failure() {
    Image image;
    state.raw_start_ok = false;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_RAW_FAILURE);
    assert(state.raw_starts == 1 && state.raw_stops == 1);
    assert(state.mh_init == 0 && state.input_initializes == 0);
    assert(status().find("initialized=false") != std::string::npos);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK);
}

void create_failure() {
    Image image;
    state.fail_create = 2;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_HOOK_FAILURE);
    assert(state.creates == 2 && state.removes == 1 && state.mh_uninit == 1);
    assert(!original_a && !original_b && state.enables == 0);
    assert(state.raw_stops == 1 && state.input_initializes == 0);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK);
    assert(state.disable_requests == 0);
}

void first_enable_failure() {
    Image image;
    state.fail_enable = 1;
    state.drain = false;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_HOOK_FAILURE);
    assert(state.enables == 1 && state.raw_stops == 1 && state.disable_requests == 0);
    assert(state.removes == 0 && state.mh_uninit == 0 && original_a && original_b);
    assert(!controls::current_settings()->settings.enabled);
    const auto text = status();
    assert(text.find("hooks_resident=true callbacks_enabled=false") != std::string::npos);
    assert(text.find("hooks_enabled=0") != std::string::npos);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
    assert(!state.drain && state.disable_requests == 0);
}

void partial_enable_failure() {
    Image image;
    state.fail_enable = 2;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_HOOK_FAILURE);
    assert(state.enables == 2 && state.removes == 0 && state.mh_uninit == 0);
    assert(original_a && original_b && state.disable_requests == 1);
    assert(status().find("hooks_resident=true callbacks_enabled=true") != std::string::npos);
    assert(status().find("hooks_enabled=1") != std::string::npos);
    assert(!controls::current_settings()->settings.enabled);
    assert(NativeInputShutdown() == NATIVE_INPUT_PENDING && state.disable_requests == 1 && state.raw_stops == 0);
    state.drain = true;
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
    assert(state.removes == 0 && state.mh_uninit == 0);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
}

void control_failure() {
    Image image;
    state.control_start_ok = false;
    state.drain_immediate = true;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_CONTROL_FAILURE);
    assert(state.enables == 2 && state.control_starts == 1 && state.raw_stops == 1);
    assert(state.disable_requests == 0 && !state.raw_enabled);
    assert(state.removes == 0 && state.mh_uninit == 0 && original_a && original_b);
    assert(!controls::current_settings()->settings.enabled);
    const auto text = status();
    assert(text.find("initialized=false resident_state=true phase=failed") != std::string::npos);
    assert(text.find("control_ready=false collector_stopped=true") != std::string::npos);
    assert(text.find("control endpoint startup failed: fixture endpoint conflict") != std::string::npos);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
    assert(NativeInputSetEnabled(0) == NATIVE_INPUT_NOT_READY);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
    assert(state.disable_requests == 1 && state.control_starts == 1);
}

void lifecycle() {
    Image image;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_OK);
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_ALREADY_INITIALIZED);
    assert(state.raw_starts == 1 && state.input_initializes == 1 && state.enables == 2);
    assert(state.control_starts == 1 && status().find("control_ready=true") != std::string::npos);
    assert(controls::current_settings()->generation == 1 && !controls::current_settings()->settings.enabled);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_OK);
    const auto enabled = controls::current_settings();
    assert(enabled->generation == 2 && enabled->settings.enabled && state.raw_enabled);
    assert(NativeInputSetEnabled(-1) == NATIVE_INPUT_INVALID_SETTING);
    assert(controls::current_settings() == enabled);
    assert(NativeInputSetEnabled(0) == NATIVE_INPUT_PENDING);
    assert(enabled->settings.enabled && controls::current_settings()->generation == 3 && !state.raw_enabled);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_DRAIN_PENDING);
    assert(NativeInputSetEnabled(0) == NATIVE_INPUT_PENDING && state.disable_requests == 1);
    state.drain = true;
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_OK && controls::current_settings()->generation == 4);
    assert(NativeInputSetEnabled(0) == NATIVE_INPUT_PENDING && state.disable_requests == 2);
    state.drain = true;
    assert(NativeInputSetEnabled(0) == NATIVE_INPUT_OK && state.disable_requests == 2);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
    assert(state.removes == 0 && state.mh_uninit == 0);
    assert(status().find("phase=stopped") != std::string::npos);
    assert(state.control_starts == 1 && status().find("control_ready=true") != std::string::npos);
}

void watchdog_not_requested(const char* value) {
    assert(SetEnvironmentVariableA("VICTORY_NATIVE_INPUT_DISABLE_WATCHDOG", value));
    Image image;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_OK);
    assert(state.creates == 2 && state.enables == 2 && !state.watchdog_detour);
    const auto text = status();
    assert(text.find("input_only=true") != std::string::npos);
    assert(text.find("watchdog_disable_requested=false watchdog_hook_enabled=false watchdog_threads_bypassed=0")
        != std::string::npos);
}

void watchdog_enabled(bool fail_enable) {
    assert(SetEnvironmentVariableA("VICTORY_NATIVE_INPUT_DISABLE_WATCHDOG", "1"));
    Image image;
    state.watchdog_target = static_cast<uint8_t*>(image.base) + 0x2215a60;
    const controls::input::Hook expected{0x2215a60, nullptr, nullptr,
        {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x83,0xec,0x68,
         0xc5,0x78,0x29,0x44,0x24,0x50,0xc5,0xf8,0x29,0x7c,0x24,0x40}};
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    auto corrupted = expected;
    corrupted.prefix.back() ^= 1;
    image.write_prefix(corrupted);
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_UNSUPPORTED_IMAGE);
    assert(status().find("watchdog_disable_requested=true watchdog_hook_enabled=false") != std::string::npos);
    assert(state.raw_starts == 0 && state.mh_init == 0 && !state.watchdog_detour);
    image.write_prefix(expected);
    state.expected_hooks = 3;
    state.drain_immediate = true;
    if (fail_enable) state.fail_enable = 3;
    const auto result = VictoryControlsInitialize(&image.context);
    assert(result == (fail_enable ? NATIVE_INPUT_HOOK_FAILURE : NATIVE_INPUT_OK));
    assert(state.creates == 3 && state.enables == 3 && state.watchdog_detour);
    if (fail_enable) {
        assert(status().find("watchdog_disable_requested=true watchdog_hook_enabled=false watchdog_threads_bypassed=0")
            != std::string::npos);
        assert(NativeInputShutdown() == NATIVE_INPUT_OK);
        return;
    }
    assert(status().find("input_only=false") != std::string::npos);
    assert(status().find("watchdog_disable_requested=true watchdog_hook_enabled=true watchdog_threads_bypassed=0")
        != std::string::npos);
    auto bypass = reinterpret_cast<__int64(__fastcall*)()>(state.watchdog_detour);
    assert(bypass() == 0);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_OK);
    assert(NativeInputSetEnabled(0) == NATIVE_INPUT_OK);
    assert(NativeInputShutdown() == NATIVE_INPUT_OK);
    assert(bypass() == 0);
    assert(status().find("watchdog_disable_requested=true watchdog_hook_enabled=true watchdog_threads_bypassed=2")
        != std::string::npos);
    assert(state.removes == 0 && state.mh_uninit == 0);
}

void shutdown_retry() {
    Image image;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_OK);
    assert(NativeInputShutdown() == NATIVE_INPUT_PENDING && state.disable_requests == 1);
    state.drain = true;
    state.raw_stop_ok = false;
    assert(NativeInputShutdown() == NATIVE_INPUT_RAW_FAILURE && state.raw_stops == 1);
    assert(NativeInputSetEnabled(1) == NATIVE_INPUT_NOT_READY);
    state.raw_stop_ok = true;
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 2 && state.disable_requests == 1);
}

void callback_stop() {
    Image image;
    assert(VictoryControlsInitialize(&image.context) == NATIVE_INPUT_OK);
    assert(NativeInputShutdown() == NATIVE_INPUT_PENDING);
    state.drain = true;
    {
        controls::InputCallbackScope outer;
        { controls::InputCallbackScope inner; assert(controls::in_input_callback()); }
        assert(controls::in_input_callback());
        assert(NativeInputShutdown() == NATIVE_INPUT_PENDING && state.raw_stops == 0);
    }
    assert(!controls::in_input_callback());
    assert(NativeInputShutdown() == NATIVE_INPUT_OK && state.raw_stops == 1);
}
}

#ifndef NATIVE_INPUT_REAL_MANIFEST_TEST
namespace controls::input {
void initialize(uintptr_t) { ++fixture::state.input_initializes; }
std::vector<Hook> hooks() {
    if (fixture::state.empty_hooks) return {};
    if (fixture::state.manifest_size != 2) {
        assert(fixture::state.manifest_size <= fixture::manifest_originals.size());
        std::vector<Hook> manifest;
        for (size_t i = 0; i < fixture::state.manifest_size; ++i)
            manifest.push_back({0x100 + i * 0x40, reinterpret_cast<void*>(&fixture::detour),
                &fixture::manifest_originals[i], {0x90,0x90,0x90,0x90,0x90}});
        return manifest;
    }
    const uint8_t first = fixture::state.bad_prefix ? 0xcc : 0x90;
    return {{0x100, reinterpret_cast<void*>(&fixture::detour), &fixture::original_a, {first,0x90,0x90,0x90,0x90}},
            {fixture::state.duplicate_hook ? size_t{0x100} : size_t{0x200},
             reinterpret_cast<void*>(&fixture::detour), &fixture::original_b, {0x90,0x90,0x90,0x90,0x90}}};
}
std::vector<size_t> native_calls() {
    return fixture::state.unknown_native_call ? std::vector<size_t>{0x100,0x300,0x350}
                                            : std::vector<size_t>{0x100,0x300};
}
std::vector<Hook> native_prefixes() {
    return fixture::state.omit_helper ? std::vector<Hook>{} : std::vector<Hook>{{0x300,nullptr,nullptr,{0x90,0x90,0x90}}};
}
void request_disable() noexcept {
    ++fixture::state.disable_requests;
    fixture::state.drain = fixture::state.drain_immediate;
}
bool drained() noexcept { return fixture::state.drain; }
std::string status() {
    if (fixture::state.reenter_status) assert(NativeInputSetEnabled(0) == NATIVE_INPUT_NOT_READY);
    return "input fixture";
}
}

#endif

namespace controls::control {
bool start(std::string& error) {
    auto& state = fixture::state;
    ++state.control_starts;
    assert(state.enables == state.expected_hooks && !state.raw_enabled);
    assert(current_settings() && !current_settings()->settings.enabled);
    error = state.control_start_ok ? "" : "fixture endpoint conflict";
    return state.control_start_ok;
}
}

namespace controls::raw {
bool start(std::string& error) {
    ++fixture::state.raw_starts;
    error = fixture::state.raw_start_ok ? "" : "fixture raw registration conflict";
    return fixture::state.raw_start_ok;
}
bool stop(std::string& error) {
    assert(!in_input_callback());
    ++fixture::state.raw_stops;
    error = fixture::state.raw_stop_ok ? "" : "fixture bounded stop timeout";
    return fixture::state.raw_stop_ok;
}
void set_enabled(bool enabled) { fixture::state.raw_enabled = enabled; }
MouseFrame frame() { return {}; }
bool client_pointer(ClientPointer&) noexcept { return false; }
std::string status() { return "raw fixture " + fixture::state.extra_status; }
}

extern "C" MH_STATUS WINAPI MH_Initialize() { ++fixture::state.mh_init; return MH_OK; }
extern "C" MH_STATUS WINAPI MH_Uninitialize() { ++fixture::state.mh_uninit; return MH_OK; }
extern "C" MH_STATUS WINAPI MH_CreateHook(LPVOID target, LPVOID detour, LPVOID* original) {
    const int call = ++fixture::state.creates;
    if (fixture::state.fail_create == call) return MH_ERROR_UNSUPPORTED_FUNCTION;
    if (target == fixture::state.watchdog_target) fixture::state.watchdog_detour = detour;
    *original = reinterpret_cast<void*>(&fixture::original);
    return MH_OK;
}
extern "C" MH_STATUS WINAPI MH_RemoveHook(LPVOID) { ++fixture::state.removes; return MH_OK; }
extern "C" MH_STATUS WINAPI MH_EnableHook(LPVOID) {
    const int call = ++fixture::state.enables;
    return fixture::state.fail_enable == call ? MH_ERROR_MEMORY_PROTECT : MH_OK;
}

int main(int argc, char** argv) {
    assert(argc == 2);
    SetEnvironmentVariableA("VICTORY_NATIVE_INPUT_DISABLE_WATCHDOG", nullptr);
    SetEnvironmentVariableA("VICTORY_NATIVE_INPUT_ENABLE", "0");
    const std::string scenario = argv[1];
#ifdef NATIVE_INPUT_REAL_MANIFEST_TEST
    if (scenario != "real-manifest") return 2;
    fixture::real_manifest();
#else
    if (scenario == "config") fixture::config();
    else if (scenario == "validation") fixture::validation();
    else if (scenario == "manifest-limit") fixture::manifest_limit();
    else if (scenario == "raw-failure") fixture::raw_failure();
    else if (scenario == "create-failure") fixture::create_failure();
    else if (scenario == "first-enable-failure") fixture::first_enable_failure();
    else if (scenario == "enable-failure" || scenario == "partial-enable-failure") fixture::partial_enable_failure();
    else if (scenario == "control-failure") fixture::control_failure();
    else if (scenario == "lifecycle") fixture::lifecycle();
    else if (scenario == "watchdog-default") fixture::watchdog_not_requested(nullptr);
    else if (scenario == "watchdog-zero") fixture::watchdog_not_requested("0");
    else if (scenario == "watchdog-invalid") fixture::watchdog_not_requested("true");
    else if (scenario == "watchdog-too-long") fixture::watchdog_not_requested("11");
    else if (scenario == "watchdog-enabled") fixture::watchdog_enabled(false);
    else if (scenario == "watchdog-enable-failure") fixture::watchdog_enabled(true);
    else if (scenario == "shutdown-retry") fixture::shutdown_retry();
    else if (scenario == "callback-stop") fixture::callback_stop();
    else { std::cerr << "unknown scenario\n"; return 2; }
#endif
    std::cout << scenario << " frontend fixture passed\n";
}
