//! orender launch + service management: resolving the launch spec (bundled vs
//! configured paths), spawning/stopping the renderer directly, and install /
//! uninstall / start / stop of the OS service (systemd user unit on Linux, SC on
//! Windows), plus a PipeWire restart helper.
//!
//! The private helpers below are platform glue used only by these commands.

use super::HostPaths;
use super::OscControlMsg;
use super::{SharedState, send_control};
use crate::host::mpv_bridge;
use crate::osc_contract;
use std::env;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};

const ORENDER_SERVICE_NAME: &str = "omniphony-renderer";

struct OrenderLaunchSpec {
    orender_path: PathBuf,
    args: Vec<String>,
}

/// Public so the UI crate can name it; read serialised, like [`AboutInfo`].
///
/// [`AboutInfo`]: super::app::AboutInfo
#[derive(serde::Serialize)]
pub struct OrenderServiceStatus {
    pub installed: bool,
    pub running: bool,
    pub manager: &'static str,
}

fn first_existing_path(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|path| path.exists()).cloned()
}

fn bundled_orender_candidates(app: &HostPaths) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(resource_dir) = app.resource_dir() {
        candidates.push(resource_dir.join("orender"));
        candidates.push(resource_dir.join("orender.exe"));
    }
    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            candidates.push(exe_dir.join("orender"));
            candidates.push(exe_dir.join("orender.exe"));
        }
    }
    candidates
}

/// The Omniphony checkout this Studio was built from: the nearest directory
/// above the crate that holds the renderer's `omniphony-renderer/Cargo.toml`.
///
/// Searched for rather than counted in `parent()` steps. The Tauri host sat
/// one level deeper (in its `src-tauri` directory), and the two steps copied
/// from it climbed out of the checkout to `workflows/<wf>/`, where the
/// renderer build of the checkout was never found. `None` for a binary run
/// away from its source tree, where only the configured, bundled and `PATH`
/// binaries apply.
fn repo_root() -> Option<PathBuf> {
    repo_root_above(Path::new(env!("CARGO_MANIFEST_DIR")))
}

fn repo_root_above(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| dir.join("omniphony-renderer/Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

/// The checkout's own renderer builds, release first.
fn repo_orender_candidates(repo_root: Option<&Path>) -> Vec<PathBuf> {
    repo_root
        .map(|root| {
            vec![
                root.join("omniphony-renderer/target/release/orender"),
                root.join("omniphony-renderer/target/debug/orender"),
            ]
        })
        .unwrap_or_default()
}

fn default_orender_input_path() -> PathBuf {
    // An environment that carved out its own runtime namespace pins the pipe,
    // so two renderers never end up reading the same FIFO.
    if let Some(path) = crate::host::runtime_env::input_pipe() {
        return path;
    }

    #[cfg(target_os = "windows")]
    {
        PathBuf::from(r"\\.\pipe\orender.input")
    }

    #[cfg(not(target_os = "windows"))]
    {
        std::env::temp_dir().join("orender.pipe")
    }
}

fn default_orender_log_path() -> PathBuf {
    // Keep the log inside the environment's own namespace too: two renderers
    // interleaving lines in one file is its own debugging trap.
    if let Some(dir) = crate::host::runtime_env::config_dir() {
        return dir.join("orender.log");
    }
    std::env::temp_dir().join("omniphony-orender.log")
}

/// Resolve the `orender` binary this Studio would launch.
///
/// Split out of the launch-spec builder, which also persists connection
/// settings as a side effect, so the answer can be reported without changing
/// anything — a client needs it to tell whether the renderer that answered on
/// the OSC port is its own or one another environment left running.
fn resolve_orender_binary(
    app: &HostPaths,
    orender_path: Option<String>,
) -> Result<PathBuf, String> {
    let repo_orender_candidates = repo_orender_candidates(repo_root().as_deref());

    if cfg!(debug_assertions) {
        first_existing_path(&repo_orender_candidates)
            .or_else(|| {
                orender_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
                    .filter(|path| path.exists())
            })
            .or_else(|| first_existing_path(&bundled_orender_candidates(app)))
    } else {
        orender_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .or_else(|| first_existing_path(&bundled_orender_candidates(app)))
            .or_else(|| first_existing_path(&repo_orender_candidates))
    }
    .or_else(|| {
        let lookup_cmd = if cfg!(target_os = "windows") {
            "where"
        } else {
            "which"
        };
        crate::host::process::capture(
            ProcessCommand::new(lookup_cmd).arg("orender"),
            std::time::Duration::from_secs(2),
        )
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| {
            let resolved = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if resolved.is_empty() {
                None
            } else {
                Some(PathBuf::from(resolved))
            }
        })
    })
    .ok_or_else(|| "orender binary not found".to_string())
}

fn resolve_orender_launch_spec(
    app: &HostPaths,
    state: &SharedState,
    host: String,
    osc_rx_port: u16,
    osc_port: u16,
    orender_path: Option<String>,
    log_level: Option<String>,
) -> Result<OrenderLaunchSpec, String> {
    let orender_path = resolve_orender_binary(app, orender_path)?;
    Ok(orender_launch_spec(
        state,
        orender_path,
        host,
        osc_rx_port,
        osc_port,
        log_level,
    ))
}

/// The launch spec for an already resolved binary, persisting the connection
/// settings it was built from.
fn orender_launch_spec(
    state: &SharedState,
    orender_path: PathBuf,
    host: String,
    osc_rx_port: u16,
    osc_port: u16,
    log_level: Option<String>,
) -> OrenderLaunchSpec {
    let args = orender_render_args(
        &default_orender_input_path(),
        &host,
        osc_rx_port,
        log_level.as_deref(),
    );

    // Persist the connection settings used for this launch, preserving the
    // fields this function doesn't manage (auto-start / keep-alive toggles).
    if let Err(error) = state.config.update(|cfg| {
        cfg.host = host.trim().to_string();
        cfg.osc_rx_port = osc_rx_port;
        cfg.osc_port = osc_port;
    }) {
        log::warn!("[osc] {error}");
    }

    OrenderLaunchSpec { orender_path, args }
}

/// The command line after `orender` for the renderer Studio launches and for
/// the service it installs. Pure, so the unit file the packages ship can be
/// checked against it (see the tests).
///
/// The metering switch is not part of it. `--osc-metering` subscribes the
/// renderer's permanent default target, which no client can unsubscribe and
/// which never times out: the renderer would meter with nobody watching.
/// Studio asks for levels for itself when it registers.
fn orender_render_args(
    input_path: &Path,
    host: &str,
    osc_rx_port: u16,
    log_level: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "render".to_string(),
        input_path.display().to_string(),
        "--continuous".to_string(),
        "--enable-vbap".to_string(),
        "--osc".to_string(),
        "--osc-host".to_string(),
        host.trim().to_string(),
        "--osc-port".to_string(),
        osc_rx_port.to_string(),
        "--osc-rx-port".to_string(),
        osc_rx_port.to_string(),
        // Every Studio-launched local renderer is a yieldable standby: an
        // mpv-embedded renderer must be able to take the OSC port over.
        "--osc-yield".to_string(),
    ];

    let level = log_level
        .map(str::trim)
        .filter(|s| matches!(*s, "off" | "error" | "warn" | "info" | "debug" | "trace"))
        .unwrap_or("info");
    if level != "info" {
        args.push("--loglevel".to_string());
        args.push(level.to_string());
    }

    // No `--speaker-layout`: the renderer's config (`current_layout` of the
    // active profile) is the one source of truth for the speaker layout. The
    // Studio's selection before a renderer connects is only a display default
    // (7.1.4); forwarding it overrode the saved layout, and the live-state
    // handoff then carried that override from instance to instance.
    args
}

/// Whether the renderer this Studio launched is still running.
///
/// One lock and one `try_wait`, nothing that waits: the restart banner asks
/// this on every frame it is drawn, and a quit under way on the worker (see
/// [`quit_launched_renderer`]) must not hold the answer back.
pub fn launched_renderer_running(state: &SharedState) -> bool {
    state
        .renderer_child
        .lock()
        .unwrap()
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
}

/// Whether quitting Studio stops the renderer: one it launched and still
/// runs, unless the user asked to keep it alive. What the quit prompt tells
/// the user about their unsaved edits depends on it.
pub fn quitting_stops_renderer(state: &SharedState) -> bool {
    launched_renderer_running(state) && !state.config.snapshot().keep_renderer_alive_on_quit
}

/// At quit, take a renderer this Studio launched down with it, unless the
/// user asked to keep it. A renderer this Studio did not start (a service,
/// mpv's own) is left alone.
pub fn stop_launched_renderer(state: &SharedState) {
    if !quitting_stops_renderer(state) {
        return;
    }
    quit_launched_renderer(state);
}

/// Restart the renderer this Studio launched from the binary on disk, so a
/// rebuilt or updated `orender` is the one that runs. The old instance quits
/// first, handing its live state over, and the new one is launched with the
/// saved OSC settings, like the Launch button.
pub fn restart_launched_renderer(
    app: &HostPaths,
    state: &SharedState,
    host: String,
    osc_rx_port: u16,
    osc_port: u16,
) -> Result<serde_json::Value, String> {
    if !launched_renderer_running(state) {
        return Err("the running renderer was not launched by this Studio".to_string());
    }
    // Keep the watchdog from starting a standby in the gap; the launch below
    // re-arms it.
    state.watchdog.lock().unwrap().suppressed = true;
    quit_launched_renderer(state);
    launch_orender(app, state, host, osc_rx_port, osc_port, None, None)
}

