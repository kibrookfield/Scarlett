#ifndef VD_COPY_HOOK_H
#define VD_COPY_HOOK_H

#include "vd_intercept.h"

enum VdCopyHookStatus {
    VD_COPY_INSTALLED = 1,
    VD_COPY_ALREADY_INSTALLED = 2,
    VD_COPY_ARGUMENT = -1,
    VD_COPY_FILE = -2,
    VD_COPY_HASH = -3,
    VD_COPY_IMAGE = -4,
    VD_COPY_BYTES = -5,
    VD_COPY_CPU = -6,
    VD_COPY_ALLOCATE = -7,
    VD_COPY_SEAL = -8,
    VD_COPY_PROTECT = -9,
    VD_COPY_CACHE = -10,
    VD_COPY_CONFLICT = -11,
    VD_COPY_ROLLBACK = -12,
    VD_COPY_STATE_SIZE = -13,
    VD_COPY_CLOCK = -14
};

#if defined(__cplusplus)
extern "C" {
#endif

/* Explicit pre-title call only: the image is mapped, but no title code or
 * threads may have run. No live install, removal, unload or game-file write.
 * The caller retains the observer DLL until process exit after success.
 * The path is an absolute, terminated UTF-16 path to the actual title file. */
VD_API int32_t VD_CALL VdIntercept_InstallCopyHook(
    void* image_base, uint64_t image_extent,
    const uint16_t* absolute_image_path) VD_NOEXCEPT;

/* Same pre-title/lifetime contract. Both P1/P2 helper calls must install.
 * Any negative return requires aborting startup: an installed prefix may
 * remain resident after a later site fails. No retry or uninstall is offered. */
VD_API int32_t VD_CALL VdIntercept_InstallRingHooks(
    void* image_base, uint64_t image_extent,
    const uint16_t* absolute_image_path) VD_NOEXCEPT;

VD_API int32_t VD_CALL VdIntercept_InstallPhaseHooks(
    void* image_base, uint64_t image_extent,
    const uint16_t* absolute_image_path) VD_NOEXCEPT;

#if defined(VD_COPY_HOOK_TESTING)
typedef struct VdCopyHookTestSpec {
    uint32_t site_rva;
    uint32_t target_rva;
    uint8_t expected[5];
    uint8_t sha256[32];
    uint32_t role;
} VdCopyHookTestSpec;
int32_t VD_CALL VdCopyHook_TestInstall(void* image_base, uint64_t image_extent,
    const uint16_t* absolute_image_path, const VdCopyHookTestSpec* spec) VD_NOEXCEPT;
void VD_CALL VdCopyHook_TestFailure(uint32_t stage) VD_NOEXCEPT;
int32_t VD_CALL VdCopyHook_TestInstallRingHooks(void* image_base, uint64_t image_extent,
    const uint16_t* absolute_image_path, const VdCopyHookTestSpec* two_specs) VD_NOEXCEPT;
#endif

#if defined(__cplusplus)
}
#endif
#endif
