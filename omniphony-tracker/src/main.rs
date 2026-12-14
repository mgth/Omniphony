//! `omniphony-tracker`: reads a head tracker and outputs head orientation.
//!
//! Made to run as a child process of the engine with `--output stdio` (so
//! the Bluetooth stack is never linked into the engine), which reads the
//! line protocol described in `README.md`. `--output osc` is for standalone
//! use.

mod cli;
mod lines;
#[cfg(all(feature = "nx", any(target_os = "linux", windows, target_os = "macos")))]
mod nx;
mod output;
mod pipe;
mod pose;
mod shutdown;
mod sony;

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use tracing::error;

use cli::{OutputKind, RunArgs, Source};
use output::{OscSettings, Output, Recenter, State};
use shutdown::Shutdown;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    cli::init_logging(cli.verbose);

    let code = match cli.command {
        cli::Command::Run(args) => run(args),
    };
    cli::drain_logs();
    code
}

/// How long a requested shutdown may take before the process exits regardless
/// (see `shutdown.rs`): time for an orderly BLE disconnect, while bounding a
/// backend call that never returns. Matters most in stdio mode, where the
/// engine is the only supervisor and may already be gone.
/// Below the engine supervisor's stop grace (`STOP_GRACE`), after which it
/// kills the helper: checked by the test below.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1000);

