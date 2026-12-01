#include "vd_intercept.h"

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <utility>

namespace {

constexpr uint32_t queue_capacity = 2048;
constexpr uint32_t claim_attempts = 8;
constexpr uint32_t config_frozen = 2;
static_assert(std::atomic<uint64_t>::is_always_lock_free);
static_assert(std::atomic<uint32_t>::is_always_lock_free);

struct Counters {
    std::atomic<uint64_t> total{};
    std::atomic<uint64_t> invalid{};
    std::atomic<uint64_t> dropped{};
    std::array<std::atomic<uint64_t>, VD_INTERCEPT_KIND_COUNT> events{};
    std::array<std::atomic<uint64_t>, VD_INTERCEPT_KIND_COUNT> lengths{};
    std::atomic<uint64_t> admitted{};
    std::atomic<uint64_t> drained{};
    std::atomic<uint64_t> counted_only{};
    std::atomic<uint64_t> dropped_full{};
    std::atomic<uint64_t> dropped_contention{};
    std::atomic<uint64_t> pending{};
    std::atomic<uint64_t> high_water{};
    std::atomic<uint64_t> drain_contention{};
    std::array<std::atomic<uint64_t>, VD_INTERCEPT_KIND_COUNT> dropped_by_kind{};
};

struct Slot {
    std::atomic<uint64_t> sequence;
    VdInterceptEvent event;
};

template<size_t... Index>
constexpr auto initial_slots(std::index_sequence<Index...>) noexcept {
    return std::array<Slot, queue_capacity>{{{Index, {}}...}};
}

constinit Counters counters;
constinit auto queue = initial_slots(std::make_index_sequence<queue_capacity>{});
constinit std::atomic<uint64_t> enqueue_position{};
constinit std::atomic<uint64_t> dequeue_position{};
constinit std::atomic<uint32_t> configuration{VD_MODE_METADATA};

void dropped(uint32_t kind, bool full) noexcept {
    counters.dropped.fetch_add(1, std::memory_order_relaxed);
    (full ? counters.dropped_full : counters.dropped_contention)
        .fetch_add(1, std::memory_order_relaxed);
    counters.dropped_by_kind[kind].fetch_add(1, std::memory_order_relaxed);
}

void notify(const VdInterceptEvent* event, uint32_t last_known_kind) noexcept {
    if (event == nullptr || event->size != sizeof(VdInterceptEvent)
        || event->kind == 0 || event->kind > last_known_kind) {
        counters.invalid.fetch_add(1, std::memory_order_relaxed);
        return;
    }

    // This RMW linearizes configuration against the first valid callback.
    const auto config = configuration.fetch_or(config_frozen, std::memory_order_acq_rel);
    counters.total.fetch_add(1, std::memory_order_relaxed);
    counters.events[event->kind].fetch_add(1, std::memory_order_relaxed);
    counters.lengths[event->kind].fetch_add(event->length, std::memory_order_relaxed);
    if ((config & VD_MODE_COUNTERS_ONLY) != 0) {
        counters.counted_only.fetch_add(1, std::memory_order_relaxed);
        return;
    }

    auto position = enqueue_position.load(std::memory_order_relaxed);
    for (uint32_t attempt = 0; attempt < claim_attempts; ++attempt) {
        auto& slot = queue[position % queue_capacity];
        const auto sequence = slot.sequence.load(std::memory_order_acquire);
        const auto difference = static_cast<int64_t>(sequence - position);
        if (difference == 0) {
            if (!enqueue_position.compare_exchange_strong(position, position + 1,
                    std::memory_order_relaxed)) {
                continue;
            }
            const auto pending = counters.pending.fetch_add(1, std::memory_order_relaxed) + 1;
            auto high = counters.high_water.load(std::memory_order_relaxed);
            // Failed strong CAS observes a strictly higher watermark. There
            // are at most queue_capacity such increases; no callback waits.
            while (high < pending && !counters.high_water.compare_exchange_strong(
                    high, pending, std::memory_order_relaxed)) {}
            counters.admitted.fetch_add(1, std::memory_order_relaxed);
            slot.event = *event;
            // Only a complete scalar copy is made visible to a consumer.
            slot.sequence.store(position + 1, std::memory_order_release);
            return;
        }
        if (difference < 0) {
            dropped(event->kind, true);
            return;
        }
        position = enqueue_position.load(std::memory_order_relaxed);
    }
    dropped(event->kind, false);
}

void VD_CALL notify_event(const VdInterceptEvent* event) noexcept {
    notify(event, VD_DEVICE_CREATE);
}

void VD_CALL notify_event_v2(const VdInterceptEvent* event) noexcept {
    notify(event, VD_GUEST_FENCE_PUBLISH);
}

uint32_t VD_CALL get_stats(VdInterceptStats* out, uint32_t out_size) noexcept {
    if (out == nullptr || out_size < sizeof(VdInterceptStats)) {
        return 0;
    }
    out->size = sizeof(VdInterceptStats);
    out->version = VD_INTERCEPT_VERSION;
    out->total = counters.total.load(std::memory_order_relaxed);
    out->invalid = counters.invalid.load(std::memory_order_relaxed);
    out->dropped = counters.dropped.load(std::memory_order_relaxed);
    for (size_t i = 0; i < VD_INTERCEPT_KIND_COUNT; ++i) {
        out->events[i] = counters.events[i].load(std::memory_order_relaxed);
        out->lengths[i] = counters.lengths[i].load(std::memory_order_relaxed);
    }
    return 1;
}

uint32_t VD_CALL drain(VdInterceptEvent* out, uint32_t capacity) noexcept {
    if (out == nullptr || capacity == 0) {
        return 0;
    }
    uint32_t taken = 0;
    // Each record has bounded claim attempts; no lock spans the output copy.
    while (taken < capacity) {
        auto position = dequeue_position.load(std::memory_order_relaxed);
        bool claimed = false;
        for (uint32_t attempt = 0; attempt < claim_attempts; ++attempt) {
            auto& slot = queue[position % queue_capacity];
            const auto sequence = slot.sequence.load(std::memory_order_acquire);
            const auto difference = static_cast<int64_t>(sequence - (position + 1));
            if (difference == 0) {
                if (!dequeue_position.compare_exchange_strong(position, position + 1,
                        std::memory_order_relaxed)) {
                    continue;
                }
                out[taken++] = slot.event;
                counters.pending.fetch_sub(1, std::memory_order_relaxed);
                counters.drained.fetch_add(1, std::memory_order_relaxed);
                slot.sequence.store(position + queue_capacity, std::memory_order_release);
                claimed = true;
                break;
            }
            if (difference < 0) {
                // Empty or an earlier producer has reserved but not yet
                // published this head. Zero is not a stable-empty proof.
                return taken;
            }
            position = dequeue_position.load(std::memory_order_relaxed);
        }
        if (!claimed) {
            counters.drain_contention.fetch_add(1, std::memory_order_relaxed);
            return taken;
        }
    }
    return taken;
}

uint32_t VD_CALL get_diagnostics(VdInterceptDiagnostics* out, uint32_t out_size) noexcept {
    if (out == nullptr || out_size < sizeof(VdInterceptDiagnostics)) {
        return 0;
    }
    out->size = sizeof(VdInterceptDiagnostics);
    out->version = VD_INTERCEPT_VERSION_2;
    out->mode = configuration.load(std::memory_order_relaxed) & VD_MODE_COUNTERS_ONLY;
    out->capacity = queue_capacity;
    out->instance = reinterpret_cast<uintptr_t>(&counters);
    out->admitted = counters.admitted.load(std::memory_order_relaxed);
    out->drained = counters.drained.load(std::memory_order_relaxed);
    out->counted_only = counters.counted_only.load(std::memory_order_relaxed);
    out->dropped_full = counters.dropped_full.load(std::memory_order_relaxed);
    out->dropped_contention = counters.dropped_contention.load(std::memory_order_relaxed);
    out->pending = counters.pending.load(std::memory_order_relaxed);
    out->high_water = counters.high_water.load(std::memory_order_relaxed);
    out->drain_contention = counters.drain_contention.load(std::memory_order_relaxed);
    for (size_t i = 0; i < VD_INTERCEPT_KIND_COUNT; ++i) {
        out->dropped_by_kind[i] = counters.dropped_by_kind[i].load(std::memory_order_relaxed);
    }
    return 1;
}

uint32_t VD_CALL configure(uint32_t mode) noexcept {
    if (mode != VD_MODE_METADATA && mode != VD_MODE_COUNTERS_ONLY) {
        return 0;
    }
    auto current = configuration.load(std::memory_order_acquire);
    // One bounded attempt is enough: an overlapping configuration or valid
    // notification requires the caller to retain the already selected mode.
    if ((current & config_frozen) != 0) {
        return 0;
    }
    return configuration.compare_exchange_strong(current, mode, std::memory_order_acq_rel) ? 1 : 0;
}

const VdInterceptInterface interface_v1{
    sizeof(VdInterceptInterface), VD_INTERCEPT_VERSION, VD_CAP_OBSERVE_ONLY,
    notify_event, get_stats, drain
};
const VdInterceptInterface2 interface_v2{
    {sizeof(VdInterceptInterface2), VD_INTERCEPT_VERSION_2, VD_CAP_OBSERVE_ONLY,
        notify_event_v2, get_stats, drain},
    get_diagnostics, configure
};

}

extern "C" void VdIntercept_ObserveResident(const VdInterceptEvent* event) noexcept {
    notify(event, VD_GUEST_FENCE_PUBLISH);
}

extern "C" VD_API uint32_t VD_CALL VdIntercept_SupportsEventKind(
    uint32_t interface_version,
    uint32_t kind) noexcept {
    if (kind == 0) return 0;
    if (interface_version == VD_INTERCEPT_VERSION) return kind <= VD_DEVICE_CREATE;
    if (interface_version == VD_INTERCEPT_VERSION_2) return kind <= VD_GUEST_FENCE_PUBLISH;
    return 0;
}

extern "C" VD_API const VdInterceptInterface* VD_CALL VdIntercept_GetInterface(
    uint32_t requested_version,
    uint32_t caller_size) noexcept {
    if (requested_version == VD_INTERCEPT_VERSION && caller_size >= sizeof(VdInterceptInterface)) {
        return &interface_v1;
    }
    if (requested_version == VD_INTERCEPT_VERSION_2 && caller_size >= sizeof(VdInterceptInterface2)) {
        return &interface_v2.base;
    }
    return nullptr;
}
