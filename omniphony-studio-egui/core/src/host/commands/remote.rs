//! Pairing this Studio with an engine on another machine
//! (`docs/remote-control.md`, part B), and keeping what a pairing gave.
//!
//! The pairings live in `remote-engines.json` beside the Studio's other
//! files. They hold this Studio's tokens, so the file is owner-only and
//! nothing here logs one. The listener reads them from
//! `OscStats::remote` to open its connection (`osc::secure`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{SharedState, app};
use crate::host::config::PairedTarget;
use crate::osc::secure::{self, Pairing, PairingLink, Remote};

/// A pairing as kept on disk: with the address the host last resolved to,
/// so starting up needs no name lookup.
#[derive(Serialize, Deserialize, Clone)]
struct Stored {
    addr: SocketAddr,
    #[serde(flatten)]
    pairing: Pairing,
}

/// The format of `remote-engines.json`.
const VERSION: u32 = 1;

/// The file: the pairings, under the version of their format. What a
/// pairing's fingerprint was made with is said in the fingerprint itself.
#[derive(Serialize, Deserialize, Default)]
struct File {
    version: u32,
    engines: Vec<Stored>,
}

fn path(config_dir: &Path) -> PathBuf {
    config_dir.join("remote-engines.json")
}

/// Move a file this Studio cannot read out of the way of the next pairing,
/// which would write over it. A rename keeps it owner-only.
fn set_aside(config_dir: &Path) {
    let aside = config_dir.join("remote-engines.unread.json");
    match std::fs::rename(path(config_dir), &aside) {
        Ok(()) => log::warn!("[remote] it was kept as {}", aside.display()),
        Err(error) => log::warn!(
            "[remote] it could not be moved aside ({error}); the next pairing writes over it"
        ),
    }
}

/// Read the pairings kept in `config_dir` into `remote`.
pub(crate) fn restore(config_dir: &Path, remote: &Remote) {
    let (file, error): (File, _) = crate::host::json_store::load(&path(config_dir));
    if let Some(error) = error {
        log::warn!("[remote] the paired engines could not be read; pair with them again: {error}");
        if path(config_dir).exists() {
            set_aside(config_dir);
        }
        return;
    }
    if !file.engines.is_empty() && file.version != VERSION {
        log::warn!(
            "[remote] the paired engines are kept in a format this Studio does not read \
             (version {}); pair with them again",
            file.version
        );
        set_aside(config_dir);
        return;
    }
    for entry in file.engines {
        remote.insert(entry.addr, entry.pairing);
    }
}

fn save(state: &SharedState) -> Result<(), String> {
    let file = File {
        version: VERSION,
        engines: state
            .stats
            .remote
            .entries()
            .into_iter()
            .map(|(addr, pairing)| Stored { addr, pairing })
            .collect(),
    };
    // The store writes a file only its owner reads, then renames it.
    crate::host::json_store::save(&path(&state.config_dir), &file)
}

/// Pair with the engine a link names (as `orender pair` prints it), keep the
/// pairing, and connect to that engine. Blocks on the network: call it from
/// a job.
pub fn pair(state: &SharedState, link: &str) -> Result<(), String> {
    let link = PairingLink::parse(link)?;
    let target = crate::osc::resolve(&format!("{}:{}", link.host, link.port))
        .ok_or_else(|| format!("cannot resolve {}", link.host))?;
    let pairing = secure::pair(target, &link)?;
    app::push_log(
        state,
        "info",
        "remote",
        format!(
            "paired with {}:{} as {} ({})",
            link.host, link.port, pairing.name, pairing.role
        ),
    );
    // Paired again under the same name: the engine replaced its earlier
    // token, so a pairing kept for it at another address is gone too (its
    // address stays held, in the name's record, until Forget).
    for (addr, kept) in state.stats.remote.entries() {
        if addr != target
            && crate::host::config::same_engine_name(&kept.host, kept.port, &link.host, link.port)
        {
            state.stats.remote.remove(addr);
        }
    }
    state.stats.remote.insert(target, pairing);
    save(state)?;
    // Recorded before anything else can fail: once the pairing exists, this
    // engine is never reached in the clear, whatever becomes of the registry.
    record(state, &link.host, link.port, target)?;
    app::connect_to(state, &link.host, link.port)?;
    state.config.update(|config| {
        config.host = link.host.clone();
        config.osc_rx_port = link.port;
    })
}

