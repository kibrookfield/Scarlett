#if defined(VICTORY_RAW_INPUT_TEST) && defined(NDEBUG)
#undef NDEBUG
#endif
#include "raw_input.h"

#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cwchar>
#include <limits>
#include <memory>
#include <mutex>
#include <iomanip>
#include <sstream>
#include <stdexcept>
#include <vector>

namespace controls::raw {
namespace {

std::int64_t add(std::int64_t value, std::int64_t delta) noexcept {
    constexpr auto maximum = (std::numeric_limits<std::int64_t>::max)();
    constexpr auto minimum = (std::numeric_limits<std::int64_t>::min)();
    if (delta > 0 && value > maximum - delta) return maximum;
    if (delta < 0 && value < minimum - delta) return minimum;
    return value + delta;
}

struct Accumulator {
    MouseFrame value;
    HWND target = nullptr;

    void gate(HWND next) noexcept {
        if (target != next) {
            value = {};
            target = next;
        }
    }

    void packet(LONG dx, LONG dy, USHORT flags, SHORT wheel) noexcept {
        value.dx = add(value.dx, dx);
        value.dy = add(value.dy, dy);
        for (unsigned index = 0; index < 5; ++index) {
            const auto button = 1u << index;
            if ((flags & (1u << (index * 2))) != 0) {
                value.pressed |= button & ~value.buttons;
                value.buttons |= button;
            }
            if ((flags & (2u << (index * 2))) != 0) {
                value.released |= button & value.buttons;
                value.buttons &= ~button;
            }
        }
        if ((flags & RI_MOUSE_WHEEL) != 0) value.wheel_y = add(value.wheel_y, wheel);
        if ((flags & RI_MOUSE_HWHEEL) != 0) value.wheel_x = add(value.wheel_x, wheel);
    }

