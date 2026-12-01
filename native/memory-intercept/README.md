# Transient native memory interception observer

This x64 C++20 DLL receives translated API-boundary events from the layer through a versioned C ABI. Explicit optional pre-title installers can also observe three qualified game copy/helper calls through transient memory-only wrappers. It does not intercept arbitrary CPU stores, copy guest payloads, decide resource placement, or grant dirty-range authority. ASI/VHook loading is a separate integration.

## Build and test

From this directory with an installed x64 MSVC toolset and CMake:

```powershell
.\build.ps1
```

If CMake is not on PATH, pass `-CMake` with its executable path. `-BuildDirectory` overrides the default repository `target/native-memory-intercept`. The Windows generator is selected by CMake; `-A x64` enforces the ABI target. The script configures, builds and runs the synthetic DLL harness. Build output includes `vd_memory_intercept.dll` and `vd_intercept_harness.exe` in the selected configuration folder.

## ABI

The authoritative declarations are in `include/vd_intercept.h`. Windows exports `VdIntercept_GetInterface` using C linkage and `__cdecl`.

| Type | x64 size | Fields |
| --- | --- | --- |
| Event | 64 | u32 size/kind; u64 object/address/length/arg0/arg1/context; i32 status; u32 flags |
| Interface | 40 | u32 size/version; u64 capabilities; notify_event/get_stats/drain pointers |
| Stats | 544 | u32 size/version; u64 total/invalid/dropped; u64 events[32]/lengths[32] |
| Interface2 | 56 | Interface prefix; get_diagnostics/configure pointers |
| Diagnostics | 344 | u32 size/version/mode/capacity; nine u64 values; u64 dropped_by_kind[32] |

Request version1 with a caller interface size of at least40, or version2 with at least56. Unsupported versions or undersized callers receive null. The only capability is OBSERVE_ONLY=1. The v1 interface and Stats layout/version remain unchanged. Version2 embeds that interface prefix, with size56/version2, then adds diagnostic and configuration callbacks. Its get_stats callback still returns Stats544/version1. Event size must be exactly64. The v1 notify callback accepts kinds1..15; v2 accepts1..19, adding backing creation/destruction and host submission/completion. Enum and flag values are fixed in the header. A declared kind is not proof that a producer is implemented or exercised.

`notify_event` consumes a valid event synchronously and retains a value copy. Event pointers must remain readable for the call; every field is metadata, and address/object fields are never dereferenced. The caller and guest payload remain unchanged. The callback performs only fixed-size copies and lock-free atomics. A fixed2048-slot sequence queue replaces the shared producer/consumer try-lock. Each producer makes at most eight position-claim attempts; unavailable slot capacity and exhausted claim attempts are counted separately as full and contention losses. No consumer holds a lock while copying a batch. A stalled producer can temporarily block consumption at its unpublished head, and arbitrary overload can still lose records. Callbacks never wait, allocate, invoke the loader, or perform I/O.

`drain(out,capacity)` copies at most capacity records, with at most eight claim attempts per record. Entries are claimed in enqueue order. One designated consumer preserves output ordering; multiple callers can claim distinct records but may return their batches in a different order. A short or zero return can mean an empty queue, an unpublished reserved head, or exhausted consumer claim attempts. It is not proof of stable emptiness while callbacks run. The caller supplies valid writable output storage. Native drained accounting includes every consumer, including manual probe calls.

`get_stats(out,out_size)` returns1 after writing544 bytes, or0 without writing for null/undersized output. Total and per-kind event/length counters include valid notifications even when their queue entry is dropped. Invalid inputs increment only invalid. Length counters sum supplied metadata; they do not assert actual authored bytes, successful writes or payload freshness. Failures and begin/end events are not deduplicated. Concurrent snapshots are individually atomic, not transactionally consistent; compare exact totals only after producers quiesce. Counters accumulate for the loaded module's lifetime, with no reset race.

Queue loss is always reported through cumulative dropped counts and must prevent treating drained events as complete coverage. There is no authoritative mode and no resource ownership registry in this component.

## Optional v2 diagnostics and mode

Metadata remains the default for both interfaces. The v2 `configure(mode)` callback accepts metadata0 or counters-only1 only before the first valid notification, atomically against that first callback. It returns0 for invalid modes, frozen state or a conflicting simultaneous configuration. An invalid notification does not freeze configuration. Do not ignore a rejected configuration or assume its requested mode took effect. This operation changes neither callback ownership nor module lifetime.