/// `host:port` at `addr` is paired: hold `addr`, and keep it as that
/// name's entry in `paired_targets`. Only that name's entry changes: another
/// engine's is never dropped or moved here, and a name that now resolves to
/// an address another name is recorded at does not move there (the registry
/// may be gone, and with it `rekey`'s own check). The address a name had
/// before stays held, in its entry, until Forget.
fn record(state: &SharedState, host: &str, port: u16, addr: SocketAddr) -> Result<(), String> {
    state.stats.remote.hold(addr);
    let mut evicted = Vec::new();
    record_moving(state, host, port, addr, &mut evicted)?;
    // An address that fell off the end of the name's history is held no
    // longer, as after a restart: nothing would release it but Forget,
    // which no longer knows it (unless another record or pairing has it).
    for old in evicted {
        if !still_held(state, old) {
            state.stats.remote.release(old);
        }
    }
    Ok(())
}

fn record_moving(
    state: &SharedState,
    host: &str,
    port: u16,
    addr: SocketAddr,
    evicted: &mut Vec<SocketAddr>,
) -> Result<(), String> {
    let config = state.config.snapshot();
    let before = config.paired_targets.iter().find(|p| p.named(host, port));
    if before.is_some_and(|p| p.addr == Some(addr)) {
        return Ok(());
    }
    let taken = config
        .paired_targets
        .iter()
        .any(|p| !p.named(host, port) && p.addrs().any(|held| held == addr));
    if before.is_some() && taken {
        log::warn!(
            "[remote] {host}:{port} now resolves to an address another paired engine was \
             recorded at; its record stays where it was"
        );
        return Ok(());
    }
    state.config.update(|config| {
        match config
            .paired_targets
            .iter_mut()
            .find(|p| p.named(host, port))
        {
            Some(entry) => {
                if let Some(old) = entry.addr.replace(addr) {
                    entry.previous.retain(|held| *held != old && *held != addr);
                    entry.previous.insert(0, old);
                    if entry.previous.len() > PairedTarget::PREVIOUS_MAX {
                        evicted.extend(entry.previous.drain(PairedTarget::PREVIOUS_MAX..));
                    }
                }
            }
            None => config.paired_targets.push(PairedTarget {
                host: host.to_string(),
                port,
                addr: Some(addr),
                previous: Vec::new(),
            }),
        }
    })
}

/// Whether an engine that was paired is still recorded at `addr`, or a
/// pairing is kept for it: its hold stays.
fn still_held(state: &SharedState, addr: SocketAddr) -> bool {
    let recorded = state
        .config
        .snapshot()
        .paired_targets
        .iter()
        .any(|p| p.addrs().any(|held| held == addr));
    recorded || state.stats.remote.pairing_for(addr).is_some()
}

/// At startup, before anything is sent: every engine in the pairing
/// registry is recorded (pairings made before the record existed), and
/// every address an engine that was paired last resolved to is held.
pub(crate) fn hold_paired(state: &SharedState) {
    for (addr, pairing) in state.stats.remote.entries() {
        if let Err(error) = record(state, &pairing.host, pairing.port, addr) {
            log::warn!("[remote] the paired engines could not be recorded: {error}");
        }
    }
    for paired in state.config.snapshot().paired_targets {
        for addr in paired.addrs() {
            state.stats.remote.hold(addr);
        }
    }
}

/// `host:port`, now resolving to `addr`, was paired: hold `addr` before
/// anything is sent there. Nothing is recorded yet: the connection may
/// still be refused ([`follow`]), and a name that led to another engine's
/// address must not move its record there ([`moved`] does, once accepted).
pub(crate) fn hold_if_paired(state: &SharedState, host: &str, port: u16, addr: SocketAddr) {
    let named = |p: &PairedTarget| p.named(host, port);
    if state.config.snapshot().paired_targets.iter().any(named) {
        state.stats.remote.hold(addr);
    }
}

/// The connection to `host:port` at `addr` went ahead ([`follow`] accepted
/// it): a paired name's record follows it there.
pub(crate) fn moved(state: &SharedState, host: &str, port: u16, addr: SocketAddr) {
    let named = |p: &PairedTarget| p.named(host, port);
    if state.config.snapshot().paired_targets.iter().any(named) {
        if let Err(error) = record(state, host, port, addr) {
            log::warn!("[remote] the paired engines could not be recorded: {error}");
        }
    }
}

/// Forget the pairing with the engine Studio is pointed at. The engine
/// keeps its side until `orender pair --revoke` there.
pub fn forget(state: &SharedState) -> Result<(), String> {
    forget_engine(state, None)
}

