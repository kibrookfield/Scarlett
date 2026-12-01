#include "vd_intercept.h"

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <numeric>
#include <thread>
#include <vector>

namespace {

[[noreturn]] void fail(const char* expression, int line) {
    std::fprintf(stderr, "FAIL line %d: %s\n", line, expression);
    std::abort();
}

#define CHECK(expression) do { if (!(expression)) fail(#expression, __LINE__); } while (false)

const VdInterceptInterface* api = nullptr;
const VdInterceptInterface2* api2 = nullptr;

VdInterceptDiagnostics diagnostics() {
    VdInterceptDiagnostics value{};
    CHECK(api2->get_diagnostics(&value, sizeof(value)) == 1);
    CHECK(value.size == sizeof(value));
    CHECK(value.version == VD_INTERCEPT_VERSION_2);
    CHECK(value.capacity == 2048);
    CHECK(value.instance != 0);
    return value;
}

void conservation() {
    const auto s = [] {
        VdInterceptStats value{};
        CHECK(api->get_stats(&value, sizeof(value)) == 1);
        return value;
    }();
    const auto d = diagnostics();
    CHECK(s.total == d.admitted + d.counted_only + d.dropped_full + d.dropped_contention);
    CHECK(s.dropped == d.dropped_full + d.dropped_contention);
    CHECK(d.admitted == d.drained + d.pending);
    CHECK(std::accumulate(std::begin(d.dropped_by_kind), std::end(d.dropped_by_kind),
        uint64_t{0}) == s.dropped);
    CHECK(d.pending <= d.capacity);
    CHECK(d.high_water <= d.capacity);
}

VdInterceptStats stats() {
    VdInterceptStats value{};
    CHECK(api->get_stats(&value, sizeof(value)) == 1);
    CHECK(value.size == sizeof(value));
    CHECK(value.version == VD_INTERCEPT_VERSION);
    return value;
}

VdInterceptEvent event(uint32_t kind, uint64_t sequence = 0) {
    return VdInterceptEvent{
        sizeof(VdInterceptEvent), kind, 0x1234, 0x5678, 16,
        sequence, sequence ^ 0xA5A5A5A5, 0xCAFEBABE, -17,
        VD_FLAG_END | VD_FLAG_WRITE
    };
}

void negotiation_and_invalid() {
    CHECK(VdIntercept_GetInterface(0, sizeof(VdInterceptInterface)) == nullptr);
    CHECK(VdIntercept_GetInterface(2, sizeof(VdInterceptInterface)) == nullptr);
    CHECK(VdIntercept_GetInterface(3, sizeof(VdInterceptInterface2)) == nullptr);
    CHECK(VdIntercept_GetInterface(2, sizeof(VdInterceptInterface2) - 1) == nullptr);
    CHECK(VdIntercept_GetInterface(1, sizeof(VdInterceptInterface) - 1) == nullptr);
    api = VdIntercept_GetInterface(1, sizeof(VdInterceptInterface));
    CHECK(api != nullptr);
    CHECK(api->size == sizeof(VdInterceptInterface));
    CHECK(api->version == 1);
    CHECK(api->capabilities == VD_CAP_OBSERVE_ONLY);
    CHECK(api->notify_event && api->get_stats && api->drain);
    CHECK(VdIntercept_GetInterface(1, sizeof(VdInterceptInterface) + 8) == api);
    api2 = reinterpret_cast<const VdInterceptInterface2*>(
        VdIntercept_GetInterface(2, sizeof(VdInterceptInterface2)));
    CHECK(api2 != nullptr);
    CHECK(api2->base.size == sizeof(VdInterceptInterface2));
    CHECK(api2->base.version == VD_INTERCEPT_VERSION_2);
    CHECK(api2->base.capabilities == VD_CAP_OBSERVE_ONLY);
    CHECK(api2->get_diagnostics && api2->configure);
    CHECK(api2->configure(2) == 0);
    CHECK(api2->configure(VD_MODE_METADATA) == 1);
    CHECK(diagnostics().mode == VD_MODE_METADATA);
    VdInterceptDiagnostics short_out;
    std::memset(&short_out, 0xA5, sizeof(short_out));
    const auto original_diag = short_out;
    CHECK(api2->get_diagnostics(&short_out, sizeof(short_out) - 1) == 0);
    CHECK(std::memcmp(&short_out, &original_diag, sizeof(short_out)) == 0);
    CHECK(api2->get_diagnostics(nullptr, sizeof(short_out)) == 0);

    VdInterceptStats untouched;
    std::memset(&untouched, 0xA5, sizeof(untouched));
    const auto original = untouched;
    CHECK(api->get_stats(&untouched, sizeof(untouched) - 1) == 0);
    CHECK(std::memcmp(&untouched, &original, sizeof(untouched)) == 0);
    CHECK(api->get_stats(nullptr, sizeof(untouched)) == 0);
    CHECK(api->drain(nullptr, 1) == 0);
    CHECK(api->drain(nullptr, 0) == 0);

    const auto before = stats();
    api->notify_event(nullptr);
    auto bad = event(VD_CPU_WRITE_END);
    bad.size = sizeof(bad) - 1;
    api->notify_event(&bad);
    bad = event(0);
    api->notify_event(&bad);
    bad.kind = VD_INTERCEPT_KIND_COUNT;
    api->notify_event(&bad);
    bad.kind = 16;
    api->notify_event(&bad);
    const auto after = stats();
    CHECK(after.invalid - before.invalid == 5);
    CHECK(after.total == before.total);
    CHECK(after.dropped == before.dropped);
    // Invalid events do not freeze pre-start mode configuration.
    CHECK(api2->configure(VD_MODE_METADATA) == 1);
}

void preservation_and_order() {
    constexpr uint32_t count = 150;
    const auto before = stats();
    std::array<VdInterceptEvent, count> inputs{};
    std::array<uint8_t, 64> payload{};
    payload.fill(0xD7);
    const auto payload_before = payload;
    for (uint32_t i = 0; i < count; ++i) {
        inputs[i] = event(i % VD_DEVICE_CREATE + 1, i);
        inputs[i].address = reinterpret_cast<uintptr_t>(payload.data());
        const auto original = inputs[i];
        api->notify_event(&inputs[i]);
        CHECK(std::memcmp(&inputs[i], &original, sizeof(original)) == 0);
    }
    std::array<VdInterceptEvent, 7> received{};
    uint32_t seen = 0;
    for (;;) {
        const auto n = api->drain(received.data(), static_cast<uint32_t>(received.size()));
        if (n == 0) break;
        CHECK(n <= received.size());
        for (uint32_t i = 0; i < n; ++i) {
            CHECK(seen < count);
            CHECK(std::memcmp(&received[i], &inputs[seen], sizeof(inputs[seen])) == 0);
            ++seen;
        }
    }
    CHECK(seen == count);
    CHECK(api2->configure(VD_MODE_COUNTERS_ONLY) == 0);
    CHECK(api2->configure(VD_MODE_METADATA) == 0);
    CHECK(payload == payload_before);
    const auto after = stats();
    CHECK(after.total - before.total == count);
    CHECK(after.dropped == before.dropped);
    for (uint32_t kind = 1; kind <= VD_DEVICE_CREATE; ++kind) {
        CHECK(after.events[kind] - before.events[kind] == 10);
        CHECK(after.lengths[kind] - before.lengths[kind] == 160);
    }
    conservation();
}

void bounded_overflow() {
    constexpr uint32_t count = 10000;
    constexpr uint32_t capacity = 2048;
    const auto before = stats();
    const auto d_before = diagnostics();
    for (uint32_t i = 0; i < count; ++i) {
        const auto input = event(VD_PHYSICAL_WRITE, i);
        api->notify_event(&input);
    }
    const auto full = stats();
    CHECK(full.total - before.total == count);
    CHECK(full.dropped - before.dropped == count - capacity);
    const auto d_full = diagnostics();
    CHECK(d_full.dropped_full - d_before.dropped_full == count - capacity);
    CHECK(d_full.dropped_contention == d_before.dropped_contention);
    CHECK(d_full.pending == capacity);
    CHECK(d_full.high_water == capacity);
    CHECK(d_full.dropped_by_kind[VD_PHYSICAL_WRITE] -
        d_before.dropped_by_kind[VD_PHYSICAL_WRITE] == count - capacity);
    std::array<VdInterceptEvent, 31> output{};
    uint32_t seen = 0;
    for (;;) {
        const auto n = api->drain(output.data(), static_cast<uint32_t>(output.size()));
        if (n == 0) break;
        for (uint32_t i = 0; i < n; ++i) {
            CHECK(output[i].arg0 == seen);
            ++seen;
        }
    }
    CHECK(seen == capacity);
    conservation();
}

void concurrent_accounting() {
    constexpr uint32_t producers = 4;
    constexpr uint32_t per_producer = 20000;
    constexpr uint64_t count = static_cast<uint64_t>(producers) * per_producer;
    const auto before = stats();
    std::atomic<bool> start{};
    std::atomic<uint32_t> active{producers};
    std::vector<uint8_t> seen(static_cast<size_t>(count), 0);
    uint64_t received = 0;

    std::thread consumer([&] {
        std::array<VdInterceptEvent, 64> output{};
        while (!start.load(std::memory_order_acquire)) std::this_thread::yield();
        for (;;) {
            const bool finished = active.load(std::memory_order_acquire) == 0;
            const auto n = api->drain(output.data(), static_cast<uint32_t>(output.size()));
            for (uint32_t i = 0; i < n; ++i) {
                const auto& value = output[i];
                CHECK(value.size == sizeof(value));
                CHECK(value.kind == VD_QUEUE_EXECUTE);
                CHECK(value.arg0 < producers && value.arg1 < per_producer);
                CHECK(value.object == 0x1234 && value.address == 0x5678);
                CHECK(value.length == 16 && value.context == 0xCAFEBABE);
                CHECK(value.status == -17 && value.flags == (VD_FLAG_END | VD_FLAG_WRITE));
                const auto index = static_cast<size_t>(value.arg0 * per_producer + value.arg1);
                CHECK(seen[index] == 0);
                seen[index] = 1;
                ++received;
            }
            if (n == 0 && finished) break;
            if (n == 0) std::this_thread::yield();
        }
    });
    std::array<std::thread, producers> threads;
    for (uint32_t producer = 0; producer < producers; ++producer) {
        threads[producer] = std::thread([&, producer] {
            while (!start.load(std::memory_order_acquire)) std::this_thread::yield();
            for (uint32_t i = 0; i < per_producer; ++i) {
                auto input = event(VD_QUEUE_EXECUTE);
                input.arg0 = producer;
                input.arg1 = i;
                api->notify_event(&input);
            }
            active.fetch_sub(1, std::memory_order_release);
        });
    }
    start.store(true, std::memory_order_release);
    for (auto& thread : threads) thread.join();
    consumer.join();

    const auto after = stats();
    CHECK(after.total - before.total == count);
    CHECK(after.events[VD_QUEUE_EXECUTE] - before.events[VD_QUEUE_EXECUTE] == count);
    CHECK(after.lengths[VD_QUEUE_EXECUTE] - before.lengths[VD_QUEUE_EXECUTE] == count * 16);
    CHECK(received + after.dropped - before.dropped == count);
    CHECK(std::accumulate(seen.begin(), seen.end(), uint64_t{0}) == received);
    CHECK(after.invalid == before.invalid);
    CHECK(std::accumulate(std::begin(after.events), std::end(after.events), uint64_t{0}) == after.total);
    conservation();
    CHECK(diagnostics().pending == 0);
    std::printf("concurrency: %llu drained, %llu explicitly dropped\n",
        static_cast<unsigned long long>(received),
        static_cast<unsigned long long>(after.dropped - before.dropped));
}

void v2_event_kinds() {
    const auto before = stats();
    for (uint32_t kind = VD_BACKING_CREATE; kind <= VD_HOST_COMPLETE; ++kind) {
        const auto input = event(kind, kind);
        api2->base.notify_event(&input);
        VdInterceptEvent output{};
        CHECK(api2->base.drain(&output, 1) == 1);
        CHECK(std::memcmp(&input, &output, sizeof(input)) == 0);
    }
    const auto phase = event(VD_PHASE);
    api2->base.notify_event(&phase);
    VdInterceptEvent phase_output{};
    CHECK(api2->base.drain(&phase_output, 1) == 1);
    CHECK(phase_output.kind == VD_PHASE);
    CHECK(VdIntercept_SupportsEventKind(VD_INTERCEPT_VERSION, VD_DEVICE_CREATE) == 1);
    CHECK(VdIntercept_SupportsEventKind(VD_INTERCEPT_VERSION, VD_GUEST_FENCE_PUBLISH) == 0);
    CHECK(VdIntercept_SupportsEventKind(VD_INTERCEPT_VERSION_2, VD_GUEST_FENCE_PUBLISH) == 1);
    CHECK(VdIntercept_SupportsEventKind(VD_INTERCEPT_VERSION_2, 0) == 0);
    CHECK(VdIntercept_SupportsEventKind(VD_INTERCEPT_VERSION_2, VD_GUEST_FENCE_PUBLISH + 1) == 0);
    CHECK(VdIntercept_SupportsEventKind(0, VD_GUEST_FENCE_PUBLISH) == 0);
    const VdInterceptEvent guest_fence{sizeof(VdInterceptEvent), VD_GUEST_FENCE_PUBLISH,
        11, 22, 8, 33, 44, 6, 0, VD_FLAG_END | VD_FLAG_WRITE};
    api->notify_event(&guest_fence);
    api2->base.notify_event(&guest_fence);
    VdInterceptEvent publication{};
    CHECK(api2->base.drain(&publication, 1) == 1);
    CHECK(std::memcmp(&guest_fence, &publication, sizeof(publication)) == 0);
    auto bad = event(VD_GUEST_FENCE_PUBLISH + 1);
    api2->base.notify_event(&bad);
    CHECK(stats().total == before.total + 6);
    CHECK(stats().invalid == before.invalid + 2);
    conservation();
}

void counters_only() {
    CHECK(api2->configure(VD_MODE_COUNTERS_ONLY) == 1);
    constexpr uint32_t count = 10000;
    const auto before = stats();
    for (uint32_t i = 0; i < count; ++i) {
        const auto input = event(VD_PHYSICAL_WRITE, i);
        api2->base.notify_event(&input);
    }
    CHECK(stats().total - before.total == count);
    CHECK(stats().dropped == before.dropped);
    const auto d = diagnostics();
    CHECK(d.mode == VD_MODE_COUNTERS_ONLY);
    CHECK(d.counted_only == count);
    CHECK(d.admitted == 0 && d.drained == 0 && d.pending == 0 && d.high_water == 0);
    VdInterceptEvent output{};
    CHECK(api->drain(&output, 1) == 0);
    CHECK(api2->configure(VD_MODE_METADATA) == 0);
    conservation();
    std::puts("PASS: explicit counters-only startup burst; records intentionally not captured");
}

void configuration_race() {
    constexpr uint32_t count = 10000;
    std::atomic<bool> start{};
    uint32_t configured = 0;
    std::thread setter([&] {
        while (!start.load(std::memory_order_acquire)) std::this_thread::yield();
        configured = api2->configure(VD_MODE_COUNTERS_ONLY);
    });
    std::thread producer([&] {
        while (!start.load(std::memory_order_acquire)) std::this_thread::yield();
        for (uint32_t i = 0; i < count; ++i) {
            const auto input = event(VD_CPU_WRITE_END, i);
            api2->base.notify_event(&input);
        }
    });
    start.store(true, std::memory_order_release);
    setter.join();
    producer.join();
    const auto d = diagnostics();
    CHECK(stats().total == count);
    const uint32_t selected_mode = configured == 1 ? VD_MODE_COUNTERS_ONLY : VD_MODE_METADATA;
    CHECK(d.mode == selected_mode);
    CHECK(d.counted_only == (configured == 1 ? count : 0));
    CHECK(api2->configure(VD_MODE_METADATA) == 0);
    std::array<VdInterceptEvent, 64> output{};
    while (api->drain(output.data(), static_cast<uint32_t>(output.size())) != 0) {}
    conservation();
    CHECK(diagnostics().pending == 0);
    std::puts("PASS: configuration versus first-notification race selects one lifetime mode");
}

}

int main(int argc, char** argv) {
    negotiation_and_invalid();
    if (argc == 2 && std::strcmp(argv[1], "--counters-only") == 0) {
        counters_only();
        return 0;
    }
    if (argc == 2 && std::strcmp(argv[1], "--configuration-race") == 0) {
        configuration_race();
        return 0;
    }
    preservation_and_order();
    bounded_overflow();
    concurrent_accounting();
    v2_event_kinds();
    const auto final = stats();
    std::printf("PASS: native observation ABI, preservation, overflow and concurrency; %llu valid, %llu invalid\n",
        static_cast<unsigned long long>(final.total),
        static_cast<unsigned long long>(final.invalid));
    return 0;
}
