#ifndef VICTORY_OBSERVER_PROCESSING_H
#define VICTORY_OBSERVER_PROCESSING_H

#include <stdint.h>
#include "victory-plugin-reload.h"

#define VICTORY_OBSERVER_PROCESSING_DLL "vd-observer-processing.dll"
#define VICTORY_OBSERVER_PROCESSING_SYMBOL "ProcessEvents"

/* The process-lived observer retains ingress, its callback table and queue.
 * This borrowed V1 event is exactly 64 bytes on Windows x64. A processor may
 * read events only during the synchronous call; never retain their pointers.
 * Metadata processing grants no memory or renderer authority.
 */
typedef struct VictoryObserverProcessingEventV1 {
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
} VictoryObserverProcessingEventV1;

/* Publish a replacement for DLL/SYMBOL above via the existing pure V1 query.
 * Return zero for successful consumption, any nonzero value for a failed
 * batch. The host never retries that batch. Failed image bytes are quarantined;
 * later batches use the last successful retained selection or resident no-op.
 * No threads, callbacks, queue ownership, capture replacement or pointer escape.
 * Images stay loaded until exit. Host receipts identify the actual selected
 * entry/image SHA256 and a host selection-transition generation; the processor
 * does not supply or claim either identity. Baseline restoration is observable.
 */
typedef int32_t (__stdcall *VictoryObserverProcessEventsV1)(
    const VictoryObserverProcessingEventV1 *events, uint32_t count, uint64_t batch_id);

#ifdef __cplusplus
static_assert(sizeof(VictoryObserverProcessingEventV1) == 64, "event ABI size");
#endif
#endif