/// Forget the engine recorded as `host:port` at the address Studio is
/// pointed at: the way out when several were last reached there and none
/// can be connected by name ([`RemoteStatus::held_names`]).
pub fn forget_named(state: &SharedState, host: &str, port: u16) -> Result<(), String> {
    forget_engine(state, Some((host.to_string(), port)))
}

fn forget_engine(state: &SharedState, chosen: Option<(String, u16)>) -> Result<(), String> {
    let Some(target) = *state.stats.target.lock().unwrap() else {
        return Ok(());
    };
    // The one engine forgotten, by its name: its pairing's at the target;
    // else the record at the target named as Studio was told to connect
    // (the saved target); else the only record at the target. Never another
    // engine's: an address reassigned may be the current one of several
    // names, and each keeps its own requirement until forgotten itself.
    let named = state
        .stats
        .remote
        .pairing_for(target)
        .map(|pairing| (pairing.host, pairing.port));
    let config = state.config.snapshot();
    let at_target: Vec<&PairedTarget> = config
        .paired_targets
        .iter()
        .filter(|paired| paired.addr == Some(target))
        .collect();
    if let Some((host, port)) = &chosen {
        // A record at the target, or the saved target itself, named by the
        // user (its button): the address may be where it answers now.
        let saved = config
            .paired_targets
            .iter()
            .any(|paired| paired.named(host, *port))
            && crate::host::config::same_engine_name(host, *port, &config.host, config.osc_rx_port);
        if !saved && !at_target.iter().any(|paired| paired.named(host, *port)) {
            return Err(format!("{host}:{port} is not recorded at {target}"));
        }
        // Paired again meanwhile, under another name (the panel's list was
        // older): that engine's pairing is not this one's to drop.
        if let Some((paired_host, paired_port)) = &named {
            if !crate::host::config::same_engine_name(paired_host, *paired_port, host, *port) {
                return Err(format!(
                    "{paired_host}:{paired_port} is paired at {target} now; forget it from there"
                ));
            }
        }
    }
    let unidentified = named.is_none();
    let names: Vec<(String, u16)> = match (chosen, named) {
        (Some(name), _) | (None, Some(name)) => vec![name],
        (None, None) => match at_target
            .iter()
            .find(|paired| paired.named(&config.host, config.osc_rx_port))
            .or(match at_target.as_slice() {
                // The only record here, unless the name Studio was told to
                // connect by is recorded elsewhere: that engine was reached
                // here without its credentials, and this record is another's.
                [only] if !saved_name_elsewhere(&config, target) => Some(only),
                _ => None,
            }) {
            Some(paired) => vec![(paired.host.clone(), paired.port)],
            None if at_target.is_empty() => Vec::new(),
            None if at_target.len() == 1 => {
                return Err(format!(
                    "{}:{} was last reached at {target}, not the engine Studio is set to \
                     connect to: forget it by its name if that is the one",
                    at_target[0].host, at_target[0].port
                ));
            }
            None => {
                return Err(format!(
                    "several paired engines were last reached at {target}: choose the one \
                     to forget"
                ));
            }
        },
    };
    let mut removed = state.stats.remote.remove(target);
    // Every pairing kept under those names, at any address (one re-paired
    // at a new address before the old entry was rekeyed).
    let mut also: Vec<SocketAddr> = Vec::new();
    for (addr, kept) in state.stats.remote.entries() {
        let under = names.iter().any(|(host, port)| {
            crate::host::config::same_engine_name(&kept.host, kept.port, host, *port)
        });
        if under && state.stats.remote.remove(addr) {
            removed = true;
            also.push(addr);
        }
    }
    if removed {
        save(state)?;
    }
    let mine = |paired: &PairedTarget| names.iter().any(|(host, port)| paired.named(host, *port));
    // Read and removed under one update: a record a connection moves
    // meanwhile is not left out.
    let mut released: Vec<SocketAddr> = also;
    state.config.update(|config| {
        released.extend(
            config
                .paired_targets
                .iter()
                .filter(|paired| mine(paired))
                .flat_map(|paired| paired.addrs().collect::<Vec<_>>()),
        );
        config.paired_targets.retain(|paired| !mine(paired));
        // Forgotten at an address no engine is recorded at any more, only
        // one that moved on had before: that address leaves its history
        // (it would be held again at the next start); the engine's record
        // and its current address stay. Not when an engine was picked:
        // another's history is that other's to forget.
        if names.is_empty() {
            for paired in &mut config.paired_targets {
                paired.previous.retain(|held| *held != target);
            }
        }
    })?;
    // No upload the user chose before Forget begins again, whatever the
    // link is doing now (closed, retrying): its ticket is gone.
    state.stats.upload_link.revoke();
    // Reached without authentication from now on, as the user chose: a
    // pairing that could not be read no longer holds it offline, at its
    // address nor at any the record still had for it. The holds go once
    // the listener has handled everything queued before Forget, which
    // still meets them (`Control::Forgotten`).
    // An address another engine's record or pairing still has stays held:
    // that engine is reached with authentication only, as before.
    // Nothing read at the target says which engine answers there, and the
    // engine Studio is pointed at (its saved target) is still paired: the
    // target may be where that engine answers now, and stays held for it.
    let saved_still_paired = {
        let config = state.config.snapshot();
        config
            .paired_targets
            .iter()
            .any(|paired| paired.named(&config.host, config.osc_rx_port))
    };
    let keep_target = unidentified && saved_still_paired;
    let mut release = Vec::new();
    for addr in std::iter::once(target).chain(released) {
        if keep_target && addr == target {
            continue;
        }
        if !release.contains(&addr) && !still_held(state, addr) {
            release.push(addr);
        }
    }
    let _ = state
        .osc_tx
        .send(crate::osc::Control::Forgotten { release });
    Ok(())
}