Counters-only mode intentionally captures no queue records. It retains valid/per-kind/length counters and increments `counted_only`; it reports no record loss for the records it was configured not to capture. This mode is useful for explicitly chosen counter consumers, and does not establish metadata coverage or replace trace-mode tests.

`get_diagnostics` returns1 and writes344 bytes, or0 without writing for null/short output. It exposes selected mode, queue capacity, opaque instance, admitted, native drained, counted-only, full/contention losses, pending occupancy, high-water occupancy, consumer claim-contention returns and per-kind losses. Instance is the numeric address of this process-lived module's counter storage. Correlate it with process birth, loaded module/build identity and logs; it is not a cross-process or reload generation, and must never be dereferenced. Pending/high-water include admitted records that may still be publishing. A full loss means the next ring slot was unavailable, including an in-flight reservation; it does not establish an exact concurrent occupancy snapshot.

All fields are individually atomic, with no reset. Only after producers and consumers quiesce do the conservation equations hold across a sampled pair of structures: `total = admitted + counted_only + dropped_full + dropped_contention`, `admitted = drained + pending`, `dropped = dropped_full + dropped_contention = sum(dropped_by_kind)`. Concurrent snapshots cannot be subtracted to prove these equations or absence of in-flight work. Consumer claim-contention counts are diagnostics, not event losses.

## Lifetime

The host must retain the loaded module and interface for the entire callback lifetime. This transient host contract keeps the DLL loaded until process exit. There is no DllMain or unload negotiation. A future loader wrapper must stop producers and drain all callback users before releasing the module; copying the function table does not extend DLL lifetime.

## Optional P6 pre-title copy observation

`include/vd_copy_hook.h` declares a separate optional installer export. The host
must call it explicitly after mapping/resolving the title image and before any
title code or thread executes. It performs installer-time file hashing and
memory qualification; it is never called by DllMain or an event callback.

The sole supported site is P6 at RVA `0x6DD0B`, whose exact call bytes are
`E8 50 28 ED 05`, targeting the memcpy import thunk at RVA `0x5F40560`.
Native IDA read-only inspection confirmed these bytes and the recorded input
SHA-256 `e95020b2fa4a721db3df59fdecf75621730ac559d8835252f6c3b658d5a08993`
in `C:\Game Dumps\GTA6\game_scarlett_master.exe - Copy.i64` on2026-11-27.
That IDB record is static evidence, not identification of a running executable.
The installer hashes the supplied absolute title-file path, verifies the mapped
PE/image extent, exact call/predecessor/successor and import-thunk bytes, then
changes only the five-byte call in memory. The on-disk title file is read-only.
The rejected multi-path join at RVA `0x6DD10` is untouched.

The wrapper calls the original target once with the original destination,
source and length. After normal return it emits `CPU_WRITE_END` with destination
in address, source in arg0, byte count in length and site RVA in context.
`VD_FLAG_COPY_SITE`256 identifies this producer family; context alone must not
classify an event as a copy-site observation because other producers use that
field for unrelated scalar metadata.
Object remains zero: this event does not infer a resource owner or backing
generation. The callback never dereferences these payload pointers. A zero-byte
copy remains an observed zero-byte invocation. Adopted/no-source branches do
not pass through this call and do not fabricate write events.

The near cave is allocated writable then sealed executable. Site protection and
instruction-cache flushing are checked, and an error triggers restoration of
the original call. A failed OS rollback retains the cave/state and reports a
distinct failure; it never reports installation success. Successful storage,
callbacks and code remain process-lived. There is no live installer, thread
suspension, uninstall, code replacement or automatic reload. The host must not
execute the title after an uncertain rollback.

