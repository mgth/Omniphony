//! Command-line surface (clap) and logging setup.

use std::sync::LazyLock;

use clap::{Args, Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

use crate::lines::Lines;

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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Source {
    /// Waves Nx Head Tracker over Bluetooth LE.
    Nx,
    /// Sony Head Tracker app JSON feed on loopback UDP.
    Sony,
    /// Test only: block forever without polling shutdown, like a Bluetooth
    /// backend call that never returns. Exercises the bounded exit.
    #[value(hide = true)]
    Stall,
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

    /// osc: cap the OSC send rate (Hz, any positive rate, e.g. 0.5).
    #[arg(long, default_value_t = 60.0, value_parser = parse_max_hz)]
    pub max_hz: f64,

    /// osc: exponential smoothing in [0, 0.9999]: 0 = instant, higher = smoother/laggier.
    #[arg(long, default_value_t = 0.0, value_parser = parse_smoothing)]
    pub smoothing: f64,

    /// osc: capture the startup orientation as "forward" immediately
    /// (yaw about the sensor's Z axis).
    #[arg(long)]
    pub recenter_on_start: bool,
}

/// Nx device selection for `run`. Prefixed so they do not read as options of
/// the other source.
#[derive(Args)]
pub struct NxRunArgs {
    /// nx: force the device by its address (its MAC address; on macOS the
    /// identifier the Mac gives it), as a name-based run logs it, instead of
    /// discovering it by name.
    #[arg(long = "nx-address", alias = "address")]
    pub address: Option<String>,

    /// nx: case-insensitive substring the advertised name must contain.
    #[arg(long = "nx-name", alias = "name", default_value = "nx tracker")]
    pub name: String,

    /// nx: how long each scan looks for the device before retrying (seconds).
    #[arg(long = "nx-scan-secs", alias = "scan-secs", default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=MAX_SECS))]
    pub scan_secs: u64,

    /// nx: notification rate to request from the tracker (Hz). Useful range
    /// 20–100; ~100 halves the sampling latency of the 50 Hz default.
    #[arg(long = "nx-rate", alias = "rate", default_value_t = 50)]
    pub rate: u32,
}

/// Longest scan or measurement window (seconds): an hour, and no duration
/// that overflows the clock.
pub const MAX_SECS: u64 = 3600;

/// Parse an OSC send-rate cap: a positive, finite rate whose interval
/// (`1 / rate` seconds) is a representable duration.
pub fn parse_max_hz(s: &str) -> Result<f64, String> {
    let hz: f64 = s
        .parse()
        .map_err(|e| format!("{s:?} is not a number: {e}"))?;
    if !(hz.is_finite() && hz > 0.0) {
        return Err(format!("the rate must be a positive number of Hz, not {s}"));
    }
    std::time::Duration::try_from_secs_f64(1.0 / hz)
        .map_err(|_| format!("{s} Hz is too low a rate (its interval is not representable)"))?;
    Ok(hz)
}

/// Parse the OSC smoothing factor: a number in `[0, MAX_SMOOTHING]`, used as
/// given (in `f64`).
pub fn parse_smoothing(s: &str) -> Result<f64, String> {
    let smoothing: f64 = s
        .parse()
        .map_err(|e| format!("{s:?} is not a number: {e}"))?;
    let max = crate::output::MAX_SMOOTHING;
    if !(0.0..=max).contains(&smoothing) {
        return Err(format!("the smoothing must be in [0, {max}], not {s}"));
    }
    Ok(smoothing)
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
        .with_writer(|| LogWriter)
        // Reported on stderr too, with a panic when it is closed (the reader
        // left): the link would not be released.
        .log_internal_errors(false)
        .init();
}

/// Log lines kept while stderr's reader pauses, and how long the last ones
/// may take to be written at the end.
const LOG_LINES: usize = 64;
const LOG_DRAIN: std::time::Duration = std::time::Duration::from_millis(250);

/// The log's lines; `None` inside when their thread cannot be started.
static LOG: LazyLock<Option<Lines>> = LazyLock::new(|| {
    // A reader that pauses is waited for (the queue drops the oldest lines
    // meanwhile), so logging resumes when it reads again.
    let write = |line: &[u8]| crate::pipe::write_all(crate::pipe::Stream::Stderr, line);
    Lines::spawn("log", LOG_LINES, write, |_| {}).ok()
});

/// Hands the log's lines (one per `write`) to their thread.
struct LogWriter;

impl std::io::Write for LogWriter {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        if let Some(log) = &*LOG {
            log.push(line.to_vec(), crate::lines::Kind::Sample);
        }
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Let the last log lines be written, before the process exits.
pub fn drain_logs() {
    if let Some(log) = &*LOG {
        log.drain(LOG_DRAIN);
    }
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
    // `run` is the only subcommand.
    #[allow(irrefutable_let_patterns)]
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

    /// The whole documented range is used as given, and nothing outside it
    /// (`NaN` included) is taken for a value inside.
    #[test]
    fn smoothing_is_a_number_in_the_documented_range() {
        for (text, value) in [("0", 0.0), ("0.5", 0.5), ("0.99", 0.99), ("0.999", 0.999)] {
            assert_eq!(parse_smoothing(text), Ok(value), "{text}");
        }
        assert_eq!(parse_smoothing("0.9999"), Ok(0.9999));
        for bad in [
            "1",
            "1.5",
            "-0.1",
            "NaN",
            "nan",
            "inf",
            "-inf",
            "",
            "x",
            "0.99991",
            "0.99999999",
            "0.9999999999999999",
            "0.99999999999999999999",
        ] {
            assert!(parse_smoothing(bad).is_err(), "{bad:?}");
        }
        let args = [
            "omniphony-tracker",
            "run",
            "--source",
            "sony",
            "--smoothing",
        ];
        assert!(Cli::try_parse_from(args.iter().chain(&["0.999"])).is_ok());
        assert!(Cli::try_parse_from(args.iter().chain(&["NaN"])).is_err());
    }

    #[test]
    fn source_is_required() {
        assert!(Cli::try_parse_from(["omniphony-tracker", "run"]).is_err());
    }
}