fn run(args: RunArgs) -> ExitCode {
    let shutdown = Shutdown::new().with_exit_deadline(SHUTDOWN_GRACE);
    shutdown.install_signal_handler();

    let mut out = match args.output {
        OutputKind::Stdio => {
            // The engine holds the write end of our stdin: EOF means it is gone.
            shutdown.watch_stdin_eof();
            // And it reads our stdout: a reader gone means nobody listens.
            shutdown.watch_stdout_closed();
            match Output::stdio(shutdown.clone()) {
                Ok(out) => out,
                Err(e) => {
                    error!("{e:#}");
                    return ExitCode::FAILURE;
                }
            }
        }
        OutputKind::Osc => {
            let recenter = Arc::new(Recenter::default());
            spawn_recenter_reader(Arc::clone(&recenter));
            let settings = OscSettings {
                target: args.osc_target.clone(),
                address: args.osc_address.clone(),
                max_hz: args.max_hz,
                smoothing: args.smoothing,
                recenter_on_start: args.recenter_on_start,
            };
            match Output::osc(&settings, recenter) {
                Ok(out) => {
                    tracing::info!(
                        "press Enter to recenter (forward = current heading); Ctrl-C to stop"
                    );
                    out
                }
                Err(e) => {
                    error!("{e:#}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    out.update(|_| {}); // `starting`

    let ran = run_source(&args, &mut out, &shutdown);
    if let Err(e) = &ran {
        let message = format!("{e:#}");
        error!("{message}");
        out.set_state(State::Error, Some(message));
    }
    // The last lines are written here: a failure to write them is known
    // only after it, and decides the exit code like an earlier one.
    drop(out);
    if ran.is_err() || shutdown.failed() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn run_source(args: &RunArgs, out: &mut Output, shutdown: &Shutdown) -> Result<()> {
    match args.source {
        // Hidden test source: stands in for a backend call that never returns
        // and never polls the shutdown flag (tests/stdio.rs).
        Source::Stall => loop {
            std::thread::park();
        },
        Source::Sony => sony::run(args.sony_port, out, shutdown),
        #[cfg(all(feature = "nx", any(target_os = "linux", windows, target_os = "macos")))]
        Source::Nx => {
            // Parsed once, before any search: a malformed address is an
            // error now, not a tracker that is never found.
            let address = args.nx.address.as_deref().map(str::parse).transpose()?;
            let opts = nx::ble::ConnectOptions {
                address,
                name_contains: args.nx.name.clone(),
                scan_secs: args.nx.scan_secs,
                rate_hz: args.nx.rate,
            };
            nx::run(&opts, out, shutdown)
        }
        #[cfg(not(all(feature = "nx", any(target_os = "linux", windows, target_os = "macos"))))]
        Source::Nx => {
            let _ = (
                &args.nx.address,
                &args.nx.name,
                args.nx.scan_secs,
                args.nx.rate,
            );
            anyhow::bail!(NX_UNAVAILABLE)
        }
    }
}

/// Why `--source nx` ends at once in this build: reported as the `error`
/// status, like any other fatal error.
#[cfg(not(all(feature = "nx", any(target_os = "linux", windows, target_os = "macos"))))]
const NX_UNAVAILABLE: &str = if cfg!(any(target_os = "linux", windows, target_os = "macos")) {
    "this build has no Bluetooth support (built without the `nx` feature)"
} else {
    "Bluetooth source not available on this platform in this build"
};

/// Background thread for `--output osc`: each line on stdin requests a
/// recenter. EOF only stops the reader (standalone runs may have no stdin).
///
/// Only the newline matters, so the input is scanned in fixed chunks: a
/// line of any length costs no memory, and bytes that are no text do not
/// end the reader.
///
/// Started from a job-controlling shell with `&`, the helper is in the
/// background of a terminal: reading it would stop the whole process
/// (`SIGTTIN`), tracking included, and so would logging to it when the
/// terminal is set to stop background output (`SIGTTOU`, `stty tostop`).
/// Both signals are ignored: the read then fails instead, and the reader
/// tries again later (Enter works once the helper is brought to the
/// foreground); the log is written. A pipe is read as before.
fn spawn_recenter_reader(recenter: Arc<Recenter>) {
    #[cfg(unix)]
    // SAFETY: sets two signals' disposition to "ignore", before the thread
    // that reads the terminal exists.
    unsafe {
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
    }
    let _ = std::thread::Builder::new()
        .name("recenter-stdin".into())
        .spawn(move || {
            let mut chunk = [0_u8; 256];
            loop {
                match pipe::read_stdin(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        if chunk[..read].contains(&b'\n') {
                            recenter.ask();
                        }
                    }
                    Err(e) if background_terminal_read(&e) => {
                        std::thread::sleep(BACKGROUND_RETRY);
                    }
                    Err(_) => break,
                }
            }
        });
}

/// How often a helper in the background of its terminal looks whether it
/// may read it now.
const BACKGROUND_RETRY: Duration = Duration::from_millis(500);

/// Whether a read of stdin failed because it is a terminal this process is
/// in the background of (`EIO`, with `SIGTTIN` ignored).
fn background_terminal_read(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `isatty` only queries descriptor 0.
        error.raw_os_error() == Some(libc::EIO) && unsafe { libc::isatty(libc::STDIN_FILENO) } == 1
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The engine's supervisor kills a helper still running this long after
    /// closing its stdin (`STOP_GRACE` in its `head_tracker/supervisor.rs`).
    fn engine_stop_grace() -> Duration {
        const SOURCE: &str =
            include_str!("../../omniphony-renderer/orender_engine/src/head_tracker/supervisor.rs");
        const DECLARATION: &str = "const STOP_GRACE: Duration = Duration::from_millis(";
        let at = SOURCE
            .find(DECLARATION)
            .expect("the engine declares STOP_GRACE")
            + DECLARATION.len();
        let millis = SOURCE[at..]
            .split(')')
            .next()
            .and_then(|n| n.trim().parse().ok())
            .expect("STOP_GRACE in milliseconds");
        Duration::from_millis(millis)
    }

    /// The helper's bound on its own shutdown leaves it time to exit before
    /// the engine kills it, a scheduling hiccup's worth to spare: killed, it
    /// would leave a link it made up.
    #[test]
    fn the_shutdown_ends_before_the_engine_kills_the_helper() {
        let margin = Duration::from_millis(150);
        assert!(
            SHUTDOWN_GRACE + margin <= engine_stop_grace(),
            "{SHUTDOWN_GRACE:?} + {margin:?} > {:?}",
            engine_stop_grace()
        );
    }
}
