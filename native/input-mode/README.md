# Native input ASI prototype

By default this is an input-only, x64 Windows ASI frontend. It uses the existing
`VictoryControlsInitialize` version-1 loader context, with the actual mapped
game base and original executable BLAKE3. It does not install the controls
plugin's graphics, frame-cap, or visual hooks. No host runtime or loader edit
is required to recognize the initialization/status protocol.

The supported original executable BLAKE3 is:

```
b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93
```

Before any hook work, initialization checks the 64-byte context, version,
image extent, supplied original hash, every hook's complete prefix, native
helper prefixes, and executable allocation/region bounds. Existing hook-byte
conflicts, occupied trampoline slots, and duplicate hooks are rejected.
The backend separately checks its native owners and runtime generations.
The supplied hash is the loader's original pre-preparation identity; this
frontend does not mistake the host EXE for the mapped game image.

## Lifecycle and control API

Call initialization outside DllMain, after import binding and before game
TLS/initializers/entry code. Hook code is pinned after preflight and before
trampolines or runtime state can become visible. Raw Input ownership is
prepared before enabling hooks. Hooks and valid callback pointers remain
resident for the process lifetime, including partial hook-enable failures.
Prepared trampolines and enabled callback entries are tracked separately.
MinHook can move suspended instruction pointers into a trampoline before a
target patch succeeds, so even a first-enable failure retains that code.
With zero enabled entries, startup stops the collector without waiting for
an impossible game callback. After partial enable, cleanup uses the owned-input
drain protocol before collector stop.

The initial immutable snapshot is:

```
enabled=false
native_mouse=true
automatic_source=true
sensitivity=1
invert_y=false
generation=1
```

The infrastructure is always prepared at startup. `NativeInputSetEnabled(1)`
publishes a new enabled snapshot without installing new hooks or changing
environment variables. The native backend observes the snapshot at its
normal game-thread input boundaries. This version has no INI parser;
`ini_path` must be null. Source selection, sensitivity, and inversion use the defaults
above; the v1 operator API changes only enable/disable state.

The existing loader calls initialization and status only. Successful
initialization also starts the process-lived local control endpoint
`\\.\pipe\VD.NativeInput.<pid>`, restricted to the current Windows user and
local clients. Use the packaged CLI without a debugger:

```text
native_input_ctl.exe <pid> status
native_input_ctl.exe <pid> enable
native_input_ctl.exe <pid> disable
native_input_ctl.exe <pid> shutdown
```

Replace `<pid>` with the coordinated target process ID. `status` queries the
same frontend/backend evidence as `NativeInputGetStatus`; enable, disable,
and shutdown call the corresponding exports from the control worker thread.
Placing the ASI in a plugin folder alone leaves policy off. Load one `.asi`
or `.dll` copy, never both packaged copies from a scanned plugin folder.

The endpoint starts only after all input hooks enable successfully, while
policy is still disabled and before game title code runs. If endpoint startup
fails, initialization returns `NATIVE_INPUT_CONTROL_FAILURE` (-9), keeps the
failed state disabled, and stops the collector. If collector cleanup fails,
status reports that failure and a later shutdown can retry it. Hook code remains
resident; a failed initialization cannot be enabled through the exports.

Source selection follows victory.exe's exported `VictoryInputSourceQuery`,
which counts only physical edges (real keys, mouse buttons and motion, pad
buttons and sticks leaving their rest zone); scripted keys and the keyboard
stand-in pad never select a source. While enabled, the frame hook sets the
title's active device byte (root+`0x3810`, otherwise written only on an
active-player change) to the KBM device or back to the last pad device, then
runs the title's device-settings and UI device-token updates. It waits while
no device is assigned (`force_waiting_unset`). Disable restores the prior
device only while the ASI's selection is still current. `IS_USING_KEYBOARD_AND_MOUSE`
returns the host source through its result slot. Keyboard/mouse key-cap prompts
are supplied separately by the host runtime's DStorage movie replacement:
`VICTORY_KBM_PROMPTS=1` plus `kbm_prompt_glyphs.gfx`. See
`docs/research/native-input.md` and `target/native-input-kbm/FINAL-HANDOFF.md`.
Without the export (another loader or
runtime), source selection and the script result stay native.
Synthetic queries run only inside the KBM dispatch snapshot. Standalone native
queries forward the original path, so direct UI polling is not overridden.

`NativeInputSetEnabled(0)` publishes disabled state, gates the collector, and
requests a game-thread drain. A repeated disable is idempotent and does not
invalidate an outstanding acknowledgement. Re-enable returns
`NATIVE_INPUT_DRAIN_PENDING` until the latest disable request is acknowledged.
Held snapshots remain immutable while newer generations are published.

`NativeInputShutdown()` is terminal. It first requests disable, then returns
`NATIVE_INPUT_PENDING` until the game thread acknowledges owned-listener detach,
sample clearing, and native release/reset event queueing. That acknowledgement
does not prove that the game consumed those events or released a gameplay action.
If the game is paused or no relevant input callback runs, shutdown remains
pending honestly. Do not stop the current checkpoint just to complete it.

