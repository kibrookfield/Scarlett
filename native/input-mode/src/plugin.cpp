// SPDX-License-Identifier: GPL-3.0-or-later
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
#include <atomic>
#include <cstring>
#include <limits>
#include <memory>
#include <mutex>
#include <set>
#include <sstream>
#include <stdexcept>
#include <string>
#include <vector>

static_assert(sizeof(VictoryControlsContext) == 64);
static_assert(offsetof(VictoryControlsContext, game_base) == 8);
static_assert(offsetof(VictoryControlsContext, original_hash) == 24);
static_assert(offsetof(VictoryControlsContext, ini_path) == 56);

namespace controls {
namespace {
constexpr std::array<uint8_t, 32> supported_build = {
    0xb9, 0x9f, 0x87, 0x6b, 0x74, 0xd4, 0xa7, 0x7f,
    0x03, 0xaf, 0x5f, 0x87, 0x82, 0x23, 0xb2, 0x7b,
    0xd6, 0x47, 0xb5, 0xc3, 0x5a, 0x79, 0xd5, 0xde,
    0xcd, 0x9f, 0x71, 0x65, 0x04, 0x23, 0x9e, 0x93
};

enum class Phase { ready, shutdown_pending, stopped, failed };
struct Runtime {
    std::shared_ptr<const Snapshot> snapshot = std::make_shared<const Snapshot>(Snapshot{Settings{}, 1});
    Phase phase = Phase::failed;
    bool callbacks_enabled = false;
    bool trampolines_retained = false;
    bool disable_issued = false;
    bool collector_stopped = false;
    bool initialization_succeeded = false;
    bool control_ready = false;
    bool watchdog_hook_enabled = false;
    size_t hooks_prepared = 0;
    size_t hooks_enabled = 0;
};

std::atomic<Runtime*> runtime{nullptr};
std::mutex state_mutex;
std::string last_message = "not initialized";
thread_local unsigned callback_depth = 0;
constexpr size_t watchdog_rva = 0x2215a60;
void* watchdog_original = nullptr;
bool watchdog_disable_requested = false;
std::atomic<uint64_t> watchdog_threads_bypassed{0};

__int64 __fastcall skip_watchdog() noexcept {
    // The generic title thread wrapper still performs its own normal cleanup.
    watchdog_threads_bypassed.fetch_add(1, std::memory_order_relaxed);
    return 0;
}

input::Hook watchdog_hook() {
    return {watchdog_rva, reinterpret_cast<void*>(&skip_watchdog), &watchdog_original,
        {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x83,0xec,0x68,
         0xc5,0x78,0x29,0x44,0x24,0x50,0xc5,0xf8,0x29,0x7c,0x24,0x40}};
}

const char* phase_name(Phase phase) {
    switch (phase) {
    case Phase::ready: return "ready";
    case Phase::shutdown_pending: return "shutdown_pending";
    case Phase::stopped: return "stopped";
    case Phase::failed: return "failed";
    }
    return "invalid";
}

void report_exception(const char* prefix, const char* detail) noexcept {
    try {
        std::lock_guard<std::mutex> lock(state_mutex);
        last_message = std::string(prefix) + detail;
    } catch (...) {}
}

bool readable(const void* pointer, size_t length) {
    const auto address = reinterpret_cast<uintptr_t>(pointer);
    if (!address || length > std::numeric_limits<uintptr_t>::max() - address) return false;
    MEMORY_BASIC_INFORMATION info{};
    if (!VirtualQuery(pointer, &info, sizeof(info)) || info.State != MEM_COMMIT
        || (info.Protect & (PAGE_GUARD | PAGE_NOACCESS))) return false;
    constexpr DWORD access = PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY
        | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    if (!(info.Protect & access)) return false;
    const auto region = reinterpret_cast<uintptr_t>(info.BaseAddress);
    return address >= region && info.RegionSize >= length && address - region <= info.RegionSize - length;
}

VictoryControlsContext context_copy(const VictoryControlsContext* source) {
    if (!readable(source, 2 * sizeof(uint32_t))) throw std::invalid_argument("unreadable context header");
    uint32_t header[2]{};
    std::memcpy(header, source, sizeof(header));
    if (header[0] != sizeof(VictoryControlsContext) || header[1] != 1)
        throw std::invalid_argument("unsupported context size or version");
    if (!readable(source, sizeof(VictoryControlsContext))) throw std::invalid_argument("unreadable context");
    VictoryControlsContext context{};
    std::memcpy(&context, source, sizeof(context));
    if (context.ini_path) throw std::invalid_argument("INI settings are unsupported; use the control API");
    return context;
}

void executable(const VictoryControlsContext& context, size_t rva, size_t length) {
    if (!length || rva > context.game_size || length > context.game_size - rva)
        throw std::runtime_error("code range lies outside the title image");
    const auto base = reinterpret_cast<uintptr_t>(context.game_base);
    const auto address = base + rva;
    MEMORY_BASIC_INFORMATION info{};
    constexpr DWORD access = PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    if (!VirtualQuery(reinterpret_cast<const void*>(address), &info, sizeof(info))
        || reinterpret_cast<uintptr_t>(info.AllocationBase) != base || info.State != MEM_COMMIT
        || !(info.Protect & access) || (info.Protect & (PAGE_GUARD | PAGE_NOACCESS)))
        throw std::runtime_error("code range is not executable title memory");
    const auto region = reinterpret_cast<uintptr_t>(info.BaseAddress);
    if (address < region || info.RegionSize < length || address - region > info.RegionSize - length)
        throw std::runtime_error("code prefix crosses a memory region");
}

void prefix(const VictoryControlsContext& context, const input::Hook& descriptor) {
    if (descriptor.prefix.empty() || descriptor.prefix.size() > 32)
        throw std::runtime_error("invalid code-prefix manifest");
    executable(context, descriptor.rva, (std::max)(size_t{32}, descriptor.prefix.size()));
    if (!readable(reinterpret_cast<const void*>(reinterpret_cast<uintptr_t>(context.game_base) + descriptor.rva),
                  descriptor.prefix.size())) throw std::runtime_error("code prefix is not readable");
    if (std::memcmp(reinterpret_cast<const void*>(reinterpret_cast<uintptr_t>(context.game_base) + descriptor.rva),
                    descriptor.prefix.data(), descriptor.prefix.size()) != 0)
        throw std::runtime_error("title code prefix mismatch or existing hook conflict");
}

void validate(const VictoryControlsContext& context, const std::vector<input::Hook>& hooks) {
    if (std::memcmp(context.original_hash, supported_build.data(), supported_build.size()) != 0)
        throw std::runtime_error("unsupported original executable BLAKE3");
    const auto base = reinterpret_cast<uintptr_t>(context.game_base);
    if (!base || context.game_size > std::numeric_limits<uintptr_t>::max() - base
        || context.game_size < input::data_end) throw std::runtime_error("invalid title image extent");
    if (hooks.empty() || hooks.size() > input::max_hook_count) throw std::runtime_error("invalid input hook manifest");
    std::set<size_t> targets;
    std::set<void**> originals;
    for (const auto& hook : hooks) {
        if (!hook.detour || !hook.original || *hook.original || hook.prefix.size() < 5
            || !targets.insert(hook.rva).second || !originals.insert(hook.original).second)
            throw std::runtime_error("duplicate, occupied, or invalid input hook");
        prefix(context, hook);
    }
    const auto helpers = input::native_prefixes();
    if (helpers.empty() || helpers.size() > 64) throw std::runtime_error("invalid native helper manifest");
    std::set<size_t> helper_rvas;
    for (const auto& helper : helpers) {
        if (helper.detour || helper.original || !helper_rvas.insert(helper.rva).second)
            throw std::runtime_error("invalid native helper manifest");
        prefix(context, helper);
    }
    for (const auto rva : input::native_calls()) {
        if (!helper_rvas.count(rva) && !targets.count(rva))
            throw std::runtime_error("native call has no verified hook or helper prefix");
    }
}

void pin_module() {
    HMODULE module = nullptr;
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            reinterpret_cast<LPCWSTR>(&VictoryControlsInitialize), &module))
        throw std::runtime_error("could not pin native-input callback code");
}

