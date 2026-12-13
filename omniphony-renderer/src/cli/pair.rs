//! `orender pair`: let a client on another machine control the running
//! engine, list the clients that may, or forget one
//! (`docs/remote-control.md`, part B).
//!
//! The command asks the engine over the loopback control port, which only a
//! program on this machine reaches: being able to run it is the proof of
//! being at the engine. The code it prints is typed into (or scanned by) the
//! new client, once, within its lifetime.

use anyhow::{Result, anyhow};
use orender_engine::pairing_client::{PairingRequest, ask, pairing_link};
use orender_engine::{OscOverrides, OscSettings};
use renderer::config_fields;

use super::command::{Cli, PairArgs};

pub fn cmd_pair(args: &PairArgs, cli: &Cli) -> Result<()> {
    let render = cli
        .config
        .clone()
        .or_else(renderer::config::default_config_path)
        .as_deref()
        .map(renderer::config::Config::load_or_default)
        .and_then(|config| config.render);
    let port = args.port.unwrap_or_else(|| {
        render
            .as_ref()
            .and_then(config_fields::osc_rx_port::get)
            // As the renderer resolves it (`OscSettings::resolve`): the
            // environment's port before the built-in one.
            .unwrap_or_else(renderer::runtime_env::default_osc_rx_port)
    });
    // The address the engine of that config takes its control at: two
    // engines may listen on one port number at 127.0.0.2 and 127.0.0.3.
    // An address the control port cannot listen on is refused, never
    // taken for 127.0.0.1: that would ask another engine.
    if let Some(bind) = args.bind
        && orender_engine::osc_settings::parse_osc_bind(&bind.to_string()).is_none()
    {
        return Err(anyhow!(
            "--bind {bind}: an engine's control port listens on a loopback address or 0.0.0.0"
        ));
    }
    let bind = args.bind.unwrap_or_else(|| {
        OscSettings::resolve(render.as_ref(), &OscOverrides::default(), true).bind
    });
    let host = orender_engine::osc::local_address(bind);
    let request = if args.list {
        PairingRequest::List
    } else if let Some(name) = &args.revoke {
        PairingRequest::Revoke { name: name.clone() }
    } else {
        PairingRequest::Begin {
            name: args.name.clone().unwrap_or_default(),
            role: args.role.clone(),
        }
    };
    let answer = ask(host, port, &request).map_err(|reason| anyhow!(reason))?;

    match request {
        PairingRequest::Begin { name, role } => {
            println!("pairing '{name}' as {role}");
            if let Some(code) = &answer.code {
                println!("code: {code}");
            }
            if let Some(seconds) = answer.expires_seconds {
                println!("valid for: {} min, once", seconds / 60);
            }
            if let Some(port) = answer.port {
                println!("port: {port}");
            }
            if let Some(fingerprint) = &answer.fingerprint {
                println!("certificate: {fingerprint}");
            }
            if let Some(link) = args
                .host
                .as_deref()
                .and_then(|host| pairing_link(host, &answer))
            {
                println!("link: {link}");
            }
        }
        PairingRequest::Revoke { name } => println!("revoked: {name}"),
        PairingRequest::List => {}
    }
    if args.list || args.revoke.is_some() {
        if answer.clients.is_empty() {
            println!("no paired client");
        }
        for (name, role) in &answer.clients {
            println!("client: {name} ({role})");
        }
    }
    Ok(())
}
