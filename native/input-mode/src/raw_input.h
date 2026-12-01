#pragma once

#include <cstdint>
#include <string>

namespace controls::raw {

struct MouseFrame {
    std::int64_t dx = 0;
    std::int64_t dy = 0;
    std::int64_t wheel_x = 0;
    std::int64_t wheel_y = 0;
    std::uint32_t buttons = 0;
    std::uint32_t pressed = 0;
    std::uint32_t released = 0;
    bool focused = false;
};

struct ClientPointer {
    long x = 0;
    long y = 0;
    long width = 0;
    long height = 0;
};

// Call outside DllMain, after pinning the DLL for the process lifetime.
bool start(std::string& error);
// Disable, cancel and join outside DllMain and collector/game callbacks.
// Each stop waits at most five seconds for exit. Failure retains the worker and
// its thread-affine resources; another stop requests cleanup retry before joining.
bool stop(std::string& error);
void set_enabled(bool enabled);
// Drain once per title input update; individual control queries reuse the frame.
MouseFrame frame();
// Sample the foreground client's pointer only while all mouse buttons are up.
bool client_pointer(ClientPointer& pointer) noexcept;
std::string status();

} // namespace controls::raw