bool start_collector(std::string& error) noexcept {
    try { return raw::start(error); }
    catch (const std::exception& caught) { try { error = caught.what(); } catch (...) {} }
    catch (...) { try { error = "unexpected collector startup exception"; } catch (...) {} }
    return false;
}

bool start_control(std::string& error) noexcept {
    try { return control::start(error); }
    catch (const std::exception& caught) { try { error = caught.what(); } catch (...) {} }
    catch (...) { try { error = "unexpected control endpoint startup exception"; } catch (...) {} }
    return false;
}

bool stop_collector(std::string& error) noexcept {
    try { return raw::stop(error); }
    catch (const std::exception& caught) { try { error = caught.what(); } catch (...) {} }
    catch (...) { try { error = "unexpected collector stop exception"; } catch (...) {} }
    return false;
}

struct Prepared {
    struct Target { void* address; void** original; bool watchdog; };
    std::vector<Target> targets;
    bool initialized = false;
    bool retain_trampolines = false;

    ~Prepared() {
        if (retain_trampolines) return;
        for (const auto& target : targets) {
            MH_RemoveHook(target.address);
            *target.original = nullptr;
        }
        if (initialized) MH_Uninitialize();
    }

    void create(uintptr_t base, const std::vector<input::Hook>& hooks) {
        targets.reserve(hooks.size());
        const auto result = MH_Initialize();
        if (result != MH_OK) throw std::runtime_error("MinHook initialization conflict");
        initialized = true;
        for (const auto& hook : hooks) {
            auto* target = reinterpret_cast<void*>(base + hook.rva);
            if (MH_CreateHook(target, hook.detour, hook.original) != MH_OK)
                throw std::runtime_error("creating an input trampoline failed");
            targets.push_back({target, hook.original, hook.rva == watchdog_rva});
        }
    }