/// A host that was paired under `host:port` now resolves to `addr`: the
/// pairing follows it (an engine whose address changed).
/// `Err` when another engine's pairing is kept at `addr` (see
/// `Remote::rekey`): the connection must not go ahead.
pub(crate) fn follow(
    state: &SharedState,
    host: &str,
    port: u16,
    addr: SocketAddr,
) -> Result<(), String> {
    if state.stats.remote.rekey(host, port, addr)? {
        if let Err(error) = save(state) {
            log::warn!("[remote] the paired engines could not be saved: {error}");
        }
    }
    moved(state, host, port, addr);
    Ok(())
}

/// Whether `target` is an engine on this machine, which Studio may start,
/// stop and hand paths to: a loopback address, and not one an engine that
/// was paired is held at (one reached through a tunnel is on another
/// machine, its pairing readable or not). The one check for the watchdog,
/// the recovery actions, the path flows and the file dialogs.
pub fn target_on_this_machine(state: &SharedState, target: SocketAddr) -> bool {
    target.ip().is_loopback()
        && state.stats.remote.pairing_for(target).is_none()
        && !state.stats.remote.secure_only(target)
}

/// [`target_on_this_machine`] for the engine Studio is meant to reach:
/// its address once resolved, else the saved connection target. A name not
/// resolved yet (a paired engine's hostname whose lookup failed at start)
/// is not this machine: only a loopback literal or `localhost`, under no
/// paired name and not held, is.
pub fn intended_target_on_this_machine(state: &SharedState) -> bool {
    if let Some(target) = *state.stats.target.lock().unwrap() {
        return target_on_this_machine(state, target);
    }
    let config = state.config.snapshot();
    let host = config.host.trim();
    if config
        .paired_targets
        .iter()
        .any(|p| p.named(host, config.osc_rx_port))
    {
        return false;
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<std::net::IpAddr>() {
        Ok(ip) => target_on_this_machine(state, SocketAddr::new(ip, config.osc_rx_port)),
        Err(_) if bare.eq_ignore_ascii_case("localhost") => [
            std::net::IpAddr::from([127, 0, 0, 1]),
            std::net::IpAddr::from(std::net::Ipv6Addr::LOCALHOST),
        ]
        .into_iter()
        .all(|ip| target_on_this_machine(state, SocketAddr::new(ip, config.osc_rx_port))),
        Err(_) => false,
    }
}

/// Whether the name Studio was told to connect by is recorded at another
/// address than `target`: the engine at `target` is then not told apart by
/// being the only record there.
fn saved_name_elsewhere(config: &crate::host::config::OscConfig, target: SocketAddr) -> bool {
    config
        .paired_targets
        .iter()
        .any(|paired| paired.named(&config.host, config.osc_rx_port) && paired.addr != Some(target))
}

/// What the connection panel shows about the engine Studio is pointed at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteStatus {
    /// Paired with this engine: the name it knows this Studio by, and the
    /// role it was given at pairing.
    pub paired: Option<(String, String)>,
    /// The role of the open authenticated connection.
    pub role: Option<String>,
    /// Why the authenticated connection is not open.
    pub error: Option<String>,
    /// Paired once, its pairing lost: held offline until it is paired
    /// again or forgotten (`error` says so).
    pub held_offline: bool,
    /// Held offline where several paired engines were last reached and
    /// none is told apart by a pairing or the saved target: their names,
    /// each to be forgotten on its own ([`forget_named`]).
    pub held_names: Vec<(String, u16)>,
}