An operator/control thread must call shutdown again after acknowledgement.
Only then does it call the collector's bounded `stop`; a failed stop retains
the worker/registration and can be retried. Each game-input hook must create
`controls::InputCallbackScope` at entry. Shutdown inside such a scope only
queues the request and returns pending, even if a previous drain was acknowledged.
Status queries never stop or join threads and do not hold the frontend mutex
while calling backend status functions.

The control endpoint remains available after terminal shutdown for status and
cleanup retries; the control worker and its callback code stay resident.

Successful shutdown stops owned collection and policy overrides. It does not
remove hooks, free trampolines, unload code, or restore an old device over a
newer title selection. Resident hooks continue the original paths; ordinary native
input arbitration chooses the subsequent source. No permanent game file patch
is made. Loading another copy or replacing the ASI file does not hot-reload it.

Exports are declared in `include/native_input.h`:

- `VictoryControlsInitialize(context)`: compatible startup protocol, initially off.
- `VictoryControlsGetStatus` and `NativeInputGetStatus`: UTF-8 status, required
  size includes the NUL; short buffers are NUL-terminated on a UTF-8 boundary.
- `NativeInputSetEnabled(0/1)`: only these integer values are accepted.
- `NativeInputShutdown()`: pending/complete acknowledgement, not module unloading.

No generic `InitializeASI()` export guesses a game base. Use the existing
rich context protocol. Negative results are explicit failures, zero is success,
and one means a disable/shutdown operation remains pending.

## Status and evidence

For a diagnostic run, set `VICTORY_NATIVE_INPUT_DISABLE_WATCHDOG=1` before
initialization to skip the supported title's watchdog thread body. The exact
value `1` opts in; the default installs no watchdog hook. The extra hook uses
the same original-build hash, executable-range and byte-prefix checks as the
input hooks. The title's generic thread wrapper still performs normal cleanup.
This does not fix an invalid native-call context or any other engine fault;
after a stalled thread, the game can remain hung instead of terminating.

Status reports `watchdog_disable_requested`, `watchdog_hook_enabled` and
`watchdog_threads_bypassed` separately. A configured switch or installed hook
does not prove the watchdog thread ran. With the hook enabled, `input_only`
is false. The switch is startup-only and remains applied for the process
lifetime, including input disable and shutdown. Start a new process without
the switch to restore normal watchdog behavior.

Movie and profile inventories are opt-in: set
`VICTORY_NATIVE_INPUT_DIAGNOSTICS=1` before initialization to collect them.
The default skips observational memory probes while retaining functional
input and its pointer checks. Movie-motion and armed profile A/B experiments
retain the context and validation they require. This startup switch is
separate from `VICTORY_NATIVE_INPUT_ENABLE`, which controls input policy and
does not remove installed hooks. Use the same diagnostics setting for matched
performance runs; status reports `native_diagnostics enabled`.

Status separates settings publication, hook preparation/enabling, resident
state, collector stop, and backend observations. Snapshot generation and
`enabled=true` are requested policy, not proof of gameplay consumption.
Backend counters must independently show dispatch, physical mouse deltas,
held/released button or keyboard events, mapper events, and source-selection
changes before reporting native keyboard/mouse behavior.

The host keyboard-to-pad fallback is independent of this override. A WASD or
Enter response alone cannot establish native keyboard consumption. The native
KB/M action resources, menu acceptance bindings, and glyphs still need their
own runtime evidence. Collection, mapper attachment, mode identity, and game
action consumption are distinct checks.

## Build and focused fixtures

From this directory, with the project GPL license staged or supplied explicitly:

```powershell
.\build.ps1 -LicensePath '<path to LICENSE>'
```

The script builds an isolated x64 CMake project, runs CTest, and packages DLL,
ASI, PDB, header, README, GPL license, and MinHook license under `out`. It prints
the ASI SHA-256 and does not copy to a game directory, deploy, load the ASI, or
send input. Choose separate `-BuildDirectory` and `-PackageDirectory` paths
when sharing a build machine.

Frontend fixtures use private allocated memory and mocked MinHook/input/raw
and control boundaries. They cover context/ABI and hash rejection before hook
work, prefix
and ownership conflicts, immutable settings, invalid configuration, status
buffer handling and lock reentrancy, raw startup failure, trampoline rollback
before publication, first/partial-enable lifetime preservation, control endpoint
startup failure with disabled cleanup, drain-gated re-enable,
callback stop protection, and retryable terminal cleanup. Each scenario runs
in its own process because a successfully initialized module is process-lived.
Raw fixtures use fake worker lifecycles; the trampoline fixture patches only
its own private allocation. These are not game or physical-input tests.

## Provenance

The input and frontend design is derived from the GPL-3.0-or-later C++
`zxtrx/apps/victory-controls` implementation, including its 64-byte context,
build/prologue validation, immutable snapshots, native input bridge, and
status conventions. This prototype removes the graphics hooks and adds a
separate operator-controlled input lifecycle. Retain the project GPL license
with distributions. MinHook is separately licensed; its original sources,
license, and upstream attribution must remain in `vendor/minhook` and its
license must accompany the package.

No runtime behavior, successful game consumption, or test-bed deployment is
claimed by this prototype document. Game 17900 is outside this prototype's test
scope until the lead coordinates a dedicated window.
