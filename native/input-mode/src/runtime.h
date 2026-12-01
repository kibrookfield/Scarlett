// SPDX-License-Identifier: GPL-3.0-or-later
#pragma once

#include "settings.h"
#include <cstdint>
#include <memory>

namespace controls {
struct Snapshot {
    Settings settings;
    uint64_t generation = 0;
};

std::shared_ptr<const Snapshot> current_settings();

class InputCallbackScope {
public:
    InputCallbackScope() noexcept;
    ~InputCallbackScope() noexcept;
    InputCallbackScope(const InputCallbackScope&) = delete;
    InputCallbackScope& operator=(const InputCallbackScope&) = delete;
};

bool in_input_callback() noexcept;
}
