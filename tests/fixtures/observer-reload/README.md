# Observer processing reload fixture

This Windows-only disposable-process fixture loads the real observer once and
routes an isolated `ProcessBatch` function through the existing API reload
gate. It exercises real observer report/drain, manually polled payload changes,
in-flight old-call completion before the next batch call, rejection retention,
empty descriptor restoration and final observer counter deltas.

The callback table, capture code, native observer queue and counter state stay
resident for process lifetime. This fixture does not reload the observer DLL,
prove automatic runner polling, establish safe unload, exercise production
`frame_report`/`DRAINED`, or prove game, GPU or memory-path coverage. It is a
test-only processing function, not a production observer ABI or broker.

`observer_backend_auto.rs` is a separate test process with a timed 250 ms
host-owned poll loop and one synchronous consumer. A controller may publish
payloads and then create `STOP` in `OBSERVER_RELOAD_WATCH_DIR`; the test
prints flushed PID, sequence, processed result and stable gate samples. It is
not the production runner's polling loop and does not replace the observer.

Build the four payloads with `build.ps1 -OutputDirectory <isolated-directory>`.
Build the host with `cargo test --locked --offline -p victory-hle --test
observer_backend_reload --no-run`. Run it with `--ignored` in a fresh child
process with `OBSERVER_RELOAD_FIXTURES` naming that directory and `VIDISCRETE_INTERCEPT_DLL`
naming the absolute observer DLL. A separate runner must pin and record the
host, fixture and observer hashes and enforce a bounded process timeout.
