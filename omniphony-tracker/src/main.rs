//! `omniphony-tracker`: reads a head tracker and outputs head orientation.
//!
//! The engine launches it as a child process with `--output stdio` (so the
//! Bluetooth stack is never linked into the engine) and reads the line
//! protocol described in `README.md`. `--output osc` is for standalone use.

mod cli;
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

use anyhow::Result;
use clap::Parser;
use tracing::error;

use cli::{OutputKind, RunArgs, Source};
use output::{OscSettings, Output, State};
use shutdown::Shutdown;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    cli::init_logging(cli.verbose);

    match cli.command {
        cli::Command::Run(args) => run(args),
        #[cfg(feature = "nx")]
        other => match diagnostics(other) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                error!("{e:#}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run(args: RunArgs) -> ExitCode {
    let shutdown = Shutdown::new();
    shutdown.install_signal_handler();

    let mut out = match args.output {
        OutputKind::Stdio => {
            // The engine holds the write end of our stdin: EOF means it is gone.
            shutdown.watch_stdin_eof();
            Output::stdio(shutdown.clone())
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
            match Output::osc(&settings, recenter, shutdown.clone()) {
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

#[cfg(feature = "nx")]
fn diagnostics(command: cli::Command) -> Result<()> {
    use anyhow::Context as _;
    use nx::ble::{self, gatt};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    rt.block_on(async move {
        match command {
            cli::Command::Run(_) => unreachable!("handled by run()"),
            cli::Command::Scan(args) => {
                let devices = ble::scan(std::time::Duration::from_secs(args.secs)).await?;
                print_scan(&devices);
            }
            cli::Command::Battery(args) => {
                use btleplug::api::Peripheral as _;
                let p = ble::connect_raw(&args.connect_options()).await?;
                let battery = ble::read_battery(&p).await;
                println!("{} battery: {battery}", ble::device_address(&p));
                let _ = p.disconnect().await;
            }
            cli::Command::Gatt(args) => gatt::dump(&args.connect_options()).await?,
            cli::Command::Probe(args) => {
                let action = if let Some(spec) = args.sweep.as_deref() {
                    gatt::ProbeAction::Sweep(parse_rate_list(spec)?)
                } else if args.stop {
                    gatt::ProbeAction::Stop
                } else if let Some(hz) = args.rate {
                    gatt::ProbeAction::Rate(hz)
                } else if let Some(hex) = args.cmd.as_deref() {
                    gatt::ProbeAction::Raw(parse_hex(hex)?)
                } else {
                    anyhow::bail!(
                        "specify one of --rate <hz>, --stop, --cmd <hex>, or --sweep <spec>"
                    );
                };
                gatt::probe(&args.device.connect_options(), action, args.secs).await?;
            }
            cli::Command::Kick(args) => {
                gatt::kick(&args.device.connect_options(), args.secs, !args.no_rearm).await?
            }
        }
        Ok(())
    })
}

/// Pretty-print the result of a BLE scan.
#[cfg(feature = "nx")]
fn print_scan(devices: &[nx::ble::ScannedDevice]) {
    if devices.is_empty() {
        println!("No BLE devices found. Is Bluetooth powered on? (see README.md)");
        return;
    }
    println!("{:<20} {:>5}  {:<28}", "ADDRESS", "RSSI", "NAME");
    for d in devices {
        let rssi = d.rssi.map(|r| r.to_string()).unwrap_or_else(|| "?".into());
        let name = d.name.clone().unwrap_or_else(|| "(unknown)".into());
        let marker = if d.is_nx { "  <-- Nx tracker" } else { "" };
        println!("{:<20} {:>5}  {:<28} {}", d.address, rssi, name, marker);
    }
}

/// Parse a hex byte string, tolerating spaces, commas, colons and `0x` prefixes
/// (e.g. "32 00 00 00 01", "0x32,0x00,…", or "3200000001").
#[cfg(feature = "nx")]
fn parse_hex(s: &str) -> Result<Vec<u8>> {
    let cleaned: String = s
        .replace("0x", "")
        .replace("0X", "")
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    anyhow::ensure!(
        !cleaned.is_empty() && cleaned.len().is_multiple_of(2),
        "hex command must be an even number of hex digits (e.g. \"3200000001\")"
    );
    (0..cleaned.len())
        .step_by(2)
        .map(|i| -> Result<u8> { Ok(u8::from_str_radix(&cleaned[i..i + 2], 16)?) })
        .collect()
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
        Ok((lo..=hi).step_by(step as usize).collect())
    } else {
        spec.split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| t.parse::<u32>().map_err(Into::into))
            .collect()
    }
}

#[cfg(all(test, feature = "nx"))]
mod tests {
    use super::*;

    #[test]
    fn hex_commands_tolerate_separators() {
        assert_eq!(parse_hex("32 00 00 00 01").unwrap(), vec![0x32, 0, 0, 0, 1]);
        assert_eq!(parse_hex("0x32,0x00").unwrap(), vec![0x32, 0]);
        assert!(parse_hex("123").is_err());
    }

    #[test]
    fn rate_lists_and_ranges() {
        assert_eq!(parse_rate_list("50,60, 70").unwrap(), vec![50, 60, 70]);
        assert_eq!(parse_rate_list("50:60:5").unwrap(), vec![50, 55, 60]);
        assert!(parse_rate_list("60:50:5").is_err());
    }

    #[test]
    fn start_command_is_rate_le_then_enable() {
        assert_eq!(nx::ble::uuids::start_cmd(50), [0x32, 0, 0, 0, 1]);
        assert_eq!(nx::ble::uuids::start_cmd(100), [100, 0, 0, 0, 1]);
    }
}
