#include <stdint.h>

extern "C" {
__declspec(dllimport) uint32_t __stdcall ProbeValue(uint32_t);
__declspec(dllimport) uint32_t __stdcall ProbeOrdinal(uint32_t);
__declspec(dllimport) double __stdcall ProbeFloat(double, float, double, float, double);
__declspec(dllimport) uint64_t __stdcall ProbeMany(uint64_t, uint64_t, uint64_t, uint64_t, uint64_t, uint64_t);
__declspec(dllimport) extern uint32_t ProbeData;
}

extern "C" __declspec(dllexport) uint32_t __stdcall CallValue(uint32_t input) {
    return ProbeValue(input);
}

extern "C" __declspec(dllexport) uint32_t __stdcall CallOrdinal(uint32_t input) {
    return ProbeOrdinal(input);
}

extern "C" __declspec(dllexport) uint32_t __stdcall CallCachedValue(uint32_t input) {
    static auto cached = &ProbeValue;
    return cached(input);
}

extern "C" __declspec(dllexport) double __stdcall CallFloat(
    double a, float b, double c, float d, double e) {
    return ProbeFloat(a, b, c, d, e);
}

extern "C" __declspec(dllexport) uint64_t __stdcall CallMany(
    uint64_t a, uint64_t b, uint64_t c, uint64_t d, uint64_t e, uint64_t f) {
    return ProbeMany(a, b, c, d, e, f);
}

extern "C" __declspec(dllexport) const uint32_t * __stdcall GetDataAddress() {
    return &ProbeData;
}