The Win64 thunk has a fixed registered unwind frame and preserves post-memcpy
GPRs, status flags and all installer-qualified enabled user extended state with
XSAVE64/XRSTOR64, including MXCSR/x87, XMM/YMM, opmask and ZMM registers.
Its prologue saves RDI with a native SAVE_NONVOL record before the body uses
that register for the state-area pointer and zero-fill. The unwind fixture
checks original RDI, RSP, RBP and RIP at twelve explicit instruction positions:
before the prologue's RDI save, after RDI clobber and immediately before/after
each P6/P1/P2 report call. The interrupted-prologue case poisons the unwritten
save slot and verifies unwinding retains the incoming RDI instead of reading it.
Flag-neutral setup preserves flags entering the original call as well. The
installer reads current XCR0 and CPUID.D.0's enabled-area byte count, verifies
the enabled mask is supported and the standard-format area fits3072 bytes.
The64-byte-aligned area, scratch slots and saved frame pointer fit a fixed
3592-byte total frame. Integer stores clear the state area/header before
capture; callbacks perform no state queries or allocation. Larger enabled
layouts fail with `VD_COPY_STATE_SIZE` rather than losing unsaved state.
When XSAVE/OSXSAVE is unavailable, the thunk uses FXSAVE64/FXRSTOR64 for legacy
x87/SSE state; OS-disabled AVX cannot be live there. That fallback remains
unexercised by the AVX fixture.

The copy-hook CTest fixture uses private generated code and an `abc` hash
fixture, never game code. It checks exact call count/arguments/result, byte and
zero-length behavior, GPR/flag/vector/MXCSR/control preservation, native unwind
metadata, hash/expected-byte/target rejection, and injected failure/rollback
paths. The original fixture records incoming flags and seeds deterministic
post-call flags/vector/opmask state after its C++ copy, then the observer
deliberately overwrites that state. This avoids comparing stack-address-dependent
flags from the compiled producer's epilogue or zero upper vector components
left by its CRT copy. State snapshots compare every enabled extended component
using its CPUID.D offset/size, including ZMM0-31 and opmask on an enabled AVX-512
host. A successful synthetic result does not establish P6 execution in a game.

## Optional P1/P2 post-copy helper observation

`VdIntercept_InstallRingHooks` has the same three arguments and explicit
pre-title contract as the P6 installer. It checks the same actual-file SHA-256
and exact mapped call, neighboring setup/continuation and helper-entry bytes.
It replaces only these five-byte helper calls, preserving normal call/unwind
semantics; it does not install the older six-byte mid-function jump hooks.

| Site | Call bytes | Original helper RVA | Saved payload registers |
| --- | --- | --- | --- |
| P1 helper CALL `0x4D9F55D` | `E8 AE 75 26 FB` | `0x6B10` | destination R14, source R15, length RBX |
| P2 helper CALL `0x4D9F281` | `E8 AA 51 26 FB` | `0x4430` | destination RBX, source R12, length R14 |

Native IDA reads in the same named/build-bound database confirmed P1's memcpy
return at `0x4D9F551` and P2's four32-byte-store/general-memcpy convergence at
`0x4D9F272` before these helper calls. P2's general memcpy returns through
the jump at `0x4D9F38B` to that convergence. The helpers take four register
arguments and replace binding slots; they do not establish GPU completion.

The copy is already complete when each helper call is reached. Each ring
wrapper reports that completed write before entering the helper, then restores
the full incoming state/frame and tail-jumps to the exact original helper.
The patched CALL's original stack and return address reach the helper unchanged,
so its normal result and native exception propagation retain their original
semantics. Helper failure or failure to return cannot suppress the earlier
write observation. P6 remains a separate after-memcpy-return observation.
Events use `CPU_WRITE_END`, flags END|WRITE|COPY_SITE, object
for the numeric helper context, arg1 for its binding index, arg0 for source,
address/length for copied payload and context for the actual helper CALL RVA.
These numeric context/binding values do not grant resource identity or lifetime.
Zero extents remain observed zero-extent calls.

P6, P1 and P2 retain separate original targets, caves and installation state.
The ring-set call succeeds only when both sites are installed or already
installed at that same image/site. A later failure may leave an installed
prefix; every negative return requires the caller to abort startup, with no
title execution, retry, removal or unload. Successful code remains process-lived.

The native fixture also checks P1/P2 helper arguments/result, full entry and
post-call state, original helper stack/return address, payload metadata, zero
extents and simulated128-byte/general-copy convergence. It verifies the
notification precedes helper entry. A separate CTest process injects failure
at the second ring site and verifies
negative status, a retained first patch and an untouched second call without
executing either. Another process runs a throwing helper through a synthetic
caller with registered native unwind metadata and verifies the earlier write
event, original helper return address and exception propagation to its caller.
Actual P1/P2 game branch coverage still requires runtime logs.

