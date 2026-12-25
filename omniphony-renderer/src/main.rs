#![allow(dead_code)]

use anyhow::Result;
use cli::command::{Commands, LogFormat, LogLevel, ParsedCli};
use cli::decode::cmd_render;
use cli::generate_vbap::cmd_generate_vbap;
#[cfg(target_os = "windows")]
use cli::list_asio_devices::cmd_list_asio_devices;
#[cfg(target_os = "macos")]
use cli::list_coreaudio_devices::cmd_list_coreaudio_devices;
use log::{error, info};
use std::ffi::OsString;

mod cli;

fn normalize_cli_args<I>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args: Vec<OsString> = args.into_iter().collect();
    if args.len() <= 1 {
        return args;
    }

    let known_subcommands = [
        OsString::from("render"),
        OsString::from("generate-vbap"),
        OsString::from("check-bridges"),
        OsString::from("pair"),
        OsString::from("hand-remote-files"),
        OsString::from("wrap-iec61937"),
        #[cfg(target_os = "windows")]
        OsString::from("list-asio-devices"),
        #[cfg(target_os = "macos")]
        OsString::from("list-coreaudio-devices"),
        OsString::from("help"),
    ];
    let top_level_passthrough = [
        OsString::from("-h"),
        OsString::from("--help"),
        OsString::from("-V"),
        OsString::from("--version"),
    ];

    let mut insert_at = 1usize;
    while insert_at < args.len() {
        let arg = &args[insert_at];
        if top_level_passthrough.iter().any(|v| v == arg) {
            return args;
        }
        if known_subcommands.iter().any(|v| v == arg) {
            return args;
        }

        let arg_str = arg.to_string_lossy();
        if !arg_str.starts_with('-') || arg_str == "-" {
            break;
        }

        let consumes_next = matches!(arg_str.as_ref(), "--config" | "--loglevel" | "--log-format");
        insert_at += 1;
        if consumes_next && insert_at < args.len() {
            insert_at += 1;
        }
    }

    args.insert(insert_at, OsString::from("render"));
    args
}

/// Entry point when running as a Windows service (called by SCM via sys::windows).
/// Parses args from the service's binPath and runs the render command.
#[cfg(windows)]
fn run_as_service() -> anyhow::Result<()> {
    use cli::command::Commands;
    use cli::decode::cmd_render;

    // The service (its own account, NT SERVICE\omniphony-renderer) must never
    // run a tracker helper found where the accounts reaching the control port
    // can write (see `refuse_helper_launches`).
    orender_engine::head_tracker::refuse_helper_launches();
    let parsed = ParsedCli::parse_from(normalize_cli_args(std::env::args_os()))?;
    let render_sources = parsed.render_sources();
    match parsed.cli.command {
        Commands::Render(ref args) => cmd_render(args, &parsed.cli, &render_sources),
        _ => anyhow::bail!(
            "Only the 'render' command is supported in Windows service mode. \
             Embed the full command in the service binPath, e.g.:\n  \
             sc create omniphony-renderer binPath= \"orender.exe --output-backend asio ...\""
        ),
    }
}

fn main() -> Result<()> {
    let result = run();
    // The locality probe is the engine's own file in the shared temporary
    // directory: not left behind.
    runtime_control::locality::remove();
    result
}