/// How long a renderer asked to quit gets to write its live-state handoff
/// and go before it is killed.
const QUIT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Quit the renderer this Studio launched: a graceful quit first, so it
/// writes its live-state handoff, then a kill if it has not gone within
/// [`QUIT_GRACE`].
///
/// The child's lock is taken for one `try_wait` at a time and released while
/// this sleeps. Holding it across the grace period stalled everyone asking
/// whether the renderer still runs, the restart banner first: its frame waited
/// up to the full two seconds on a renderer slow to answer.
fn quit_launched_renderer(state: &SharedState) {
    if state.renderer_child.lock().unwrap().is_none() {
        return;
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendNoArgs {
            address: osc_contract::CONTROL_QUIT.to_string(),
        },
    );
    let deadline = std::time::Instant::now() + QUIT_GRACE;
    loop {
        let mut guard = state.renderer_child.lock().unwrap();
        // Reaped by the watchdog in the meantime: it has gone.
        let Some(child) = guard.as_mut() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if std::time::Instant::now() < deadline => {
                drop(guard);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

/// Path of the `orender` binary this Studio would launch, so the UI can compare
/// it with the path the connected renderer reports over OSC (see
/// [`renderer_mismatch`]). Returns `None` when no binary can be resolved at
/// all; that is a separate, already-reported condition.
pub fn expected_orender_path(app: &HostPaths, orender_path: Option<String>) -> Option<String> {
    // Takes the same optional override the launch commands do, so the caller
    // gets the answer for the settings it is actually about to use.
    resolve_orender_binary(&app, orender_path)
        .ok()
        .map(|path| path.display().to_string())
}

/// What Linux appends to `/proc/self/exe` (and so to `current_exe()`) once
/// the file a process was started from has been replaced or removed. The
/// renderer reports that raw answer; [`renderer_mismatch`] reads it.
const REPLACED_EXECUTABLE_SUFFIX: &str = " (deleted)";

/// How the renderer answering differs from the one this Studio would launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererMismatch {
    /// The same executable, but its file was replaced since the renderer
    /// started — typically rebuilt: it still runs the older build, and a
    /// restart loads the new one.
    Replaced { path: String },
    /// Another executable altogether: one left running by another
    /// environment, or a system-wide install that happened to hold the OSC
    /// port. Every control still *sends*, but anything that build does not
    /// implement is silently dropped, which is close to undiagnosable from
    /// the UI.
    Foreign { running: String, expected: String },
}

/// Compare the executable the renderer reports (`running`) with the one this
/// Studio would launch (`expected`). `None` when they match, while either is
/// unknown, and always for an embedded producer, which was never ours to
/// start.
pub fn renderer_mismatch(
    embedded: bool,
    running: Option<&str>,
    expected: Option<&str>,
) -> Option<RendererMismatch> {
    if embedded {
        return None;
    }
    let running = running?.trim();
    let expected = expected?.trim();
    if running.is_empty() || expected.is_empty() || running == expected {
        return None;
    }
    if running.strip_suffix(REPLACED_EXECUTABLE_SUFFIX) == Some(expected) {
        return Some(RendererMismatch::Replaced {
            path: expected.to_owned(),
        });
    }
    Some(RendererMismatch::Foreign {
        running: running.to_owned(),
        expected: expected.to_owned(),
    })
}

fn run_command(mut cmd: ProcessCommand, action: &str) -> Result<String, String> {
    // Actions can include an interactive elevation prompt; timing out its
    // parent does not cancel the elevated action. Short limits apply only to
    // non-interactive discovery/status queries below.
    crate::host::process::hide_console(&mut cmd);
    let output = cmd.output().map_err(|e| format!("{action}: {e}"))?;
    command_result(&output, action)
}

/// What a finished command printed, or why it failed.
fn command_result(output: &std::process::Output, action: &str) -> Result<String, String> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(if detail.is_empty() {
            format!("{action}: command failed")
        } else {
            format!("{action}: {detail}")
        })
    }
}

