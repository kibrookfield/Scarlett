/* SPDX-License-Identifier: GPL-3.0-or-later */
#if defined(NATIVE_INPUT_CONTROL_TEST) && defined(NDEBUG)
#undef NDEBUG
#endif
#include "control.h"
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <algorithm>
#include <array>
#include <charconv>
#include <cstdio>
#include <cstring>
#include <memory>
#include <stdexcept>
#include <string>
#include <string_view>
#ifdef NATIVE_INPUT_CONTROL_TEST
#include "native_input.h"
#include <aclapi.h>
#include <atomic>
#include <cassert>
#include <vector>
#endif

namespace {
using controls::control::response_limit;
constexpr DWORD rpc_timeout_ms = 10000;
constexpr DWORD cancel_timeout_ms = 1000;
struct Response {
    int32_t result = 0;
    ULONG server_pid = 0;
    std::string status;
    std::string warning;
};
std::string win_error(const char* operation, DWORD code = GetLastError()) {
    return std::string(operation) + " (Win32 " + std::to_string(code) + ")";
}
struct Client {
    HANDLE pipe = INVALID_HANDLE_VALUE;
    HANDLE event = nullptr;
    OVERLAPPED operation{};
    std::array<char, response_limit> bytes{};
    bool unsafe_pending = false;
    ~Client() {
        if (event) CloseHandle(event);
        if (pipe != INVALID_HANDLE_VALUE) CloseHandle(pipe);
    }
};
struct CompletedOnly {
    void operator()(Client* client) const noexcept {
        // Uncompleted I/O retains its buffer, OVERLAPPED and handles to process exit.
        if (client && !client->unsafe_pending) delete client;
    }
};
DWORD remaining(ULONGLONG deadline) {
    const auto now = GetTickCount64();
    return now >= deadline ? 0 : static_cast<DWORD>(deadline - now);
}
void begin(Client& client) {
    client.operation = {};
    client.operation.hEvent = client.event;
    ResetEvent(client.event);
}
bool complete(Client& client, BOOL immediate, DWORD initial_error, DWORD& transferred,
        ULONGLONG deadline, std::string& error) {
    if (immediate) return true;
    if (initial_error != ERROR_IO_PENDING) {
        error = win_error("control pipe I/O", initial_error);
        return false;
    }
    if (WaitForSingleObject(client.event, remaining(deadline)) == WAIT_OBJECT_0) {
        if (GetOverlappedResult(client.pipe, &client.operation, &transferred, FALSE)) return true;
        const auto failure = GetLastError();
        client.unsafe_pending = failure == ERROR_IO_INCOMPLETE;
        error = win_error("control pipe completion", failure);
        return false;
    }
    CancelIoEx(client.pipe, &client.operation);
    if (WaitForSingleObject(client.event, cancel_timeout_ms) != WAIT_OBJECT_0) {
        client.unsafe_pending = true;
    } else if (!GetOverlappedResult(client.pipe, &client.operation, &transferred, FALSE)
            && GetLastError() == ERROR_IO_INCOMPLETE) {
        client.unsafe_pending = true;
    }
    error = "control RPC timed out; query status before retrying a command whose outcome is unknown";
    return false;
}
bool send(Client& client, std::string_view data, ULONGLONG deadline, std::string& error) {
    if (data.size() > client.bytes.size()) { error = "control request exceeds client bound"; return false; }
    std::memcpy(client.bytes.data(), data.data(), data.size());
    begin(client);
    DWORD transferred = 0;
    const BOOL immediate = WriteFile(client.pipe, client.bytes.data(), static_cast<DWORD>(data.size()),
        &transferred, &client.operation);
    const auto failure = immediate ? ERROR_SUCCESS : GetLastError();
    if (!complete(client, immediate, failure, transferred, deadline, error)) return false;
    if (transferred != data.size()) { error = "control request was not written completely"; return false; }
    return true;
}
bool parse_response(std::string_view message, Response& response) {
    constexpr std::string_view prefix = "VDNI1 ";
    if (message.substr(0, prefix.size()) != prefix || message.find('\0') != std::string_view::npos) return false;
    const auto separator = message.find('\n', prefix.size());
    if (separator == std::string_view::npos || separator == prefix.size()) return false;
    const auto number = message.substr(prefix.size(), separator - prefix.size());
    int32_t result = 0;
    const auto parsed = std::from_chars(number.data(), number.data() + number.size(), result);
    if (parsed.ec != std::errc{} || parsed.ptr != number.data() + number.size()) return false;
    response.result = result;
    response.status.assign(message.substr(separator + 1));
    return true;
}
bool exchange(std::uint32_t pipe_pid, std::uint32_t expected_pid, std::string_view command,
        Response& response, std::string& error, DWORD timeout = rpc_timeout_ms) {
    std::unique_ptr<Client, CompletedOnly> client(new Client);
    const auto deadline = GetTickCount64() + timeout;
    const auto name = controls::control::pipe_name(pipe_pid);
    const DWORD flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    client->pipe = CreateFileW(name.c_str(), GENERIC_READ | GENERIC_WRITE, 0, nullptr, OPEN_EXISTING, flags, nullptr);
    if (client->pipe == INVALID_HANDLE_VALUE && GetLastError() == ERROR_PIPE_BUSY) {
        if (!WaitNamedPipeW(name.c_str(), remaining(deadline))) { error = win_error("WaitNamedPipeW"); return false; }
        client->pipe = CreateFileW(name.c_str(), GENERIC_READ | GENERIC_WRITE, 0, nullptr, OPEN_EXISTING, flags, nullptr);
    }
    if (client->pipe == INVALID_HANDLE_VALUE) { error = win_error("CreateFileW(control pipe)"); return false; }
    if (!GetNamedPipeServerProcessId(client->pipe, &response.server_pid)) {
        error = win_error("GetNamedPipeServerProcessId"); return false;
    }
    if (response.server_pid != expected_pid) {
        error = "control server PID mismatch; no command was sent"; return false;
    }
    DWORD mode = PIPE_READMODE_MESSAGE;
    if (!SetNamedPipeHandleState(client->pipe, &mode, nullptr, nullptr)) {
        error = win_error("SetNamedPipeHandleState"); return false;
    }
    client->event = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    if (!client->event) { error = win_error("CreateEventW(control client)"); return false; }
    if (!send(*client, command, deadline, error)) return false;
    begin(*client);
    DWORD transferred = 0;
    const BOOL immediate = ReadFile(client->pipe, client->bytes.data(), static_cast<DWORD>(client->bytes.size()),
        &transferred, &client->operation);
    const auto failure = immediate ? ERROR_SUCCESS : GetLastError();
    if (!complete(*client, immediate, failure, transferred, deadline, error)) return false;
    if (!parse_response(std::string_view(client->bytes.data(), transferred), response)) {
        error = "invalid or oversized control response"; return false;
    }
    std::string acknowledgement_error;
    if (!send(*client, "ack", deadline, acknowledgement_error)) {
        response.warning = "response received, but ACK failed: " + acknowledgement_error;
    }
    error.clear();
    return true;
}

#ifdef NATIVE_INPUT_CONTROL_TEST
std::atomic<bool> mock_enabled{false};
std::atomic<unsigned> mock_sets{0}, mock_shutdowns{0};
HANDLE mock_block = nullptr, mock_release = nullptr;
bool parse_handle(std::wstring_view text, HANDLE& handle) {
    if (text.empty()) return false;
    std::uint64_t value = 0;
    for (const wchar_t digit : text) {
        if (digit < L'0' || digit > L'9') return false;
        const auto next = static_cast<std::uint64_t>(digit - L'0');
        if (value > ((std::numeric_limits<std::uint64_t>::max)() - next) / 10) return false;
        value = value * 10 + next;
    }
    if (!value || value > (std::numeric_limits<std::uintptr_t>::max)()) return false;
    handle = reinterpret_cast<HANDLE>(static_cast<std::uintptr_t>(value));
    return true;
}
std::wstring handle_text(HANDLE handle) {
    return std::to_wstring(reinterpret_cast<std::uintptr_t>(handle));
}
void check_acl(std::uint32_t pid) {
    const auto name = controls::control::pipe_name(pid);
    HANDLE pipe = CreateFileW(name.c_str(), GENERIC_READ | READ_CONTROL, 0, nullptr, OPEN_EXISTING, 0, nullptr);
    if (pipe == INVALID_HANDLE_VALUE) std::fprintf(stderr, "ACL probe failed: %lu\n", GetLastError());
    assert(pipe != INVALID_HANDLE_VALUE);
    PACL acl = nullptr;
    PSECURITY_DESCRIPTOR descriptor = nullptr;
    assert(GetSecurityInfo(pipe, SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION, nullptr, nullptr,
        &acl, nullptr, &descriptor) == ERROR_SUCCESS);
    SECURITY_DESCRIPTOR_CONTROL bits = 0;
    DWORD revision = 0;
    assert(GetSecurityDescriptorControl(descriptor, &bits, &revision) && (bits & SE_DACL_PROTECTED));
    HANDLE token = nullptr;
    assert(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token));
    DWORD size = 0;
    GetTokenInformation(token, TokenUser, nullptr, 0, &size);
    std::vector<uint8_t> data(size);
    assert(GetTokenInformation(token, TokenUser, data.data(), size, &size));
    const auto user = reinterpret_cast<TOKEN_USER*>(data.data())->User.Sid;
    assert(acl && acl->AceCount == 2);
    for (DWORD index = 0; index < acl->AceCount; ++index) {
        void* raw = nullptr;
        assert(GetAce(acl, index, &raw));
        auto* ace = static_cast<ACCESS_ALLOWED_ACE*>(raw);
        assert(ace->Header.AceType == ACCESS_ALLOWED_ACE_TYPE);
        auto* sid = &ace->SidStart;
        assert(EqualSid(sid, user) || IsWellKnownSid(sid, WinLocalSystemSid));
    }
    CloseHandle(token);
    LocalFree(descriptor);
    CloseHandle(pipe);
}
int self_test() {
    assert(controls::control::connection_fixtures() == 0);
    std::uint32_t pid = 0;
    assert(!controls::control::parse_pid(L"", pid));
    assert(!controls::control::parse_pid(L"0", pid));
    assert(!controls::control::parse_pid(L"-1", pid));
    assert(!controls::control::parse_pid(L"4294967296", pid));
    assert(!controls::control::parse_pid(L"12x", pid));
    assert(controls::control::parse_pid(L"123", pid) && pid == 123);
    Response parsed;
    assert(parse_response("VDNI1 1\nfull status", parsed) && parsed.result == 1 && parsed.status == "full status");
    assert(!parse_response("VDNI1 999999999999999\nbad", parsed));
    assert(!parse_response("VDNI2 0\nbad", parsed));
    SECURITY_ATTRIBUTES attributes{sizeof(SECURITY_ATTRIBUTES), nullptr, TRUE};
    HANDLE ready = CreateEventW(&attributes, TRUE, FALSE, nullptr);
    HANDLE stop = CreateEventW(&attributes, TRUE, FALSE, nullptr);
    HANDLE block = CreateEventW(&attributes, TRUE, FALSE, nullptr);
    HANDLE release = CreateEventW(&attributes, TRUE, FALSE, nullptr);
    assert(ready && stop && block && release);
    wchar_t executable[32768]{};
    assert(GetModuleFileNameW(nullptr, executable, 32768));
    std::wstring command = L"\"" + std::wstring(executable) + L"\" --fixture-server " + handle_text(ready) +
        L" " + handle_text(stop) + L" " + handle_text(block) + L" " + handle_text(release);
    STARTUPINFOW startup{};
    startup.cb = sizeof(startup);
    PROCESS_INFORMATION child{};
    assert(CreateProcessW(executable, command.data(), nullptr, nullptr, TRUE, CREATE_NO_WINDOW, nullptr, nullptr, &startup, &child));
    const HANDLE waits[]{ready, child.hProcess};
    assert(WaitForMultipleObjects(2, waits, FALSE, 5000) == WAIT_OBJECT_0);
    std::printf("fixture_server_pid=%lu\n", child.dwProcessId);
    check_acl(child.dwProcessId);
    const auto name = controls::control::pipe_name(child.dwProcessId);
    HANDLE conflicting = CreateNamedPipeW(name.c_str(), PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
        PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE, 1, 128, 128, 1000, nullptr);
    const auto conflict_error = GetLastError();
    std::fprintf(stderr, "first-instance probe: handle=%p error=%lu\n", conflicting, conflict_error);
    assert(conflicting == INVALID_HANDLE_VALUE && (conflict_error == ERROR_ACCESS_DENIED || conflict_error == ERROR_PIPE_BUSY));
    Response response;
    std::string error;
    assert(!exchange(child.dwProcessId, GetCurrentProcessId(), "enable", response, error));
    assert(error.find("PID mismatch") != std::string::npos);
    assert(exchange(child.dwProcessId, child.dwProcessId, "status", response, error));
    assert(response.result == 0 && response.status.find("enabled=0 sets=0") != std::string::npos);
    assert(exchange(child.dwProcessId, child.dwProcessId, "enable", response, error));
    assert(response.result == 0 && response.status.find("enabled=1 sets=1") != std::string::npos);
    assert(exchange(child.dwProcessId, child.dwProcessId, "disable", response, error));
    assert(response.result == 0 && response.status.find("enabled=0 sets=2") != std::string::npos);
    for (const std::string invalid : {std::string("bogus"), std::string("enable\0extra", 12), std::string(1, '\xFF')}) {
        assert(exchange(child.dwProcessId, child.dwProcessId, invalid, response, error));
        assert(response.result == -3 && response.status.find("sets=2") != std::string::npos);
    }
    assert(!exchange(child.dwProcessId, child.dwProcessId, std::string(controls::control::command_limit + 1, 'x'), response, error));
    assert(SetEvent(block));
    const auto started = GetTickCount64();
    assert(!exchange(child.dwProcessId, child.dwProcessId, "status", response, error, 50));
    assert(GetTickCount64() - started < 2000 && error.find("timed out") != std::string::npos);
    assert(ResetEvent(block) && SetEvent(release));
    assert(exchange(child.dwProcessId, child.dwProcessId, "status", response, error));
    assert(response.result == 0 && response.status.find("sets=2") != std::string::npos);
    assert(exchange(child.dwProcessId, child.dwProcessId, "shutdown", response, error));
    assert(response.result == 1 && response.status.find("shutdowns=1") != std::string::npos);
    assert(exchange(child.dwProcessId, child.dwProcessId, "status", response, error) && response.result == 0);
    assert(exchange(child.dwProcessId, child.dwProcessId, "shutdown", response, error));
    assert(response.result == 0 && response.status.find("shutdowns=2") != std::string::npos);
    assert(exchange(child.dwProcessId, child.dwProcessId, "enable", response, error) && response.result == -5);
    assert(SetEvent(stop));
    assert(WaitForSingleObject(child.hProcess, 5000) == WAIT_OBJECT_0);
    DWORD exit_code = 1;
    assert(GetExitCodeProcess(child.hProcess, &exit_code) && exit_code == 0);
    for (const HANDLE handle : {ready, stop, block, release, child.hThread, child.hProcess}) CloseHandle(handle);
    std::puts("control fixture: bounds, ACL, first-instance, PID, state, pending, timeout passed");
    return 0;
}
#endif
}

