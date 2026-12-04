//! `omniphony-tracker`: reads a head tracker and outputs head orientation.
//!
//! The engine launches it as a child process with `--output stdio` (so the
//! Bluetooth stack is never linked into the engine) and reads the line
//! protocol described in `README.md`. `--output osc` is for standalone use.

mod cli;
mod lines;
#[cfg(feature = "nx")]
mod nx;
mod output;
mod pose;
mod shutdown;
mod sony;

use std::io::BufRead as _;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use tracing::error;

use cli::{OutputKind, RunArgs, Source};
use output::{OscSettings, Output, State};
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
            let recenter = Arc::new(AtomicBool::new(false));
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

    match run_source(&args, &mut out, &shutdown) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let message = format!("{e:#}");
            error!("{message}");
            out.set_state(State::Error, Some(message));
            ExitCode::FAILURE
        }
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
        #[cfg(feature = "nx")]
        Source::Nx => {
            let opts = nx::ble::ConnectOptions {
                address: args.nx.address.clone(),
                name_contains: args.nx.name.clone(),
                scan_secs: args.nx.scan_secs,
                rate_hz: args.nx.rate,
            };
            nx::run(&opts, out, shutdown)
        }
        #[cfg(not(feature = "nx"))]
        Source::Nx => {
            let _ = (
                &args.nx.address,
                &args.nx.name,
                args.nx.scan_secs,
                args.nx.rate,
            );
            anyhow::bail!("this build has no Bluetooth support (built without the `nx` feature)")
        }
    }
}

/// Background thread for `--output osc`: each line on stdin requests a
/// recenter. EOF only stops the reader (standalone runs may have no stdin).
fn spawn_recenter_reader(flag: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("recenter-stdin".into())
        .spawn(move || {
            for line in std::io::stdin().lock().lines() {
                match line {
                    Ok(_) => flag.store(true, Ordering::Relaxed),
                    Err(_) => break,
                }
            }
        });
}
