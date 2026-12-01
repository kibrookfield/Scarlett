#ifndef VD_INTERCEPT_H
#define VD_INTERCEPT_H

#include <stdint.h>

#if defined(_WIN32)
#define VD_CALL __cdecl
#if defined(VD_INTERCEPT_EXPORTS)
#define VD_API __declspec(dllexport)
#else
#define VD_API __declspec(dllimport)
#endif
#else
#define VD_CALL
#define VD_API
#endif

#if defined(__cplusplus)
#define VD_NOEXCEPT noexcept
extern "C" {
#else
#define VD_NOEXCEPT
#endif

enum { VD_INTERCEPT_VERSION = 1, VD_INTERCEPT_VERSION_2 = 2, VD_INTERCEPT_KIND_COUNT = 32 };
enum { VD_CAP_OBSERVE_ONLY = 1 };
enum { VD_MODE_METADATA = 0, VD_MODE_COUNTERS_ONLY = 1 };

typedef enum VdEventKind {
    VD_RESOURCE_CREATE = 1,
    VD_RESOURCE_DESTROY = 2,
    VD_RESOURCE_MAP = 3,
    VD_RESOURCE_UNMAP = 4,
    VD_CPU_WRITE_BEGIN = 5,
    VD_CPU_WRITE_END = 6,
    VD_PHYSICAL_MAP = 7,
    VD_PHYSICAL_UNMAP = 8,
    VD_QUEUE_EXECUTE = 9,
    VD_QUEUE_SIGNAL = 10,
    VD_QUEUE_WAIT = 11,
    VD_COMMAND_COPY = 12,
    VD_TEXTURE_CONVERT = 13,
    VD_PHYSICAL_WRITE = 14,
    VD_DEVICE_CREATE = 15,
    VD_BACKING_CREATE = 16,
    VD_BACKING_DESTROY = 17,
    VD_HOST_SUBMIT = 18,
    VD_HOST_COMPLETE = 19,
    VD_PHASE = 20,
    VD_GUEST_FENCE_PUBLISH = 21
} VdEventKind;

typedef enum VdEventFlags {
    VD_FLAG_BEGIN = 1,
    VD_FLAG_END = 2,
    VD_FLAG_WRITE = 4,
    VD_FLAG_READ = 8,
    VD_FLAG_PARTIAL = 16,
    VD_FLAG_FAILED = 32,
    VD_FLAG_LOGICAL = 64,
    VD_FLAG_REVOKE = 128,
    VD_FLAG_COPY_SITE = 256
} VdEventFlags;

typedef struct VdInterceptEvent {
    uint32_t size;
    uint32_t kind;
    uint64_t object;
    uint64_t address;
    uint64_t length;
    uint64_t arg0;
    uint64_t arg1;
    uint64_t context;
    int32_t status;
    uint32_t flags;
} VdInterceptEvent;

typedef struct VdInterceptStats {
    uint32_t size;
    uint32_t version;
    uint64_t total;
    uint64_t invalid;
    uint64_t dropped;
    uint64_t events[VD_INTERCEPT_KIND_COUNT];
    uint64_t lengths[VD_INTERCEPT_KIND_COUNT];
} VdInterceptStats;

typedef void (VD_CALL *VdNotifyEvent)(const VdInterceptEvent* event) VD_NOEXCEPT;
typedef uint32_t (VD_CALL *VdGetStats)(VdInterceptStats* out, uint32_t out_size) VD_NOEXCEPT;
typedef uint32_t (VD_CALL *VdDrain)(VdInterceptEvent* out, uint32_t capacity) VD_NOEXCEPT;

typedef struct VdInterceptInterface {
    uint32_t size;
    uint32_t version;
    uint64_t capabilities;
    VdNotifyEvent notify_event;
    VdGetStats get_stats;
    VdDrain drain;
} VdInterceptInterface;

/* Individually atomic observations, not a transactional snapshot. The instance
 * is an opaque process-lived module identity, never a dereferenceable pointer. */
typedef struct VdInterceptDiagnostics {
    uint32_t size;
    uint32_t version;
    uint32_t mode;
    uint32_t capacity;
    uint64_t instance;
    uint64_t admitted;
    uint64_t drained;
    uint64_t counted_only;
    uint64_t dropped_full;
    uint64_t dropped_contention;
    uint64_t pending;
    uint64_t high_water;
    uint64_t drain_contention;
    uint64_t dropped_by_kind[VD_INTERCEPT_KIND_COUNT];
} VdInterceptDiagnostics;

typedef uint32_t (VD_CALL *VdGetDiagnostics)(
    VdInterceptDiagnostics* out, uint32_t out_size) VD_NOEXCEPT;
/* Configuration succeeds only before the first valid notification. */
typedef uint32_t (VD_CALL *VdConfigure)(uint32_t mode) VD_NOEXCEPT;

typedef struct VdInterceptInterface2 {
    VdInterceptInterface base;
    VdGetDiagnostics get_diagnostics;
    VdConfigure configure;
} VdInterceptInterface2;

VD_API const VdInterceptInterface* VD_CALL VdIntercept_GetInterface(
    uint32_t requested_version,
    uint32_t caller_size) VD_NOEXCEPT;

VD_API uint32_t VD_CALL VdIntercept_SupportsEventKind(
    uint32_t interface_version,
    uint32_t kind) VD_NOEXCEPT;

#if defined(__cplusplus)
}
static_assert(sizeof(VdInterceptEvent) == 64);
static_assert(sizeof(VdInterceptStats) == 544);
static_assert(sizeof(void*) != 8 || sizeof(VdInterceptInterface) == 40);
static_assert(sizeof(VdInterceptDiagnostics) == 344);
static_assert(sizeof(void*) != 8 || sizeof(VdInterceptInterface2) == 56);
#endif

#endif