pub fn status(state: &SharedState) -> RemoteStatus {
    let target = *state.stats.target.lock().unwrap();
    let Some(pairing) = target.and_then(|target| state.stats.remote.pairing_for(target)) else {
        if let Some(target) = target.filter(|target| state.stats.remote.secure_only(*target)) {
            let config = state.config.snapshot();
            let at_target: Vec<(String, u16)> = config
                .paired_targets
                .iter()
                .filter(|paired| paired.addr == Some(target))
                .map(|paired| (paired.host.clone(), paired.port))
                .collect();
            let told_apart = (at_target.len() < 2 && !saved_name_elsewhere(&config, target))
                || config
                    .paired_targets
                    .iter()
                    .any(|p| p.addr == Some(target) && p.named(&config.host, config.osc_rx_port));
            // No record here, and the saved target a paired engine recorded
            // elsewhere: this may be where it answers now. Its own button,
            // so that it goes only when the user names it.
            let saved_elsewhere: Vec<(String, u16)> = if at_target.is_empty() {
                config
                    .paired_targets
                    .iter()
                    .filter(|paired| paired.named(&config.host, config.osc_rx_port))
                    .map(|paired| (paired.host.clone(), paired.port))
                    .collect()
            } else {
                Vec::new()
            };
            return RemoteStatus {
                error: Some(crate::osc::LOST_PAIRING.to_string()),
                held_offline: true,
                held_names: if !saved_elsewhere.is_empty() {
                    saved_elsewhere
                } else if told_apart {
                    Vec::new()
                } else {
                    at_target
                },
                ..Default::default()
            };
        }
        return RemoteStatus::default();
    };
    let session = state.stats.remote.session();
    RemoteStatus {
        paired: Some((pairing.name, pairing.role)),
        role: session.role,
        error: session.error,
        held_offline: false,
        held_names: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairings_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let addr: SocketAddr = "192.168.1.20:9443".parse().unwrap();
        let engines = vec![Stored {
            addr,
            pairing: Pairing {
                host: "htpc.local".into(),
                port: 9443,
                fingerprint: format!("sha384:{}", "ab".repeat(48)),
                token: "secret".into(),
                name: "studio".into(),
                role: "admin".into(),
            },
        }];
        let mut file = File {
            version: VERSION,
            engines,
        };
        crate::host::json_store::save(&path(dir.path()), &file).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path(dir.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "the tokens are the owner's alone");
        }
        let remote = Remote::default();
        restore(dir.path(), &remote);
        assert_eq!(remote.pairing_for(addr).unwrap().token, "secret");
        // The address changed: the pairing follows the name.
        let moved: SocketAddr = "192.168.1.31:9443".parse().unwrap();
        assert_eq!(remote.rekey("htpc.local", 9443, moved), Ok(true));
        assert!(remote.pairing_for(addr).is_none());
        assert!(remote.pairing_for(moved).is_some());
        assert_eq!(
            remote.rekey("htpc.local", 9443, moved),
            Ok(false),
            "already there"
        );
        // The name now leads where another engine's pairing is kept: never
        // its pin and token for this name.
        let other: SocketAddr = "192.168.1.40:9443".parse().unwrap();
        let mut theirs = remote.pairing_for(moved).unwrap();
        theirs.host = "den.local".into();
        theirs.token = "theirs".into();
        remote.insert(other, theirs);
        let refused = remote.rekey("htpc.local", 9443, other).unwrap_err();
        assert!(refused.contains("den.local"), "{refused}");
        assert_eq!(remote.pairing_for(moved).unwrap().token, "secret");
        assert_eq!(remote.pairing_for(other).unwrap().token, "theirs");

        // Another format version is not guessed at.
        file.version = VERSION + 1;
        crate::host::json_store::save(&path(dir.path()), &file).unwrap();
        let remote = Remote::default();
        restore(dir.path(), &remote);
        assert!(remote.entries().is_empty());
        let aside = dir.path().join("remote-engines.unread.json");
        assert!(aside.exists() && !path(dir.path()).exists());

        // Nor is the earlier shape, a bare list: kept aside, not written over.
        std::fs::remove_file(&aside).unwrap();
        std::fs::write(
            path(dir.path()),
            serde_json::to_string(&file.engines).unwrap(),
        )
        .unwrap();
        let remote = Remote::default();
        restore(dir.path(), &remote);
        assert!(remote.entries().is_empty());
        assert!(aside.exists() && !path(dir.path()).exists());
    }
}
