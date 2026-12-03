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
use crate::osc::secure::{self, Pairing, PairingLink, Remote};

/// A pairing as kept on disk: with the address the host last resolved to,
/// so starting up needs no name lookup.
#[derive(Serialize, Deserialize, Clone)]
struct Stored {
    addr: SocketAddr,
    #[serde(flatten)]
    pairing: Pairing,
}

fn path(config_dir: &Path) -> PathBuf {
    config_dir.join("remote-engines.json")
}

/// Read the pairings kept in `config_dir` into `remote`.
pub(crate) fn restore(config_dir: &Path, remote: &Remote) {
    let (stored, error): (Vec<Stored>, _) = crate::host::json_store::load(&path(config_dir));
    if let Some(error) = error {
        log::warn!("[remote] the paired engines could not be read: {error}");
    }
    for entry in stored {
        remote.insert(entry.addr, entry.pairing);
    }
}

fn save(state: &SharedState) -> Result<(), String> {
    let stored: Vec<Stored> = state
        .stats
        .remote
        .entries()
        .into_iter()
        .map(|(addr, pairing)| Stored { addr, pairing })
        .collect();
    // The store writes a file only its owner reads, then renames it.
    crate::host::json_store::save(&path(&state.config_dir), &stored)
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
    state.stats.remote.insert(target, pairing);
    save(state)?;
    app::connect_to(state, &link.host, link.port)?;
    state.config.update(|config| {
        config.host = link.host.clone();
        config.osc_rx_port = link.port;
    })
}

/// Forget the pairing with the engine Studio is pointed at. The engine
/// keeps its side until `orender pair --revoke` there.
pub fn forget(state: &SharedState) -> Result<(), String> {
    let Some(target) = *state.stats.target.lock().unwrap() else {
        return Ok(());
    };
    if state.stats.remote.remove(target) {
        save(state)?;
    }
    Ok(())
}

/// A host that was paired under `host:port` now resolves to `addr`: the
/// pairing follows it (an engine whose address changed).
pub(crate) fn follow(state: &SharedState, host: &str, port: u16, addr: SocketAddr) {
    if state.stats.remote.rekey(host, port, addr) {
        if let Err(error) = save(state) {
            log::warn!("[remote] the paired engines could not be saved: {error}");
        }
    }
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
}

pub fn status(state: &SharedState) -> RemoteStatus {
    let target = *state.stats.target.lock().unwrap();
    let Some(pairing) = target.and_then(|target| state.stats.remote.pairing_for(target)) else {
        return RemoteStatus::default();
    };
    let session = state.stats.remote.session();
    RemoteStatus {
        paired: Some((pairing.name, pairing.role)),
        role: session.role,
        error: session.error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairings_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let addr: SocketAddr = "192.168.1.20:9443".parse().unwrap();
        let stored = vec![Stored {
            addr,
            pairing: Pairing {
                host: "htpc.local".into(),
                port: 9443,
                fingerprint: "ab".repeat(32),
                token: "secret".into(),
                name: "studio".into(),
                role: "admin".into(),
            },
        }];
        crate::host::json_store::save(&path(dir.path()), &stored).unwrap();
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
        assert!(remote.rekey("htpc.local", 9443, moved));
        assert!(remote.pairing_for(addr).is_none());
        assert!(remote.pairing_for(moved).is_some());
        assert!(!remote.rekey("htpc.local", 9443, moved), "already there");
    }
}