    MouseFrame drain() noexcept {
        auto result = value;
        value.dx = value.dy = value.wheel_x = value.wheel_y = 0;
        value.pressed = value.released = 0;
        return result;
    }
};

std::mutex input_mutex;
Accumulator input;
std::atomic<bool> enabled{false};
std::atomic<bool> ready{false};
// Frame() validates ownership and class once per engine update. The packet path
// only compares the foreground HWND, avoiding repeated PID and class queries.
std::atomic<HWND> validated_target{nullptr};
std::atomic<std::uint64_t> packets{0};
std::atomic<std::uint64_t> absolute_packets{0};
// Absolute devices (remote-desktop and tablet input) report positions; motion
// is the difference between successive positions of one device, in pixels.
struct AbsoluteBase {
    HANDLE device = nullptr;
    LONG x = 0, y = 0;
    bool valid = false;
};
AbsoluteBase absolute_base;

POINT absolute_pixels(const RAWMOUSE& mouse) {

    const bool virtual_desktop = (mouse.usFlags & MOUSE_VIRTUAL_DESKTOP) != 0;
    const auto width = GetSystemMetrics(virtual_desktop ? SM_CXVIRTUALSCREEN : SM_CXSCREEN);
    const auto height = GetSystemMetrics(virtual_desktop ? SM_CYVIRTUALSCREEN : SM_CYSCREEN);
    return {static_cast<LONG>(static_cast<long long>(mouse.lLastX) * width / 65535),
            static_cast<LONG>(static_cast<long long>(mouse.lLastY) * height / 65535)};
}
std::atomic<std::uint64_t> errors{0};

bool class_is_game(const wchar_t* name) noexcept {
    return wcscmp(name, L"sgaWindowClass") == 0 || wcscmp(name, L"VIctory") == 0;
}

HWND foreground_game() noexcept {
    const auto window = GetForegroundWindow();
    if (window == nullptr || !IsWindowVisible(window)) return nullptr;
    DWORD process = 0;
    GetWindowThreadProcessId(window, &process);
    if (process != GetCurrentProcessId()) return nullptr;
    wchar_t name[64]{};
    return GetClassNameW(window, name, 64) != 0 && class_is_game(name) ? window : nullptr;
}

std::string win32_error(const char* operation) {
    const auto code = GetLastError();
    return std::string(operation) + " failed (Win32 " + std::to_string(code) + ")";
}

std::vector<RAWINPUTDEVICE> registrations() {
    UINT count = 0;
    if (GetRegisteredRawInputDevices(nullptr, &count, sizeof(RAWINPUTDEVICE)) == UINT(-1)) {
        throw std::runtime_error(win32_error("GetRegisteredRawInputDevices(count)"));
    }
    std::vector<RAWINPUTDEVICE> devices(count);
    if (count != 0) {
        const auto read = GetRegisteredRawInputDevices(devices.data(), &count, sizeof(RAWINPUTDEVICE));
        if (read == UINT(-1)) throw std::runtime_error(win32_error("GetRegisteredRawInputDevices"));
        devices.resize(read);
    }
    return devices;
}

void ensure_unregistered() {
    for (const auto& device : registrations()) {
        if (device.usUsagePage == 1 && (device.usUsage == 2 || device.usUsage == 0)) {
            throw std::runtime_error("raw mouse is already registered in this process; preserving its owner");
        }
    }
}

LRESULT CALLBACK window_proc(HWND window, UINT message, WPARAM wparam, LPARAM lparam) noexcept {
    if (message == WM_INPUT && ready.load(std::memory_order_acquire)
        && enabled.load(std::memory_order_acquire)
        && validated_target.load(std::memory_order_acquire) != nullptr) {
        try {
            RAWINPUT packet{};
            UINT size = sizeof(packet);
            const auto read = GetRawInputData(reinterpret_cast<HRAWINPUT>(lparam), RID_INPUT,
                &packet, &size, sizeof(RAWINPUTHEADER));
            if (read == UINT(-1) || read < sizeof(RAWINPUTHEADER)) {
                errors.fetch_add(1, std::memory_order_relaxed);
            } else if (packet.header.dwType == RIM_TYPEMOUSE
                && read >= sizeof(RAWINPUTHEADER) + sizeof(RAWMOUSE)) {
                packets.fetch_add(1, std::memory_order_relaxed);
                const auto& mouse = packet.data.mouse;
                const bool absolute = (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) != 0;
                if (absolute) absolute_packets.fetch_add(1, std::memory_order_relaxed);
                std::lock_guard<std::mutex> lock(input_mutex);
                const auto cached = validated_target.load(std::memory_order_acquire);
                const auto target = ready.load(std::memory_order_acquire)
                    && enabled.load(std::memory_order_acquire)
                    && cached != nullptr && cached == GetForegroundWindow() ? cached : nullptr;
                input.gate(target);
                if (target == nullptr) absolute_base.valid = false;
                if (target != nullptr) {
                    LONG dx = mouse.lLastX, dy = mouse.lLastY;
                    if (absolute) {
                        const auto point = absolute_pixels(mouse);
                        const bool same = absolute_base.valid && absolute_base.device == packet.header.hDevice;
                        dx = same ? point.x - absolute_base.x : 0;
                        dy = same ? point.y - absolute_base.y : 0;
                        absolute_base = {packet.header.hDevice, point.x, point.y, true};
                    }
                    input.packet(dx, dy, mouse.usButtonFlags, static_cast<SHORT>(mouse.usButtonData));
                }
            }
        } catch (...) {
            errors.fetch_add(1, std::memory_order_relaxed);
        }
    }
    // Required cleanup for foreground raw input; also preserves default handling.
    return DefWindowProcW(window, message, wparam, lparam);
}

struct Startup {
    std::mutex mutex;
    std::condition_variable changed;
    bool completed = false;
    bool success = false;
    std::string error;
    std::atomic<bool> cancelled{false};
    std::atomic<HWND> window{nullptr};
    HANDLE cancel = nullptr;
    std::uint64_t cleanup_requested = 0;
    bool cleanup_success = false;
    std::string cleanup_error;

