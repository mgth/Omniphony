//! `orender hand-remote-files`: give the engine's remote-control identity
//! and paired clients to the renderer service's account, or back to the
//! account running this (`docs/remote-control.md`, *On Windows, remote
//! control needs the renderer service running*).
//!
//! The files are private to their owner (`sys::private_file`). With the
//! service installed, only the service keeps remote control on the machine,
//! so the installer and Studio hand it the files an engine of another
//! account made (pairings made before are kept), and hand them back to the
//! account removing the service. Each file is changed on one handle, opened
//! without following a link, after the same checks as a read, with its
//! folder held where it is: a link, a file with a second name, anything but
//! a regular file, a folder reached through a link, a file of another user's
//! (one the account handing it over did not make), or one other accounts have
//! access to is refused and left as it is.

use anyhow::{Result, anyhow};
use orender_engine::pairing_client::CREDENTIAL_FILES;
use sys::private_file::{Account, hand_over};

use super::command::{Cli, HandRemoteFilesArgs};

/// The renderer service, as the service manager knows it.
const SERVICE_NAME: &str = "omniphony-renderer";

pub fn cmd_hand_remote_files(args: &HandRemoteFilesArgs, cli: &Cli) -> Result<()> {
    let dir = args
        .dir
        .clone()
        .or_else(|| {
            cli.config
                .as_deref()
                .and_then(|config| config.parent().map(std::path::Path::to_path_buf))
        })
        .or_else(renderer::managed_files::config_dir)
        .ok_or_else(|| anyhow!("no config directory: pass --dir"))?;
    // To the service: from this account (or SYSTEM's or the
    // administrators'), never from another user's. Back: from the service.
    let (to, also_from, whom) = match args.to.as_str() {
        "service" => (
            Account::Service(SERVICE_NAME),
            None,
            format!("NT SERVICE\\{SERVICE_NAME}"),
        ),
        _ => (
            Account::Me,
            Some(Account::Service(SERVICE_NAME)),
            "this account".to_string(),
        ),
    };
    let mut failed = Vec::new();
    for name in CREDENTIAL_FILES {
        let path = dir.join(name);
        match hand_over(&path, to, also_from) {
            Ok(true) => println!("{}: handed to {whom}", path.display()),
            Ok(false) => println!("{}: none", path.display()),
            Err(e) => {
                eprintln!("{}: not handed over: {e}", path.display());
                failed.push(name);
            }
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "{} not handed to {whom}: the engine that should read {} will not have remote \
             control until {} removed and its clients paired again",
            failed.join(" and "),
            if failed.len() == 1 { "it" } else { "them" },
            if failed.len() == 1 {
                "it is"
            } else {
                "they are"
            },
        ))
    }
}
