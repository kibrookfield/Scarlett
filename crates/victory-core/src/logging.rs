//! One tracing setup for every binary.
//!
//! Filter with `VICTORY_LOG` (falls back to `RUST_LOG`), e.g.
//! `VICTORY_LOG=victory_loader=trace,info`. Debug and trace output exist
//! only in builds with the `diagnostics` feature; a plain release build
//! logs info and above whatever the filter asks for.
//!
//! Lines read `<utc> <LEVEL> <os thread id> <target>: <event> k=v ...`.
//! Two INFO targets are off unless the filter names them: `stats`, periodic
//! aggregates, and `detail`, one line per hot-path event
//! (e.g. `VICTORY_LOG=info,stats=info,detail=info`).
//!
//! `VICTORY_LOG_FILE=<path>`: every line is added to that file too, without
//! colours (`victory play` names one for each start).
//! File output is buffered up to 64 KiB and flushed every three seconds while
//! events flow. Warnings/errors flush immediately. Keep the returned guard
//! alive until shutdown to flush the final tail; forced termination can lose it.

use std::io::{BufWriter, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

const COOLDOWN: Duration = Duration::from_secs(3);
static FILE: std::sync::OnceLock<FileLog> = std::sync::OnceLock::new();

struct BufferedLog {
    file: BufWriter<std::fs::File>,
    flushed: Instant,
}

impl BufferedLog {
    fn flush(&mut self) -> std::io::Result<()> {
        self.flushed = Instant::now();
        self.file.flush()
    }
}

#[derive(Clone)]
struct FileLog(Arc<Mutex<BufferedLog>>);

impl FileLog {
    fn new(file: std::fs::File) -> Self {
        Self(Arc::new(Mutex::new(BufferedLog {
            file: BufWriter::with_capacity(64 * 1024, file),
            flushed: Instant::now(),
        })))
    }

    fn writer(&self, immediate: bool) -> FileWriter<'_> {
        FileWriter { log: self.0.lock().unwrap_or_else(|e| e.into_inner()), immediate }
    }
}

struct FileWriter<'a> {
    log: MutexGuard<'a, BufferedLog>,
    immediate: bool,
}

impl Write for FileWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.log.file.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.log.flush()
    }
}

impl Drop for FileWriter<'_> {
    fn drop(&mut self) {
        if (self.immediate || self.log.flushed.elapsed() >= COOLDOWN)
            && let Err(error) = self.log.flush()
        {
            eprintln!("VICTORY_LOG_FILE: flush failed ({error})");
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileLog {
    type Writer = FileWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        self.writer(false)
    }

    fn make_writer_for(&'a self, metadata: &tracing::Metadata<'_>) -> Self::Writer {
        self.writer(*metadata.level() <= tracing::Level::WARN)
    }
}

/// Flushes the file tail on normal exit. It does not alter console output.
#[must_use = "retain the logging guard until shutdown to flush buffered file output"]
pub struct LoggingGuard(Option<FileLog>);

impl Drop for LoggingGuard {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            drop(file.writer(true));
        }
    }
}

/// Flush before an intentional process exit that bypasses Rust destructors.
pub fn flush() {
    if let Some(file) = FILE.get() {
        drop(file.writer(true));
    }
}

#[cfg(windows)]
extern "C" fn flush_at_exit() {
    flush();
}

/// Targets that stay off unless the filter names them.
const OPT_IN: [&str; 2] = ["stats", "detail"];

/// Directives with each [`OPT_IN`] target switched off unless they name it.
fn with_opt_in_defaults(directives: &str) -> String {

    let named = |target: &str| directives.split(',').any(|d| d.trim().split(['=', '[']).next() == Some(target));
    OPT_IN.iter().filter(|t| !named(t)).fold(directives.to_owned(), |all, t| format!("{all},{t}=off"))
}