fn run() -> Result<()> {
    // Seed the machine-wide Windows config from the legacy per-user location
    // once, before any path resolution and before the service dispatch loop so
    // both the console and service flows are covered. No-op on Linux/macOS.
    renderer::config::migrate_legacy_windows_config();

    // When started by the Windows Service Control Manager, enter the SCM
    // dispatch loop and run to completion; otherwise fall through to the
    // normal console CLI flow.
    #[cfg(windows)]
    if sys::windows::try_start_service(run_as_service) {
        return Ok(());
    }

    // Exit through clap on parse failure so --help/--version print to stdout
    // with status 0 and usage errors keep clap's formatting on stderr, instead
    // of surfacing as an anyhow `Error:` with status 1.
    let parsed = ParsedCli::parse_from(normalize_cli_args(std::env::args_os()))
        .unwrap_or_else(|err| err.exit());
    let mut cli = parsed.cli.clone();

    // Load global config before initializing the logger so we can apply the
    // configured log level and format.  Config errors use eprintln! directly
    // because the logger is not yet available.
    let config_path = cli
        .config
        .clone()
        .or_else(renderer::config::default_config_path);
    let global_cfg = config_path
        .as_deref()
        .map(renderer::config::Config::load_or_default)
        .unwrap_or_default()
        .global
        .unwrap_or_default();

    // Resolve effective loglevel: explicit CLI value beats config; config beats default.
    let effective_loglevel = if parsed.is_explicit("loglevel") {
        cli.loglevel
    } else {
        global_cfg
            .loglevel
            .as_deref()
            .and_then(|s| s.parse::<LogLevel>().ok())
            .unwrap_or(cli.loglevel)
    };

    // Resolve effective log_format.
    let effective_log_format = if parsed.is_explicit("log_format") {
        cli.log_format
    } else {
        global_cfg
            .log_format
            .as_deref()
            .and_then(|s| s.parse::<LogFormat>().ok())
            .unwrap_or(cli.log_format)
    };

    // Apply effective values back to cli so downstream code (cmd_render etc.) sees them.
    cli.loglevel = effective_loglevel;
    cli.log_format = effective_log_format;

    let base_level = cli.loglevel.to_level_filter();

    live_log::init_logger(base_level, matches!(cli.log_format, LogFormat::Json))?;
    std::panic::set_hook(Box::new(|panic_info| {
        let location = panic_info
            .location()
            .map(|loc| format!("{}:{}", loc.file(), loc.line()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = panic_info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| panic_info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string());
        error!("panic at {}: {}", location, payload);
    }));

    info!("{}", cli::command::VERSION_INFO);

    let result: Result<()> = match cli.command {
        Commands::Render(ref args) => cmd_render(args, &cli, &parsed.render_sources()),
        Commands::GenerateVbap(ref args) => cmd_generate_vbap(args, &cli),
        Commands::CheckBridges(ref args) => cli::check_bridges::cmd_check_bridges(args, &cli),
        Commands::Pair(ref args) => cli::pair::cmd_pair(args, &cli),
        Commands::HandRemoteFiles(ref args) => {
            cli::hand_remote_files::cmd_hand_remote_files(args, &cli)
        }
        Commands::WrapIec61937(ref args) => cli::wrap_iec61937::cmd_wrap_iec61937(args),
        #[cfg(target_os = "windows")]
        Commands::ListAsioDevices => cmd_list_asio_devices(),
        #[cfg(target_os = "macos")]
        Commands::ListCoreaudioDevices => cmd_list_coreaudio_devices(),
    };

    if let Err(ref err) = result {
        error!("orender exiting with error: {err:#}");
    } else {
        info!("orender exiting cleanly");
    }

    result
}

#[cfg(test)]
mod build_features {
    /// The features the manifest lists as the package's defaults (a `default`
    /// written on one line, as it is here).
    fn default_features(manifest: &str) -> Vec<&str> {
        manifest
            .lines()
            .map(str::trim)
            .skip_while(|line| *line != "[features]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .find_map(|line| line.strip_prefix("default")?.trim_start().strip_prefix('='))
            .map(|list| {
                list.split(['[', ']', ','])
                    .map(|name| name.trim().trim_matches('"'))
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The binary reads SOFA files by its own default feature, not because a
    /// sibling package's default (`orender_ffi`) happened to be built in the
    /// same cargo command: the release workflow builds `orender` on its own.
    ///
    /// Read from the manifest, not from `cfg!(feature = "sofa")`: that is what
    /// this run was built with, and a `--no-default-features` test run (the
    /// embedded configuration) turns it off on purpose.
    #[test]
    fn sofa_support_is_a_default_of_the_binary() {
        let manifest = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
        let defaults = default_features(manifest);
        assert!(
            defaults.contains(&"sofa"),
            "`sofa` is no longer a default feature of the orender binary: default = {defaults:?}"
        );
    }

    /// Both hosts ship the Lua render backend: a config that names it must not
    /// fall back to another because of how the host was built.
    #[test]
    fn the_script_backend_is_a_default_of_both_hosts() {
        for (host, manifest) in [
            (
                "orender",
                include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")),
            ),
            (
                "liborender",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/orender_ffi/Cargo.toml"
                )),
            ),
        ] {
            let defaults = default_features(manifest);
            assert!(
                defaults.contains(&"script-backend"),
                "{host}: default = {defaults:?}"
            );
        }
    }

    #[test]
    fn default_features_are_read_from_the_features_table() {
        let manifest = "[package]\ndefault = [\"no\"]\n\n[features]\n# default = [\"no\"]\n\
                        default = [\"a\", \"b\"]\na = []\n\n[other]\ndefault = [\"no\"]\n";
        assert_eq!(default_features(manifest), ["a", "b"]);
        assert!(default_features("[features]\ndefault = []\n").is_empty());
        assert!(default_features("[features]\nsofa = []\n").is_empty());
    }
}
