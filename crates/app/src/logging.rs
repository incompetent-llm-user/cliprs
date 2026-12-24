//! Persistent file logging, crash backtrace capture, and native fatal error dialogs.
//!
//! Because desktop users launch `cliprs` directly from Start Menu / Applications without an
//! attached terminal, runtime logs are written to `<data_dir>/cliprs/cliprs.log` (truncated on
//! startup when exceeding 5 MiB) and unexpected panics write a diagnostic report to
//! `<data_dir>/cliprs/cliprs-crash.log`.

use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Local;
use parking_lot::Mutex;
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Maximum log file size (5 MiB) before truncating on application startup.
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum crash log size (1 MiB) before truncating on subsequent crashes.
const MAX_CRASH_LOG_BYTES: u64 = 1024 * 1024;

/// Primary runtime log file name inside [`logs_dir`].
pub const LOG_FILE_NAME: &str = "cliprs.log";

/// Crash backtrace log file name inside [`logs_dir`].
pub const CRASH_LOG_FILE_NAME: &str = "cliprs-crash.log";

/// Directory storing persistent runtime and crash logs (`<data_dir>/cliprs`).
pub fn logs_dir() -> PathBuf {
    if let Some(base_dirs) = directories::BaseDirs::new() {
        return base_dirs.data_local_dir().join("cliprs");
    }
    std::env::temp_dir().join("cliprs")
}

/// Full path to the runtime log file (`<data_dir>/cliprs/cliprs.log`).
pub fn log_file_path() -> PathBuf {
    logs_dir().join(LOG_FILE_NAME)
}

/// Full path to the crash report file (`<data_dir>/cliprs/cliprs-crash.log`).
pub fn crash_log_path() -> PathBuf {
    logs_dir().join(CRASH_LOG_FILE_NAME)
}

/// Open `path` for appending logs, creating parent directories and truncating the file first if
/// its existing size exceeds `max_bytes`.
pub fn open_log_file(path: &Path, max_bytes: u64) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let should_truncate = fs::metadata(path)
        .map(|meta| meta.len() > max_bytes)
        .unwrap_or(false);

    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if should_truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }

    opts.open(path)
}

/// Thread-safe `tracing_subscriber` writer backed by a shared log [`File`].
#[derive(Clone)]
struct SharedFileMakeWriter {
    file: Arc<Mutex<File>>,
}

struct SharedFileWriterGuard {
    file: Arc<Mutex<File>>,
}

impl<'a> MakeWriter<'a> for SharedFileMakeWriter {
    type Writer = SharedFileWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        SharedFileWriterGuard {
            file: Arc::clone(&self.file),
        }
    }
}

impl Write for SharedFileWriterGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut file = self.file.lock();
        file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut file = self.file.lock();
        file.flush()
    }
}

/// Initialize global `tracing` logging writing plain-text logs to `<data_dir>/cliprs/cliprs.log`
/// and optionally mirroring formatted output to `stderr` when attached to a console.
///
/// Safe to call even if the log directory is unwritable (degrades gracefully to `stderr`).
pub fn init_logging(also_stderr: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let file_layer = match open_log_file(&log_file_path(), MAX_LOG_FILE_BYTES) {
        Ok(file) => {
            let writer = SharedFileMakeWriter {
                file: Arc::new(Mutex::new(file)),
            };
            Some(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_target(true)
                    .with_writer(writer),
            )
        }
        Err(err) => {
            if also_stderr {
                eprintln!(
                    "cliprs: warning: could not open log file {}: {err}",
                    log_file_path().display()
                );
            }
            None
        }
    };

    let stderr_layer = also_stderr.then(|| {
        tracing_subscriber::fmt::layer()
            .with_target(true)
            .with_writer(io::stderr)
    });

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .try_init();
}

/// Format a human-readable panic / crash diagnostic entry.
pub fn format_crash_report(
    timestamp: &str,
    thread_name: &str,
    location: &str,
    message: &str,
    backtrace: &str,
) -> String {
    format!(
        "=== cliprs crash report ===\n\
         Timestamp : {timestamp}\n\
         Version   : {}\n\
         OS / Arch : {} / {}\n\
         Thread    : {thread_name}\n\
         Location  : {location}\n\
         Message   : {message}\n\
         Backtrace :\n\
         {backtrace}\n\n",
        crate::VERSION,
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

fn extract_panic_message(info: &PanicHookInfo<'_>) -> String {
    panic_payload_message(info.payload())
}

/// Extract a human-readable message from a panic payload (either from
/// [`PanicHookInfo::payload`] or from a [`std::panic::catch_unwind`] error).
pub fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

fn write_crash_report_to(path: &Path, report: &str) -> io::Result<()> {
    let mut file = open_log_file(path, MAX_CRASH_LOG_BYTES)?;
    file.write_all(report.as_bytes())?;
    file.flush()
}

/// Install a process-wide panic hook that writes a full diagnostic crash report and backtrace to
/// `<data_dir>/cliprs/cliprs-crash.log` while preserving any previously registered hook.
///
/// Before writing the report, the hook snapshots the wgpu GPU diagnostic state
/// ([`crate::gpu_diagnostics`]) — device-lost flag, loss reason, uncaptured error
/// count, adapter info — and appends it to the report, so crashes caused by the
/// egui-wgpu 0.38.1 device-loss panic (upstream emilk/egui#8450) are self-explanatory.
/// A one-line correlation entry is also appended directly to `cliprs.log` (via a
/// separate file handle, deliberately not through the tracing subscriber's shared
/// lock, to avoid any deadlock risk inside a panic context).
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let timestamp = Local::now().to_rfc3339();
        let current_thread = std::thread::current();
        let thread_name = current_thread.name().unwrap_or("<unnamed>");
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let message = extract_panic_message(info);
        let backtrace = Backtrace::force_capture().to_string();

        // Snapshot the wgpu device state before writing the crash report.
        let gpu = crate::gpu_diagnostics::snapshot();
        let gpu_section = gpu.crash_report_section(&message, &location);

        let mut report =
            format_crash_report(&timestamp, thread_name, &location, &message, &backtrace);
        report.push_str(&gpu_section);

        let crash_path = crash_log_path();
        let _ = write_crash_report_to(&crash_path, &report);

        // Correlate the panic in the runtime log so cliprs.log alone tells the story.
        // Open in pure append mode (no size-based truncation): at panic time we
        // must never destroy the diagnostic history we are correlating against.
        let correlation = format!(
            "PANIC timestamp={timestamp} thread={thread_name} location={location} \
             message={message:?} gpu_device_lost={} gpu_loss_detail={:?} \
             gpu_uncaptured_errors={} gpu_last_error={:?}\n",
            gpu.device_lost,
            gpu.device_lost_detail,
            gpu.uncaptured_error_count,
            gpu.last_uncaptured_error,
        );
        let append_result = fs::create_dir_all(logs_dir()).and_then(|_| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_file_path())
        });
        if let Ok(mut file) = append_result {
            let _ = file.write_all(correlation.as_bytes());
            let _ = file.flush();
        }

        previous(info);
    }));
}