## Synthetic validation

The harness links and calls the DLL across its exported ABI. It verifies v1/v2 version/size negotiation, untouched undersized outputs, version-specific event acceptance, invalid-event rejection, source/event preservation, FIFO draining across ring wrap, precise full versus contention accounting, and four producers racing a consumer. After quiescence it verifies conservation, per-kind counts/lengths/losses, unique intact events and total consistency. A separate CTest process selects counters-only before a10000-event startup burst, checks intentional noncapture accounting, and verifies mode freeze. Another process races configuration against the first notification and verifies that all events use the one selected lifetime mode. Release builds use explicit checks, so validation is not disabled by NDEBUG. These new cases require a fresh build/test result; the historical record below describes the earlier v1 implementation.

These tests do not establish game coverage, safe loader unloading, rendering correctness or runtime performance.

## Optional build-qualified phase timing

`VdIntercept_InstallPhaseHooks(base,extent,absolute_utf16_path)` uses the same
explicit pre-title, process-lived and negative-status startup-abort contract.
It installs only the two five-byte CALLs at RVAs `0x021B6CD0` and `0x021B6CE9`,
targeting `0x054267A0`, for the same E950...A08993 actual-file SHA-256.
Both exact CALLs, all16 bytes before/after each call and the16-byte target
prefix must match executable mapped memory. No dispatcher entry patch or
callback prototype is used. A fresh narrow IDA instruction pass over the
entire qualified0x8B-byte dispatcher found no inbound stack loads or stack
address formation: its stack accesses are its own balanced prologue/epilogue.
That specific evidence permits the wrapper's extra frame; it is not a
general argument-count assumption for other binaries or callbacks.

Each wrapper saves/restores all actual input GPRs, flags and enabled XSTATE
before calling the exact target, including unchanged incoming RBP. A second
save/restore preserves actual normal-return state. The original target sees
an extra call frame and wrapper return address; neither is claimed identical
to the unwrapped stack. Fixed-RSP unwind metadata and tiny unwind-described
flags helpers preserve native exception propagation. No END is fabricated
when the original throws. The existing P6/P1/P2 contracts remain separate.

Version2 additionally accepts kind20 (`VD_PHASE`); version1 still accepts only
kinds1..15. Event64 is unchanged. A phase BEGIN has status0, flags BEGIN and
length0; a normal END has status1, flags END and elapsed QPC ticks in length.
Object is the opaque actual RCX context, address is a64-bit span token,
arg0 packs thread ID in high32 and phase1/2 in low32, arg1 is actual QPC
frequency, and context is the qualified CALL RVA. Native counters sum those
tick lengths as metadata, not bytes. Records contain no nesting depth;
independent stack-owned call state and span tokens support nested inclusive
pairing without a TLS depth limit. Inclusive spans are not independent CPU time.

BEGIN is enqueued before the start timestamp; END's timestamp precedes its
enqueue. The measured interval includes wrapper state restoration/capture,
callback work, waits and scheduling; observer overhead is not calibrated.
QPF failure rejects installation with `VD_COPY_CLOCK`. Failed QPC start/end
leaves an unmatched BEGIN instead of inventing completed timing. Event loss
can also leave unmatched records. LastError is retained independently around
each observer helper. There is no per-call logging, allocation, lock or title
pointer dereference; scalar event enqueue remains bounded.

Four additional native fixture processes check full input/output state and
LastError preservation, phase/span/thread/frequency/duration metadata,
second-site failure, throwing targets with BEGIN-only output, and nested spans.
Unwind probes cover both original-call boundaries, deallocation/RET and the
flags helpers. Actual game reachability, cadence, QPC failure and observer
overhead require separate evidence; these synthetic cases do not establish them.

Verified 2026-11-27 with CMake4.3.1-msvc1, Visual Studio18 2026, MSVC19.51 and Windows SDK10.0.28000.0: Release DLL/harness build passed with /W4 /WX, and CTest passed1/1. The Windows export table contains the undecorated `VdIntercept_GetInterface` entry. A sandboxed compiler probe initially failed with LNK1101 (MSPDB140.DLL version); the clean build outside that process sandbox passed without code or toolchain changes.
