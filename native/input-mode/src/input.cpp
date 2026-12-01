// SPDX-License-Identifier: GPL-3.0-or-later
#if defined(VICTORY_INPUT_TEST) && defined(NDEBUG)
#undef NDEBUG
#endif

#include "input.h"
#include "raw_input.h"
#include "runtime.h"
#include "kbm_layout.h"

#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <intrin.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <cstring>
#include <memory>
#include <mutex>
#include <optional>
#include <sstream>
#include <thread>

namespace controls::input {
namespace {
uintptr_t base_address = 0;
void* original_dispatch = nullptr;
void* original_query = nullptr;
void* original_getter = nullptr;
void* original_scalar = nullptr;
void* original_frame = nullptr;
void* original_button = nullptr;
void* original_mapper = nullptr;
void* original_activity = nullptr;
void* original_binding_context = nullptr;
void* original_binding_eligible = nullptr;
void* original_binding_associate = nullptr;
void* original_binding_select = nullptr;
void* original_profile_apply = nullptr;
void* original_movie_factory = nullptr;
void* original_ui_event = nullptr;
void* original_advance = nullptr;
void* original_notify_mouse = nullptr;
void* original_state6_callback = nullptr;
void* original_movie_input_drain = nullptr;
void* original_avm_input_event = nullptr;
void* original_as3_event_dispatch = nullptr;
void* original_kbm_query = nullptr;
void* original_physical_ids = nullptr;
void* original_mark_element = nullptr;
void* original_create_bindings = nullptr;
bool movie_motion_test = false;
bool diagnostics_enabled = false;

bool startup_flag(const char* name) {
    char value[2]{};
    return GetEnvironmentVariableA(name, value, sizeof(value)) == 1 && value[0] == '1';
}
#ifdef VICTORY_INPUT_TEST
std::atomic<uint64_t> test_span_checks{0};
#endif
std::atomic<bool> movie_motion_in_flight{false}, movie_motion_fault{false};
std::atomic<uint64_t> movie_motion_sent{0}, movie_motion_consumed{0}, movie_motion_moved{0}, movie_motion_restored{0};
std::atomic<uint64_t> movie_motion_class_initialized{0}, movie_motion_class_unavailable{0}, movie_motion_event_skipped{0};
std::atomic<uint64_t> movie_motion_class_released{0};
std::atomic<uint64_t> movie_motion_routes{0}, movie_motion_move_routes{0}, movie_motion_registered_routes{0};
std::atomic<uint64_t> movie_motion_registrations{0}, movie_motion_empty_routes{0}, movie_motion_invalid_routes{0};
void* original_wrapper_update = nullptr;
std::atomic<uint64_t> native_activity_revision{0};
std::recursive_mutex update_gate;
std::atomic<bool> native_work{false};
std::atomic<uint64_t> disable_requested{0}, disable_applied{0};
std::atomic<uint32_t> overridden_mouse{0};
std::atomic<unsigned> observed_device_index{255};
std::atomic<uint64_t> keyboard_down{0}, keyboard_up{0}, queued_keyboard_down{0}, queued_keyboard_up{0};
std::atomic<uint64_t> mouse_resets{0};
std::atomic<uint64_t> queued_mouse_down{0}, queued_mouse_up{0}, queued_mouse_axis_nonzero{0}, queued_mouse_axis_zero{0};
std::atomic<uint64_t> queued_cursor_nonzero{0}, queued_cursor_zero{0};
std::array<std::atomic<uint64_t>, 2> mouse_nonzero{}, mouse_zero{};
std::array<std::atomic<bool>, 255> physical_keys{};
constexpr std::array<uint32_t, 13> mouse_ids = {0x1000,0x1001,0x1002,0x1003,0x1004,
    0x1008,0x1009,0x100a,0x100b,0x2000,0x2001,0x2002,0x2003};
std::atomic<uint64_t> updates{0}, queries{0}, substitutions{0}, button_events{0}, scheme_frames{0}, scheme_changes{0};
std::atomic<unsigned> source_index{255};
std::atomic<uint32_t> last_scheme_token{0xffffffffu};
std::atomic<uint64_t> query_total{0}, query_outside{0}, query_mouse{0}, query_mouse_outside{0};
std::atomic<uint64_t> getter_total{0}, getter_outside{0}, getter_mouse{0}, getter_mouse_outside{0}, getter_caller_overflow{0};
static_assert(std::atomic<uint64_t>::is_always_lock_free);
struct GetterCaller {
    std::atomic<uint64_t> key{0};
    std::atomic<uint64_t> count{0};
};
std::array<GetterCaller, 8> getter_callers{};

bool mouse_group(uint32_t id) {
    const auto group = id & 0xf000u;
    return group == 0x1000u || group == 0x2000u;
}

void observe_getter_caller(uint32_t id, uintptr_t caller) {
    const auto rva = caller >= base_address && caller - base_address <= 0xffffffffu
        ? static_cast<uint32_t>(caller - base_address) : 0xffffffffu;
    const auto key = (static_cast<uint64_t>(rva) << 32) | id;
    for (auto& slot : getter_callers) {
        auto existing = slot.key.load(std::memory_order_relaxed);
        if (existing == 0 && slot.key.compare_exchange_strong(existing, key, std::memory_order_relaxed)) {
            slot.count.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (existing == key) {
            slot.count.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
    getter_caller_overflow.fetch_add(1, std::memory_order_relaxed);
}

// The LOOK and CURSOR bindings carry mouse-axis rows (0x100A/0x100B), so the
// substituted scalar is the action value. It is normalised as PC
// IOMS_MOUSE_SCALEDAXIS does: counts times LEGACY_AXIS_SCALE (1/127). Y is
// negated to the stick convention, where up is positive.
constexpr float mouse_axis_counts = 127.0f;

struct Sample {
    bool active = false;
    uint64_t generation = 0;
    raw::MouseFrame mouse{};
    float x = 0, y = 0;
    std::array<float, 2> cursor{};

    std::optional<float> value(uint32_t id) const {
        if (id >= 0x1000 && id <= 0x1004) return (mouse.buttons & (1u << (id - 0x1000))) ? 1.0f : 0.0f;
        switch (id) {
        case 0x1008: return static_cast<float>(std::max<int64_t>(0, mouse.wheel_y)) / 120.0f;
        case 0x1009: return static_cast<float>(std::min<int64_t>(0, mouse.wheel_y)) / 120.0f;
        case 0x100a: return x;
        case 0x100b: return y;
        case 0x2000: return cursor[0];
        case 0x2001: return cursor[1];
        case 0x2002: return (mouse.buttons & 1) ? 1.0f : 0.0f;
        case 0x2003: return mouse.focused ? 1.0f : 0.0f;
        default: return {};
        }
    }

    std::optional<uint32_t> edges(uint32_t id) const {
        uint32_t mask = 0;
        if (id >= 0x1000 && id <= 0x1004) mask = 1u << (id - 0x1000);
        else if (id == 0x2002) mask = 1;
        else return {};
        return ((mouse.pressed & mask) ? 4u : 0u) | ((mouse.released & mask) ? 8u : 0u);
    }
};

std::mutex sample_mutex;
Sample latest_sample;
struct DispatchState {
    void* device = nullptr;
    Sample sample;
    unsigned substitutions = 0;
};
thread_local DispatchState* dispatching = nullptr;

struct Bridge {
    unsigned index = 255;
    bool owned = false;
    bool attached = false;
    unsigned generation = 256;
};
std::mutex bridge_mutex;
Bridge bridge;
// The manager's constructor generation invalidates an existing attachment.
// Configuration transitions, rather than every scalar query, trigger native work.
std::atomic<unsigned> bridge_stamp{0xffffffffu};

#ifdef VICTORY_INPUT_TEST
void* (*test_native)(size_t) = nullptr;
void* (*test_data)(size_t) = nullptr;
void (*test_after_policy_snapshot)() = nullptr;
#endif

void* data(size_t rva) {
#ifdef VICTORY_INPUT_TEST
    if (test_data) return test_data(rva);
#endif
    return reinterpret_cast<void*>(base_address + rva);
}

template<class Fn> Fn native(size_t rva) {
#ifdef VICTORY_INPUT_TEST
    if (test_native) return reinterpret_cast<Fn>(test_native(rva));
#endif
    return reinterpret_cast<Fn>(base_address + rva);
}

struct SourceOverride {
    uint32_t previous = 0xffffffffu;
    uint32_t selected = 0xffffffffu;
    bool owned = false;
    uint64_t activity_revision = 0;
};
SourceOverride source_override;
std::atomic<bool> force_waiting_unset{false}, source_restore_pending{false};

// victory.exe's VictoryInputSourceQuery, version 1.
struct HostSource {
    uint32_t size = sizeof(HostSource), version = 1, kind = 0, physical = 0;
    uint64_t revision = 0, activity = 0;
};
static_assert(sizeof(HostSource) == 32);
constexpr uint32_t host_source_pad = 1, host_source_kbm = 2;
using HostSourceQuery = int32_t(*)(HostSource*);
HostSourceQuery host_source_query = nullptr;
using HostKeyboardPad = int32_t(*)(int32_t);
HostKeyboardPad host_keyboard_pad = nullptr;
std::atomic<uint32_t> host_kind{0}, last_pad_device{0xffu}, active_device_seen{0xffu};
std::atomic<uint64_t> host_revision{0}, source_publications{0};
std::atomic<uint64_t> kbm_queries{0}, kbm_query_true{0};

// Root+0x3810 is the active device. The title sets it only when the active
// player changes (142232BB0); the prompt scheme (142233DD0), device settings
// (141CFC650) and UI device token (145935350) follow it. The caller holds the
// root lock. Listener registration stays with its owners.
constexpr size_t active_device_offset = 0x3810;
void apply_device(uint8_t* root, uint8_t device) {

    root[active_device_offset] = device;
    active_device_seen.store(device, std::memory_order_relaxed);
    native<void(*)(void*)>(0x1cfc650)(root);
    native<uintptr_t(*)()>(0x5935350)();
}

std::optional<HostSource> host_source() {
    if (!host_source_query) return {};
    HostSource source;
    if (host_source_query(&source) != 0) return {};
    host_kind.store(source.kind, std::memory_order_relaxed);
    host_revision.store(source.revision, std::memory_order_relaxed);
    return source;
}

void mark_mouse(uint32_t id) {
    const auto found = std::find(mouse_ids.begin(), mouse_ids.end(), id);
    if (found != mouse_ids.end()) overridden_mouse.fetch_or(1u << (found - mouse_ids.begin()), std::memory_order_relaxed);
}

bool enabled_now() {
    const auto snapshot = current_settings();
    return snapshot && snapshot->settings.enabled && snapshot->settings.input.native_mouse;
}

std::atomic<bool> bindings_active{false}, native_keys_active{false};
bool keyboard_aliases_enabled();
std::atomic<uint64_t> binding_context_nonzero{0};
bool keyboard_bindings_enabled();
bool restore_items();
bool restore_look_rows();
bool native_look_enabled();
std::atomic<bool> look_active{false};
constexpr size_t title_alloc_rva = 0x4d9c140;
void queue_rebuilds();

bool automatic_source_enabled() {
    const auto snapshot = current_settings();
    return !movie_motion_test && snapshot && snapshot->settings.enabled && snapshot->settings.input.automatic_source;
}

bool sample_enabled(const Sample& sample) {
    const auto snapshot = current_settings();
    return sample.active && snapshot && snapshot->settings.enabled && snapshot->settings.input.native_mouse
        && snapshot->generation == sample.generation;
}

struct NativeGuard {
    void* mutex;
    explicit NativeGuard(void* address) : mutex(address) {
        native<intptr_t(*)(void*)>(0x4b40)(mutex);
    }
    ~NativeGuard() { native<intptr_t(*)(void*)>(0x4d9dab0)(mutex); }
};

// The menus read frontend actions bound to pad buttons only and have no pointer
// handlers, so mouse buttons and the wheel drive those actions directly through
// the title's SET_CONTROL_VALUE_NEXT_FRAME path (144BE3840) on the root control.
// The look entries are read for observation only.
struct InjectedAction { uint32_t hash; const char* name; };
constexpr InjectedAction injected_actions[] = {
    {0xc7b5340a, "accept"}, {0x156f7119, "cancel"}, {0x6319db71, "up"}, {0x05ca7c52, "down"},
    {0xa987235f, "look_lr"}, {0xd2047988, "look_ud"},
};
constexpr size_t action_accept = 0, action_cancel = 1, action_up = 2, action_look_lr = 4, action_look_ud = 5;
std::atomic<uint32_t> menu_buttons{0};
std::array<std::atomic<uint32_t>, 2> menu_wheel_pending{};
std::array<std::atomic<uint64_t>, std::size(injected_actions)> action_injections{};
std::array<std::atomic<uint32_t>, std::size(injected_actions)> action_flags{};
std::array<std::atomic<uint32_t>, 2> look_peak_milli{};
bool menu_wheel_pulse = false;

struct ActionId { uint16_t id; uint8_t device, pad; };

uint8_t* action_state(uint8_t* mapper, size_t action, ActionId& id) {

    id = {};
    native<void(*)(void*, ActionId*, uint32_t)>(0x0b1b050)(mapper, &id, injected_actions[action].hash);
    if (id.id == 0) return nullptr;

    const auto table = *reinterpret_cast<uint8_t**>(mapper + 72);
    const auto state = native<uint8_t*(*)(void*, uint8_t, uint16_t, uint8_t)>(0x501bdd0)(table, mapper[10117], id.id, id.device);
    action_flags[action].store(state ? 0x100u | state[344] : 0u, std::memory_order_relaxed);
    return state;
}

float action_normal(uint8_t* mapper, size_t action) {

    ActionId id;
    const auto state = action_state(mapper, action, id);
    if (!state) return 0.0f;

    const auto component = native<void*(*)(void*)>(0x501bc50)(state);
    const auto frame = *static_cast<volatile uint32_t*>(data(0xa9b3f50));
    return native<float(*)(void*, uint32_t)>(0x501bc80)(component, frame);
}

void set_next_frame(uint8_t* mapper, size_t action, float value) {

    ActionId id;
    const auto state = action_state(mapper, action, id);
    if (!state || (state[344] & 2) == 0) return;

    native<intptr_t(*)(void*, ActionId*, float)>(0x41cc420)(mapper, &id, value);
    action_injections[action].fetch_add(1, std::memory_order_relaxed);
}

void observe_look(uint8_t* mapper, size_t action, size_t slot) {

    const auto milli = static_cast<uint32_t>(std::fabs(action_normal(mapper, action)) * 1000.0f);
    auto peak = look_peak_milli[slot].load(std::memory_order_relaxed);
    while (milli > peak && !look_peak_milli[slot].compare_exchange_weak(peak, milli, std::memory_order_relaxed)) {}
}

void capture_look_components(uint8_t* mapper);

void inject_actions() {

    auto mapper = static_cast<uint8_t*>(data(0xab778d0)) + 0x2c0;
    observe_look(mapper, action_look_lr, 0);
    observe_look(mapper, action_look_ud, 1);
    capture_look_components(mapper);

    const auto buttons = menu_buttons.load(std::memory_order_acquire);
    if (buttons & 1u) set_next_frame(mapper, action_accept, 1.0f);
    if (buttons & 2u) set_next_frame(mapper, action_cancel, 1.0f);

    // One wheel notch is one press: a pulsed frame, then a released frame.
    if (menu_wheel_pulse) { menu_wheel_pulse = false; return; }
    for (size_t i = 0; i < menu_wheel_pending.size(); ++i) {
        auto pending = menu_wheel_pending[i].load(std::memory_order_acquire);
        while (pending && !menu_wheel_pending[i].compare_exchange_weak(pending, pending - 1, std::memory_order_acq_rel)) {}
        if (!pending) continue;
        set_next_frame(mapper, action_up + i, 1.0f);
        menu_wheel_pulse = true;
        return;
    }
}

bool restore_source() {

    if (!source_override.owned) return true;
    auto root = static_cast<uint8_t*>(data(0xab778d0));
    NativeGuard lock(root + 616);
    if (root[active_device_offset] == source_override.selected)
        apply_device(root, static_cast<uint8_t>(source_override.previous));
    source_override = {};
    source_restore_pending.store(false, std::memory_order_release);
    return true;
}

bool contains(uint8_t* manager, unsigned index) {
    for (size_t i = 0; i < 8; ++i) {
        auto record = static_cast<uint8_t*>(data(0xab7a0c0 + i * 48));
        if (record[40] == index && *reinterpret_cast<uintptr_t*>(record) == reinterpret_cast<uintptr_t>(manager)
            && *reinterpret_cast<uintptr_t*>(record + 8) == base_address + 0x41c94d0) return true;
    }
    return false;
}

bool update_bridge(void* device, bool enabled, uint32_t reset_mask = 0) {
    auto manager = static_cast<uint8_t*>(data(0xab77b90));
    if (*reinterpret_cast<volatile uintptr_t*>(manager) != base_address + 0x65b4a10) return false;
    enabled = enabled && enabled_now();
    const auto generation = *reinterpret_cast<volatile uint8_t*>(manager + 0x2785);
    const unsigned stamp = generation | (enabled ? 0x100u : 0u);
    if (reset_mask == 0 && bridge_stamp.load(std::memory_order_acquire) == stamp) return true;
    std::lock_guard<std::mutex> state_guard(bridge_mutex);
    if (bridge.generation != generation) {
        bridge = {};
        bridge.generation = generation;
    }
    unsigned index = native<uint8_t(*)(void*)>(0x54579f0)(device);
    if (index > 31) return false;
    observed_device_index.store(index, std::memory_order_release);
    NativeGuard lock(manager + 8);
    if (bridge.index != index) {
        if (bridge.owned && contains(manager, bridge.index)) native<void(*)(uint32_t)>(0x41c9760)(bridge.index);
        bridge.owned = false;
    }
    bool present = contains(manager, index);
    if (enabled && !present) {
        native<void(*)(uint32_t)>(0x41c9310)(index);
        bridge.owned = contains(manager, index);
    } else if (!enabled && present && bridge.owned && bridge.index == index) {
        native<void(*)(uint32_t)>(0x41c9760)(index);
        bridge.owned = false;
    } else if (!enabled && present && reset_mask != 0) {
        for (unsigned bit = 0; bit < mouse_ids.size(); ++bit) {
            if ((reset_mask & (1u << bit)) != 0) {
                native<intptr_t(*)(uint32_t)>(0x41c9910)(index | (mouse_ids[bit] << 8));
                mouse_resets.fetch_add(1, std::memory_order_relaxed);
            }
        }
    }
    bridge.index = index;
    bridge.attached = contains(manager, index);
    if (!bridge.attached) bridge.owned = false;
    source_index.store(bridge.attached ? index : 255u, std::memory_order_release);
    bridge_stamp.store(stamp, std::memory_order_release);
    return true;
}

void complete_disable(void* device) {
    if (enabled_now()) return;
    const auto requested = disable_requested.load(std::memory_order_acquire);
    if (!native_work.load(std::memory_order_acquire)) {
        disable_applied.store(requested, std::memory_order_release);
        return;
    }
    Sample previous;
    {
        std::lock_guard<std::mutex> lock(sample_mutex);
        previous = latest_sample;
        latest_sample = {};
    }
    const auto publish = native<intptr_t(*)(void*, uint32_t, uint8_t)>(0x43a1890);
    for (unsigned bit = 0; bit < 5; ++bit) {
        if ((previous.mouse.buttons & (1u << bit)) != 0) publish(device, 0x1000 + bit, 0);
    }
    const auto mask = overridden_mouse.exchange(0, std::memory_order_acq_rel);
    bridge_stamp.store(0xffffffffu, std::memory_order_release);
    if (!update_bridge(device, false, mask)) {
        overridden_mouse.fetch_or(mask, std::memory_order_relaxed);
        return;
    }
    {
        std::lock_guard<std::mutex> lock(bridge_mutex);
        if (bridge.owned) return;
    }
    if (!restore_source()) return;
    if (native_keys_active.load(std::memory_order_acquire)) {
        if (host_keyboard_pad) host_keyboard_pad(1);
        native_keys_active.store(false, std::memory_order_release);
    }
    if (bindings_active.load(std::memory_order_acquire)) {
        restore_items();
        if (binding_context_nonzero.load(std::memory_order_acquire) != 0) queue_rebuilds();
        bindings_active.store(false, std::memory_order_release);
    }
    if (look_active.load(std::memory_order_acquire)) {
        const bool rows = restore_look_rows(), items = restore_items();
        if ((rows || items) && binding_context_nonzero.load(std::memory_order_acquire) != 0) queue_rebuilds();
    }
    look_active.store(false, std::memory_order_release);
    native_work.store(false, std::memory_order_release);
    disable_applied.store(requested, std::memory_order_release);
}

std::array<float, 2> cursor_position(bool focused) {
    if (!focused) return {};
    POINT point{};
    RECT rect{};
    const HWND window = GetForegroundWindow();
    if (window && GetCursorPos(&point) && ScreenToClient(window, &point) && GetClientRect(window, &rect)
        && rect.right > rect.left && rect.bottom > rect.top) {
        return {std::clamp(static_cast<float>(point.x) / static_cast<float>(rect.right - rect.left), 0.0f, 1.0f),
            std::clamp(static_cast<float>(point.y) / static_cast<float>(rect.bottom - rect.top), 0.0f, 1.0f)};
    }
    return {};
}

void dispatch(void* device) {
    InputCallbackScope callback;
    auto original = reinterpret_cast<void(*)(void*)>(original_dispatch);
    if (device != data(0x9ab1bc0)) { original(device); return; }
    std::lock_guard<std::recursive_mutex> update(update_gate);
    complete_disable(device);
    const auto snapshot = current_settings();
    // No keyboard/mouse values before the title's first mapping build: element
    // binding lists are not valid yet, and a changed value walks them.
    bool enabled = !movie_motion_test && snapshot && snapshot->settings.enabled && snapshot->settings.input.native_mouse
        && binding_context_nonzero.load(std::memory_order_acquire) != 0;
    if (enabled) native_work.store(true, std::memory_order_release);
#ifdef VICTORY_INPUT_TEST
    if (test_after_policy_snapshot) test_after_policy_snapshot();
#endif
    // The serialized frontend owns the collector gate. A stale dispatcher
    // snapshot must never reopen it after the operator has disabled input.
    Sample sample;
    sample.active = enabled;
    sample.generation = snapshot ? snapshot->generation : 0;
    sample.mouse = raw::frame();
    if (!enabled) sample.mouse = {};
    if (snapshot) {
        const float scale = snapshot->settings.input.sensitivity / mouse_axis_counts;
        sample.x = static_cast<float>(sample.mouse.dx) * scale;
        sample.y = static_cast<float>(sample.mouse.dy) * scale * (snapshot->settings.input.invert_y ? 1.0f : -1.0f);
    }
    sample.cursor = cursor_position(sample.mouse.focused);
    {
        std::lock_guard<std::mutex> lock(sample_mutex);
        sample.mouse.released |= latest_sample.mouse.buttons & ~sample.mouse.buttons;
        sample.mouse.pressed |= sample.mouse.buttons & ~latest_sample.mouse.buttons;
        latest_sample = sample;
    }
    DispatchState state{device, sample, 0};
    auto previous = dispatching;
    dispatching = &state;
    update_bridge(device, enabled);
    original(device);
    dispatching = previous;
    // Scalar callbacks reuse the stack snapshot: no mutex or atomic increment
    // for each of the six scalar publications.
    substitutions.fetch_add(state.substitutions, std::memory_order_relaxed);
    updates.fetch_add(1, std::memory_order_relaxed);
    if (!sample_enabled(sample)) {
        complete_disable(device);
        return;
    }
    const auto publish = native<void(*)(void*, uint32_t, uint8_t)>(0x43a1890);
    for (unsigned bit = 0; bit < 5; ++bit) {
        const unsigned mask = 1u << bit;
        const bool down = (sample.mouse.pressed & mask) != 0, up = (sample.mouse.released & mask) != 0;
        auto send = [&](bool pressed) {
            if (!sample_enabled(sample)) return;
            mark_mouse(0x1000 + bit);
            publish(device, 0x1000 + bit, static_cast<uint8_t>(pressed));
            button_events.fetch_add(1, std::memory_order_relaxed);
        };
        if (down && up) {
            const bool held = (sample.mouse.buttons & mask) != 0;
            send(!held); send(held);
        } else if (down) send(true);
        else if (up) send(false);
    }
    complete_disable(device);
}

float query(uint32_t id, uint32_t* flags) {
    InputCallbackScope callback;
    query_total.fetch_add(1, std::memory_order_relaxed);
    if (!dispatching) query_outside.fetch_add(1, std::memory_order_relaxed);
    if (mouse_group(id)) {
        query_mouse.fetch_add(1, std::memory_order_relaxed);
        if (!dispatching) query_mouse_outside.fetch_add(1, std::memory_order_relaxed);
    }
    // Only the dispatcher owns a synthetic sample. Standalone queries can run
    // under native locks on other threads, so they forward without acquiring
    // update_gate or reviving input after an acknowledged disable.
    if (dispatching && sample_enabled(dispatching->sample)) {
        const auto& sample = dispatching->sample;
        auto value = sample.value(id);
        if (value) {
            queries.fetch_add(1, std::memory_order_relaxed);
            mark_mouse(id);
            auto edges = sample.edges(id);
            if (flags && edges) *flags = (*flags & ~12u) | *edges;
            return *value;
        }
    }
    return reinterpret_cast<float(*)(uint32_t, uint32_t*)>(original_query)(id, flags);
}

float getter(void* device, uint32_t id, uint32_t* flags) {
    const auto caller = reinterpret_cast<uintptr_t>(_ReturnAddress());
    InputCallbackScope callback;
    getter_total.fetch_add(1, std::memory_order_relaxed);
    if (!dispatching) getter_outside.fetch_add(1, std::memory_order_relaxed);
    if (mouse_group(id)) {
        getter_mouse.fetch_add(1, std::memory_order_relaxed);
        if (!dispatching) getter_mouse_outside.fetch_add(1, std::memory_order_relaxed);
        observe_getter_caller(id, caller);
    }
    return reinterpret_cast<float(*)(void*, uint32_t, uint32_t*)>(original_getter)(device, id, flags);
}

void scalar(void* device, float* last, uint32_t id, uint32_t* flags, float value) {
    InputCallbackScope callback;
    if (dispatching && dispatching->device == device && sample_enabled(dispatching->sample)) {
        const auto replacement = dispatching->sample.value(id);
        if (replacement) {
            mark_mouse(id);
            value = *replacement;
            ++dispatching->substitutions;
            if (id == 0x100a || id == 0x100b) {
                (value != 0.0f ? mouse_nonzero : mouse_zero)[id - 0x100a].fetch_add(1, std::memory_order_relaxed);
            }
        }
    }
    reinterpret_cast<void(*)(void*, float*, uint32_t, uint32_t*, float)>(original_scalar)(device, last, id, flags, value);
}

intptr_t frame() {
    InputCallbackScope callback;
    const auto result = reinterpret_cast<intptr_t(*)()>(original_frame)();
    std::lock_guard<std::recursive_mutex> update(update_gate);
    scheme_frames.fetch_add(1, std::memory_order_relaxed);
    complete_disable(data(0x9ab1bc0));
    const auto snapshot = current_settings();
    auto index = source_index.load(std::memory_order_acquire);
    if (index <= 31) {
        // Dispatch owns attachment and revalidates a rebuilt manager. Frame
        // must not force with the old generation's registry index meanwhile.
        auto manager = static_cast<uint8_t*>(data(0xab77b90));
        std::lock_guard<std::mutex> state_guard(bridge_mutex);
        if (*reinterpret_cast<volatile uintptr_t*>(manager) != base_address + 0x65b4a10
            || bridge.generation != *reinterpret_cast<volatile uint8_t*>(manager + 0x2785)) index = 255;
    }
    // Native keys (aliases or extended bindings) replace the host's keyboard
    // stand-in pad, so one key press never also arrives as a pad press.
    const bool want_native_keys = (keyboard_bindings_enabled() || keyboard_aliases_enabled()) && index <= 31;
    if (want_native_keys != native_keys_active.load(std::memory_order_acquire)) {
        if (want_native_keys) native_work.store(true, std::memory_order_release);
        if (host_keyboard_pad) host_keyboard_pad(want_native_keys ? 0 : 1);
        native_keys_active.store(want_native_keys, std::memory_order_release);
    }
    const bool want_bindings = keyboard_bindings_enabled() && index <= 31;
    bool rebuild = false;
    if (want_bindings != bindings_active.load(std::memory_order_acquire)) {
        if (want_bindings) native_work.store(true, std::memory_order_release);
        else restore_items();
        rebuild = true;
        bindings_active.store(want_bindings, std::memory_order_release);
    }

    const bool want_look = native_look_enabled() && index <= 31;
    if (want_look != look_active.load(std::memory_order_acquire)) {
        if (!want_look) {
            restore_look_rows();
            if (!want_bindings) restore_items();
        }
        rebuild = true;
        look_active.store(want_look, std::memory_order_release);
    }

    // Before the title's first mapping build there is nothing to rebuild, and
    // a queued rebuild then races that build; the build itself runs the hook.
    if (rebuild && binding_context_nonzero.load(std::memory_order_acquire) != 0) queue_rebuilds();
    if (want_native_keys) inject_actions();
    if (snapshot && automatic_source_enabled() && index <= 31) {
        const auto host = host_source();
        auto root = static_cast<uint8_t*>(data(0xab778d0));
        NativeGuard lock(root + 616);
        const uint8_t current = root[active_device_offset];
        if (source_override.owned && current != source_override.selected) source_override = {};
        const auto pad_device = [index](uint32_t device) {
            return device <= 31 && device != index && native<bool(*)(uint8_t)>(0x52b36c0)(static_cast<uint8_t>(device));
        };
        if (pad_device(current)) last_pad_device.store(current, std::memory_order_relaxed);
        force_waiting_unset.store(current == 0xffu, std::memory_order_relaxed);

        // Only the host counts physical activity: scripted keys and the
        // keyboard stand-in pad never select a device here.
        uint32_t wanted = 0xffu;
        const auto pad = last_pad_device.load(std::memory_order_relaxed);
        if (host && current != 0xffu) {
            if (host->kind == host_source_kbm) wanted = index;
            else if (host->kind == host_source_pad && pad_device(pad)) wanted = pad;
        }
        if (wanted != 0xffu && wanted != current) {
            native_work.store(true, std::memory_order_release);
            const auto original = source_override.owned ? source_override.previous : current;
            apply_device(root, static_cast<uint8_t>(wanted));
            source_override = {};
            if (wanted != original) source_override = {original, wanted, true, 0};
            scheme_changes.fetch_add(1, std::memory_order_relaxed);
            source_publications.fetch_add(1, std::memory_order_relaxed);
        }
        active_device_seen.store(root[active_device_offset], std::memory_order_relaxed);
        last_scheme_token.store(*reinterpret_cast<uint32_t*>(root + 0x3844), std::memory_order_relaxed);
    }
    return result;
}

// IS_USING_KEYBOARD_AND_MOUSE writes its result through the slot pointer at
// context+8; the machine return value is lock-helper residue.
uintptr_t keyboard_mouse_query(void* context) {

    InputCallbackScope callback;
    const auto result = reinterpret_cast<uintptr_t(*)(void*)>(original_kbm_query)(context);
    if (!context) return result;

    // The decision and the write share the drain gate, so a disable cannot be
    // acknowledged between them.
    std::lock_guard<std::recursive_mutex> update(update_gate);
    if (!automatic_source_enabled()) return result;
    const auto host = host_source();
    auto slot = *reinterpret_cast<uint64_t**>(static_cast<uint8_t*>(context) + 8);
    if (!host || host->kind == 0 || !slot) return result;
    const bool kbm = host->kind == host_source_kbm;
    *slot = kbm ? 1 : 0;
    kbm_queries.fetch_add(1, std::memory_order_relaxed);
    if (kbm) kbm_query_true.fetch_add(1, std::memory_order_relaxed);
    return result;
}

intptr_t activity(void* root) {
    InputCallbackScope callback;
    const auto result = reinterpret_cast<intptr_t(*)(void*)>(original_activity)(root);
    if (root == data(0xab778d0)) native_activity_revision.fetch_add(1, std::memory_order_acq_rel);
    return result;
}

intptr_t button(void* device, uint32_t id, uint8_t pressed) {
    InputCallbackScope callback;
    if (device == data(0x9ab1bc0) && id < physical_keys.size()) {
        const auto down = pressed != 0;
        if (physical_keys[id].exchange(down, std::memory_order_relaxed) != down) {
            (down ? keyboard_down : keyboard_up).fetch_add(1, std::memory_order_relaxed);
        }
    }
    return reinterpret_cast<intptr_t(*)(void*, uint32_t, uint8_t)>(original_button)(device, id, pressed);
}

template<class T> T observed_field(const void* object, ptrdiff_t offset) {
    T value{};
    std::memcpy(&value, static_cast<const uint8_t*>(object) + offset, sizeof(value));
    return value;
}

// Both native callers hold the manager mutex. Only the two known collections
// are observed. Production builds forward the original profile argument; the
// isolated A/B build can opt into the bounded startup experiment below.
constexpr uint32_t profile_bucket_limit = 64, profile_hash_limit = 32;
struct ProfileCapture {
    bool valid = false, partial = false;
    uint32_t buckets = 0, scanned = 0, declared = 0, found = 0, kept = 0;
    std::array<uint32_t, profile_hash_limit> hashes{};
};
struct ProfileInventory {
    std::atomic<uint64_t> revision{0}, calls{0}, bad{0};
    std::atomic<uint32_t> requested{0}, effective{0}, selected{0}, buckets{0}, scanned{0}, declared{0}, found{0}, kept{0};
    std::atomic<bool> result{false}, valid{false}, partial{false};
    std::array<std::atomic<uint32_t>, profile_hash_limit> hashes{};
};
std::array<ProfileInventory, 2> profile_inventories{};
std::atomic<uint64_t> profile_unknown_collection{0};

#if defined(NATIVE_INPUT_PROFILE_AB_TEST) || defined(VICTORY_INPUT_TEST)
constexpr bool profile_ab_build = true;
#else
constexpr bool profile_ab_build = false;
#endif
constexpr uint32_t default_profile_hash = 0x0706c5c6;
std::atomic<uint32_t> profile_ab_target{0};
std::atomic<bool> profile_ab_armed{false}, profile_ab_invalid{false};
std::atomic<uint64_t> profile_ab_rejected{0}, profile_ab_forwarded{0}, profile_ab_overrides{0};

uint32_t parse_profile_ab(const char* value) {
    if (!value) return 0;
    if (std::strcmp(value, "f130222b") == 0 || std::strcmp(value, "0xf130222b") == 0) return 0xf130222b;
    if (std::strcmp(value, "c6b9f6e0") == 0 || std::strcmp(value, "0xc6b9f6e0") == 0) return 0xc6b9f6e0;
    return 0;
}

void configure_profile_ab(const char* value) {
    const auto target = profile_ab_build ? parse_profile_ab(value) : 0;
    profile_ab_target.store(target, std::memory_order_relaxed);
    profile_ab_invalid.store(profile_ab_build && value && value[0] && !target, std::memory_order_relaxed);
    profile_ab_armed.store(target != 0, std::memory_order_release);
}

void initialize_profile_ab() {
    // Read once, before hooks are enabled. Changing the environment later cannot
    // activate this experiment; ordinary builds never read the variable.
    if constexpr (!profile_ab_build) { configure_profile_ab(nullptr); return; }
    char value[32]{};
    const auto length = GetEnvironmentVariableA("VICTORY_NATIVE_INPUT_TEST_PROFILE", value, sizeof(value));
    configure_profile_ab(length >= sizeof(value) ? "invalid-overlong-value" : length ? value : nullptr);
}

uint32_t profile_ab_argument(int index, uint32_t requested, const ProfileCapture& capture) {
    if constexpr (!profile_ab_build) return requested;
    if (!profile_ab_armed.load(std::memory_order_acquire)) return requested;
    const auto target = profile_ab_target.load(std::memory_order_relaxed);
    if (index != 0 || requested != default_profile_hash) {
        profile_ab_forwarded.fetch_add(1, std::memory_order_relaxed);
        return requested;
    }
    // Use the local snapshot made under the native lock, never the independently
    // published status fields. Incomplete scans cannot authorize a change.
    bool has_default = false, has_target = false;
    if (capture.valid && !capture.partial && capture.scanned == capture.buckets
        && capture.found == capture.declared && capture.kept == capture.found
        && capture.kept <= capture.hashes.size()) {
        for (uint32_t i = 0; i < capture.kept; ++i) {
            has_default |= capture.hashes[i] == default_profile_hash;
            has_target |= capture.hashes[i] == target;
        }
    }
    if ((target != 0xf130222b && target != 0xc6b9f6e0) || !has_default || !has_target) {
        profile_ab_rejected.fetch_add(1, std::memory_order_relaxed);
        return requested;
    }
    profile_ab_overrides.fetch_add(1, std::memory_order_relaxed);
    return target;
}

bool readable_profile_span(const void* pointer, size_t bytes) {
#ifdef VICTORY_INPUT_TEST
    test_span_checks.fetch_add(1, std::memory_order_relaxed);
#endif
    auto cursor = reinterpret_cast<uintptr_t>(pointer);
    if (!cursor || bytes > UINTPTR_MAX - cursor) return false;
    const auto end = cursor + bytes;
    // Bound even pathological mappings split across many virtual regions.
    for (unsigned region = 0; cursor < end && region < 8; ++region) {
        MEMORY_BASIC_INFORMATION info{};
        if (!VirtualQuery(reinterpret_cast<const void*>(cursor), &info, sizeof(info))
            || info.State != MEM_COMMIT || (info.Protect & (PAGE_GUARD | PAGE_NOACCESS))) return false;
        const auto protection = info.Protect & 0xffu;
        if (protection != PAGE_READONLY && protection != PAGE_READWRITE && protection != PAGE_WRITECOPY
            && protection != PAGE_EXECUTE_READ && protection != PAGE_EXECUTE_READWRITE
            && protection != PAGE_EXECUTE_WRITECOPY) return false;
        const auto start = reinterpret_cast<uintptr_t>(info.BaseAddress);
        if (info.RegionSize > UINTPTR_MAX - start) return false;
        const auto next = start + info.RegionSize;
        if (next <= cursor) return false;
        cursor = next;
    }
    return cursor >= end;
}

std::atomic<uint32_t> movie_image_size{0};
std::atomic<uint64_t> movie_calls{0}, movie_null_objects{0}, movie_bad_objects{0};
std::atomic<uint64_t> movie_null_vptrs{0}, movie_bad_vptrs{0}, movie_null_slots{0}, movie_bad_slots{0};
std::atomic<uint64_t> movie_candidates{0}, movie_missing_bounds{0}, movie_external_vptrs{0}, movie_external_slots{0};
std::atomic<uint64_t> movie_pair_overflow{0};
std::array<GetterCaller, 8> movie_pairs{};

uint32_t read_movie_image_size(uintptr_t base) {
    if (!readable_profile_span(reinterpret_cast<const void*>(base), sizeof(IMAGE_DOS_HEADER))) return 0;
    const auto dos = observed_field<IMAGE_DOS_HEADER>(reinterpret_cast<const void*>(base), 0);
    if (dos.e_magic != IMAGE_DOS_SIGNATURE || dos.e_lfanew < static_cast<LONG>(sizeof(dos))
        || dos.e_lfanew > 0x100000 || static_cast<uintptr_t>(dos.e_lfanew) > UINTPTR_MAX - base) return 0;
    const auto address = base + static_cast<uintptr_t>(dos.e_lfanew);
    if (!readable_profile_span(reinterpret_cast<const void*>(address), sizeof(IMAGE_NT_HEADERS64))) return 0;
    const auto nt = observed_field<IMAGE_NT_HEADERS64>(reinterpret_cast<const void*>(address), 0);
    if (nt.Signature != IMAGE_NT_SIGNATURE || nt.OptionalHeader.Magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC
        || nt.FileHeader.SizeOfOptionalHeader < sizeof(IMAGE_OPTIONAL_HEADER64)
        || nt.OptionalHeader.SizeOfHeaders < static_cast<uint32_t>(dos.e_lfanew) + sizeof(nt)
        || nt.OptionalHeader.SizeOfImage < nt.OptionalHeader.SizeOfHeaders
        || nt.OptionalHeader.SizeOfImage > UINTPTR_MAX - base) return 0;
    return nt.OptionalHeader.SizeOfImage;
}

std::optional<uint32_t> movie_module_rva(uintptr_t address, size_t width) {
    const auto size = movie_image_size.load(std::memory_order_relaxed);
    if (!size || address < base_address) return {};
    const auto delta = address - base_address;
    if (delta >= size || width > size - delta) return {};
    return static_cast<uint32_t>(delta);
}

bool movie_executable_address(uintptr_t address) {
    MEMORY_BASIC_INFORMATION info{};
    if (!address || !VirtualQuery(reinterpret_cast<const void*>(address), &info, sizeof(info))
        || info.State != MEM_COMMIT || (info.Protect & (PAGE_GUARD | PAGE_NOACCESS))) return false;
    const auto protection = info.Protect & 0xffu;
    return protection == PAGE_EXECUTE || protection == PAGE_EXECUTE_READ
        || protection == PAGE_EXECUTE_READWRITE || protection == PAGE_EXECUTE_WRITECOPY;
}

void observe_movie_result(uintptr_t object) {
    movie_calls.fetch_add(1, std::memory_order_relaxed);
    if (!object) { movie_null_objects.fetch_add(1, std::memory_order_relaxed); return; }
    if ((object & 7u) || !readable_profile_span(reinterpret_cast<const void*>(object), sizeof(uintptr_t))) {
        movie_bad_objects.fetch_add(1, std::memory_order_relaxed); return;
    }
    const auto vptr = observed_field<uintptr_t>(reinterpret_cast<const void*>(object), 0);
    if (!vptr) { movie_null_vptrs.fetch_add(1, std::memory_order_relaxed); return; }
    constexpr size_t slot = 0x178, table_span = slot + sizeof(uintptr_t);
    if ((vptr & 7u) || !readable_profile_span(reinterpret_cast<const void*>(vptr), table_span)) {
        movie_bad_vptrs.fetch_add(1, std::memory_order_relaxed); return;
    }
    // Slot identity is unproven. Read its value without invoking it or retaining
    // either native pointer; only validated main-image RVAs reach the atomics.
    const auto candidate = observed_field<uintptr_t>(reinterpret_cast<const void*>(vptr), slot);
    if (!candidate) { movie_null_slots.fetch_add(1, std::memory_order_relaxed); return; }
    if (!movie_executable_address(candidate)) { movie_bad_slots.fetch_add(1, std::memory_order_relaxed); return; }
    movie_candidates.fetch_add(1, std::memory_order_relaxed);
    if (!movie_image_size.load(std::memory_order_relaxed)) {
        movie_missing_bounds.fetch_add(1, std::memory_order_relaxed); return;
    }
    const auto vptr_rva = movie_module_rva(vptr, table_span), candidate_rva = movie_module_rva(candidate, 1);
    if (!vptr_rva) movie_external_vptrs.fetch_add(1, std::memory_order_relaxed);
    if (!candidate_rva) movie_external_slots.fetch_add(1, std::memory_order_relaxed);
    if (!vptr_rva || !candidate_rva) return;
    // A complete table span excludes UINT32_MAX as its RVA, so +1 cannot wrap.
    const auto key = ((uint64_t{*vptr_rva} << 32) | *candidate_rva) + 1;
    for (auto& sample : movie_pairs) {
        auto existing = sample.key.load(std::memory_order_relaxed);
        if ((!existing && sample.key.compare_exchange_strong(existing, key, std::memory_order_relaxed)) || existing == key) {
            sample.count.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
    movie_pair_overflow.fetch_add(1, std::memory_order_relaxed);
}

uintptr_t movie_factory(void* definition, void* context, uint32_t init_flag, void* state, uintptr_t user_data) {
    InputCallbackScope callback;
    const auto result = reinterpret_cast<uintptr_t(*)(void*, void*, uint32_t, void*, uintptr_t)>(original_movie_factory)
        (definition, context, init_flag, state, user_data);
    if (diagnostics_enabled) observe_movie_result(result);
    return result;
}

struct UiEventType {
    std::atomic<uint64_t> key{0}, count{0}, zero{0}, nonzero{0};
    std::atomic<int64_t> last_result{0};
};
std::array<UiEventType, 8> ui_event_types{};
std::array<GetterCaller, 8> ui_event_callers{};
std::atomic<uint64_t> ui_event_calls{0}, ui_event_bad_movies{0}, ui_event_wrong_vptrs{0}, ui_event_bad_events{0};
std::atomic<uint64_t> ui_event_verified{0}, ui_event_zero{0}, ui_event_nonzero{0};
std::atomic<uint64_t> ui_event_main_image{0}, ui_event_unclassified{0}, ui_event_type_overflow{0}, ui_event_caller_overflow{0};

int64_t handle_ui_event(void* movie, const void* event) {
    InputCallbackScope callback;
    if (!diagnostics_enabled)
        return reinterpret_cast<int64_t(*)(void*, const void*)>(original_ui_event)(movie, event);
    const auto caller = reinterpret_cast<uintptr_t>(_ReturnAddress());
    const auto movie_readable = movie && !(reinterpret_cast<uintptr_t>(movie) & 7u)
        && readable_profile_span(movie, sizeof(uintptr_t));
    const auto movie_matches = movie_readable && base_address <= UINTPTR_MAX - 0x6636ac0
        && observed_field<uintptr_t>(movie, 0) == base_address + 0x6636ac0;
    // Only type:u32 at offset zero is proven. No other event fields are read.
    const auto event_readable = readable_profile_span(event, sizeof(uint32_t));
    const auto type = event_readable ? observed_field<uint32_t>(event, 0) : 0;
    const auto result = reinterpret_cast<int64_t(*)(void*, const void*)>(original_ui_event)(movie, event);
    ui_event_calls.fetch_add(1, std::memory_order_relaxed);
    (result == 0 ? ui_event_zero : ui_event_nonzero).fetch_add(1, std::memory_order_relaxed);
    if (!movie_readable) ui_event_bad_movies.fetch_add(1, std::memory_order_relaxed);
    else if (!movie_matches) ui_event_wrong_vptrs.fetch_add(1, std::memory_order_relaxed);
    if (!event_readable) ui_event_bad_events.fetch_add(1, std::memory_order_relaxed);
    const auto caller_rva = movie_module_rva(caller, 1);
    if (!caller_rva) ui_event_unclassified.fetch_add(1, std::memory_order_relaxed);
    else {
        ui_event_main_image.fetch_add(1, std::memory_order_relaxed);
        const auto key = uint64_t{*caller_rva} + 1;
        bool recorded = false;
        for (auto& entry : ui_event_callers) {
            auto existing = entry.key.load(std::memory_order_relaxed);
            if ((!existing && entry.key.compare_exchange_strong(existing, key, std::memory_order_relaxed)) || existing == key) {
                entry.count.fetch_add(1, std::memory_order_relaxed); recorded = true; break;
            }
        }
        if (!recorded) ui_event_caller_overflow.fetch_add(1, std::memory_order_relaxed);
    }
    if (movie_matches && event_readable) {
        ui_event_verified.fetch_add(1, std::memory_order_relaxed);
        const auto key = uint64_t{type} + 1;
        bool recorded = false;
        for (auto& entry : ui_event_types) {
            auto existing = entry.key.load(std::memory_order_relaxed);
            if ((!existing && entry.key.compare_exchange_strong(existing, key, std::memory_order_relaxed)) || existing == key) {
                entry.count.fetch_add(1, std::memory_order_relaxed);
                entry.last_result.store(result, std::memory_order_relaxed);
                (result == 0 ? entry.zero : entry.nonzero).fetch_add(1, std::memory_order_relaxed);
                recorded = true; break;
            }
        }
        if (!recorded) ui_event_type_overflow.fetch_add(1, std::memory_order_relaxed);
    }
    return result;
}

struct UiMovieIdentity { bool readable = false, verified = false; std::optional<uint32_t> vptr; };
UiMovieIdentity ui_movie_identity(const void* movie) {
    UiMovieIdentity identity;
    identity.readable = movie && !(reinterpret_cast<uintptr_t>(movie) & 7u)
        && readable_profile_span(movie, sizeof(uintptr_t));
    if (identity.readable) {
        identity.vptr = movie_module_rva(observed_field<uintptr_t>(movie, 0), sizeof(uintptr_t));
        identity.verified = identity.vptr && *identity.vptr == 0x6636ac0;
    }
    return identity;
}

void record_ui_scalar(std::array<GetterCaller, 8>& records, uint32_t value, std::atomic<uint64_t>& overflow) {
    const auto key = uint64_t{value} + 1;
    for (auto& entry : records) {
        auto existing = entry.key.load(std::memory_order_relaxed);
        if ((!existing && entry.key.compare_exchange_strong(existing, key, std::memory_order_relaxed)) || existing == key) {
            entry.count.fetch_add(1, std::memory_order_relaxed); return;
        }
    }
    overflow.fetch_add(1, std::memory_order_relaxed);
}
uint32_t ui_float_bits(float value) {
    uint32_t bits = 0;
    std::memcpy(&bits, &value, sizeof(bits));
    return bits;
}

std::atomic<uint64_t> ui_mouse_calls{0}, ui_mouse_verified{0}, ui_mouse_bad_movies{0}, ui_mouse_unverified{0};
std::atomic<uint64_t> ui_mouse_main_image{0}, ui_mouse_unclassified{0}, ui_mouse_vptr_overflow{0}, ui_mouse_caller_overflow{0};
std::array<GetterCaller, 8> ui_mouse_vptrs{}, ui_mouse_callers{};

uintptr_t notify_mouse_state(void* movie, float x, float y, uint32_t buttons, uint32_t mouse_index) {
    InputCallbackScope callback;
    if (!diagnostics_enabled)
        return reinterpret_cast<uintptr_t(*)(void*, float, float, uint32_t, uint32_t)>(original_notify_mouse)
            (movie, x, y, buttons, mouse_index);
    const auto identity = ui_movie_identity(movie);
    const auto caller = movie_module_rva(reinterpret_cast<uintptr_t>(_ReturnAddress()), 1);
    const auto result = reinterpret_cast<uintptr_t(*)(void*, float, float, uint32_t, uint32_t)>(original_notify_mouse)
        (movie, x, y, buttons, mouse_index);
    ui_mouse_calls.fetch_add(1, std::memory_order_relaxed);
    if (!identity.readable) ui_mouse_bad_movies.fetch_add(1, std::memory_order_relaxed);
    else if (!identity.verified) ui_mouse_unverified.fetch_add(1, std::memory_order_relaxed);
    else ui_mouse_verified.fetch_add(1, std::memory_order_relaxed);
    if (identity.vptr) record_ui_scalar(ui_mouse_vptrs, *identity.vptr, ui_mouse_vptr_overflow);
    if (caller) {
        ui_mouse_main_image.fetch_add(1, std::memory_order_relaxed);
        record_ui_scalar(ui_mouse_callers, *caller, ui_mouse_caller_overflow);
    } else ui_mouse_unclassified.fetch_add(1, std::memory_order_relaxed);
    // Opaque RAX is returned without retention or an acceptance interpretation.
    return result;
}

thread_local uint32_t advance_depth = 0;
// Borrowed only for this thread's nested Advance scopes; never published.
thread_local void* advance_current_movie = nullptr;
std::atomic<uint32_t> advance_active{0}, advance_threads{0}, advance_peak_active{0}, advance_peak_threads{0}, advance_peak_depth{0};
std::atomic<uint64_t> advance_calls{0}, advance_completed{0}, advance_reentrant{0}, advance_overlap_entries{0}, advance_peak_contention{0};
std::atomic<uint64_t> advance_verified{0}, advance_bad_movies{0}, advance_unverified{0}, advance_unclassified{0};
std::atomic<uint64_t> advance_vptr_overflow{0}, advance_caller_overflow{0}, advance_thread_overflow{0};
std::array<GetterCaller, 8> advance_vptrs{}, advance_callers{}, advance_thread_ids{};
// These last-observed scalars are independent under overlapping calls. They do
// not establish per-movie ownership or a transactional frame snapshot.
std::atomic<uint32_t> advance_dt_bits{0}, advance_result_bits{0}, advance_catchup{0}, advance_capture{0};
std::atomic<uint64_t> advance_frame_before{0}, advance_frame_after{0}, advance_events_before{0}, advance_events_after{0};
std::atomic<uint64_t> advance_mouse_before{0}, advance_mouse_after{0};

void observe_advance_peak(std::atomic<uint32_t>& peak, uint32_t value) {
    auto previous = peak.load(std::memory_order_relaxed);
    for (unsigned attempt = 0; attempt < 8 && previous < value; ++attempt)
        if (peak.compare_exchange_strong(previous, value, std::memory_order_relaxed)) return;
    if (peak.load(std::memory_order_relaxed) < value) advance_peak_contention.fetch_add(1, std::memory_order_relaxed);
}
struct AdvanceScope {
    bool outer = false;
    void* previous_movie = nullptr;
    explicit AdvanceScope(void* movie) : previous_movie(advance_current_movie) {
        advance_current_movie = movie;
        outer = ++advance_depth == 1;
        observe_advance_peak(advance_peak_depth, advance_depth);
        observe_advance_peak(advance_peak_active, advance_active.fetch_add(1, std::memory_order_relaxed) + 1);
        if (outer) {
            const auto threads = advance_threads.fetch_add(1, std::memory_order_relaxed) + 1;
            observe_advance_peak(advance_peak_threads, threads);
            if (threads > 1) advance_overlap_entries.fetch_add(1, std::memory_order_relaxed);
        } else advance_reentrant.fetch_add(1, std::memory_order_relaxed);
    }
    ~AdvanceScope() {
        if (outer) advance_threads.fetch_sub(1, std::memory_order_relaxed);
        advance_active.fetch_sub(1, std::memory_order_relaxed);
        --advance_depth;
        advance_current_movie = previous_movie;
    }
};

struct WrapperResource {
    std::atomic<uint64_t> key{0}, updates{0}, advances{0}, advance_same{0}, advance_different{0}, advance_null{0};
    std::atomic<uint64_t> callbacks{0}, callback_same{0}, callback_different{0}, callback_null{0};
    std::atomic<uint32_t> flags{0}, state{0};
};
std::array<WrapperResource, 16> wrapper_resources{};
std::atomic<uint64_t> wrapper_calls{0}, wrapper_completed{0}, wrapper_bad{0}, wrapper_null_assets{0}, wrapper_bad_assets{0};
std::atomic<uint64_t> wrapper_hash_overflow{0}, wrapper_reentrant{0};
std::atomic<uint64_t> wrapper_advance_nested{0}, wrapper_advance_same{0}, wrapper_advance_different{0}, wrapper_advance_null{0};
std::atomic<uint64_t> wrapper_callback_nested{0}, wrapper_callback_same{0}, wrapper_callback_different{0}, wrapper_callback_null{0};
std::atomic<uint32_t> wrapper_dt_bits{0}, wrapper_capture_flags{0};
struct WrapperContext {
    void* wrapper = nullptr;
    void* movie = nullptr;
    int resource = -1;
    uint32_t hash = 0;
    bool has_hash = false;
};
// Stack-owned context, borrowed only while the original wrapper update runs.
thread_local const WrapperContext* current_wrapper = nullptr;
struct WrapperScope {
    const WrapperContext* previous = nullptr;
    explicit WrapperScope(const WrapperContext& context) : previous(current_wrapper) {
        if (previous) wrapper_reentrant.fetch_add(1, std::memory_order_relaxed);
        current_wrapper = &context;
    }
    ~WrapperScope() { current_wrapper = previous; }
};
struct WrapperCorrelation { bool inside = false, comparable = false, same = false; int resource = -1; };
WrapperCorrelation wrapper_movie_correlation(void* movie) {
    WrapperCorrelation result;
    if (current_wrapper) {
        result.inside = true;
        result.comparable = movie && current_wrapper->movie;
        result.same = result.comparable && movie == current_wrapper->movie;
        result.resource = current_wrapper->resource;
    }
    return result;
}
void record_wrapper_correlation(const WrapperCorrelation& snapshot, bool is_advance) {
    if (!snapshot.inside) return;
    (is_advance ? wrapper_advance_nested : wrapper_callback_nested).fetch_add(1, std::memory_order_relaxed);
    if (!snapshot.comparable)
        (is_advance ? wrapper_advance_null : wrapper_callback_null).fetch_add(1, std::memory_order_relaxed);
    else if (snapshot.same)
        (is_advance ? wrapper_advance_same : wrapper_callback_same).fetch_add(1, std::memory_order_relaxed);
    else (is_advance ? wrapper_advance_different : wrapper_callback_different).fetch_add(1, std::memory_order_relaxed);
    if (snapshot.resource < 0) return;
    auto& resource = wrapper_resources[static_cast<size_t>(snapshot.resource)];
    (is_advance ? resource.advances : resource.callbacks).fetch_add(1, std::memory_order_relaxed);
    if (!snapshot.comparable)
        (is_advance ? resource.advance_null : resource.callback_null).fetch_add(1, std::memory_order_relaxed);
    else if (snapshot.same)
        (is_advance ? resource.advance_same : resource.callback_same).fetch_add(1, std::memory_order_relaxed);
    else (is_advance ? resource.advance_different : resource.callback_different).fetch_add(1, std::memory_order_relaxed);
}
WrapperContext read_wrapper_context(void* wrapper) {
    WrapperContext context;
    context.wrapper = wrapper;
    if (!readable_profile_span(wrapper, 212)) { wrapper_bad.fetch_add(1, std::memory_order_relaxed); return context; }
    context.movie = observed_field<void*>(wrapper, 192);
    const auto asset = observed_field<const void*>(wrapper, 176);
    if (!asset) { wrapper_null_assets.fetch_add(1, std::memory_order_relaxed); return context; }
    if (!readable_profile_span(asset, sizeof(uint32_t))) { wrapper_bad_assets.fetch_add(1, std::memory_order_relaxed); return context; }
    const auto hash = observed_field<uint32_t>(asset, 0);
    context.hash = hash; context.has_hash = true;
    const auto key = uint64_t{hash} + 1;
    for (size_t i = 0; i < wrapper_resources.size(); ++i) {
        auto& entry = wrapper_resources[i];
        auto existing = entry.key.load(std::memory_order_relaxed);
        if ((!existing && entry.key.compare_exchange_strong(existing, key, std::memory_order_relaxed)) || existing == key) {
            context.resource = static_cast<int>(i);
            entry.updates.fetch_add(1, std::memory_order_relaxed);
            entry.flags.store(observed_field<uint32_t>(wrapper, 204), std::memory_order_relaxed);
            entry.state.store(observed_field<uint32_t>(wrapper, 208), std::memory_order_relaxed);
            return context;
        }
    }
    wrapper_hash_overflow.fetch_add(1, std::memory_order_relaxed);
    return context;
}
void wrapper_update(void* wrapper, float dt, uint32_t capture_flags) {
    InputCallbackScope callback;
    // The motion experiment borrows wrapper identity across the original call.
    if (!diagnostics_enabled && !movie_motion_test) {
        reinterpret_cast<void(*)(void*, float, uint32_t)>(original_wrapper_update)(wrapper, dt, capture_flags);
        return;
    }
    wrapper_calls.fetch_add(1, std::memory_order_relaxed);
    const auto context = read_wrapper_context(wrapper);
    WrapperScope scope(context);
    wrapper_dt_bits.store(ui_float_bits(dt), std::memory_order_relaxed);
    wrapper_capture_flags.store(capture_flags, std::memory_order_relaxed);
    reinterpret_cast<void(*)(void*, float, uint32_t)>(original_wrapper_update)(wrapper, dt, capture_flags);
    wrapper_completed.fetch_add(1, std::memory_order_relaxed);
}

constexpr uint32_t candidate_resource_hash = 0xab274720, candidate_full_mask = 0x7f;
struct CandidateFields {
    uint32_t mask = 0, wrapper_flags = 0, wrapper_state = 0, mouse_count = 0, buttons = 0;
    uint8_t flag_byte = 0;
    bool context_nonnull = false;
    std::array<uint32_t, 13> viewport{};
    std::array<uint32_t, 8> matrix{};
};
struct CandidateThreadFields {
    std::atomic<uint64_t> key{0}, revision{0}, captures{0};
    std::atomic<uint32_t> mask{0}, wrapper_flags{0}, wrapper_state{0}, mouse_count{0}, buttons{0}, flag_byte{0};
    std::atomic<bool> context_nonnull{false};
    std::array<std::atomic<uint32_t>, 13> viewport{};
    std::array<std::atomic<uint32_t>, 8> matrix{};
};
std::array<CandidateThreadFields, 8> candidate_threads{};
std::atomic<uint64_t> candidate_attempts{0}, candidate_readable{0}, candidate_bad_reads{0}, candidate_scope_mismatch{0}, candidate_thread_overflow{0};

bool copy_candidate_member(const void* object, size_t offset, void* target, size_t bytes) {
    const auto base = reinterpret_cast<uintptr_t>(object);
    if (!base || offset > UINTPTR_MAX - base) return false;
    const auto address = reinterpret_cast<const void*>(base + offset);
    if (!readable_profile_span(address, bytes)) return false;
    std::memcpy(target, address, bytes);
    return true;
}
CandidateFields capture_candidate_fields(const void* wrapper, const void* movie) {
    CandidateFields result;
    std::array<uint32_t, 2> words{};
    if (copy_candidate_member(wrapper, 204, words.data(), sizeof(words))) {
        result.mask |= 1; result.wrapper_flags = words[0]; result.wrapper_state = words[1];
    }
    uintptr_t context = 0;
    if (copy_candidate_member(movie, 88, &context, sizeof(context))) { result.mask |= 2; result.context_nonnull = context != 0; }
    if (copy_candidate_member(movie, 9176, &result.mouse_count, sizeof(result.mouse_count))) result.mask |= 4;
    if (copy_candidate_member(movie, 21202, &result.flag_byte, sizeof(result.flag_byte))) result.mask |= 8;
    if (copy_candidate_member(movie, 8744, &result.buttons, sizeof(result.buttons))) result.mask |= 16;
    if (copy_candidate_member(movie, 168, result.viewport.data(), sizeof(result.viewport))) result.mask |= 32;
    if (copy_candidate_member(movie, 272, result.matrix.data(), sizeof(result.matrix))) result.mask |= 64;
    return result;
}
void publish_candidate_fields(const CandidateFields& fields, uint32_t tid) {
    const auto key = uint64_t{tid} + 1;
    for (auto& row : candidate_threads) {
        auto existing = row.key.load(std::memory_order_relaxed);
        if ((!existing && row.key.compare_exchange_strong(existing, key, std::memory_order_relaxed)) || existing == key) {
            // Immutable TID slots have one writer. This capture/publication makes
            // no title calls, so same-thread Advance reentry cannot overlap it.
            row.revision.fetch_add(1, std::memory_order_acq_rel);
            row.mask.store(fields.mask, std::memory_order_relaxed);
            row.wrapper_flags.store(fields.wrapper_flags, std::memory_order_relaxed);
            row.wrapper_state.store(fields.wrapper_state, std::memory_order_relaxed);
            row.context_nonnull.store(fields.context_nonnull, std::memory_order_relaxed);
            row.mouse_count.store(fields.mouse_count, std::memory_order_relaxed);
            row.flag_byte.store(fields.flag_byte, std::memory_order_relaxed);
            row.buttons.store(fields.buttons, std::memory_order_relaxed);
            for (size_t i = 0; i < fields.viewport.size(); ++i) row.viewport[i].store(fields.viewport[i], std::memory_order_relaxed);
            for (size_t i = 0; i < fields.matrix.size(); ++i) row.matrix[i].store(fields.matrix[i], std::memory_order_relaxed);
            row.captures.fetch_add(1, std::memory_order_relaxed);
            row.revision.fetch_add(1, std::memory_order_release);
            return;
        }
    }
    candidate_thread_overflow.fetch_add(1, std::memory_order_relaxed);
}
void observe_candidate_fields(void* movie, bool verified) {
    if (!current_wrapper || !current_wrapper->has_hash || current_wrapper->hash != candidate_resource_hash) return;
    if (!verified || movie != current_wrapper->movie || advance_current_movie != movie) {
        candidate_scope_mismatch.fetch_add(1, std::memory_order_relaxed); return;
    }
    candidate_attempts.fetch_add(1, std::memory_order_relaxed);
    const auto fields = capture_candidate_fields(current_wrapper->wrapper, movie);
    (fields.mask == candidate_full_mask ? candidate_readable : candidate_bad_reads).fetch_add(1, std::memory_order_relaxed);
    publish_candidate_fields(fields, GetCurrentThreadId());
}

constexpr size_t movie_count_setter_rva = 0x45bcf80;
constexpr size_t as3_class_resolver_rva = 0x11db8b0;
constexpr size_t as3_class_release_rva = 0x1213e30;
thread_local void* motion_dispatch_vm = nullptr;
struct As3Name { const char* bytes; size_t length; };

void* writable_native_member(void* object, size_t offset, size_t bytes) {
    const auto base = reinterpret_cast<uintptr_t>(object);
    if (!base || offset > UINTPTR_MAX - base) return nullptr;
    const auto address = base + offset;
    auto* member = reinterpret_cast<void*>(address);
    MEMORY_BASIC_INFORMATION page{};
    if (!VirtualQuery(member, &page, sizeof(page)) || page.State != MEM_COMMIT
        || (page.Protect & PAGE_GUARD)) return nullptr;
    const auto protect = page.Protect & 0xff;
    if (protect != PAGE_READWRITE && protect != PAGE_WRITECOPY
        && protect != PAGE_EXECUTE_READWRITE && protect != PAGE_EXECUTE_WRITECOPY) return nullptr;
    const auto page_start = reinterpret_cast<uintptr_t>(page.BaseAddress);
    if (address < page_start || address - page_start > page.RegionSize
        || bytes > page.RegionSize - (address - page_start)) return nullptr;
    return member;
}

bool mouse_event_class_matches(void* vm, void* object, uint8_t extensions) {
    void* vptr = nullptr;
    void* traits = nullptr;
    void* traits_vm = nullptr;
    void* instance = nullptr;
    void* instance_class = nullptr;
    void* descriptor = nullptr;
    return copy_candidate_member(object, 0, &vptr, sizeof(vptr)) && vptr == data(0x663e7d0)
        && copy_candidate_member(object, 0x28, &traits, sizeof(traits))
        && copy_candidate_member(traits, 0x98, &traits_vm, sizeof(traits_vm)) && traits_vm == vm
        && copy_candidate_member(traits, 0xd0, &instance, sizeof(instance))
        && copy_candidate_member(instance, 0xa0, &instance_class, sizeof(instance_class)) && instance_class == object
        && copy_candidate_member(instance, 0xd8, &descriptor, sizeof(descriptor))
        && descriptor == data(extensions ? 0x6734648 : 0x6733778);
}

struct ScopedMouseEventClass {
    void* vm = nullptr;
    size_t offset = 0;
    void* installed = nullptr;

    ~ScopedMouseEventClass() {
        if (!installed) return;
        auto* slot = writable_native_member(vm, offset, sizeof(void*));
        void* current = nullptr;
        if (!slot) { movie_motion_fault.store(true, std::memory_order_release); return; }
        std::memcpy(&current, slot, sizeof(current));
        if (current != installed) return;
        const auto release = reinterpret_cast<void(*)(void**)>(data(as3_class_release_rva));
        const auto empty = static_cast<void*>(nullptr);
        std::memcpy(slot, &empty, sizeof(empty));
        release(&current);
        movie_motion_class_released.fetch_add(1, std::memory_order_relaxed);
    }
};

bool initialize_mouse_event_class(void* vm, void* root, ScopedMouseEventClass& scope) {
    void* owner = nullptr;
    uint8_t extensions = 0;
    uint8_t exception = 0;
    if (!copy_candidate_member(vm, 0x300, &owner, sizeof(owner)) || owner != root
        || !copy_candidate_member(vm, 0xb8, &exception, sizeof(exception)) || exception
        || !copy_candidate_member(vm, 0x3f8, &extensions, sizeof(extensions)) || extensions > 1) return false;
    const size_t offset = 0x340 + extensions * sizeof(void*);
    void* existing = nullptr;
    if (!copy_candidate_member(vm, offset, &existing, sizeof(existing))) return false;
    if (existing) return mouse_event_class_matches(vm, existing, extensions);

    constexpr As3Name base{"flash.events.MouseEvent", sizeof("flash.events.MouseEvent") - 1};
    constexpr As3Name extended{"scaleform.gfx.MouseEventEx", sizeof("scaleform.gfx.MouseEventEx") - 1};
    void* domain = nullptr;
    if (!copy_candidate_member(vm, 0x1c8, &domain, sizeof(domain)) || !domain) return false;
    const auto resolve = reinterpret_cast<void*(*)(void*, const As3Name*, void*)>(data(as3_class_resolver_rva));
    const auto* name = extensions ? &extended : &base;
    void* resolved = resolve(vm, name, domain);
    uint8_t selected = 0;
    if (!resolved || !mouse_event_class_matches(vm, resolved, extensions)
        || !copy_candidate_member(vm, 0xb8, &exception, sizeof(exception)) || exception
        || !copy_candidate_member(vm, 0x3f8, &selected, sizeof(selected)) || selected != extensions
        || !copy_candidate_member(vm, 0x300, &owner, sizeof(owner)) || owner != root) return false;
    auto* slot = writable_native_member(vm, offset, sizeof(void*));
    auto* refs = writable_native_member(resolved, 8, sizeof(uint32_t));
    if (!slot || !refs) return false;
    std::memcpy(&existing, slot, sizeof(existing));
    if (existing) return mouse_event_class_matches(vm, existing, extensions);

    // Mirror the empty-slot publication in the native Event initializer.
    // Restore just this reference after the native input drain completes.
    uint32_t count = 0;
    std::memcpy(&count, refs, sizeof(count));
    count = (count + 1) & 0x8fffffffu;
    std::memcpy(refs, &count, sizeof(count));
    std::memcpy(slot, &resolved, sizeof(resolved));
    scope.vm = vm;
    scope.offset = offset;
    scope.installed = resolved;
    movie_motion_class_initialized.fetch_add(1, std::memory_order_relaxed);
    return true;
}

bool handle_avm_input_event(void* receiver, const void* event) {
    InputCallbackScope callback;
    const auto original = reinterpret_cast<bool(*)(void*, const void*)>(original_avm_input_event);
    uint32_t type = 0;
    uint8_t index = 0;
    if (motion_dispatch_vm && copy_candidate_member(event, 0, &type, sizeof(type)) && type == 8
        && copy_candidate_member(event, 0x11, &index, sizeof(index)) && index == 0) {
        uintptr_t recipient = 0;
        if (copy_candidate_member(receiver, 0x10, &recipient, sizeof(recipient)) && (recipient
            || copy_candidate_member(receiver, 8, &recipient, sizeof(recipient))) && recipient) {
            void* vm = nullptr;
            const auto* object = reinterpret_cast<void*>(recipient & ~uintptr_t{1});
            uint8_t extensions = 0;
            void* selected = nullptr;
            if (!copy_candidate_member(object, 0x40, &vm, sizeof(vm)) || vm != motion_dispatch_vm
                || !copy_candidate_member(vm, 0x3f8, &extensions, sizeof(extensions)) || extensions > 1
                || !copy_candidate_member(vm, 0x340 + extensions * sizeof(void*), &selected, sizeof(selected)) || !selected) {
                movie_motion_event_skipped.fetch_add(1, std::memory_order_relaxed);
                // The native type-8 path returns true even if it finds no script recipient.
                return true;
            }
        }
    }
    return original(receiver, event);
}

std::optional<uint64_t> matching_script_listeners(const void* recipient, const void* key, uint8_t capture) {
    void* phases = nullptr;
    void* map = nullptr;
    if (capture > 1 || !key || !copy_candidate_member(recipient, 0x48, &phases, sizeof(phases))) return {};
    if (!phases) return 0;
    if (!copy_candidate_member(phases, capture ? 0 : 8, &map, sizeof(map))) return {};
    if (!map) return 0;
    uint32_t mask = 0, hash = 0;
    if (!copy_candidate_member(map, 8, &mask, sizeof(mask)) || mask > 65535 || (mask & (mask + 1))
        || !copy_candidate_member(key, 0x1c, &hash, sizeof(hash))) return {};
    const uint32_t bucket = hash & mask;
    uint32_t index = bucket;
    for (unsigned visited = 0; visited < 64; ++visited) {
        const size_t offset = 0x10 + size_t{index} * 0x18;
        int64_t next = 0;
        void* stored = nullptr;
        uint32_t stored_hash = 0;
        if (!copy_candidate_member(map, offset, &next, sizeof(next))) return {};
        if (next == -2) return visited ? std::optional<uint64_t>{} : std::optional<uint64_t>{0};
        if (!copy_candidate_member(map, offset + 8, &stored, sizeof(stored)) || !stored
            || !copy_candidate_member(stored, 0x1c, &stored_hash, sizeof(stored_hash))) return {};
        // A displaced entry at the first bucket belongs to another chain.
        if ((stored_hash & mask) != bucket) return visited ? std::optional<uint64_t>{} : std::optional<uint64_t>{0};
        if (stored == key) {
            void* listeners = nullptr;
            uint64_t count = 0;
            if (!copy_candidate_member(map, offset + 0x10, &listeners, sizeof(listeners)) || !listeners
                || !copy_candidate_member(listeners, 8, &count, sizeof(count)) || count > 65535) return {};
            return count;
        }
        if (next == -1) return 0;
        if (next < 0 || static_cast<uint64_t>(next) > mask) return {};
        index = static_cast<uint32_t>(next);
    }
    return {};
}

bool dispatch_as3_event(void* recipient, const void* event, uint8_t capture) {
    InputCallbackScope callback;
    const auto original = reinterpret_cast<bool(*)(void*, const void*, uint8_t)>(original_as3_event_dispatch);
    if (motion_dispatch_vm) {
        void* vm = nullptr;
        void* root = nullptr;
        void* move_name = nullptr;
        void* event_name = nullptr;
        if (copy_candidate_member(recipient, 0x40, &vm, sizeof(vm)) && vm == motion_dispatch_vm
            && copy_candidate_member(vm, 0x300, &root, sizeof(root))
            && copy_candidate_member(root, 0x340, &move_name, sizeof(move_name))
            && copy_candidate_member(event, 0x40, &event_name, sizeof(event_name))) {
            movie_motion_routes.fetch_add(1, std::memory_order_relaxed);
            if (event_name && event_name == move_name) movie_motion_move_routes.fetch_add(1, std::memory_order_relaxed);
            const auto listeners = matching_script_listeners(recipient, event_name, capture);
            if (!listeners) movie_motion_invalid_routes.fetch_add(1, std::memory_order_relaxed);
            else if (!*listeners) movie_motion_empty_routes.fetch_add(1, std::memory_order_relaxed);
            else {
                movie_motion_registered_routes.fetch_add(1, std::memory_order_relaxed);
                movie_motion_registrations.fetch_add(*listeners, std::memory_order_relaxed);
            }
        } else movie_motion_invalid_routes.fetch_add(1, std::memory_order_relaxed);
    }
    return original(recipient, event, capture);
}

bool movie_queue_idle(const void* movie) {
    uint64_t count = 0;
    uint32_t pending = 0;
    return copy_candidate_member(movie, 0x21b0, &count, sizeof(count))
        && copy_candidate_member(movie, 0x21e8, &pending, sizeof(pending)) && !count && !pending;
}

std::optional<std::array<float, 2>> movie_pointer_position(const CandidateFields& fields,
                                                          const raw::ClientPointer& pointer) {
    if (fields.mask != candidate_full_mask || fields.wrapper_state != 1 || !fields.context_nonnull
        || !(fields.flag_byte & 0x04) || (fields.flag_byte & 0x10) || fields.buttons || fields.mouse_count
        || pointer.width <= 0 || pointer.height <= 0 || pointer.x < 0 || pointer.y < 0
        || pointer.x >= pointer.width || pointer.y >= pointer.height) return {};

    std::array<int32_t, 6> viewport{};
    std::array<float, 8> matrix{};
    std::memcpy(viewport.data(), fields.viewport.data(), sizeof(viewport));
    std::memcpy(matrix.data(), fields.matrix.data(), sizeof(matrix));
    const auto [buffer_width, buffer_height, left, top, width, height] = viewport;
    if (buffer_width <= 0 || buffer_height <= 0 || width <= 0 || height <= 0
        || !std::all_of(matrix.begin(), matrix.end(), [](float x) { return std::isfinite(x); })) return {};
    const auto determinant = double{matrix[0]} * matrix[5] - double{matrix[1]} * matrix[4];
    if (!std::isfinite(determinant) || std::abs(determinant) < 1.0e-8) return {};

    const auto x = static_cast<double>(pointer.x) * buffer_width / pointer.width - left;
    const auto y = static_cast<double>(pointer.y) * buffer_height / pointer.height - top;
    if (x < 0 || y < 0 || x >= width || y >= height) return {};
    return std::array{static_cast<float>(x), static_cast<float>(y)};
}

void drain_movie_input(void* movie) {
    InputCallbackScope callback;
    const auto original = reinterpret_cast<void(*)(void*)>(original_movie_input_drain);
    if (!movie_motion_test) { original(movie); return; }
    const auto caller = movie_module_rva(reinterpret_cast<uintptr_t>(_ReturnAddress()), 1);
    if (movie_motion_fault.load(std::memory_order_acquire)
        || !caller || *caller != 0x5188e45 || advance_depth != 1 || advance_current_movie != movie
        || advance_threads.load(std::memory_order_acquire) != 1 || !current_wrapper
        || !current_wrapper->has_hash || current_wrapper->hash != candidate_resource_hash
        || movie != current_wrapper->movie || !ui_movie_identity(movie).verified
        || movie_motion_in_flight.exchange(true, std::memory_order_acq_rel)) {
        original(movie);
        return;
    }

    struct ReleaseInFlight {
        ~ReleaseInFlight() { movie_motion_in_flight.store(false, std::memory_order_release); }
    } release;
    const auto policy = current_settings();
    raw::ClientPointer cursor;
    if (!policy || !policy->settings.enabled || !raw::client_pointer(cursor) || !movie_queue_idle(movie)) {
        original(movie);
        return;
    }
    const auto fields = capture_candidate_fields(current_wrapper->wrapper, movie);
    const auto position = movie_pointer_position(fields, cursor);
    struct LastMotion { uint64_t generation = 0; std::array<float, 2> point{}; };
    thread_local std::optional<LastMotion> last;
    if (!position || (last && last->generation == policy->generation && last->point == *position)) {
        original(movie);
        return;
    }

    void* root = nullptr;
    void* root_movie = nullptr;
    void* vm = nullptr;
    uintptr_t root_type = 0;
    ScopedMouseEventClass class_scope;
    if (!copy_candidate_member(movie, 0x18, &root, sizeof(root))
        || !copy_candidate_member(root, 0, &root_type, sizeof(root_type))
        || root_type != reinterpret_cast<uintptr_t>(data(0x663e450))
        || !copy_candidate_member(root, 0x10, &root_movie, sizeof(root_movie)) || root_movie != movie
        || !copy_candidate_member(root, 0x88, &vm, sizeof(vm)) || !initialize_mouse_event_class(vm, root, class_scope)) {
        movie_motion_class_unavailable.fetch_add(1, std::memory_order_relaxed);
        original(movie);
        return;
    }

    // The title has entered its own drain with the matching wrapper's strong
    // movie reference. Mouse storage is preconstructed even at count zero.
    const auto set_count = reinterpret_cast<uint32_t(*)(void*, uint32_t)>(data(movie_count_setter_rva));
    const auto notify = reinterpret_cast<uintptr_t(*)(void*, float, float, uint32_t, uint32_t)>(original_notify_mouse);
    const auto current = current_settings();
    if (!current || !current->settings.enabled || current->generation != policy->generation) {
        original(movie);
        return;
    }
    std::array<uint32_t, 2> before{}, after{};
    const bool read_before = copy_candidate_member(movie, 0x2230, before.data(), sizeof(before));
    set_count(movie, 1);
    struct RestoreCount {
        void* movie;
        uint32_t (*set)(void*, uint32_t);
        ~RestoreCount() {
            uint32_t count = 0;
            if (copy_candidate_member(movie, 9176, &count, sizeof(count)) && count == 1 && set(movie, 0) == 0)
                movie_motion_restored.fetch_add(1, std::memory_order_relaxed);
            else movie_motion_fault.store(true, std::memory_order_release);
        }
    } restore{movie, set_count};
    notify(movie, (*position)[0], (*position)[1], 0, 0);
    uint32_t pending = 0;
    const bool queued = copy_candidate_member(movie, 0x21e8, &pending, sizeof(pending)) && (pending & 1);
    if (queued) movie_motion_sent.fetch_add(1, std::memory_order_relaxed);
    struct MotionDispatch {
        void* previous;
        explicit MotionDispatch(void* vm) : previous(motion_dispatch_vm) { motion_dispatch_vm = vm; }
        ~MotionDispatch() { motion_dispatch_vm = previous; }
    } motion_dispatch(vm);
    original(movie);
    if (queued && movie_queue_idle(movie)) {
        last = LastMotion{policy->generation, *position};
        movie_motion_consumed.fetch_add(1, std::memory_order_relaxed);
        if (read_before && copy_candidate_member(movie, 0x2230, after.data(), sizeof(after)) && before != after)
            movie_motion_moved.fetch_add(1, std::memory_order_relaxed);
    } else movie_motion_fault.store(true, std::memory_order_release);
}

float advance_movie(void* movie, float dt, uint32_t catchup, uint8_t capture) {
    InputCallbackScope callback;
    const auto original = reinterpret_cast<float(*)(void*, float, uint32_t, uint8_t)>(original_advance);
    if (!diagnostics_enabled) {
        if (!movie_motion_test) return original(movie, dt, catchup, capture);
        // Drain qualification still needs this thread's nesting and movie.
        AdvanceScope scope(movie);
        return original(movie, dt, catchup, capture);
    }
    AdvanceScope scope(movie);
    const auto wrapper_context = wrapper_movie_correlation(movie);
    advance_calls.fetch_add(1, std::memory_order_relaxed);
    const auto identity = ui_movie_identity(movie);
    if (!identity.readable) advance_bad_movies.fetch_add(1, std::memory_order_relaxed);
    else if (!identity.verified) advance_unverified.fetch_add(1, std::memory_order_relaxed);
    else advance_verified.fetch_add(1, std::memory_order_relaxed);
    observe_candidate_fields(movie, identity.verified);
    if (identity.vptr) record_ui_scalar(advance_vptrs, *identity.vptr, advance_vptr_overflow);
    const auto caller = movie_module_rva(reinterpret_cast<uintptr_t>(_ReturnAddress()), 1);
    if (caller) record_ui_scalar(advance_callers, *caller, advance_caller_overflow);
    else advance_unclassified.fetch_add(1, std::memory_order_relaxed);
    record_ui_scalar(advance_thread_ids, GetCurrentThreadId(), advance_thread_overflow);
    const auto frame_before = scheme_frames.load(std::memory_order_relaxed);
    const auto events_before = ui_event_calls.load(std::memory_order_relaxed);
    const auto mouse_before = ui_mouse_calls.load(std::memory_order_relaxed);
    const auto result = reinterpret_cast<float(*)(void*, float, uint32_t, uint8_t)>(original_advance)
        (movie, dt, catchup, capture);
    advance_frame_before.store(frame_before, std::memory_order_relaxed);
    advance_frame_after.store(scheme_frames.load(std::memory_order_relaxed), std::memory_order_relaxed);
    advance_events_before.store(events_before, std::memory_order_relaxed);
    advance_events_after.store(ui_event_calls.load(std::memory_order_relaxed), std::memory_order_relaxed);
    advance_mouse_before.store(mouse_before, std::memory_order_relaxed);
    advance_mouse_after.store(ui_mouse_calls.load(std::memory_order_relaxed), std::memory_order_relaxed);
    advance_dt_bits.store(ui_float_bits(dt), std::memory_order_relaxed);
    advance_result_bits.store(ui_float_bits(result), std::memory_order_relaxed);
    advance_catchup.store(catchup, std::memory_order_relaxed);
    advance_capture.store(capture, std::memory_order_relaxed);
    record_wrapper_correlation(wrapper_context, true);
    advance_completed.fetch_add(1, std::memory_order_relaxed);
    return result;
}

std::atomic<uint64_t> state6_calls{0}, state6_inside{0}, state6_same{0}, state6_different{0}, state6_outside{0}, state6_null_identity{0};
std::atomic<uint64_t> state6_unclassified{0}, state6_caller_overflow{0}, state6_thread_overflow{0};
std::atomic<uint32_t> state6_last_depth{0};
std::array<GetterCaller, 8> state6_callers{}, state6_threads{};

void state6_callback(void* adapter, void* movie, const char* command, void* arguments, uint32_t count) {
    InputCallbackScope callback;
    const auto wrapper_context = wrapper_movie_correlation(movie);
    const auto depth = advance_depth;
    const auto comparable = depth && advance_current_movie && movie;
    const auto same = comparable && advance_current_movie == movie;
    const auto caller = movie_module_rva(reinterpret_cast<uintptr_t>(_ReturnAddress()), 1);
    const auto tid = GetCurrentThreadId();
    // Command and argument storage remain opaque, as does the adapter layout.
    reinterpret_cast<void(*)(void*, void*, const char*, void*, uint32_t)>(original_state6_callback)
        (adapter, movie, command, arguments, count);
    record_wrapper_correlation(wrapper_context, false);
    state6_calls.fetch_add(1, std::memory_order_relaxed);
    state6_last_depth.store(depth, std::memory_order_relaxed);
    if (!depth) state6_outside.fetch_add(1, std::memory_order_relaxed);
    else {
        state6_inside.fetch_add(1, std::memory_order_relaxed);
        if (!comparable) state6_null_identity.fetch_add(1, std::memory_order_relaxed);
        else (same ? state6_same : state6_different).fetch_add(1, std::memory_order_relaxed);
    }
    if (caller) record_ui_scalar(state6_callers, *caller, state6_caller_overflow);
    else state6_unclassified.fetch_add(1, std::memory_order_relaxed);
    record_ui_scalar(state6_threads, tid, state6_thread_overflow);
}

ProfileCapture capture_profiles(const void* collection) {
    ProfileCapture capture;
    if (!readable_profile_span(collection, 80)) return capture;
    const auto descriptor = observed_field<const void*>(collection, 0);
    if (!readable_profile_span(descriptor, 144)) return capture;
    capture.buckets = observed_field<uint32_t>(descriptor, 128);
    capture.declared = observed_field<uint32_t>(descriptor, 132);
    if (capture.buckets > (1u << 20) || (capture.buckets && (capture.buckets & (capture.buckets - 1)))
        || uint64_t{capture.declared} > uint64_t{capture.buckets} * 16) return capture;
    if (!capture.buckets) { capture.valid = true; return capture; }
    const auto table = observed_field<const uint8_t*>(descriptor, 136);
    capture.scanned = std::min(capture.buckets, profile_bucket_limit);
    if ((reinterpret_cast<uintptr_t>(table) & 15u)
        || !readable_profile_span(table, size_t{capture.scanned} * 656)) return capture;
    for (uint32_t bucket = 0; bucket < capture.scanned; ++bucket) {
        const auto block = table + size_t{bucket} * 656;
        for (uint32_t slot = 0; slot < 16; ++slot) {
            // The native lookup uses bit 7 for empty/deleted metadata.
            if (block[slot] & 0x80u) continue;
            ++capture.found;
            if (capture.kept < profile_hash_limit)
                capture.hashes[capture.kept++] = observed_field<uint32_t>(block, 16 + 40 * slot);
        }
    }
    if (capture.found > capture.declared
        || (capture.scanned == capture.buckets && capture.found != capture.declared)) return capture;
    capture.partial = capture.scanned != capture.buckets || capture.found > capture.kept;
    capture.valid = true;
    return capture;
}

constexpr uint32_t resolved_bucket_limit = 64, resolved_entry_limit = 512;
constexpr uint32_t resolved_alternative_limit = 2048, resolved_binding_limit = 4096;
struct ResolvedRow { uint32_t mapping = 0, first = 0, second = 0, metadata = 0; };
struct ResolvedCapture {
    bool valid = false, truncated = false;
    uint32_t malformed = 0, selected = 0, buckets = 0, buckets_scanned = 0;
    uint32_t entries = 0, entries_scanned = 0, alternatives_scanned = 0, bindings_scanned = 0;
    uint64_t alternatives = 0, bindings = 0, kbm_rows = 0;
    std::array<uint64_t, 6> kinds{}; // zero, key, mouse, cursor, pad, other; duplicates included.
    std::array<ResolvedRow, 8> samples{}, kbm_samples{};
    uint32_t sample_count = 0, kbm_sample_count = 0;
};
struct ResolvedInventory {
    std::atomic<uint64_t> revision{0}, calls{0}, alternatives{0}, bindings{0}, kbm_rows{0};
    std::atomic<bool> valid{false}, truncated{false};
    std::atomic<uint32_t> malformed{0}, selected{0}, buckets{0}, buckets_scanned{0}, entries{0};
    std::atomic<uint32_t> entries_scanned{0}, alternatives_scanned{0}, bindings_scanned{0};
    std::array<std::atomic<uint64_t>, 6> kinds{};
    std::array<std::array<std::atomic<uint32_t>, 4>, 8> samples{}, kbm_samples{};
    std::atomic<uint32_t> sample_count{0}, kbm_sample_count{0};
};
std::array<ResolvedInventory, 2> resolved_inventories{};

unsigned resolved_kind(uint32_t id) {
    if (!id) return 0;
    if (id < 255) return 1;
    if ((id & 0xfffff000u) == 0x1000u) return 2;
    if ((id & 0xfffff000u) == 0x2000u) return 3;
    if ((id & 0xfffff000u) == 0x3000u) return 4;
    return 5;
}

ResolvedCapture capture_resolved_bindings(const void* collection) {
    ResolvedCapture capture;
    if (!readable_profile_span(collection, 80)) { ++capture.malformed; return capture; }
    capture.selected = observed_field<uint32_t>(collection, 72);
    capture.buckets = observed_field<uint32_t>(collection, 24);
    capture.entries = observed_field<uint32_t>(collection, 28);
    if (capture.buckets > (1u << 20) || (capture.buckets && (capture.buckets & (capture.buckets - 1)))
        || uint64_t{capture.entries} > uint64_t{capture.buckets} * 16) {
        ++capture.malformed; return capture;
    }
    if (!capture.buckets) { capture.valid = true; return capture; }
    const auto table = observed_field<const uint8_t*>(collection, 32);
    const auto bucket_count = std::min(capture.buckets, resolved_bucket_limit);
    if ((reinterpret_cast<uintptr_t>(table) & 15u)
        || !readable_profile_span(table, size_t{bucket_count} * 400)) {
        ++capture.malformed; return capture;
    }
    capture.truncated = bucket_count != capture.buckets;
    uint32_t occupied = 0;
    bool stopped = false;
    for (uint32_t bucket = 0; bucket < bucket_count && !stopped; ++bucket) {
        ++capture.buckets_scanned;
        const auto block = table + size_t{bucket} * 400;
        for (uint32_t slot = 0; slot < 16; ++slot) {
            if (block[slot] & 0x80u) continue;
            ++occupied;
            if (capture.entries_scanned == resolved_entry_limit) {
                capture.truncated = true; stopped = true; break;
            }
            ++capture.entries_scanned;
            const auto entry = block + 16 + size_t{slot} * 24;
            const auto mapping = observed_field<uint32_t>(entry, 0);
            const auto capacity = observed_field<uint32_t>(entry, 8);
            const auto count = observed_field<uint32_t>(entry, 12);
            const auto alternatives = observed_field<const uint8_t*>(entry, 16);
            capture.alternatives += count;
            if (count > capacity || (count && (!alternatives || (reinterpret_cast<uintptr_t>(alternatives) & 7u)))) {
                ++capture.malformed; continue;
            }
            const auto scan = std::min(count, resolved_alternative_limit - capture.alternatives_scanned);
            if (scan != count) capture.truncated = true;
            if (scan && !readable_profile_span(alternatives, size_t{scan} * 32)) {
                ++capture.malformed; continue;
            }
            for (uint32_t alternative = 0; alternative < scan; ++alternative) {
                ++capture.alternatives_scanned;
                const auto object = alternatives + size_t{alternative} * 32;
                const auto binding_capacity = observed_field<uint32_t>(object, 0);
                const auto binding_count = observed_field<uint32_t>(object, 4);
                const auto bindings = observed_field<const uint8_t*>(object, 8);
                capture.bindings += binding_count;
                if (binding_count > binding_capacity || (binding_count && (!bindings
                    || (reinterpret_cast<uintptr_t>(bindings) & 3u)))
                    || (bindings == object + 16 && binding_count > 1)) {
                    ++capture.malformed; continue;
                }
                const auto scan_bindings = std::min(binding_count, resolved_binding_limit - capture.bindings_scanned);
                if (scan_bindings != binding_count) capture.truncated = true;
                if (scan_bindings && !readable_profile_span(bindings, size_t{scan_bindings} * 12)) {
                    ++capture.malformed; continue;
                }
                for (uint32_t binding = 0; binding < scan_bindings; ++binding) {
                    const auto row = bindings + size_t{binding} * 12;
                    const ResolvedRow snapshot{mapping, observed_field<uint32_t>(row, 0),
                        observed_field<uint32_t>(row, 4), observed_field<uint32_t>(row, 8)};
                    ++capture.bindings_scanned;
                    const auto first = resolved_kind(snapshot.first), second = resolved_kind(snapshot.second);
                    ++capture.kinds[first]; ++capture.kinds[second];
                    if (capture.sample_count < capture.samples.size()) capture.samples[capture.sample_count++] = snapshot;
                    if ((first >= 1 && first <= 3) || (second >= 1 && second <= 3)) {
                        ++capture.kbm_rows;
                        if (capture.kbm_sample_count < capture.kbm_samples.size())
                            capture.kbm_samples[capture.kbm_sample_count++] = snapshot;
                    }
                }
            }
        }
    }
    if (occupied > capture.entries || (!stopped && bucket_count == capture.buckets && occupied != capture.entries))
        ++capture.malformed;
    capture.valid = capture.malformed == 0;
    return capture;
}

void publish_resolved_inventory(size_t index, const ResolvedCapture& capture) {
    auto& inventory = resolved_inventories[index];
    inventory.revision.fetch_add(1, std::memory_order_acq_rel);
    inventory.calls.fetch_add(1, std::memory_order_relaxed);
    inventory.valid.store(capture.valid, std::memory_order_relaxed);
    inventory.truncated.store(capture.truncated, std::memory_order_relaxed);
    inventory.malformed.store(capture.malformed, std::memory_order_relaxed);
    inventory.selected.store(capture.selected, std::memory_order_relaxed);
    inventory.buckets.store(capture.buckets, std::memory_order_relaxed);
    inventory.buckets_scanned.store(capture.buckets_scanned, std::memory_order_relaxed);
    inventory.entries.store(capture.entries, std::memory_order_relaxed);
    inventory.entries_scanned.store(capture.entries_scanned, std::memory_order_relaxed);
    inventory.alternatives.store(capture.alternatives, std::memory_order_relaxed);
    inventory.alternatives_scanned.store(capture.alternatives_scanned, std::memory_order_relaxed);
    inventory.bindings.store(capture.bindings, std::memory_order_relaxed);
    inventory.bindings_scanned.store(capture.bindings_scanned, std::memory_order_relaxed);
    inventory.kbm_rows.store(capture.kbm_rows, std::memory_order_relaxed);
    for (size_t i = 0; i < capture.kinds.size(); ++i) inventory.kinds[i].store(capture.kinds[i], std::memory_order_relaxed);
    for (size_t i = 0; i < capture.samples.size(); ++i) {
        const auto store_row = [](auto& destination, const ResolvedRow& row) {
            destination[0].store(row.mapping, std::memory_order_relaxed);
            destination[1].store(row.first, std::memory_order_relaxed);
            destination[2].store(row.second, std::memory_order_relaxed);
            destination[3].store(row.metadata, std::memory_order_relaxed);
        };
        store_row(inventory.samples[i], capture.samples[i]);
        store_row(inventory.kbm_samples[i], capture.kbm_samples[i]);
    }
    inventory.sample_count.store(capture.sample_count, std::memory_order_relaxed);
    inventory.kbm_sample_count.store(capture.kbm_sample_count, std::memory_order_relaxed);
    inventory.revision.fetch_add(1, std::memory_order_release);
}

constexpr uint32_t reference_bucket_limit = 128, reference_entry_limit = 1024;
struct ReferenceCapture {
    bool valid = false, truncated = false;
    uint32_t malformed = 0, buckets = 0, buckets_scanned = 0, total = 0, scanned = 0, kbm_rows = 0;
    std::array<uint64_t, 6> kinds{};
    std::array<std::array<uint32_t, 3>, 8> samples{}, kbm_samples{};
    uint32_t sample_count = 0, kbm_sample_count = 0;
};
struct ReferenceInventory {
    std::atomic<uint64_t> revision{0}, calls{0};
    std::atomic<bool> valid{false}, truncated{false};
    std::atomic<uint32_t> malformed{0}, buckets{0}, buckets_scanned{0}, total{0}, scanned{0}, kbm_rows{0};
    std::array<std::atomic<uint64_t>, 6> kinds{};
    std::array<std::array<std::atomic<uint32_t>, 3>, 8> samples{}, kbm_samples{};
    std::atomic<uint32_t> sample_count{0}, kbm_sample_count{0};
};
std::array<ReferenceInventory, 2> reference_inventories{};

ReferenceCapture capture_reference_dictionary(uint32_t bucket_count, uint32_t entry_count,
    const uint8_t* table, uint32_t bucket_budget, uint32_t entry_budget) {
    ReferenceCapture capture;
    capture.buckets = bucket_count;
    capture.total = entry_count;
    if (capture.buckets > (1u << 20) || (capture.buckets && (capture.buckets & (capture.buckets - 1)))
        || uint64_t{capture.total} > uint64_t{capture.buckets} * 16) {
        ++capture.malformed; return capture;
    }
    if (!capture.buckets) { capture.valid = true; return capture; }
    const auto buckets = std::min(capture.buckets, bucket_budget);
    if (!table || (reinterpret_cast<uintptr_t>(table) & 15u)
        || (buckets && !readable_profile_span(table, size_t{buckets} * 208))) {
        ++capture.malformed; return capture;
    }
    capture.truncated = buckets != capture.buckets;
    uint32_t occupied = 0;
    bool stopped = false;
    for (uint32_t bucket = 0; bucket < buckets && !stopped; ++bucket) {
        ++capture.buckets_scanned;
        const auto block = table + size_t{bucket} * 208;
        for (uint32_t slot = 0; slot < 16; ++slot) {
            if (block[slot] & 0x80u) continue;
            ++occupied;
            if (capture.scanned == entry_budget) {
                capture.truncated = true; stopped = true; break;
            }
            const auto entry = block + 16 + size_t{slot} * 12;
            const std::array<uint32_t, 3> row{observed_field<uint32_t>(entry, 0),
                observed_field<uint32_t>(entry, 4), observed_field<uint32_t>(entry, 8)};
            ++capture.scanned;
            // These two fields are concrete IDs in the loaded reference table,
            // independent of which mapping groups the selected profile uses.
            const auto first = resolved_kind(row[1]), second = resolved_kind(row[2]);
            ++capture.kinds[first]; ++capture.kinds[second];
            if (capture.sample_count < capture.samples.size()) capture.samples[capture.sample_count++] = row;
            if ((first >= 1 && first <= 3) || (second >= 1 && second <= 3)) {
                ++capture.kbm_rows;
                if (capture.kbm_sample_count < capture.kbm_samples.size())
                    capture.kbm_samples[capture.kbm_sample_count++] = row;
            }
        }
    }
    if (occupied > capture.total || (!stopped && buckets == capture.buckets && occupied != capture.total))
        ++capture.malformed;
    capture.valid = capture.malformed == 0;
    return capture;
}

ReferenceCapture capture_resource_references(const void* collection) {
    ReferenceCapture invalid;
    if (!readable_profile_span(collection, sizeof(uintptr_t))) { ++invalid.malformed; return invalid; }
    const auto descriptor = observed_field<const void*>(collection, 0);
    if (!readable_profile_span(descriptor, 48)) { ++invalid.malformed; return invalid; }
    return capture_reference_dictionary(observed_field<uint32_t>(descriptor, 32),
        observed_field<uint32_t>(descriptor, 36), observed_field<const uint8_t*>(descriptor, 40),
        reference_bucket_limit, reference_entry_limit);
}

void publish_reference_inventory(ReferenceInventory& inventory, const ReferenceCapture& capture) {
    inventory.revision.fetch_add(1, std::memory_order_acq_rel);
    inventory.calls.fetch_add(1, std::memory_order_relaxed);
    inventory.valid.store(capture.valid, std::memory_order_relaxed);
    inventory.truncated.store(capture.truncated, std::memory_order_relaxed);
    inventory.malformed.store(capture.malformed, std::memory_order_relaxed);
    inventory.buckets.store(capture.buckets, std::memory_order_relaxed);
    inventory.buckets_scanned.store(capture.buckets_scanned, std::memory_order_relaxed);
    inventory.total.store(capture.total, std::memory_order_relaxed);
    inventory.scanned.store(capture.scanned, std::memory_order_relaxed);
    inventory.kbm_rows.store(capture.kbm_rows, std::memory_order_relaxed);
    for (size_t i = 0; i < capture.kinds.size(); ++i) inventory.kinds[i].store(capture.kinds[i], std::memory_order_relaxed);
    for (size_t i = 0; i < capture.samples.size(); ++i) {
        for (size_t field = 0; field < capture.samples[i].size(); ++field) {
            inventory.samples[i][field].store(capture.samples[i][field], std::memory_order_relaxed);
            inventory.kbm_samples[i][field].store(capture.kbm_samples[i][field], std::memory_order_relaxed);
        }
    }
    inventory.sample_count.store(capture.sample_count, std::memory_order_relaxed);
    inventory.kbm_sample_count.store(capture.kbm_sample_count, std::memory_order_relaxed);
    inventory.revision.fetch_add(1, std::memory_order_release);
}

void publish_resource_references(size_t index, const ReferenceCapture& capture) {
    publish_reference_inventory(reference_inventories[index], capture);
}

constexpr uint32_t override_record_limit = 16, override_bucket_limit = 256, override_entry_limit = 2048;
struct OverrideCapture {
    bool valid = false, partial = false;
    uint32_t malformed = 0, total = 0, scanned = 0, buckets_scanned = 0, entries_scanned = 0;
    uint64_t buckets = 0, entries = 0;
    std::array<uint64_t, 6> kinds{};
    std::array<uint32_t, override_record_limit> hashes{};
    std::array<ReferenceCapture, override_record_limit> records{};
};
struct OverrideInventory {
    std::atomic<uint64_t> revision{0}, calls{0}, buckets{0}, entries{0};
    std::atomic<bool> valid{false}, partial{false};
    std::atomic<uint32_t> malformed{0}, total{0}, scanned{0}, buckets_scanned{0}, entries_scanned{0};
    std::array<std::atomic<uint64_t>, 6> kinds{};
    std::array<std::atomic<uint32_t>, override_record_limit> hashes{};
    std::array<ReferenceInventory, override_record_limit> records{};
};
std::array<OverrideInventory, 2> override_inventories{};

OverrideCapture capture_profile_overrides(const void* collection) {
    OverrideCapture capture;
    if (!readable_profile_span(collection, 24)) { ++capture.malformed; return capture; }
    const auto capacity = observed_field<uint32_t>(collection, 8);
    capture.total = observed_field<uint32_t>(collection, 12);
    const auto records = observed_field<const uint8_t*>(collection, 16);
    if (capture.total > capacity || (capture.total && (!records || (reinterpret_cast<uintptr_t>(records) & 7u)))) {
        ++capture.malformed; return capture;
    }
    const auto count = std::min(capture.total, override_record_limit);
    if (count && !readable_profile_span(records, size_t{count} * 24)) { ++capture.malformed; return capture; }
    capture.partial = count != capture.total;
    for (uint32_t i = 0; i < count; ++i) {
        const auto record = records + size_t{i} * 24;
        capture.hashes[i] = observed_field<uint32_t>(record, 16);
        auto& snapshot = capture.records[i];
        snapshot = capture_reference_dictionary(observed_field<uint32_t>(record, 0),
            observed_field<uint32_t>(record, 4), observed_field<const uint8_t*>(record, 8),
            override_bucket_limit - capture.buckets_scanned, override_entry_limit - capture.entries_scanned);
        ++capture.scanned;
        capture.buckets += snapshot.buckets;
        capture.entries += snapshot.total;
        capture.buckets_scanned += snapshot.buckets_scanned;
        capture.entries_scanned += snapshot.scanned;
        capture.malformed += snapshot.malformed;
        capture.partial |= snapshot.truncated;
        for (size_t kind = 0; kind < snapshot.kinds.size(); ++kind) capture.kinds[kind] += snapshot.kinds[kind];
    }
    capture.valid = capture.malformed == 0;
    return capture;
}

void publish_profile_overrides(size_t index, const OverrideCapture& capture) {
    auto& inventory = override_inventories[index];
    inventory.revision.fetch_add(1, std::memory_order_acq_rel);
    inventory.calls.fetch_add(1, std::memory_order_relaxed);
    inventory.valid.store(capture.valid, std::memory_order_relaxed);
    inventory.partial.store(capture.partial, std::memory_order_relaxed);
    inventory.malformed.store(capture.malformed, std::memory_order_relaxed);
    inventory.total.store(capture.total, std::memory_order_relaxed);
    inventory.scanned.store(capture.scanned, std::memory_order_relaxed);
    inventory.buckets.store(capture.buckets, std::memory_order_relaxed);
    inventory.entries.store(capture.entries, std::memory_order_relaxed);
    inventory.buckets_scanned.store(capture.buckets_scanned, std::memory_order_relaxed);
    inventory.entries_scanned.store(capture.entries_scanned, std::memory_order_relaxed);
    for (size_t kind = 0; kind < capture.kinds.size(); ++kind)
        inventory.kinds[kind].store(capture.kinds[kind], std::memory_order_relaxed);
    for (uint32_t i = 0; i < capture.scanned; ++i) {
        inventory.hashes[i].store(capture.hashes[i], std::memory_order_relaxed);
        publish_reference_inventory(inventory.records[i], capture.records[i]);
    }
    inventory.revision.fetch_add(1, std::memory_order_release);
}

uint8_t apply_profile(void* collection, uint32_t requested, const void* features) {
    InputCallbackScope callback;
    const auto original = reinterpret_cast<uint8_t(*)(void*, uint32_t, const void*)>(original_profile_apply);
    if (!diagnostics_enabled && !profile_ab_armed.load(std::memory_order_acquire))
        return original(collection, requested, features);
    const auto address = reinterpret_cast<uintptr_t>(collection);
    const auto first = reinterpret_cast<uintptr_t>(data(0xab77b90)) + 320;
    const int index = address == first ? 0 : address == first + 208 ? 1 : -1;
    ProfileCapture capture;
    if (index >= 0) capture = capture_profiles(collection);
    else profile_unknown_collection.fetch_add(1, std::memory_order_relaxed);
    const auto effective = profile_ab_argument(index, requested, capture);
    const auto result = reinterpret_cast<uint8_t(*)(void*, uint32_t, const void*)>(original_profile_apply)
        (collection, effective, features);
    if (!diagnostics_enabled) return result;
    if (index >= 0) {
        // Resolved alternatives are inspected after the native profile rebuild,
        // while its caller still owns the manager lock and resource lifetime.
        publish_resolved_inventory(static_cast<size_t>(index), capture_resolved_bindings(collection));
        publish_resource_references(static_cast<size_t>(index), capture_resource_references(collection));
        publish_profile_overrides(static_cast<size_t>(index), capture_profile_overrides(collection));
        auto& inventory = profile_inventories[static_cast<size_t>(index)];
        // The owning native lock serializes writers. Status readers use only
        // atomics and mark a snapshot incoherent if this publication overlaps.
        inventory.revision.fetch_add(1, std::memory_order_acq_rel);
        inventory.calls.fetch_add(1, std::memory_order_relaxed);
        if (!capture.valid) inventory.bad.fetch_add(1, std::memory_order_relaxed);
        inventory.requested.store(requested, std::memory_order_relaxed);
        inventory.effective.store(effective, std::memory_order_relaxed);
        inventory.selected.store(observed_field<uint32_t>(collection, 72), std::memory_order_relaxed);
        inventory.result.store(result != 0, std::memory_order_relaxed);
        inventory.valid.store(capture.valid, std::memory_order_relaxed);
        inventory.partial.store(capture.partial, std::memory_order_relaxed);
        inventory.buckets.store(capture.buckets, std::memory_order_relaxed);
        inventory.scanned.store(capture.scanned, std::memory_order_relaxed);
        inventory.declared.store(capture.declared, std::memory_order_relaxed);
        inventory.found.store(capture.found, std::memory_order_relaxed);
        inventory.kept.store(capture.valid ? capture.kept : 0, std::memory_order_relaxed);
        for (size_t i = 0; i < capture.hashes.size(); ++i)
            inventory.hashes[i].store(capture.hashes[i], std::memory_order_relaxed);
        inventory.revision.fetch_add(1, std::memory_order_release);
    }
    return result;
}

struct BindingContext {
    const void* pointer = nullptr;
    uint16_t id = 0xffffu;
    std::array<uint64_t, 3> masks{};
};
thread_local const BindingContext* binding_context = nullptr;
std::atomic<uint64_t> binding_context_calls{0}, binding_eligible_empty{0}, binding_eligible_bad_list{0};
std::atomic<uint64_t> binding_context_zero{0}, binding_context_sum{0};
std::atomic<uint64_t> binding_context_bad{0}, binding_context_post_nonzero{0}, binding_context_max_contention{0};
std::atomic<uint32_t> binding_context_max{0};
std::array<std::atomic<uint64_t>, 8> binding_context_samples{}, binding_eligible_ids{};
std::atomic<uint64_t> binding_context_sample_overflow{0}, binding_eligible_id_overflow{0};
std::atomic<uint64_t> binding_eligible_total{0}, binding_eligible_yes{0}, binding_eligible_no{0}, binding_eligible_other_only{0};

// Fixed slots retain the first eight distinct context IDs or raw physical IDs.
// These are independent diagnostic scalars, not a transactional game snapshot.
void observe_context_size(const BindingContext& snapshot) {
    if (!snapshot.pointer) { binding_context_bad.fetch_add(1, std::memory_order_relaxed); return; }
    const auto count = observed_field<uint32_t>(snapshot.pointer, 4);
    (count ? binding_context_nonzero : binding_context_zero).fetch_add(1, std::memory_order_relaxed);
    binding_context_sum.fetch_add(count, std::memory_order_relaxed);
    if (count > observed_field<uint32_t>(snapshot.pointer, 0)
        || (count && !observed_field<uintptr_t>(snapshot.pointer, 8)))
        binding_context_bad.fetch_add(1, std::memory_order_relaxed);
    auto maximum = binding_context_max.load(std::memory_order_relaxed);
    for (unsigned attempt = 0; attempt < 8 && maximum < count; ++attempt) {
        if (binding_context_max.compare_exchange_strong(maximum, count, std::memory_order_relaxed)) break;
    }
    if (maximum < count && binding_context_max.load(std::memory_order_relaxed) < count)
        binding_context_max_contention.fetch_add(1, std::memory_order_relaxed);
    const auto key = uint64_t{snapshot.id} + 1;
    const auto packed = (key << 32) | count;
    for (auto& slot : binding_context_samples) {
        auto existing = slot.load(std::memory_order_relaxed);
        if ((existing >> 32) == key) { slot.store(packed, std::memory_order_relaxed); return; }
        if (!existing && slot.compare_exchange_strong(existing, packed, std::memory_order_relaxed)) return;
        if ((existing >> 32) == key) { slot.store(packed, std::memory_order_relaxed); return; }
    }
    binding_context_sample_overflow.fetch_add(1, std::memory_order_relaxed);
}

void observe_eligible_id(uint32_t id) {
    const auto key = uint64_t{id} + 1;
    for (auto& slot : binding_eligible_ids) {
        auto existing = slot.load(std::memory_order_relaxed);
        if (existing == key) return;
        if (!existing && slot.compare_exchange_strong(existing, key, std::memory_order_relaxed)) return;
        if (existing == key) return;
    }
    binding_eligible_id_overflow.fetch_add(1, std::memory_order_relaxed);
}
struct BindingWatch {
    std::atomic<uint64_t> eligible_yes{0}, eligible_no{0}, eligible_mixed{0};
    std::atomic<uint64_t> associations{0}, association_changed{0}, selections{0};
    std::atomic<uint32_t> id{0xffffffffu}, context{0xffffu}, list_count{0}, list_kind{2};
    std::array<std::atomic<uint64_t>, 3> masks{};
    std::atomic<uint32_t> primary{0}, secondary{0}, state{0}, flags{0}, order{0}, serial{0};
    std::atomic<uintptr_t> binding{0}, selected{0};
};
std::array<BindingWatch, 3> binding_watches{};

int binding_watch_index(uint32_t id) {
    if (id < 255) return 0;
    if ((id & 0xf000u) == 0x1000u) return 1;
    if ((id & 0xf000u) == 0x2000u) return 2;
    return -1;
}

BindingContext observed_context(const void* context) {
    BindingContext result;
    result.pointer = context;
    if (context) {
        result.id = observed_field<uint16_t>(context, 300);
        for (size_t i = 0; i < result.masks.size(); ++i)
            result.masks[i] = observed_field<uint64_t>(context, 304 + static_cast<ptrdiff_t>(i * 8));
    }
    return result;
}

void observe_binding_context(BindingWatch& watch, const BindingContext* context) {
    watch.context.store(context ? context->id : 0xffffu, std::memory_order_relaxed);
    for (size_t i = 0; i < watch.masks.size(); ++i)
        watch.masks[i].store(context ? context->masks[i] : 0, std::memory_order_relaxed);
}

// Distinct values seen, for mapping the title's binding rows and other devices'
// physical tokens. Bounded sets; overflow is counted, never blocks.
template<size_t N> struct DistinctSet {
    std::array<std::atomic<uint64_t>, N> slots{};
    std::atomic<uint64_t> overflow{0};

    void add(uint64_t value) {

        const auto key = value + 1;
        for (auto& slot : slots) {
            auto existing = slot.load(std::memory_order_relaxed);
            if (existing == key) return;
            if (!existing && slot.compare_exchange_strong(existing, key, std::memory_order_relaxed)) return;
            if (existing == key) return;
        }
        overflow.fetch_add(1, std::memory_order_relaxed);
    }

    void print(std::ostringstream& text, const char* name) const {

        text << ' ' << name << "=[" << std::hex;
        for (const auto& slot : slots) {
            const auto key = slot.load(std::memory_order_relaxed);
            if (key) text << (key - 1) << ',';
        }
        text << std::dec << "] " << name << "_overflow=" << overflow.load();
    }
};
DistinctSet<160> descriptor_rows;
DistinctSet<64> other_device_tokens;

DistinctSet<64> patched_actions;
DistinctSet<64> dirty_elements;
DistinctSet<64> selected_ids;

// Keyboard/mouse rows per logical action. A binding's action index (binding+24)
// selects a name hash from the title's 858-entry table (146191240); the layout
// gives the PC keys for that hash. A binding descriptor is {u32, u32 count,
// rows*}; a row is {primary, secondary (0xF000 none), extra}, where the extra
// low byte of an analogue row selects the whole axis (0) or one half (1, 2).
constexpr size_t action_names_rva = 0x6191240;
constexpr uint32_t action_count = 858;

// A descriptor is a 32-byte item of the title's mapping resource, shared by
// every action that uses the same pad input; bindings depend on the item's
// address, so items are extended in place. A shared item gets the keys of all
// its actions, making each key behave as the pad input it extends. Extended
// rows come from the title's allocator, so a resource release can free them.
struct ExtendedItem {
    uint32_t* item = nullptr;
    uint32_t count = 0;
    int32_t* rows = nullptr;
    int32_t* extended = nullptr;
    std::vector<uint32_t> actions;
};
std::mutex patch_mutex;
std::vector<ExtendedItem> extended_items;
std::atomic<uint64_t> descriptors_patched{0}, descriptor_rows_added{0}, descriptors_restored{0};
std::atomic<uint64_t> descriptors_unwritable{0}, rebuilds_queued{0}, items_shared{0};
bool bindings_switched_off = false;

bool keyboard_bindings_enabled() {
    const auto snapshot = current_settings();
    return !movie_motion_test && !bindings_switched_off && snapshot && snapshot->settings.enabled
        && snapshot->settings.input.keyboard_mouse_bindings;
}

bool writable(const void* address, size_t bytes) {

    MEMORY_BASIC_INFORMATION info{};
    if (!VirtualQuery(address, &info, sizeof(info)) || info.State != MEM_COMMIT) return false;
    const auto end = static_cast<const uint8_t*>(info.BaseAddress) + info.RegionSize;
    const auto protect = info.Protect & 0xff;
    return static_cast<const uint8_t*>(address) + bytes <= end
        && (protect == PAGE_READWRITE || protect == PAGE_EXECUTE_READWRITE);
}

void extend_item(uint32_t* item, uint32_t action) {

    if (!item || !action) return;
    if (!writable(item, 16)) { descriptors_unwritable.fetch_add(1, std::memory_order_relaxed); return; }
    auto& rows_field = *reinterpret_cast<int32_t**>(item + 2);
    std::lock_guard<std::mutex> lock(patch_mutex);
    ExtendedItem* entry = nullptr;
    for (auto& candidate : extended_items) {
        if (candidate.item == item && rows_field == candidate.extended) { entry = &candidate; break; }
    }
    if (entry && std::find(entry->actions.begin(), entry->actions.end(), action) != entry->actions.end()) return;
    const auto base_count = entry ? entry->count : item[1];
    const auto base_rows = entry ? entry->rows : rows_field;
    if (!base_rows || base_count == 0 || base_count > 64) return;

    // Key rows take the extra word of the item's pad row, so a one-sided input
    // stays one-sided; a layout half selects one side of a whole axis.
    int32_t extra = base_rows[2];
    for (uint32_t i = 0; i < base_count; ++i) {
        if (static_cast<uint32_t>(base_rows[i * 3 + 1]) == 0xf000u
            && (static_cast<uint32_t>(base_rows[i * 3]) & 0xf000u) == 0x3000u) { extra = base_rows[i * 3 + 2]; break; }
    }
    const auto current_count = entry ? item[1] : base_count;
    const auto current_rows = entry ? entry->extended : base_rows;
    std::vector<int32_t> rows(current_rows, current_rows + current_count * 3);
    for (const auto& key : kbm_layout) {
        if (key.action != action) continue;
        if (key.half && (extra & 0xff) != 0) continue;
        const auto key_extra = key.half ? (extra & ~0xff) | key.half : extra;
        bool present = false;
        for (size_t i = 0; i < rows.size(); i += 3)
            present = present || (rows[i] == static_cast<int32_t>(key.key) && rows[i + 2] == key_extra);
        if (!present) rows.insert(rows.end(), {static_cast<int32_t>(key.key), 0xf000, key_extra});
    }
    const auto added = static_cast<uint32_t>(rows.size() / 3) - current_count;
    if (!entry && !added) return;
    if (entry) items_shared.fetch_add(1, std::memory_order_relaxed);
    if (!entry) {
        extended_items.push_back({item, base_count, base_rows, nullptr, {}});
        entry = &extended_items.back();
    }
    entry->actions.push_back(action);
    patched_actions.add(action);
    if (!added) return;

    const auto storage = native<int32_t*(*)(uint64_t, uint64_t)>(title_alloc_rva)(8, rows.size() * sizeof(int32_t));
    if (!storage) return;
    std::copy(rows.begin(), rows.end(), storage);
    // Each array begins with the item's original rows, so a reader that pairs
    // either count with either pointer stays in bounds.
    entry->extended = storage;
    rows_field = storage;
    item[1] = static_cast<uint32_t>(rows.size() / 3);
    descriptors_patched.fetch_add(1, std::memory_order_relaxed);
    descriptor_rows_added.fetch_add(added, std::memory_order_relaxed);
}

bool restore_items() {

    std::lock_guard<std::mutex> lock(patch_mutex);
    const bool any = !extended_items.empty();
    for (auto& entry : extended_items) {
        if (!entry.item || !writable(entry.item, 16)) continue;
        auto& rows_field = *reinterpret_cast<int32_t**>(entry.item + 2);
        if (rows_field != entry.extended) continue;
        entry.item[1] = entry.count;
        rows_field = entry.rows;
        descriptors_restored.fetch_add(1, std::memory_order_relaxed);
    }
    extended_items.clear();
    return any;
}

// LOOK_LR/LOOK_UD whole-axis right-stick rows take the mouse axis as their
// secondary physical ID, in place, so the title's own binding publishes the
// mouse value as the look action; rows keep their count and storage.
struct LookAxis { uint32_t action, stick, mouse; };
constexpr LookAxis look_axes[] = {{0xa987235f, 0x3012, 0x100a}, {0xd2047988, 0x3013, 0x100b}};
struct LookRow { int32_t* row; int32_t secondary; };
std::vector<LookRow> look_rows;
std::atomic<uint64_t> look_rows_bound{0}, look_rows_restored{0}, look_rows_unwritable{0}, look_items_seen{0};
std::atomic<uint64_t> look_rows_appended{0};
std::array<std::array<std::atomic<uint64_t>, 8>, 2> look_item_rows{};

bool native_look_enabled() {
    const auto snapshot = current_settings();
    return !movie_motion_test && snapshot && snapshot->settings.enabled && snapshot->settings.input.native_mouse;
}

bool is_look_action(uint32_t action) {
    return std::any_of(std::begin(look_axes), std::end(look_axes),
        [action](const LookAxis& candidate) { return candidate.action == action; });
}

// Returns false when the item has no whole-axis stick row to take the mouse.
bool bind_look_item(uint32_t* item, uint32_t action) {

    const auto axis = std::find_if(std::begin(look_axes), std::end(look_axes),
        [action](const LookAxis& candidate) { return candidate.action == action; });
    if (!item || axis == std::end(look_axes) || !writable(item, 16)) return true;

    const auto count = item[1];
    const auto rows = *reinterpret_cast<int32_t**>(item + 2);
    if (!rows || count == 0 || count > 64) return true;
    look_items_seen.fetch_add(1, std::memory_order_relaxed);
    auto& seen = look_item_rows[static_cast<size_t>(axis - std::begin(look_axes))];
    for (uint32_t i = 0; i < count && i < seen.size(); ++i) {
        const auto row = rows + i * 3;
        uint64_t expected = 0;
        seen[i].compare_exchange_strong(expected, (uint64_t{static_cast<uint32_t>(row[0]) & 0xfffffu} << 44)
            | (uint64_t{static_cast<uint32_t>(row[1]) & 0xfffffu} << 24) | (static_cast<uint32_t>(row[2]) & 0xffffffu),
            std::memory_order_relaxed);
    }
    if (!writable(rows, count * 12)) { look_rows_unwritable.fetch_add(1, std::memory_order_relaxed); return false; }

    std::lock_guard<std::mutex> lock(patch_mutex);
    bool bound = false;
    for (uint32_t i = 0; i < count; ++i) {
        const auto row = rows + i * 3;
        if (static_cast<uint32_t>(row[1]) == axis->mouse) { bound = true; continue; }
        if (static_cast<uint32_t>(row[0]) != axis->stick || static_cast<uint32_t>(row[1]) != 0xf000u || (row[2] & 0xff) != 0)
            continue;
        look_rows.push_back({row, row[1]});
        row[1] = static_cast<int32_t>(axis->mouse);
        look_rows_bound.fetch_add(1, std::memory_order_relaxed);
        bound = true;
    }
    return bound;
}

bool restore_look_rows() {

    std::lock_guard<std::mutex> lock(patch_mutex);
    if (look_rows.empty()) return false;

    for (const auto& entry : look_rows) {
        if (!writable(entry.row, 12)) continue;
        for (const auto& axis : look_axes) {
            if (static_cast<uint32_t>(entry.row[1]) != axis.mouse) continue;
            entry.row[1] = entry.secondary;
            look_rows_restored.fetch_add(1, std::memory_order_relaxed);
        }
    }
    look_rows.clear();
    return true;
}

// Both static pad objects rebuild their mappings through the title's own queue.
void queue_rebuilds() {

    for (const auto pad : {size_t{0xab778d0}, size_t{0xab7b190}}) {
        native<intptr_t(*)(void*)>(0x2231c80)(data(pad));
        rebuilds_queued.fetch_add(1, std::memory_order_relaxed);
    }
}

// A binding context is one logical action (action index at context+300); the
// title creates its bindings from 32-byte resource items, sizing each binding by
// its item's row count. Items are extended here, before creation, so every
// binding the title builds already carries the keyboard/mouse rows.
void create_bindings(void* context, const void* sources) {

    InputCallbackScope callback;
    const bool bind_keys = keyboard_bindings_enabled(), bind_look = native_look_enabled();
    if (context && sources && (bind_keys || bind_look)) {
        const auto index = observed_field<uint16_t>(context, 300);
        const auto names = static_cast<const uint32_t*>(data(action_names_rva));
        const auto count = observed_field<uint32_t>(sources, 4);
        const auto entries = observed_field<const uint8_t*>(sources, 8);
        for (uint32_t i = 0; index < action_count && entries && i < count && i < 64; ++i) {
            const auto set = *reinterpret_cast<const uint8_t* const*>(entries + i * 24 + 8);
            if (!set) continue;
            const auto items = *reinterpret_cast<uint8_t* const*>(set + 8);
            const auto item_count = *reinterpret_cast<const uint32_t*>(set + 4);
            for (uint32_t j = 0; items && j < item_count && j < 64; ++j) {
                const auto item = reinterpret_cast<uint32_t*>(items + j * 32);
                const auto action = names[index];
                const bool look_unbound = bind_look && !bind_look_item(item, action);
                if (bind_keys || (look_unbound && is_look_action(action))) {
                    if (!bind_keys) look_rows_appended.fetch_add(1, std::memory_order_relaxed);
                    extend_item(item, action);
                }
            }
        }
    }
    reinterpret_cast<void(*)(void*, const void*)>(original_create_bindings)(context, sources);
}

uintptr_t process_binding_context(void* context) {
    InputCallbackScope callback;
    const auto snapshot = observed_context(context);
    struct Restore {
        const BindingContext* previous;
        ~Restore() { binding_context = previous; }
    } restore{binding_context};
    binding_context = &snapshot;
    binding_context_calls.fetch_add(1, std::memory_order_relaxed);
    observe_context_size(snapshot);
    const auto result = reinterpret_cast<uintptr_t(*)(void*)>(original_binding_context)(context);
    if (context && observed_field<uint32_t>(context, 4))
        binding_context_post_nonzero.fetch_add(1, std::memory_order_relaxed);
    return result;
}

struct BindingIdList { uint32_t capacity, count; std::array<uint32_t, 32> ids; };
static_assert(sizeof(BindingIdList) == 136);

bool eligible_binding(void* context, const BindingIdList* list) {
    InputCallbackScope callback;
    binding_eligible_total.fetch_add(1, std::memory_order_relaxed);
    std::array<bool, 3> watched{};
    std::array<uint32_t, 3> watched_ids{};
    uint32_t count = 0;
    bool bad_list = !list, other = false;
    if (list) {
        const auto capacity = observed_field<uint32_t>(list, 0);
        count = observed_field<uint32_t>(list, 4);
        bad_list = count > 32 || count > capacity;
        if (!bad_list) {
            for (uint32_t i = 0; i < count; ++i) {
                const auto id = observed_field<uint32_t>(list, 8 + static_cast<ptrdiff_t>(i * 4));
                observe_eligible_id(id);
                const auto index = binding_watch_index(id);
                if (index < 0) other = true;
                else {
                    watched[static_cast<size_t>(index)] = true;
                    watched_ids[static_cast<size_t>(index)] = id;
                }
            }
        }
    }
    const auto snapshot = binding_context && binding_context->pointer == context
        ? *binding_context : observed_context(context);
    const auto result = reinterpret_cast<bool(*)(void*, const BindingIdList*)>(original_binding_eligible)(context, list);
    (result ? binding_eligible_yes : binding_eligible_no).fetch_add(1, std::memory_order_relaxed);
    if (bad_list) binding_eligible_bad_list.fetch_add(1, std::memory_order_relaxed);
    else if (!count) binding_eligible_empty.fetch_add(1, std::memory_order_relaxed);
    else if (other && !watched[0] && !watched[1] && !watched[2])
        binding_eligible_other_only.fetch_add(1, std::memory_order_relaxed);
    unsigned categories = other ? 1u : 0u;
    for (const auto present : watched) categories += present ? 1u : 0u;
    for (size_t i = 0; i < watched.size(); ++i) {
        if (!watched[i]) continue;
        auto& watch = binding_watches[i];
        (result ? watch.eligible_yes : watch.eligible_no).fetch_add(1, std::memory_order_relaxed);
        if (categories > 1) watch.eligible_mixed.fetch_add(1, std::memory_order_relaxed);
        watch.id.store(watched_ids[i], std::memory_order_relaxed);
        watch.list_count.store(count, std::memory_order_relaxed);
        observe_binding_context(watch, &snapshot);
    }
    return result;
}

uintptr_t associate_binding(void* physical, void* list, void* binding) {
    InputCallbackScope callback;
    const auto id = physical ? observed_field<uint32_t>(physical, -8) : 0xffffffffu;
    const auto index = binding_watch_index(id);
    const auto before_primary = physical && index >= 0 ? observed_field<uint32_t>(physical, 4) : 0;
    const auto before_secondary = physical && index >= 0 ? observed_field<uint32_t>(physical, 20) : 0;
    const auto result = reinterpret_cast<uintptr_t(*)(void*, void*, void*)>(original_binding_associate)(physical, list, binding);
    if (physical && index >= 0) {
        auto& watch = binding_watches[static_cast<size_t>(index)];
        const auto primary = observed_field<uint32_t>(physical, 4);
        const auto secondary = observed_field<uint32_t>(physical, 20);
        watch.associations.fetch_add(1, std::memory_order_relaxed);
        if (primary != before_primary || secondary != before_secondary)
            watch.association_changed.fetch_add(1, std::memory_order_relaxed);
        watch.id.store(id, std::memory_order_relaxed);
        watch.list_kind.store(list == physical ? 0u : list == static_cast<uint8_t*>(physical) + 16 ? 1u : 2u,
            std::memory_order_relaxed);
        watch.primary.store(primary, std::memory_order_relaxed);
        watch.secondary.store(secondary, std::memory_order_relaxed);
        watch.binding.store(reinterpret_cast<uintptr_t>(binding), std::memory_order_relaxed);
        if (binding) {
            watch.state.store(observed_field<uint32_t>(binding, 28), std::memory_order_relaxed);
            watch.flags.store(observed_field<uint8_t>(binding, 64) | (uint32_t{observed_field<uint8_t>(binding, 65)} << 8),
                std::memory_order_relaxed);
            watch.order.store(observed_field<uint32_t>(binding, 24), std::memory_order_relaxed);
        }
        observe_binding_context(watch, binding_context);
    }
    return result;
}

// An element whose value changed marks its bindings for evaluation; the
// element's physical ID sits 8 bytes before the record passed here.
uintptr_t mark_element(void* element) {

    InputCallbackScope callback;
    if (element) dirty_elements.add(observed_field<uint32_t>(element, -8));
    return reinterpret_cast<uintptr_t(*)(void*)>(original_mark_element)(element);
}

void select_binding(uint32_t id, void* physical, uint32_t serial) {
    InputCallbackScope callback;
    selected_ids.add(id);
    reinterpret_cast<void(*)(uint32_t, void*, uint32_t)>(original_binding_select)(id, physical, serial);
    const auto index = binding_watch_index(id);
    if (physical && index >= 0) {
        auto& watch = binding_watches[static_cast<size_t>(index)];
        watch.selections.fetch_add(1, std::memory_order_relaxed);
        watch.id.store(id, std::memory_order_relaxed);
        watch.secondary.store(observed_field<uint32_t>(physical, 20), std::memory_order_relaxed);
        watch.selected.store(observed_field<uintptr_t>(physical, 32), std::memory_order_relaxed);
        watch.serial.store(observed_field<uint32_t>(physical, 88), std::memory_order_relaxed);
        observe_binding_context(watch, binding_context);
    }
}

// Binding descriptor rows are {primary, secondary (0xF000 none), extra}; the
// output is the binding's unique physical ID list (capacity 32).
void physical_ids(uint32_t count, const int32_t* rows, void* out) {

    InputCallbackScope callback;
    for (uint32_t i = 0; rows && i < count && i < 16; ++i) {
        const auto row = rows + i * 3;
        descriptor_rows.add((uint64_t{static_cast<uint32_t>(row[0]) & 0xfffffu} << 44)
            | (uint64_t{static_cast<uint32_t>(row[1]) & 0xfffffu} << 24) | (static_cast<uint32_t>(row[2]) & 0xffffffu));
    }
    reinterpret_cast<void(*)(uint32_t, const int32_t*, void*)>(original_physical_ids)(count, rows, out);
}

struct NativeEvent { uint32_t token, flags, reserved; float value; };

// Keyboard/mouse inputs also drive the pad element they stand for. The mapper
// finds an element by physical ID alone, so a record that keeps the KBM device
// index but names a pad element reaches every binding of that pad input; the
// title's bindings, items and action storage stay as built.
struct PadAlias { uint32_t key, pad; };
constexpr PadAlias pad_aliases[] = {
    {0x0d, 0x3006}, {0x08, 0x3005}, {0x1b, 0x300f}, {0x09, 0x300e}, {'F', 0x3004}, {'R', 0x3007},
    {'Q', 0x3008}, {'E', 0x300b}, {0xa0, 0x300a}, {'C', 0x300d},
    {0x26, 0x3000}, {0x27, 0x3001}, {0x28, 0x3002}, {0x25, 0x3003},
    {0x1000, 0x300c}, {0x1001, 0x3009},
};
struct AxisAlias { uint32_t axis, positive, negative; };
constexpr AxisAlias axis_aliases[] = {{0x3010, 'D', 'A'}, {0x3011, 'S', 'W'}};
std::array<bool, 255> alias_keys{};
std::atomic<uint64_t> alias_records{0}, alias_axis_records{0};

bool keyboard_aliases_enabled() {
    const auto snapshot = current_settings();
    return !movie_motion_test && snapshot && snapshot->settings.enabled && snapshot->settings.input.keyboard_mouse_aliases;
}

// Caller holds the mapper lock and has queued the original record.
void queue_aliases(void* manager, const NativeEvent& event) {

    const auto original = reinterpret_cast<intptr_t(*)(void*, const NativeEvent*)>(original_mapper);
    const auto id = event.token >> 8;
    const auto device = event.token & 0xffu;
    for (const auto& alias : pad_aliases) {
        if (alias.key != id) continue;
        NativeEvent copy = event;
        copy.token = (alias.pad << 8) | device;
        original(manager, &copy);
        alias_records.fetch_add(1, std::memory_order_relaxed);
    }
    if ((id == 0x1000 || id == 0x1001) && (event.flags & 12u) != 0) {
        const auto bit = 1u << (id - 0x1000);
        if (event.flags & 4u) menu_buttons.fetch_or(bit, std::memory_order_acq_rel);
        else menu_buttons.fetch_and(~bit, std::memory_order_acq_rel);
    }
    if ((id == 0x1008 || id == 0x1009) && event.value != 0.0f) {
        const auto notches = std::max(1u, static_cast<uint32_t>(std::fabs(event.value) + 0.5f));
        menu_wheel_pending[id - 0x1008].fetch_add(notches, std::memory_order_acq_rel);
    }
    if (id >= alias_keys.size() || (event.flags & 12u) == 0) return;
    alias_keys[id] = (event.flags & 4u) != 0;
    for (const auto& axis : axis_aliases) {
        if (id != axis.positive && id != axis.negative) continue;
        const float value = (alias_keys[axis.positive] ? 1.0f : 0.0f) - (alias_keys[axis.negative] ? 1.0f : 0.0f);
        const NativeEvent record{(axis.axis << 8) | device, value != 0.0f ? 7u : 11u, 0, value};
        original(manager, &record);
        alias_axis_records.fetch_add(1, std::memory_order_relaxed);
    }
}

intptr_t mapper(void* manager, const NativeEvent* event) {
    InputCallbackScope callback;
    const auto index = observed_device_index.load(std::memory_order_acquire);
    const auto id = event ? event->token >> 8 : 0xffffffffu;
    const auto known_mouse = std::find(mouse_ids.begin(), mouse_ids.end(), id) != mouse_ids.end();
    if (event && (event->token & 0xffu) != index && (event->flags & 12u) != 0)
        other_device_tokens.add((uint64_t{event->token} << 8) | (event->flags & 0xffu));
    const auto matching = event && index <= 31 && manager == data(0xab77b90)
        && (event->token & 0xffu) == index && (id < physical_keys.size() || known_mouse);
    if (!matching) return reinterpret_cast<intptr_t(*)(void*, const NativeEvent*)>(original_mapper)(manager, event);
    NativeGuard lock(static_cast<uint8_t*>(manager) + 8);
    const auto before = *reinterpret_cast<volatile uint16_t*>(static_cast<uint8_t*>(manager) + 9912);
    const auto result = reinterpret_cast<intptr_t(*)(void*, const NativeEvent*)>(original_mapper)(manager, event);
    if (keyboard_aliases_enabled()) queue_aliases(manager, *event);
    if (*reinterpret_cast<volatile uint16_t*>(static_cast<uint8_t*>(manager) + 9912) != before) {
        if (id < physical_keys.size()) {
            if ((event->flags & 4u) != 0) queued_keyboard_down.fetch_add(1, std::memory_order_relaxed);
            if ((event->flags & 8u) != 0) queued_keyboard_up.fetch_add(1, std::memory_order_relaxed);
        } else if (id >= 0x1000 && id <= 0x1004) {
            if ((event->flags & 4u) != 0) queued_mouse_down.fetch_add(1, std::memory_order_relaxed);
            if ((event->flags & 8u) != 0) queued_mouse_up.fetch_add(1, std::memory_order_relaxed);
        } else if (id == 0x100a || id == 0x100b) {
            (event->value != 0.0f ? queued_mouse_axis_nonzero : queued_mouse_axis_zero)
                .fetch_add(1, std::memory_order_relaxed);
        } else if (id == 0x2000 || id == 0x2001) {
            (event->value != 0.0f ? queued_cursor_nonzero : queued_cursor_zero)
                .fetch_add(1, std::memory_order_relaxed);
        }
    }
    return result;
}
}

void initialize(uintptr_t base) {
    base_address = base;
    movie_image_size.store(read_movie_image_size(base), std::memory_order_relaxed);
    diagnostics_enabled = startup_flag("VICTORY_NATIVE_INPUT_DIAGNOSTICS");
    initialize_profile_ab();
    char enabled[2]{};
    movie_motion_test = GetEnvironmentVariableA("VICTORY_NATIVE_INPUT_MOVIE_MOTION_TEST", enabled, sizeof(enabled)) == 1
        && enabled[0] == '1';
    char no_bindings[2]{};
    bindings_switched_off = GetEnvironmentVariableA("VICTORY_NATIVE_INPUT_BINDINGS", no_bindings, sizeof(no_bindings)) == 1
        && no_bindings[0] == '0';
#ifndef VICTORY_INPUT_TEST
    host_source_query = reinterpret_cast<HostSourceQuery>(
        GetProcAddress(GetModuleHandleW(nullptr), "VictoryInputSourceQuery"));
    host_keyboard_pad = reinterpret_cast<HostKeyboardPad>(
        GetProcAddress(GetModuleHandleW(nullptr), "VictoryInputSetKeyboardPad"));
#endif
}

void request_disable() noexcept {
    // Cancel future A/B substitutions. Already selected native profile state is
    // retained; restoring it requires the title owner or a fresh test process.
    profile_ab_armed.store(false, std::memory_order_release);
    const auto generation = disable_requested.fetch_add(1, std::memory_order_acq_rel) + 1;
    bridge_stamp.store(0xffffffffu, std::memory_order_release);
    std::unique_lock<std::recursive_mutex> lock(update_gate, std::try_to_lock);
    if (lock.owns_lock() && !native_work.load(std::memory_order_acquire)) {
        disable_applied.store(generation, std::memory_order_release);
    }
}

bool drained() noexcept {
    return !movie_motion_in_flight.load(std::memory_order_acquire) && !native_work.load(std::memory_order_acquire)
        && disable_applied.load(std::memory_order_acquire) == disable_requested.load(std::memory_order_acquire);
}

std::vector<Hook> hooks_base();

namespace {
// Opt-in trace of the title code that reads the look actions: VICTORY_NATIVE_INPUT_TRACE_LOOK=1
// installs the two value-getter hooks; without it they are never installed.
bool look_trace = false;
void* original_look_norm = nullptr;
void* original_look_value = nullptr;
std::array<std::atomic<uintptr_t>, 2> look_components{};
struct LookCaller { std::atomic<uint32_t> key{0}; std::atomic<uint64_t> reads{0}; };
std::array<LookCaller, 32> look_callers{};
std::atomic<uint64_t> look_callers_dropped{0};

void capture_look_components(uint8_t* mapper) {

    if (!look_trace) return;

    for (size_t axis = 0; axis < 2; ++axis) {
        ActionId id;
        const auto state = action_state(mapper, action_look_lr + axis, id);
        look_components[axis].store(state ? reinterpret_cast<uintptr_t>(state) + 0xd0 : 0, std::memory_order_relaxed);
    }
}

void note_look_reader(const void* component, uintptr_t return_address, uint32_t getter) {

    const auto address = reinterpret_cast<uintptr_t>(component);
    if (!address) return;
    const int axis = address == look_components[0].load(std::memory_order_relaxed) ? 0
        : address == look_components[1].load(std::memory_order_relaxed) ? 1 : -1;
    if (axis < 0) return;
    const auto rva = movie_module_rva(return_address, 1);
    if (!rva || *rva >= 0x10000000u) return;

    const uint32_t key = *rva | (static_cast<uint32_t>(axis) << 28) | (getter << 29) | 0x80000000u;
    for (auto& slot : look_callers) {
        auto current = slot.key.load(std::memory_order_relaxed);
        if (current == 0 && slot.key.compare_exchange_strong(current, key, std::memory_order_relaxed)) current = key;
        if (current == key) { slot.reads.fetch_add(1, std::memory_order_relaxed); return; }
    }
    look_callers_dropped.fetch_add(1, std::memory_order_relaxed);
}

float look_norm(void* component, uint32_t frame) {

    InputCallbackScope callback;
    note_look_reader(component, reinterpret_cast<uintptr_t>(_ReturnAddress()), 0);
    return reinterpret_cast<float(*)(void*, uint32_t)>(original_look_norm)(component, frame);
}

float look_value(void* component, uint32_t mode, uint32_t frame) {

    InputCallbackScope callback;
    note_look_reader(component, reinterpret_cast<uintptr_t>(_ReturnAddress()), 1);
    return reinterpret_cast<float(*)(void*, uint32_t, uint32_t)>(original_look_value)(component, mode, frame);
}

void look_trace_status(std::ostringstream& text) {

    text << "look_trace enabled=" << look_trace << " dropped=" << look_callers_dropped.load()
         << std::hex << " lr_component=0x" << look_components[0].load() << " ud_component=0x" << look_components[1].load();
    for (const auto& slot : look_callers) {
        const auto key = slot.key.load(std::memory_order_relaxed);
        if (!key) continue;
        text << " [" << ((key >> 28) & 1 ? "ud" : "lr") << ((key >> 29) & 1 ? " value" : " norm")
             << " caller=0x" << (0x140000000ull + (key & 0x0fffffffu)) << " reads=" << std::dec << slot.reads.load() << std::hex << "]";
    }
    text << std::dec << '\n';
}
}

std::vector<Hook> hooks() {

    char trace_setting[2]{};
    look_trace = GetEnvironmentVariableA("VICTORY_NATIVE_INPUT_TRACE_LOOK", trace_setting, sizeof(trace_setting)) == 1
        && trace_setting[0] == '1';
    auto list = hooks_base();
    if (look_trace) {
        list.push_back({0x501bc80, reinterpret_cast<void*>(&look_norm), &original_look_norm,
            {0x48,0x83,0xec,0x28,0x41,0x89,0xd0,0x31,0xd2}});
        list.push_back({0x4db8640, reinterpret_cast<void*>(&look_value), &original_look_value,
            {0x56,0x57,0x48,0x83,0xec,0x28,0x48,0x89,0xcf}});
    }
    return list;
}

std::vector<Hook> hooks_base() {
    return {
        {0x5457890, reinterpret_cast<void*>(&dispatch), &original_dispatch, {0x56,0x57,0x53,0x48,0x83,0xec,0x40}},
        {0x5239a60, reinterpret_cast<void*>(&query), &original_query, {0x48,0x83,0xec,0x28,0x8d,0x81,0x00,0xf0,0xff,0xff}},
        {0x52399b0, reinterpret_cast<void*>(&getter), &original_getter, {0x53,0x89,0xd0,0x41,0xc7,0x00,0x00,0x00,0x00,0x00}},
        {0xa75a50, reinterpret_cast<void*>(&scalar), &original_scalar, {0x56,0x57,0x53,0x48,0x83,0xec,0x70}},
        {0x2232ff0, reinterpret_cast<void*>(&frame), &original_frame, {0x56,0x57,0x48,0x83,0xec,0x48}},
        {0x43a1890, reinterpret_cast<void*>(&button), &original_button, {0x56,0x57,0x53,0x48,0x83,0xec,0x60}},
        {0x41c94d0, reinterpret_cast<void*>(&mapper), &original_mapper, {0x56,0x57,0x53,0x48,0x83,0xec,0x20}},
        {0x2232b30, reinterpret_cast<void*>(&activity), &original_activity, {0x56,0x48,0x83,0xec,0x20,0x48,0x89,0xce,0xe8,0x43,0x8f,0xc1,0x02,0x89,0x86,0x14}},
        {0x1d67c0, reinterpret_cast<void*>(&process_binding_context), &original_binding_context,
            {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x81,0xec,0xc8,0x00,0x00,0x00}},
        {0x1d6ab0, reinterpret_cast<void*>(&eligible_binding), &original_binding_eligible,
            {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x83,0xec,0x28}},
        {0x1d69d0, reinterpret_cast<void*>(&associate_binding), &original_binding_associate,
            {0x41,0x57,0x41,0x56,0x56,0x57,0x53,0x48,0x83,0xec,0x20,0x8b,0x42,0x04}},
        {0x41c7940, reinterpret_cast<void*>(&apply_profile), &original_profile_apply,
            {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x53,0x48,0x83,0xec,0x30}},
        {0x590c90, reinterpret_cast<void*>(&wrapper_update), &original_wrapper_update,
            {0x56,0x57,0x53,0x48,0x83,0xec,0x30,0xc5,0xf8,0x29,0x74,0x24,0x20,0x48,0x8b,0xb1,0xc0,0x00,0x00,0x00}},
        {0x17fe1c0, reinterpret_cast<void*>(&state6_callback), &original_state6_callback,
            {0x41,0x56,0x56,0x57,0x53,0x48,0x83,0xec,0x28,0x8b,0x5c,0x24,0x70,0x4c,0x89,0xce}},
        {0x51889f0, reinterpret_cast<void*>(&advance_movie), &original_advance,
            {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x81,0xec,0xd8,0x00,0x00,0x00}},
        {0x2bc7d0, reinterpret_cast<void*>(&drain_movie_input), &original_movie_input_drain,
            {0x55,0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x53,0x48,0x81,0xec,0xd8,0x00,0x00,0x00}},
        {0x2bd940, reinterpret_cast<void*>(&handle_avm_input_event), &original_avm_input_event,
            {0x56,0x57,0x53,0x48,0x83,0xec,0x20,0x8b,0x02,0x3d,0xff,0x3f,0x00,0x00}},
        {0xd05cf0, reinterpret_cast<void*>(&dispatch_as3_event), &original_as3_event_dispatch,
            {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x81,0xec,0x68,0x02,0x00,0x00}},
        {0x45bcb40, reinterpret_cast<void*>(&notify_mouse_state), &original_notify_mouse,
            {0x55,0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x53,0x48,0x81,0xec,0x98,0x00,0x00,0x00}},
        {0x45bc360, reinterpret_cast<void*>(&handle_ui_event), &original_ui_event,
            {0x55,0x41,0x56,0x56,0x57,0x53,0x48,0x81,0xec,0x10,0x01,0x00,0x00,0x48,0x8d,0xac,0x24,0x80,0x00,0x00,0x00}},
        {0x17235b0, reinterpret_cast<void*>(&movie_factory), &original_movie_factory,
            {0x41,0x57,0x41,0x56,0x56,0x57,0x53,0x48,0x83,0xec,0x30,0x4c,0x8d,0x7c,0x24,0x28}},
        {0xeeae10, reinterpret_cast<void*>(&select_binding), &original_binding_select,
            {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x81,0xec,0xd8,0x00,0x00,0x00}},
        {0x4bd2520, reinterpret_cast<void*>(&keyboard_mouse_query), &original_kbm_query,
            {0x56,0x57,0x48,0x83,0xec,0x28,0x83,0x79,0x10,0x00,0x48,0x89,0xce}},
        {0x52467c0, reinterpret_cast<void*>(&physical_ids), &original_physical_ids,
            {0x85,0xc9,0x74,0x3d,0x89,0xc8}},
        {0x1405470, reinterpret_cast<void*>(&create_bindings), &original_create_bindings,
            {0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x83,0xec,0x28}},
        {0x11fc2f0, reinterpret_cast<void*>(&mark_element), &original_mark_element,
            {0x56,0x48,0x83,0xec,0x20,0x48,0x89,0xce,0x8b,0x49,0x04,0x48,0x8b,0x56,0x08}},
    };
}

std::vector<size_t> native_calls() {
    return {0x43a1890, 0x54579f0, 0x41c9310, 0x41c9760, 0x41c9910, 0x4b40, 0x4d9dab0, 0x2232ad0, 0x52b36c0, 0x1cfc650, 0x5935350, 0x2231c80,
        0x0b1b050, 0x41cc420, 0x501bdd0, 0x501bc50, 0x501bc80, title_alloc_rva,
        movie_count_setter_rva, as3_class_resolver_rva, as3_class_release_rva};
}

std::vector<Hook> native_prefixes() {
    return {
        {movie_count_setter_rva,nullptr,nullptr,{0x83,0xfa,0x06,0xb8,0x06,0x00,0x00,0x00,0x0f,0x42,0xc2,0x89,0x81,0xd8,0x23,0x00,0x00,0xc3}},
        {as3_class_resolver_rva,nullptr,nullptr,{0x41,0x57,0x41,0x56,0x41,0x54,0x56,0x57,0x53,0x48,0x83,0xec,0x68,0x48,0x83,0x7a,0x08,0x00}},
        {as3_class_release_rva,nullptr,nullptr,{0x56,0x48,0x83,0xec,0x20,0x48,0x8b,0x11,0x48,0x85,0xd2}},
        {0x52b36c0,nullptr,nullptr,{0xf6,0xc1,0xe0,0x75,0x13,0x83,0xe1,0x1f,0x48,0x8d,0x05,0xf9,0xdd,0x7f,0x04,0x48}},
        {0x43a1890,nullptr,nullptr,{0x56,0x57,0x53,0x48,0x83,0xec,0x60}},
        {0x54579f0,nullptr,nullptr,{0x56,0x48,0x83,0xec,0x20,0x48,0x89,0xce}},
        {0x41c9310,nullptr,nullptr,{0x56,0x57,0x53,0x48,0x83,0xec,0x20,0x80,0xf9,0x1f}},
        {0x41c9760,nullptr,nullptr,{0x56,0x53,0x48,0x83,0xec,0x28,0x80,0xf9,0x1f}},
        {0x41c9910,nullptr,nullptr,{0x56,0x57,0x48,0x83,0xec,0x28,0x41,0x89,0xc8,0x89,0xce,0x8b,0x0d,0x5f,0xe5,0x9a}},
        {0x4b40,nullptr,nullptr,{0x41,0x57,0x41,0x56,0x56,0x57,0x55,0x53}},
        {0x4d9dab0,nullptr,nullptr,{0x48,0x8b,0x01,0xff,0x49,0x10,0x75,0x2a}},
        {0x2232ad0,nullptr,nullptr,{0x56,0x57,0x48,0x83,0xec,0x28,0x48,0x89,0xce}},
        {0x1cfc650,nullptr,nullptr,{0x56,0x57,0x48,0x83,0xec,0x38,0xc5,0xf8,0x29,0x74,0x24,0x20,0x48,0x89,0xce,0x0f,0xb6,0x89,0x10,0x38,0x00,0x00}},
        {0x5935350,nullptr,nullptr,{0x56,0x48,0x83,0xec,0x30}},
        {0x2231c80,nullptr,nullptr,{0x56,0x57,0x48,0x83,0xec,0x28,0x48,0x8d,0xb9,0x68,0x02,0x00,0x00,0x48,0x89,0xce}},
        {0x0b1b050,nullptr,nullptr,{0x41,0x56,0x56,0x57,0x53,0x48,0x83,0xec,0x28,0x48,0x89,0xd6}},
        {0x41cc420,nullptr,nullptr,{0x56,0x57,0x53,0x48,0x83,0xec,0x40,0xc5,0xf8,0x29,0x74,0x24,0x30}},
        {0x501bdd0,nullptr,nullptr,{0x66,0x45,0x85,0xc0,0x48,0x89,0xc8,0x0f,0x95,0xc1}},
        {0x501bc50,nullptr,nullptr,{0x48,0x85,0xc9,0x74,0x0d,0xf6,0x81,0x58,0x01,0x00,0x00,0x02}},
        {0x501bc80,nullptr,nullptr,{0x48,0x83,0xec,0x28,0x41,0x89,0xd0,0x31,0xd2}},
        {title_alloc_rva,nullptr,nullptr,{0x48,0x89,0xc8,0x48,0x89,0xd1,0x48,0x89,0xc2}}
    };
}

std::string status() {
    Sample sample;
    { std::lock_guard<std::mutex> lock(sample_mutex); sample = latest_sample; }
    std::lock_guard<std::mutex> lock(bridge_mutex);
    std::ostringstream text;
    look_trace_status(text);
    text << std::boolalpha << "native_diagnostics enabled=" << diagnostics_enabled << '\n';
    text << "movie_motion test=" << movie_motion_test << " in_flight=" << movie_motion_in_flight.load()
         << " fault=" << movie_motion_fault.load() << " sent=" << movie_motion_sent.load()
         << " consumed=" << movie_motion_consumed.load() << " moved=" << movie_motion_moved.load()
         << " restored=" << movie_motion_restored.load() << '\n';
    text << "movie_motion_class initialized=" << movie_motion_class_initialized.load()
         << " released=" << movie_motion_class_released.load() << " unavailable=" << movie_motion_class_unavailable.load()
         << " event_skipped=" << movie_motion_event_skipped.load() << '\n';
    text << "movie_motion_listeners routes=" << movie_motion_routes.load() << " move_routes=" << movie_motion_move_routes.load()
         << " registered_routes=" << movie_motion_registered_routes.load() << " registrations=" << movie_motion_registrations.load()
         << " empty_routes=" << movie_motion_empty_routes.load() << " invalid_routes=" << movie_motion_invalid_routes.load() << '\n';
    text << std::boolalpha << "native_mouse updates=" << updates.load() << " queries=" << queries.load()
         << " substitutions=" << substitutions.load() << " button_events=" << button_events.load()
         << " active=" << sample.active << " last_dx=" << sample.x << " last_dy=" << sample.y
         << " focused=" << sample.mouse.focused << " mapper_index=" << bridge.index
         << " mapper_attached=" << bridge.attached << " mapper_owned=" << bridge.owned
         << " scheme_frames=" << scheme_frames.load() << " scheme_changes=" << scheme_changes.load()
         << " scheme_token=0x" << std::hex << last_scheme_token.load();
    text << std::dec << " mouse_x_nonzero=" << mouse_nonzero[0].load()
         << " mouse_y_nonzero=" << mouse_nonzero[1].load()
         << " mouse_x_zero=" << mouse_zero[0].load() << " mouse_y_zero=" << mouse_zero[1].load();
    text << std::dec << " keyboard_down=" << keyboard_down.load() << " keyboard_up=" << keyboard_up.load()
         << " queued_keyboard_down=" << queued_keyboard_down.load() << " queued_keyboard_up=" << queued_keyboard_up.load()
         << " mouse_resets=" << mouse_resets.load() << " disable_requested=" << disable_requested.load()
         << " disable_applied=" << disable_applied.load() << " drained=" << drained();
    text << " queued_mouse_down=" << queued_mouse_down.load() << " queued_mouse_up=" << queued_mouse_up.load()
         << " queued_mouse_axis_nonzero=" << queued_mouse_axis_nonzero.load()
         << " queued_mouse_axis_zero=" << queued_mouse_axis_zero.load()
         << " queued_cursor_nonzero=" << queued_cursor_nonzero.load() << " queued_cursor_zero=" << queued_cursor_zero.load();
    text << " native_activity_revision=" << native_activity_revision.load()
         << " force_waiting_unset=" << force_waiting_unset.load()
         << " host_source_query=" << (host_source_query != nullptr) << " host_kind=" << host_kind.load()
         << " host_revision=" << host_revision.load() << " last_pad_device=" << last_pad_device.load()
         << " active_device=" << active_device_seen.load()
         << " source_publications=" << source_publications.load()
         << " kbm_queries=" << kbm_queries.load() << " kbm_query_true=" << kbm_query_true.load()
         << " source_restore_pending=" << source_restore_pending.load();
    text << " native_keys_active=" << native_keys_active.load() << " alias_records=" << alias_records.load() << " alias_axis_records=" << alias_axis_records.load()
         << " look_rows_bound=" << look_rows_bound.load() << " look_rows_restored=" << look_rows_restored.load()
         << " look_rows_unwritable=" << look_rows_unwritable.load() << " look_items_seen=" << look_items_seen.load()
         << " look_rows_appended=" << look_rows_appended.load() << std::hex;
    for (size_t axis = 0; axis < look_item_rows.size(); ++axis) {
        text << (axis ? " look_ud_rows=[" : " look_lr_rows=[");
        for (const auto& row : look_item_rows[axis]) if (row.load()) text << row.load() << ',';
        text << ']';
    }
    text << std::dec;
    for (size_t i = 0; i < std::size(injected_actions); ++i)
        text << " inject_" << injected_actions[i].name << "=" << action_injections[i].load() << "/0x" << std::hex << action_flags[i].load() << std::dec;
    text << " look_peak_milli=" << look_peak_milli[0].load() << "," << look_peak_milli[1].load();
    text << " bindings_active=" << bindings_active.load() << " descriptors_patched=" << descriptors_patched.load()
         << " descriptor_rows_added=" << descriptor_rows_added.load() << " descriptors_restored=" << descriptors_restored.load()
         << " items_shared=" << items_shared.load() << " descriptors_unwritable=" << descriptors_unwritable.load()
         << " rebuilds_queued=" << rebuilds_queued.load()
         << " host_keyboard_pad=" << (host_keyboard_pad != nullptr);
    patched_actions.print(text, "patched_actions");
    dirty_elements.print(text, "dirty_elements");
    selected_ids.print(text, "selected_ids");
    descriptor_rows.print(text, "descriptor_rows");
    other_device_tokens.print(text, "other_device_tokens");
    text << " query_total=" << query_total.load() << " query_outside=" << query_outside.load()
         << " query_mouse=" << query_mouse.load() << " query_mouse_outside=" << query_mouse_outside.load()
         << " kbm_getter_total=" << getter_total.load() << " kbm_getter_outside=" << getter_outside.load()
         << " kbm_getter_mouse=" << getter_mouse.load()
         << " kbm_getter_mouse_outside=" << getter_mouse_outside.load()
         << " kbm_getter_caller_overflow=" << getter_caller_overflow.load() << " kbm_getter_callers=[";
    bool separator = false;
    for (const auto& slot : getter_callers) {
        const auto key = slot.key.load(std::memory_order_relaxed);
        if (!key) continue;
        if (separator) text << ';';
        text << "rva:0x" << std::hex << (key >> 32) << ",id:0x" << static_cast<uint32_t>(key)
             << std::dec << ",count:" << slot.count.load(std::memory_order_relaxed);
        separator = true;
    }
    text << ']' << " binding_context_calls=" << binding_context_calls.load()
         << " binding_eligible_empty=" << binding_eligible_empty.load()
         << " binding_eligible_bad_list=" << binding_eligible_bad_list.load()
         << " binding_context_zero=" << binding_context_zero.load()
         << " binding_context_nonzero=" << binding_context_nonzero.load()
         << " binding_context_count_sum=" << binding_context_sum.load()
         << " binding_context_count_max=" << binding_context_max.load()
         << " binding_context_bad=" << binding_context_bad.load()
         << " binding_context_post_nonzero=" << binding_context_post_nonzero.load()
         << " binding_context_max_contention=" << binding_context_max_contention.load()
         << " binding_context_sample_overflow=" << binding_context_sample_overflow.load()
         << " binding_context_samples=[";
    separator = false;
    for (const auto& slot : binding_context_samples) {
        const auto packed = slot.load(std::memory_order_relaxed);
        if (!packed) continue;
        if (separator) text << ';';
        text << "id:" << ((packed >> 32) - 1) << ",count:" << static_cast<uint32_t>(packed);
        separator = true;
    }
    text << ']' << " binding_eligible_total=" << binding_eligible_total.load()
         << " binding_eligible_all_yes=" << binding_eligible_yes.load()
         << " binding_eligible_all_no=" << binding_eligible_no.load()
         << " binding_eligible_other_only=" << binding_eligible_other_only.load()
         << " binding_eligible_id_overflow=" << binding_eligible_id_overflow.load()
         << " binding_eligible_ids=[";
    separator = false;
    for (const auto& slot : binding_eligible_ids) {
        const auto encoded = slot.load(std::memory_order_relaxed);
        if (!encoded) continue;
        if (separator) text << ';';
        text << "0x" << std::hex << (encoded - 1) << std::dec;
        separator = true;
    }
    text << ']';
    text << " profile_ab_build=" << profile_ab_build << " profile_ab_target=0x" << std::hex
         << profile_ab_target.load() << std::dec << " profile_ab_armed=" << profile_ab_armed.load()
         << " profile_ab_invalid=" << profile_ab_invalid.load() << " profile_ab_rejected=" << profile_ab_rejected.load()
         << " profile_ab_forwarded=" << profile_ab_forwarded.load() << " profile_ab_overrides=" << profile_ab_overrides.load();
    text << " profile_unknown_collection=" << profile_unknown_collection.load() << " profiles=[";
    for (size_t i = 0; i < profile_inventories.size(); ++i) {
        if (i) text << ';';
        const auto& inventory = profile_inventories[i];
        const auto before = inventory.revision.load(std::memory_order_acquire);
        text << "{index:" << i << ",calls:" << inventory.calls.load()
             << ",bad:" << inventory.bad.load() << ",requested:0x" << std::hex << inventory.requested.load()
             << ",effective:0x" << inventory.effective.load() << ",selected:0x" << inventory.selected.load() << std::dec << ",result:" << inventory.result.load()
             << ",valid:" << inventory.valid.load() << ",partial:" << inventory.partial.load()
             << ",buckets:" << inventory.buckets.load() << ",scanned:" << inventory.scanned.load()
             << ",declared:" << inventory.declared.load() << ",found:" << inventory.found.load() << ",hashes:[";
        const auto kept = std::min(inventory.kept.load(), profile_hash_limit);
        for (uint32_t j = 0; j < kept; ++j) {
            if (j) text << ',';
            text << "0x" << std::hex << inventory.hashes[j].load() << std::dec;
        }
        const auto after = inventory.revision.load(std::memory_order_acquire);
        text << "],coherent:" << (before && !(before & 1u) && before == after) << '}';
    }
    text << ']';
    text << " resolved_profiles=[";
    for (size_t i = 0; i < resolved_inventories.size(); ++i) {
        if (i) text << ';';
        const auto& inventory = resolved_inventories[i];
        const auto before = inventory.revision.load(std::memory_order_acquire);
        text << "{index:" << i << ",calls:" << inventory.calls.load() << ",selected:0x" << std::hex
             << inventory.selected.load() << std::dec << ",valid:" << inventory.valid.load()
             << ",truncated:" << inventory.truncated.load() << ",malformed:" << inventory.malformed.load()
             << ",buckets:" << inventory.buckets.load() << ",buckets_scanned:" << inventory.buckets_scanned.load()
             << ",entries:" << inventory.entries.load() << ",entries_scanned:" << inventory.entries_scanned.load()
             << ",alternatives:" << inventory.alternatives.load() << ",alternatives_scanned:" << inventory.alternatives_scanned.load()
             << ",bindings:" << inventory.bindings.load() << ",bindings_scanned:" << inventory.bindings_scanned.load()
             << ",kbm_rows:" << inventory.kbm_rows.load() << ",id_kinds:[";
        for (size_t kind = 0; kind < inventory.kinds.size(); ++kind) {
            if (kind) text << ',';
            text << inventory.kinds[kind].load();
        }
        const auto print_rows = [&text](const auto& rows, uint32_t count) {
            for (size_t row = 0; row < std::min<size_t>(count, rows.size()); ++row) {
                if (row) text << ';';
                for (size_t field = 0; field < rows[row].size(); ++field) {
                    if (field) text << '/';
                    text << "0x" << std::hex << rows[row][field].load() << std::dec;
                }
            }
        };
        text << "],samples:["; print_rows(inventory.samples, inventory.sample_count.load());
        text << "],kbm_samples:["; print_rows(inventory.kbm_samples, inventory.kbm_sample_count.load());
        const auto after = inventory.revision.load(std::memory_order_acquire);
        text << "],coherent:" << (before && !(before & 1u) && before == after) << '}';
    }
    text << ']';
    text << " resource_references=[";
    for (size_t i = 0; i < reference_inventories.size(); ++i) {
        if (i) text << ';';
        const auto& inventory = reference_inventories[i];
        const auto before = inventory.revision.load(std::memory_order_acquire);
        text << "{index:" << i << ",calls:" << inventory.calls.load() << ",valid:" << inventory.valid.load()
             << ",truncated:" << inventory.truncated.load() << ",malformed:" << inventory.malformed.load()
             << ",buckets:" << inventory.buckets.load() << ",buckets_scanned:" << inventory.buckets_scanned.load()
             << ",total:" << inventory.total.load() << ",scanned:" << inventory.scanned.load()
             << ",kbm_rows:" << inventory.kbm_rows.load() << ",id_kinds:[";
        for (size_t kind = 0; kind < inventory.kinds.size(); ++kind) {
            if (kind) text << ',';
            text << inventory.kinds[kind].load();
        }
        const auto print_rows = [&text](const auto& rows, uint32_t count) {
            for (size_t row = 0; row < std::min<size_t>(count, rows.size()); ++row) {
                if (row) text << ';';
                for (size_t field = 0; field < rows[row].size(); ++field) {
                    if (field) text << '/';
                    text << "0x" << std::hex << rows[row][field].load() << std::dec;
                }
            }
        };
        text << "],samples:["; print_rows(inventory.samples, inventory.sample_count.load());
        text << "],kbm_samples:["; print_rows(inventory.kbm_samples, inventory.kbm_sample_count.load());
        const auto after = inventory.revision.load(std::memory_order_acquire);
        text << "],coherent:" << (before && !(before & 1u) && before == after) << '}';
    }
    text << ']';
    text << " profile_overrides=[";
    for (size_t index = 0; index < override_inventories.size(); ++index) {
        if (index) text << ';';
        const auto& inventory = override_inventories[index];
        const auto before = inventory.revision.load(std::memory_order_acquire);
        text << "{index:" << index << ",calls:" << inventory.calls.load() << ",valid:" << inventory.valid.load()
             << ",partial:" << inventory.partial.load() << ",malformed:" << inventory.malformed.load()
             << ",total:" << inventory.total.load() << ",scanned:" << inventory.scanned.load()
             << ",buckets:" << inventory.buckets.load() << ",buckets_scanned:" << inventory.buckets_scanned.load()
             << ",entries:" << inventory.entries.load() << ",entries_scanned:" << inventory.entries_scanned.load()
             << ",id_kinds:[";
        for (size_t kind = 0; kind < inventory.kinds.size(); ++kind) {
            if (kind) text << ',';
            text << inventory.kinds[kind].load();
        }
        text << "],profiles:[";
        const auto count = std::min(inventory.scanned.load(), override_record_limit);
        for (uint32_t i = 0; i < count; ++i) {
            if (i) text << ';';
            const auto& record = inventory.records[i];
            text << "{hash:0x" << std::hex << inventory.hashes[i].load() << std::dec
                 << ",valid:" << record.valid.load() << ",partial:" << record.truncated.load()
                 << ",malformed:" << record.malformed.load() << ",buckets:" << record.buckets.load()
                 << ",buckets_scanned:" << record.buckets_scanned.load() << ",total:" << record.total.load()
                 << ",scanned:" << record.scanned.load() << ",kbm_rows:" << record.kbm_rows.load() << ",id_kinds:[";
            for (size_t kind = 0; kind < record.kinds.size(); ++kind) {
                if (kind) text << ',';
                text << record.kinds[kind].load();
            }
            const auto print_rows = [&text](const auto& rows, uint32_t rows_count) {
                for (size_t row = 0; row < std::min<size_t>(rows_count, rows.size()); ++row) {
                    if (row) text << ';';
                    for (size_t field = 0; field < rows[row].size(); ++field) {
                        if (field) text << '/';
                        text << "0x" << std::hex << rows[row][field].load() << std::dec;
                    }
                }
            };
            text << "],samples:["; print_rows(record.samples, record.sample_count.load());
            text << "],kbm_samples:["; print_rows(record.kbm_samples, record.kbm_sample_count.load());
            text << "]}";
        }
        const auto after = inventory.revision.load(std::memory_order_acquire);
        text << "],coherent:" << (before && !(before & 1u) && before == after) << '}';
    }
    text << ']';
    text << " ui_movie slot178_candidate=unproven image_size=" << movie_image_size.load()
         << " calls=" << movie_calls.load() << " null_objects=" << movie_null_objects.load()
         << " bad_objects=" << movie_bad_objects.load() << " null_vptrs=" << movie_null_vptrs.load()
         << " bad_vptrs=" << movie_bad_vptrs.load() << " null_slots=" << movie_null_slots.load()
         << " bad_slots=" << movie_bad_slots.load() << " candidates=" << movie_candidates.load()
         << " missing_bounds=" << movie_missing_bounds.load() << " external_vptrs=" << movie_external_vptrs.load()
         << " external_slots=" << movie_external_slots.load() << " pair_overflow=" << movie_pair_overflow.load()
         << " pairs=[";
    separator = false;
    for (const auto& movie_pair : movie_pairs) {
        const auto encoded = movie_pair.key.load(std::memory_order_relaxed);
        if (!encoded) continue;
        const auto pair = encoded - 1;
        if (separator) text << ';';
        text << "vptr_rva:0x" << std::hex << (pair >> 32)
             << ",slot178_candidate_rva:0x" << static_cast<uint32_t>(pair)
             << std::dec << ",count:" << movie_pair.count.load(std::memory_order_relaxed);
        separator = true;
    }
    text << ']';
    text << " ui_event calls=" << ui_event_calls.load() << " verified=" << ui_event_verified.load()
         << " bad_movies=" << ui_event_bad_movies.load() << " wrong_vptrs=" << ui_event_wrong_vptrs.load()
         << " bad_events=" << ui_event_bad_events.load() << " zero_results=" << ui_event_zero.load()
         << " nonzero_results=" << ui_event_nonzero.load() << " main_image_calls=" << ui_event_main_image.load()
         << " unclassified_callers=" << ui_event_unclassified.load() << " type_overflow=" << ui_event_type_overflow.load()
         << " caller_overflow=" << ui_event_caller_overflow.load() << " verified_types=[";
    separator = false;
    for (const auto& entry : ui_event_types) {
        const auto key = entry.key.load(std::memory_order_relaxed);
        if (!key) continue;
        if (separator) text << ';';
        text << "type:0x" << std::hex << (key - 1) << std::dec << ",count:" << entry.count.load()
             << ",zero:" << entry.zero.load() << ",nonzero:" << entry.nonzero.load()
             << ",last_result:" << entry.last_result.load();
        separator = true;
    }
    text << "] callers=[";
    separator = false;
    for (const auto& entry : ui_event_callers) {
        const auto key = entry.key.load(std::memory_order_relaxed);
        if (!key) continue;
        if (separator) text << ';';
        text << "rva:0x" << std::hex << (key - 1) << std::dec << ",count:" << entry.count.load();
        separator = true;
    }
    text << ']';
    const auto print_ui_records = [&text](const auto& records) {
        bool separate = false;
        for (const auto& entry : records) {
            const auto key = entry.key.load(std::memory_order_relaxed);
            if (!key) continue;
            if (separate) text << ';';
            text << "0x" << std::hex << (key - 1) << std::dec << ':' << entry.count.load(std::memory_order_relaxed);
            separate = true;
        }
    };
    text << " ui_mouse calls=" << ui_mouse_calls.load() << " verified=" << ui_mouse_verified.load()
         << " bad_movies=" << ui_mouse_bad_movies.load() << " unverified=" << ui_mouse_unverified.load()
         << " main_image_calls=" << ui_mouse_main_image.load() << " unclassified=" << ui_mouse_unclassified.load()
         << " vptr_overflow=" << ui_mouse_vptr_overflow.load() << " caller_overflow=" << ui_mouse_caller_overflow.load()
         << " vptr_rvas=["; print_ui_records(ui_mouse_vptrs);
    text << "] caller_rvas=["; print_ui_records(ui_mouse_callers); text << ']';
    text << " ui_advance calls=" << advance_calls.load() << " completed=" << advance_completed.load()
         << " verified=" << advance_verified.load() << " bad_movies=" << advance_bad_movies.load()
         << " unverified=" << advance_unverified.load() << " unclassified=" << advance_unclassified.load()
         << " active_calls=" << advance_active.load() << " active_threads=" << advance_threads.load()
         << " peak_calls=" << advance_peak_active.load() << " peak_threads=" << advance_peak_threads.load()
         << " peak_depth=" << advance_peak_depth.load() << " reentrant=" << advance_reentrant.load()
         << " overlap_entries=" << advance_overlap_entries.load() << " peak_contention=" << advance_peak_contention.load()
         << " vptr_overflow=" << advance_vptr_overflow.load() << " caller_overflow=" << advance_caller_overflow.load()
         << " thread_overflow=" << advance_thread_overflow.load() << " dt_bits=0x" << std::hex << advance_dt_bits.load()
         << " result_bits=0x" << advance_result_bits.load() << " catchup=0x" << advance_catchup.load()
         << " capture=0x" << advance_capture.load() << std::dec
         << " frame_before=" << advance_frame_before.load() << " frame_after=" << advance_frame_after.load()
         << " events_before=" << advance_events_before.load() << " events_after=" << advance_events_after.load()
         << " mouse_before=" << advance_mouse_before.load() << " mouse_after=" << advance_mouse_after.load()
         << " vptr_rvas=["; print_ui_records(advance_vptrs);
    text << "] caller_rvas=["; print_ui_records(advance_callers);
    text << "] thread_ids=["; print_ui_records(advance_thread_ids); text << ']';
    text << " ui_state6 calls=" << state6_calls.load() << " inside_advance=" << state6_inside.load()
         << " same_movie=" << state6_same.load() << " different_movie=" << state6_different.load()
         << " outside_advance=" << state6_outside.load() << " null_identity=" << state6_null_identity.load()
         << " last_depth=" << state6_last_depth.load() << " unclassified=" << state6_unclassified.load()
         << " caller_overflow=" << state6_caller_overflow.load() << " thread_overflow=" << state6_thread_overflow.load()
         << " caller_rvas=["; print_ui_records(state6_callers);
    text << "] thread_ids=["; print_ui_records(state6_threads); text << ']';
    text << " ui_wrapper calls=" << wrapper_calls.load() << " completed=" << wrapper_completed.load()
         << " bad=" << wrapper_bad.load() << " null_assets=" << wrapper_null_assets.load() << " bad_assets=" << wrapper_bad_assets.load()
         << " reentrant=" << wrapper_reentrant.load() << " hash_overflow=" << wrapper_hash_overflow.load()
         << " dt_bits=0x" << std::hex << wrapper_dt_bits.load() << " capture_flags=0x" << wrapper_capture_flags.load() << std::dec
         << " advance_nested=" << wrapper_advance_nested.load() << " advance_same=" << wrapper_advance_same.load()
         << " advance_different=" << wrapper_advance_different.load() << " advance_null=" << wrapper_advance_null.load()
         << " callback_nested=" << wrapper_callback_nested.load() << " callback_same=" << wrapper_callback_same.load()
         << " callback_different=" << wrapper_callback_different.load() << " callback_null=" << wrapper_callback_null.load()
         << " resources=[";
    separator = false;
    for (const auto& resource : wrapper_resources) {
        const auto key = resource.key.load(std::memory_order_relaxed);
        if (!key) continue;
        if (separator) text << ';';
        // A resource hash groups observations; it proves neither visibility nor
        // that multiple wrapper instances represent the same movie lifetime.
        text << "hash:0x" << std::hex << (key - 1) << ",flags:0x" << resource.flags.load()
             << ",state:0x" << resource.state.load() << std::dec << ",updates:" << resource.updates.load()
             << ",advance:" << resource.advances.load() << ",advance_same:" << resource.advance_same.load()
             << ",advance_different:" << resource.advance_different.load() << ",advance_null:" << resource.advance_null.load()
             << ",callbacks:" << resource.callbacks.load() << ",callback_same:" << resource.callback_same.load()
             << ",callback_different:" << resource.callback_different.load() << ",callback_null:" << resource.callback_null.load();
        separator = true;
    }
    text << ']';
    text << " ui_candidate_fields hash=0xab274720 attempts=" << candidate_attempts.load()
         << " readable_all=" << candidate_readable.load() << " bad_reads=" << candidate_bad_reads.load()
         << " scope_mismatch=" << candidate_scope_mismatch.load() << " thread_overflow=" << candidate_thread_overflow.load() << " rows=[";
    separator = false;
    for (const auto& row : candidate_threads) {
        const auto key = row.key.load(std::memory_order_relaxed);
        if (!key) continue;
        const auto before = row.revision.load(std::memory_order_acquire);
        if (separator) text << ';';
        const auto flag = row.flag_byte.load();
        text << "{tid:0x" << std::hex << (key - 1) << std::dec << ",captures:" << row.captures.load()
             << ",read_mask:0x" << std::hex << row.mask.load() << ",w_flags:0x" << row.wrapper_flags.load()
             << ",w_state:0x" << row.wrapper_state.load() << std::dec << ",m88_nonnull:" << row.context_nonnull.load()
             << ",m9176_raw:" << row.mouse_count.load() << ",m21202_raw:0x" << std::hex << flag
             << ",focus_m04:" << ((flag & 0x04u) != 0) << ",advance_early_m10:" << ((flag & 0x10u) != 0)
             << ",m8744_raw:0x" << row.buttons.load() << ",viewport_words:[";
        for (size_t i = 0; i < row.viewport.size(); ++i) { if (i) text << ','; text << "0x" << row.viewport[i].load(); }
        // Proven Left/Top/Width/Height are words 2/3/4/5. Values stay raw;
        // neither readability nor these flags establish input readiness.
        text << "],matrix_bits:[";
        for (size_t i = 0; i < row.matrix.size(); ++i) { if (i) text << ','; text << "0x" << row.matrix[i].load(); }
        const auto after = row.revision.load(std::memory_order_acquire);
        text << std::dec << "],coherent:" << (before && !(before & 1u) && before == after) << '}';
        separator = true;
    }
    text << ']';
    constexpr std::array<const char*, 3> names = {"binding_key", "binding_mouse", "binding_cursor"};
    for (size_t i = 0; i < binding_watches.size(); ++i) {
        const auto& watch = binding_watches[i];
        text << ' ' << names[i] << "={eligible_list_yes:" << watch.eligible_yes.load()
             << ",eligible_list_no:" << watch.eligible_no.load() << ",eligible_mixed:" << watch.eligible_mixed.load()
             << ",assoc:" << watch.associations.load() << ",assoc_changed:" << watch.association_changed.load()
             << ",select:" << watch.selections.load() << ",ctx:" << watch.context.load()
             << ",id:0x" << std::hex << watch.id.load() << ",masks:" << watch.masks[0].load()
             << '/' << watch.masks[1].load() << '/' << watch.masks[2].load()
             << ",binding:0x" << watch.binding.load() << ",selected:0x" << watch.selected.load()
             << std::dec << ",list_count:" << watch.list_count.load() << ",list_kind:" << watch.list_kind.load()
             << ",primary:" << watch.primary.load() << ",secondary:" << watch.secondary.load()
             << ",state:" << watch.state.load() << ",flags:" << watch.flags.load()
             << ",order:" << watch.order.load() << ",serial:" << watch.serial.load() << '}';
    }
    return text.str();
}
}

#ifdef VICTORY_INPUT_TEST
#include <cassert>
#include <cstdio>

namespace controls::raw {
MouseFrame test_mouse;
bool test_enabled = false;
unsigned test_gate_writes = 0;
void set_enabled(bool value) { ++test_gate_writes; test_enabled = value; if (!value) test_mouse = {}; }
MouseFrame frame() { return test_enabled ? test_mouse : MouseFrame{}; }
bool client_pointer(ClientPointer&) noexcept { return false; }
}

namespace controls {
thread_local unsigned test_callback_depth = 0;
std::shared_ptr<const Snapshot> test_snapshot;
InputCallbackScope::InputCallbackScope() noexcept { ++test_callback_depth; }
InputCallbackScope::~InputCallbackScope() noexcept { --test_callback_depth; }
bool in_input_callback() noexcept { return test_callback_depth != 0; }
std::shared_ptr<const Snapshot> current_settings() { return std::atomic_load(&test_snapshot); }
}

namespace controls::input {
namespace {
struct ScalarCall {
    void* device = nullptr;
    float* last = nullptr;
    uint32_t id = 0;
    uint32_t* flags = nullptr;
    float value = 0;
    unsigned count = 0;
};
ScalarCall scalar_call;
uint32_t query_id = 0;
uint32_t* query_flags = nullptr;
unsigned query_count = 0;

__declspec(noinline) void scalar_fixture(void* device, float* last, uint32_t id, uint32_t* flags, float value) {
    scalar_call = {device, last, id, flags, value, scalar_call.count + 1};
}

__declspec(noinline) float query_fixture(uint32_t id, uint32_t* flags) {
    query_id = id;
    query_flags = flags;
    ++query_count;
    if (flags) *flags = 0x2468ace0;
    return -13.25f;
}

// Volatile entry pointers keep the real machine call boundaries in optimized
// builds, including the scalar's fifth argument and the query's XMM0 return.
using ScalarAbi = void(*)(void*, float*, uint32_t, uint32_t*, float);
using QueryAbi = float(*)(uint32_t, uint32_t*);
ScalarAbi volatile scalar_entry = &scalar;
QueryAbi volatile query_entry = &query;

void test_sample_physical_ids() {
    Sample sample;
    sample.mouse.buttons = 0x15;
    sample.mouse.pressed = 0x11;
    sample.mouse.released = 0x02;
    sample.mouse.focused = true;
    sample.mouse.wheel_y = 240;
    sample.x = 6.5f;
    sample.y = -3.25f;
    sample.cursor = {0.25f, 0.75f};
    for (uint32_t button = 0; button < 5; ++button) {
        const auto expected = (sample.mouse.buttons & (1u << button)) ? 1.0f : 0.0f;
        assert(sample.value(0x1000 + button) == expected);
    }
    assert(sample.value(0x1008) == 2.0f && sample.value(0x1009) == 0.0f);
    sample.mouse.wheel_y = -60;
    assert(sample.value(0x1008) == 0.0f && sample.value(0x1009) == -0.5f);
    assert(sample.value(0x100a) == 6.5f && sample.value(0x100b) == -3.25f);
    assert(sample.value(0x2000) == 0.25f && sample.value(0x2001) == 0.75f);
    assert(sample.value(0x2002) == sample.value(0x1000));
    assert(sample.value(0x2003) == 1.0f);
    assert(sample.edges(0x1000) == 4u && sample.edges(0x2002) == 4u);
    assert(sample.edges(0x1001) == 8u && sample.edges(0x1002) == 0u);
    assert(sample.edges(0x1004) == 4u);
    assert(!sample.value(0x1005) && !sample.value(0x1007) && !sample.value(0x2004));
    assert(!sample.edges(0x100a) && !sample.edges(0x2000));
    sample.mouse.buttons = 0;
    sample.mouse.pressed = sample.mouse.released = 1;
    sample.mouse.focused = false;
    assert(sample.value(0x1000) == 0.0f && sample.value(0x2002) == 0.0f);
    assert(sample.edges(0x1000) == 12u && sample.edges(0x2002) == 12u);
    assert(sample.value(0x2003) == 0.0f);
    sample.mouse.buttons = 1;
    assert(sample.value(0x1000) == 1.0f && sample.value(0x2002) == 1.0f);
    assert(sample.edges(0x1000) == 12u);
}

void test_inactive_detour_forwarding() {
    test_snapshot.reset();
    original_scalar = reinterpret_cast<void*>(&scalar_fixture);
    original_query = reinterpret_cast<void*>(&query_fixture);
    dispatching = nullptr;
    latest_sample = {};
    scalar_call = {};
    query_count = 0;
    int device = 0;
    float last = 5.0f;
    uint32_t flags = 0x12345678;
    scalar_entry(&device, &last, 0x100a, &flags, 7.25f);
    assert(scalar_call.count == 1 && scalar_call.device == &device && scalar_call.last == &last);
    assert(scalar_call.id == 0x100a && scalar_call.flags == &flags && scalar_call.value == 7.25f);
    assert(last == 5.0f && flags == 0x12345678);
    const auto result = query_entry(0x100a, &flags);
    assert(result == -13.25f && query_count == 1 && query_id == 0x100a && query_flags == &flags);
    assert(flags == 0x2468ace0);
    assert(query_entry(0x2000, nullptr) == -13.25f && query_count == 2 && query_flags == nullptr);
}

void test_tls_snapshot_and_scalar_abi() {
    auto snapshot = std::make_shared<Snapshot>();
    snapshot->settings.enabled = true;
    test_snapshot = snapshot;
    int device = 0, other_device = 0;
    DispatchState state;
    state.device = &device;
    state.sample.active = true;
    state.sample.x = 4.5f;
    state.sample.y = -2.25f;
    state.sample.cursor = {0.125f, 0.875f};
    state.sample.mouse.buttons = state.sample.mouse.pressed = 1;
    state.sample.mouse.released = 2;
    latest_sample = state.sample;
    latest_sample.x = 99.0f;
    latest_sample.mouse.buttons = latest_sample.mouse.pressed = 0;
    latest_sample.mouse.released = 1;
    dispatching = &state;
    scalar_call = {};
    query_count = 0;
    float last = 9.0f;
    uint32_t flags = 0xa5a5f0ff;
    assert(query_entry(0x100a, nullptr) == 4.5f);
    assert(query_entry(0x1000, &flags) == 1.0f);
    assert(flags == ((0xa5a5f0ffu & ~12u) | 4u));
    flags = 0xb6b6f0f3;
    assert(query_entry(0x1001, &flags) == 0.0f);
    assert(flags == ((0xb6b6f0f3u & ~12u) | 8u));
    latest_sample.x = -101.0f;
    latest_sample.cursor = {1.0f, 0.0f};
    assert(query_entry(0x100a, nullptr) == 4.5f && query_entry(0x2000, nullptr) == 0.125f);
    assert(query_entry(0x2001, nullptr) == 0.875f && query_entry(0x2002, nullptr) == 1.0f);
    assert(query_count == 0);
    flags = 0x11223344;
    scalar_entry(&device, &last, 0x100a, &flags, 123.5f);
    assert(scalar_call.count == 1 && scalar_call.device == &device && scalar_call.last == &last);
    assert(scalar_call.id == 0x100a && scalar_call.flags == &flags && scalar_call.value == 4.5f);
    assert(flags == 0x11223344 && last == 9.0f && state.substitutions == 1);
    scalar_entry(&other_device, &last, 0x100a, &flags, -17.75f);
    assert(scalar_call.device == &other_device && scalar_call.value == -17.75f && state.substitutions == 1);
    scalar_entry(&device, &last, 0xdeadbeef, &flags, 33.5f);
    assert(scalar_call.device == &device && scalar_call.id == 0xdeadbeef && scalar_call.value == 33.5f);
    assert(state.substitutions == 1);
    assert(query_entry(0xdeadbeef, &flags) == -13.25f && query_count == 1);
    assert(query_id == 0xdeadbeef && query_flags == &flags && flags == 0x2468ace0);
    dispatching = nullptr;
    assert(query_entry(0x100a, nullptr) == -13.25f && query_count == 2);
    latest_sample = {};
    test_snapshot.reset();
}

void* getter_fixture_device = nullptr;
uint32_t getter_fixture_id = 0;
uint32_t* getter_fixture_flags = nullptr;
unsigned getter_fixture_calls = 0;
__declspec(noinline) float getter_fixture(void* device, uint32_t id, uint32_t* flags) {
    assert(in_input_callback());
    getter_fixture_device = device;
    getter_fixture_id = id;
    getter_fixture_flags = flags;
    ++getter_fixture_calls;
    if (flags) *flags = 0x13579bdf;
    return -7.5f;
}
using GetterAbi = float(*)(void*, uint32_t, uint32_t*);
GetterAbi volatile getter_entry = &getter;

void test_query_and_getter_observation_forwarding() {
    test_snapshot.reset();
    dispatching = nullptr;
    original_query = reinterpret_cast<void*>(&query_fixture);
    query_total.store(0); query_outside.store(0); query_mouse.store(0); query_mouse_outside.store(0);
    assert(query_entry(0x100a, nullptr) == -13.25f);
    assert(query_entry(0x57, nullptr) == -13.25f);
    DispatchState state;
    dispatching = &state;
    assert(query_entry(0x2001, nullptr) == -13.25f);
    dispatching = nullptr;
    assert(query_total.load() == 3 && query_outside.load() == 2);
    assert(query_mouse.load() == 2 && query_mouse_outside.load() == 1);

    original_getter = reinterpret_cast<void*>(&getter_fixture);
    getter_total.store(0); getter_outside.store(0); getter_mouse.store(0); getter_mouse_outside.store(0); getter_caller_overflow.store(0);
    for (auto& slot : getter_callers) { slot.key.store(0); slot.count.store(0); }
    getter_fixture_calls = 0;
    int device = 0;
    uint32_t flags = 0;
    assert(getter_entry(&device, 0x100a, &flags) == -7.5f);
    assert(getter_fixture_device == &device && getter_fixture_id == 0x100a && getter_fixture_flags == &flags);
    assert(flags == 0x13579bdf);
    assert(getter_entry(&device, 0x2000, nullptr) == -7.5f && getter_fixture_flags == nullptr);
    assert(getter_entry(&device, 0x57, &flags) == -7.5f);
    dispatching = &state;
    assert(getter_entry(&device, 0x100a, &flags) == -7.5f);
    dispatching = nullptr;
    assert(getter_fixture_calls == 4 && getter_total.load() == 4 && getter_mouse.load() == 3);
    assert(getter_outside.load() == 3 && getter_mouse_outside.load() == 2);
    uint64_t observed = 0;
    for (const auto& slot : getter_callers) observed += slot.count.load();
    assert(observed == 3 && getter_caller_overflow.load() == 0);

    // Exercise title-relative normalization, repeated keys and bounded overflow
    // independently of the test executable's actual return addresses.
    base_address = 0x140000000ull;
    for (auto& slot : getter_callers) { slot.key.store(0); slot.count.store(0); }
    observe_getter_caller(0x100a, base_address + 0x1234);
    observe_getter_caller(0x100a, base_address + 0x1234);
    assert(getter_callers[0].key.load() == ((uint64_t{0x1234} << 32) | 0x100a));
    assert(getter_callers[0].count.load() == 2);
    for (uint32_t i = 1; i <= 8; ++i) observe_getter_caller(0x2000, base_address + i);
    assert(getter_caller_overflow.load() == 1);
}

template<class T> void fixture_field(void* object, ptrdiff_t offset, T value) {
    std::memcpy(static_cast<uint8_t*>(object) + offset, &value, sizeof(value));
}

alignas(uint64_t) std::array<uint8_t, 328> binding_fixture_outer{}, binding_fixture_inner{};
alignas(uint64_t) std::array<uint8_t, 104> binding_fixture_storage{};
alignas(uint64_t) std::array<uint8_t, 72> binding_fixture_record{};
BindingIdList binding_fixture_ids{32, 1, {0x1000}};
void* binding_fixture_physical = binding_fixture_storage.data() + 8;
void* binding_fixture_seen_context = nullptr;
const BindingIdList* binding_fixture_seen_list = nullptr;
unsigned binding_fixture_eligible_calls = 0, binding_fixture_associate_calls = 0, binding_fixture_select_calls = 0;
bool binding_fixture_eligible_result = true, binding_fixture_selected = true;

__declspec(noinline) bool eligible_binding_fixture(void* context, const BindingIdList* list) {
    assert(in_input_callback());
    binding_fixture_seen_context = context;
    binding_fixture_seen_list = list;
    ++binding_fixture_eligible_calls;
    return binding_fixture_eligible_result;
}

__declspec(noinline) uintptr_t associate_binding_fixture(void* physical, void* list, void* binding) {
    assert(in_input_callback() && physical == binding_fixture_physical && binding == binding_fixture_record.data());
    assert(list == physical || list == static_cast<uint8_t*>(physical) + 16);
    ++binding_fixture_associate_calls;
    fixture_field<uint32_t>(list, 4, observed_field<uint32_t>(list, 4) + 1);
    return uintptr_t{0x12345678};
}

__declspec(noinline) void select_binding_fixture(uint32_t id, void* physical, uint32_t serial) {
    assert(in_input_callback() && id == 0x1000 && physical == binding_fixture_physical);
    ++binding_fixture_select_calls;
    fixture_field<uintptr_t>(physical, 32, binding_fixture_selected ? reinterpret_cast<uintptr_t>(binding_fixture_record.data()) : 0);
    fixture_field<uint32_t>(physical, 20, binding_fixture_selected ? 1u : 0u);
    fixture_field<uint32_t>(physical, 88, serial);
}

using ContextAbi = uintptr_t(*)(void*);
using EligibleAbi = bool(*)(void*, const BindingIdList*);
using AssociateAbi = uintptr_t(*)(void*, void*, void*);
using SelectAbi = void(*)(uint32_t, void*, uint32_t);
ContextAbi volatile context_entry = &process_binding_context;
EligibleAbi volatile eligible_entry = &eligible_binding;
AssociateAbi volatile associate_entry = &associate_binding;
SelectAbi volatile select_entry = &select_binding;

__declspec(noinline) uintptr_t binding_context_fixture(void* context) {
    assert(in_input_callback() && binding_context && binding_context->pointer == context);
    if (context == binding_fixture_outer.data()) {
        assert(binding_context->id == 41 && binding_context->masks[2] == 32);
        assert(context_entry(binding_fixture_inner.data()) == uintptr_t{0x98765432});
        assert(binding_context->pointer == context && binding_context->id == 41);
        assert(eligible_entry(context, &binding_fixture_ids));
        assert(associate_entry(binding_fixture_physical, binding_fixture_physical, binding_fixture_record.data()) == uintptr_t{0x12345678});
        assert(associate_entry(binding_fixture_physical, static_cast<uint8_t*>(binding_fixture_physical) + 16,
            binding_fixture_record.data()) == uintptr_t{0x12345678});
        select_entry(0x1000, binding_fixture_physical, 17);
        return uintptr_t{0xabcdef01};
    }
    assert(context == binding_fixture_inner.data() && binding_context->id == 42);
    return uintptr_t{0x98765432};
}

void test_binding_observation_forwarding_and_snapshots() {
    original_binding_context = reinterpret_cast<void*>(&binding_context_fixture);
    original_binding_eligible = reinterpret_cast<void*>(&eligible_binding_fixture);
    original_binding_associate = reinterpret_cast<void*>(&associate_binding_fixture);
    original_binding_select = reinterpret_cast<void*>(&select_binding_fixture);
    binding_fixture_outer.fill(0); binding_fixture_inner.fill(0);
    binding_fixture_storage.fill(0); binding_fixture_record.fill(0);
    fixture_field<uint16_t>(binding_fixture_outer.data(), 300, 41);
    fixture_field<uint16_t>(binding_fixture_inner.data(), 300, 42);
    fixture_field<uint64_t>(binding_fixture_outer.data(), 304, 8);
    fixture_field<uint64_t>(binding_fixture_outer.data(), 312, 16);
    fixture_field<uint64_t>(binding_fixture_outer.data(), 320, 32);
    fixture_field<uint32_t>(binding_fixture_physical, -8, 0x1000);
    fixture_field<uint32_t>(binding_fixture_record.data(), 24, 4);
    fixture_field<uint32_t>(binding_fixture_record.data(), 28, 3);
    fixture_field<uint8_t>(binding_fixture_record.data(), 64, 2);
    fixture_field<uint8_t>(binding_fixture_record.data(), 65, 1);
    binding_fixture_eligible_result = binding_fixture_selected = true;
    const BindingContext previous{nullptr, 99, {1, 2, 3}};
    binding_context = &previous;
    const auto contexts = binding_context_calls.load();
    auto& mouse = binding_watches[1];
    const auto yes = mouse.eligible_yes.load(), associates = mouse.associations.load(), selected = mouse.selections.load();
    assert(context_entry(binding_fixture_outer.data()) == uintptr_t{0xabcdef01});
    assert(binding_context == &previous && binding_context_calls.load() == contexts + 2);
    assert(binding_fixture_seen_context == binding_fixture_outer.data() && binding_fixture_seen_list == &binding_fixture_ids);
    assert(mouse.eligible_yes.load() == yes + 1 && mouse.associations.load() == associates + 2);
    assert(mouse.selections.load() == selected + 1 && mouse.context.load() == 41);
    assert(mouse.masks[0].load() == 8 && mouse.masks[1].load() == 16 && mouse.masks[2].load() == 32);
    assert(mouse.primary.load() == 1 && mouse.secondary.load() == 1 && mouse.list_kind.load() == 1);
    assert(mouse.state.load() == 3 && mouse.flags.load() == 0x102 && mouse.order.load() == 4);
    assert(mouse.binding.load() == reinterpret_cast<uintptr_t>(binding_fixture_record.data()));
    assert(mouse.selected.load() == mouse.binding.load() && mouse.serial.load() == 17);
    binding_context = nullptr;
    binding_fixture_selected = false;
    select_entry(0x1000, binding_fixture_physical, 99);
    assert(mouse.secondary.load() == 0 && mouse.selected.load() == 0 && mouse.serial.load() == 99);
    assert(mouse.context.load() == 0xffffu);

    const auto empty = binding_eligible_empty.load(), bad = binding_eligible_bad_list.load();
    const auto no = mouse.eligible_no.load(), mixed = mouse.eligible_mixed.load();
    BindingIdList ids{32, 0, {}};
    binding_fixture_eligible_result = false;
    assert(!eligible_entry(binding_fixture_outer.data(), &ids));
    assert(binding_eligible_empty.load() == empty + 1);
    ids.count = 2; ids.ids[0] = 0x1000; ids.ids[1] = 0x57;
    assert(!eligible_entry(binding_fixture_outer.data(), &ids));
    assert(mouse.eligible_no.load() == no + 1 && mouse.eligible_mixed.load() == mixed + 1);
    assert(mouse.list_count.load() == 2 && binding_watches[0].eligible_no.load() != 0);
    ids.count = 1; ids.ids[0] = 0x2000;
    const auto cursor_no = binding_watches[2].eligible_no.load();
    assert(!eligible_entry(binding_fixture_outer.data(), &ids));
    assert(binding_watches[2].eligible_no.load() == cursor_no + 1);
    ids.count = 33;
    assert(!eligible_entry(binding_fixture_outer.data(), &ids));
    ids.capacity = 0; ids.count = 1;
    assert(!eligible_entry(binding_fixture_outer.data(), &ids));
    assert(binding_eligible_bad_list.load() == bad + 2);
    assert(binding_fixture_associate_calls == 2 && binding_fixture_select_calls == 2);
}

__declspec(noinline) uintptr_t binding_size_fixture(void* context) {
    assert(in_input_callback() && binding_context && binding_context->pointer == context);
    return uintptr_t{0x24681357};
}

void test_binding_aggregate_observations() {
    original_binding_context = reinterpret_cast<void*>(&binding_size_fixture);
    original_binding_eligible = reinterpret_cast<void*>(&eligible_binding_fixture);
    alignas(uint64_t) std::array<uint8_t, 328> context{};
    fixture_field<uint16_t>(context.data(), 300, 73);
    const auto zero = binding_context_zero.load(), nonzero = binding_context_nonzero.load();
    const auto sum = binding_context_sum.load(), bad = binding_context_bad.load();
    const auto post = binding_context_post_nonzero.load();
    assert(context_entry(context.data()) == uintptr_t{0x24681357});
    fixture_field<uint32_t>(context.data(), 0, 4);
    fixture_field<uint32_t>(context.data(), 4, 3);
    // Count observations must not follow the array pointer or call native helpers.
    fixture_field<uintptr_t>(context.data(), 8, uintptr_t{1});
    assert(context_entry(context.data()) == uintptr_t{0x24681357});
    assert(binding_context_zero.load() == zero + 1 && binding_context_nonzero.load() == nonzero + 1);
    assert(binding_context_sum.load() == sum + 3 && binding_context_max.load() >= 3);
    assert(binding_context_bad.load() == bad && binding_context_post_nonzero.load() == post + 1);
    fixture_field<uint32_t>(context.data(), 4, 5);
    assert(context_entry(context.data()) == uintptr_t{0x24681357});
    assert(binding_context_bad.load() == bad + 1);

    for (auto& slot : binding_eligible_ids) slot.store(0);
    const auto total = binding_eligible_total.load(), other = binding_eligible_other_only.load();
    const auto yes = binding_eligible_yes.load(), dropped = binding_eligible_id_overflow.load();
    BindingIdList ids{32, 9, {0x3000,0x3001,0x3002,0x3003,0x3004,0x3005,0x3006,0x3007,0x3008}};
    binding_fixture_eligible_result = true;
    assert(eligible_entry(context.data(), &ids));
    assert(binding_eligible_total.load() == total + 1 && binding_eligible_other_only.load() == other + 1);
    assert(binding_eligible_yes.load() == yes + 1 && binding_eligible_id_overflow.load() == dropped + 1);
    for (size_t i = 0; i < binding_eligible_ids.size(); ++i)
        assert(binding_eligible_ids[i].load() == uint64_t{0x3001} + i);
    ids.count = 33;
    assert(eligible_entry(context.data(), &ids));
    assert(binding_eligible_total.load() == total + 2 && binding_eligible_other_only.load() == other + 1);
    assert(binding_eligible_id_overflow.load() == dropped + 1);
}

void test_binding_hook_manifest() {
    const auto manifest = hooks();
    assert(manifest.size() == 26);
    const auto kbm = std::find_if(manifest.begin(), manifest.end(), [](const Hook& hook) { return hook.rva == 0x4bd2520; });
    assert(kbm != manifest.end() && kbm->detour == reinterpret_cast<void*>(&keyboard_mouse_query) && kbm->prefix.size() == 13);
    for (const auto rva : {size_t{0x1d67c0}, size_t{0x1d6ab0}, size_t{0x1d69d0}, size_t{0xeeae10}, size_t{0x41c7940}, size_t{0x17235b0}, size_t{0x45bc360}, size_t{0x51889f0}, size_t{0x45bcb40}, size_t{0x17fe1c0}}) {
        const auto found = std::find_if(manifest.begin(), manifest.end(), [rva](const Hook& hook) { return hook.rva == rva; });
        assert(found != manifest.end() && found->detour && found->original && found->prefix.size() >= 5);
        assert(found->prefix[0] == ((rva == 0x45bc360 || rva == 0x45bcb40) ? 0x55 : 0x41)
            && found->prefix[1] == ((rva == 0x45bc360 || rva == 0x45bcb40) ? 0x41 : (rva == 0x17fe1c0 ? 0x56 : 0x57)));
    }
}

void test_movie_pointer_projection() {
    CandidateFields fields;
    fields.mask = candidate_full_mask;
    fields.wrapper_state = 1;
    fields.context_nonnull = true;
    fields.flag_byte = 0x04;
    fields.viewport = {3840, 2160, 100, 60, 3500, 2000};
    fields.matrix[0] = fields.matrix[5] = ui_float_bits(0.05f);
    const raw::ClientPointer pointer{960, 540, 1920, 1080};
    const auto projected = movie_pointer_position(fields, pointer);
    assert(projected && (*projected)[0] == 1820.0f && (*projected)[1] == 1020.0f);
    assert(!movie_pointer_position(fields, {25, 25, 1920, 1080}));
    fields.buttons = 1;
    assert(!movie_pointer_position(fields, pointer));
    fields.buttons = 0;
    fields.flag_byte |= 0x10;
    assert(!movie_pointer_position(fields, pointer));
    fields.flag_byte = 0x04;
    fields.matrix[5] = 0;
    assert(!movie_pointer_position(fields, pointer));
}

std::array<uint8_t, 0x400> class_fixture_vm{};
std::array<uint8_t, 0x40> class_fixture_object{};
std::array<uint8_t, 0xe0> class_fixture_traits{}, class_fixture_instance{};
int class_fixture_releases = 0;
int class_fixture_resolves = 0;

void* resolve_mouse_class_fixture(void* vm, const As3Name* name, void* domain) {
    assert(vm == class_fixture_vm.data() && domain == class_fixture_traits.data());
    assert(name->length == sizeof("scaleform.gfx.MouseEventEx") - 1 && std::strcmp(name->bytes, "scaleform.gfx.MouseEventEx") == 0);
    ++class_fixture_resolves;
    return class_fixture_object.data();
}

void release_mouse_class_fixture(void** object) {
    assert(*object == class_fixture_object.data() && !observed_field<void*>(class_fixture_vm.data(), 0x348));
    ++class_fixture_releases;
    const auto refs = observed_field<uint32_t>(*object, 8);
    fixture_field(*object, 8, refs - 1);
}

void* mouse_class_data_fixture(size_t rva) {
    if (rva == as3_class_resolver_rva) return reinterpret_cast<void*>(&resolve_mouse_class_fixture);
    if (rva == as3_class_release_rva) return reinterpret_cast<void*>(&release_mouse_class_fixture);
    return reinterpret_cast<void*>(rva + 0x140000000ull);
}

void test_mouse_class_publication_ownership() {
    const auto previous_data = test_data;
    test_data = &mouse_class_data_fixture;
    void* vm = class_fixture_vm.data();
    void* object = class_fixture_object.data();
    void* traits = class_fixture_traits.data();
    void* instance = class_fixture_instance.data();
    int root = 0;
    fixture_field<void*>(vm, 0x300, &root);
    fixture_field<uint8_t>(vm, 0x3f8, 1);
    fixture_field(vm, 0x1c8, traits);
    fixture_field(object, 0, data(0x663e7d0));
    fixture_field<uint32_t>(object, 8, 4);
    fixture_field(object, 0x28, traits);
    fixture_field(traits, 0x98, vm);
    fixture_field(traits, 0xd0, instance);
    fixture_field(instance, 0xa0, object);
    fixture_field(instance, 0xd8, data(0x6733778));
    {
        ScopedMouseEventClass scope;
        assert(!initialize_mouse_event_class(vm, &root, scope));
        assert(!observed_field<void*>(vm, 0x348) && observed_field<uint32_t>(object, 8) == 4);
    }
    fixture_field(instance, 0xd8, data(0x6734648));
    {
        ScopedMouseEventClass scope;
        assert(initialize_mouse_event_class(vm, &root, scope));
        assert(observed_field<void*>(vm, 0x348) == object && observed_field<uint32_t>(object, 8) == 5);
        ScopedMouseEventClass borrowed;
        assert(initialize_mouse_event_class(vm, &root, borrowed) && !borrowed.installed);
    }
    assert(!observed_field<void*>(vm, 0x348) && observed_field<uint32_t>(object, 8) == 4);
    assert(class_fixture_resolves == 2 && class_fixture_releases == 1);
    test_data = previous_data;
}

void test_script_listener_chain_bounds() {
    std::array<uint8_t, 0x50> recipient{};
    std::array<uint8_t, 16> phases{}, listeners{};
    std::array<uint8_t, 0x70> map{};
    std::array<uint8_t, 0x20> key{}, collision{};
    fixture_field(recipient.data(), 0x48, phases.data());
    fixture_field(phases.data(), 8, map.data());
    fixture_field<uint32_t>(map.data(), 8, 3);
    fixture_field<uint32_t>(key.data(), 0x1c, 1);
    fixture_field<uint32_t>(collision.data(), 0x1c, 5);
    fixture_field<int64_t>(map.data(), 0x28, 2);
    fixture_field(map.data(), 0x30, collision.data());
    fixture_field<int64_t>(map.data(), 0x40, -1);
    fixture_field(map.data(), 0x48, key.data());
    fixture_field(map.data(), 0x50, listeners.data());
    fixture_field<uint64_t>(listeners.data(), 8, 2);
    const auto unchanged = map;
    assert(matching_script_listeners(recipient.data(), key.data(), 0) == 2);
    assert(matching_script_listeners(recipient.data(), key.data(), 1) == 0);
    assert(map == unchanged);
    fixture_field<int64_t>(map.data(), 0x28, -1);
    assert(matching_script_listeners(recipient.data(), key.data(), 0) == 0);
    fixture_field<int64_t>(map.data(), 0x28, 1);
    assert(!matching_script_listeners(recipient.data(), key.data(), 0));
    fixture_field<int64_t>(map.data(), 0x28, -2);
    assert(matching_script_listeners(recipient.data(), key.data(), 0) == 0);
    fixture_field<uint32_t>(map.data(), 8, 0xffffffffu);
    assert(!matching_script_listeners(recipient.data(), key.data(), 0));
    assert(!matching_script_listeners(recipient.data(), key.data(), 2));

    fixture_field<uint32_t>(map.data(), 8, 3);
    fixture_field<int64_t>(map.data(), 0x28, 2);
    std::array<uint8_t, 0x308> vm{};
    std::array<uint8_t, 0x348> root{};
    std::array<uint8_t, 0x48> event{};
    fixture_field(recipient.data(), 0x40, vm.data());
    fixture_field(vm.data(), 0x300, root.data());
    fixture_field(root.data(), 0x340, key.data());
    fixture_field(event.data(), 0x40, key.data());
    const auto previous_original = original_as3_event_dispatch;
    const auto previous_vm = motion_dispatch_vm;
    original_as3_event_dispatch = reinterpret_cast<void*>(+[](void*, const void*, uint8_t capture) -> bool {
        assert(in_input_callback());
        return capture == 0;
    });
    motion_dispatch_vm = nullptr;
    const auto routes = movie_motion_routes.load(), moves = movie_motion_move_routes.load();
    const auto registrations = movie_motion_registrations.load();
    assert(!dispatch_as3_event(reinterpret_cast<void*>(1), reinterpret_cast<void*>(2), 1));
    assert(movie_motion_routes.load() == routes);
    motion_dispatch_vm = vm.data();
    assert(dispatch_as3_event(recipient.data(), event.data(), 0));
    assert(movie_motion_routes.load() == routes + 1 && movie_motion_move_routes.load() == moves + 1
        && movie_motion_registrations.load() == registrations + 2);
    motion_dispatch_vm = previous_vm;
    original_as3_event_dispatch = previous_original;
}

// Only the title structures touched by this module exist in the fixture.
// Native helpers remain ordinary machine-call boundaries, including observers
// called synchronously while the native recursive mutex is already held.
alignas(uintptr_t) std::array<uint8_t, 0x2800> fixture_manager{};
alignas(uintptr_t) std::array<uint8_t, 8 * 48> fixture_records{};
alignas(uintptr_t) std::array<uint8_t, 0x3900> fixture_root{};
std::array<uint8_t, 0x4000> fixture_second_pad{};
const uint32_t* fixture_names = nullptr;
uint8_t fixture_device = 0;
std::recursive_mutex fixture_native_mutex;
unsigned fixture_registers = 0, fixture_unregisters = 0, fixture_presses = 0, fixture_releases = 0;
unsigned fixture_activity = 0, fixture_mapper_calls = 0;
std::vector<uint32_t> fixture_resets;
HANDLE fixture_dispatch_entered = nullptr, fixture_dispatch_continue = nullptr;
bool fixture_disable_in_dispatch = false, fixture_reenable_in_dispatch = false, fixture_reject_activity = false;
bool fixture_pad_registered = true;
bool fixture_mapper_accepts = true;

void set_fixture_enabled(bool enabled) {
    const auto previous = current_settings();
    auto snapshot = std::make_shared<Snapshot>();
    snapshot->generation = previous ? previous->generation + 1 : 1;
    snapshot->settings.enabled = enabled;
    std::atomic_store(&test_snapshot, std::shared_ptr<const Snapshot>(snapshot));
    raw::set_enabled(enabled);
    if (!enabled) request_disable();
}

void* fixture_data(size_t rva) {
    if (rva == 0xab77b90) return fixture_manager.data();
    if (rva == 0xab778d0) return fixture_root.data();
    if (rva == 0xab7b190) return fixture_second_pad.data();
    if (rva == 0x6191240) return const_cast<uint32_t*>(fixture_names);
    if (rva == 0x9ab1bc0) return &fixture_device;
    if (rva == 0xa9b3f50) { static uint32_t frame = 7; return &frame; }
    if (rva >= 0xab7a0c0 && rva < 0xab7a0c0 + fixture_records.size())
        return fixture_records.data() + (rva - 0xab7a0c0);
    assert(false);
    return nullptr;
}

intptr_t fixture_lock(void*) { fixture_native_mutex.lock(); return 0; }
intptr_t fixture_unlock(void*) { fixture_native_mutex.unlock(); return 0; }
uint8_t fixture_index(void*) { return 3; }
bool fixture_registered(uint8_t index) { return index <= 31 && (index != 4 || fixture_pad_registered); }

void fixture_listener(bool present) {
    fixture_records.fill(0);
    if (present) {
        *reinterpret_cast<uintptr_t*>(fixture_records.data()) = reinterpret_cast<uintptr_t>(fixture_manager.data());
        *reinterpret_cast<uintptr_t*>(fixture_records.data() + 8) = base_address + 0x41c94d0;
        fixture_records[40] = 3;
    }
}

intptr_t fixture_mapper(void*, const NativeEvent*) {
    ++fixture_mapper_calls;
    if (fixture_mapper_accepts) ++*reinterpret_cast<uint16_t*>(fixture_manager.data() + 9912);
    return 19;
}

void fixture_register(uint32_t index) {
    assert(index == 3);
    ++fixture_registers;
    fixture_listener(true);
    const NativeEvent held{(0x58u << 8) | index, 7, 0, 1.0f};
    assert(mapper(fixture_manager.data(), &held) == 19);
    // Registration also primes current physical state through the real query.
    assert(query(0x1000, nullptr) >= 0.0f);
}

void fixture_unregister(uint32_t index) {
    assert(index == 3);
    ++fixture_unregisters;
    const NativeEvent release{(0x58u << 8) | index, 11, 0, 0.0f};
    assert(mapper(fixture_manager.data(), &release) == 19);
    fixture_listener(false);
}

intptr_t fixture_button(void*, uint32_t id, uint8_t down) {
    assert(id >= 0x1000 && id <= 0x1004);
    if (down) ++fixture_presses;
    else ++fixture_releases;
    return 0;
}

intptr_t fixture_reset(uint32_t token) { fixture_resets.push_back(token); return 0; }
intptr_t fixture_activity_owner(void* root) {
    assert(in_input_callback());
    // A fixed millisecond timestamp deliberately cannot distinguish activity.
    *reinterpret_cast<uint32_t*>(static_cast<uint8_t*>(root) + 14356) = 7;
    *(static_cast<uint8_t*>(root) + 14373) = 1;
    return 47;
}
void fixture_record_activity(void* root, uint32_t token) {
    ++fixture_activity;
    if (!fixture_reject_activity) {
        *reinterpret_cast<uint32_t*>(static_cast<uint8_t*>(root) + 0x3844) = token;
        assert(activity(root) == 47);
    }
}
intptr_t fixture_frame() { return 23; }
unsigned fixture_device_settings_calls = 0, fixture_device_token_calls = 0;
void fixture_device_settings(void* root) {
    assert(root == fixture_root.data());
    ++fixture_device_settings_calls;
}
uintptr_t fixture_device_token() { return ++fixture_device_token_calls; }
unsigned fixture_rebuilds = 0;
const void* created_context = nullptr;
void create_fixture(void* context, const void*) { created_context = context; }
void* fixture_title_alloc(uint64_t, uint64_t bytes) { return std::malloc(bytes); }
intptr_t fixture_queue_rebuild(void* pad) {
    assert(pad == fixture_root.data() || pad == fixture_second_pad.data());
    return ++fixture_rebuilds;
}

alignas(8) std::array<uint8_t, 352 * (std::size(injected_actions) + 1)> fixture_menu_states{};
float fixture_look_normal = 0.0f;
std::vector<std::pair<uint32_t, float>> fixture_menu_sets;

void fixture_menu_lookup(void* mapper, uint8_t* id, uint32_t hash) {

    assert(mapper == fixture_root.data() + 0x2c0);
    uint16_t found = 0;
    for (size_t i = 0; i < std::size(injected_actions); ++i)
        if (injected_actions[i].hash == hash) found = static_cast<uint16_t>(i + 1);
    std::memcpy(id, &found, 2);
    id[2] = 1;
    id[3] = 0;
}

uint8_t* fixture_menu_state(void* table, uint8_t device, uint16_t id, uint8_t id_device) {
    return table == fixture_menu_states.data() && id && device == id_device ? fixture_menu_states.data() + 352 * id : nullptr;
}

void* fixture_action_component(void* state) { return state; }
float fixture_action_value(void*, uint32_t) { return fixture_look_normal; }

intptr_t fixture_menu_set(void*, const uint8_t* id, float value) {

    uint16_t index = 0;
    std::memcpy(&index, id, 2);
    fixture_menu_sets.emplace_back(injected_actions[index - 1].hash, value);
    return 0;
}
HostSource fixture_host;
bool fixture_disable_during_host_query = false;
int32_t fixture_host_query(HostSource* source) {
    if (source->size != sizeof(HostSource) || source->version != 1) return -1;
    if (fixture_disable_during_host_query) {
        fixture_disable_during_host_query = false;
        std::thread operator_thread([] { set_fixture_enabled(false); });
        operator_thread.join();
        assert(!drained());
    }
    source->kind = fixture_host.kind;
    source->physical = fixture_host.physical;
    source->revision = fixture_host.revision;
    return 0;
}

void fixture_dispatch(void* device) {
    if (fixture_dispatch_entered) {
        assert(SetEvent(fixture_dispatch_entered));
        assert(WaitForSingleObject(fixture_dispatch_continue, 2000) == WAIT_OBJECT_0);
    }
    if (fixture_disable_in_dispatch) {
        set_fixture_enabled(false);
        assert(!drained());
        if (fixture_reenable_in_dispatch) {
            // A nested game frame drains the old epoch before the outer native
            // dispatcher resumes; the old TLS sample must remain invalid.
            assert(frame() == 23);
            assert(drained());
            set_fixture_enabled(true);
        }
    }
    query(0x100a, nullptr);
    scalar(device, nullptr, 0x100a, nullptr, -4.0f);
}

void* fixture_native(size_t rva) {
    switch (rva) {
    case 0x4b40: return reinterpret_cast<void*>(&fixture_lock);
    case 0x4d9dab0: return reinterpret_cast<void*>(&fixture_unlock);
    case 0x54579f0: return reinterpret_cast<void*>(&fixture_index);
    case 0x52b36c0: return reinterpret_cast<void*>(&fixture_registered);
    case 0x41c9310: return reinterpret_cast<void*>(&fixture_register);
    case 0x41c9760: return reinterpret_cast<void*>(&fixture_unregister);
    case 0x41c9910: return reinterpret_cast<void*>(&fixture_reset);
    case 0x43a1890: return reinterpret_cast<void*>(&button);
    case 0x2232ad0: return reinterpret_cast<void*>(&fixture_record_activity);
    case 0x1cfc650: return reinterpret_cast<void*>(&fixture_device_settings);
    case 0x5935350: return reinterpret_cast<void*>(&fixture_device_token);
    case 0x2231c80: return reinterpret_cast<void*>(&fixture_queue_rebuild);
    case title_alloc_rva: return reinterpret_cast<void*>(&fixture_title_alloc);
    case 0x0b1b050: return reinterpret_cast<void*>(&fixture_menu_lookup);
    case 0x501bdd0: return reinterpret_cast<void*>(&fixture_menu_state);
    case 0x41cc420: return reinterpret_cast<void*>(&fixture_menu_set);
    case 0x501bc50: return reinterpret_cast<void*>(&fixture_action_component);
    case 0x501bc80: return reinterpret_cast<void*>(&fixture_action_value);
    default: assert(false); return nullptr;
    }
}

void reset_lifecycle_fixture(bool preexisting) {
    base_address = 0x140000000ull;
    test_native = &fixture_native;
    test_data = &fixture_data;
    test_after_policy_snapshot = nullptr;
    native_activity_revision.store(0);
    fixture_manager.fill(0);
    fixture_root.fill(0);
    *reinterpret_cast<uintptr_t*>(fixture_manager.data()) = base_address + 0x65b4a10;
    fixture_manager[0x2785] = 1;
    *reinterpret_cast<uint32_t*>(fixture_root.data() + 0x3844) = 0xffffffffu;
    fixture_listener(preexisting);
    bridge = {};
    bridge_stamp.store(0xffffffffu);
    source_index.store(255);
    observed_device_index.store(255);
    source_override = {};
    source_restore_pending.store(false);
    force_waiting_unset.store(false);
    host_source_query = &fixture_host_query;
    fixture_host = {};
    fixture_host.kind = host_source_kbm;
    fixture_host.physical = 0x1000;
    fixture_host.revision = 1;
    last_pad_device.store(0xffu);
    source_publications.store(0);
    fixture_root[0x3810] = 0xff;
    *reinterpret_cast<uint8_t**>(fixture_root.data() + 0x2c0 + 72) = fixture_menu_states.data();
    fixture_root[0x2c0 + 10117] = 1;
    fixture_menu_states.fill(0);
    for (size_t i = 1; i <= std::size(injected_actions); ++i) fixture_menu_states[352 * i + 344] = 2;
    fixture_menu_sets.clear();
    menu_buttons.store(0);
    for (auto& pending : menu_wheel_pending) pending.store(0);
    menu_wheel_pulse = false;
    for (auto& peak : look_peak_milli) peak.store(0);
    fixture_look_normal = 0.0f;
    fixture_device_settings_calls = fixture_device_token_calls = 0;
    fixture_rebuilds = 0;
    bindings_active.store(false);
    native_keys_active.store(false);
    binding_context_nonzero.store(1);
    native_work.store(false);
    disable_requested.store(0);
    disable_applied.store(0);
    overridden_mouse.store(0);
    latest_sample = {};
    dispatching = nullptr;
    fixture_registers = fixture_unregisters = fixture_presses = fixture_releases = 0;
    fixture_activity = fixture_mapper_calls = 0;
    fixture_resets.clear();
    fixture_disable_in_dispatch = fixture_reenable_in_dispatch = fixture_reject_activity = false;
    fixture_pad_registered = true;
    fixture_mapper_accepts = true;
    original_dispatch = reinterpret_cast<void*>(&fixture_dispatch);
    original_frame = reinterpret_cast<void*>(&fixture_frame);
    original_button = reinterpret_cast<void*>(&fixture_button);
    original_mapper = reinterpret_cast<void*>(&fixture_mapper);
    original_activity = reinterpret_cast<void*>(&fixture_activity_owner);
    original_query = reinterpret_cast<void*>(&query_fixture);
    original_scalar = reinterpret_cast<void*>(&scalar_fixture);
    raw::test_mouse = {};
    raw::test_mouse.buttons = raw::test_mouse.pressed = 1;
    raw::test_mouse.dx = 9;
    raw::test_enabled = false;
    raw::test_gate_writes = 0;
    test_snapshot.reset();
    set_fixture_enabled(true);
}

void test_existing_listener_release_without_unregister() {
    reset_lifecycle_fixture(true);
    dispatch(&fixture_device);
    assert(bridge.attached && !bridge.owned && fixture_registers == 0 && fixture_presses == 1);
    set_fixture_enabled(false);
    assert(!drained());
    assert(frame() == 23);
    assert(drained() && fixture_unregisters == 0 && contains(fixture_manager.data(), 3));
    assert(fixture_releases == 1 && !latest_sample.active);
    assert(std::find(fixture_resets.begin(), fixture_resets.end(), 3u | (0x1000u << 8)) != fixture_resets.end());
    assert(std::find(fixture_resets.begin(), fixture_resets.end(), 3u | (0x100au << 8)) != fixture_resets.end());
}

void test_owned_detach_and_reentrant_observers() {
    reset_lifecycle_fixture(false);
    const auto down = queued_keyboard_down.load(), up = queued_keyboard_up.load();
    dispatch(&fixture_device);
    assert(bridge.owned && fixture_registers == 1 && fixture_mapper_calls == 1);
    assert(queued_keyboard_down.load() == down + 1);
    set_fixture_enabled(false);
    frame();
    assert(drained() && fixture_unregisters == 1 && !contains(fixture_manager.data(), 3));
    assert(fixture_mapper_calls == 2 && queued_keyboard_up.load() == up + 1);
    assert(fixture_resets.empty());
}

void test_mouse_mapper_acceptance_observation() {
    reset_lifecycle_fixture(true);
    observed_device_index.store(3);
    const auto down = queued_mouse_down.load(), up = queued_mouse_up.load();
    const auto nonzero = queued_mouse_axis_nonzero.load(), zero = queued_mouse_axis_zero.load();
    const auto keyboard = queued_keyboard_down.load(), cursor = queued_cursor_nonzero.load();
    const NativeEvent press{(0x1000u << 8) | 3, 7, 0, 1.0f};
    const NativeEvent release{(0x1000u << 8) | 3, 11, 0, 0.0f};
    const NativeEvent axis{(0x100au << 8) | 3, 1, 0, 6.0f};
    const NativeEvent reset{(0x100bu << 8) | 3, 1, 0, 0.0f};
    const NativeEvent position{(0x2000u << 8) | 3, 1, 0, 0.25f};
    assert(mapper(fixture_manager.data(), &press) == 19);
    assert(mapper(fixture_manager.data(), &release) == 19);
    assert(mapper(fixture_manager.data(), &axis) == 19);
    assert(mapper(fixture_manager.data(), &reset) == 19);
    assert(mapper(fixture_manager.data(), &position) == 19);
    assert(queued_cursor_nonzero.load() == cursor + 1);
    assert(queued_mouse_down.load() == down + 1 && queued_mouse_up.load() == up + 1);
    assert(queued_mouse_axis_nonzero.load() == nonzero + 1 && queued_mouse_axis_zero.load() == zero + 1);
    fixture_mapper_accepts = false;
    assert(mapper(fixture_manager.data(), &press) == 19);
    assert(mapper(fixture_manager.data(), &axis) == 19);
    assert(mapper(fixture_manager.data(), &position) == 19);
    assert(fixture_mapper_calls == 6 + 3 + 2 && alias_records.load() >= 3 && queued_keyboard_down.load() == keyboard);
    assert(queued_cursor_nonzero.load() == cursor + 1);
    assert(queued_mouse_down.load() == down + 1 && queued_mouse_axis_nonzero.load() == nonzero + 1);
}

void test_mouse_drives_injected_actions() {

    reset_lifecycle_fixture(false);
    dispatch(&fixture_device);
    observed_device_index.store(3);
    const NativeEvent press{(0x1000u << 8) | 3, 7, 0, 1.0f};
    const NativeEvent release{(0x1000u << 8) | 3, 11, 0, 0.0f};
    const NativeEvent wheel{(0x1009u << 8) | 3, 1, 0, -2.0f};
    mapper(fixture_manager.data(), &press);
    mapper(fixture_manager.data(), &wheel);

    const auto sets = [](uint32_t hash) {
        return std::count_if(fixture_menu_sets.begin(), fixture_menu_sets.end(),
            [hash](const auto& set) { return set.first == hash && set.second == 1.0f; });
    };
    for (int i = 0; i < 5; ++i) frame();
    assert(sets(0xc7b5340a) == 5 && sets(0x05ca7c52) == 2 && sets(0x6319db71) == 0);

    fixture_menu_sets.clear();
    fixture_look_normal = -0.5f;
    {
        std::lock_guard<std::mutex> lock(sample_mutex);
        latest_sample.active = true;
        latest_sample.x = 48.0f;
        latest_sample.y = 0.0f;
    }
    frame();
    assert(std::none_of(fixture_menu_sets.begin(), fixture_menu_sets.end(),
        [](const auto& set) { return set.first == 0xa987235f || set.first == 0xd2047988; }));
    assert(look_peak_milli[0].load() == 500 && look_peak_milli[1].load() == 500);
    latest_sample = {};

    mapper(fixture_manager.data(), &release);
    fixture_menu_sets.clear();
    fixture_menu_states[352 * 2 + 344] = 0;
    menu_buttons.fetch_or(2u);
    frame();
    assert(fixture_menu_sets.empty() && action_flags[1].load() == 0x100u);
}

void test_constructor_generation_drops_ownership() {
    reset_lifecycle_fixture(false);
    dispatch(&fixture_device);
    assert(bridge.owned);
    ++fixture_manager[0x2785];
    fixture_listener(true);
    *reinterpret_cast<uint32_t*>(fixture_root.data() + 0x3844) = (0x3000u << 8) | 4;
    frame();
    assert(fixture_activity == 0 && fixture_registers == 1);
    dispatch(&fixture_device);
    assert(bridge.attached && !bridge.owned && fixture_registers == 1);
    set_fixture_enabled(false);
    frame();
    assert(drained() && fixture_unregisters == 0 && contains(fixture_manager.data(), 3));
}

void test_disable_during_dispatch_has_no_late_publication() {
    reset_lifecycle_fixture(false);
    fixture_disable_in_dispatch = true;
    dispatch(&fixture_device);
    assert(drained() && fixture_presses == 0 && scalar_call.value == -4.0f);
    reset_lifecycle_fixture(false);
    fixture_disable_in_dispatch = fixture_reenable_in_dispatch = true;
    dispatch(&fixture_device);
    assert(fixture_presses == 0 && scalar_call.value == -4.0f);
    assert(current_settings()->settings.enabled && !latest_sample.active);
}

void fixture_disable_after_snapshot() {
    test_after_policy_snapshot = nullptr;
    set_fixture_enabled(false);
    assert(!drained() && !raw::test_enabled);
}

void test_disable_between_snapshot_and_sample_keeps_collector_closed() {
    reset_lifecycle_fixture(true);
    test_after_policy_snapshot = &fixture_disable_after_snapshot;
    const auto writes = raw::test_gate_writes;
    dispatch(&fixture_device);
    assert(drained() && !raw::test_enabled && !latest_sample.active);
    assert(raw::test_gate_writes == writes + 1);
    assert(fixture_presses == 0 && raw::test_mouse.dx == 0 && raw::test_mouse.buttons == 0);
    set_fixture_enabled(true);
    const auto reopened = raw::test_gate_writes;
    dispatch(&fixture_device);
    assert(raw::test_gate_writes == reopened);
    assert(latest_sample.x == 0 && latest_sample.mouse.buttons == 0 && fixture_presses == 0);
}

void test_disable_from_operator_waits_for_inflight_dispatch() {
    reset_lifecycle_fixture(false);
    fixture_dispatch_entered = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    fixture_dispatch_continue = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    assert(fixture_dispatch_entered && fixture_dispatch_continue);
    const auto worker = CreateThread(nullptr, 0, [](void*) -> DWORD { dispatch(&fixture_device); return 0; }, nullptr, 0, nullptr);
    assert(worker && WaitForSingleObject(fixture_dispatch_entered, 2000) == WAIT_OBJECT_0);
    set_fixture_enabled(false);
    assert(!drained());
    assert(SetEvent(fixture_dispatch_continue));
    assert(WaitForSingleObject(worker, 2000) == WAIT_OBJECT_0);
    assert(drained() && fixture_presses == 0 && scalar_call.value == -4.0f);
    CloseHandle(worker);
    CloseHandle(fixture_dispatch_entered);
    CloseHandle(fixture_dispatch_continue);
    fixture_dispatch_entered = fixture_dispatch_continue = nullptr;
}

void test_unavailable_manager_does_not_acknowledge_cleanup() {
    reset_lifecycle_fixture(true);
    dispatch(&fixture_device);
    set_fixture_enabled(false);
    *reinterpret_cast<uintptr_t*>(fixture_manager.data()) = 0;
    frame();
    assert(!drained() && overridden_mouse.load() != 0);
    *reinterpret_cast<uintptr_t*>(fixture_manager.data()) = base_address + 0x65b4a10;
    frame();
    assert(drained() && !fixture_resets.empty());
}

void test_no_work_disable_needs_no_game_callback() {
    reset_lifecycle_fixture(false);
    frame();
    assert(fixture_registers == 0 && !native_work.load());
    set_fixture_enabled(false);
    assert(drained() && fixture_registers == 0 && fixture_releases == 0 && fixture_resets.empty());
}

void test_device_follows_host_in_both_directions() {
    reset_lifecycle_fixture(true);
    dispatch(&fixture_device);
    auto& device = fixture_root[0x3810];
    device = 4;
    fixture_host.kind = host_source_pad;
    frame();
    assert(device == 4 && fixture_device_token_calls == 0 && last_pad_device.load() == 4);
    fixture_host.kind = host_source_kbm;
    fixture_host.revision = 2;
    frame();
    assert(device == 3 && source_override.owned && source_override.previous == 4);
    assert(fixture_device_settings_calls == 1 && fixture_device_token_calls == 1);
    frame();
    assert(fixture_device_token_calls == 1);
    fixture_host.kind = host_source_pad;
    fixture_host.revision = 3;
    frame();
    assert(device == 4 && !source_override.owned && fixture_device_token_calls == 2);
    fixture_host.kind = host_source_kbm;
    fixture_host.revision = 4;
    frame();
    assert(device == 3 && source_override.owned);
    set_fixture_enabled(false);
    frame();
    assert(drained() && device == 4 && !source_override.owned && fixture_device_token_calls == 4);
}

void test_device_waits_for_title_assignment() {
    reset_lifecycle_fixture(true);
    dispatch(&fixture_device);
    frame();
    assert(fixture_root[0x3810] == 0xff && force_waiting_unset.load() && fixture_device_token_calls == 0);
    set_fixture_enabled(false);
    frame();
    assert(drained());
}

void test_device_ownership_yields_to_title_changes() {
    reset_lifecycle_fixture(true);
    dispatch(&fixture_device);
    auto& device = fixture_root[0x3810];
    device = 4;
    frame();
    assert(device == 3 && source_override.previous == 4);
    device = 5;
    frame();
    assert(device == 3 && source_override.owned && source_override.previous == 5);
    device = 6;
    set_fixture_enabled(false);
    frame();
    assert(drained() && device == 6 && !source_override.owned);
}

void test_device_pad_return_requires_registered_pad() {
    reset_lifecycle_fixture(true);
    dispatch(&fixture_device);
    auto& device = fixture_root[0x3810];
    device = 4;
    fixture_pad_registered = false;
    frame();
    assert(device == 3 && last_pad_device.load() == 0xff);
    fixture_host.kind = host_source_pad;
    fixture_host.revision = 2;
    frame();
    assert(device == 3 && fixture_device_token_calls == 1);
    set_fixture_enabled(false);
    frame();
    assert(drained() && device == 4);
}

void test_shared_items_gain_keyboard_rows_and_restore() {
    reset_lifecycle_fixture(true);
    {
        auto snapshot = std::make_shared<Snapshot>();
        snapshot->generation = current_settings()->generation + 1;
        snapshot->settings.enabled = true;
        snapshot->settings.input.keyboard_mouse_bindings = true;
        std::atomic_store(&test_snapshot, std::shared_ptr<const Snapshot>(snapshot));
    }
    constexpr uint32_t frontend_cancel = 0x156F7119, frontend_accept = 0xC7B5340A, move_lr = 0x4D8FB4C1;
    std::array<int32_t, 6> shared_rows = {0x3005, 0xf000, 0x454900, 0x3000, 0x3001, 0x0};
    std::array<uint32_t, 8> shared{};
    shared[1] = 2;
    *reinterpret_cast<int32_t**>(&shared[2]) = shared_rows.data();
    extend_item(shared.data(), frontend_cancel);
    extend_item(shared.data(), frontend_accept);
    extend_item(shared.data(), frontend_cancel);
    const auto rows = *reinterpret_cast<int32_t**>(&shared[2]);
    assert(rows != shared_rows.data() && shared[1] == 5 && items_shared.load() == 1);
    assert(std::equal(shared_rows.begin(), shared_rows.end(), rows));
    auto row = [&](uint32_t i) { return std::array<int32_t, 3>{rows[i * 3], rows[i * 3 + 1], rows[i * 3 + 2]}; };
    assert((row(2) == std::array<int32_t, 3>{0x08, 0xf000, 0x454900}));
    assert((row(3) == std::array<int32_t, 3>{0x1b, 0xf000, 0x454900}));
    assert((row(4) == std::array<int32_t, 3>{0x0d, 0xf000, 0x454900}));

    std::array<int32_t, 3> axis_rows = {0x3010, 0xf000, 0x7100};
    std::array<uint32_t, 8> axis{};
    axis[1] = 1;
    *reinterpret_cast<int32_t**>(&axis[2]) = axis_rows.data();
    extend_item(axis.data(), move_lr);
    const auto axis_extended = *reinterpret_cast<int32_t**>(&axis[2]);
    assert(axis[1] == 3);
    assert(axis_extended[3] == 'A' && axis_extended[5] == 0x7102 && axis_extended[6] == 'D' && axis_extended[8] == 0x7101);

    std::array<uint32_t, 8> unknown{};
    unknown[1] = 1;
    *reinterpret_cast<int32_t**>(&unknown[2]) = axis_rows.data();
    extend_item(unknown.data(), 0x12345678);
    assert(unknown[1] == 1 && *reinterpret_cast<int32_t**>(&unknown[2]) == axis_rows.data());

    restore_items();
    assert(shared[1] == 2 && *reinterpret_cast<int32_t**>(&shared[2]) == shared_rows.data());

    std::array<uint8_t, 32 * 2> items{};
    *reinterpret_cast<uint32_t*>(items.data() + 4) = 2;
    *reinterpret_cast<int32_t**>(items.data() + 8) = shared_rows.data();
    std::array<uint8_t, 16> set{};
    *reinterpret_cast<uint32_t*>(set.data() + 4) = 1;
    *reinterpret_cast<uint8_t**>(set.data() + 8) = items.data();
    std::array<uint8_t, 24> entry{};
    *reinterpret_cast<uint8_t**>(entry.data() + 8) = set.data();
    std::array<uint8_t, 16> sources{};
    *reinterpret_cast<uint32_t*>(sources.data() + 4) = 1;
    *reinterpret_cast<uint8_t**>(sources.data() + 8) = entry.data();
    std::array<uint8_t, 320> context{};
    static std::array<uint32_t, 858> names{};
    names[7] = frontend_accept;
    *reinterpret_cast<uint16_t*>(context.data() + 300) = 7;
    fixture_names = names.data();
    created_context = nullptr;
    original_create_bindings = reinterpret_cast<void*>(&create_fixture);
    create_bindings(context.data(), sources.data());
    assert(created_context == context.data() && *reinterpret_cast<uint32_t*>(items.data() + 4) == 3);
    const auto created_rows = *reinterpret_cast<int32_t**>(items.data() + 8);
    assert(created_rows[6] == 0x0d && created_rows[8] == 0x454900);
    restore_items();
    assert(*reinterpret_cast<uint32_t*>(items.data() + 4) == 2);
    std::free(created_rows);
    assert(axis[1] == 1 && *reinterpret_cast<int32_t**>(&axis[2]) == axis_rows.data());
    std::free(rows);
    std::free(axis_extended);

    dispatch(&fixture_device);
    frame();
    assert(bindings_active.load() && fixture_rebuilds == 2);
    frame();
    assert(fixture_rebuilds == 2);
    set_fixture_enabled(false);
    frame();
    assert(drained() && !bindings_active.load() && fixture_rebuilds == 4);
}

struct NativeContext { uint64_t* args; uint64_t* result; uint32_t argc, result_count; };
__declspec(noinline) uintptr_t kbm_query_fixture(void* context) {
    **reinterpret_cast<uint64_t**>(static_cast<uint8_t*>(context) + 8) = 0;
    return 0x51;
}

void test_keyboard_mouse_query_follows_host() {
    reset_lifecycle_fixture(true);
    original_kbm_query = reinterpret_cast<void*>(&kbm_query_fixture);
    uint64_t result = 7;
    NativeContext context{nullptr, &result, 0, 0};
    assert(keyboard_mouse_query(&context) == 0x51 && result == 1 && kbm_query_true.load() >= 1);
    fixture_host.kind = host_source_pad;
    assert(keyboard_mouse_query(&context) == 0x51 && result == 0);
    fixture_host.kind = 0;
    result = 7;
    assert(keyboard_mouse_query(&context) == 0x51 && result == 0);
    host_source_query = nullptr;
    fixture_host.kind = host_source_kbm;
    assert(keyboard_mouse_query(&context) == 0x51 && result == 0);
    host_source_query = &fixture_host_query;
    set_fixture_enabled(false);
    assert(keyboard_mouse_query(&context) == 0x51 && result == 0);
    frame();
    assert(drained());

    reset_lifecycle_fixture(true);
    original_kbm_query = reinterpret_cast<void*>(&kbm_query_fixture);
    fixture_disable_during_host_query = true;
    assert(keyboard_mouse_query(&context) == 0x51 && result == 1);
    assert(!drained());
    assert(keyboard_mouse_query(&context) == 0x51 && result == 0);
    frame();
    assert(drained());
}

uint8_t profile_fixture_result = 1;
void* profile_fixture_collection = nullptr;
const void* profile_fixture_features = nullptr;
uint32_t profile_fixture_requested = 0;
__declspec(noinline) uint8_t profile_fixture(void* collection, uint32_t requested, const void* features) {
    assert(in_input_callback());
    assert(collection == profile_fixture_collection && features == profile_fixture_features
        && requested == profile_fixture_requested);
    if (profile_fixture_result) fixture_field<uint32_t>(collection, 72, requested);
    return profile_fixture_result;
}
using ProfileAbi = uint8_t(*)(void*, uint32_t, const void*);
ProfileAbi volatile profile_entry = &apply_profile;

void test_profile_inventory_bounds_and_forwarding() {
    const auto previous_data = test_data;
    test_data = &fixture_data;
    alignas(16) std::array<uint8_t, 144> descriptor{};
    alignas(16) std::array<uint8_t, 656 * 128> table{};
    table.fill(0x80);
    auto* collection = fixture_manager.data() + 320;
    fixture_field<const void*>(collection, 0, descriptor.data());
    fixture_field<uint32_t>(collection, 72, 0x11223344);
    fixture_field<uint32_t>(descriptor.data(), 128, 2);
    fixture_field<uint32_t>(descriptor.data(), 132, 3);
    fixture_field<const void*>(descriptor.data(), 136, table.data());
    for (const auto slot : {0u, 3u, 17u}) {
        auto* block = table.data() + (slot / 16) * 656;
        block[slot % 16] = 0;
        fixture_field<uint32_t>(block, 16 + 40 * (slot % 16), slot == 0 ? 0u : slot == 3 ? 0xffffffffu : 0x706c5c6u);
    }
    original_profile_apply = reinterpret_cast<void*>(&profile_fixture);
    profile_fixture_collection = collection;
    profile_fixture_features = descriptor.data() + 16;
    profile_fixture_requested = 0xf130222b;
    profile_fixture_result = 0x7b;
    const auto before_table = table;
    const auto before_descriptor = descriptor;
    const auto calls = profile_inventories[0].calls.load();
    assert(profile_entry(collection, profile_fixture_requested, profile_fixture_features) == 0x7b);
    assert(table == before_table && descriptor == before_descriptor);
    const auto& inventory = profile_inventories[0];
    assert(inventory.calls.load() == calls + 1 && inventory.valid.load() && !inventory.partial.load());
    assert(inventory.selected.load() == profile_fixture_requested && inventory.found.load() == 3);
    assert(inventory.hashes[0].load() == 0 && inventory.hashes[1].load() == 0xffffffffu
        && inventory.hashes[2].load() == 0x706c5c6u);
    profile_fixture_result = 0;
    profile_fixture_requested = 0xc6b9f6e0;
    assert(profile_entry(collection, profile_fixture_requested, profile_fixture_features) == 0);
    assert(inventory.selected.load() == 0xf130222b && !inventory.result.load());
    fixture_field<uint32_t>(descriptor.data(), 128, 3);
    assert(!capture_profiles(collection).valid);
    fixture_field<uint32_t>(descriptor.data(), 128, 1);
    fixture_field<const void*>(descriptor.data(), 136, reinterpret_cast<const void*>(1));
    assert(!capture_profiles(collection).valid);
    fixture_field<uint32_t>(descriptor.data(), 128, 0);
    fixture_field<uint32_t>(descriptor.data(), 132, 0);
    assert(capture_profiles(collection).valid); // Empty maps never follow table.
    fixture_field<const void*>(collection, 0, reinterpret_cast<const void*>(1));
    assert(!capture_profiles(collection).valid);
    fixture_field<const void*>(collection, 0, descriptor.data());
    fixture_field<const void*>(descriptor.data(), 136, table.data());
    fixture_field<uint32_t>(descriptor.data(), 128, 128);
    fixture_field<uint32_t>(descriptor.data(), 132, 33);
    table.fill(0x80);
    for (uint32_t slot = 0; slot < 33; ++slot) {
        auto* block = table.data() + (slot / 16) * 656;
        block[slot % 16] = 1;
        fixture_field<uint32_t>(block, 16 + 40 * (slot % 16), 0x9000u + slot);
    }
    const auto partial = capture_profiles(collection);
    assert(partial.valid && partial.partial && partial.scanned == 64 && partial.kept == 32 && partial.found == 33);
    fixture_field<uint32_t>(descriptor.data(), 132, 2049);
    assert(!capture_profiles(collection).valid);
    fixture_field<uint32_t>(descriptor.data(), 128, 2);
    fixture_field<uint32_t>(descriptor.data(), 132, 1);
    assert(!capture_profiles(collection).valid); // Metadata count mismatch.
    const auto bad = inventory.bad.load();
    assert(profile_entry(collection, profile_fixture_requested, profile_fixture_features) == 0);
    assert(inventory.bad.load() == bad + 1 && !inventory.valid.load() && inventory.kept.load() == 0);
    alignas(uintptr_t) std::array<uint8_t, 208> unknown{};
    profile_fixture_collection = unknown.data();
    const auto unknown_calls = profile_unknown_collection.load();
    assert(profile_entry(unknown.data(), profile_fixture_requested, profile_fixture_features) == 0);
    assert(profile_unknown_collection.load() == unknown_calls + 1);
    assert(status().find("profiles=[{index:0,calls:") != std::string::npos);
    fixture_manager.fill(0);
    test_data = previous_data;
}

void test_profile_ab_opt_in_and_rejections() {
    assert(parse_profile_ab(nullptr) == 0 && parse_profile_ab("") == 0);
    assert(parse_profile_ab("f130222b") == 0xf130222b && parse_profile_ab("0xc6b9f6e0") == 0xc6b9f6e0);
    for (const auto value : {"0706c5c6", "0x0706c5c6", "ffffffff", "f130222b ", "f130222bx", "1"})
        assert(parse_profile_ab(value) == 0);
    ProfileCapture capture;
    capture.valid = true;
    capture.buckets = capture.scanned = 1;
    capture.declared = capture.found = capture.kept = 3;
    capture.hashes[0] = default_profile_hash;
    capture.hashes[1] = 0xf130222b;
    capture.hashes[2] = 0xc6b9f6e0;
    configure_profile_ab(nullptr);
    assert(profile_ab_argument(0, default_profile_hash, capture) == default_profile_hash);
    configure_profile_ab("unsupported");
    assert(profile_ab_invalid.load() && !profile_ab_armed.load());
    for (const auto setting : {"f130222b", "c6b9f6e0"}) {
        configure_profile_ab(setting);
        const auto target = parse_profile_ab(setting);
        assert(profile_ab_argument(0, default_profile_hash, capture) == target);
        for (const auto other : {0u, 0xf130222bu, 0xc6b9f6e0u, 0xc6fbc75cu, 0x599306d9u, 0xffffffffu})
            assert(profile_ab_argument(0, other, capture) == other);
        assert(profile_ab_argument(1, default_profile_hash, capture) == default_profile_hash);
        assert(profile_ab_argument(-1, default_profile_hash, capture) == default_profile_hash);
        auto rejected = capture;
        rejected.valid = false;
        assert(profile_ab_argument(0, default_profile_hash, rejected) == default_profile_hash);
        rejected = capture; rejected.partial = true;
        assert(profile_ab_argument(0, default_profile_hash, rejected) == default_profile_hash);
        rejected = capture; rejected.scanned = 0;
        assert(profile_ab_argument(0, default_profile_hash, rejected) == default_profile_hash);
        rejected = capture; rejected.declared = 4;
        assert(profile_ab_argument(0, default_profile_hash, rejected) == default_profile_hash);
        rejected = capture; rejected.kept = 2;
        assert(profile_ab_argument(0, default_profile_hash, rejected) == default_profile_hash);
        rejected = capture; rejected.hashes[0] = 0;
        assert(profile_ab_argument(0, default_profile_hash, rejected) == default_profile_hash);
        rejected = capture; rejected.hashes[target == 0xf130222b ? 1 : 2] = 0;
        assert(profile_ab_argument(0, default_profile_hash, rejected) == default_profile_hash);
    }
    const auto previous_data = test_data;
    test_data = &fixture_data;
    alignas(16) std::array<uint8_t, 144> descriptor{};
    alignas(16) std::array<uint8_t, 656> table{};
    table.fill(0x80);
    fixture_field<uint32_t>(descriptor.data(), 128, 1);
    fixture_field<uint32_t>(descriptor.data(), 132, 3);
    fixture_field<const void*>(descriptor.data(), 136, table.data());
    for (uint32_t i = 0; i < 3; ++i) {
        table[i] = 0;
        fixture_field<uint32_t>(table.data(), 16 + 40 * i, capture.hashes[i]);
    }
    auto* first = fixture_manager.data() + 320;
    auto* second = first + 208;
    fixture_field<const void*>(first, 0, descriptor.data());
    fixture_field<const void*>(second, 0, descriptor.data());
    original_profile_apply = reinterpret_cast<void*>(&profile_fixture);
    profile_fixture_features = descriptor.data() + 16;
    profile_fixture_collection = first;
    profile_fixture_result = 1;
    configure_profile_ab("f130222b");
    profile_fixture_requested = 0xf130222b;
    assert(profile_entry(first, default_profile_hash, profile_fixture_features) == 1);
    assert(profile_inventories[0].requested.load() == default_profile_hash
        && profile_inventories[0].effective.load() == 0xf130222b
        && profile_inventories[0].selected.load() == 0xf130222b);
    profile_fixture_result = 0;
    configure_profile_ab("c6b9f6e0");
    profile_fixture_requested = 0xc6b9f6e0;
    assert(profile_entry(first, default_profile_hash, profile_fixture_features) == 0);
    assert(profile_inventories[0].selected.load() == 0xf130222b); // Failed native apply stays visible.
    profile_fixture_requested = 0xc6fbc75c;
    assert(profile_entry(first, profile_fixture_requested, profile_fixture_features) == 0);
    profile_fixture_collection = second;
    profile_fixture_requested = default_profile_hash;
    assert(profile_entry(second, default_profile_hash, profile_fixture_features) == 0);
    profile_fixture_collection = first;
    fixture_field<uint32_t>(descriptor.data(), 132, 4);
    assert(profile_entry(first, default_profile_hash, profile_fixture_features) == 0);
    fixture_field<uint32_t>(descriptor.data(), 132, 3);
    request_disable();
    assert(!profile_ab_armed.load() && profile_ab_target.load() == 0xc6b9f6e0);
    assert(profile_entry(first, default_profile_hash, profile_fixture_features) == 0);
    assert(profile_inventories[0].effective.load() == default_profile_hash);
    assert(profile_ab_overrides.load() && profile_ab_rejected.load() && profile_ab_forwarded.load());
    assert(status().find("profile_ab_armed=false") != std::string::npos);
    configure_profile_ab(nullptr);
    test_data = previous_data;
    fixture_manager.fill(0);
}

void test_resolved_inventory_and_independent_bounds() {
    assert(resolved_kind(0x12341000) == 5 && resolved_kind(0xffffffff) == 5);
    const auto previous_data = test_data;
    test_data = &fixture_data;
    auto* collection = fixture_manager.data() + 320;
    alignas(16) std::array<uint8_t, 400 * 128> table{};
    alignas(8) std::array<uint8_t, 32 * (resolved_alternative_limit + 1)> alternatives{};
    alignas(4) std::array<uint8_t, 12 * (resolved_binding_limit + 1)> bindings{};
    table.fill(0x80);
    auto* entry = table.data() + 16;
    fixture_field<uint32_t>(collection, 24, 1);
    fixture_field<uint32_t>(collection, 28, 1);
    fixture_field<const void*>(collection, 32, table.data());
    fixture_field<uint32_t>(collection, 72, 0x12345678);
    table[0] = 0;
    fixture_field<uint32_t>(entry, 0, 0xaabbccdd);
    fixture_field<uint32_t>(entry, 8, 2);
    fixture_field<uint32_t>(entry, 12, 2);
    fixture_field<const void*>(entry, 16, alternatives.data());
    fixture_field<uint32_t>(alternatives.data(), 0, 1);
    fixture_field<uint32_t>(alternatives.data(), 4, 1);
    fixture_field<const void*>(alternatives.data(), 8, alternatives.data() + 16);
    fixture_field<uint32_t>(alternatives.data(), 16, 0x3000);
    fixture_field<uint32_t>(alternatives.data(), 24, 1);
    fixture_field<uint32_t>(alternatives.data() + 32, 0, 2);
    fixture_field<uint32_t>(alternatives.data() + 32, 4, 2);
    fixture_field<const void*>(alternatives.data() + 32, 8, bindings.data());
    fixture_field<uint32_t>(bindings.data(), 0, 0x57);
    fixture_field<uint32_t>(bindings.data(), 4, 0x1000);
    fixture_field<uint32_t>(bindings.data(), 8, 2);
    fixture_field<uint32_t>(bindings.data() + 12, 0, 0x2000);
    fixture_field<uint32_t>(bindings.data() + 12, 4, 0xffffffff);
    fixture_field<uint32_t>(bindings.data() + 12, 8, 3);
    auto capture = capture_resolved_bindings(collection);
    assert(capture.valid && !capture.truncated && capture.malformed == 0 && capture.selected == 0x12345678);
    assert(capture.entries_scanned == 1 && capture.alternatives == 2 && capture.alternatives_scanned == 2
        && capture.bindings == 3 && capture.bindings_scanned == 3 && capture.kbm_rows == 2);
    for (const auto kind : capture.kinds) assert(kind == 1);
    assert(capture.samples[0].mapping == 0xaabbccdd && capture.kbm_samples[0].first == 0x57
        && capture.kbm_samples[1].first == 0x2000 && capture.kbm_samples[1].metadata == 3);
    const auto before_table = table;
    const auto before_alternatives = alternatives;
    const auto before_bindings = bindings;
    original_profile_apply = reinterpret_cast<void*>(&profile_fixture);
    profile_fixture_collection = collection;
    profile_fixture_features = table.data();
    profile_fixture_requested = 0x87654321;
    profile_fixture_result = 1;
    assert(profile_entry(collection, profile_fixture_requested, profile_fixture_features) == 1);
    assert(resolved_inventories[0].selected.load() == profile_fixture_requested
        && resolved_inventories[0].bindings_scanned.load() == 3);
    assert(table == before_table && alternatives == before_alternatives && bindings == before_bindings);
    assert(status().find("resolved_profiles=[{index:0,calls:") != std::string::npos);
    fixture_field<uint32_t>(alternatives.data(), 4, 2); // Inline capacity/count cannot span adjacent objects.
    assert(!capture_resolved_bindings(collection).valid);
    fixture_field<uint32_t>(alternatives.data(), 0, 2);
    assert(!capture_resolved_bindings(collection).valid); // Explicit inline size guard, independent of capacity.
    fixture_field<uint32_t>(entry, 12, 3);
    assert(!capture_resolved_bindings(collection).valid);
    fixture_field<uint32_t>(entry, 12, 1);
    fixture_field<const void*>(entry, 16, reinterpret_cast<const void*>(8));
    assert(!capture_resolved_bindings(collection).valid);
    fixture_field<const void*>(entry, 16, alternatives.data());
    fixture_field<uint32_t>(entry, 8, resolved_alternative_limit + 1);
    fixture_field<uint32_t>(entry, 12, resolved_alternative_limit + 1);
    alternatives.fill(0);
    capture = capture_resolved_bindings(collection);
    assert(capture.valid && capture.truncated && capture.alternatives == resolved_alternative_limit + 1
        && capture.alternatives_scanned == resolved_alternative_limit && capture.bindings_scanned == 0);
    fixture_field<uint32_t>(entry, 8, 1);
    fixture_field<uint32_t>(entry, 12, 1);
    fixture_field<uint32_t>(alternatives.data(), 0, resolved_binding_limit + 1);
    fixture_field<uint32_t>(alternatives.data(), 4, resolved_binding_limit + 1);
    fixture_field<const void*>(alternatives.data(), 8, bindings.data());
    capture = capture_resolved_bindings(collection);
    assert(capture.valid && capture.truncated && capture.bindings == resolved_binding_limit + 1
        && capture.bindings_scanned == resolved_binding_limit);
    fixture_field<const void*>(alternatives.data(), 8, reinterpret_cast<const void*>(4));
    assert(!capture_resolved_bindings(collection).valid);
    fixture_field<uint32_t>(collection, 24, 3);
    assert(!capture_resolved_bindings(collection).valid);
    fixture_field<uint32_t>(collection, 24, 128);
    fixture_field<uint32_t>(collection, 28, 0);
    table.fill(0x80);
    capture = capture_resolved_bindings(collection);
    assert(capture.valid && capture.truncated && capture.buckets_scanned == resolved_bucket_limit);
    for (uint32_t i = 0; i < resolved_entry_limit + 1; ++i) {
        auto* block = table.data() + (i / 16) * 400;
        block[i % 16] = 0;
        auto* row = block + 16 + 24 * (i % 16);
        fixture_field<uint32_t>(row, 8, 0);
        fixture_field<uint32_t>(row, 12, 0);
        fixture_field<const void*>(row, 16, nullptr);
    }
    fixture_field<uint32_t>(collection, 28, resolved_entry_limit + 1);
    capture = capture_resolved_bindings(collection);
    assert(capture.valid && capture.truncated && capture.entries_scanned == resolved_entry_limit);
    fixture_field<uint32_t>(collection, 24, 1);
    fixture_field<uint32_t>(collection, 28, 0);
    assert(!capture_resolved_bindings(collection).valid); // Occupied/declared count mismatch.
    fixture_field<const void*>(collection, 32, reinterpret_cast<const void*>(16));
    assert(!capture_resolved_bindings(collection).valid);
    assert(!capture_resolved_bindings(reinterpret_cast<const void*>(UINTPTR_MAX - 8)).valid);
    fixture_manager.fill(0);
    test_data = previous_data;
}

void test_resource_reference_inventory_bounds_and_forwarding() {
    const auto previous_data = test_data;
    test_data = &fixture_data;
    auto* collection = fixture_manager.data() + 320;
    alignas(16) std::array<uint8_t, 144> descriptor{};
    alignas(16) std::array<uint8_t, 208 * 256> table{};
    table.fill(0x80);
    fixture_field<const void*>(collection, 0, descriptor.data());
    fixture_field<uint32_t>(descriptor.data(), 32, 1);
    fixture_field<uint32_t>(descriptor.data(), 36, 3);
    fixture_field<const void*>(descriptor.data(), 40, table.data());
    const std::array<std::array<uint32_t, 3>, 3> rows = {{{0,0x3000,0}, {0x1111,0x57,0x1000}, {0xffffffff,0x2000,0xffffffff}}};
    for (size_t i = 0; i < rows.size(); ++i) {
        table[i] = 0;
        for (size_t field = 0; field < rows[i].size(); ++field)
            fixture_field<uint32_t>(table.data(), 16 + static_cast<ptrdiff_t>(i * 12 + field * 4), rows[i][field]);
    }
    auto capture = capture_resource_references(collection);
    assert(capture.valid && !capture.truncated && !capture.malformed && capture.total == 3 && capture.scanned == 3);
    assert(capture.kbm_rows == 2 && capture.samples[0][0] == 0 && capture.kbm_samples[0][0] == 0x1111
        && capture.kbm_samples[1][0] == 0xffffffff);
    for (const auto kind : capture.kinds) assert(kind == 1);
    const auto before_table = table;
    const auto before_descriptor = descriptor;
    original_profile_apply = reinterpret_cast<void*>(&profile_fixture);
    profile_fixture_collection = collection;
    profile_fixture_features = descriptor.data() + 16;
    profile_fixture_requested = 0x11223344;
    profile_fixture_result = 0x7b;
    const auto calls = reference_inventories[0].calls.load();
    assert(profile_entry(collection, profile_fixture_requested, profile_fixture_features) == 0x7b);
    assert(reference_inventories[0].calls.load() == calls + 1
        && reference_inventories[0].kbm_rows.load() == 2 && reference_inventories[0].scanned.load() == 3);
    assert(table == before_table && descriptor == before_descriptor);
    assert(status().find("resource_references=[{index:0,calls:") != std::string::npos);
    fixture_field<uint32_t>(descriptor.data(), 36, 2);
    assert(!capture_resource_references(collection).valid); // Occupancy/count mismatch.
    fixture_field<uint32_t>(descriptor.data(), 36, 17);
    assert(!capture_resource_references(collection).valid); // More than sixteen slots per bucket.
    fixture_field<uint32_t>(descriptor.data(), 32, 3);
    assert(!capture_resource_references(collection).valid);
    fixture_field<uint32_t>(descriptor.data(), 32, 1);
    fixture_field<uint32_t>(descriptor.data(), 36, 0);
    fixture_field<const void*>(descriptor.data(), 40, reinterpret_cast<const void*>(16));
    assert(!capture_resource_references(collection).valid);
    fixture_field<uint32_t>(descriptor.data(), 32, 0);
    assert(capture_resource_references(collection).valid); // Empty dictionaries do not follow table pointers.
    fixture_field<const void*>(collection, 0, reinterpret_cast<const void*>(8));
    assert(!capture_resource_references(collection).valid);
    fixture_field<const void*>(collection, 0, descriptor.data());
    fixture_field<const void*>(descriptor.data(), 40, table.data());
    fixture_field<uint32_t>(descriptor.data(), 32, 256);
    table.fill(0x80);
    capture = capture_resource_references(collection);
    assert(capture.valid && capture.truncated && capture.buckets_scanned == reference_bucket_limit && !capture.scanned);
    fixture_field<uint32_t>(descriptor.data(), 32, 128);
    fixture_field<uint32_t>(descriptor.data(), 36, reference_entry_limit + 1);
    for (uint32_t i = 0; i < reference_entry_limit + 1; ++i) {
        auto* block = table.data() + (i / 16) * 208;
        block[i % 16] = 0;
        fixture_field<uint32_t>(block, 16 + 12 * (i % 16), i);
        fixture_field<uint32_t>(block, 20 + 12 * (i % 16), 0x3000);
        fixture_field<uint32_t>(block, 24 + 12 * (i % 16), 0);
    }
    capture = capture_resource_references(collection);
    assert(capture.valid && capture.truncated && capture.scanned == reference_entry_limit
        && capture.kinds[4] == reference_entry_limit && !capture.kbm_rows);
    assert(!capture_resource_references(reinterpret_cast<const void*>(UINTPTR_MAX - 2)).valid);
    fixture_manager.fill(0);
    test_data = previous_data;
}

void test_profile_override_inventory_and_budgets() {
    const auto previous_data = test_data;
    test_data = &fixture_data;
    auto* collection = fixture_manager.data() + 320;
    alignas(8) std::array<uint8_t, 24 * (override_record_limit + 1)> records{};
    alignas(16) std::array<uint8_t, 208 * 512> table{};
    alignas(16) std::array<uint8_t, 208> second{};
    table.fill(0x80); second.fill(0x80);
    const auto set_map = [](uint8_t* record, uint32_t buckets, uint32_t count, const void* data, uint32_t hash) {
        fixture_field<uint32_t>(record, 0, buckets);
        fixture_field<uint32_t>(record, 4, count);
        fixture_field<const void*>(record, 8, data);
        fixture_field<uint32_t>(record, 16, hash);
    };
    fixture_field<uint32_t>(collection, 8, 2);
    fixture_field<uint32_t>(collection, 12, 2);
    fixture_field<const void*>(collection, 16, records.data());
    set_map(records.data(), 1, 1, table.data(), 0xf130222b);
    set_map(records.data() + 24, 1, 1, second.data(), 0xc6b9f6e0);
    table[0] = 0; second[0] = 0;
    fixture_field<uint32_t>(table.data(), 16, 0x123);
    fixture_field<uint32_t>(table.data(), 20, 0x3000);
    fixture_field<uint32_t>(table.data(), 24, 0);
    fixture_field<uint32_t>(second.data(), 16, 0x456);
    fixture_field<uint32_t>(second.data(), 20, 0x57);
    fixture_field<uint32_t>(second.data(), 24, 0x1000);
    auto capture = capture_profile_overrides(collection);
    assert(capture.valid && !capture.partial && !capture.malformed && capture.total == 2 && capture.scanned == 2);
    assert(capture.entries_scanned == 2 && capture.buckets_scanned == 2
        && capture.hashes[0] == 0xf130222b && capture.hashes[1] == 0xc6b9f6e0);
    assert(capture.records[0].kbm_rows == 0 && capture.records[1].kbm_rows == 1
        && capture.records[1].kbm_samples[0][0] == 0x456 && capture.kinds[1] == 1 && capture.kinds[2] == 1);
    const auto before_records = records;
    const auto before_table = table;
    const auto before_second = second;
    original_profile_apply = reinterpret_cast<void*>(&profile_fixture);
    profile_fixture_collection = collection;
    profile_fixture_features = records.data();
    profile_fixture_requested = 0x11223344;
    profile_fixture_result = 0x7b;
    const auto calls = override_inventories[0].calls.load();
    assert(profile_entry(collection, profile_fixture_requested, profile_fixture_features) == 0x7b);
    assert(override_inventories[0].calls.load() == calls + 1 && override_inventories[0].records[1].kbm_rows.load() == 1);
    assert(records == before_records && table == before_table && second == before_second);
    assert(status().find("profile_overrides=[{index:0,calls:") != std::string::npos);
    fixture_field<uint32_t>(collection, 12, 3);
    assert(!capture_profile_overrides(collection).valid);
    fixture_field<uint32_t>(collection, 12, 2);
    fixture_field<const void*>(collection, 16, reinterpret_cast<const void*>(8));
    assert(!capture_profile_overrides(collection).valid);
    fixture_field<const void*>(collection, 16, records.data());
    set_map(records.data(), 3, 1, table.data(), 0xf130222b);
    capture = capture_profile_overrides(collection);
    assert(!capture.valid && capture.records[0].malformed && capture.records[1].valid);
    set_map(records.data(), 1, 1, reinterpret_cast<const void*>(16), 0xf130222b);
    assert(!capture_profile_overrides(collection).valid);
    fixture_field<uint32_t>(collection, 12, 0);
    fixture_field<const void*>(collection, 16, reinterpret_cast<const void*>(1));
    assert(capture_profile_overrides(collection).valid);
    fixture_field<uint32_t>(collection, 8, override_record_limit + 1);
    fixture_field<uint32_t>(collection, 12, override_record_limit + 1);
    fixture_field<const void*>(collection, 16, records.data());
    records.fill(0);
    for (uint32_t i = 0; i < override_record_limit + 1; ++i) set_map(records.data() + i * 24, 0, 0, nullptr, i);
    capture = capture_profile_overrides(collection);
    assert(capture.valid && capture.partial && capture.scanned == override_record_limit);
    fixture_field<uint32_t>(collection, 12, 2);
    table.fill(0x80);
    set_map(records.data(), 512, 0, table.data(), 0xf130222b);
    set_map(records.data() + 24, 1, 1, second.data(), 0xc6b9f6e0);
    capture = capture_profile_overrides(collection);
    assert(capture.valid && capture.partial && capture.buckets_scanned == override_bucket_limit
        && capture.entries_scanned == 0 && capture.records[1].truncated);
    set_map(records.data(), 256, override_entry_limit + 1, table.data(), 0xf130222b);
    for (uint32_t i = 0; i < override_entry_limit + 1; ++i) {
        auto* block = table.data() + (i / 16) * 208;
        block[i % 16] = 0;
        fixture_field<uint32_t>(block, 16 + 12 * (i % 16), i);
        fixture_field<uint32_t>(block, 20 + 12 * (i % 16), 0x3000);
        fixture_field<uint32_t>(block, 24 + 12 * (i % 16), 0);
    }
    capture = capture_profile_overrides(collection);
    assert(capture.valid && capture.partial && capture.entries_scanned == override_entry_limit
        && capture.records[0].scanned == override_entry_limit && capture.records[1].scanned == 0);
    assert(!capture_profile_overrides(reinterpret_cast<const void*>(UINTPTR_MAX - 8)).valid);
    fixture_manager.fill(0);
    test_data = previous_data;
}

struct MovieFixtureCall {
    void* definition = nullptr;
    void* context = nullptr;
    uint32_t init = 0;
    void* state = nullptr;
    uintptr_t user = 0;
};
MovieFixtureCall movie_fixture_call;
uintptr_t movie_fixture_result = 0;
uint64_t movie_fixture_before = 0;
__declspec(noinline) uintptr_t movie_factory_fixture(void* definition, void* context, uint32_t init, void* state, uintptr_t user) {
    assert(in_input_callback() && movie_calls.load() == movie_fixture_before);
    movie_fixture_call = {definition, context, init, state, user};
    return movie_fixture_result;
}
using MovieFactoryAbi = uintptr_t(*)(void*, void*, uint32_t, void*, uintptr_t);
MovieFactoryAbi volatile movie_factory_entry = &movie_factory;

void test_movie_factory_abi_and_bounded_observation() {
    const auto previous_base = base_address;
    const auto previous_size = movie_image_size.load();
    const auto previous_original = original_movie_factory;
    auto* image = static_cast<uint8_t*>(VirtualAlloc(nullptr, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE));
    assert(image);
    IMAGE_DOS_HEADER dos{};
    dos.e_magic = IMAGE_DOS_SIGNATURE; dos.e_lfanew = 0x80;
    IMAGE_NT_HEADERS64 nt{};
    nt.Signature = IMAGE_NT_SIGNATURE;
    nt.FileHeader.SizeOfOptionalHeader = sizeof(IMAGE_OPTIONAL_HEADER64);
    nt.OptionalHeader.Magic = IMAGE_NT_OPTIONAL_HDR64_MAGIC;
    nt.OptionalHeader.SizeOfHeaders = 0x200; nt.OptionalHeader.SizeOfImage = 4096;
    fixture_field<IMAGE_DOS_HEADER>(image, 0, dos);
    fixture_field<IMAGE_NT_HEADERS64>(image, 0x80, nt);
    for (uint32_t i = 0; i < 9; ++i)
        fixture_field<uintptr_t>(image, 0x378 + i * 8, reinterpret_cast<uintptr_t>(image + 0x800 + i));
    assert(read_movie_image_size(reinterpret_cast<uintptr_t>(image)) == 4096);
    IMAGE_DOS_HEADER invalid{};
    assert(read_movie_image_size(reinterpret_cast<uintptr_t>(&invalid)) == 0);
    invalid.e_magic = IMAGE_DOS_SIGNATURE; invalid.e_lfanew = -1;
    assert(read_movie_image_size(reinterpret_cast<uintptr_t>(&invalid)) == 0);
    assert(read_movie_image_size(UINTPTR_MAX - 2) == 0);
    DWORD previous = 0;
    assert(VirtualProtect(image, 4096, PAGE_EXECUTE_READ, &previous));
    base_address = reinterpret_cast<uintptr_t>(image);
    movie_image_size.store(4096);
    assert(!movie_module_rva(base_address + 4096, 1) && !movie_module_rva(base_address + 4095, 2));
    original_movie_factory = reinterpret_cast<void*>(&movie_factory_fixture);
    for (auto& sample : movie_pairs) { sample.key.store(0); sample.count.store(0); }
    alignas(uintptr_t) uintptr_t object = base_address + 0x200;
    const auto call = [&](uintptr_t result) {
        movie_fixture_result = result; movie_fixture_before = movie_calls.load();
        const auto returned = movie_factory_entry(reinterpret_cast<void*>(1), reinterpret_cast<void*>(2),
            0xfedcba98u, reinterpret_cast<void*>(3), uintptr_t{0xfedcba9876543210ull});
        assert(returned == result && movie_calls.load() == movie_fixture_before + 1);
        assert(movie_fixture_call.definition == reinterpret_cast<void*>(1)
            && movie_fixture_call.context == reinterpret_cast<void*>(2) && movie_fixture_call.init == 0xfedcba98u
            && movie_fixture_call.state == reinterpret_cast<void*>(3) && movie_fixture_call.user == uintptr_t{0xfedcba9876543210ull});
    };
    call(reinterpret_cast<uintptr_t>(&object));
    call(reinterpret_cast<uintptr_t>(&object));
    assert(movie_pairs[0].count.load() == 2);
    const auto pair = movie_pairs[0].key.load() - 1;
    assert((pair >> 32) == 0x200 && static_cast<uint32_t>(pair) == 0x800);
    const auto dropped = movie_pair_overflow.load();
    for (uint32_t i = 1; i < 9; ++i) { object = base_address + 0x200 + i * 8; call(reinterpret_cast<uintptr_t>(&object)); }
    assert(movie_pair_overflow.load() == dropped + 1);
    const auto nulls = movie_null_objects.load(), bad = movie_bad_objects.load();
    call(0); call(UINTPTR_MAX);
    assert(movie_null_objects.load() == nulls + 1 && movie_bad_objects.load() == bad + 1);
    object = 0;
    const auto null_vptr = movie_null_vptrs.load(); call(reinterpret_cast<uintptr_t>(&object));
    assert(movie_null_vptrs.load() == null_vptr + 1);
    object = 1;
    const auto bad_vptr = movie_bad_vptrs.load(); call(reinterpret_cast<uintptr_t>(&object));
    assert(movie_bad_vptrs.load() == bad_vptr + 1);
    alignas(uintptr_t) std::array<uintptr_t, 48> external{};
    object = reinterpret_cast<uintptr_t>(external.data());
    const auto null_slots = movie_null_slots.load(); call(reinterpret_cast<uintptr_t>(&object));
    assert(movie_null_slots.load() == null_slots + 1);
    external[0x178 / 8] = reinterpret_cast<uintptr_t>(&object);
    const auto bad_slots = movie_bad_slots.load(); call(reinterpret_cast<uintptr_t>(&object));
    assert(movie_bad_slots.load() == bad_slots + 1);
    external[0x178 / 8] = reinterpret_cast<uintptr_t>(&movie_factory_fixture);
    const auto outside_vptr = movie_external_vptrs.load(), outside_slot = movie_external_slots.load();
    call(reinterpret_cast<uintptr_t>(&object));
    assert(movie_external_vptrs.load() == outside_vptr + 1 && movie_external_slots.load() == outside_slot + 1);
    object = base_address + 0x200;
    movie_image_size.store(0);
    const auto missing = movie_missing_bounds.load(); call(reinterpret_cast<uintptr_t>(&object));
    assert(movie_missing_bounds.load() == missing + 1);
    assert(status().find("ui_movie slot178_candidate=unproven") != std::string::npos);
    base_address = previous_base; movie_image_size.store(previous_size); original_movie_factory = previous_original;
    movie_fixture_result = 0;
    assert(VirtualFree(image, 0, MEM_RELEASE));
}

void* ui_fixture_movie = nullptr;
const void* ui_fixture_event = nullptr;
int64_t ui_fixture_result = 0;
uint64_t ui_fixture_before = 0;
__declspec(noinline) int64_t ui_event_fixture(void* movie, const void* event) {
    assert(in_input_callback() && ui_event_calls.load() == ui_fixture_before);
    assert(movie == ui_fixture_movie && event == ui_fixture_event);
    return ui_fixture_result;
}
using UiEventAbi = int64_t(*)(void*, const void*);
UiEventAbi volatile ui_event_entry = &handle_ui_event;

void test_ui_event_abi_type_only_and_forwarding() {
    const auto previous_base = base_address;
    const auto previous_size = movie_image_size.load();
    const auto previous_original = original_ui_event;
    // Caller classification must not depend on the linker's function order.
    base_address = reinterpret_cast<uintptr_t>(GetModuleHandleW(nullptr));
    movie_image_size.store(0x10000000);
    original_ui_event = reinterpret_cast<void*>(&ui_event_fixture);
    alignas(uintptr_t) uintptr_t movie = base_address + 0x6636ac0;
    uint32_t event = 0;
    for (auto& entry : ui_event_types) { entry.key.store(0); entry.count.store(0); entry.zero.store(0); entry.nonzero.store(0); }
    for (auto& entry : ui_event_callers) { entry.key.store(0); entry.count.store(0); }
    const auto call = [&](void* object, const void* data, int64_t result) {
        ui_fixture_movie = object; ui_fixture_event = data; ui_fixture_result = result;
        ui_fixture_before = ui_event_calls.load();
        assert(ui_event_entry(object, data) == result && ui_event_calls.load() == ui_fixture_before + 1);
    };
    const auto main_calls = ui_event_main_image.load();
    call(&movie, &event, 0);
    call(&movie, &event, -0x1234567890abcdll);
    assert(ui_event_main_image.load() == main_calls + 2 && event == 0 && movie == base_address + 0x6636ac0);
    assert(ui_event_types[0].count.load() == 2 && ui_event_types[0].zero.load() == 1
        && ui_event_types[0].nonzero.load() == 1 && ui_event_types[0].last_result.load() == -0x1234567890abcdll);
    const auto dropped = ui_event_type_overflow.load();
    for (uint32_t type = 1; type <= 8; ++type) { event = type; call(&movie, &event, 17); }
    assert(ui_event_type_overflow.load() == dropped + 1);
    auto* pages = static_cast<uint8_t*>(VirtualAlloc(nullptr, 8192, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE));
    assert(pages);
    DWORD old = 0;
    assert(VirtualProtect(pages + 4096, 4096, PAGE_NOACCESS, &old));
    fixture_field<uint32_t>(pages, 4092, 0xffffffffu);
    const auto verified = ui_event_verified.load();
    call(&movie, pages + 4092, INT64_MIN); // Exactly four accessible bytes before a guard page.
    assert(ui_event_verified.load() == verified + 1 && observed_field<uint32_t>(pages, 4092) == 0xffffffffu);
    const auto bad_events = ui_event_bad_events.load();
    call(&movie, pages + 4094, 0x123456789abcdefll);
    call(&movie, nullptr, -1);
    assert(ui_event_bad_events.load() == bad_events + 2);
    const auto bad_movies = ui_event_bad_movies.load(), wrong = ui_event_wrong_vptrs.load();
    call(nullptr, &event, -2);
    call(reinterpret_cast<void*>(UINTPTR_MAX), &event, -3);
    movie += 8;
    call(&movie, &event, -4);
    assert(ui_event_bad_movies.load() == bad_movies + 2 && ui_event_wrong_vptrs.load() == wrong + 1);
    movie -= 8;
    movie_image_size.store(0);
    const auto unknown = ui_event_unclassified.load();
    call(&movie, &event, -5);
    assert(ui_event_unclassified.load() == unknown + 1);
    assert(status().find("ui_event calls=") != std::string::npos);
    assert(VirtualFree(pages, 0, MEM_RELEASE));
    base_address = previous_base; movie_image_size.store(previous_size); original_ui_event = previous_original;
    ui_fixture_movie = nullptr; ui_fixture_event = nullptr;
}

float fixture_float(uint32_t bits) { float value = 0; std::memcpy(&value, &bits, sizeof(value)); return value; }
using AdvanceAbi = float(*)(void*, float, uint32_t, uint8_t);
AdvanceAbi volatile advance_entry = &advance_movie;
void* advance_fixture_movie = nullptr;
std::atomic<uint32_t> advance_fixture_dt{0}, advance_fixture_flags{0}, advance_fixture_capture{0}, advance_fixture_result{0};
std::atomic<uint32_t> advance_fixture_calls{0}, advance_fixture_entered{0};
std::atomic<bool> advance_fixture_recurse{false}, advance_fixture_block{false}, advance_fixture_bump{false};
thread_local uint32_t advance_fixture_depth = 0;
HANDLE advance_fixture_both = nullptr, advance_fixture_release = nullptr;
__declspec(noinline) float advance_fixture(void* movie, float dt, uint32_t flags, uint8_t capture) {
    assert(in_input_callback() && advance_depth > 0 && movie == advance_fixture_movie && advance_current_movie == movie);
    assert(ui_float_bits(dt) == advance_fixture_dt.load() && flags == advance_fixture_flags.load()
        && capture == advance_fixture_capture.load());
    advance_fixture_calls.fetch_add(1);
    if (advance_fixture_recurse.load() && advance_fixture_depth == 0) {
        ++advance_fixture_depth;
        assert(ui_float_bits(advance_entry(movie, dt, flags, capture)) == advance_fixture_result.load());
        --advance_fixture_depth;
    }
    if (advance_fixture_bump.load()) { scheme_frames.fetch_add(1); ui_event_calls.fetch_add(2); ui_mouse_calls.fetch_add(3); }
    if (advance_fixture_block.load()) {
        if (advance_fixture_entered.fetch_add(1) + 1 == 2) assert(SetEvent(advance_fixture_both));
        assert(WaitForSingleObject(advance_fixture_release, 2000) == WAIT_OBJECT_0);
    }
    return fixture_float(advance_fixture_result.load());
}

void test_advance_float_recursion_and_concurrency() {
    const auto previous_base = base_address;
    const auto previous_size = movie_image_size.load();
    const auto previous_original = original_advance;
    base_address = (reinterpret_cast<uintptr_t>(&advance_fixture) & ~uintptr_t{0xffff}) - 0x100000;
    movie_image_size.store(0x10000000);
    original_advance = reinterpret_cast<void*>(&advance_fixture);
    alignas(uintptr_t) uintptr_t movie = base_address + 0x6636ac0;
    advance_fixture_movie = &movie;
    advance_fixture_dt.store(0x80000000); advance_fixture_flags.store(0xfedcba98); advance_fixture_capture.store(0xa5);
    advance_fixture_result.store(0x7fc12345);
    const auto call = [&]() { return advance_entry(advance_fixture_movie, fixture_float(advance_fixture_dt.load()),
        advance_fixture_flags.load(), static_cast<uint8_t>(advance_fixture_capture.load())); };
    const auto before = advance_fixture_calls.load();
    const auto frames = scheme_frames.load(), events = ui_event_calls.load(), mouse_calls = ui_mouse_calls.load();
    advance_fixture_bump.store(true);
    assert(ui_float_bits(call()) == 0x7fc12345 && advance_fixture_calls.load() == before + 1);
    advance_fixture_bump.store(false);
    assert(advance_dt_bits.load() == 0x80000000 && advance_result_bits.load() == 0x7fc12345
        && advance_catchup.load() == 0xfedcba98 && advance_capture.load() == 0xa5);
    assert(advance_frame_before.load() == frames && advance_frame_after.load() == frames + 1
        && advance_events_before.load() == events && advance_events_after.load() == events + 2
        && advance_mouse_before.load() == mouse_calls && advance_mouse_after.load() == mouse_calls + 3);
    scheme_frames.store(frames); ui_event_calls.store(events); ui_mouse_calls.store(mouse_calls);
    advance_fixture_dt.store(0x7fcabcde); advance_fixture_result.store(0x80000000);
    advance_fixture_recurse.store(true);
    const auto recursive = advance_reentrant.load(), overlap = advance_overlap_entries.load(), calls = advance_calls.load();
    assert(ui_float_bits(call()) == 0x80000000);
    advance_fixture_recurse.store(false);
    assert(advance_calls.load() == calls + 2 && advance_reentrant.load() == recursive + 1
        && advance_overlap_entries.load() == overlap && advance_peak_active.load() >= 2
        && advance_peak_threads.load() == 1 && advance_peak_depth.load() >= 2);
    assert(!advance_active.load() && !advance_threads.load() && !advance_depth);
    advance_fixture_both = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    advance_fixture_release = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    assert(advance_fixture_both && advance_fixture_release);
    advance_fixture_entered.store(0); advance_fixture_block.store(true);
    HANDLE workers[2]{};
    for (auto& worker : workers) worker = CreateThread(nullptr, 0, [](void*) -> DWORD {
        const auto returned = advance_entry(advance_fixture_movie, fixture_float(advance_fixture_dt.load()),
            advance_fixture_flags.load(), static_cast<uint8_t>(advance_fixture_capture.load()));
        assert(!advance_depth && !advance_current_movie && !in_input_callback());
        return ui_float_bits(returned) == advance_fixture_result.load() ? 0 : 1;
    }, nullptr, 0, nullptr);
    assert(workers[0] && workers[1] && WaitForSingleObject(advance_fixture_both, 2000) == WAIT_OBJECT_0);
    assert(advance_active.load() == 2 && advance_threads.load() == 2 && advance_peak_threads.load() >= 2
        && advance_overlap_entries.load() > overlap);
    assert(SetEvent(advance_fixture_release) && WaitForMultipleObjects(2, workers, TRUE, 2000) == WAIT_OBJECT_0);
    for (const auto worker : workers) { DWORD exit_code = 1; assert(GetExitCodeThread(worker, &exit_code) && !exit_code); CloseHandle(worker); }
    advance_fixture_block.store(false);
    CloseHandle(advance_fixture_both); CloseHandle(advance_fixture_release);
    advance_fixture_both = advance_fixture_release = nullptr;
    assert(!advance_active.load() && !advance_threads.load());
    const auto bad = advance_bad_movies.load(), unverified = advance_unverified.load();
    advance_fixture_movie = nullptr; assert(ui_float_bits(call()) == 0x80000000);
    advance_fixture_movie = reinterpret_cast<void*>(UINTPTR_MAX); assert(ui_float_bits(call()) == 0x80000000);
    advance_fixture_movie = &movie; movie += 8; assert(ui_float_bits(call()) == 0x80000000);
    assert(advance_bad_movies.load() == bad + 2 && advance_unverified.load() == unverified + 1);
    assert(status().find("ui_advance calls=") != std::string::npos);
    base_address = previous_base; movie_image_size.store(previous_size); original_advance = previous_original;
    advance_fixture_movie = nullptr;
}

using NotifyMouseAbi = uintptr_t(*)(void*, float, float, uint32_t, uint32_t);
NotifyMouseAbi volatile notify_mouse_entry = &notify_mouse_state;
void* notify_fixture_movie = nullptr;
uint32_t notify_fixture_x = 0, notify_fixture_y = 0, notify_fixture_buttons = 0, notify_fixture_index = 0;
uintptr_t notify_fixture_result = 0;
uint64_t notify_fixture_before = 0;
__declspec(noinline) uintptr_t notify_mouse_fixture(void* movie, float x, float y, uint32_t buttons, uint32_t index) {
    assert(in_input_callback() && ui_mouse_calls.load() == notify_fixture_before);
    assert(movie == notify_fixture_movie && ui_float_bits(x) == notify_fixture_x && ui_float_bits(y) == notify_fixture_y
        && buttons == notify_fixture_buttons && index == notify_fixture_index);
    return notify_fixture_result;
}
void test_notify_mouse_float_stack_and_opaque_result() {
    const auto previous_base = base_address;
    const auto previous_size = movie_image_size.load();
    const auto previous_original = original_notify_mouse;
    base_address = (reinterpret_cast<uintptr_t>(&notify_mouse_fixture) & ~uintptr_t{0xffff}) - 0x100000;
    movie_image_size.store(0x10000000);
    original_notify_mouse = reinterpret_cast<void*>(&notify_mouse_fixture);
    alignas(uintptr_t) uintptr_t movie = base_address + 0x6636ac0;
    notify_fixture_movie = &movie;
    notify_fixture_x = 0x7fc11111; notify_fixture_y = 0x80000000;
    notify_fixture_buttons = 0xfedcba98; notify_fixture_index = 0x89abcdef;
    const auto call = [&]() {
        notify_fixture_before = ui_mouse_calls.load();
        assert(notify_mouse_entry(notify_fixture_movie, fixture_float(notify_fixture_x), fixture_float(notify_fixture_y),
            notify_fixture_buttons, notify_fixture_index) == notify_fixture_result);
        assert(ui_mouse_calls.load() == notify_fixture_before + 1);
    };
    const auto verified = ui_mouse_verified.load();
    for (const auto opaque : {uintptr_t{0}, UINTPTR_MAX, uintptr_t{0xfedcba9876543210ull}}) { notify_fixture_result = opaque; call(); }
    assert(ui_mouse_verified.load() == verified + 3 && movie == base_address + 0x6636ac0);
    const auto bad = ui_mouse_bad_movies.load(), unverified = ui_mouse_unverified.load();
    notify_fixture_movie = nullptr; call();
    notify_fixture_movie = reinterpret_cast<void*>(UINTPTR_MAX); call();
    notify_fixture_movie = &movie; movie += 8; call();
    assert(ui_mouse_bad_movies.load() == bad + 2 && ui_mouse_unverified.load() == unverified + 1);
    assert(status().find("ui_mouse calls=") != std::string::npos);
    base_address = previous_base; movie_image_size.store(previous_size); original_notify_mouse = previous_original;
    notify_fixture_movie = nullptr; notify_fixture_result = 0;
}

using State6Abi = void(*)(void*, void*, const char*, void*, uint32_t);
State6Abi volatile state6_entry = &state6_callback;
void* state6_fixture_expected_movie = nullptr;
void* state6_fixture_expected_current = nullptr;
void* state6_fixture_outer = nullptr;
void* state6_fixture_inner = nullptr;
uint32_t state6_fixture_forwarded = 0;
__declspec(noinline) void state6_fixture(void* adapter, void* movie, const char* command, void* arguments, uint32_t count) {
    assert(in_input_callback() && adapter == reinterpret_cast<void*>(1) && movie == state6_fixture_expected_movie
        && command == reinterpret_cast<const char*>(2) && arguments == reinterpret_cast<void*>(3) && count == 0xfedcba98u);
    assert(advance_current_movie == state6_fixture_expected_current);
    ++state6_fixture_forwarded;
}
void emit_state6_fixture(void* movie) {
    state6_fixture_expected_movie = movie;
    state6_fixture_expected_current = advance_current_movie;
    state6_entry(reinterpret_cast<void*>(1), movie, reinterpret_cast<const char*>(2), reinterpret_cast<void*>(3), 0xfedcba98u);
}
__declspec(noinline) float advance_state6_fixture(void* movie, float dt, uint32_t flags, uint8_t capture) {
    assert(advance_current_movie == movie && ui_float_bits(dt) == 0x3f800000 && flags == 0x12345678 && capture == 0xa5);
    if (movie == state6_fixture_outer) {
        emit_state6_fixture(movie);
        assert(ui_float_bits(advance_entry(state6_fixture_inner, dt, flags, capture)) == 0x3f400000);
        assert(advance_current_movie == state6_fixture_outer);
        emit_state6_fixture(movie);
    } else {
        assert(movie == state6_fixture_inner);
        emit_state6_fixture(movie);
        emit_state6_fixture(state6_fixture_outer);
    }
    return fixture_float(0x3f400000);
}
void test_state6_forwarding_and_nested_borrowed_identity() {
    const auto previous_base = base_address;
    const auto previous_size = movie_image_size.load();
    const auto previous_advance = original_advance, previous_callback = original_state6_callback;
    base_address = (reinterpret_cast<uintptr_t>(&state6_fixture) & ~uintptr_t{0xffff}) - 0x100000;
    movie_image_size.store(0x10000000);
    original_advance = reinterpret_cast<void*>(&advance_state6_fixture);
    original_state6_callback = reinterpret_cast<void*>(&state6_fixture);
    alignas(uintptr_t) uintptr_t outer = base_address + 0x6636ac0, inner = outer;
    state6_fixture_outer = &outer; state6_fixture_inner = &inner;
    const auto same = state6_same.load(), different = state6_different.load(), outside = state6_outside.load();
    const auto inside = state6_inside.load(), calls = state6_calls.load();
    const auto forwarded = state6_fixture_forwarded;
    assert(!advance_current_movie && !advance_depth);
    assert(ui_float_bits(advance_entry(&outer, fixture_float(0x3f800000), 0x12345678, 0xa5)) == 0x3f400000);
    assert(!advance_current_movie && !advance_depth && !advance_active.load() && !advance_threads.load());
    assert(state6_same.load() == same + 3 && state6_different.load() == different + 1
        && state6_inside.load() == inside + 4 && state6_calls.load() == calls + 4);
    emit_state6_fixture(&outer);
    assert(state6_outside.load() == outside + 1 && state6_fixture_forwarded == forwarded + 5);
    assert(status().find("ui_state6 calls=") != std::string::npos);
    base_address = previous_base; movie_image_size.store(previous_size);
    original_advance = previous_advance; original_state6_callback = previous_callback;
    state6_fixture_outer = state6_fixture_inner = state6_fixture_expected_movie = state6_fixture_expected_current = nullptr;
}

using WrapperAbi = void(*)(void*, float, uint32_t);
WrapperAbi volatile wrapper_entry = &wrapper_update;
void* wrapper_fixture_outer = nullptr;
void* wrapper_fixture_inner = nullptr;
void* wrapper_fixture_movie_a = nullptr;
void* wrapper_fixture_movie_b = nullptr;
void* wrapper_fixture_expected = nullptr;
uint32_t wrapper_fixture_dt = 0x80000000, wrapper_fixture_flags = 0xfedcba98, wrapper_fixture_forwards = 0;
bool wrapper_fixture_throw_inner = false, wrapper_fixture_caught = false;
__declspec(noinline) void wrapper_noop_fixture(void* wrapper, float dt, uint32_t flags) {
    assert(current_wrapper && current_wrapper->wrapper == wrapper && in_input_callback());
    assert(wrapper == wrapper_fixture_expected && ui_float_bits(dt) == wrapper_fixture_dt && flags == wrapper_fixture_flags);
    ++wrapper_fixture_forwards;
}
__declspec(noinline) void wrapper_callback_fixture(void* adapter, void* movie, const char* command, void* args, uint32_t count) {
    assert(adapter == reinterpret_cast<void*>(1) && command == reinterpret_cast<const char*>(2)
        && args == reinterpret_cast<void*>(3) && count == 0xfedcba98 && current_wrapper);
    assert(movie == wrapper_fixture_movie_a || movie == wrapper_fixture_movie_b);
}
__declspec(noinline) float wrapper_advance_fixture(void* movie, float dt, uint32_t flags, uint8_t capture) {
    assert(advance_current_movie == movie && current_wrapper && ui_float_bits(dt) == 0x3f800000 && flags == 0x12345678 && capture == 0xa5);
    state6_entry(reinterpret_cast<void*>(1), movie, reinterpret_cast<const char*>(2), reinterpret_cast<void*>(3), 0xfedcba98);
    state6_entry(reinterpret_cast<void*>(1), movie == wrapper_fixture_movie_a ? wrapper_fixture_movie_b : wrapper_fixture_movie_a,
        reinterpret_cast<const char*>(2), reinterpret_cast<void*>(3), 0xfedcba98);
    return fixture_float(0x3f400000);
}
__declspec(noinline) void wrapper_nested_fixture(void* wrapper, float dt, uint32_t flags) {
    assert(current_wrapper && current_wrapper->wrapper == wrapper && ui_float_bits(dt) == wrapper_fixture_dt && flags == wrapper_fixture_flags);
    ++wrapper_fixture_forwards;
    if (wrapper == wrapper_fixture_outer) {
        assert(ui_float_bits(advance_entry(wrapper_fixture_movie_a, fixture_float(0x3f800000), 0x12345678, 0xa5)) == 0x3f400000);
        try { wrapper_entry(wrapper_fixture_inner, dt, flags); }
        catch (const std::runtime_error&) { wrapper_fixture_caught = true; }
        assert(current_wrapper->wrapper == wrapper_fixture_outer && !advance_current_movie);
        assert(ui_float_bits(advance_entry(wrapper_fixture_movie_b, fixture_float(0x3f800000), 0x12345678, 0xa5)) == 0x3f400000);
        state6_entry(reinterpret_cast<void*>(1), wrapper_fixture_movie_a, reinterpret_cast<const char*>(2), reinterpret_cast<void*>(3), 0xfedcba98);
    } else {
        assert(wrapper == wrapper_fixture_inner);
        if (wrapper_fixture_throw_inner) throw std::runtime_error("wrapper fixture unwind");
        assert(ui_float_bits(advance_entry(wrapper_fixture_movie_b, fixture_float(0x3f800000), 0x12345678, 0xa5)) == 0x3f400000);
    }
}
void test_wrapper_abi_borrowing_hashes_and_unwind() {
    const auto previous_wrapper = original_wrapper_update, previous_advance = original_advance, previous_state6 = original_state6_callback;
    const auto previous_base = base_address; const auto previous_size = movie_image_size.load();
    base_address = (reinterpret_cast<uintptr_t>(&wrapper_nested_fixture) & ~uintptr_t{0xffff}) - 0x100000;
    movie_image_size.store(0x10000000);
    alignas(uintptr_t) std::array<uint8_t, 212> outer{}, inner{};
    alignas(uintptr_t) uintptr_t movie_a = base_address + 0x6636ac0, movie_b = movie_a;
    uint32_t hash_a = 0x11223344, hash_b = 0x99aabbcc;
    const auto fill = [](void* wrapper, void* asset, void* movie) {
        fixture_field<void*>(wrapper, 176, asset); fixture_field<void*>(wrapper, 192, movie);
        fixture_field<uint32_t>(wrapper, 204, 0xaabbccdd); fixture_field<uint32_t>(wrapper, 208, 7);
    };
    fill(outer.data(), &hash_a, &movie_a); fill(inner.data(), &hash_b, &movie_b);
    wrapper_fixture_outer = outer.data(); wrapper_fixture_inner = inner.data();
    wrapper_fixture_movie_a = &movie_a; wrapper_fixture_movie_b = &movie_b;
    original_wrapper_update = reinterpret_cast<void*>(&wrapper_nested_fixture);
    original_advance = reinterpret_cast<void*>(&wrapper_advance_fixture); original_state6_callback = reinterpret_cast<void*>(&wrapper_callback_fixture);
    const auto before_outer = outer, before_inner = inner;
    const auto advances = wrapper_advance_nested.load(), same = wrapper_advance_same.load(), different = wrapper_advance_different.load();
    const auto callbacks = wrapper_callback_nested.load(), callback_same = wrapper_callback_same.load(), callback_different = wrapper_callback_different.load();
    const auto forwards = wrapper_fixture_forwards;
    wrapper_entry(outer.data(), fixture_float(wrapper_fixture_dt), wrapper_fixture_flags);
    assert(!current_wrapper && !advance_current_movie && !in_input_callback() && wrapper_fixture_forwards == forwards + 2);
    assert(outer == before_outer && inner == before_inner);
    assert(wrapper_advance_nested.load() == advances + 3 && wrapper_advance_same.load() == same + 2 && wrapper_advance_different.load() == different + 1);
    assert(wrapper_callback_nested.load() == callbacks + 7 && wrapper_callback_same.load() == callback_same + 4 && wrapper_callback_different.load() == callback_different + 3);
    const auto found = std::find_if(wrapper_resources.begin(), wrapper_resources.end(), [hash_a](const WrapperResource& row) { return row.key.load() == uint64_t{hash_a} + 1; });
    assert(found != wrapper_resources.end() && found->updates.load() == 1 && found->advances.load() == 2
        && found->advance_same.load() == 1 && found->advance_different.load() == 1 && found->callbacks.load() == 5
        && found->flags.load() == 0xaabbccdd && found->state.load() == 7);
    wrapper_fixture_throw_inner = true;
    wrapper_entry(outer.data(), fixture_float(wrapper_fixture_dt), wrapper_fixture_flags);
    wrapper_fixture_throw_inner = false;
    assert(wrapper_fixture_caught && !current_wrapper && !advance_current_movie && !in_input_callback());
    original_wrapper_update = reinterpret_cast<void*>(&wrapper_noop_fixture);
    const auto bad = wrapper_bad.load(), bad_assets = wrapper_bad_assets.load();
    wrapper_fixture_expected = nullptr; wrapper_entry(nullptr, fixture_float(wrapper_fixture_dt), wrapper_fixture_flags);
    wrapper_fixture_expected = reinterpret_cast<void*>(1); wrapper_entry(wrapper_fixture_expected, fixture_float(wrapper_fixture_dt), wrapper_fixture_flags);
    fill(outer.data(), reinterpret_cast<void*>(1), &movie_a);
    wrapper_fixture_expected = outer.data(); wrapper_entry(outer.data(), fixture_float(wrapper_fixture_dt), wrapper_fixture_flags);
    assert(wrapper_bad.load() == bad + 2 && wrapper_bad_assets.load() == bad_assets + 1);
    auto* pages = static_cast<uint8_t*>(VirtualAlloc(nullptr, 16384, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE));
    assert(pages); DWORD old = 0;
    assert(VirtualProtect(pages + 4096, 4096, PAGE_NOACCESS, &old) && VirtualProtect(pages + 12288, 4096, PAGE_NOACCESS, &old));
    fixture_field<uint32_t>(pages, 4092, 0xffffffffu);
    auto* edge_wrapper = pages + 12288 - 212;
    fill(edge_wrapper, pages + 4092, &movie_a);
    wrapper_fixture_expected = edge_wrapper;
    wrapper_fixture_dt = 0x7fc12345;
    wrapper_entry(edge_wrapper, fixture_float(wrapper_fixture_dt), wrapper_fixture_flags);
    assert(!current_wrapper && wrapper_dt_bits.load() == 0x7fc12345);
    const auto overflow = wrapper_hash_overflow.load();
    for (uint32_t hash = 0; hash < 17; ++hash) {
        fill(outer.data(), &hash, &movie_a); wrapper_fixture_expected = outer.data();
        wrapper_entry(outer.data(), fixture_float(wrapper_fixture_dt), wrapper_fixture_flags);
    }
    assert(wrapper_hash_overflow.load() > overflow && !current_wrapper);
    assert(status().find("ui_wrapper calls=") != std::string::npos);
    assert(VirtualFree(pages, 0, MEM_RELEASE));
    original_wrapper_update = previous_wrapper; original_advance = previous_advance; original_state6_callback = previous_state6;
    base_address = previous_base; movie_image_size.store(previous_size);
    wrapper_fixture_outer = wrapper_fixture_inner = wrapper_fixture_movie_a = wrapper_fixture_movie_b = wrapper_fixture_expected = nullptr;
}

uint32_t candidate_fixture_calls = 0;
__declspec(noinline) float candidate_advance_fixture(void* movie, float dt, uint32_t flags, uint8_t capture) {
    assert(current_wrapper && current_wrapper->movie == movie && advance_current_movie == movie && flags == 0x12345678 && capture == 0xa5);
    ++candidate_fixture_calls;
    return dt;
}
void test_candidate_raw_fields_guards_and_scope() {
    const auto previous_base = base_address; const auto previous_size = movie_image_size.load(); const auto previous_original = original_advance;
    base_address = (reinterpret_cast<uintptr_t>(&candidate_advance_fixture) & ~uintptr_t{0xffff}) - 0x100000;
    movie_image_size.store(0x10000000); original_advance = reinterpret_cast<void*>(&candidate_advance_fixture);
    auto* pages = static_cast<uint8_t*>(VirtualAlloc(nullptr, 40960, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE));
    assert(pages); DWORD old = 0;
    assert(VirtualProtect(pages + 4096, 4096, PAGE_NOACCESS, &old) && VirtualProtect(pages + 32768, 4096, PAGE_NOACCESS, &old));
    const std::array<uint32_t, 13> viewport = {1,2,3,4,1920,1080,7,8,9,10,11,0x80000000,0x7fc12345};
    const std::array<uint32_t, 8> matrix = {0x80000000,0x7fc12345,0x7f800000,0xff800000,0x3f800000,0x40400000,0x3e800000,0x12345678};
    const auto fill_movie = [&](void* movie) {
        const auto write = [](void* object, size_t offset, const void* bytes, size_t count) {
            auto* address = static_cast<uint8_t*>(object) + offset;
            if (readable_profile_span(address, count)) std::memcpy(address, bytes, count);
        };
        const uintptr_t vptr = base_address + 0x6636ac0, context = 1;
        const uint32_t count = 3, buttons = 0x80000001; const uint8_t flag = 0xa5;
        write(movie, 0, &vptr, sizeof(vptr)); write(movie, 88, &context, sizeof(context));
        write(movie, 9176, &count, sizeof(count)); write(movie, 8744, &buttons, sizeof(buttons)); write(movie, 21202, &flag, sizeof(flag));
        write(movie, 168, viewport.data(), sizeof(viewport)); write(movie, 272, matrix.data(), sizeof(matrix));
    };
    auto* movie = pages + 4096 - 304;
    fill_movie(movie);
    alignas(uintptr_t) std::array<uint8_t, 212> wrapper{};
    uint32_t hash = candidate_resource_hash;
    fixture_field<void*>(wrapper.data(), 176, &hash); fixture_field<void*>(wrapper.data(), 192, movie);
    fixture_field<uint32_t>(wrapper.data(), 204, 0x86); fixture_field<uint32_t>(wrapper.data(), 208, 1);
    const auto unchanged_wrapper = wrapper;
    const auto context = read_wrapper_context(wrapper.data());
    assert(context.has_hash && context.hash == candidate_resource_hash && context.resource == -1);
    const auto attempts = candidate_attempts.load(), valid = candidate_readable.load(), bad = candidate_bad_reads.load();
    const auto mouse_calls = ui_mouse_calls.load(); const auto forwarded = candidate_fixture_calls;
    {
        WrapperScope scope(context);
        assert(ui_float_bits(advance_entry(movie, fixture_float(0x80000000), 0x12345678, 0xa5)) == 0x80000000);
    }
    assert(!current_wrapper && !advance_current_movie && candidate_attempts.load() == attempts + 1
        && candidate_readable.load() == valid + 1 && candidate_bad_reads.load() == bad && candidate_fixture_calls == forwarded + 1);
    assert(wrapper == unchanged_wrapper && ui_mouse_calls.load() == mouse_calls);
    const auto key = uint64_t{GetCurrentThreadId()} + 1;
    const auto row = std::find_if(candidate_threads.begin(), candidate_threads.end(), [key](const CandidateThreadFields& entry) { return entry.key.load() == key; });
    assert(row != candidate_threads.end() && row->mask.load() == candidate_full_mask && row->context_nonnull.load()
        && row->mouse_count.load() == 3 && row->buttons.load() == 0x80000001 && row->flag_byte.load() == 0xa5);
    for (size_t i = 0; i < viewport.size(); ++i) assert(row->viewport[i].load() == viewport[i]);
    for (size_t i = 0; i < matrix.size(); ++i) assert(row->matrix[i].load() == matrix[i]);
    assert(observed_field<uint32_t>(movie, 8744) == 0x80000001 && observed_field<uint8_t>(movie, 21202) == 0xa5);
    assert(VirtualProtect(pages + 24576, 4096, PAGE_NOACCESS, &old));
    { WrapperScope scope(context); advance_entry(movie, fixture_float(0x7fc12345), 0x12345678, 0xa5); }
    assert(candidate_bad_reads.load() == bad + 1 && row->mask.load() == (candidate_full_mask & ~8u) && row->flag_byte.load() == 0);
    assert(VirtualProtect(pages + 24576, 4096, PAGE_READWRITE, &old));
    auto* viewport_edge = pages + 4096 - 220;
    fill_movie(viewport_edge);
    const auto partial = capture_candidate_fields(wrapper.data(), viewport_edge);
    assert((partial.mask & 32u) && !(partial.mask & 64u) && partial.viewport == viewport);
    auto* flag_edge = pages + 32768 - 21203;
    fill_movie(flag_edge);
    auto* wrapper_edge = pages + 4096 - 212;
    fixture_field<uint32_t>(wrapper_edge, 204, 0x86); fixture_field<uint32_t>(wrapper_edge, 208, 1);
    const auto complete = capture_candidate_fields(wrapper_edge, flag_edge);
    assert(complete.mask == candidate_full_mask && complete.flag_byte == 0xa5 && complete.matrix == matrix);
    const auto invalid = capture_candidate_fields(wrapper.data(), reinterpret_cast<const void*>(UINTPTR_MAX - 2));
    assert(invalid.mask == 1 && !invalid.context_nonnull && invalid.matrix[0] == 0);
    auto different = complete; different.matrix[0] = 0x3f800000;
    publish_candidate_fields(different, GetCurrentThreadId() ^ 0x40000000u);
    assert(row->matrix[0].load() == matrix[0]);
    assert(status().find("focus_m04:true,advance_early_m10:false") != std::string::npos);
    assert(VirtualFree(pages, 0, MEM_RELEASE));
    base_address = previous_base; movie_image_size.store(previous_size); original_advance = previous_original;
}

struct DiagnosticsFixture {
    void* opaque = nullptr;
    std::array<unsigned, 6> calls{};
    uint32_t requested = 0xfedcba98;
    bool nested_motion = false;
} diagnostics_fixture;

uintptr_t diagnostics_movie(void* definition, void* context, uint32_t flags, void* state, uintptr_t user) {
    assert(in_input_callback() && definition == diagnostics_fixture.opaque && context == definition && state == definition);
    assert(flags == 0xfedcba98 && user == UINTPTR_MAX);
    ++diagnostics_fixture.calls[0];
    return reinterpret_cast<uintptr_t>(definition);
}
int64_t diagnostics_event(void* movie, const void* event) {
    assert(in_input_callback() && movie == diagnostics_fixture.opaque && event == movie);
    ++diagnostics_fixture.calls[1];
    return INT64_MIN;
}
uintptr_t diagnostics_mouse(void* movie, float x, float y, uint32_t buttons, uint32_t index) {
    assert(in_input_callback() && movie == diagnostics_fixture.opaque);
    assert(ui_float_bits(x) == 0x80000000 && ui_float_bits(y) == 0x7fc12345);
    assert(buttons == 0xfedcba98 && index == 0x89abcdef);
    ++diagnostics_fixture.calls[2];
    return UINTPTR_MAX;
}
float diagnostics_advance(void* movie, float dt, uint32_t flags, uint8_t capture) {
    assert(in_input_callback() && movie == diagnostics_fixture.opaque);
    assert(ui_float_bits(dt) == 0x80000000 && flags == 0xfedcba98 && capture == 0xa5);
    if (diagnostics_fixture.nested_motion) {
        assert(current_wrapper && current_wrapper->wrapper == movie);
        assert(advance_current_movie == movie && advance_depth == 1 && advance_threads.load() == 1);
    }
    ++diagnostics_fixture.calls[4];
    return fixture_float(0x7fc12345);
}
void diagnostics_wrapper(void* wrapper, float dt, uint32_t flags) {
    assert(in_input_callback() && wrapper == diagnostics_fixture.opaque);
    assert(ui_float_bits(dt) == 0x80000000 && flags == 0xfedcba98);
    ++diagnostics_fixture.calls[3];
    if (diagnostics_fixture.nested_motion)
        assert(ui_float_bits(advance_entry(wrapper, dt, flags, 0xa5)) == 0x7fc12345);
}
uint8_t diagnostics_profile(void* collection, uint32_t requested, const void* features) {
    assert(in_input_callback() && collection == diagnostics_fixture.opaque && features == collection);
    assert(requested == diagnostics_fixture.requested);
    ++diagnostics_fixture.calls[5];
    return 0xa5;
}
void* diagnostics_data(size_t rva) {
    assert(rva == 0xab77b90);
    return reinterpret_cast<void*>(reinterpret_cast<uintptr_t>(diagnostics_fixture.opaque) - 320);
}
void test_diagnostics_gate() {
    assert(!diagnostics_enabled && !movie_motion_test);
    constexpr auto setting = "VICTORY_NATIVE_INPUT_DIAGNOSTICS_FIXTURE";
    assert(SetEnvironmentVariableA(setting, nullptr) && !startup_flag(setting));
    for (const auto value : {"0", "01", "true", "11"}) {
        assert(SetEnvironmentVariableA(setting, value) && !startup_flag(setting));
    }
    assert(SetEnvironmentVariableA(setting, "1") && startup_flag(setting));
    assert(SetEnvironmentVariableA(setting, nullptr));
    auto* opaque = VirtualAlloc(nullptr, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_NOACCESS);
    assert(opaque);
    diagnostics_fixture.opaque = opaque;
    const auto movie = original_movie_factory, event = original_ui_event, mouse = original_notify_mouse;
    const auto wrapper = original_wrapper_update, advance = original_advance, profile = original_profile_apply;
    const auto previous_data = test_data;
    original_movie_factory = reinterpret_cast<void*>(&diagnostics_movie);
    original_ui_event = reinterpret_cast<void*>(&diagnostics_event);
    original_notify_mouse = reinterpret_cast<void*>(&diagnostics_mouse);
    original_wrapper_update = reinterpret_cast<void*>(&diagnostics_wrapper);
    original_advance = reinterpret_cast<void*>(&diagnostics_advance);
    original_profile_apply = reinterpret_cast<void*>(&diagnostics_profile);
    test_data = &diagnostics_data;
    const auto call = [&] {
        assert(movie_factory_entry(opaque, opaque, 0xfedcba98, opaque, UINTPTR_MAX) == reinterpret_cast<uintptr_t>(opaque));
        assert(ui_event_entry(opaque, opaque) == INT64_MIN);
        assert(notify_mouse_entry(opaque, fixture_float(0x80000000), fixture_float(0x7fc12345),
            0xfedcba98, 0x89abcdef) == UINTPTR_MAX);
        wrapper_entry(opaque, fixture_float(0x80000000), 0xfedcba98);
        assert(ui_float_bits(advance_entry(opaque, fixture_float(0x80000000), 0xfedcba98, 0xa5)) == 0x7fc12345);
        assert(apply_profile(opaque, diagnostics_fixture.requested, opaque) == 0xa5);
    };
    const auto probes = test_span_checks.load();
    call();
    assert(test_span_checks.load() == probes);
    for (auto count : diagnostics_fixture.calls) assert(count == 1);
    diagnostics_enabled = true;
    // Do not ask the fixture profile inventory to read its opaque collection.
    // The other five callbacks exercise the opt-in observation producers.
    test_data = previous_data;
    call();
    assert(test_span_checks.load() > probes);
    for (auto count : diagnostics_fixture.calls) assert(count == 2);
    diagnostics_enabled = false;
    movie_motion_test = true;
    diagnostics_fixture.nested_motion = true;
    const auto motion_probes = test_span_checks.load();
    wrapper_entry(opaque, fixture_float(0x80000000), 0xfedcba98);
    assert(test_span_checks.load() > motion_probes);
    assert(!current_wrapper && !advance_current_movie && !advance_depth && !advance_threads.load());
    diagnostics_fixture.nested_motion = false;
    movie_motion_test = false;
    test_data = &diagnostics_data;
    diagnostics_fixture.requested = default_profile_hash;
    configure_profile_ab("f130222b");
    const auto ab_probes = test_span_checks.load(), rejected = profile_ab_rejected.load();
    assert(apply_profile(opaque, default_profile_hash, opaque) == 0xa5);
    assert(test_span_checks.load() > ab_probes && profile_ab_rejected.load() == rejected + 1);
    configure_profile_ab(nullptr);
    original_movie_factory = movie; original_ui_event = event; original_notify_mouse = mouse;
    original_wrapper_update = wrapper; original_advance = advance; original_profile_apply = profile;
    test_data = previous_data;
    assert(VirtualFree(opaque, 0, MEM_RELEASE));
    diagnostics_fixture = {};
}

}
}

int main() {
    using namespace controls::input;
    test_diagnostics_gate();
    diagnostics_enabled = true;
    test_sample_physical_ids();
    test_inactive_detour_forwarding();
    test_tls_snapshot_and_scalar_abi();
    test_query_and_getter_observation_forwarding();
    test_binding_hook_manifest();
    test_movie_pointer_projection();
    test_mouse_class_publication_ownership();
    test_script_listener_chain_bounds();
    test_binding_observation_forwarding_and_snapshots();
    test_binding_aggregate_observations();
    test_profile_inventory_bounds_and_forwarding();
    test_profile_ab_opt_in_and_rejections();
    test_resolved_inventory_and_independent_bounds();
    test_resource_reference_inventory_bounds_and_forwarding();
    test_profile_override_inventory_and_budgets();
    test_movie_factory_abi_and_bounded_observation();
    test_ui_event_abi_type_only_and_forwarding();
    test_advance_float_recursion_and_concurrency();
    test_notify_mouse_float_stack_and_opaque_result();
    test_state6_forwarding_and_nested_borrowed_identity();
    test_wrapper_abi_borrowing_hashes_and_unwind();
    test_candidate_raw_fields_guards_and_scope();
    test_existing_listener_release_without_unregister();
    test_owned_detach_and_reentrant_observers();
    test_mouse_mapper_acceptance_observation();
    test_mouse_drives_injected_actions();
    test_constructor_generation_drops_ownership();
    test_disable_during_dispatch_has_no_late_publication();
    test_disable_between_snapshot_and_sample_keeps_collector_closed();
    test_disable_from_operator_waits_for_inflight_dispatch();
    test_unavailable_manager_does_not_acknowledge_cleanup();
    test_no_work_disable_needs_no_game_callback();
    test_device_follows_host_in_both_directions();
    test_device_waits_for_title_assignment();
    test_device_ownership_yields_to_title_changes();
    test_device_pad_return_requires_registered_pad();
    test_keyboard_mouse_query_follows_host();
    test_shared_items_gain_keyboard_rows_and_restore();
    std::puts("input ABI, native lifecycle, source ownership and interleaving fixtures passed");
    return 0;
}
#endif