    void enable(Runtime& state) {
        // MinHook can relocate suspended IPs into trampolines before a patch
        // succeeds, so an enable attempt makes their lifetime process-wide.
        retain_trampolines = true;
        state.trampolines_retained = true;
        for (const auto& target : targets) {
            const auto result = MH_EnableHook(target.address);
            if (result == MH_OK || result == MH_ERROR_ENABLED) {
                state.callbacks_enabled = true;
                ++state.hooks_enabled;
                if (target.watchdog) state.watchdog_hook_enabled = true;
            }
            if (result != MH_OK)
                throw std::runtime_error("enabling input hooks failed; callback code retained");
        }
    }
};

void publish_enabled(Runtime& state, bool enabled) {
    const auto previous = std::atomic_load_explicit(&state.snapshot, std::memory_order_acquire);
    if (previous->settings.enabled == enabled) return;
    auto settings = previous->settings;
    settings.enabled = enabled;
    std::string error;
    if (!validate_settings(settings, error)) throw std::invalid_argument(error);
    auto next = std::make_shared<const Snapshot>(Snapshot{settings, previous->generation + 1});
    std::atomic_store_explicit(&state.snapshot, std::move(next), std::memory_order_release);
}

void disable(Runtime& state) {
    publish_enabled(state, false);
    raw::set_enabled(false);
    if (!state.disable_issued) {
        input::request_disable();
        state.disable_issued = true;
    }
}

int32_t initialize(const VictoryControlsContext* source) {
    std::lock_guard<std::mutex> lock(state_mutex);
    if (runtime.load(std::memory_order_acquire)) {
        last_message = "already initialized; this module has process lifetime";
        return NATIVE_INPUT_ALREADY_INITIALIZED;
    }
    VictoryControlsContext context{};
    try { context = context_copy(source); }
    catch (const std::exception& error) { last_message = error.what(); return NATIVE_INPUT_INVALID_CONTEXT; }
    std::vector<input::Hook> hooks;
    char watchdog_setting[2]{};
    watchdog_disable_requested = GetEnvironmentVariableA("VICTORY_NATIVE_INPUT_DISABLE_WATCHDOG",
        watchdog_setting, sizeof(watchdog_setting)) == 1 && watchdog_setting[0] == '1';
    try {
        hooks = input::hooks();
        if (watchdog_disable_requested) hooks.push_back(watchdog_hook());
        validate(context, hooks);
    }
    catch (const std::exception& error) { last_message = error.what(); return NATIVE_INPUT_UNSUPPORTED_IMAGE; }

    auto allocation = std::make_unique<Runtime>();
    pin_module();
    auto* state = allocation.release();
    runtime.store(state, std::memory_order_release);
    std::string raw_error;
    if (!start_collector(raw_error)) {
        std::string stop_error;
        state->collector_stopped = stop_collector(stop_error);
        last_message = "raw input startup failed: " + raw_error;
        if (!state->collector_stopped) last_message += "; cleanup pending: " + stop_error;
        return NATIVE_INPUT_RAW_FAILURE;
    }
    raw::set_enabled(false);
    Prepared prepared;
    try {
        prepared.create(reinterpret_cast<uintptr_t>(context.game_base), hooks);
        state->hooks_prepared = prepared.targets.size();
        input::initialize(reinterpret_cast<uintptr_t>(context.game_base));
    } catch (const std::exception& error) {
        std::string stop_error;
        state->collector_stopped = stop_collector(stop_error);
        last_message = std::string("input preparation failed: ") + error.what();
        if (!state->collector_stopped) last_message += "; collector cleanup pending: " + stop_error;
        return NATIVE_INPUT_HOOK_FAILURE;
    }
    auto* published = state;
    try { prepared.enable(*published); }
    catch (const std::exception& error) {
        if (published->callbacks_enabled) {
            published->phase = Phase::shutdown_pending;
            disable(*published);
            last_message = std::string(error.what()) + "; shutdown requires an owned-input drain";
        } else {
            published->phase = Phase::failed;
            raw::set_enabled(false);
            std::string stop_error;
            published->collector_stopped = stop_collector(stop_error);
            last_message = std::string(error.what()) + "; no input callbacks enabled; no game drain required";
            if (!published->collector_stopped) last_message += "; collector cleanup pending: " + stop_error;
        }
        return NATIVE_INPUT_HOOK_FAILURE;
    }
    std::string control_error;
    if (!start_control(control_error)) {
        // Initialization precedes title code and policy has never been enabled.
        // No owned native input exists to drain; retain hooks and stop collection.
        published->phase = Phase::failed;
        raw::set_enabled(false);
        std::string stop_error;
        published->collector_stopped = stop_collector(stop_error);
        last_message = "control endpoint startup failed: " + control_error;
        if (!published->collector_stopped) last_message += "; collector cleanup pending: " + stop_error;
        return NATIVE_INPUT_CONTROL_FAILURE;
    }
    published->control_ready = true;
    last_message = "initialized disabled; control endpoint ready; input hooks resident; no graphics hooks installed";
    published->initialization_succeeded = true;
    published->phase = Phase::ready;

    // Enabling before title startup lets the title's first mapping build carry
    // the keyboard/mouse rows, including mappings it never rebuilds later.
    char start_enabled[2]{};
    const bool turned_off = GetEnvironmentVariableA("VICTORY_NATIVE_INPUT_ENABLE", start_enabled, sizeof(start_enabled)) == 1
        && start_enabled[0] == '0';
    if (!turned_off) {
        publish_enabled(*published, true);
        raw::set_enabled(true);
        last_message = "initialized enabled (VICTORY_NATIVE_INPUT_ENABLE=0 turns it off); control endpoint ready; input hooks resident";
    }
    return NATIVE_INPUT_OK;
}

