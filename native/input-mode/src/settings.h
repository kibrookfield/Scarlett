// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once

#include <cmath>
#include <string>

namespace controls {
struct InputSettings {
    bool native_mouse = true;
    bool automatic_source = true;
    bool keyboard_mouse_bindings = false;
    bool keyboard_mouse_aliases = true;
    float sensitivity = 1.0f;
    bool invert_y = false;
};

struct Settings {
    bool enabled = false;
    InputSettings input;
};

inline bool validate_settings(const Settings& settings, std::string& error) {
    if (!settings.input.native_mouse) {
        error = "native input infrastructure must remain prepared";
        return false;
    }
    if (!std::isfinite(settings.input.sensitivity) || settings.input.sensitivity < 0.01f
        || settings.input.sensitivity > 100.0f) {
        error = "sensitivity must be finite and in 0.01..100";
        return false;
    }
    error.clear();
    return true;
}
}