#ifdef NATIVE_INPUT_CONTROL_TEST
extern "C" int32_t NativeInputSetEnabled(int32_t enabled) {
    if (mock_shutdowns.load() >= 2) return NATIVE_INPUT_NOT_READY;
    mock_enabled.store(enabled != 0);
    mock_sets.fetch_add(1);
    return NATIVE_INPUT_OK;
}
extern "C" int32_t NativeInputShutdown() {
    mock_enabled.store(false);
    return mock_shutdowns.fetch_add(1) == 0 ? NATIVE_INPUT_PENDING : NATIVE_INPUT_OK;
}
extern "C" size_t NativeInputGetStatus(uint8_t* output, size_t capacity) {
    if (mock_block && WaitForSingleObject(mock_block, 0) == WAIT_OBJECT_0) WaitForSingleObject(mock_release, 5000);
    const auto text = "mock enabled=" + std::to_string(mock_enabled.load() ? 1 : 0) +
        " sets=" + std::to_string(mock_sets.load()) + " shutdowns=" + std::to_string(mock_shutdowns.load());
    if (output && capacity) {
        const auto size = (std::min)(text.size(), capacity - 1);
        std::memcpy(output, text.data(), size);
        output[size] = 0;
    }
    return text.size() + 1;
}
#endif