int32_t set_enabled(int32_t requested) {
    if (requested != 0 && requested != 1) return NATIVE_INPUT_INVALID_SETTING;
    std::lock_guard<std::mutex> lock(state_mutex);
    auto* state = runtime.load(std::memory_order_acquire);
    if (!state || state->phase != Phase::ready) return NATIVE_INPUT_NOT_READY;
    if (requested) {
        if (state->disable_issued && !input::drained()) {
            last_message = "enable refused while the preceding disable drain is pending";
            return NATIVE_INPUT_DRAIN_PENDING;
        }
        publish_enabled(*state, true);
        raw::set_enabled(true);
        state->disable_issued = false;
        last_message = "enable requested; game consumption remains observable separately";
        return NATIVE_INPUT_OK;
    }
    disable(*state);
    const bool done = input::drained();
    last_message = done ? "disabled; game-thread owned-input drain acknowledged"
                        : "disabled requested; waiting for game-thread owned-input drain";
    return done ? NATIVE_INPUT_OK : NATIVE_INPUT_PENDING;
}

int32_t shutdown() {
    std::lock_guard<std::mutex> lock(state_mutex);
    auto* state = runtime.load(std::memory_order_acquire);
    if (!state) return NATIVE_INPUT_NOT_READY;
    if (state->phase == Phase::stopped) return NATIVE_INPUT_OK;
    state->phase = Phase::shutdown_pending;
    if (state->callbacks_enabled) {
        disable(*state);
        if (!input::drained() || in_input_callback()) {
            last_message = "shutdown pending; operator retry required after game-thread drain";
            return NATIVE_INPUT_PENDING;
        }
    } else if (in_input_callback()) {
        last_message = "shutdown pending; collector stop must run outside input callbacks";
        return NATIVE_INPUT_PENDING;
    }
    if (!state->collector_stopped) {
        std::string error;
        if (!stop_collector(error)) {
            last_message = "collector stop pending or failed: " + error;
            return NATIVE_INPUT_RAW_FAILURE;
        }
        state->collector_stopped = true;
    }
    state->phase = Phase::stopped;
    last_message = "stopped; collector cleanup complete; callback code remains pinned";
    if (state->callbacks_enabled) last_message += "; owned-input drain acknowledged";
    return NATIVE_INPUT_OK;
}

