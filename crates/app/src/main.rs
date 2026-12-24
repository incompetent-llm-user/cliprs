#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use std::ffi::OsStr;
use std::process::ExitCode;

use clap::Parser;
use cliprs::cli::{Cli, Command};
use cliprs::logging::{init_logging, install_panic_hook, log_file_path, show_fatal_error_dialog};
use cliprs::single_instance::{acquire_single_instance, SingleInstanceResult};

fn main() -> ExitCode {
    force_english_ui_language();
    let raw_args: Vec<_> = std::env::args_os().skip(1).collect();
    let is_cli = should_attach_parent_console(&raw_args);
    let has_console = maybe_attach_parent_console(is_cli);

    init_logging(has_console);
    install_panic_hook();

    let cli = Cli::parse();
    let is_gui_launch = cli.command.is_none();

    let needs_single_instance = match &cli.command {
        None => true,
        Some(Command::Daemon(args)) => !args.no_tray && args.max_seconds.is_none(),
        Some(_) => false,
    };

    let _single_instance_guard = if needs_single_instance {
        match acquire_single_instance() {
            Ok(SingleInstanceResult::Primary(guard)) => Some(guard),
            Ok(SingleInstanceResult::AlreadyRunning) => {
                tracing::info!("cliprs is already running; exiting duplicate launch cleanly");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "single-instance guard unavailable; continuing startup"
                );
                None
            }
        }
    } else {
        None
    };

    if let Err(err) = run(cli) {
        tracing::error!(error = %err, "cliprs exited with error");
        if is_gui_launch {
            let log_path = log_file_path();
            show_fatal_error_dialog(
                "cliprs error",
                &format!("{err}\n\nDiagnostic log:\n{}", log_path.display()),
            );
        } else {
            eprintln!("Error: {err}");
        }
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn run(cli: Cli) -> cliprs::Result<()> {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(cliprs::AppConfig::default_config_path);
    let config = cliprs::AppConfig::load_or_default(&config_path)?;

    cliprs::cli::execute(cli, config, config_path)
}

/// Returns `true` when the raw command-line arguments invoke a CLI subcommand (`test-capture`,
/// `info`, `trim`, `compress`, `upload`, `daemon`, `help`), `--help` / `--version`, or any
/// unrecognized flag — i.e., anything other than a GUI or `--minimized` autostart launch.
fn should_attach_parent_console<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let Some(text) = arg.as_ref().to_str() else {
            return true;
        };

        match text {
            "--minimized" => continue,
            "--config" | "-c" => {
                // Skip the paired config path argument (if missing, let clap print usage).
                if iter.next().is_none() {
                    return true;
                }
            }
            s if s.starts_with("--config=") => continue,
            _ => return true,
        }
    }
    false
}

/// Request en-US (`en-US` / `0x0409`) diagnostic messages for Windows API / COM / Media
/// Foundation errors across all threads so CLI and log output stay in English regardless of OS
/// display language.
fn force_english_ui_language() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Globalization::{
            SetProcessPreferredUILanguages, SetThreadUILanguage, MUI_LANGUAGE_NAME,
        };
        use windows_core::PCWSTR;
        // Double-NUL-terminated multi-string: "en-US\0\0".
        let langs: [u16; 7] = [
            b'e' as u16,
            b'n' as u16,
            b'-' as u16,
            b'U' as u16,
            b'S' as u16,
            0,
            0,
        ];
        // SAFETY: Standard Win32 calls selecting en-US for process-wide and main-thread
        // `FormatMessageW` lookups; harmless no-op if en-US language resources are absent.
        unsafe {
            let _ = SetProcessPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                PCWSTR::from_raw(langs.as_ptr()),
                None,
            );
            let _ = SetThreadUILanguage(0x0409);
        }
    }
}

/// Attach to the parent PowerShell/CMD console on Windows release GUI-subsystem builds when CLI
/// subcommands or `--help` / `--version` are invoked, returning whether `stderr` should also
/// receive log output.
fn maybe_attach_parent_console(is_cli: bool) -> bool {
    #[cfg(all(not(debug_assertions), target_os = "windows"))]
    {
        if !is_cli {
            return false;
        }
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        // SAFETY: Attaching to the parent process's console (if present) is a standard Win32
        // call allowing GUI-subsystem binaries to print CLI output when run from a terminal.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS).is_ok() }
    }

    #[cfg(not(all(not(debug_assertions), target_os = "windows")))]
    {
        let _ = is_cli;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_and_autostart_launches_do_not_attach_parent_console() {
        assert!(!should_attach_parent_console(Vec::<&str>::new()));
        assert!(!should_attach_parent_console(["--minimized"]));
        assert!(!should_attach_parent_console(["--config", "custom.toml"]));
        assert!(!should_attach_parent_console([
            "-c",
            "custom.toml",
            "--minimized"
        ]));
        assert!(!should_attach_parent_console([
            "--config=custom.toml",
            "--minimized"
        ]));
    }

    #[test]
    fn cli_subcommands_and_help_attach_parent_console() {
        for argv in [
            vec!["info"],
            vec!["test-capture", "--seconds", "5"],
            vec!["trim", "clip.mp4", "--start", "1", "--end", "5"],
            vec!["compress", "clip.mp4"],
            vec!["upload", "clip.mp4"],
            vec!["daemon", "--no-tray"],
            vec!["--help"],
            vec!["-h"],
            vec!["--version"],
            vec!["-V"],
            vec!["--config", "custom.toml", "info"],
            vec!["--config"],
            vec!["--unknown"],
        ] {
            assert!(
                should_attach_parent_console(&argv),
                "expected console attach for args: {argv:?}"
            );
        }
    }
}