    Startup() : cancel(CreateEventW(nullptr, TRUE, FALSE, nullptr)) {
        if (cancel == nullptr) throw std::runtime_error(win32_error("CreateEventW(raw mouse)"));
    }
    ~Startup() { CloseHandle(cancel); }
};

std::mutex lifecycle_mutex;
HANDLE worker = nullptr;
std::shared_ptr<Startup> worker_state;
std::atomic<DWORD> worker_id{0};
std::atomic<bool> running{false}, stopping{false};
std::atomic<std::uint64_t> generation{0};
std::mutex error_mutex;
std::string last_error;

#ifdef VICTORY_RAW_INPUT_TEST
constexpr DWORD wait_ms = 50;
void (*test_collector)(const std::shared_ptr<Startup>&) = nullptr;
#else
constexpr DWORD wait_ms = 5000;
#endif

void record_error(const std::string& error) {
    std::lock_guard<std::mutex> lock(error_mutex);
    last_error = error;
}

struct CleanupResult {
    const char* operation = nullptr;
    DWORD code = 0;
};

struct CleanupApi {
    std::vector<RAWINPUTDEVICE> (*devices)() = &registrations;
    decltype(&RegisterRawInputDevices) remove = &RegisterRawInputDevices;
    decltype(&DestroyWindow) destroy_window = &DestroyWindow;
    decltype(&UnregisterClassW) unregister_class = &UnregisterClassW;
};

struct Resources {
    HINSTANCE module = nullptr;
    HWND window = nullptr;
    bool class_registered = false;
    bool registered = false;