std::string status_text() {
    Phase phase = Phase::failed;
    bool resident = false, initialized = false, retained = false, callbacks = false, stop_done = false, requested = false;
    bool control_ready = false, watchdog_enabled = false, watchdog_requested = false;
    size_t hooks_prepared = 0, hooks_enabled = 0;
    std::string message;
    std::shared_ptr<const Snapshot> snapshot;
    {
        std::lock_guard<std::mutex> lock(state_mutex);
        message = last_message;
        watchdog_requested = watchdog_disable_requested;
        if (auto* state = runtime.load(std::memory_order_acquire)) {
            resident = true;
            initialized = state->initialization_succeeded;
            control_ready = state->control_ready;
            watchdog_enabled = state->watchdog_hook_enabled;
            phase = state->phase;
            retained = state->trampolines_retained;
            callbacks = state->callbacks_enabled;
            stop_done = state->collector_stopped;
            requested = state->disable_issued;
            hooks_prepared = state->hooks_prepared;
            hooks_enabled = state->hooks_enabled;
            snapshot = std::atomic_load_explicit(&state->snapshot, std::memory_order_acquire);
        }
    }
    std::ostringstream text;
    text << std::boolalpha << "native_input implementation=cpp input_only=" << !watchdog_enabled << " initialized=" << initialized
         << " resident_state=" << resident << " phase=" << (resident ? phase_name(phase) : "uninitialized")
         << " hooks_resident=" << retained << " callbacks_enabled=" << callbacks
         << " control_ready=" << control_ready << " collector_stopped=" << stop_done
         << " hooks_prepared=" << hooks_prepared << " hooks_enabled=" << hooks_enabled
         << " disable_requested=" << requested
         << " watchdog_disable_requested=" << watchdog_requested
         << " watchdog_hook_enabled=" << watchdog_enabled
         << " watchdog_threads_bypassed=" << watchdog_threads_bypassed.load(std::memory_order_relaxed);
    if (snapshot) text << " generation=" << snapshot->generation << " enabled=" << snapshot->settings.enabled
        << " prepared=" << snapshot->settings.input.native_mouse
        << " automatic_source=" << snapshot->settings.input.automatic_source
        << " sensitivity=" << snapshot->settings.input.sensitivity << " invert_y=" << snapshot->settings.input.invert_y;
    text << "\nstatus=" << message << '\n' << input::status() << '\n' << raw::status();
    return text.str();
}

size_t copy_status(uint8_t* output, size_t capacity) {
    const auto text = status_text();
    if (output && capacity) {
        size_t count = (std::min)(text.size(), capacity - 1);
        while (count && (static_cast<unsigned char>(text[count]) & 0xc0) == 0x80) --count;
        std::memcpy(output, text.data(), count);
        output[count] = 0;
    }
    return text.size() + 1;
}
}

std::shared_ptr<const Snapshot> current_settings() {
    auto* state = runtime.load(std::memory_order_acquire);
    return state ? std::atomic_load_explicit(&state->snapshot, std::memory_order_acquire) : nullptr;
}

InputCallbackScope::InputCallbackScope() noexcept { ++callback_depth; }
InputCallbackScope::~InputCallbackScope() noexcept { --callback_depth; }
bool in_input_callback() noexcept { return callback_depth != 0; }
}

extern "C" NATIVE_INPUT_API int32_t VictoryControlsInitialize(const VictoryControlsContext* context) {
    try { return controls::initialize(context); }
    catch (const std::exception& error) { controls::report_exception("initialization failed: ", error.what()); }
    catch (...) { controls::report_exception("initialization failed: ", "unexpected exception"); }
    return NATIVE_INPUT_HOOK_FAILURE;
}

extern "C" NATIVE_INPUT_API int32_t NativeInputSetEnabled(int32_t enabled) {
    try { return controls::set_enabled(enabled); }
    catch (const std::exception& error) { controls::report_exception("configuration rejected: ", error.what()); }
    catch (...) { controls::report_exception("configuration rejected: ", "unexpected exception"); }
    return NATIVE_INPUT_INVALID_SETTING;
}

extern "C" NATIVE_INPUT_API int32_t NativeInputShutdown() {
    try { return controls::shutdown(); }
    catch (const std::exception& error) { controls::report_exception("shutdown failed: ", error.what()); }
    catch (...) { controls::report_exception("shutdown failed: ", "unexpected exception"); }
    return NATIVE_INPUT_RAW_FAILURE;
}

extern "C" NATIVE_INPUT_API size_t NativeInputGetStatus(uint8_t* output, size_t capacity) {
    try { return controls::copy_status(output, capacity); }
    catch (...) { if (output && capacity) output[0] = 0; return 1; }
}

extern "C" NATIVE_INPUT_API size_t VictoryControlsGetStatus(uint8_t* output, size_t capacity) {
    return NativeInputGetStatus(output, capacity);
}