int wmain(int argc, wchar_t** argv) {
    try {
#ifdef NATIVE_INPUT_CONTROL_TEST
        if (argc == 2 && std::wstring_view(argv[1]) == L"--connection-fixtures") return controls::control::connection_fixtures();
        if (argc == 2 && std::wstring_view(argv[1]) == L"--self-test") return self_test();
        if (argc == 6 && std::wstring_view(argv[1]) == L"--fixture-server") {
            HANDLE ready = nullptr, stop = nullptr;
            if (!parse_handle(argv[2], ready) || !parse_handle(argv[3], stop) ||
                    !parse_handle(argv[4], mock_block) || !parse_handle(argv[5], mock_release)) return 64;
            std::string error;
            if (!controls::control::start(error)) { std::fprintf(stderr, "%s\n", error.c_str()); return 2; }
            if (!SetEvent(ready) || WaitForSingleObject(stop, 30000) != WAIT_OBJECT_0) return 2;
            return 0;
        }
#endif
        std::uint32_t pid = 0;
        if (argc != 3 || !controls::control::parse_pid(argv[1], pid)) {
            std::fputs("usage: native_input_ctl.exe <pid> enable|disable|status|shutdown\n", stderr);
            return 64;
        }
        std::string command;
        for (const wchar_t character : std::wstring_view(argv[2])) {
            if (character > 127) return 64;
            command.push_back(static_cast<char>(character));
        }
        if (!controls::control::valid_command(command)) { std::fputs("invalid control command\n", stderr); return 64; }
        Response response;
        std::string error;
        if (!exchange(pid, pid, command, response, error)) { std::fprintf(stderr, "%s\n", error.c_str()); return 2; }
        std::printf("server_pid=%lu\nresult=%d\n", response.server_pid, response.result);
        std::fwrite(response.status.data(), 1, response.status.size(), stdout);
        std::fputc('\n', stdout);
        if (!response.warning.empty()) std::fprintf(stderr, "%s\n", response.warning.c_str());
        if (response.status.find("control_status_error=") == 0) return 2;
        return response.result;
    } catch (const std::exception& error) { std::fprintf(stderr, "control client failed: %s\n", error.what()); return 2; }
    catch (...) { std::fputs("control client failed\n", stderr); return 2; }
}