    CleanupResult cleanup(const CleanupApi& api = CleanupApi{}) noexcept {
        CleanupResult failure;
        ready.store(false, std::memory_order_release);
        validated_target.store(nullptr, std::memory_order_release);
        try {
            std::lock_guard<std::mutex> lock(input_mutex);
            input.gate(nullptr);
        } catch (...) { failure.operation = "clearing raw input state"; }
        if (registered) {
            try {
                bool owned = false;
                for (const auto& device : api.devices()) {
                    if (device.usUsagePage == 1 && device.usUsage == 2 && device.hwndTarget == window) {
                        owned = true;
                        break;
                    }
                }
                if (owned) {
                    const RAWINPUTDEVICE remove{1, 2, RIDEV_REMOVE, nullptr};
                    if (!api.remove(&remove, 1, sizeof(remove)))
                        return {"RegisterRawInputDevices(remove)", GetLastError()};
                }
                // A replacement owner must remain registered. We only forget
                // our ownership after removal succeeded or it is no longer ours.
                registered = false;
            } catch (...) { return {"checking raw mouse registration ownership", 0}; }
        }
        if (window != nullptr) {
            if (!api.destroy_window(window)) return {"DestroyWindow(raw mouse)", GetLastError()};
            window = nullptr;
        }
        if (class_registered) {
            if (!api.unregister_class(L"NativeInput.RawMouse", module))
                return {"UnregisterClassW(raw mouse)", GetLastError()};
            class_registered = false;
        }
        return failure;
    }
};

void finish(const std::shared_ptr<Startup>& startup, const std::string& failure,
        CleanupResult cleanup) noexcept {
    ready.store(false, std::memory_order_release);
    running.store(false, std::memory_order_release);
    try {
        if (!failure.empty()) record_error(failure);
        std::lock_guard<std::mutex> lock(startup->mutex);
        startup->cleanup_success = cleanup.operation == nullptr;
        startup->cleanup_error.clear();
        if (cleanup.operation != nullptr) {
            startup->cleanup_error = std::string(cleanup.operation) + " (Win32 " + std::to_string(cleanup.code) + ")";
        }
        if (!startup->completed) {
            startup->success = false;
            startup->error = failure.empty() ? "raw input startup cancelled" : failure;
            startup->completed = true;
        }
        startup->changed.notify_all();
    } catch (...) {
    }
}

// Resources stay on their owning collector thread until every cleanup step
// succeeds. Cancellation is already signaled here, so retries use a distinct
// request generation and condition variable instead of spinning on that event.
template <class Cleanup>
void cleanup_until_complete(const std::shared_ptr<Startup>& startup,
        const std::string& failure, Cleanup cleanup) noexcept {
    for (;;) {
        std::uint64_t requested = 0;
        {
            std::lock_guard<std::mutex> lock(startup->mutex);
            requested = startup->cleanup_requested;
        }
        const auto result = cleanup();
        finish(startup, failure, result);
        if (result.operation == nullptr) return;
        stopping.store(true, std::memory_order_release);
        std::unique_lock<std::mutex> lock(startup->mutex);
        startup->changed.wait(lock, [&] { return startup->cleanup_requested != requested; });
    }
}

#ifdef VICTORY_RAW_INPUT_TEST
void acknowledge(const std::shared_ptr<Startup>& startup, bool success, const char* error) noexcept {
    try {
        std::lock_guard<std::mutex> lock(startup->mutex);
        startup->success = success && !startup->cancelled.load(std::memory_order_acquire);
        startup->error = startup->success ? "" : error;
        startup->completed = true;
        startup->changed.notify_one();
    } catch (...) {
        // An allocation failure still leaves the caller's bounded wait intact.
    }
}
#endif

void collector(const std::shared_ptr<Startup>& startup) noexcept {
    Resources resources;
    std::string failure;
    try {
        ensure_unregistered();
        if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                reinterpret_cast<LPCWSTR>(&window_proc), &resources.module)) {
            throw std::runtime_error(win32_error("GetModuleHandleExW(raw mouse)"));
        }
        WNDCLASSW descriptor{};
        descriptor.lpfnWndProc = window_proc;
        descriptor.hInstance = resources.module;
        descriptor.lpszClassName = L"NativeInput.RawMouse";
        if (!RegisterClassW(&descriptor)) throw std::runtime_error(win32_error("RegisterClassW(raw mouse)"));
        resources.class_registered = true;
        resources.window = CreateWindowExW(0, descriptor.lpszClassName, L"", 0,
            0, 0, 0, 0, HWND_MESSAGE, nullptr, resources.module, nullptr);
        if (resources.window == nullptr) throw std::runtime_error(win32_error("CreateWindowExW(raw mouse)"));
        startup->window.store(resources.window, std::memory_order_release);
        ensure_unregistered();
        if (startup->cancelled.load(std::memory_order_acquire)) throw std::runtime_error("raw input startup cancelled");
        const RAWINPUTDEVICE device{1, 2, RIDEV_INPUTSINK, resources.window};
        if (!RegisterRawInputDevices(&device, 1, sizeof(device))) {
            throw std::runtime_error(win32_error("RegisterRawInputDevices(mouse)"));
        }
        resources.registered = true;
        {
            std::lock_guard<std::mutex> lock(startup->mutex);
            if (startup->cancelled.load(std::memory_order_acquire)) {
                throw std::runtime_error("raw input startup cancelled");
            }
            ready.store(true, std::memory_order_release);
            startup->success = true;
            startup->completed = true;
            startup->changed.notify_one();
        }
        while (!startup->cancelled.load(std::memory_order_acquire)) {
            const auto result = MsgWaitForMultipleObjects(1, &startup->cancel, FALSE, INFINITE, QS_ALLINPUT);
            if (result == WAIT_OBJECT_0) break;
            if (result == WAIT_FAILED) throw std::runtime_error(win32_error("MsgWaitForMultipleObjects(raw mouse)"));
            MSG message{};
            while (!startup->cancelled.load(std::memory_order_acquire)
                    && PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
                if (message.message == WM_QUIT) {
                    startup->cancelled.store(true, std::memory_order_release);
                    break;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    } catch (const std::exception& error) {
        try { failure = error.what(); } catch (...) {}
    } catch (...) {
        try { failure = "raw input collector failed"; } catch (...) {}
    }
    cleanup_until_complete(startup, failure, [&] {
        const auto result = resources.cleanup();
        startup->window.store(resources.window, std::memory_order_release);
        return result;
    });
}

DWORD WINAPI thread_entry(void* argument) noexcept {
    std::unique_ptr<std::shared_ptr<Startup>> startup(static_cast<std::shared_ptr<Startup>*>(argument));
#ifdef VICTORY_RAW_INPUT_TEST
    if (test_collector != nullptr) test_collector(*startup);
    else collector(*startup);
#else
    collector(*startup);
#endif
    return 0;
}

void cancel_current() {
    if (!worker_state) return;
    stopping.store(true, std::memory_order_release);
    worker_state->cancelled.store(true, std::memory_order_release);
    {
        std::lock_guard<std::mutex> lock(worker_state->mutex);
        ++worker_state->cleanup_requested;
    }
    worker_state->changed.notify_all();
    if (!SetEvent(worker_state->cancel)) throw std::runtime_error(win32_error("SetEvent(raw mouse stop)"));
}

bool join_current(std::string& error, DWORD timeout) {
    const auto result = WaitForSingleObject(worker, timeout);
    if (result != WAIT_OBJECT_0) {
        error = result == WAIT_TIMEOUT ? "raw input collector stop timed out; worker ownership retained"
                                      : win32_error("WaitForSingleObject(raw mouse)");
        if (result == WAIT_TIMEOUT) {
            std::lock_guard<std::mutex> lock(worker_state->mutex);
            if (!worker_state->cleanup_error.empty())
                error = "raw input cleanup incomplete: " + worker_state->cleanup_error + "; worker ownership retained";
        }
        return false;
    }
    {
        std::lock_guard<std::mutex> lock(worker_state->mutex);
        if (!worker_state->cleanup_success) {
            error = "raw input worker exited without cleanup acknowledgement; ownership retained";
            return false;
        }
    }
    CloseHandle(worker);
    worker = nullptr;
    worker_id.store(0, std::memory_order_release);
    running.store(false, std::memory_order_release);
    stopping.store(false, std::memory_order_release);
    worker_state.reset();
    error.clear();
    return true;
}

} // namespace

bool start(std::string& error) {
    std::lock_guard<std::mutex> lock(lifecycle_mutex);
    error.clear();
    if (worker_id.load(std::memory_order_acquire) == GetCurrentThreadId()) {
        error = "raw input start cannot run on its collector thread";
        return false;
    }
    if (worker != nullptr) {
        const auto result = WaitForSingleObject(worker, 0);
        if (result == WAIT_FAILED) {
            error = win32_error("WaitForSingleObject(raw mouse status)");
            record_error(error);
            return false;
        }
        if (result == WAIT_TIMEOUT && ready.load(std::memory_order_acquire)
                && !stopping.load(std::memory_order_acquire)) return true;
        if (result != WAIT_OBJECT_0) {
            error = "raw input collector is stopping; stop must acknowledge its exit before restart";
            return false;
        }
        if (!join_current(error, 0)) { record_error(error); return false; }
    }
    try {
        const auto startup = std::make_shared<Startup>();
        auto argument = std::make_unique<std::shared_ptr<Startup>>(startup);
        DWORD id = 0;
        const auto thread = CreateThread(nullptr, 0, thread_entry, argument.get(), 0, &id);
        if (thread == nullptr) throw std::runtime_error(win32_error("CreateThread(raw mouse)"));
        argument.release();
        worker = thread;
        worker_state = startup;
        worker_id.store(id, std::memory_order_release);
        running.store(true, std::memory_order_release);
        generation.fetch_add(1, std::memory_order_relaxed);
        std::unique_lock<std::mutex> startup_lock(startup->mutex);
        const bool completed = startup->changed.wait_for(startup_lock, std::chrono::milliseconds(wait_ms),
            [&] { return startup->completed; });
        if (completed && startup->success && ready.load(std::memory_order_acquire)) {
            record_error("");
            return true;
        }
        error = completed ? startup->error : "raw input startup handshake timed out";
        startup_lock.unlock();
        cancel_current();
        std::string joined;
        if (!join_current(joined, wait_ms) && !joined.empty()) error += "; " + joined;
    } catch (const std::exception& caught) {
        error = caught.what();
    } catch (...) {
        error = "raw input startup failed";
    }
    record_error(error);
    return false;
}

bool stop(std::string& error) {
    set_enabled(false);
    std::lock_guard<std::mutex> lock(lifecycle_mutex);
    error.clear();
    if (worker == nullptr) return true;
    try {
        cancel_current();
        if (worker_id.load(std::memory_order_acquire) == GetCurrentThreadId()) {
            error = "raw input collector requested stop; another thread must join it";
            record_error(error);
            return false;
        }
        const bool result = join_current(error, wait_ms);
        record_error(error);
        return result;
    } catch (const std::exception& caught) {
        error = caught.what();
        record_error(error);
        return false;
    }
}

void set_enabled(bool value) {
    enabled.store(value && ready.load(std::memory_order_acquire), std::memory_order_release);
    if (!value) {
        validated_target.store(nullptr, std::memory_order_release);
        std::lock_guard<std::mutex> lock(input_mutex);
        input.gate(nullptr);
    }
}

MouseFrame frame() {
    std::lock_guard<std::mutex> lock(input_mutex);
    const auto target = ready.load(std::memory_order_acquire) && enabled.load(std::memory_order_acquire)
        ? foreground_game() : nullptr;
    validated_target.store(target, std::memory_order_release);
    input.gate(target);
    auto result = input.drain();
    result.focused = target != nullptr;
    return result;
}

bool client_pointer(ClientPointer& pointer) noexcept {
    const auto window = foreground_game();
    if (window == nullptr) return false;

    POINT position{};
    RECT client{};
    if (!GetCursorPos(&position) || !ScreenToClient(window, &position)
        || !GetClientRect(window, &client) || !PtInRect(&client, position)) {
        return false;
    }

    constexpr int mouse_buttons[] = {VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2};
    for (const auto button : mouse_buttons) {
        if ((GetAsyncKeyState(button) & 0x8000) != 0) return false;
    }
    if (foreground_game() != window) return false;

    pointer = {position.x, position.y, client.right - client.left, client.bottom - client.top};
    return true;
}

std::string status() {
    const auto target = validated_target.load(std::memory_order_acquire);
    std::ostringstream output;
    output << std::boolalpha << "raw_input ready=" << ready.load(std::memory_order_acquire)
        << " enabled=" << enabled.load(std::memory_order_acquire)
        << " focused=" << (target != nullptr && target == GetForegroundWindow())
         << " running=" << running.load(std::memory_order_acquire)
         << " stopping=" << stopping.load(std::memory_order_acquire)
         << " generation=" << generation.load(std::memory_order_relaxed)
        << " packets=" << packets.load(std::memory_order_relaxed)
        << " absolute=" << absolute_packets.load(std::memory_order_relaxed)
        << " errors=" << errors.load(std::memory_order_relaxed);
    { std::lock_guard<std::mutex> lock(error_mutex); output << " error=" << std::quoted(last_error); }
    return output.str();
}

} // namespace controls::raw

#ifdef VICTORY_RAW_INPUT_TEST
#include <cassert>

namespace controls::raw {
namespace {
std::atomic<unsigned> fixture_launches{0};
std::atomic<bool> fixture_fail{false}, fixture_no_ack{false}, fixture_cleanup_fail{false};
std::atomic<unsigned> fixture_cleanup_attempts{0};
HANDLE fixture_exit_gate = nullptr;

void fixture_collector(const std::shared_ptr<Startup>& startup) {
    fixture_launches.fetch_add(1, std::memory_order_relaxed);
    if (fixture_fail.load()) {
        acknowledge(startup, false, "injected startup failure");
        finish(startup, "injected startup failure", {});
        return;
    }
    if (!fixture_no_ack.load()) {
        ready.store(true, std::memory_order_release);
        acknowledge(startup, true, "");
    }
    assert(WaitForSingleObject(startup->cancel, INFINITE) == WAIT_OBJECT_0);
    if (fixture_exit_gate != nullptr) {
        assert(WaitForSingleObject(fixture_exit_gate, INFINITE) == WAIT_OBJECT_0);
    }
    cleanup_until_complete(startup, "", [&] {
        assert(GetCurrentThreadId() == worker_id.load());
        fixture_cleanup_attempts.fetch_add(1, std::memory_order_relaxed);
        return fixture_cleanup_fail.load() ? CleanupResult{"injected cleanup failure", 0} : CleanupResult{};
    });
}

void test_lifecycle_restart_and_idempotence() {
    test_collector = &fixture_collector;
    fixture_launches.store(0);
    std::string error;
    assert(stop(error));
    const auto before = generation.load();
    assert(start(error) && error.empty());
    assert(start(error) && fixture_launches.load() == 1);
    set_enabled(true);
    assert(enabled.load());
    {
        std::lock_guard<std::mutex> lock(input_mutex);
        input.gate(reinterpret_cast<HWND>(1));
        input.packet(3, 4, RI_MOUSE_LEFT_BUTTON_DOWN, 0);
    }
    assert(stop(error) && error.empty());
    assert(!enabled.load() && !ready.load() && !running.load());
    assert(worker == nullptr && !worker_state && worker_id.load() == 0);
    const auto cleared = frame();
    assert(cleared.buttons == 0 && cleared.dx == 0 && cleared.dy == 0);
    assert(stop(error));
    assert(start(error) && fixture_launches.load() == 2);
    assert(generation.load() == before + 2);
    assert(stop(error));
}

void test_startup_failure_can_restart() {
    fixture_fail.store(true);
    std::string error;
    assert(!start(error) && error.find("injected startup failure") != std::string::npos);
    assert(worker == nullptr && !ready.load());
    fixture_fail.store(false);
    assert(start(error));
    assert(stop(error));
}

void test_timeout_retains_worker_until_join() {
    fixture_no_ack.store(true);
    fixture_exit_gate = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    assert(fixture_exit_gate != nullptr);
    std::string error;
    assert(!start(error) && error.find("startup handshake timed out") != std::string::npos);
    const auto retained = worker;
    const auto before = generation.load();
    assert(retained != nullptr && worker_state && stopping.load());
    assert(!start(error) && worker == retained && generation.load() == before);
    assert(!stop(error) && error.find("ownership retained") != std::string::npos && worker == retained);
    assert(SetEvent(fixture_exit_gate));
    assert(stop(error) && worker == nullptr && !worker_state);
    CloseHandle(fixture_exit_gate);
    fixture_exit_gate = nullptr;
    fixture_no_ack.store(false);
    assert(start(error));
    assert(stop(error));
}

void test_concurrent_starts_share_one_worker() {
    std::string error;
    const auto before = fixture_launches.load();
    struct Result { bool success = false; std::string error; } left, right;
    const auto entry = [](void* value) -> DWORD {
        auto& result = *static_cast<Result*>(value);
        result.success = start(result.error);
        return 0;
    };
    const auto first = CreateThread(nullptr, 0, entry, &left, 0, nullptr);
    const auto second = CreateThread(nullptr, 0, entry, &right, 0, nullptr);
    assert(first != nullptr && second != nullptr);
    assert(WaitForSingleObject(first, 2000) == WAIT_OBJECT_0);
    assert(WaitForSingleObject(second, 2000) == WAIT_OBJECT_0);
    CloseHandle(first);
    CloseHandle(second);
    assert(left.success && right.success && fixture_launches.load() == before + 1);
    assert(stop(error));
}

void test_cleanup_failure_retries_on_owning_thread() {
    fixture_cleanup_fail.store(true);
    fixture_cleanup_attempts.store(0);
    std::string error;
    assert(start(error));
    const auto retained = worker;
    assert(!stop(error) && error.find("cleanup incomplete") != std::string::npos);
    assert(worker == retained && worker_state && worker_id.load() != 0);
    assert(!ready.load() && !running.load() && stopping.load());
    assert(fixture_cleanup_attempts.load() == 1);
    assert(!start(error) && fixture_cleanup_attempts.load() == 1);
    assert(!stop(error) && fixture_cleanup_attempts.load() == 2);
    fixture_cleanup_fail.store(false);
    assert(stop(error) && error.empty());
    assert(fixture_cleanup_attempts.load() == 3);
    assert(worker == nullptr && !worker_state && worker_id.load() == 0);
    assert(start(error));
    assert(stop(error));
}

struct CleanupFixture {
    HWND owner = reinterpret_cast<HWND>(2);
    bool remove_ok = false, destroy_ok = false, class_ok = false;
    unsigned removes = 0, destroys = 0, classes = 0;
} cleanup_fixture;

std::vector<RAWINPUTDEVICE> fixture_devices() {
    return {{1, 2, RIDEV_INPUTSINK, cleanup_fixture.owner}};
}
BOOL WINAPI fixture_remove(PCRAWINPUTDEVICE device, UINT count, UINT size) {
    assert(count == 1 && size == sizeof(RAWINPUTDEVICE));
    assert(device->dwFlags == RIDEV_REMOVE && device->hwndTarget == nullptr);
    ++cleanup_fixture.removes;
    if (cleanup_fixture.remove_ok) cleanup_fixture.owner = nullptr;
    SetLastError(ERROR_ACCESS_DENIED);
    return cleanup_fixture.remove_ok;
}
BOOL WINAPI fixture_destroy(HWND window) {
    assert(window == reinterpret_cast<HWND>(2));
    ++cleanup_fixture.destroys;
    SetLastError(ERROR_ACCESS_DENIED);
    return cleanup_fixture.destroy_ok;
}
BOOL WINAPI fixture_unregister(LPCWSTR name, HINSTANCE) {
    assert(wcscmp(name, L"NativeInput.RawMouse") == 0);
    ++cleanup_fixture.classes;
    SetLastError(ERROR_ACCESS_DENIED);
    return cleanup_fixture.class_ok;
}

void test_cleanup_steps_are_retryable_and_ordered() {
    const CleanupApi api{&fixture_devices, &fixture_remove, &fixture_destroy, &fixture_unregister};
    Resources resources{nullptr, reinterpret_cast<HWND>(2), true, true};
    assert(resources.cleanup(api).operation != nullptr);
    assert(resources.registered && resources.window != nullptr && resources.class_registered);
    assert(cleanup_fixture.removes == 1 && cleanup_fixture.destroys == 0 && cleanup_fixture.classes == 0);
    cleanup_fixture.remove_ok = true;
    assert(resources.cleanup(api).operation != nullptr);
    assert(!resources.registered && resources.window != nullptr && resources.class_registered);
    assert(cleanup_fixture.removes == 2 && cleanup_fixture.destroys == 1 && cleanup_fixture.classes == 0);
    cleanup_fixture.destroy_ok = true;
    assert(resources.cleanup(api).operation != nullptr);
    assert(!resources.registered && resources.window == nullptr && resources.class_registered);
    assert(cleanup_fixture.removes == 2 && cleanup_fixture.destroys == 2 && cleanup_fixture.classes == 1);
    cleanup_fixture.class_ok = true;
    assert(resources.cleanup(api).operation == nullptr && !resources.class_registered);
    assert(resources.cleanup(api).operation == nullptr);
    assert(cleanup_fixture.removes == 2 && cleanup_fixture.destroys == 2 && cleanup_fixture.classes == 2);

    // A newer registration is preserved while our own window/class still clean up.
    cleanup_fixture.owner = reinterpret_cast<HWND>(3);
    resources = {nullptr, reinterpret_cast<HWND>(2), true, true};
    assert(resources.cleanup(api).operation == nullptr);
    assert(cleanup_fixture.owner == reinterpret_cast<HWND>(3) && cleanup_fixture.removes == 2);
    assert(!resources.registered && resources.window == nullptr && !resources.class_registered);
}
}
}

int main() {
    using namespace controls::raw;
    Accumulator state;
    state.gate(reinterpret_cast<HWND>(1));
    state.packet(12, -7, RI_MOUSE_WHEEL | RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_BUTTON_5_DOWN, 120);
    state.packet(-3, 2, RI_MOUSE_HWHEEL, -120);
    const auto first = state.drain();
    assert(first.dx == 9 && first.dy == -5 && first.wheel_x == -120 && first.wheel_y == 120);
    assert(first.buttons == 17 && first.pressed == 17 && first.released == 0);
    const auto held = state.drain();
    assert(held.dx == 0 && held.dy == 0 && held.wheel_x == 0 && held.wheel_y == 0);
    assert(held.buttons == 17 && held.pressed == 0 && held.released == 0);
    state.packet(0, 0, RI_MOUSE_LEFT_BUTTON_UP | RI_MOUSE_BUTTON_5_UP, 0);
    state.packet(0, 0, RI_MOUSE_LEFT_BUTTON_DOWN, 0);
    const auto edges = state.drain();
    assert(edges.buttons == 1 && edges.pressed == 1 && edges.released == 17);
    state.packet(4, 8, RI_MOUSE_WHEEL, 120);
    state.gate(nullptr);
    const auto reset = state.drain();
    assert(reset.dx == 0 && reset.dy == 0 && reset.wheel_y == 0 && reset.buttons == 0 && reset.pressed == 0 && reset.released == 0);
    assert(class_is_game(L"sgaWindowClass") && class_is_game(L"VIctory") && !class_is_game(L"#32770"));
    assert(add((std::numeric_limits<std::int64_t>::max)(), 1) == (std::numeric_limits<std::int64_t>::max)());
    assert(add((std::numeric_limits<std::int64_t>::min)(), -1) == (std::numeric_limits<std::int64_t>::min)());
    test_lifecycle_restart_and_idempotence();
    test_startup_failure_can_restart();
    test_timeout_retains_worker_until_join();
    test_concurrent_starts_share_one_worker();
    test_cleanup_failure_retries_on_owning_thread();
    test_cleanup_steps_are_retryable_and_ordered();
    return 0;
}
#endif
