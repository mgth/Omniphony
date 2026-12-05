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
    /// nx: force the device by address instead of discovering it by name: the
    /// MAC address, or on macOS the peripheral UUID that `scan` shows.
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

#[cfg(feature = "nx")]
#[derive(Args)]
pub struct ScanArgs {
    /// Scan duration in seconds.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=MAX_SECS))]
    pub secs: u64,
}

#[cfg(feature = "nx")]
#[derive(Args)]
pub struct NxDeviceArgs {
    /// Force the device by address instead of discovering it by name: the MAC
    /// address, or on macOS the peripheral UUID that `scan` shows.
    // Parsed here: a malformed one is a usage error before any Bluetooth work.
    #[arg(long, value_parser = parse_device_address)]
    pub address: Option<crate::nx::ble::DeviceAddress>,

    /// Case-insensitive substring the advertised name must contain.
    #[arg(long, default_value = "nx tracker")]
    pub name: String,

    /// How long to look for the device before giving up (seconds).
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=MAX_SECS))]
    pub scan_secs: u64,
}

#[cfg(feature = "nx")]
fn parse_device_address(s: &str) -> Result<crate::nx::ble::DeviceAddress, String> {
    use crate::nx::error::NxError;
    // Clap names the option: the message only says what it takes.
    s.parse().map_err(|e: NxError| match e {
        NxError::InvalidAddress(_, form) => format!("not a tracker address: give {form}"),
        e => e.to_string(),
    })
}

#[cfg(feature = "nx")]
impl NxDeviceArgs {
    pub fn connect_options(&self) -> crate::nx::ble::ConnectOptions {
        crate::nx::ble::ConnectOptions {
            address: self.address,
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

    /// Write arbitrary bytes to a011, e.g. "32 00 00 00 01", "0x32,0x00" or
    /// "3200000001". Bytes may be separated by spaces, commas or colons and
    /// carry a `0x` prefix; any other character is rejected.
    #[arg(long, conflicts_with_all = ["rate", "stop"], value_parser = parse_hex)]
    pub cmd: Option<HexBytes>,

    /// Sweep several rates on ONE connection: a comma list "50,60,70" or a
    /// range "lo:hi:step" e.g. "50:100:5". Avoids reconnect churn.
    #[arg(long, conflicts_with_all = ["rate", "stop", "cmd"])]
    pub sweep: Option<String>,

    /// Seconds to measure the a015 rate after each write.
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u64).range(1..=MAX_SECS))]
    pub secs: u64,
}

/// Longest scan or measurement window (seconds): an hour, and no duration
/// that overflows the clock.
pub const MAX_SECS: u64 = 3600;

/// A raw command for `probe --cmd`, validated at parse time so a typo never
/// reaches the device.
#[cfg(feature = "nx")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HexBytes(pub Vec<u8>);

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

/// Parse a hex byte string. Separators are whitespace, `,` and `:`; each
/// group may carry a `0x`/`0X` prefix and holds an even number of hex digits
/// (e.g. "32 00 00 00 01", "0x32,0x00", "32:00", "3200000001"). Any other
/// character is an error: silently dropping it would shorten the command.
#[cfg(feature = "nx")]
pub fn parse_hex(s: &str) -> Result<HexBytes, String> {
    let mut bytes = Vec::new();
    for group in s
        .split(|c: char| c.is_whitespace() || c == ',' || c == ':')
        .filter(|g| !g.is_empty())
    {
        let digits = group
            .strip_prefix("0x")
            .or_else(|| group.strip_prefix("0X"))
            .unwrap_or(group);
        if let Some(bad) = digits.chars().find(|c| !c.is_ascii_hexdigit()) {
            return Err(format!("invalid character {bad:?} in hex group {group:?}"));
        }
        if digits.is_empty() || digits.len() % 2 != 0 {
            return Err(format!(
                "hex group {group:?} must hold an even, non-zero number of hex digits"
            ));
        }
        // Every char is an ASCII hex digit (checked above), so byte offsets
        // are char boundaries and each pair parses.
        for i in (0..digits.len()).step_by(2) {
            bytes.push(u8::from_str_radix(&digits[i..i + 2], 16).expect("hex digits"));
        }
    }
    if bytes.is_empty() {
        return Err("hex command is empty (e.g. \"3200000001\")".into());
    }
    Ok(HexBytes(bytes))
}

#[cfg(feature = "nx")]
#[derive(Args)]
pub struct KickArgs {
    #[command(flatten)]
    pub device: NxDeviceArgs,

    /// Seconds to measure before and after the re-arm.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=MAX_SECS))]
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

    #[cfg(feature = "nx")]
    #[test]
    fn hex_commands_accept_documented_separators() {
        let ok = |s: &str| parse_hex(s).unwrap().0;
        assert_eq!(ok("32 00 00 00 01"), vec![0x32, 0, 0, 0, 1]);
        assert_eq!(ok("3200000001"), vec![0x32, 0, 0, 0, 1]);
        assert_eq!(ok("0x32,0x00"), vec![0x32, 0]);
        assert_eq!(ok("0X32, 0xAb"), vec![0x32, 0xab]);
        assert_eq!(ok("32:00:01"), vec![0x32, 0, 1]);
        assert_eq!(ok(" 32\t01 "), vec![0x32, 1]);
    }

    #[cfg(feature = "nx")]
    #[test]
    fn hex_commands_reject_anything_else() {
        for bad in [
            "32GG01", "123", "", " , ", "0x", "32-00", "0x3", "x32", "32 0", "3é",
        ] {
            assert!(parse_hex(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[cfg(feature = "nx")]
    #[test]
    fn malformed_probe_cmd_fails_at_parse_time() {
        assert!(Cli::try_parse_from(["omniphony-tracker", "probe", "--cmd", "32GG01"]).is_err());
        let cli = Cli::try_parse_from(["omniphony-tracker", "probe", "--cmd", "32 01"]).unwrap();
        let Command::Probe(args) = cli.command else {
            panic!("expected probe")
        };
        assert_eq!(args.cmd, Some(HexBytes(vec![0x32, 1])));
    }

    /// Every duration is a positive number of seconds, bounded: none can
    /// overflow the clock (a panic would leave the link up).
    #[cfg(feature = "nx")]
    #[test]
    fn durations_are_bounded_at_parse_time() {
        let commands: [&[&str]; 6] = [
            &["scan", "--secs"],
            &["probe", "--rate", "50", "--secs"],
            &["kick", "--secs"],
            &["battery", "--scan-secs"],
            &["probe", "--stop", "--scan-secs"],
            &["run", "--source", "nx", "--nx-scan-secs"],
        ];
        for command in commands {
            let parse = |secs: &str| {
                let args = ["omniphony-tracker"].iter().chain(command).copied();
                Cli::try_parse_from(args.chain([secs])).is_ok()
            };
            assert!(parse("1") && parse("3600"), "{command:?}");
            for bad in ["0", "3601", "18446744073709551615", "-1"] {
                assert!(!parse(bad), "{command:?} {bad}");
            }
        }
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
