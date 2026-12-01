#ifdef NDEBUG
#undef NDEBUG
#endif
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include "MinHook.h"
#include <cassert>
#include <cstdint>
#include <cstring>
#include <iostream>

namespace {
float changed() { return 7.0f; }
}

int main() {
    // Exactly five overwritten bytes, followed by a VEX instruction which
    // MinHook's legacy decoder must not inspect or relocate.
    const uint8_t code[] = {0x90,0x90,0x90,0x90,0x90,0xc5,0xf8,0x57,0xc0,0xc3};
    void* memory = VirtualAlloc(nullptr, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    assert(memory);
    std::memcpy(memory, code, sizeof(code));
    DWORD previous = 0;
    assert(VirtualProtect(memory, 4096, PAGE_EXECUTE_READ, &previous));
    assert(FlushInstructionCache(GetCurrentProcess(), memory, sizeof(code)));
    assert(MH_Initialize() == MH_OK);
    void* original = nullptr;
    assert(MH_CreateHook(memory, reinterpret_cast<void*>(&changed), &original) == MH_OK);
    auto function = reinterpret_cast<float(*)()>(memory);
    auto trampoline = reinterpret_cast<float(*)()>(original);
    assert(trampoline() == 0.0f);
    assert(MH_EnableHook(memory) == MH_OK);
    assert(function() == 7.0f && trampoline() == 0.0f);
    assert(MH_DisableHook(memory) == MH_OK);
    assert(function() == 0.0f);
    assert(MH_RemoveHook(memory) == MH_OK);
    assert(MH_Uninitialize() == MH_OK);
    assert(VirtualFree(memory, 0, MEM_RELEASE));
    std::cout << "native trampoline regression passed\n";
}
