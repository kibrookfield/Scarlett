# MinHook

Source: https://github.com/TsudaKageyu/minhook/tree/v1.3.4

Version: v1.3.4. Only the x64 sources needed for static linkage are included.
See LICENSE.txt for the MinHook and HDE license notices. The license must
accompany binary distributions.

UTF-8 byte order marks were removed and a plus/minus symbol in a comment was
replaced with ASCII +/-.

Local fix: CreateTrampolineFunction stops decoding once the complete detour
overwrite span has been copied. The original decoder inspected one more
instruction before emitting its jump back, rejecting a VEX instruction that
would not be relocated. A synthetic native regression test reproduces the
original MH_ERROR_UNSUPPORTED_FUNCTION result and verifies the patched
trampoline, detour and restored function. VEX instructions inside the actual
overwrite span remain unsupported; no decoder support is invented here.
