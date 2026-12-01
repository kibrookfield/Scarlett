/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstddef>
#include <cstdint>
#include <limits>
#include <string>
#include <string_view>

namespace controls::control {
constexpr std::size_t command_limit = 16;
constexpr std::size_t response_limit = 64 * 1024;

bool start(std::string& error);
#ifdef NATIVE_INPUT_CONTROL_TEST
int connection_fixtures();
#endif

inline std::wstring pipe_name(std::uint32_t pid) {
    return L"\\\\.\\pipe\\VD.NativeInput." + std::to_wstring(pid);
}

inline bool valid_command(std::string_view command) noexcept {
    return command == "enable" || command == "disable" || command == "status" || command == "shutdown";
}

inline bool parse_pid(std::wstring_view text, std::uint32_t& result) noexcept {
    if (text.empty()) return false;
    std::uint32_t value = 0;
    for (const wchar_t digit : text) {
        if (digit < L'0' || digit > L'9') return false;
        const auto next = static_cast<std::uint32_t>(digit - L'0');
        if (value > ((std::numeric_limits<std::uint32_t>::max)() - next) / 10) return false;
        value = value * 10 + next;
    }
    if (!value) return false;
    result = value;
    return true;
}
}