fn wait_for_orender_disconnect(state: &SharedState, timeout_ms: u64) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if state.stats.connection_state() != crate::osc::ConnectionState::Connected {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err("timed out while waiting for orender to stop".to_string());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn stop_non_service_orender_if_running(state: &SharedState) -> Result<(), String> {
    let is_connected = state.stats.connection_state() == crate::osc::ConnectionState::Connected;
    if !is_connected {
        return Ok(());
    }
    send_control(
        &state.osc_tx,
        OscControlMsg::SendNoArgs {
            address: osc_contract::CONTROL_QUIT.to_string(),
        },
    );
    // A lost goodbye is detected by the 10s ack timeout on a 5s heartbeat
    // cadence. Allow that full bound plus queue/scheduler slack.
    wait_for_orender_disconnect(state, 20_000)
}

#[cfg(any(target_os = "windows", test))]
fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// PowerShell's `-EncodedCommand` form of `script`: the base64 of its UTF-16LE
/// text. Handed to the elevated PowerShell on its command line, the script
/// never touches the disk, where another process of the user could swap a
/// file between its writing and the elevated run.
#[cfg(any(target_os = "windows", test))]
fn powershell_encoded_command(script: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = (u32::from(chunk[0]) << 16)
            | (u32::from(chunk.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(chunk.get(2).copied().unwrap_or(0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((word >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The account the renderer service runs under: its own virtual account,
/// never LocalSystem. The service reads a config every account on the
/// machine may edit (`%ProgramData%\omniphony`), which names the native
/// libraries it loads, and it takes controls from any local process: as
/// LocalSystem that handed SYSTEM to any local user. Kept equal to
/// `SERVICE_ACCOUNT` in `packaging/installer/windows/omniphony.nsi`.
#[cfg(any(target_os = "windows", test))]
fn windows_service_account() -> String {
    format!("NT SERVICE\\{ORENDER_SERVICE_NAME}")
}

/// The only privileges the service's token keeps (`sc privs`): none to climb
/// with (no `SeImpersonatePrivilege`). Kept equal to `SERVICE_PRIVILEGES` in
/// the installer.
#[cfg(any(target_os = "windows", test))]
const WINDOWS_SERVICE_PRIVILEGES: &str = "SeChangeNotifyPrivilege/SeCreateGlobalPrivilege";

/// `arg` quoted for a Windows command line as the C runtime splits it (what
/// `sc.exe` reads): in double quotes, a quote inside escaped, and the
/// backslashes before a quote (or before the closing one) doubled.
#[cfg(any(target_os = "windows", test))]
fn windows_command_line_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
            continue;
        }
        if c == '"' {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
        } else {
            out.push_str(&"\\".repeat(backslashes));
        }
        backslashes = 0;
        out.push(c);
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The elevated script that creates the renderer service: the shared config
/// directory every account may write, the service on its own account with
/// [`WINDOWS_SERVICE_PRIVILEGES`], and that account's write access to the
/// config.
///
/// The service is created on its own account in one `sc.exe create`: it
/// never exists as a LocalSystem service, even one that only starts by
/// hand. `sc.exe` gets its command line verbatim through `Start-Process`
/// (Windows PowerShell does not escape the binary path's quotes for a
/// native command), quoted by [`windows_command_line_arg`]. It starts by
/// hand and is not started here; one whose privileges could not be set is
/// deleted.
///
/// The grants are inheritable on the directory and explicit on `config.yaml`
/// only, never recursive (`/T`): the engine's remote-control identity and
/// client registry sit in that directory with a protected DACL of their own
/// (SYSTEM, administrators, owner), which a recursive grant would open to
/// every user. Nothing is granted through a link: the directory (which any
/// user may have created under `%ProgramData%`) and `config.yaml` are
/// refused when they are a junction, a symbolic link or (a file) a hard
/// link, checked right before each grant, and `icacls /L` acts on a link
/// itself, not its target. Every grant is made once the service exists, in
/// one `icacls` per object: before, the users' grant on the directory let
/// any of them replace it before the service's grant.
///
/// The engine's remote-control identity and paired clients, when an engine
/// of another account made them there, are then handed to the service
/// (`orender hand-remote-files`, which changes each on one handle, never
/// through a link or a second name): with the service installed, remote
/// control is the service's alone (`docs/remote-control.md`). Not the
/// install's failure: the service runs without remote control, and the
/// script exits with [`REMOTE_FILES_LEFT`] for Studio to say so.
#[cfg(any(target_os = "windows", test))]
fn windows_service_install_script(bin_path: &str, orender: &str) -> String {
    let account = windows_service_account();
    let create = format!(
        "create {name} binPath= {bin} start= demand obj= {account} DisplayName= {display}",
        name = windows_command_line_arg(ORENDER_SERVICE_NAME),
        bin = windows_command_line_arg(bin_path),
        account = windows_command_line_arg(&account),
        display = windows_command_line_arg("Omniphony Renderer"),
    );
    format!(
        "$created = $false\r\n\
         function Assert-NotLink($path) {{\r\n\
         $item = Get-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue\r\n\
         if ($item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {{ throw \"$path is a link: nothing is granted through it\" }}\r\n\
         if ($item -and $item.LinkType -eq 'HardLink') {{ throw \"$path has another name: nothing is granted through it\" }}\r\n\
         }}\r\n\
         try {{\r\n\
         $cfgDir = Join-Path $env:ProgramData 'omniphony'\r\n\
         $cfgFile = Join-Path $cfgDir 'config.yaml'\r\n\
         Assert-NotLink $cfgDir\r\n\
         New-Item -ItemType Directory -Force -Path $cfgDir | Out-Null\r\n\
         $sc = Start-Process -FilePath 'sc.exe' -ArgumentList {create} -NoNewWindow -Wait -PassThru\r\n\
         if ($sc.ExitCode -ne 0) {{ throw \"sc.exe create returned $($sc.ExitCode)\" }}\r\n\
         $created = $true\r\n\
         & sc.exe description {name} {desc} | Out-Null\r\n\
         & sc.exe privs {name} {privs} | Out-Null\r\n\
         if ($LASTEXITCODE -ne 0) {{ throw \"sc.exe privs returned $LASTEXITCODE\" }}\r\n\
         Assert-NotLink $cfgDir\r\n\
         icacls $cfgDir /grant '*S-1-5-32-545:(OI)(CI)M' {grant} /L | Out-Null\r\n\
         if ($LASTEXITCODE -ne 0) {{ throw \"$cfgDir could not be granted to the service (icacls returned $LASTEXITCODE)\" }}\r\n\
         Assert-NotLink $cfgFile\r\n\
         if (Test-Path -LiteralPath $cfgFile -PathType Leaf) {{\r\n\
         icacls $cfgFile /grant '*S-1-5-32-545:M' {file_grant} /L | Out-Null\r\n\
         if ($LASTEXITCODE -ne 0) {{ throw \"$cfgFile could not be granted to the service (icacls returned $LASTEXITCODE)\" }}\r\n\
         }}\r\n\
         {hand}\
         {left}\
         exit 0\r\n\
         }} catch {{\r\n\
         Write-Error $_\r\n\
         if ($created) {{ & sc.exe delete {name} | Out-Null }}\r\n\
         exit 1\r\n\
         }}\r\n",
        create = powershell_single_quote(&create),
        name = powershell_single_quote(ORENDER_SERVICE_NAME),
        desc = powershell_single_quote("Omniphony spatial audio renderer"),
        privs = powershell_single_quote(WINDOWS_SERVICE_PRIVILEGES),
        grant = powershell_single_quote(&format!("{account}:(OI)(CI)M")),
        file_grant = powershell_single_quote(&format!("{account}:M")),
        hand = hand_remote_files_script(orender, "--to service --dir $cfgDir"),
        left = remote_files_left_script(),
    )
}

/// The engine's remote-control identity and paired clients, in its config
/// directory: `CREDENTIAL_FILES` in the engine (`pairing_client.rs`).
#[cfg(any(target_os = "windows", test))]
const REMOTE_FILES: [&str; 2] = ["remote-identity.pem", "remote-clients.json"];

/// What an elevated script exits with when it did its work, except that
/// remote-control files are there and were not handed over. The script's
/// window closes with it, so what it prints is never read: Studio says it.
#[cfg(any(target_os = "windows", test))]
const REMOTE_FILES_LEFT: i32 = 2;

/// The lines that end an elevated script with [`REMOTE_FILES_LEFT`] when
/// `$handed` is not true and `$cfgDir` holds a remote-control file.
#[cfg(any(target_os = "windows", test))]
fn remote_files_left_script() -> String {
    format!(
        "foreach ($name in @({names})) {{\r\n\
         if (-not $handed -and (Get-Item -LiteralPath (Join-Path $cfgDir $name) -Force -ErrorAction SilentlyContinue)) {{ exit {REMOTE_FILES_LEFT} }}\r\n\
         }}\r\n",
        names = REMOTE_FILES.map(powershell_single_quote).join(", "),
    )
}

/// The lines of an elevated script that run `orender hand-remote-files
/// {args}`, and set `$handed` to whether it did. Run as an administrator, so
/// only an `orender.exe` installed for everyone: under `%ProgramFiles%`
/// (resolved, no link on the way), and owned, with every folder up to
/// Program Files, by SYSTEM, the administrators or TrustedInstaller, none
/// of which lets another account write to, delete, re-permission or take
/// it (an installer may open a folder of its own to users), nor has a
/// conditional entry, which .NET does not list. Studio run from
/// elsewhere (a build folder, a download) does not run it, and says what to
/// run, as an administrator, once it is installed.
#[cfg(any(target_os = "windows", test))]
fn hand_remote_files_script(orender: &str, args: &str) -> String {
    format!(
        "$handed = $false\r\n\
         $orender = {orender}\r\n\
         $trusted = $false\r\n\
         try {{\r\n\
         $resolved = (Get-Item -LiteralPath $orender -Force -ErrorAction Stop)\r\n\
         $full = [IO.Path]::GetFullPath($resolved.FullName)\r\n\
         $linked = $false\r\n\
         $p = $resolved\r\n\
         while ($p) {{\r\n\
         if ($p.Attributes -band [IO.FileAttributes]::ReparsePoint) {{ $linked = $true }}\r\n\
         if ($p -is [IO.FileInfo]) {{ $p = $p.Directory }} else {{ $p = $p.Parent }}\r\n\
         }}\r\n\
         foreach ($root in @($env:ProgramFiles, ${{env:ProgramW6432}}) | Where-Object {{ $_ }}) {{\r\n\
         $prefix = [IO.Path]::GetFullPath($root).TrimEnd('\\') + '\\'\r\n\
         if (-not $linked -and $full.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {{ $trusted = $true; $top = $prefix.TrimEnd('\\') }}\r\n\
         }}\r\n\
         if ($trusted) {{\r\n\
         $admins = @('S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')\r\n\
         $write = 0x2 -bor 0x4 -bor 0x10 -bor 0x40 -bor 0x100 -bor 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x10000000 -bor 0x40000000\r\n\
         $p = $resolved\r\n\
         while ($p -and $p.FullName.TrimEnd('\\').Length -ge $top.Length) {{\r\n\
         $acl = Get-Acl -LiteralPath $p.FullName -ErrorAction Stop\r\n\
         if ($acl.GetSecurityDescriptorSddlForm('Access') -match '\\((XA|ZA);') {{ $trusted = $false }}\r\n\
         if ($admins -notcontains $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value) {{ $trusted = $false }}\r\n\
         foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {{\r\n\
         if ($rule.AccessControlType -ne 'Allow') {{ continue }}\r\n\
         if ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) {{ continue }}\r\n\
         if ($admins -contains $rule.IdentityReference.Value) {{ continue }}\r\n\
         if ([int64]$rule.FileSystemRights -band $write) {{ $trusted = $false }}\r\n\
         }}\r\n\
         if ($p -is [IO.FileInfo]) {{ $p = $p.Directory }} else {{ $p = $p.Parent }}\r\n\
         }}\r\n\
         }}\r\n\
         }} catch {{ $trusted = $false }}\r\n\
         if ($trusted) {{\r\n\
         & $full hand-remote-files {args}\r\n\
         $handed = $LASTEXITCODE -eq 0\r\n\
         }}\r\n",
        orender = powershell_single_quote(orender),
    )
}

/// The elevated script that removes the renderer service: stopped (and
/// waited for), the engine's remote-control identity and paired clients
/// handed back to the account removing it (`orender` is Studio's own
/// renderer, which knows `hand-remote-files`; `None` when there is none,
/// and they are left as they are), then deleted. One script, so one
/// prompt. Files not handed back are not the removal's failure: the script
/// exits with [`REMOTE_FILES_LEFT`] for Studio to say so.
#[cfg(any(target_os = "windows", test))]
fn windows_service_uninstall_script(orender: Option<&str>) -> String {
    // Only once the service has stopped: a running service could still
    // rewrite the files it is losing. Waited for in any case (at most 30
    // seconds): a service deleted while it stops stays marked for deletion,
    // and installing it again fails until it has.
    let hand_back = match orender {
        Some(orender) => format!(
            "if ($stopped) {{\r\n\
             {hand}\
             }}\r\n",
            hand = hand_remote_files_script(orender, "--to me --dir $cfgDir"),
        ),
        None => String::new(),
    };
    format!(
        "$handed = $false\r\n\
         try {{\r\n\
         $cfgDir = Join-Path $env:ProgramData 'omniphony'\r\n\
         Stop-Service -Name {name} -NoWait -ErrorAction SilentlyContinue\r\n\
         $stopped = $false\r\n\
         try {{ $svc = Get-Service -Name {name} -ErrorAction Stop; $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30)); $stopped = $true }} catch {{ }}\r\n\
         {hand_back}\
         & sc.exe delete {name} | Out-Null\r\n\
         if ($LASTEXITCODE -ne 0) {{ throw \"sc.exe delete returned $LASTEXITCODE\" }}\r\n\
         {left}\
         exit 0\r\n\
         }} catch {{\r\n\
         Write-Error $_\r\n\
         exit 1\r\n\
         }}\r\n",
        name = powershell_single_quote(ORENDER_SERVICE_NAME),
        left = remote_files_left_script(),
    )
}

/// Run `script` in an elevated PowerShell (one prompt), passed encoded on
/// its command line (`-EncodedCommand`: base64, nothing to mangle), not in a
/// temporary file another process could swap before it runs. `Ok(false)`
/// when it did its work but left remote-control files where they were
/// ([`REMOTE_FILES_LEFT`]).
#[cfg(target_os = "windows")]
fn run_elevated_script(script: &str, action: &str) -> Result<bool, String> {
    let command = format!(
        "$p = Start-Process powershell \
         -ArgumentList @('-NoProfile','-NonInteractive','-EncodedCommand',{}) \
         -Verb RunAs -Wait -PassThru; \
         if ($p) {{ exit $p.ExitCode }} else {{ exit 1 }}",
        powershell_single_quote(&powershell_encoded_command(script)),
    );
    let mut ps_cmd = ProcessCommand::new("powershell");
    ps_cmd.args(["-NoProfile", "-NonInteractive", "-Command", &command]);
    crate::host::process::hide_console(&mut ps_cmd);
    let output = ps_cmd.output().map_err(|e| format!("{action}: {e}"))?;
    elevated_script_result(&output, action)
}

/// [`run_elevated_script`]'s answer from the finished PowerShell.
#[cfg(any(target_os = "windows", test))]
fn elevated_script_result(output: &std::process::Output, action: &str) -> Result<bool, String> {
    if output.status.code() == Some(REMOTE_FILES_LEFT) {
        return Ok(false);
    }
    command_result(output, action).map(|_| true)
}

/// The service is installed (`installed`) or removed, but remote-control
/// files were not handed over: what Studio says of it, and what to run.
#[cfg(any(target_os = "windows", test))]
fn remote_files_left_message(installed: bool, config_dir: &str) -> String {
    let key = if installed {
        "osc.service.remoteFilesNotGiven"
    } else {
        "osc.service.remoteFilesNotReturned"
    };
    crate::i18n::tf(key, &[("path", config_dir)])
}

/// The config directory of the renderer service, `$cfgDir` in the scripts.
#[cfg(target_os = "windows")]
fn windows_service_config_dir() -> String {
    let base = env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    PathBuf::from(base).join("omniphony").display().to_string()
}

#[cfg(target_os = "windows")]
fn run_elevated_windows(program: &str, args: &[String], action: &str) -> Result<String, String> {
    let arg_list = if args.is_empty() {
        "@()".to_string()
    } else {
        format!(
            "@({})",
            args.iter()
                .map(|arg| powershell_single_quote(arg))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let command = format!(
        "$p = Start-Process -FilePath {} -ArgumentList {} -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
        powershell_single_quote(program),
        arg_list
    );
    let mut cmd = ProcessCommand::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &command]);
    run_command(cmd, action)
}

/// Which word of an `ExecStart=` line is being written: systemd substitutes
/// `$NAME` in the arguments, and not in the path of the executable.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, PartialEq)]
enum ExecWord {
    Executable,
    Argument,
}

/// One word of an `ExecStart=` line, as systemd reads it back
/// (systemd.syntax(7), "Quoting"; systemd.service(5), "Command lines").
///
/// A word made only of the characters below is written as it is, so the unit
/// of an ordinary install carries no quotes. Anything else goes between double
/// quotes with `\` and `"` escaped: systemd does not know `\ ` and refuses the
/// unit when the executable's path is written that way. The quotes do not stop
/// a specifier or a variable from being expanded, so `%` is doubled, and `$`
/// too where systemd would substitute it.
///
/// systemd refuses an executable whose path holds a quote, a backslash or a
/// control character however it is written; nothing here can change that.
///
/// `packaging/installer/linux/install.sh` writes the executable's path by the
/// same rule; keep the two alike.
#[cfg(any(target_os = "linux", test))]
fn systemd_quote_word(value: &str, word: ExecWord) -> String {
    let plain = |ch: char| ch.is_ascii_alphanumeric() || "_./@:+-".contains(ch);
    if !value.is_empty() && value.chars().all(plain) {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            // A line break would end the setting.
            '\n' => out.push_str("\\n"),
            '%' => out.push_str("%%"),
            '$' if word == ExecWord::Argument => out.push_str("$$"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// The systemd user unit for `exec_path args…`. The Studio deb and the AUR
/// `orender` package ship the text this returns for `/usr/bin/orender` and the
/// default settings (`packaging/systemd/omniphony-renderer.service`, checked by
/// a test), so a packaged unit and one Studio installs replace each other.
#[cfg(any(target_os = "linux", test))]
fn linux_service_unit(exec_path: &Path, args: &[String]) -> String {
    let mut exec = Vec::with_capacity(args.len() + 1);
    exec.push(systemd_quote_word(
        &exec_path.display().to_string(),
        ExecWord::Executable,
    ));
    exec.extend(
        args.iter()
            .map(|arg| systemd_quote_word(arg, ExecWord::Argument)),
    );
    format!(
        "[Unit]\nDescription=Omniphony Renderer\nAfter=graphical-session.target pipewire.service wireplumber.service\nWants=graphical-session.target\n\n[Service]\nType=notify\nExecStart={}\nRestart=on-failure\nRestartSec=2\nKillSignal=SIGINT\nTimeoutStopSec=30\n\n[Install]\nWantedBy=default.target\n",
        exec.join(" ")
    )
}

/// What the AppImage runtime tells the process it starts, read once by the
/// install command and built by hand in the tests.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct AppImageEnv {
    /// `$APPDIR`: where the image is mounted (or extracted, with
    /// `--appimage-extract-and-run`), removed when the AppImage exits.
    appdir: Option<PathBuf>,
    /// `$TMPDIR`, under which the runtime makes its `.mount_*` directory when
    /// it is set; `/tmp` otherwise.
    tmpdir: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
impl AppImageEnv {
    fn from_env() -> Self {
        let var = |name| {
            env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            appdir: var("APPDIR"),
            tmpdir: var("TMPDIR"),
        }
    }
}

/// Whether `path` lies inside an AppImage's mount: under `$APPDIR`, or in a
/// `.mount_*` directory right under `/tmp` or `$TMPDIR`, the runtime's mount
/// point (which also catches an orender found in *another* running AppImage).
/// A unit naming such a path stops working when that AppImage exits.
#[cfg(any(target_os = "linux", test))]
fn inside_appimage_mount(path: &Path, env: &AppImageEnv) -> bool {
    if env
        .appdir
        .as_deref()
        .is_some_and(|appdir| path.starts_with(appdir))
    {
        return true;
    }
    let tmp_roots = [Some(Path::new("/tmp")), env.tmpdir.as_deref()];
    path.ancestors().any(|dir| {
        let is_mount = dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".mount_"));
        is_mount
            && tmp_roots
                .iter()
                .flatten()
                .any(|root| dir.parent() == Some(*root))
    })
}

/// `(installed, running)` from `systemctl --user show -p LoadState -p
/// UnitFileState -p ActiveState`. Installed means enabled, or running: the
/// unit the Studio deb and the AUR package ship is loaded but disabled until
/// the user enables it, and is offered for installation like a missing one.
#[cfg(any(target_os = "linux", test))]
fn systemd_service_state(show: &str) -> (bool, bool) {
    let mut loaded = false;
    let mut enabled = false;
    let mut running = false;
    for line in show.lines() {
        match line.trim().split_once('=') {
            Some(("LoadState", value)) => loaded = value == "loaded",
            Some(("UnitFileState", value)) => {
                enabled = matches!(
                    value,
                    "enabled" | "enabled-runtime" | "linked" | "linked-runtime" | "alias"
                )
            }
            Some(("ActiveState", value)) => {
                running = matches!(value, "active" | "reloading" | "refreshing")
            }
            _ => {}
        }
    }
    let running = loaded && running;
    (loaded && (enabled || running), running)
}

#[cfg(target_os = "linux")]
fn linux_user_service_name() -> String {
    format!("{ORENDER_SERVICE_NAME}.service")
}

#[cfg(target_os = "linux")]
fn linux_user_service_dir() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or_else(|| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join(".config/systemd/user"))
}

#[cfg(target_os = "linux")]
fn run_user_systemctl(args: &[&str], action: &str) -> Result<String, String> {
    let mut cmd = ProcessCommand::new("systemctl");
    cmd.arg("--user").args(args);
    run_command(cmd, action)
}

#[cfg(target_os = "windows")]
fn windows_service_bin_path(exec_path: &PathBuf, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(format!("\"{}\"", exec_path.display()));
    for arg in args {
        let escaped = arg.replace('"', "\\\"");
        if escaped.contains(' ') || escaped.contains('\t') {
            parts.push(format!("\"{}\"", escaped));
        } else {
            parts.push(escaped);
        }
    }
    parts.join(" ")
}

/// Whether a managed orender service instance is running (watchdog gate: a
/// service-owned renderer must not be doubled by an auto-started one).
pub fn orender_service_running() -> bool {
    get_orender_service_status()
        .map(|status| status.running)
        .unwrap_or(false)
}

pub fn get_orender_service_status() -> Result<OrenderServiceStatus, String> {
    #[cfg(target_os = "linux")]
    {
        let service_name = linux_user_service_name();
        let output = crate::host::process::capture(
            ProcessCommand::new("systemctl").args([
                "--user",
                "show",
                "-p",
                "LoadState",
                "-p",
                "UnitFileState",
                "-p",
                "ActiveState",
                &service_name,
            ]),
            std::time::Duration::from_secs(2),
        )
        .map_err(|e| format!("query service status: {e}"))?;
        let (installed, running) = if output.status.success() {
            systemd_service_state(&String::from_utf8_lossy(&output.stdout))
        } else {
            (false, false)
        };
        return Ok(OrenderServiceStatus {
            installed,
            running,
            manager: "systemd-user",
        });
    }

    #[cfg(target_os = "windows")]
    {
        let output = crate::host::process::capture(
            ProcessCommand::new("sc").args(["query", ORENDER_SERVICE_NAME]),
            std::time::Duration::from_secs(2),
        )
        .map_err(|e| format!("query service status: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let missing =
            stdout.contains("1060") || stderr.contains("1060") || stdout.contains("does not exist");
        let installed = output.status.success() && !missing;
        let running = installed && stdout.contains("RUNNING");
        return Ok(OrenderServiceStatus {
            installed,
            running,
            manager: "scm",
        });
    }

    #[allow(unreachable_code)]
    Err("service management is not supported on this platform".to_string())
}

/// Installing the service makes it the owner of the renderer, so turn off the
/// auto-start watchdog — otherwise it would spawn a competing CLI standby — and
/// suppress any in-flight check. The user can re-enable auto-start afterwards.
fn disable_autostart_for_service(state: &SharedState) {
    if let Err(error) = state.config.update(|cfg| cfg.auto_start_renderer = false) {
        log::warn!("[osc] {error}");
    }
    state.watchdog.lock().unwrap().suppressed = true;
}

pub fn install_orender_service(
    app: &HostPaths,
    state: &SharedState,
    host: String,
    osc_rx_port: u16,
    osc_port: u16,
    orender_path: Option<String>,
    log_level: Option<String>,
) -> Result<serde_json::Value, String> {
    let orender_binary = resolve_orender_binary(app, orender_path)?;
    // Refused before anything is stopped or written.
    #[cfg(target_os = "linux")]
    if inside_appimage_mount(&orender_binary, &AppImageEnv::from_env()) {
        return Err(crate::i18n::tf(
            "osc.service.appImageRefused",
            &[("path", &orender_binary.display().to_string())],
        ));
    }

    stop_non_service_orender_if_running(state)?;

    let spec = orender_launch_spec(
        state,
        orender_binary,
        host,
        osc_rx_port,
        osc_port,
        log_level,
    );

    #[cfg(target_os = "linux")]
    {
        let service_name = linux_user_service_name();
        let unit_dir = linux_user_service_dir()?;
        let unit_path = unit_dir.join(&service_name);
        std::fs::create_dir_all(&unit_dir).map_err(|e| {
            format!(
                "install service: failed to create {}: {e}",
                unit_dir.display()
            )
        })?;
        std::fs::write(
            &unit_path,
            linux_service_unit(&spec.orender_path, &spec.args),
        )
        .map_err(|e| {
            format!(
                "install service: failed to write {}: {e}",
                unit_path.display()
            )
        })?;
        run_user_systemctl(&["daemon-reload"], "install service")?;
        run_user_systemctl(&["enable", &service_name], "install service")?;
        disable_autostart_for_service(&state);
        return Ok(serde_json::json!({
            "command": format!("systemctl --user enable {service_name}")
        }));
    }

    #[cfg(target_os = "windows")]
    {
        let bin_path = windows_service_bin_path(&spec.orender_path, &spec.args);

        // New-Service takes the BinaryPathName (which holds embedded double
        // quotes) as a PowerShell parameter, passed straight to CreateService:
        // Start-Process -ArgumentList mangles embedded double quotes when it
        // builds sc.exe's command line, which is why `sc.exe create` silently
        // failed. The script goes to the elevated PowerShell encoded on its
        // command line (`-EncodedCommand`: base64, nothing to mangle), not in
        // a temporary file another process could swap before it runs.
        let script =
            windows_service_install_script(&bin_path, &spec.orender_path.display().to_string());
        let handed = run_elevated_script(&script, "install service")?;

        disable_autostart_for_service(&state);
        if !handed {
            // Installed all the same: said where Studio says what failed.
            return Err(remote_files_left_message(
                true,
                &windows_service_config_dir(),
            ));
        }
        return Ok(serde_json::json!({
            "command": format!("sc create {} binPath= {}", ORENDER_SERVICE_NAME, bin_path)
        }));
    }

    #[allow(unreachable_code)]
    Err("service management is not supported on this platform".to_string())
}

pub fn uninstall_orender_service(app: &HostPaths) -> Result<(), String> {
    // Windows only: the renderer that hands the remote-control files back.
    #[cfg(not(target_os = "windows"))]
    let _ = app;
    #[cfg(target_os = "linux")]
    {
        let service_name = linux_user_service_name();
        let unit_path = linux_user_service_dir()?.join(&service_name);
        let _ = run_user_systemctl(&["stop", &service_name], "uninstall service");
        let _ = run_user_systemctl(&["disable", &service_name], "uninstall service");
        if unit_path.exists() {
            std::fs::remove_file(&unit_path).map_err(|e| {
                format!(
                    "uninstall service: failed to remove {}: {e}",
                    unit_path.display()
                )
            })?;
        }
        run_user_systemctl(&["daemon-reload"], "uninstall service")?;
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        let orender = resolve_orender_binary(app, None)
            .map(|path| path.display().to_string())
            .map_err(|e| {
                log::warn!("uninstall service: remote-control files left as they are: {e}")
            })
            .ok();
        let handed = run_elevated_script(
            &windows_service_uninstall_script(orender.as_deref()),
            "uninstall service",
        )?;
        if !handed {
            // Removed all the same: said where Studio says what failed.
            return Err(remote_files_left_message(
                false,
                &windows_service_config_dir(),
            ));
        }
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("service management is not supported on this platform".to_string())
}

pub fn start_orender_service() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let service_name = linux_user_service_name();
        run_user_systemctl(&["start", &service_name], "start service")?;
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        run_elevated_windows(
            "sc.exe",
            &["start".to_string(), ORENDER_SERVICE_NAME.to_string()],
            "start service",
        )?;
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("service management is not supported on this platform".to_string())
}

pub fn stop_orender_service() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let service_name = linux_user_service_name();
        run_user_systemctl(&["stop", &service_name], "stop service")?;
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        run_elevated_windows(
            "sc.exe",
            &["stop".to_string(), ORENDER_SERVICE_NAME.to_string()],
            "stop service",
        )?;
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("service management is not supported on this platform".to_string())
}

pub fn restart_orender_service() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let service_name = linux_user_service_name();
        run_user_systemctl(&["restart", &service_name], "restart service")?;
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        let command = format!(
            "$p = Start-Process -FilePath powershell -ArgumentList @('-NoProfile','-NonInteractive','-Command',{}) -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
            powershell_single_quote(&format!(
                "Restart-Service -Name '{}' -Force -ErrorAction Stop",
                ORENDER_SERVICE_NAME
            ))
        );
        let mut cmd = ProcessCommand::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &command]);
        run_command(cmd, "restart service")?;
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("service management is not supported on this platform".to_string())
}

pub fn restart_pipewire_services() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        run_user_systemctl(&["restart", "pipewire", "wireplumber"], "restart pipewire")?;
        return Ok(());
    }

    #[allow(unreachable_code)]
    Err("PipeWire restart is only supported on Linux".to_string())
}

/// Spawn the renderer from a resolved launch spec, keeping the `Child` in the
/// shared state so the watchdog can detect fast failures and the exit hook can
/// take it down with Studio. Used by the manual `launch_orender` command and
/// by the auto-start watchdog.
fn spawn_orender_process(
    state: &SharedState,
    spec: &OrenderLaunchSpec,
) -> Result<serde_json::Value, String> {
    let log_path = default_orender_log_path();
    // The environment's namespace may not exist yet on a first launch, unlike
    // the temp dir the built-in default lands in.
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let stdout = File::create(&log_path).map_err(|e| format!("failed to create log file: {e}"))?;
    let stderr = stdout
        .try_clone()
        .map_err(|e| format!("failed to clone log file handle: {e}"))?;

    #[allow(unused_mut)]
    let mut cmd = ProcessCommand::new(&spec.orender_path);
    cmd.args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    // The bridges the player is configured with in mpv.conf, as the exact
    // files, a path list (a folder would let the engine load other bridges
    // sitting beside them). They only take part in the engine's
    // auto-discovery: `render.bridge_paths` in its config wins over them. A
    // bridge variable set in Studio's own environment is inherited and wins
    // over mpv.conf.
    if let Some(files) = mpv_bridge::bridge_file_for_renderer(
        std::env::var_os(mpv_bridge::BRIDGE_FILE_ENV).as_ref(),
        std::env::var_os(mpv_bridge::BRIDGE_DIR_ENV).as_ref(),
        &mpv_bridge::MpvPaths::from_env(),
    ) {
        cmd.env(mpv_bridge::BRIDGE_FILE_ENV, files);
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const NORMAL_PRIORITY_CLASS: u32 = 0x0000_0020;
        cmd.creation_flags(CREATE_NO_WINDOW | NORMAL_PRIORITY_CLASS);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch orender: {e}"))?;

    {
        let mut guard = state.renderer_child.lock().unwrap();
        // A previously tracked child that already exited is just dropped;
        // a still-running one is left alone (it owns the OSC port and the
        // new instance will negotiate it via --osc-yield).
        *guard = Some(child);
    }
    {
        let mut wd = state.watchdog.lock().unwrap();
        wd.last_spawn_at = Some(std::time::Instant::now());
        wd.awaiting_answer = true;
    }
    // The goodbye has been answered: this is the renderer that replaces it.
    state.stats.goodbye.forget();

    Ok(serde_json::json!({
        "command": format!("{} {}", spec.orender_path.display(), spec.args.join(" ")),
        "logPath": log_path.display().to_string()
    }))
}

/// Why the local renderer's last automatic start failed, and the log it
/// writes to, for the banner shown while no engine answers. `None` when the
/// last start did not fail, after a re-arm, and once a renderer connected.
pub fn autostart_failure(state: &SharedState) -> Option<(String, PathBuf)> {
    let failure = state.watchdog.lock().unwrap().last_failure.clone()?;
    Some((failure, default_orender_log_path()))
}

/// Watchdog entry point: launch a standby renderer from the saved OSC config
/// (binary discovery only — no user-supplied path or log level).
pub fn autostart_orender(
    app: &HostPaths,
    state: &SharedState,
) -> Result<serde_json::Value, String> {
    let mut cfg = state.config.snapshot();
    let target = (*state.stats.target.lock().unwrap()).ok_or("no active renderer target")?;
    cfg.host = target.ip().to_string();
    cfg.osc_rx_port = target.port();
    let spec = resolve_orender_launch_spec(
        app,
        state,
        cfg.host.clone(),
        cfg.osc_rx_port,
        cfg.osc_port,
        None,
        None,
    )?;
    spawn_orender_process(state, &spec)
}

pub fn launch_orender(
    app: &HostPaths,
    state: &SharedState,
    host: String,
    osc_rx_port: u16,
    osc_port: u16,
    orender_path: Option<String>,
    log_level: Option<String>,
) -> Result<serde_json::Value, String> {
    let spec = resolve_orender_launch_spec(
        &app,
        &state,
        host,
        osc_rx_port,
        osc_port,
        orender_path,
        log_level,
    )?;
    // A manual launch is a deliberate user action: re-arm the watchdog.
    state.watchdog.lock().unwrap().rearm();
    spawn_orender_process(&state, &spec)
}

pub fn stop_orender(state: &SharedState) {
    // A manual stop is deliberate: suppress the auto-start watchdog so it does
    // not immediately respawn the renderer the user just asked to stop. Cleared
    // on the next manual launch or settings save (both re-arm the watchdog).
    state.watchdog.lock().unwrap().suppressed = true;
    send_control(
        &state.osc_tx,
        OscControlMsg::SendNoArgs {
            address: osc_contract::CONTROL_QUIT.to_string(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mismatch_is_only_claimed_when_both_paths_are_known_and_differ() {
        let ours = Some("/usr/bin/orender");
        let theirs = Some("/opt/other/orender");
        assert_eq!(
            renderer_mismatch(false, theirs, ours),
            Some(RendererMismatch::Foreign {
                running: "/opt/other/orender".into(),
                expected: "/usr/bin/orender".into(),
            })
        );
        assert_eq!(renderer_mismatch(false, ours, ours), None);
        // Half the answer is no answer: an unknown path must not be reported
        // as a mismatch.
        assert_eq!(renderer_mismatch(false, None, ours), None);
        assert_eq!(renderer_mismatch(false, theirs, None), None);
        assert_eq!(renderer_mismatch(false, Some("  "), ours), None);
        // An embedded producer is never one this Studio started.
        assert_eq!(renderer_mismatch(true, theirs, ours), None);
    }

    #[test]
    fn a_rebuilt_binary_is_the_same_renderer_running_an_older_build() {
        let ours = Some("/w/omniphony-renderer/target/release/orender");
        // What Linux reports once the binary was rebuilt under the process.
        let replaced = Some("/w/omniphony-renderer/target/release/orender (deleted)");
        assert_eq!(
            renderer_mismatch(false, replaced, ours),
            Some(RendererMismatch::Replaced {
                path: "/w/omniphony-renderer/target/release/orender".into(),
            })
        );
        // A replaced binary elsewhere is still someone else's renderer, shown
        // as reported.
        assert_eq!(
            renderer_mismatch(false, Some("/opt/other/orender (deleted)"), ours),
            Some(RendererMismatch::Foreign {
                running: "/opt/other/orender (deleted)".into(),
                expected: "/w/omniphony-renderer/target/release/orender".into(),
            })
        );
        assert_eq!(renderer_mismatch(true, replaced, ours), None);
    }

    fn is_quit(control: &crate::osc::Control) -> bool {
        matches!(control, crate::osc::Control::Send { address, args }
            if address == osc_contract::CONTROL_QUIT && args.is_empty())
    }

    /// A renderer that is not the service is told to quit, and waited for;
    /// with none connected there is nobody to tell.
    #[test]
    fn a_renderer_that_is_not_the_service_is_told_to_quit() {
        use std::sync::atomic::Ordering;
        let (state, outbox) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        stop_non_service_orender_if_running(&state).unwrap();
        assert!(outbox.try_recv().is_err());
        state.stats.registered.store(true, Ordering::Relaxed);
        std::thread::scope(|scope| {
            let stopping = scope.spawn(|| stop_non_service_orender_if_running(&state));
            let quit = outbox.recv_timeout(std::time::Duration::from_secs(5));
            // It goes, whatever it was told: the wait must end.
            state.stats.registered.store(false, Ordering::Relaxed);
            stopping.join().unwrap().unwrap();
            let quit = quit.unwrap();
            assert!(is_quit(&quit), "{quit:?}");
        });
        assert!(outbox.try_recv().is_err(), "once");
    }

    /// The restart banner's question, asked every frame, must come back at
    /// once while the worker is quitting the renderer: a renderer that does
    /// not answer the quit keeps the worker in its grace loop for two seconds,
    /// and the lock it took across that loop held every frame back with it.
    #[cfg(unix)]
    #[test]
    fn asking_whether_the_renderer_runs_never_waits_on_its_quit() {
        use crate::host::services::operations::{Action, Operations};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let (state, outbox) = crate::host::commands::tests::state_with_outbox(Arc::new(|| {}));
        let state = Arc::new(state);
        // Stands in for a renderer deaf to OSC: the quit runs its whole grace
        // period to the kill.
        let child = ProcessCommand::new("sh")
            .args(["-c", "exec sleep 30"])
            .spawn()
            .expect("sh and sleep are available on unix");
        *state.renderer_child.lock().unwrap() = Some(child);
        assert!(launched_renderer_running(&state));

        let quitting = {
            let state = Arc::clone(&state);
            std::thread::spawn(move || quit_launched_renderer(&state))
        };
        // The quit message goes out before the grace loop starts: once it is
        // here, the worker is in the loop.
        let quit = outbox
            .recv_timeout(Duration::from_secs(1))
            .expect("the quit is sent before the grace loop");
        assert!(is_quit(&quit), "{quit:?}");

        let asked = Instant::now();
        let action = Operations::default().restart_action(&state);
        let waited = asked.elapsed();
        assert!(
            matches!(action, Some(Action::Restart)),
            "the renderer is still ours while it is being quit"
        );
        assert!(
            waited < Duration::from_millis(500),
            "restart_action waited {waited:?} on the quit in progress"
        );

        quitting.join().unwrap();
        assert!(
            !launched_renderer_running(&state),
            "the grace period ended in a kill"
        );
    }

    #[test]
    fn powershell_encoded_commands_are_base64_of_utf16le() {
        assert_eq!(powershell_encoded_command(""), "");
        assert_eq!(powershell_encoded_command("hi"), "aABpAA==");
        assert_eq!(powershell_encoded_command("abc"), "YQBiAGMA");
        assert_eq!(powershell_encoded_command("é"), "6QA=");
    }

    /// Installing the service hands it the remote-control files (after the
    /// grants, never the install's failure); removing it hands them back to
    /// the account removing it, once it has stopped and before it goes, in
    /// the one elevated script.
    #[test]
    fn the_windows_service_takes_the_remote_control_files_and_gives_them_back() {
        let orender = r"C:\Program Files\Omniphony\orender.exe";
        let install = windows_service_install_script(r#""C:\x\orender.exe" render"#, orender);
        let hand = "& $full hand-remote-files --to service --dir $cfgDir";
        assert!(
            install.contains("$orender = 'C:\\Program Files\\Omniphony\\orender.exe'"),
            "{install}"
        );
        let at = install.find(hand).expect(&install);
        assert!(
            at > install.rfind("icacls $cfgFile").unwrap(),
            "after the grants"
        );
        assert!(at < install.find("exit 0").unwrap(), "{install}");
        let after = &install[at..install.find("exit 0").unwrap()];
        assert!(!after.contains("throw"), "{after}");

        let uninstall = windows_service_uninstall_script(Some(orender));
        let stop = uninstall
            .find("Stop-Service -Name 'omniphony-renderer' -NoWait")
            .unwrap();
        let back = uninstall
            .find("& $full hand-remote-files --to me")
            .expect(&uninstall);
        let delete = uninstall
            .find("& sc.exe delete 'omniphony-renderer'")
            .unwrap();
        assert!(stop < back && back < delete, "{uninstall}");
        let waited = uninstall.find("WaitForStatus('Stopped'").unwrap();
        assert!(stop < waited && waited < back, "{uninstall}");
        // Run as an administrator only from under Program Files.
        for script in [&install, &uninstall] {
            let checked = script.find("$env:ProgramFiles").unwrap();
            let run = script.find("& $full hand-remote-files").unwrap();
            assert!(checked < run, "{script}");
            let acl = script.find("Get-Acl").unwrap();
            assert!(checked < acl && acl < run, "{script}");
        }
        let without = windows_service_uninstall_script(None);
        assert!(!without.contains("hand-remote-files"), "{without}");
        // Deleted once stopped, with Studio's renderer or without.
        let waited = without.find("WaitForStatus('Stopped'").expect(&without);
        assert!(
            waited < without.find("& sc.exe delete").unwrap(),
            "{without}"
        );
        assert!(without.contains("& sc.exe delete 'omniphony-renderer'"));
    }

    /// Remote-control files a script could not hand over are said by its
    /// exit code (its window, and what it printed there, are gone), once it
    /// has done the rest, and Studio turns that into what to run.
    #[test]
    fn remote_control_files_left_behind_are_said_by_studio() {
        let orender = r"C:\Program Files\Omniphony\orender.exe";
        let left = "if (-not $handed -and (Get-Item -LiteralPath (Join-Path $cfgDir $name) -Force \
                    -ErrorAction SilentlyContinue)) { exit 2 }";
        for (script, last_step) in [
            (
                windows_service_install_script(r#""C:\x\orender.exe" render"#, orender),
                "hand-remote-files",
            ),
            (
                windows_service_uninstall_script(Some(orender)),
                "& sc.exe delete",
            ),
            (windows_service_uninstall_script(None), "& sc.exe delete"),
        ] {
            let at = script.find(left).expect(&script);
            assert!(script.find(last_step).unwrap() < at, "{script}");
            assert!(at < script.find("exit 0").unwrap(), "{script}");
            assert!(
                script.contains("@('remote-identity.pem', 'remote-clients.json')"),
                "{script}"
            );
            assert!(script.find("$handed = $false").unwrap() < at, "{script}");
            assert!(script.find("$cfgDir = ").unwrap() < at, "{script}");
            assert!(!script.contains("Write-Warning"), "never read: {script}");
        }
        // The names are the engine's.
        let engine =
            include_str!("../../../../../omniphony-renderer/orender_engine/src/pairing_client.rs");
        for name in REMOTE_FILES {
            assert!(
                engine.contains(&format!("_FILE: &str = \"{name}\"")),
                "{name}"
            );
        }

        let dir = r"C:\ProgramData\omniphony";
        for (installed, to) in [(true, "service"), (false, "me")] {
            let said = remote_files_left_message(installed, dir);
            let run = format!("orender hand-remote-files --to {to} --dir \"{dir}\"");
            assert!(said.contains(&run), "{said}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_elevated_scripts_exit_code_says_whether_files_were_left() {
        use std::os::unix::process::ExitStatusExt;
        let exited = |code: i32| std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: b"refused".to_vec(),
        };
        assert_eq!(elevated_script_result(&exited(0), "x"), Ok(true));
        assert_eq!(
            elevated_script_result(&exited(REMOTE_FILES_LEFT), "x"),
            Ok(false)
        );
        assert_eq!(
            elevated_script_result(&exited(1), "x"),
            Err("x: refused".to_string())
        );
    }

    /// The service Studio installs runs on its own account, never
    /// LocalSystem, with no privilege to climb with, and is deleted when it
    /// cannot be moved there.
    #[test]
    fn the_windows_service_is_not_local_system() {
        let script = windows_service_install_script(
            r#""C:\Program Files\Omniphony\orender.exe" render"#,
            r"C:\Program Files\Omniphony\orender.exe",
        );
        // Created on its account in one call, its command line verbatim.
        assert!(
            script.contains(
                r#"Start-Process -FilePath 'sc.exe' -ArgumentList 'create "omniphony-renderer" binPath= "\"C:\Program Files\Omniphony\orender.exe\" render" start= demand obj= "NT SERVICE\omniphony-renderer" DisplayName= "Omniphony Renderer"'"#
            ),
            "{script}"
        );
        assert!(
            !script.contains("New-Service"),
            "never a LocalSystem service first"
        );
        assert!(!script.contains("obj= 'LocalSystem'"));
        assert!(
            script.contains(
                "& sc.exe privs 'omniphony-renderer' 'SeChangeNotifyPrivilege/SeCreateGlobalPrivilege'"
            ),
            "{script}"
        );
        assert!(!WINDOWS_SERVICE_PRIVILEGES.contains("SeImpersonate"));
        assert!(script.contains("if ($created) { & sc.exe delete 'omniphony-renderer'"));
        assert!(script.contains("'NT SERVICE\\omniphony-renderer:(OI)(CI)M'"));
        // Never recursive, never through a link.
        assert!(!script.contains(" /T"), "{script}");
        assert_eq!(script.matches("Assert-NotLink $cfg").count(), 3, "{script}");
        assert_eq!(script.matches("/L | Out-Null").count(), 2, "{script}");
        assert_eq!(
            script.matches("icacls $cfg").count(),
            2,
            "one grant each: {script}"
        );
        assert!(script.contains("LinkType -eq 'HardLink'"), "{script}");
        // A grant refused is the install's failure, the service deleted,
        // and says which object (review remark 70).
        assert_eq!(
            script
                .matches("could not be granted to the service (icacls returned $LASTEXITCODE)")
                .count(),
            2,
            "{script}"
        );
        assert!(
            script.contains("throw \"$cfgFile could not be granted"),
            "{script}"
        );
        assert!(
            script.contains("throw \"$cfgDir could not be granted"),
            "{script}"
        );
    }

    /// A Windows argument quoted for the C runtime splits back to itself.
    #[test]
    fn a_windows_argument_is_quoted_as_the_runtime_reads_it() {
        assert_eq!(windows_command_line_arg("plain"), r#""plain""#);
        assert_eq!(windows_command_line_arg(r#"a "b" c"#), r#""a \"b\" c""#);
        assert_eq!(windows_command_line_arg(r"C:\dir\"), r#""C:\dir\\""#);
        assert_eq!(windows_command_line_arg(r#"x\"y"#), r#""x\\\"y""#);
        assert_eq!(
            windows_command_line_arg(r"NT SERVICE\x"),
            r#""NT SERVICE\x""#
        );
    }

    /// The installer creates the same service as Studio's "Install service".
    #[test]
    fn the_installer_service_account_is_studios() {
        const INSTALLER: &str = "packaging/installer/windows/omniphony.nsi";
        let root = repo_root().expect("tests run from a source tree");
        let nsi = std::fs::read_to_string(root.join(INSTALLER))
            .unwrap_or_else(|e| panic!("{INSTALLER}: {e}"));
        assert!(nsi.contains(&format!("!define SERVICE_NAME \"{ORENDER_SERVICE_NAME}\"")));
        assert!(nsi.contains("!define SERVICE_ACCOUNT \"NT SERVICE\\${SERVICE_NAME}\""));
        assert!(nsi.contains(&format!(
            "!define SERVICE_PRIVILEGES \"{WINDOWS_SERVICE_PRIVILEGES}\""
        )));
        assert_eq!(windows_service_account(), "NT SERVICE\\omniphony-renderer");
    }

    /// The unit the Studio deb and the AUR `orender` package install, from
    /// the repository root. Both put `orender` at `/usr/bin/orender`, so one
    /// file serves both.
    const SHIPPED_UNIT: &str = "packaging/systemd/omniphony-renderer.service";

    #[test]
    fn the_shipped_unit_is_the_one_install_service_writes() {
        let root = repo_root().expect("tests run from a source tree");
        let shipped = std::fs::read_to_string(root.join(SHIPPED_UNIT))
            .unwrap_or_else(|e| panic!("{SHIPPED_UNIT}: {e}"))
            .replace("\r\n", "\n");
        // The leading `#` block explains the file; systemd ignores it, and the
        // rest must be byte for byte what Studio writes.
        let body = shipped
            .lines()
            .skip_while(|line| line.starts_with('#') || line.is_empty())
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        assert!(
            shipped.starts_with('#'),
            "{SHIPPED_UNIT} keeps its header saying where its settings come from"
        );
        let defaults = crate::host::config::OscConfig::default();
        // Studio's defaults: `default_orender_input_path()` with neither
        // `$TMPDIR` nor `OMNIPHONY_INPUT_PIPE` set, the default OSC target,
        // and the default log level.
        let args = orender_render_args(
            Path::new("/tmp/orender.pipe"),
            &defaults.host,
            crate::host::runtime_env::DEFAULT_OSC_RX_PORT,
            None,
        );
        assert_eq!(
            body,
            linux_service_unit(Path::new("/usr/bin/orender"), &args),
            "{SHIPPED_UNIT} drifted from linux_service_unit(); regenerate it"
        );
    }

    /// The whole `ExecStart=` line of the unit for `exec_path args…`.
    fn exec_start(exec_path: &str, args: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        linux_service_unit(Path::new(exec_path), &args)
            .lines()
            .find(|line| line.starts_with("ExecStart="))
            .expect("the unit has an ExecStart line")
            .to_string()
    }

    #[test]
    fn a_word_systemd_reads_as_it_is_carries_no_quotes() {
        assert_eq!(
            exec_start(
                "/home/u/.local/lib/omniphony/studio/orender",
                &["render", "/tmp/orender.pipe", "--osc-host", "127.0.0.1"]
            ),
            "ExecStart=/home/u/.local/lib/omniphony/studio/orender render \
             /tmp/orender.pipe --osc-host 127.0.0.1"
        );
        // Every character install.sh writes without quotes.
        assert_eq!(
            exec_start("/opt/a_b.c@d:e+f-g/orender", &[]),
            "ExecStart=/opt/a_b.c@d:e+f-g/orender"
        );
    }

    #[test]
    fn a_path_with_a_space_goes_between_double_quotes() {
        // systemd 262 refuses `/home/u/sp\ ace/orender`: "Ignoring unknown
        // escape sequences", "Executable path contains special characters",
        // and the unit never starts.
        assert_eq!(
            exec_start("/home/u/sp ace/orender", &["render", "/run/my pipe"]),
            r#"ExecStart="/home/u/sp ace/orender" render "/run/my pipe""#
        );
        assert_eq!(
            exec_start("/home/u/t\tab/orender", &[]),
            "ExecStart=\"/home/u/t\tab/orender\""
        );
        // Not ASCII: quoted, and otherwise left alone.
        assert_eq!(
            exec_start("/home/Zoé/orender", &["it's"]),
            r#"ExecStart="/home/Zoé/orender" "it's""#
        );
    }

    #[test]
    fn a_quote_and_a_backslash_are_escaped_inside_the_quotes() {
        assert_eq!(
            exec_start(r#"/home/u/quo"te/orender"#, &[r#"say "hi""#]),
            r#"ExecStart="/home/u/quo\"te/orender" "say \"hi\"""#
        );
        assert_eq!(
            exec_start(r"/home/u/back\slash/orender", &[r"ends with\"]),
            r#"ExecStart="/home/u/back\\slash/orender" "ends with\\""#
        );
        // A line break would end the setting; systemd reads `\n` back as one.
        assert_eq!(
            exec_start("/opt/orender", &["two\nlines"]),
            r#"ExecStart=/opt/orender "two\nlines""#
        );
    }

    #[test]
    fn what_systemd_would_expand_is_doubled() {
        // A specifier is expanded everywhere, quoted or not.
        assert_eq!(
            exec_start("/home/u/100%h/orender", &["%n"]),
            r#"ExecStart="/home/u/100%%h/orender" "%%n""#
        );
        // A variable only in the arguments: in the path, `$$` would stay two
        // characters and name a file that does not exist.
        assert_eq!(
            exec_start("/home/u/$HOME/orender", &["$HOME", "${HOME}"]),
            r#"ExecStart="/home/u/$HOME/orender" "$$HOME" "$${HOME}""#
        );
    }

    #[test]
    fn an_empty_argument_is_still_an_argument() {
        assert_eq!(
            exec_start("/opt/orender", &["--name", ""]),
            r#"ExecStart=/opt/orender --name """#
        );
    }

    #[test]
    fn the_render_args_carry_only_what_differs_from_the_defaults() {
        let base = orender_render_args(Path::new("/p"), " 10.0.0.2 ", 9100, None);
        assert_eq!(
            base.join(" "),
            "render /p --continuous --enable-vbap --osc --osc-host 10.0.0.2 \
             --osc-port 9100 --osc-rx-port 9100 --osc-yield"
        );
        assert_eq!(
            orender_render_args(Path::new("/p"), "h", 1, Some(" info ")),
            orender_render_args(Path::new("/p"), "h", 1, None)
        );
        assert_eq!(
            orender_render_args(Path::new("/p"), "h", 1, Some("nonsense")),
            orender_render_args(Path::new("/p"), "h", 1, None)
        );
        let full = orender_render_args(Path::new("/p"), "h", 1, Some("debug"));
        assert!(full.ends_with(&[
            "--osc-yield".to_string(),
            "--loglevel".to_string(),
            "debug".to_string(),
        ]));
        // Levels are asked for by the client that wants them, never from the
        // command line: that subscription could not be turned off.
        assert!(!full.iter().any(|arg| arg == "--osc-metering"));
    }

    #[test]
    fn an_orender_inside_an_appimage_mount_is_recognised() {
        let none = AppImageEnv::default();
        let running = AppImageEnv {
            appdir: Some("/tmp/.mount_OmniphA1b2C3".into()),
            tmpdir: None,
        };
        let inside = Path::new("/tmp/.mount_OmniphA1b2C3/usr/bin/orender");
        assert!(inside_appimage_mount(inside, &running));
        // Without the runtime's variables (an orender path remembered from an
        // earlier run, another AppImage's mount), the mount point still tells.
        assert!(inside_appimage_mount(inside, &none));
        assert!(inside_appimage_mount(
            Path::new("/tmp/.mount_Other999/usr/bin/orender"),
            &running
        ));
        // `--appimage-extract-and-run` extracts under a name of its own and
        // deletes it on exit; `$APPDIR` names it.
        let extracted = AppImageEnv {
            appdir: Some("/tmp/appimage_extracted_0123abcd".into()),
            tmpdir: None,
        };
        assert!(inside_appimage_mount(
            Path::new("/tmp/appimage_extracted_0123abcd/usr/bin/orender"),
            &extracted
        ));
        // The runtime mounts under `$TMPDIR` when it is set.
        let moved_tmp = AppImageEnv {
            appdir: None,
            tmpdir: Some("/run/user/1000/tmp".into()),
        };
        assert!(inside_appimage_mount(
            Path::new("/run/user/1000/tmp/.mount_OmniphX/usr/bin/orender"),
            &moved_tmp
        ));
        assert!(!inside_appimage_mount(
            Path::new("/run/user/1000/tmp/.mount_OmniphX/usr/bin/orender"),
            &none
        ));

        // Installed binaries, whether Studio runs from an AppImage or not.
        for installed in [
            "/usr/bin/orender",
            "/home/u/.local/bin/orender",
            "/home/u/src/omniphony-renderer/target/release/orender",
            // A component that merely looks alike, away from the temp dir.
            "/home/u/.mount_backup/orender",
            "/tmp/backup/.mount_x/orender",
        ] {
            for env in [&none, &running, &moved_tmp] {
                assert!(
                    !inside_appimage_mount(Path::new(installed), env),
                    "{installed}"
                );
            }
        }
    }

    #[test]
    fn a_shipped_but_disabled_unit_is_not_installed() {
        let show = |load: &str, file: &str, active: &str| {
            systemd_service_state(&format!(
                "LoadState={load}\nUnitFileState={file}\nActiveState={active}\n"
            ))
        };
        // The unit the deb or the AUR package ships, before the user enables it.
        assert_eq!(show("loaded", "disabled", "inactive"), (false, false));
        // Installed by Studio, or enabled by hand, and running or not.
        assert_eq!(show("loaded", "enabled", "inactive"), (true, false));
        assert_eq!(show("loaded", "enabled", "active"), (true, true));
        assert_eq!(show("loaded", "linked", "inactive"), (true, false));
        // Started without being enabled: it runs, so it is Studio's to stop.
        assert_eq!(show("loaded", "disabled", "active"), (true, true));
        // No unit at all.
        assert_eq!(show("not-found", "", "inactive"), (false, false));
        assert_eq!(systemd_service_state(""), (false, false));
    }

    #[test]
    fn the_repo_root_is_the_checkout_that_holds_this_crate() {
        // The search walks up from this crate's manifest until it finds the
        // renderer, so it holds however deep the crate sits in the checkout —
        // `omniphony-studio-egui/core/` since the core became its own crate.
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = repo_root().expect("tests run from a source tree");
        assert!(
            crate_dir.starts_with(&root),
            "{} is not inside {}",
            crate_dir.display(),
            root.display()
        );
        assert!(root.join("omniphony-studio-egui/Cargo.toml").is_file());
        // However deep the search starts inside the checkout.
        for start in [crate_dir.join("src/host/commands"), root.clone()] {
            assert_eq!(
                repo_root_above(&start),
                Some(root.clone()),
                "from {}",
                start.display()
            );
        }
    }

    #[test]
    fn the_checkouts_own_renderer_builds_are_the_ones_looked_for() {
        // What `expected_orender_path` is compared against in a dev build.
        let root = repo_root().expect("tests run from a source tree");
        assert_eq!(
            repo_orender_candidates(Some(&root)),
            [
                root.join("omniphony-renderer/target/release/orender"),
                root.join("omniphony-renderer/target/debug/orender"),
            ]
        );
        // Away from a source tree there is nothing to look for.
        assert!(repo_orender_candidates(None).is_empty());
    }
}
