# Project tools

Use the canonical `tools/` checkout for maintained scripts. Keep trial
arguments, templates, receipts and collected outputs in each run's evidence
folder. A deployed copy is a frozen package, not a second source of truth.
Record the source revision and file hashes before staging the next package.

| Need | Maintained entrypoint | Scope |
| --- | --- | --- |
| Cargo checks, builds and tests | [build.ps1](build.ps1) | Shared build gate across worktrees and exports: at most four Cargo builds at once, two jobs each. `dev` is unoptimized. `release` and `diag` are optimized. |
| Bed requests and deployment | [bed.ps1](bed.ps1), [agent.ps1](agent.ps1) | Use the real lane identity and a bounded lease. See [bed guide](../docs/testbed.md). |
| Default manual launch | [lab/Play-VIctory.cmd](lab/Play-VIctory.cmd) | Starts the installed app pair. Use an explicit pinned executable for comparison runs. |
| Owned child lifecycle | [lab/owned-process.ps1](lab/owned-process.ps1) | Dot-source quoting, isolated child launch, owned-handle cleanup, and atomic receipts. The caller owns lease and executable validation. |
| Menu detection and matched input | [measure-menu-ready.ps1](measure-menu-ready.ps1) | Use exact expected executable and launch identity. See [menu guide](../docs/menu-readiness.md). |
| Motion and replay | [lab/capture-motion.ps1](lab/capture-motion.ps1), [lab/anomaly-replay.py](lab/anomaly-replay.py) | Capture finite frames tied to the owned process. Index saved frames, log excerpts and failure fingerprints offline. |
| Quantitative trial summary | [analysis/summarize-trial.ps1](analysis/summarize-trial.ps1) | Summarize same-run FPS and frame-time log samples for an explicit window. Report capture cadence separately. Sparse samples support sample means, with no frame-time percentiles. |
| Thread stacks | [lab/capture-thread-stacks.ps1](lab/capture-thread-stacks.ps1) | Use the documented capture boundaries and exact run identity. See [profiling guide](../docs/cpu-profiling.md). |

`start-eye-trial.ps1` is an eye-test entrypoint. In the source tree it loads
`lab/owned-process.ps1`. For a new bed package, place `start-eye-trial.ps1`
and `owned-process.ps1` in the same directory. Record both hashes, and keep
the other exact inputs and menu helper required by the trial.

The shared extraction is checked with `tests/test-eye-launch.ps1` under
Windows PowerShell 5.1 and PowerShell 7. It exercises the deployed directory
layout, real local child argv/environment, cleanup, and exact executable
refusal. It does not qualify a new build or a new bed package by itself.
`Wait-LabOwnedExit` accepts the caller's owned process and remaining wait
budget, returns its confirmed exit code, and refuses an unverified code.
For file-backed `Start-Process -PassThru` children, pin `Handle` immediately
after launch and retain that same process object for wait and cleanup.

`lab/start-motion-trial.ps1` is a fixed F736 control harness with a pinned
older common launcher and menu helper. Keep its existing frozen inputs
together. Do not substitute the current two-file eye package into that
pinned experiment without requalifying the package and updating its pins.

Reusable fixes belong in the maintained script above. Keep a special
wrapper only when it expresses a test-specific sequence or constraint.
Transition it on the next package after exercising its affected path, and
retire an old copy only after the run and its evidence references are closed.
Use the [crew evidence rules](../docs/CREW.md) for test verdicts.

For routine checks use `tools/build.ps1 -Action check -Package victory`.
Pass extra switches as an array, for example `-CargoArgs @('--locked')`.
An occupied gate returns 75 unless it clears within your explicit
`-WaitSeconds` budget. An already running Cargo or rustc outside the gate
also returns 75. Cargo's exit code passes through. Direct Cargo still
works with a two-job default. Use the wrapper for shared work so separate
checkouts do not compile at the same time. Use an explicit optimized profile
for runtime performance comparisons.
For an exported overlay build, check source timestamp freshness and verify
the expected marker in the executed binary. Matching source hashes alone
cannot show that Cargo rebuilt the overlay.
