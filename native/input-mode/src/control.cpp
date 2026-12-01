/* SPDX-License-Identifier: GPL-3.0-or-later */
#if defined(NATIVE_INPUT_CONTROL_TEST) && defined(NDEBUG)
#undef NDEBUG
#endif
#include "control.h"
#include "native_input.h"
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <sddl.h>
#include <array>
#include <atomic>
#include <cstring>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <vector>
#ifdef NATIVE_INPUT_CONTROL_TEST
#include <cassert>
#include <cstdio>
#endif

namespace controls::control {
namespace {
constexpr DWORD request_timeout_ms = 5000;
constexpr DWORD cancel_timeout_ms = 1000;
constexpr std::size_t status_limit = response_limit - 64;
struct Handle {
    HANDLE value = nullptr;
    ~Handle() { if (value && value != INVALID_HANDLE_VALUE) CloseHandle(value); }
};
struct LocalMemory {
    void* value = nullptr;
    ~LocalMemory() { if (value) LocalFree(value); }
};
std::string win_error(const char* operation) {
    return std::string(operation) + " (Win32 " + std::to_string(GetLastError()) + ")";
}
struct Server {
    HANDLE pipe = INVALID_HANDLE_VALUE;
    HANDLE event = nullptr;
    HANDLE thread = nullptr;
    OVERLAPPED operation{};
    std::array<char, command_limit> command{};
    std::string response;
    std::atomic<bool> failed{false};
    ~Server() {
        if (thread) CloseHandle(thread);
        if (event) CloseHandle(event);
        if (pipe != INVALID_HANDLE_VALUE) CloseHandle(pipe);
    }
};
std::mutex start_mutex;
Server* resident = nullptr;
enum class Completion { ok, more, disconnected, fatal };
void begin(Server& server) {
    server.operation = {};
    server.operation.hEvent = server.event;
    ResetEvent(server.event);
}
Completion result(Server& server, DWORD& transferred) {
    if (GetOverlappedResult(server.pipe, &server.operation, &transferred, FALSE)) return Completion::ok;
    const auto error = GetLastError();
    if (error == ERROR_MORE_DATA) return Completion::more;
    if (error == ERROR_IO_INCOMPLETE) return Completion::fatal;
    return Completion::disconnected;
}
Completion finish(Server& server, DWORD timeout, DWORD& transferred) {
    const auto waited = WaitForSingleObject(server.event, timeout);
    if (waited == WAIT_OBJECT_0) return result(server, transferred);
    CancelIoEx(server.pipe, &server.operation);
    if (WaitForSingleObject(server.event, cancel_timeout_ms) != WAIT_OBJECT_0) return Completion::fatal;
    if (result(server, transferred) == Completion::fatal) return Completion::fatal;
    return Completion::disconnected;
}
Completion connect(Server& server) {
    begin(server);
    if (ConnectNamedPipe(server.pipe, &server.operation)) return Completion::ok;
    const auto error = GetLastError();
    if (error == ERROR_PIPE_CONNECTED) return Completion::ok;
    // A client may open and close after pipe creation, before this accept.
    // Reset that disconnected instance instead of ending the resident worker.
    if (error == ERROR_NO_DATA) return Completion::disconnected;
    if (error != ERROR_IO_PENDING) return Completion::fatal;
    DWORD unused = 0;
    return finish(server, INFINITE, unused);
}
Completion read(Server& server, DWORD& count) {
    begin(server);
    count = 0;
    if (ReadFile(server.pipe, server.command.data(), static_cast<DWORD>(server.command.size()),
            &count, &server.operation)) return Completion::ok;
    const auto error = GetLastError();
    if (error == ERROR_MORE_DATA) return Completion::more;
    if (error != ERROR_IO_PENDING) return Completion::disconnected;
    return finish(server, request_timeout_ms, count);
}
Completion write(Server& server) {
    begin(server);
    DWORD count = 0;
    if (WriteFile(server.pipe, server.response.data(), static_cast<DWORD>(server.response.size()),
            &count, &server.operation)) return count == server.response.size() ? Completion::ok : Completion::disconnected;
    if (GetLastError() != ERROR_IO_PENDING) return Completion::disconnected;
    const auto completion = finish(server, request_timeout_ms, count);
    return completion == Completion::ok && count != server.response.size() ? Completion::disconnected : completion;
}
std::string response_for(std::string_view command) {
    int32_t code = NATIVE_INPUT_INVALID_SETTING;
    if (command == "status") code = NATIVE_INPUT_OK;
    else if (command == "enable") code = NativeInputSetEnabled(1);
    else if (command == "disable") code = NativeInputSetEnabled(0);
    else if (command == "shutdown") code = NativeInputShutdown();
    std::array<uint8_t, status_limit> status{};
    const auto required = NativeInputGetStatus(status.data(), status.size());
    const auto zero = std::memchr(status.data(), 0, status.size());
    if (!required || required > status.size() || !zero ||
            static_cast<const uint8_t*>(zero) - status.data() != static_cast<ptrdiff_t>(required - 1)) {
        return "VDNI1 " + std::to_string(code) + "\ncontrol_status_error=invalid_or_oversized_status";
    }
    return "VDNI1 " + std::to_string(code) + "\n" +
        std::string(reinterpret_cast<const char*>(status.data()), required - 1);
}
DWORD WINAPI serve(void* argument) noexcept {
    auto& server = *static_cast<Server*>(argument);
    for (;;) {
        const auto connected = connect(server);
        if (connected == Completion::fatal) break;
        if (connected != Completion::ok) {
            DisconnectNamedPipe(server.pipe);
            continue;
        }
        DWORD count = 0;
        const auto received = read(server, count);
        if (received == Completion::fatal) break;
        if (received != Completion::ok) {
            DisconnectNamedPipe(server.pipe);
            continue;
        }
        try { server.response = response_for(std::string_view(server.command.data(), count)); }
        catch (...) {
            try { server.response = "VDNI1 -1001\ncontrol_status_error=worker_exception"; }
            catch (...) { break; }
        }
        const auto sent = write(server);
        if (sent == Completion::fatal) break;
        if (sent == Completion::ok) {
            const auto acknowledged = read(server, count);
            if (acknowledged == Completion::fatal) break;
            // ACK establishes receipt without an unbounded FlushFileBuffers.
            if (acknowledged == Completion::ok && std::string_view(server.command.data(), count) == "ack") {
                DisconnectNamedPipe(server.pipe);
                continue;
            }
        }
        DisconnectNamedPipe(server.pipe);
    }
    // Pending operation storage and handles remain process-owned on failure.
    server.failed.store(true, std::memory_order_release);
    return 0;
}
void create_pipe(Server& server) {
    Handle token;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token.value)) throw std::runtime_error(win_error("OpenProcessToken"));
    DWORD size = 0;
    if (GetTokenInformation(token.value, TokenUser, nullptr, 0, &size) ||
            GetLastError() != ERROR_INSUFFICIENT_BUFFER || !size) {
        throw std::runtime_error(win_error("GetTokenInformation(size)"));
    }
    std::vector<uint8_t> storage(size);
    if (!GetTokenInformation(token.value, TokenUser, storage.data(), size, &size)) {
        throw std::runtime_error(win_error("GetTokenInformation(user)"));
    }
    LPWSTR sid = nullptr;
    if (!ConvertSidToStringSidW(reinterpret_cast<TOKEN_USER*>(storage.data())->User.Sid, &sid)) {
        throw std::runtime_error(win_error("ConvertSidToStringSidW"));
    }
    LocalMemory sid_memory{sid};
    const std::wstring sddl = L"D:P(A;;GA;;;SY)(A;;GA;;;" + std::wstring(sid) + L")";
    PSECURITY_DESCRIPTOR descriptor = nullptr;
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.c_str(), SDDL_REVISION_1, &descriptor, nullptr)) {
        throw std::runtime_error(win_error("ConvertStringSecurityDescriptorToSecurityDescriptorW"));
    }
    LocalMemory descriptor_memory{descriptor};
    SECURITY_ATTRIBUTES security{sizeof(SECURITY_ATTRIBUTES), descriptor, FALSE};
    const auto name = pipe_name(GetCurrentProcessId());
    server.pipe = CreateNamedPipeW(name.c_str(), PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, 1,
        static_cast<DWORD>(response_limit), static_cast<DWORD>(command_limit), request_timeout_ms, &security);
    if (server.pipe == INVALID_HANDLE_VALUE) throw std::runtime_error(win_error("CreateNamedPipeW(native input first instance)"));
    server.event = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!server.event) throw std::runtime_error(win_error("CreateEventW(native input control)"));
}
}