/// Display a native OS modal error dialog so GUI users never experience a silent startup failure.
///
/// - **Windows**: Win32 `MessageBoxW(..., MB_OK | MB_ICONERROR)`.
/// - **macOS**: `osascript` native critical `display alert` (arguments passed via `argv`, avoiding
///   AppleScript injection).
/// - **Linux / other**: `zenity --error`, falling back to `notify-send -u critical`, then `stderr`.
pub fn show_fatal_error_dialog(title: &str, message: &str) {
    tracing::error!(title = %title, message = %message, "fatal application error");

    #[cfg(target_os = "windows")]
    {
        windows_dialog::show_error_box(title, message);
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};

        let shown = Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display alert (item 1 of argv) message (item 2 of argv) as critical buttons {\"OK\"} default button \"OK\"",
                "-e",
                "end run",
                "--",
            ])
            .arg(title)
            .arg(message)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

        if !shown {
            eprintln!("{title}: {message}");
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        use std::process::{Command, Stdio};

        let zenity_ok = Command::new("zenity")
            .arg("--error")
            .arg(format!("--title={title}"))
            .arg(format!("--text={message}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

        if !zenity_ok {
            let notify_ok = Command::new("notify-send")
                .args(["-u", "critical", "--", title, message])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());

            if !notify_ok {
                eprintln!("{title}: {message}");
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_dialog {
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    use windows_core::PCWSTR;

    pub(super) fn show_error_box(title: &str, message: &str) {
        let title_wide: Vec<u16> = title
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect();
        let message_wide: Vec<u16> = message
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: Both `message_wide` and `title_wide` are valid NUL-terminated UTF-16 buffers
        // living for the entire duration of the modal `MessageBoxW` call.
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(message_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_paths_have_expected_structure() {
        let dir = logs_dir();
        assert_eq!(dir.file_name().and_then(|s| s.to_str()), Some("cliprs"));
        assert_eq!(log_file_path(), dir.join(LOG_FILE_NAME));
        assert_eq!(crash_log_path(), dir.join(CRASH_LOG_FILE_NAME));
    }

    #[test]
    fn open_log_file_truncates_when_exceeding_max_size_and_appends_otherwise() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let path = dir.path().join("nested").join("cliprs.log");

        // Initial open creates file and appends.
        {
            let mut f = open_log_file(&path, 64).expect("open initial log");
            f.write_all(b"line-1\n").expect("write line-1");
            f.flush().expect("flush");
        }
        {
            let mut f = open_log_file(&path, 64).expect("re-open small log");
            f.write_all(b"line-2\n").expect("write line-2");
            f.flush().expect("flush");
        }
        let content = fs::read_to_string(&path).expect("read small log");
        assert_eq!(content, "line-1\nline-2\n");

        // Exceed max_bytes (64), then re-open -> must truncate cleanly.
        {
            let mut f = open_log_file(&path, 64).expect("open for bloat");
            f.write_all(&[b'x'; 128]).expect("write bloat");
            f.flush().expect("flush");
        }
        assert!(fs::metadata(&path).expect("meta").len() > 64);

        {
            let mut f = open_log_file(&path, 64).expect("re-open oversized log");
            f.write_all(b"fresh-start\n").expect("write fresh");
            f.flush().expect("flush");
        }
        let truncated = fs::read_to_string(&path).expect("read truncated log");
        assert_eq!(truncated, "fresh-start\n");
    }

    #[test]
    fn crash_report_formats_and_writes_cleanly() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let crash_path = dir.path().join("cliprs-crash.log");

        let report = format_crash_report(
            "2026-12-16T15:00:00Z",
            "main",
            "crates/app/src/main.rs:42:5",
            "synthetic panic test",
            "   0: cliprs::main",
        );
        assert!(report.contains("cliprs crash report"));
        assert!(report.contains(crate::VERSION));
        assert!(report.contains("synthetic panic test"));
        assert!(report.contains("crates/app/src/main.rs:42:5"));

        write_crash_report_to(&crash_path, &report).expect("write crash report");
        let stored = fs::read_to_string(&crash_path).expect("read crash report");
        assert_eq!(stored, report);
    }
}
