//! `omniphony-tracker`: reads a head tracker and outputs head orientation.
//!
//! Made to run as a child process of the engine with `--output stdio` (so
//! the Bluetooth stack is never linked into the engine), which reads the
//! line protocol described in `README.md`. `--output osc` is for standalone
//! use.

mod cli;
mod lines;
#[cfg(feature = "nx")]
mod nx;
mod output;
mod pipe;
mod pose;
mod shutdown;
mod sony;

#[cfg(feature = "nx")]
use std::io::Write as _;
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
        #[cfg(feature = "nx")]
        other => match diagnostics(other) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                error!("{e:#}");
                ExitCode::FAILURE
            }
        },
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
        #[cfg(feature = "nx")]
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
fn spawn_recenter_reader(flag: Arc<AtomicBool>) {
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
                            flag.store(true, Ordering::Relaxed);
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

/// How long an interrupted diagnostic has to release its link.
#[cfg(feature = "nx")]
const DIAGNOSTIC_GRACE: Duration = Duration::from_secs(3);

#[cfg(feature = "nx")]
fn diagnostics(command: cli::Command) -> Result<()> {
    use anyhow::Context as _;
    use nx::ble::{self, gatt};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    // Ctrl-C abandons the command, which drops the link it opened.
    let shutdown = Shutdown::new().with_exit_deadline(DIAGNOSTIC_GRACE);
    shutdown.install_signal_handler();
    // A reader gone is noticed when it goes, not at the next line printed
    // (the end of a measurement window, up to an hour away): the command is
    // abandoned like on Ctrl-C, which drops the link it opened.
    shutdown.watch_stdout_closed();
    let stop = &shutdown;
    rt.block_on(async move {
        match command {
            cli::Command::Run(_) => unreachable!("handled by run()"),
            cli::Command::Scan(args) => {
                let devices =
                    ble::interruptible(stop, ble::scan(Duration::from_secs(args.secs))).await?;
                print_scan(&devices)?;
            }
            cli::Command::Battery(args) => {
                let p = ble::connect_raw(&args.connect_options(), stop).await?;
                // A read over a link lost meanwhile fails like one a flat
                // battery refuses: not to be reported as that.
                let read = async {
                    let battery = ble::read_battery(&p.peripheral).await;
                    p.link_up().await?;
                    Ok(battery)
                };
                let battery = ble::interruptible(stop, read).await;
                p.close().await;
                let battery = battery?;
                writeln!(
                    std::io::stdout(),
                    "{} battery: {battery}",
                    ble::device_address(&p.peripheral)
                )?;
            }
            cli::Command::Gatt(args) => gatt::dump(&args.connect_options(), stop).await?,
            cli::Command::Probe(args) => {
                let action = if let Some(spec) = args.sweep.as_deref() {
                    gatt::ProbeAction::Sweep(parse_rate_list(spec)?)
                } else if args.stop {
                    gatt::ProbeAction::Stop
                } else if let Some(hz) = args.rate {
                    gatt::ProbeAction::Rate(hz)
                } else if let Some(cmd) = args.cmd {
                    gatt::ProbeAction::Raw(cmd.0)
                } else {
                    anyhow::bail!(
                        "specify one of --rate <hz>, --stop, --cmd <hex>, or --sweep <spec>"
                    );
                };
                gatt::probe(&args.device.connect_options(), action, args.secs, stop).await?;
            }
            cli::Command::Kick(args) => {
                gatt::kick(
                    &args.device.connect_options(),
                    args.secs,
                    !args.no_rearm,
                    stop,
                )
                .await?
            }
        }
        Ok(())
    })
}

/// Pretty-print the result of a BLE scan.
#[cfg(feature = "nx")]
fn print_scan(devices: &[nx::ble::ScannedDevice]) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    if devices.is_empty() {
        return writeln!(
            out,
            "No BLE devices found. Is Bluetooth powered on? (see README.md)"
        );
    }
    writeln!(out, "{:<20} {:>5}  {:<28}", "ADDRESS", "RSSI", "NAME")?;
    for d in devices {
        let name = d.name.clone().unwrap_or_else(|| "(unknown)".into());
        let marker = if d.is_nx { "  <-- Nx tracker" } else { "" };
        writeln!(
            out,
            "{:<20} {:>5}  {:<28} {}",
            d.address,
            scan_signal(d.rssi, d.connected),
            name,
            marker
        )?;
    }
    Ok(())
}

