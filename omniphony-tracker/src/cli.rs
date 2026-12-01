//! Command-line surface (clap) and logging setup.

use clap::{Args, Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "omniphony-tracker",
    version,
    about = "Head-tracker helper for Omniphony: reads a head tracker and outputs head orientation"
)]
pub struct Cli {
    /// Increase log verbosity (-v debug, -vv trace). Overridden by RUST_LOG.
    /// Logs always go to stderr.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Read a tracker and stream its orientation (stdio line protocol or OSC).
    Run(RunArgs),
    /// List visible BLE devices (the Nx tracker is highlighted).
    #[cfg(feature = "nx")]
    Scan(ScanArgs),
    /// Connect to the Nx tracker and print its battery level.
    #[cfg(feature = "nx")]
    Battery(NxDeviceArgs),
    /// Connect (without sending start) and print the Nx tracker's full GATT
    /// table, reading every readable characteristic.
    #[cfg(feature = "nx")]
    Gatt(NxDeviceArgs),
    /// Write a command to the Nx `a011` characteristic and measure the
    /// resulting `a015` notification rate.
    #[cfg(feature = "nx")]
    Probe(ProbeArgs),
    /// Experimental: try to revive a stalled Nx stream over GATT (CCCD
    /// re-subscribe) instead of a short button press.
    #[cfg(feature = "nx")]
    Kick(KickArgs),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Source {
    /// Waves Nx Head Tracker over Bluetooth LE.
    Nx,
    /// Sony Head Tracker app JSON feed on loopback UDP.
    Sony,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputKind {
    /// Line protocol on stdout (what the engine uses); exits on stdin EOF.
    Stdio,
    /// OSC over UDP (standalone use); Enter on stdin recenters.
    Osc,
}

#[derive(Args)]
pub struct RunArgs {
    /// Which tracker to read.
    #[arg(long, value_enum)]
    pub source: Source,

    /// Where to send the orientation.
    #[arg(long, value_enum, default_value = "stdio")]
    pub output: OutputKind,

    #[command(flatten)]
    pub nx: NxRunArgs,

    /// sony: UDP port of the JSON feed on 127.0.0.1 (0 = any free port).
    #[arg(long, default_value_t = crate::sony::DEFAULT_PORT)]
    pub sony_port: u16,

    /// osc: destination host:port.
    #[arg(long, default_value = "127.0.0.1:9000")]
    pub osc_target: String,

    /// osc: OSC address (must match the engine's head-tracking OSC address).
    #[arg(long, default_value = "/gamerotationvector")]
    pub osc_address: String,

    /// osc: cap the OSC send rate (Hz).
    #[arg(long, default_value_t = 60.0)]
    pub max_hz: f64,

    /// osc: exponential smoothing in [0, 1): 0 = instant, higher = smoother/laggier.
    #[arg(long, default_value_t = 0.0)]
    pub smoothing: f32,

    /// osc: capture the startup orientation as "forward" immediately
    /// (yaw about the sensor's Z axis).
    #[arg(long)]
    pub recenter_on_start: bool,
}

/// Nx device selection for `run`. Prefixed so they do not read as options of
/// the other source.
#[derive(Args)]
pub struct NxRunArgs {
    /// nx: force the device by address instead of discovering it by name: the
    /// MAC address, or on macOS the peripheral UUID that `scan` shows.
    #[arg(long = "nx-address", alias = "address")]
    pub address: Option<String>,

    /// nx: case-insensitive substring the advertised name must contain.
    #[arg(long = "nx-name", alias = "name", default_value = "nx tracker")]
    pub name: String,

    /// nx: how long each scan looks for the device before retrying (seconds).
    #[arg(long = "nx-scan-secs", alias = "scan-secs", default_value_t = 10)]
    pub scan_secs: u64,

    /// nx: notification rate to request from the tracker (Hz). Useful range
    /// 20–100; ~100 halves the sampling latency of the 50 Hz default.
    #[arg(long = "nx-rate", alias = "rate", default_value_t = 50)]
    pub rate: u32,
}

#[cfg(feature = "nx")]
#[derive(Args)]
pub struct ScanArgs {
    /// Scan duration in seconds.
    #[arg(long, default_value_t = 5)]
    pub secs: u64,
}

#[cfg(feature = "nx")]
#[derive(Args)]
pub struct NxDeviceArgs {
    /// Force the device by address instead of discovering it by name: the MAC
    /// address, or on macOS the peripheral UUID that `scan` shows.
    #[arg(long)]
    pub address: Option<String>,

    /// Case-insensitive substring the advertised name must contain.
    #[arg(long, default_value = "nx tracker")]
    pub name: String,

    /// How long to look for the device before giving up (seconds).
    #[arg(long, default_value_t = 10)]
    pub scan_secs: u64,
}

#[cfg(feature = "nx")]
impl NxDeviceArgs {
    pub fn connect_options(&self) -> crate::nx::ble::ConnectOptions {
        crate::nx::ble::ConnectOptions {
            address: self.address.clone(),
            name_contains: self.name.clone(),
            scan_secs: self.scan_secs,
            rate_hz: 50, // unused: diagnostics connect without sending start
        }
    }
}

#[cfg(feature = "nx")]
#[derive(Args)]
pub struct ProbeArgs {
    #[command(flatten)]
    pub device: NxDeviceArgs,

    /// Request streaming at this rate (Hz): writes `[rate u32 LE, 0x01]` to a011.
    #[arg(long, conflicts_with_all = ["stop", "cmd"])]
    pub rate: Option<u32>,

    /// Write `[0x32,0,0,0,0x00]` (enable=0) and check the stream stops.
    #[arg(long, conflicts_with_all = ["rate", "cmd"])]
    pub stop: bool,

    /// Write arbitrary bytes to a011, e.g. "32 00 00 00 01" or "3200000001".
    #[arg(long, conflicts_with_all = ["rate", "stop"])]
    pub cmd: Option<String>,

    /// Sweep several rates on ONE connection: a comma list "50,60,70" or a
    /// range "lo:hi:step" e.g. "50:100:5". Avoids reconnect churn.
    #[arg(long, conflicts_with_all = ["rate", "stop", "cmd"])]
    pub sweep: Option<String>,

    /// Seconds to measure the a015 rate after each write.
    #[arg(long, default_value_t = 4)]
    pub secs: u64,
}

#[cfg(feature = "nx")]
#[derive(Args)]
pub struct KickArgs {
    #[command(flatten)]
    pub device: NxDeviceArgs,

    /// Seconds to measure before and after the re-arm.
    #[arg(long, default_value_t = 3)]
    pub secs: u64,

    /// Control mode: skip the re-arm and just measure a second window, to check
    /// whether a degraded stream recovers on its own (so a self-recovery is not
    /// mistaken for the re-arm working).
    #[arg(long)]
    pub no_rearm: bool,
}

/// Initialise `tracing` on stderr (stdout carries the protocol). `RUST_LOG`
/// wins if set; otherwise `-v` flags decide.
pub fn init_logging(verbose: u8) {
    let fallback = match verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(fallback));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    // Without the `nx` feature, `run` is the only subcommand.
    #[cfg_attr(not(feature = "nx"), allow(irrefutable_let_patterns))]
    fn run_defaults() {
        let cli = Cli::try_parse_from(["omniphony-tracker", "run", "--source", "sony"]).unwrap();
        let Command::Run(args) = cli.command else {
            panic!("expected run")
        };
        assert_eq!(args.source, Source::Sony);
        assert_eq!(args.output, OutputKind::Stdio);
        assert_eq!(args.sony_port, 4243);
        assert_eq!(args.osc_target, "127.0.0.1:9000");
        assert_eq!(args.osc_address, "/gamerotationvector");
        assert_eq!(args.nx.name, "nx tracker");
        assert_eq!(args.nx.rate, 50);
    }

    #[test]
    fn source_is_required() {
        assert!(Cli::try_parse_from(["omniphony-tracker", "run"]).is_err());
    }
}