#ifdef NATIVE_INPUT_CONTROL_TEST
int connection_fixtures() {
    const auto name = pipe_name(GetCurrentProcessId());
    const auto open_client = [&name]() {
        return CreateFileW(name.c_str(), GENERIC_READ | GENERIC_WRITE, 0, nullptr, OPEN_EXISTING, 0, nullptr);
    };
    {
        Server server;
        create_pipe(server);
        Handle client{open_client()};
        assert(client.value != INVALID_HANDLE_VALUE);
        assert(CloseHandle(client.value)); client.value = nullptr;
        const auto disconnected = connect(server);
        const auto closed_error = GetLastError();
        std::fprintf(stderr, "closed-before-connect completion=%u error=%lu\n", static_cast<unsigned>(disconnected), closed_error);
        if (closed_error != ERROR_NO_DATA || disconnected != Completion::disconnected) return 1;
        assert(DisconnectNamedPipe(server.pipe));

        // A reset instance needs its next accept armed before a new client.
        begin(server);
        assert(!ConnectNamedPipe(server.pipe, &server.operation) && GetLastError() == ERROR_IO_PENDING);
        client.value = open_client();
        assert(client.value != INVALID_HANDLE_VALUE);
        DWORD transferred = 0;
        assert(finish(server, 1000, transferred) == Completion::ok);
        assert(CloseHandle(client.value)); client.value = nullptr;
        assert(DisconnectNamedPipe(server.pipe));
    }
    {
        Server server;
        create_pipe(server);
        Handle client{open_client()};
        assert(client.value != INVALID_HANDLE_VALUE);
        const auto connected = connect(server);
        const auto connected_error = GetLastError();
        std::fprintf(stderr, "already-connected completion=%u error=%lu\n", static_cast<unsigned>(connected), connected_error);
        assert(connected == Completion::ok && connected_error == ERROR_PIPE_CONNECTED);
        assert(CloseHandle(client.value)); client.value = nullptr;
        assert(DisconnectNamedPipe(server.pipe));
    }
    Server invalid;
    invalid.event = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    assert(invalid.event);
    const auto fatal = connect(invalid);
    const auto fatal_error = GetLastError();
    std::fprintf(stderr, "invalid-handle completion=%u error=%lu\n", static_cast<unsigned>(fatal), fatal_error);
    assert(fatal == Completion::fatal && fatal_error == ERROR_INVALID_HANDLE);
    return 0;
}
#endif

bool start(std::string& error) {
    std::lock_guard<std::mutex> lock(start_mutex);
    if (resident) {
        if (resident->failed.load(std::memory_order_acquire)) {
            error = "native input control worker failed; its endpoint remains process-owned";
            return false;
        }
        error.clear();
        return true;
    }
    try {
        auto candidate = std::make_unique<Server>();
        create_pipe(*candidate);
        candidate->thread = CreateThread(nullptr, 0, serve, candidate.get(), 0, nullptr);
        if (!candidate->thread) throw std::runtime_error(win_error("CreateThread(native input control)"));
        resident = candidate.release();
        error.clear();
        return true;
    } catch (const std::exception& failure) { error = failure.what(); }
    catch (...) { error = "native input control startup failed"; }
    return false;
}
}