/// The RSSI column of `scan`: the signal strength when the stack reports
/// one, `link` for a connection that is confirmed and has none, and `?` for
/// a device heard without one. A missing signal strength alone says nothing
/// about a connection.
#[cfg(feature = "nx")]
fn scan_signal(rssi: Option<i16>, connected: bool) -> String {
    match (rssi, connected) {
        (Some(r), _) => r.to_string(),
        (None, true) => "link".into(),
        (None, false) => "?".into(),
    }
}

/// Parse a `probe --sweep` spec: a comma list ("50,60,70") or a range
/// ("lo:hi:step", e.g. "50:100:5") of notification rates in Hz.
#[cfg(feature = "nx")]
fn parse_rate_list(spec: &str) -> Result<Vec<u32>> {
    use anyhow::Context as _;
    if let Some((lo, rest)) = spec.split_once(':') {
        let (hi, step) = rest
            .split_once(':')
            .context("range must be lo:hi:step, e.g. 50:100:5")?;
        let lo: u32 = lo.trim().parse().context("range lo")?;
        let hi: u32 = hi.trim().parse().context("range hi")?;
        let step: u32 = step.trim().parse().context("range step")?;
        anyhow::ensure!(step > 0 && hi >= lo, "range needs step > 0 and hi >= lo");
        let count = u64::from((hi - lo) / step) + 1;
        anyhow::ensure!(
            count <= MAX_SWEEP as u64,
            "a sweep of {count} rates is too long (at most {MAX_SWEEP})"
        );
        Ok((lo..=hi).step_by(step as usize).collect())
    } else {
        let rates = spec
            .split(',')
            .map(|t| {
                let t = t.trim();
                t.parse::<u32>()
                    .with_context(|| format!("{t:?} is not a rate in Hz"))
            })
            .collect::<Result<Vec<u32>>>()?;
        anyhow::ensure!(
            rates.len() <= MAX_SWEEP,
            "a sweep of {} rates is too long (at most {MAX_SWEEP})",
            rates.len()
        );
        Ok(rates)
    }
}

/// Most rates one sweep measures (each takes `--secs` on one connection).
#[cfg(feature = "nx")]
const MAX_SWEEP: usize = 64;

#[cfg(all(test, feature = "nx"))]
mod tests {
    use super::*;

    /// `link` only for a confirmed connection: a device heard without a
    /// signal strength (CoreBluetooth records such discoveries) is not one.
    #[test]
    fn scan_prints_link_only_for_a_confirmed_connection() {
        assert_eq!(scan_signal(Some(-50), false), "-50");
        assert_eq!(scan_signal(Some(-50), true), "-50");
        assert_eq!(scan_signal(None, true), "link");
        assert_eq!(scan_signal(None, false), "?");
    }

    #[test]
    fn rate_lists_and_ranges() {
        assert_eq!(parse_rate_list("50,60, 70").unwrap(), vec![50, 60, 70]);
        assert_eq!(parse_rate_list("50:60:5").unwrap(), vec![50, 55, 60]);
        assert_eq!(parse_rate_list(" 50 ").unwrap(), vec![50]);
        assert_eq!(parse_rate_list("7:7:1").unwrap(), vec![7]);
        assert!(parse_rate_list("60:50:5").is_err());
    }

    /// A sweep measures at least one rate, and every element is one: a spec
    /// that names none (an empty shell variable, a stray comma) is refused
    /// before any Bluetooth work, not run as a sweep of nothing or of less.
    #[test]
    fn a_sweep_that_names_no_rate_or_too_many_is_refused() {
        for spec in [
            "", " ", ",", " , ", "50,", ",50", "50,,60", "50;60", "-5", "5.5", "::", "50:60:0",
            "50:60", "50:60:", ":60:5", "a:b:c",
        ] {
            assert!(parse_rate_list(spec).is_err(), "{spec:?} should be refused");
        }
        // Bounded: neither an hour-long run nor a list that fills the memory.
        assert!(parse_rate_list("0:4294967295:1").is_err());
        assert!(parse_rate_list("1:65:1").is_err());
        assert_eq!(parse_rate_list("1:64:1").unwrap().len(), 64);
        let long = vec!["50"; 65].join(",");
        assert!(parse_rate_list(&long).is_err());
    }

    #[test]
    fn start_command_is_rate_le_then_enable() {
        assert_eq!(nx::ble::uuids::start_cmd(50), [0x32, 0, 0, 0, 1]);
        assert_eq!(nx::ble::uuids::start_cmd(100), [100, 0, 0, 0, 1]);
    }
}
