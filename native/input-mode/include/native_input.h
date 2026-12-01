/* SPDX-License-Identifier: GPL-3.0-or-later */
#ifndef VICTORY_NATIVE_INPUT_H
#define VICTORY_NATIVE_INPUT_H

#include <stddef.h>
#include <stdint.h>
#include <wchar.h>

#ifdef NATIVE_INPUT_EXPORTS
#define NATIVE_INPUT_API __declspec(dllexport)
#else
#define NATIVE_INPUT_API
#endif

#ifdef __cplusplus
extern "C" {
#endif

typedef struct VictoryControlsContext {
    uint32_t size;
    uint32_t version;
    void* game_base;
    size_t game_size;
    uint8_t original_hash[32];
    const wchar_t* ini_path;
} VictoryControlsContext;

enum NativeInputResult {
    NATIVE_INPUT_OK = 0,
    NATIVE_INPUT_PENDING = 1,
    NATIVE_INPUT_INVALID_CONTEXT = -1,
    NATIVE_INPUT_UNSUPPORTED_IMAGE = -2,
    NATIVE_INPUT_INVALID_SETTING = -3,
    NATIVE_INPUT_HOOK_FAILURE = -4,
    NATIVE_INPUT_NOT_READY = -5,
    NATIVE_INPUT_RAW_FAILURE = -6,
    NATIVE_INPUT_DRAIN_PENDING = -7,
    NATIVE_INPUT_ALREADY_INITIALIZED = -8,
    NATIVE_INPUT_CONTROL_FAILURE = -9
};

/* Call outside DllMain, after imports are bound and before title initialization.
 * Version 1 has no INI parser: ini_path must be NULL. The initial policy is off.
 * Success also starts the local control endpoint; failure keeps policy disabled.
 */
NATIVE_INPUT_API int32_t VictoryControlsInitialize(const VictoryControlsContext* context);
NATIVE_INPUT_API size_t VictoryControlsGetStatus(uint8_t* output, size_t capacity);

/* Only 0 and 1 are accepted. Disable can return PENDING until the game thread
 * drains owned input. Re-enable is refused while that drain is pending.
 */
NATIVE_INPUT_API int32_t NativeInputSetEnabled(int32_t enabled);
NATIVE_INPUT_API size_t NativeInputGetStatus(uint8_t* output, size_t capacity);

/* Terminal shutdown request. Poll from an operator thread until OK. It does not
 * remove hooks, unload code, or claim that the game consumed release events.
 */
NATIVE_INPUT_API int32_t NativeInputShutdown(void);

#ifdef __cplusplus
}
#endif
#endif