#[cfg(windows)]
fn thread_id() -> u32 {

    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }
    // SAFETY: no arguments, no preconditions.
    unsafe { GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn thread_id() -> u32 {
    0
}

/// `<utc> <LEVEL> <tid> <target>: <fields>`; the OS thread id matches ETW,
/// dumps and debuggers.
struct Line;

impl<S, N> FormatEvent<S, N> for Line
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &tracing::Event<'_>) -> std::fmt::Result {

        let meta = event.metadata();
        SystemTime.format_time(&mut writer)?;
        write!(writer, " {:>5} {:>5} {}: ", meta.level(), thread_id(), meta.target())?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

pub fn init(default_level: &str) -> LoggingGuard {
    let directives = std::env::var("VICTORY_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .filter(|v| EnvFilter::try_new(v).is_ok())
        .unwrap_or_else(|| default_level.to_owned());
    let filter = EnvFilter::new(with_opt_in_defaults(&directives));
    // (Opened again right after it was made: a virus scanner may hold a new
    // file for a moment, so a refusal is tried again a few times.)
    let open = |path: &std::ffi::OsString| {
        let mut tries = 0;
        loop {
            match std::fs::OpenOptions::new().create(true).append(true).open(path) {
                Ok(file) => return Some(file),
                Err(_) if tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    eprintln!("VICTORY_LOG_FILE: no log file ({e}); this run logs to this window only");
                    return None;
                }
            }
        }
    };
    let writer = std::env::var_os("VICTORY_LOG_FILE")
        .filter(|path| !path.is_empty())
        .and_then(|path| open(&path))
        .map(FileLog::new);
    let guard = LoggingGuard(writer.clone());
    let file = writer.map(|writer| {
        tracing_subscriber::fmt::layer()
            .event_format(Line)
            .with_ansi(false)
            .with_writer(writer)
    });
    let installed = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(Line)
                .with_writer(std::io::stderr),
        )
        .with(file)
        .try_init().is_ok();
    if installed && let Some(file) = &guard.0 {
        if FILE.set(file.clone()).is_ok() {
            #[cfg(windows)]
            {
                unsafe extern "C" {
                    fn atexit(callback: extern "C" fn()) -> i32;
                }
                // Register before loader cleanup: CRT callbacks run in reverse
                // order, so its final events flush even when Rust main never returns.
                // SAFETY: the callback and FILE both have process lifetime.
                if unsafe { atexit(flush_at_exit) } != 0 {
                    eprintln!("VICTORY_LOG_FILE: could not register CRT shutdown flush");
                }
            }
        }
    }
    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn native_crt_exit_flushes_later_cleanup_events() {
        unsafe extern "C" {
            fn atexit(callback: extern "C" fn()) -> i32;
            fn exit(code: i32) -> !;
        }
        extern "C" fn cleanup() {
            tracing::info!("native cleanup tail");
        }
        if std::env::var_os("VICTORY_LOG_TEST_CRT_CHILD").is_some() {
            let _guard = init("info");
            tracing::info!("native exit pending tail");
            // The loader registers its cleanup after logging initialization.
            // SAFETY: the callback has process lifetime and the CRT ends this child.
            unsafe {
                assert_eq!(atexit(cleanup), 0);
                exit(23);
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("crt-exit.log");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "logging::tests::native_crt_exit_flushes_later_cleanup_events"])
            .env("VICTORY_LOG_TEST_CRT_CHILD", "1")
            .env("VICTORY_LOG_FILE", &path)
            .env("VICTORY_LOG", "info")
            .status().unwrap();
        assert_eq!(status.code(), Some(23));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("native exit pending tail") && text.contains("native cleanup tail"));
    }

    #[test]
    fn intentional_exit_flushes_without_dropping_the_guard() {
        if std::env::var_os("VICTORY_LOG_TEST_CHILD").is_some() {
            let _guard = init("info");
            tracing::info!("intentional exit tail");
            flush();
            std::process::exit(23);
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("exit.log");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "logging::tests::intentional_exit_flushes_without_dropping_the_guard"])
            .env("VICTORY_LOG_TEST_CHILD", "1")
            .env("VICTORY_LOG_FILE", &path)
            .env("VICTORY_LOG", "info")
            .status().unwrap();
        assert_eq!(status.code(), Some(23));
        assert!(std::fs::read_to_string(path).unwrap().contains("intentional exit tail"));
    }

    #[test]
    fn file_events_wait_for_cooldown_and_shutdown_flushes_the_tail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.log");
        let writer = FileLog::new(std::fs::File::create(&path).unwrap());
        let guard = LoggingGuard(Some(writer.clone()));
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(writer.clone()).finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("first buffered event");
            assert!(std::fs::read(&path).unwrap().is_empty());
            writer.0.lock().unwrap().flushed = Instant::now() - COOLDOWN;
            tracing::info!("cooldown event");
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("first buffered event") && text.contains("cooldown event"));
            tracing::info!("shutdown tail");
            assert!(!std::fs::read_to_string(&path).unwrap().contains("shutdown tail"));
        });
        drop(guard);
        assert!(std::fs::read_to_string(&path).unwrap().contains("shutdown tail"));
    }

    #[test]
    fn opt_in_targets_are_off_unless_named() {
        assert_eq!(with_opt_in_defaults("info"), "info,stats=off,detail=off");
        assert_eq!(with_opt_in_defaults("info,stats=info"), "info,stats=info,detail=off");
        assert_eq!(with_opt_in_defaults("detail=info,stats=info,warn"), "detail=info,stats=info,warn");
        assert_eq!(with_opt_in_defaults("info,statsx=info"), "info,statsx=info,stats=off,detail=off");
    }

    #[test]
    fn line_format_is_level_thread_target_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("line.log");
        let writer = FileLog::new(std::fs::File::create(&path).unwrap());
        let guard = LoggingGuard(Some(writer.clone()));
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().event_format(Line).with_ansi(false).with_writer(writer));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "victory_gpu::host", hr = "0x887a0005", count = 3, "device.removed");
        });
        drop(guard);
        let text = std::fs::read_to_string(path).unwrap();
        let tail = format!(" WARN {:>5} victory_gpu::host: device.removed hr=\"0x887a0005\" count=3
", thread_id());
        assert!(text.ends_with(&tail), "{text:?}");
    }

    #[test]
    fn warnings_flush_pending_info_and_the_warning_immediately() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("events.log");
        let writer = FileLog::new(std::fs::File::create(&path).unwrap());
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(writer).finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("pending info");
            tracing::warn!("immediate warning");
        });
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("pending info") && text.contains("immediate warning"));
    }
}
