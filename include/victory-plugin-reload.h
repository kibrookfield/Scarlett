#ifndef VICTORY_PLUGIN_RELOAD_H
#define VICTORY_PLUGIN_RELOAD_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Windows x64 only. Export from NAME.reload.dll or NAME.reload.asi.
 * Set VICTORY_PLUGIN_RELOAD=1 before launch. Strings/tables must be static
 * storage inside the payload image. The host copies and validates them.
 */
typedef struct VictoryOverrideV1 {
    const char *dll;
    const char *symbol;
    void *replacement;
} VictoryOverrideV1;

typedef struct VictoryReloadHostV1 {
    uint32_t size;
    uint32_t version;
    /* Returns the raw baseline function, never a dispatch gate. NULL means
     * unknown/unsupported. DLL matching ignores case; symbols are exact.
     */
    void *(__stdcall *resolve_original)(const char *dll, const char *symbol);
} VictoryReloadHostV1;

typedef struct VictoryReloadPluginV1 {
    uint32_t size;
    uint32_t version;
    size_t override_count;
    const VictoryOverrideV1 *overrides;
} VictoryReloadPluginV1;

/* The host table and its callbacks remain valid for process lifetime; a
 * payload may retain the host pointer for later override calls. The result
 * pointer is borrowed only for the query call and must not be retained.
 * Query must validate host size/version and set result size/version to the
 * exact V1 structure. Returns zero on success. At most 4096 overrides;
 * each nonempty UTF-8 DLL/symbol string must include NUL within 256 bytes.
 * The descriptor replaces this source file's complete previous override
 * set. Omitted overrides return to the baseline; duplicates/conflicts and
 * data exports are rejected without changing the active routing table.
 *
 * This is an API-only protocol, not a general ASI reinitialization scheme.
 * DllMain, TLS callbacks, static initializers and query must have no external
 * side effects. Query may initialize this generation's private state only.
 * No threads, hooks, callbacks, TLS destructors or function pointers may
 * escape through another registration mechanism. Overrides must match the
 * exact baseline ABI and must not throw/unwind across the C boundary.
 * State/objects returned to the title must remain baseline compatible:
 * allocation/free pairs and handles must use baseline ownership. No state
 * migration or object/vtable replacement is provided. Nested API calls may
 * observe different generations. All images and routing tables are retained
 * until process exit, including rejected images. Reload cannot undo native
 * initialization side effects or repair calls already made by an override.
 */
__declspec(dllexport) int32_t __stdcall VictoryPluginQueryV1(
    const VictoryReloadHostV1 *host, VictoryReloadPluginV1 *result);

#ifdef __cplusplus
}
#endif
#endif
