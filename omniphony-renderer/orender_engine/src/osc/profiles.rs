//! OSC handlers for the named config-profile operations
//! (`/omniphony/control/profile/*`, see docs/config-profiles.md).
//!
//! A profile is a whole-config transaction — file I/O, live re-seed, layout
//! staging and a forced topology rebuild — so it is a dedicated handler
//! rather than a `renderer::options` registry row; it still follows the
//! registry's conventions (contract constants, snapshot block, state
//! re-broadcast after every mutation).

use std::net::UdpSocket;
use std::sync::Arc;

use renderer::config::ConfigLoadStatus;
use renderer::gain_tables::file_config::TableKeys;
use renderer::live_params::RendererControl;
use rosc::{OscMessage, OscType};
use runtime_control::HostControlHandler;
use runtime_control::osc_contract;

use super::client_registry::OscClientRegistry;
use super::export::broadcast_live_state;
use super::gaintable::GaintableCache;
use super::recompute::trigger_layout_recompute;
use super::transport::{broadcast_int, broadcast_string};

/// A line about a profile operation, for the log or a broadcast, bounded as
/// a whole ([`renderer::diag::line`]): what it quotes of a name or a path is
/// shortened where it is formatted ([`renderer::diag`]), and this bounds
/// what is left, a cause from elsewhere included. The full names stay what
/// lookup and persistence use.
fn said(line: std::fmt::Arguments<'_>) -> String {
    renderer::diag::line(line.to_string())
}

pub(crate) fn broadcast_profiles_state(
    control: &Arc<RendererControl>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
) {
    broadcast_string(
        socket,
        clients,
        osc_contract::STATE_PROFILES,
        &runtime_control::snapshot::profiles_state_json(control),
    );
}

/// Handle a `/omniphony/control/profile/*` message. Returns `true` when the
/// address was one of the profile operations (even if it failed — errors are
/// logged and the unchanged state is re-broadcast so optimistic clients
/// resync).
pub(crate) fn handle_profile_message(
    msg: &OscMessage,
    control: &Arc<RendererControl>,
    host: Option<&Arc<dyn HostControlHandler>>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) -> bool {
    let addr = msg.addr.as_str();
    let is_switch = addr == osc_contract::CONTROL_PROFILE_SWITCH;
    if !is_switch
        && addr != osc_contract::CONTROL_PROFILE_CREATE
        && addr != osc_contract::CONTROL_PROFILE_DELETE
        && addr != osc_contract::CONTROL_PROFILE_RENAME
    {
        return false;
    }

    let Some(OscType::String(name)) = msg.args.first() else {
        log::warn!("OSC {addr}: missing profile name");
        return true;
    };
    let name = name.trim().to_string();
    // A name that comes in (create's, rename's target) is checked before
    // anything is read or written, the config path included: create writes
    // filter files under the name ahead of the config, and the check needs
    // the arguments only. The names the file already holds are not checked,
    // so a profile named before the limit can still be switched to, renamed
    // and deleted; a rename to the same name is the one case that needs the
    // file to tell which it is, and is settled once the file is read.
    let rename_target = match msg.args.get(1) {
        Some(OscType::String(new)) if addr == osc_contract::CONTROL_PROFILE_RENAME => {
            Some(new.trim())
        }
        _ => None,
    };
    // Renaming a profile to its own name changes nothing, whatever its
    // length — if there is such a profile, which only the file says. An
    // empty name is never one.
    let self_rename = !name.is_empty() && rename_target == Some(name.as_str());
    let incoming = if addr == osc_contract::CONTROL_PROFILE_CREATE {
        Some(name.as_str())
    } else if self_rename {
        None
    } else {
        rename_target
    };
    // The name is not quoted: the refusal has to fit a datagram.
    let refuse_name = |e: anyhow::Error| {
        let message = said(format_args!("profile operation refused: {e}"));
        log::warn!("OSC {addr}: {message}");
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
        broadcast_profiles_state(control, socket, clients);
    };
    if let Some(Err(e)) = incoming.map(renderer::config::check_new_profile_name) {
        refuse_name(e);
        return true;
    }
    // As the client sent it, so shortened where a line quotes it.
    let shown = renderer::diag::name(&name);
    let Some(path) = control.config_path() else {
        log::warn!("OSC {addr}: no config path available");
        return true;
    };

    // A file that fails to parse is refused outright: every operation below
    // ends in a write, which would replace it with defaults, or (a rename to
    // the same name) needs the file to say whether the profile exists.
    let refuse = |e: anyhow::Error| {
        let message = said(format_args!("profile operation '{shown}' refused: {e}"));
        log::warn!("OSC {addr}: {message}");
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
        broadcast_profiles_state(control, socket, clients);
    };
    // The operations are about the profile this engine runs, which the file
    // may not have active (docs/persistence-policy.md, "Which profile a write
    // lands in"): it is the switch's no-op, it cannot be deleted, its name is
    // taken, and it keeps running through create, rename and delete.
    let (mut config, running) = match runtime_control::persist::load_for_write(control, &path) {
        Ok(loaded) => loaded,
        Err(e) => {
            refuse(e);
            return true;
        }
    };

    if self_rename {
        // A no-op ends here, before the save that would rotate the backup
        // and the overlay's bookkeeping. A name the file does not hold is
        // one coming in, as for any other rename.
        if !config.has_profile(&name) {
            match renderer::config::check_new_profile_name(&name) {
                Err(e) => {
                    refuse_name(e);
                    return true;
                }
                Ok(()) => log::warn!("OSC {addr} '{shown}': unknown profile"),
            }
        }
        broadcast_profiles_state(control, socket, clients);
        return true;
    }

    // The gain table file of a switch's target, read for the preflight.
    let mut table_read_ahead = None;
    if is_switch {
        // Switching to the running profile must be a true no-op: the full
        // switch path would wipe runtime speaker gains/mutes and force a
        // gratuitous rebuild. Re-broadcast so an optimistic client resyncs.
        // The profile the file has active is a target like any other.
        if name == running {
            broadcast_profiles_state(control, socket, clients);
            return true;
        }
        // Preflight the target BEFORE committing anything: a profile whose
        // layout file went missing, or whose room or distance model would not
        // run, must fail the switch outright, not half-apply its params on
        // the previous state while reporting success.
        // As the switch reads it: a room given in metres replaces its ratio.
        let mut incoming = config.profile_render(&name).cloned();
        if let Some(section) = incoming.as_mut() {
            section.normalize_room_meters();
            // The switch itself says why, if the file cannot be used.
            let _ = crate::table_file::try_file_config(section, &TableKeys::default());
            table_read_ahead = section.table_read_ahead.clone();
        }
        if let Err(e) = check_incoming(incoming.as_ref()) {
            let message = said(format_args!("profile switch '{shown}' refused: {e}"));
            log::warn!("OSC {addr}: {message}");
            broadcast_string(
                socket,
                clients,
                osc_contract::STATE_CONFIG_SAVE_ERROR,
                &message,
            );
            broadcast_profiles_state(control, socket, clients);
            return true;
        }
    }

    // A profile operation never commits the user's unsaved edits behind their
    // back (docs/persistence-policy.md):
    // - switch discards them — unless the client asked to save first
    //   (`[name, "save"]`): the full Save, host fields included, into the
    //   outgoing profile, and no switch at all when it fails;
    // - create makes the new profile from what the user hears ("from the
    //   current state") and leaves the active one as its file says;
    // - rename and delete are bookkeeping.
    let host_ref: Option<&dyn HostControlHandler> = host.map(|h| h.as_ref());
    if is_switch && matches!(msg.args.get(1), Some(OscType::String(mode)) if mode == "save") {
        broadcast_string(socket, clients, osc_contract::STATE_CONFIG_SAVE_ERROR, "");
        if let Err(e) = runtime_control::persist::save_live_config(control, host_ref) {
            let message = said(format_args!(
                "profile switch '{shown}' not done: save failed: {e}"
            ));
            log::error!("OSC {addr}: {message}");
            broadcast_string(
                socket,
                clients,
                osc_contract::STATE_CONFIG_SAVE_ERROR,
                &message,
            );
            broadcast_profiles_state(control, socket, clients);
            return true;
        }
        config = match runtime_control::persist::load_for_write(control, &path) {
            Ok((config, _)) => config,
            Err(e) => {
                refuse(e);
                return true;
            }
        };
    }
    let rename_to = match msg.args.get(1) {
        Some(OscType::String(new)) => Some(new.clone()),
        _ => None,
    };
    // The running profile's name is taken, also where the file does not have
    // it yet (a handed-over profile the next Save makes), and it is not
    // deleted from under the engine.
    let taken = if addr == osc_contract::CONTROL_PROFILE_CREATE {
        Some(name.as_str())
    } else if addr == osc_contract::CONTROL_PROFILE_RENAME {
        rename_to.as_deref().map(str::trim)
    } else {
        None
    };
    if taken == Some(running.as_str()) {
        log::warn!(
            "OSC {addr} '{shown}': profile '{}' already exists",
            renderer::diag::name(&running)
        );
        broadcast_profiles_state(control, socket, clients);
        return true;
    }
    if addr == osc_contract::CONTROL_PROFILE_DELETE && name == running {
        log::warn!("OSC {addr}: cannot delete the running profile '{shown}'");
        broadcast_profiles_state(control, socket, clients);
        return true;
    }
    let created_from_live = if addr == osc_contract::CONTROL_PROFILE_CREATE {
        // From the running profile's section, as the Save would write it;
        // while the file lacks that profile (a handed-over one no Save has
        // made yet), from the file's active section, as before profiles ran
        // apart from it, or from what a new file starts from.
        let mut render = config
            .profile_render(&running)
            .or_else(|| config.profile_render(config.active_profile_name()))
            .cloned()
            .unwrap_or_else(|| config.clone().profile_render_or_new(&running).clone());
        // Without the host amend, as a switch-in re-seeds: host-owned fields
        // (output device, live input, resampling, latency) only take effect
        // at engine start, so the new profile keeps its base's.
        // What the user hears includes the measured filters no Save has
        // written yet: the new profile gets files of its own, and the
        // active profile keeps them unsaved.
        if let Err(e) =
            runtime_control::persist::store_heard_into_render(control, &path, &name, &mut render)
        {
            refuse(e);
            return true;
        }
        Some(render)
    } else {
        None
    };

    let operation = |config: &mut renderer::config::Config| -> anyhow::Result<()> {
        if is_switch {
            config.switch_profile(&name)
        } else if let Some(render) = &created_from_live {
            config.create_profile(&name)?;
            config.profiles.insert(name.clone(), render.clone());
            Ok(())
        } else if addr == osc_contract::CONTROL_PROFILE_DELETE {
            config.delete_profile(&name)
        } else {
            match &rename_to {
                Some(new) => config.rename_profile(&name, new),
                None => anyhow::bail!("rename needs [old, new]"),
            }
        }
    };
    if let Err(e) = operation(&mut config) {
        log::warn!("{}", said(format_args!("OSC {addr} '{shown}': {e}")));
        broadcast_profiles_state(control, socket, clients);
        return true;
    }

    // A switch replaces the live state with the file's, so a pending handoff
    // overlay (the outgoing profile's unsaved edits) goes with it. The others
    // leave those edits pending: the overlay gets the same bookkeeping, or a
    // handoff would bring the old profile list back.
    let handoff_wanted = runtime_control::persist::handoff_before_partial_write(control, &path);
    let written = if is_switch {
        runtime_control::persist::commit_config(&path, &config)
    } else {
        config.save(&path).map(|()| {
            renderer::config::amend_live_overlay(&path, |overlay| match operation(overlay) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!(
                        "{}",
                        said(format_args!(
                            "OSC {addr} '{shown}': not applied to the handoff overlay: {e}"
                        ))
                    );
                    false
                }
            });
        })
    };
    if written.is_ok() {
        runtime_control::persist::note_config_written(control);
    }
    if let Err(e) = written {
        let message = said(format_args!("profile operation failed to save config: {e}"));
        log::error!("{}", said(format_args!("OSC {addr} '{shown}': {message}")));
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
        return true;
    }

    // What runs now: the switch's target, the running profile's new name
    // after its rename, the running profile otherwise.
    let running = if is_switch {
        name.clone()
    } else if addr == osc_contract::CONTROL_PROFILE_RENAME && name == running {
        rename_to
            .as_deref()
            .map_or(running, |new| new.trim().to_string())
    } else {
        running
    };
    if !is_switch {
        control.set_profiles_info(config.profiles_info_running(&running));
        // Bookkeeping that remakes a file removed under the host stores the
        // profile list, not the running state: that is unsaved now.
        if runtime_control::persist::write_ends_handoff(control, &path, handoff_wanted) {
            control.mark_dirty();
            broadcast_int(socket, clients, osc_contract::STATE_CONFIG_SAVED, 0);
        }
    }

    if is_switch {
        if let Some(render) = config.render.as_mut() {
            render.table_read_ahead = table_read_ahead;
        }
        if let Err(e) = apply_switched_profile(
            &config,
            true,
            Told::NOTHING,
            control,
            socket,
            clients,
            gaintable_cache,
        ) {
            // Preflighted above, so not expected: the live state is still the
            // one it was, not the file's, and is not marked as saved.
            let message = said(format_args!("profile switch '{shown}' not applied: {e}"));
            log::error!("OSC {addr}: {message}");
            broadcast_string(
                socket,
                clients,
                osc_contract::STATE_CONFIG_SAVE_ERROR,
                &message,
            );
            control.mark_dirty();
            broadcast_profiles_state(control, socket, clients);
            return true;
        }
        // The live state is now the switched-in profile, as its file says.
        control.set_profiles_info(config.profiles_info_running(&running));
        control.mark_clean();
        // That file parsed, so the live state is no longer the parse-error
        // fallback, and a Save may write it again.
        control.set_config_status(Some(ConfigLoadStatus::Loaded.as_str().into()));
        broadcast_string(socket, clients, osc_contract::STATE_CONFIG_SAVE_ERROR, "");
        broadcast_int(socket, clients, osc_contract::STATE_CONFIG_SAVED, 1);
    }
    broadcast_profiles_state(control, socket, clients);
    // Full state refresh so every client view (options, layout, binaural,
    // gains…) re-syncs to the post-operation state.
    broadcast_live_state(control, host, socket, clients);
    log::info!(
        "{}",
        said(format_args!(
            "OSC {addr}: '{shown}' done (running profile '{}', active in the file '{}')",
            renderer::diag::name(&running),
            renderer::diag::name(config.active_profile_name())
        ))
    );
    true
}

/// Everything a section switched in has to pass before the switch commits
/// anything: its layout ([`resolve_profile_layout`]) and its render settings
/// ([`crate::renderer_build::check_render_config`]). A resume and a reload,
/// which adopt the state they find, check the render settings only
/// ([`apply_switched_profile`]).
fn check_incoming(render: Option<&renderer::config::RenderConfig>) -> anyhow::Result<()> {
    resolve_profile_layout(render)?;
    if let Some(render) = render {
        crate::renderer_build::check_render_config(render)?;
    }
    Ok(())
}

/// Resolve the speaker layout a profile's render section describes: the
/// embedded layout wins, a `speaker_layout` path reference must load, and no
/// layout at all means "keep the current one" (`Ok(None)`). Errors instead of
/// falling back so the switch handler can refuse a profile whose layout file
/// is gone rather than half-applying its params on the previous layout.
fn resolve_profile_layout(
    render: Option<&renderer::config::RenderConfig>,
) -> anyhow::Result<Option<renderer::speaker_layout::SpeakerLayout>> {
    let Some(render) = render else {
        return Ok(None);
    };
    if let Some(layout) = render.current_layout.clone() {
        return Ok(Some(layout));
    }
    match render.speaker_layout.as_ref() {
        // Read and parsed here rather than through `from_file`, whose causes
        // quote the whole path again: the path is quoted once, shortened,
        // and what failed (open or parse) stays next to it. Read as
        // `from_file` reads it, a regular file within its bound: a device or
        // a FIFO is refused at once. A file that is not UTF-8 was read: it is
        // not a valid layout.
        Some(path) => {
            let shown = renderer::diag::path(path);
            let bytes =
                renderer::bounded_read::read(path, renderer::speaker_layout::LAYOUT_FILE_MAX)
                    .map_err(|e| anyhow::anyhow!("layout '{shown}' cannot be read: {e}"))?;
            std::str::from_utf8(&bytes)
                .map_err(anyhow::Error::from)
                .and_then(renderer::speaker_layout::SpeakerLayout::from_yaml_str)
                .map(Some)
                .map_err(|e| anyhow::anyhow!("layout '{shown}' is not a valid layout: {e:#}"))
        }
        None => Ok(None),
    }
}

/// Adopt the live state a departing host handed off, when resuming from standby.
///
/// `enter_standby` writes this instance's unsaved live state to the sidecar so
/// the successor (the mpv-embedded renderer taking the RX port) starts from it.
/// The return leg had no counterpart: this process stays alive across the yield,
/// so nothing ever re-read the config, and `resume` only re-bound the listener.
/// Everything changed in Studio while mpv held the port was therefore dropped
/// the moment we took the port back — and, worse, silently overwritten by our
/// stale pre-yield state on the next save.
///
/// The handoff is symmetric: whichever side departs leaves its state behind,
/// and whichever side takes the port over reads it.
///
/// The read is unconditional — the saved config every time, plus the sidecar if
/// one is there. The departing host may have left unsaved edits (sidecar) or
/// saved over `config.yaml`, which clears the dirty flag and so writes no
/// sidecar at all; and it may have done neither. Rather than detect which, this
/// simply re-reads: after standing by, the file is authoritative and our
/// in-memory state is not evidence of anything.
///
/// An earlier revision gated the config leg on the file's mtime having moved.
/// That worked, but it made correctness depend on filesystem timestamp
/// granularity and on nothing else writing within the same tick — a whole class
/// of "did we notice?" bugs, for the sake of skipping a rebuild at the one
/// moment the instance is already re-acquiring its audio output. Not worth the
/// ambiguity.
///
/// `load_or_default_with_live` is consume-once, so this both reads and clears
/// the sidecar. Reuses the profile-switch application path: a config arriving
/// from outside the process is the same problem as a profile being switched in
/// — re-seed the live params, stage the layout, rebuild the topology in the
/// background while audio keeps playing on the previous one.
pub(crate) fn adopt_handoff_live_state(
    control: &Arc<RendererControl>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) {
    // Whatever is adopted, or refused, below: another host owned the live
    // state meanwhile, so an edit validated before is not taken for one made
    // on what runs from here on (`super::guard`). Published off the
    // live-state generation, as the adopted state is.
    control.move_profile_generation();
    control.bump_live_state();
    let Some(path) = control.config_path.lock().as_ref().cloned() else {
        return;
    };
    let (config, restored) = renderer::config::Config::load_or_default_with_live(&path);
    // The adopted state may be another instance's parse-error fallback, or
    // the file this instance once failed to parse may since load: the status
    // the Save refusal keys on follows the state, as at boot.
    let status = renderer::config::live_load_status(&path, &config, restored);
    // Told to run on the config of a gain table file, this instance still is.
    let flags = control
        .file_config()
        .map(|config| config.flags().clone())
        .unwrap_or_default();
    // A section that would not run changes nothing ([`apply_switched_profile`]
    // checks it first): it is not adopted under its name, and this instance
    // keeps what it ran, its save flag included.
    if let Err(e) = apply_switched_profile(
        &config,
        status.read_a_file(),
        Told {
            flags: &flags,
            handed_over: restored,
        },
        control,
        socket,
        clients,
        gaintable_cache,
    ) {
        log::error!(
            "{}",
            said(format_args!(
                "standby resume: the handed-over state was not adopted: {e}"
            ))
        );
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &said(format_args!(
                "standby resume: the handed-over state was not adopted: {e}"
            )),
        );
        // Dropped, not kept as this process's overlay: it never ran here, and
        // a later restart of this process would otherwise run it.
        renderer::config::clear_live_overlay_cache(&path);
        control.bump_live_state();
        return;
    }
    // The adopted state is the profile this instance runs from now on, the
    // handed-over one's when it came with a handoff: the config's own view,
    // as a start publishes it (a handoff is restored over the file).
    control.set_profiles_info(config.profiles_info());
    control.set_config_status(Some(status.as_str().into()));
    if restored {
        // Sidecar state only ever lived in that file, so it is unsaved by
        // definition — the save indicator must show it as pending, exactly as
        // the engine does when it restores a sidecar at startup.
        control.mark_dirty();
    } else {
        // Adopted straight from config.yaml, which the departing host saved.
        // Marking it dirty here would invent a phantom unsaved diff against the
        // very file it came from.
        control.mark_clean();
    }
    // The save flag alone changes nothing on the wire: the state bundle is
    // re-broadcast off the live-state generation. Without this the adoption
    // would be applied to the audio but never reach Studio, which would keep
    // displaying — and then save — the values we just replaced.
    control.bump_live_state();
    log::info!(
        "standby resume: adopted the live state handed off by the previous host ({})",
        if restored { "sidecar" } else { "saved config" }
    );
}

/// `reload_config` for a host that cannot restart its pipeline (the embedded
/// FFI renderer: mpv owns its lifecycle, so the CLI's restart-from-config loop
/// has no counterpart there and the request used to be dropped on the floor).
///
/// Same contract as the CLI restart — discard live state, re-read the config —
/// through the profile-switch application path: forget any handoff overlay,
/// load `config.yaml`, re-seed the live params, stage its layout and rebuild
/// the topology while audio keeps playing. Host-owned fields (output device,
/// live input, bridge path) only take effect at engine start, as with a
/// profile switch.
pub(crate) fn reload_config_in_place(
    control: &Arc<RendererControl>,
    host: Option<&Arc<dyn HostControlHandler>>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) {
    let Some(path) = control.config_path() else {
        log::warn!("OSC reload_config: no config path available");
        return;
    };
    let (config, status) = renderer::config::Config::load_or_default_with_status(&path);
    // A file whose section would not run changes nothing, the pending
    // handoff included ([`apply_switched_profile`] checks it first): the
    // reload is refused and the live state stays.
    if let Err(e) = apply_switched_profile(
        &config,
        status.read_a_file(),
        Told::NOTHING,
        control,
        socket,
        clients,
        gaintable_cache,
    ) {
        let message = said(format_args!("reload refused: {e}"));
        log::error!("OSC reload_config: {message}");
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
        broadcast_profiles_state(control, socket, clients);
        return;
    }
    renderer::config::discard_live_sidecar(&path);
    control.set_profiles_info(config.profiles_info());
    // The live state now is the file: nothing left to save. A file the user
    // fixed lifts the parse-error refusal on Save; one still broken keeps it.
    control.mark_clean();
    control.set_config_status(Some(status.as_str().into()));
    broadcast_string(socket, clients, osc_contract::STATE_CONFIG_SAVE_ERROR, "");
    broadcast_int(socket, clients, osc_contract::STATE_CONFIG_SAVED, 1);
    broadcast_profiles_state(control, socket, clients);
    broadcast_live_state(control, host, socket, clients);
    log::info!(
        "{}",
        said(format_args!(
            "OSC reload_config: reloaded {} in place (active profile '{}')",
            renderer::diag::path(&path),
            renderer::diag::name(config.active_profile_name())
        ))
    );
}

/// What a section comes with that is not in it.
#[derive(Clone, Copy)]
struct Told<'a> {
    /// What the command line says of the gain table file, where the section
    /// takes the place of the one it was given over.
    flags: &'a TableKeys,
    /// It carries the unsaved state of another instance.
    handed_over: bool,
}

impl Told<'_> {
    const NOTHING: Told<'static> = Told {
        flags: &TableKeys {
            table: None,
            config: None,
        },
        handed_over: false,
    };
}

/// Apply the freshly switched-in `render:` section to the running engine:
/// stage the profile's layout, re-seed the live params through the shared
/// construction seeds, and kick the background topology rebuild. Audio keeps
/// playing on the previous topology until the rebuilt one is published; a
/// rebuild failure surfaces through the standard recompute_error broadcast.
///
/// `from_file`: whether `config` is a file's, read as it is. A file with no
/// section for its active profile then runs that profile on the defaults;
/// the defaults a missing or broken file falls back to leave the running
/// settings (a command line's included) as they are.
///
fn apply_switched_profile(
    config: &renderer::config::Config,
    from_file: bool,
    told: Told<'_>,
    control: &Arc<RendererControl>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) -> anyhow::Result<()> {
    // A file with no section for its active profile (one that holds only
    // global keys, say) runs that profile on the built-in defaults, as a
    // start on it does: those are what the callers then call saved and name
    // it for, not the outgoing profile's settings left in place. Its layout
    // is the exception, as for any section that names none: the running one
    // is kept (`resolve_profile_layout`).
    // The defaults a missing or broken file falls back to change nothing
    // running, the stand-in mark on the layout included.
    let defaults;
    let handed_over = told.handed_over;
    let render = match config.render.as_ref() {
        Some(render) => render,
        None if from_file => {
            defaults = renderer::config::RenderConfig::default();
            &defaults
        }
        None => return Ok(()),
    };
    // On the config of its gain table file, where it asks for it.
    let mut taken = Box::new(render.clone());
    crate::table_file::take_file_config_or_own(&mut taken, told.flags);
    let render = &*taken;
    // Nothing changes for a section that would not run: the callers then keep
    // the running profile, its live state and its save flag.
    crate::renderer_build::check_render_config(render)?;
    // Read before anything below is staged: what plays meanwhile is the
    // outgoing settings whole, not a mix that lasts as long as the read. A band
    // built then only takes a table of the settings it has.
    crate::renderer_build::seed_table_file(control, Some(render));

    // Preflighted by the handler, so a load failure here is unexpected — but
    // still keep the current layout rather than half-applying. A reload and a
    // resume are not preflighted: the layout kept then stands in for the
    // section's, which did not load, and is not saved in its place
    // (`SubstituteLayout`). A section without a layout of its own keeps the
    // one playing, which stands in for the host's own file where that did
    // not load; a layout that loads is the section's again.
    let (new_layout, substitute) = match resolve_profile_layout(Some(render)) {
        Ok(Some(layout)) => (Some(layout), None),
        // The one playing is not the device's to keep: as at a start.
        Ok(None)
            if control
                .file_config()
                .is_some_and(|config| config.plays_its_layout()) =>
        {
            let (layout, _) = crate::degraded::section_start_layout(None)?;
            (Some(layout), None)
        }
        Ok(None) => (
            None,
            control
                .host_layout_unavailable()
                .map(|reason| renderer::live_params::SubstituteLayout { link: None, reason }),
        ),
        Err(e) => {
            log::warn!(
                "{}",
                said(format_args!(
                    "profile switch: layout resolution failed after preflight: {e}"
                ))
            );
            (
                None,
                Some(renderer::live_params::SubstituteLayout {
                    link: render.speaker_layout.clone(),
                    reason: renderer::diag::line(e.to_string()),
                }),
            )
        }
    };
    control.set_layout_substitute(substitute);
    // Whichever layout plays, it plays at the scale the section's room
    // stores (a profile without a layout keeps the current one, fitted).
    let new_layout =
        new_layout.map(|layout| crate::start_layout::fit_to_room(layout, Some(render)));
    if let Some(layout) = new_layout {
        // Per-speaker live params follow the layout: re-seed the delays the
        // same way construction does (shared helper), dropping the previous
        // profile's runtime gains/mutes (they belong to the speakers we just
        // left).
        {
            let mut live = control.live.write();
            live.speakers = renderer::live_params::speaker_live_from_layout(&layout);
            live.output_filters = renderer::output_correction::OutputFilters::from_layout(&layout);
            live.inline_filters = Default::default();
        }
        control.with_editable_layout(|l| *l = layout);
    } else {
        control.with_editable_layout(|layout| render.fit_layout_to_room(layout));
        // The unsaved inline filters belong to the state being left, like
        // every other unsaved edit: the files the layout names take over.
        let had_inline = {
            let mut live = control.live.write();
            !std::mem::take(&mut live.inline_filters).is_empty()
        };
        if had_inline {
            runtime_control::osc::refresh_output_filters(control);
        }
    }

    // Checked above, so it does not fail on what it checks.
    if let Err(e) = crate::renderer_build::apply_render_config_live(control, render) {
        log::warn!(
            "{}",
            said(format_args!("profile switch: live re-seed failed: {e}"))
        );
    }
    // The section's room is in place, the layout fitted to it.
    control.record_stand_in_room(render.room_scale().is_some());
    runtime_control::persist::record_file_config(control, Some(render), handed_over, false);

    // Synthesized-object plans key on the options epoch; the wholesale
    // re-seed above may have changed any of them without going through
    // `options::apply_to_control`, so invalidate once explicitly.
    control.bump_options_epoch();
    control.bump_geometry_generation();
    trigger_layout_recompute(control, socket, clients, gaintable_cache);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use renderer::config::{Config, RenderConfig};
    use renderer::speaker_layout::SpeakerLayout;
    use renderer::test_support::{TempDir, fixture_control};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn config_with_layout(preset: &str) -> Config {
        Config {
            render: Some(RenderConfig {
                current_layout: Some(SpeakerLayout::preset(preset).unwrap()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// An embedded host cannot restart, so `reload_config` must re-read the
    /// saved config in place: the stale handoff sidecar (here a 7.1.4 live
    /// state, as carried from instance to instance) is discarded, the saved
    /// layout is staged, and the state is clean.
    #[test]
    fn reload_in_place_restores_saved_layout_and_drops_sidecar() {
        let dir = TempDir::new("orender-reload-in-place");
        let path = dir.join("config.yaml");
        config_with_layout("9.1.6").save(&path).unwrap();
        let sidecar = renderer::config::live_sidecar_path(&path);
        config_with_layout("7.1.4").save(&sidecar).unwrap();

        let control = fixture_control();
        control.set_config_path(path.clone());
        control.mark_dirty();
        // The engine came up on a file that failed to parse, since fixed.
        control.set_config_status(Some("parse_error".into()));
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let gaintable_cache = Arc::new(GaintableCache::new());

        reload_config_in_place(&control, None, &socket, &clients, &gaintable_cache);

        let expected = SpeakerLayout::preset("9.1.6").unwrap();
        assert_eq!(
            control.editable_layout().speaker_names(),
            expected.speaker_names()
        );
        assert!(!sidecar.exists(), "stale sidecar not discarded");
        assert!(!control.config_dirty.load(Ordering::Relaxed));
        assert_eq!(control.config_status().as_deref(), Some("loaded"));
    }

    /// The gain table file is the running profile's: a switch reads the
    /// incoming one's, or goes on without when it has none or one that cannot
    /// be read. It is read before anything of the switch is heard.
    #[test]
    fn a_switch_reads_the_gain_table_file_before_it_stages_anything() {
        use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};
        let dir = TempDir::new("orender-switch-table-file");
        let naming = |file: &str| {
            let mut config = config_with_layout("7.1.4");
            let render = config.render.as_mut().unwrap();
            render.render_evaluation_mode = Some("precomputed_cartesian".into());
            render.vbap_table = Some(dir.join(file));
            config
        };
        let hint = RVbapCartesianDefaults {
            x_size: 5,
            y_size: 5,
            z_size: 3,
            z_neg_size: 0,
            allow_negative_z: false,
        };
        let tables = crate::table_file::sample_tables(
            naming("room.vbap").render.unwrap(),
            None,
            Ok((hint, RVbapTableMode::Cartesian)),
        )
        .expect("tables, though the file is not there");
        std::fs::write(dir.join("room.vbap"), tables.to_bytes().unwrap()).unwrap();

        let control = fixture_control();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let cache = Arc::new(GaintableCache::new());
        let switch = |config: &Config| {
            apply_switched_profile(
                config,
                true,
                Told::NOTHING,
                &control,
                &socket,
                &clients,
                &cache,
            )
            .expect("a switch");
        };
        let held = || control.table_file().map(|file| file.len());
        // Nothing live can change while this guard is held (a `read` is a
        // snapshot, and holds nobody back).
        let read_first = std::thread::scope(|scope| {
            let live = control.live.write();
            let switched = scope.spawn(|| switch(&naming("room.vbap")));
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while held().is_none() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let read_first = held().is_some();
            drop(live);
            switched.join().expect("no panic");
            read_first
        });
        assert!(
            read_first,
            "the file is read while half the switch is heard"
        );
        assert_eq!(held(), Some(1));
        switch(&naming("missing.vbap"));
        assert_eq!(held(), None);
        switch(&naming("room.vbap"));
        assert_eq!(held(), Some(1));
        switch(&config_with_layout("7.1.4"));
        assert_eq!(held(), None);
    }

    /// A Reload discards unsaved edits, the inline correction filters a
    /// measurement client set included: the speakers play the files the
    /// saved layout names again.
    #[test]
    fn reload_drops_unsaved_inline_filters_for_the_saved_files() {
        use renderer::output_correction::{FilterSamples, FilterSource};
        let dir = TempDir::new("orender-reload-inline");
        let path = dir.join("config.yaml");
        let mut config = config_with_layout("7.1.4");
        let layout = config
            .render
            .as_mut()
            .unwrap()
            .current_layout
            .as_mut()
            .unwrap();
        layout.speakers[0].correction_filter = Some("/saved/FL.wav".into());
        let name = layout.speakers[0].name.clone();
        config.save(&path).unwrap();

        let control = fixture_control();
        control.set_config_path(path.clone());
        {
            let mut live = control.live.write();
            let mut inline = std::collections::BTreeMap::new();
            inline.insert(
                name,
                Arc::new(FilterSamples::new(48_000, vec![0.5], 48_000).unwrap()),
            );
            live.inline_filters = Arc::new(inline);
        }
        runtime_control::osc::refresh_output_filters(&control);
        assert!(matches!(
            control.live.read().output_filters.source(0),
            Some(FilterSource::Samples(_))
        ));
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let gaintable_cache = Arc::new(GaintableCache::new());

        reload_config_in_place(&control, None, &socket, &clients, &gaintable_cache);

        let live = control.live.read();
        assert!(live.inline_filters.is_empty());
        assert_eq!(
            live.output_filters.source(0),
            Some(&FilterSource::File("/saved/FL.wav".into()))
        );
        drop(live);
    }

    /// Codex's standby sequence: this instance loaded the file and went to
    /// standby; the file broke, the incoming instance ran on the defaults,
    /// the file was fixed, and that instance handed its fallback over. On
    /// resume the adopted state is still the fallback, so the Save must be
    /// refused although this instance loaded the file and it parses again.
    /// Adopting a state that is not a fallback lifts an old parse_error.
    #[test]
    fn a_standby_resume_adopts_the_parse_error_status_of_the_handed_over_state() {
        let dir = TempDir::new("orender-standby-resume");
        let path = dir.join("config.yaml");
        config_with_layout("9.1.6").save(&path).unwrap();
        let fixed = std::fs::read(&path).unwrap();
        let sidecar = renderer::config::live_sidecar_path(&path);
        let mut fallback = config_with_layout("7.1.4");
        fallback.live_from_parse_error = true;
        fallback.save_without_backup(&sidecar).unwrap();

        let control = fixture_control();
        control.set_config_path(path.clone());
        control.set_config_status(Some("loaded".into()));
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let gaintable_cache = Arc::new(GaintableCache::new());

        adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);
        assert_eq!(control.config_status().as_deref(), Some("parse_error"));
        assert!(runtime_control::persist::save_live_config(&control, None).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), fixed);

        // A handover from an instance that loaded the file: no fallback left.
        config_with_layout("7.1.4")
            .save_without_backup(&sidecar)
            .unwrap();
        adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);
        assert_eq!(control.config_status().as_deref(), Some("loaded"));

        renderer::config::discard_live_sidecar(&path);
    }

    /// A file with no section for the profile it has active (global keys
    /// alone) runs that profile on the built-in defaults: a resume or a
    /// reload that adopts it under its name and calls it saved runs those,
    /// not the outgoing profile's settings, so a later Save cannot write
    /// those into it.
    #[test]
    fn adopting_a_profile_without_a_section_runs_the_defaults() {
        let fresh = fixture_control();
        let default_rate = fresh.meter_rate_hz();
        let default_placement = fresh.live.read().options.surround_placement;
        for reload in [false, true] {
            let dir = TempDir::new(&format!("orender-adopt-no-section-{reload}"));
            let path = dir.join("config.yaml");
            std::fs::write(
                &path,
                "active_profile: b
osc_port: 9000
",
            )
            .unwrap();
            let control = fixture_control();
            control.set_config_path(path.clone());
            control.set_config_status(Some("loaded".into()));
            control.set_profiles_info(renderer::live_params::ProfilesInfo {
                active: "a".into(),
                names: vec!["a".into()],
            });
            control.set_meter_rate_hz(17.0);
            control.live.write().options.surround_placement =
                renderer::live_params::SurroundPlacement::Back;
            let running_layout = SpeakerLayout::preset("9.1.6").unwrap();
            control.with_editable_layout(|l| *l = running_layout.clone());
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            let gaintable_cache = Arc::new(GaintableCache::new());

            if reload {
                reload_config_in_place(&control, None, &socket, &clients, &gaintable_cache);
            } else {
                adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);
            }

            assert_eq!(control.profiles_info().active, "b", "reload: {reload}");
            assert!(!control.config_dirty.load(Ordering::Relaxed));
            assert_eq!(control.meter_rate_hz(), default_rate, "reload: {reload}");
            assert_eq!(
                control.live.read().options.surround_placement,
                default_placement,
                "reload: {reload}"
            );
            // Like a section that names no layout, it keeps the running one.
            assert_eq!(
                control.editable_layout().speaker_names(),
                running_layout.speaker_names(),
                "reload: {reload}"
            );
            runtime_control::persist::save_live_config(&control, None).expect("save");
            let b = Config::load(&path).unwrap().profile_render("b").cloned();
            assert_ne!(
                b.and_then(|b| b.meter_rate),
                Some(17.0),
                "the outgoing rate was saved into b (reload: {reload})"
            );

            // No file to read: the defaults it falls back to leave the
            // running settings (a command line's) as they are.
            std::fs::remove_file(&path).unwrap();
            control.set_meter_rate_hz(17.0);
            if reload {
                reload_config_in_place(&control, None, &socket, &clients, &gaintable_cache);
            } else {
                adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);
            }
            assert_eq!(control.meter_rate_hz(), 17.0, "no file (reload: {reload})");
            // Nor does it touch the stand-in mark on the layout playing.
            let stand_in = renderer::live_params::SubstituteLayout {
                link: Some("room.yaml".into()),
                reason: "did not load".into(),
            };
            control.set_layout_substitute(Some(stand_in.clone()));
            if reload {
                reload_config_in_place(&control, None, &socket, &clients, &gaintable_cache);
            } else {
                adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);
            }
            assert_eq!(
                control.layout_substitute(),
                Some(stand_in),
                "no file (reload: {reload})"
            );
        }
    }

    /// Bookkeeping on a file removed under a clean host remakes it with the
    /// profile list alone: the running state is not in it, so it is unsaved
    /// from then on, and handed over at the quit rather than lost.
    #[test]
    fn bookkeeping_that_remakes_a_removed_file_leaves_the_state_unsaved() {
        let dir = TempDir::new("orender-bookkeeping-remakes-file");
        let path = dir.join("config.yaml");
        std::fs::write(&path, "render:\n  output_file: kept\n").unwrap();
        let control = fixture_control();
        control.set_config_path(path.clone());
        control.set_config_status(Some("loaded".into()));
        control.set_profiles_info(Config::load(&path).unwrap().profiles_info());
        control.set_meter_rate_hz(17.0);
        std::fs::remove_file(&path).unwrap();

        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);

        assert!(path.exists(), "the operation made the file");
        assert!(control.config_dirty.load(Ordering::Relaxed), "unsaved");
        assert!(runtime_control::persist::live_handoff_wanted(
            &control, &path
        ));
        let sidecar = renderer::config::live_sidecar_path(&path);
        runtime_control::persist::save_live_config_to_path(&control, None, &path, &sidecar)
            .unwrap();
        let (handed, unsaved) = Config::load_or_default_with_live(&path);
        assert!(unsaved);
        assert_eq!(handed.render.and_then(|r| r.meter_rate), Some(17.0));
        renderer::config::clear_live_overlay_cache(&path);
    }

    /// A config holding two profiles, "a" (active) and "b", both 7.1.4 with
    /// every option at its default, and a control running "a" with one
    /// unsaved edit: surround placement set to `back`.
    ///
    /// The config sits in a scratch directory of its own, removed when the
    /// returned guard is dropped.
    fn two_profiles_with_an_unsaved_edit(
        tag: &str,
    ) -> (TempDir, std::path::PathBuf, Arc<RendererControl>) {
        let dir = TempDir::new(&format!("orender-profile-ops-{tag}"));
        let path = dir.join("config.yaml");
        let mut config = config_with_layout("7.1.4");
        config.active_profile = Some("a".into());
        config.create_profile("b").unwrap();
        config.save(&path).unwrap();

        let control = fixture_control();
        control.set_config_path(path.clone());
        control.live.write().options.surround_placement =
            renderer::live_params::SurroundPlacement::Back;
        control.mark_dirty();
        (dir, path, control)
    }

    /// Handle one profile message and return the `save_error` strings a
    /// connected client received for it.
    fn run(control: &Arc<RendererControl>, addr: &str, args: &[&str]) -> Vec<String> {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        clients.insert_permanent(&crate::osc::peer::Peer::Udp(client.local_addr().unwrap()));
        let msg = OscMessage {
            addr: addr.to_string(),
            args: args
                .iter()
                .map(|a| OscType::String(a.to_string()))
                .collect(),
        };
        assert!(handle_profile_message(
            &msg,
            control,
            None,
            &socket,
            &clients,
            &Arc::new(GaintableCache::new()),
        ));
        save_errors(&client)
    }

    /// The `save_error` strings `client` received: everything was sent
    /// before the handler returned, but not necessarily received. macOS hands
    /// a loopback datagram to the receiving socket from another thread, so it
    /// can still be on its way when the handler returns; the drain waits for
    /// the socket to go quiet rather than take only what is already there.
    pub(super) fn save_errors(client: &UdpSocket) -> Vec<String> {
        fn collect(packet: rosc::OscPacket, out: &mut Vec<String>) {
            match packet {
                rosc::OscPacket::Message(msg) => {
                    if msg.addr == osc_contract::STATE_CONFIG_SAVE_ERROR {
                        if let Some(OscType::String(text)) = msg.args.into_iter().next() {
                            out.push(text);
                        }
                    }
                }
                rosc::OscPacket::Bundle(bundle) => {
                    for inner in bundle.content {
                        collect(inner, out);
                    }
                }
            }
        }
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut out = Vec::new();
        let mut buf = vec![0u8; 70_000];
        while let Ok(len) = client.recv(&mut buf) {
            let (_, packet) = rosc::decoder::decode_udp(&buf[..len]).expect("valid OSC");
            collect(packet, &mut out);
        }
        out
    }

    /// What a guard is checked against (`super::super::guard`) moves with
    /// every profile operation carried out, with a reload and with every
    /// resume from standby, one that adopts nothing included; an operation
    /// refused, or that changes nothing, leaves it.
    #[test]
    fn the_profile_generation_moves_with_what_a_client_validated() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("generation");
        let mut generation = control.profile_generation();
        let mut moved = |what: &str| {
            let now = control.profile_generation();
            let moved = now != generation;
            generation = now;
            (what.to_string(), moved)
        };
        for (addr, args, carried_out) in [
            (osc_contract::CONTROL_PROFILE_SWITCH, &["a"][..], false),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["none"][..], false),
            (osc_contract::CONTROL_PROFILE_CREATE, &["c"][..], true),
            (osc_contract::CONTROL_PROFILE_CREATE, &["c"][..], false),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["b"][..], true),
            (
                osc_contract::CONTROL_PROFILE_SWITCH,
                &["a", "save"][..],
                true,
            ),
            (osc_contract::CONTROL_PROFILE_RENAME, &["c", "d"][..], true),
            (osc_contract::CONTROL_PROFILE_RENAME, &["a", "e"][..], true),
            (
                osc_contract::CONTROL_PROFILE_RENAME,
                &["d", " d "][..],
                false,
            ),
            (
                osc_contract::CONTROL_PROFILE_RENAME,
                &["none", "f"][..],
                false,
            ),
            (osc_contract::CONTROL_PROFILE_DELETE, &["d"][..], true),
            (osc_contract::CONTROL_PROFILE_DELETE, &["d"][..], false),
            (osc_contract::CONTROL_PROFILE_DELETE, &["e"][..], false),
        ] {
            run(&control, addr, args);
            let what = format!("{addr} {args:?}");
            assert_eq!(moved(&what), (what, carried_out));
        }
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let cache = Arc::new(GaintableCache::new());
        reload_config_in_place(&control, None, &socket, &clients, &cache);
        assert!(moved("a reload").1);
        let resume = || adopt_handoff_live_state(&control, &socket, &clients, &cache);
        resume();
        assert!(moved("a resume").1);
        // A handed-over section that would not run is refused.
        let mut refused = Config::load(&path).unwrap();
        refused.render = Some(RenderConfig {
            vbap_distance_model: Some("none such".into()),
            ..Default::default()
        });
        assert!(check_incoming(refused.render.as_ref()).is_err());
        refused.save(&path).unwrap();
        resume();
        assert!(moved("a resume that adopts nothing").1);
        *control.config_path.lock() = None;
        let published = control.live_state_generation();
        resume();
        assert!(moved("a resume without a config file").1);
        assert_ne!(control.live_state_generation(), published, "and says so");
    }

    /// Every profile operation ends in a write, so on a file that fails to
    /// parse each one is refused and the file left byte-identical.
    #[test]
    fn profile_operations_leave_a_file_that_fails_to_parse_untouched() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("parse-error");
        let corrupt = "profiles: [ unterminated\n";
        std::fs::write(&path, corrupt).unwrap();
        for (addr, args) in [
            (osc_contract::CONTROL_PROFILE_CREATE, &["c"][..]),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["b", "save"][..]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"][..]),
            (osc_contract::CONTROL_PROFILE_DELETE, &["b"][..]),
        ] {
            let errors = run(&control, addr, args);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt, "{addr}");
            // The refusal is the only thing the user sees: it must reach them.
            assert!(
                errors.iter().any(|e| e.contains("left untouched")),
                "{addr}: {errors:?}"
            );
        }
    }

    /// A refusal broadcast to every client quotes the profile name the
    /// client sent bounded, whatever its length. A switch's target is not
    /// held to the limit on new names (it may name a profile an older build
    /// wrote), so it reaches the refusal of a file that does not parse.
    #[test]
    fn a_refusal_quotes_a_bounded_profile_name() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("long-name");
        std::fs::write(&path, "profiles: [ unterminated\n").unwrap();
        let long = "é".repeat(20_000);
        let errors = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &[&long]);
        assert_bounded(&errors);
        assert!(
            errors.iter().any(|e| e.contains("refused")),
            "the file's refusal: {errors:?}"
        );
        for error in &errors {
            assert!(!error.contains(&"é".repeat(32)), "{error}");
        }
    }

    /// Every refusal a client receives, bounded as a whole.
    fn assert_bounded(errors: &[String]) {
        let refusals: Vec<_> = errors.iter().filter(|e| !e.is_empty()).collect();
        assert!(!refusals.is_empty(), "a refusal was broadcast");
        for error in refusals {
            assert!(
                error.len() <= renderer::diag::LINE_MAX,
                "{} bytes: {error}",
                error.len()
            );
        }
    }

    /// A name longer than a file name may be, chosen by a client: quoted
    /// whole (or in a path), it would make every line below longer than
    /// `renderer::diag::LINE_MAX`.
    fn long_name() -> String {
        "n".repeat(3_000)
    }

    /// A line quoting a long name and a cause that quotes it again (a path
    /// built from it) is bounded as a whole, not only the quote.
    #[test]
    fn a_profile_line_is_bounded_as_a_whole() {
        let name = long_name();
        let line = said(format_args!(
            "profile operation '{}' refused: cannot create /x/{name}/room-correction: é too long",
            renderer::diag::name(&name)
        ));
        assert!(line.len() <= renderer::diag::LINE_MAX);
        assert!(line.contains('…'));
        assert!(line.ends_with("é too long"), "the reason is kept: {line}");
        assert!(line.starts_with("profile operation 'nnn"));
    }

    /// A profile `name` already on disk and active (a create no longer has
    /// to accept it: this is how the name was written before), `b` beside
    /// it, and a measured filter no Save has written: a Save puts it in a
    /// directory named after the active profile.
    fn active_with_an_unsaved_filter(
        tag: &str,
        name: &str,
    ) -> (TempDir, std::path::PathBuf, Arc<RendererControl>) {
        use renderer::output_correction::FilterSamples;
        let (dir, path, control) = two_profiles_with_an_unsaved_edit(tag);
        let mut config = Config::load_or_default(&path);
        let render = config.render.clone();
        config.profiles.remove("a");
        config.active_profile = Some(name.to_string());
        config.render = render;
        config.sync_active_profile();
        config.save(&path).unwrap();
        control.set_profiles_info(config.profiles_info());
        let speaker = control.editable_layout().speakers[2].name.clone();
        {
            let mut live = control.live.write();
            let mut inline = std::collections::BTreeMap::new();
            inline.insert(
                speaker,
                Arc::new(FilterSamples::new(48_000, vec![0.5, 0.25], 48_000).unwrap()),
            );
            live.inline_filters = Arc::new(inline);
        }
        runtime_control::osc::refresh_output_filters(&control);
        (dir, path, control)
    }

    /// No run of the name longer than a quoted name may be: the name and
    /// the paths built from it are shortened where the line is formatted,
    /// not only by the bound on the whole line.
    fn assert_name_shortened(errors: &[String], name: &str) {
        let run = &name[..renderer::diag::NAME_MAX];
        for error in errors {
            assert!(!error.contains(run), "{} bytes: {error}", error.len());
        }
    }

    /// The active profile's name is too long for a file name: a save-first
    /// switch fails writing its unsaved filter, and the refusal, which
    /// quotes that directory, is bounded, with the reason kept.
    #[test]
    fn an_inline_filter_refusal_is_bounded() {
        let name = long_name();
        let (_dir, _path, control) = active_with_an_unsaved_filter("inline-refusal", &name);
        let errors = run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &["b", "save"],
        );
        assert_bounded(&errors);
        assert_name_shortened(&errors, &name);
        // The reason, after the path, is kept.
        assert!(errors.iter().any(|e| e.contains("os error")), "{errors:?}");
    }

    /// The same failure through the Save button: bounded as a profile
    /// operation's refusal is.
    #[test]
    fn a_plain_save_refusal_is_bounded() {
        let name = long_name();
        let (_dir, _path, control) = active_with_an_unsaved_filter("save-button-refusal", &name);
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let clients = OscClientRegistry::new(Duration::from_secs(5));
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        clients.insert_permanent(&crate::osc::peer::Peer::Udp(client.local_addr().unwrap()));
        super::super::export::save_live_config(&control, None, &socket, &clients);
        let errors = save_errors(&client);
        assert_bounded(&errors);
        assert_name_shortened(&errors, &name);
        assert!(errors.iter().any(|e| e.contains("os error")), "{errors:?}");
    }

    /// A switch to a profile whose layout file is gone is refused, quoting
    /// its name and the file's path: bounded. The name is put in the file
    /// directly, as one already on disk.
    #[test]
    fn a_switch_refused_for_its_layout_is_bounded() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("layout-refusal");
        let name = long_name();
        let mut config = Config::load_or_default(&path);
        config.profiles.insert(
            name.clone(),
            RenderConfig {
                speaker_layout: Some(path.parent().unwrap().join(format!("{name}.yaml"))),
                ..Default::default()
            },
        );
        config.save(&path).unwrap();
        let errors = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &[&name]);
        assert_bounded(&errors);
        assert_name_shortened(&errors, &name);
        assert!(errors.iter().any(|e| e.contains("os error")), "{errors:?}");
    }

    /// A layout under a long path (it filled a line when it was quoted
    /// twice): a missing file and a file that does not parse are refused
    /// with different reasons, each kept.
    #[test]
    fn a_missing_and_a_malformed_layout_are_told_apart() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("layout-reasons");
        let mut deep = path.parent().unwrap().to_path_buf();
        for i in 0..4 {
            deep.push(format!("{i}{}", "d".repeat(200)));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("bad.yaml"), "speakers: [ unterminated\n").unwrap();
        std::fs::write(deep.join("binary.yaml"), [0xff, 0xfe, 0x00]).unwrap();
        let mut config = Config::load_or_default(&path);
        for (profile, file) in [
            ("missing", "gone.yaml"),
            ("malformed", "bad.yaml"),
            ("binary", "binary.yaml"),
        ] {
            config.profiles.insert(
                profile.into(),
                RenderConfig {
                    speaker_layout: Some(deep.join(file)),
                    ..Default::default()
                },
            );
        }
        config.save(&path).unwrap();
        let missing = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["missing"]);
        let malformed = run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &["malformed"],
        );
        assert_bounded(&missing);
        assert_bounded(&malformed);
        assert!(
            missing
                .iter()
                .any(|e| e.contains("cannot be read") && e.contains("os error")),
            "{missing:?}"
        );
        assert!(
            malformed
                .iter()
                .any(|e| e.contains("is not a valid layout")),
            "{malformed:?}"
        );
        // Read, but not text: not a valid layout either.
        let binary = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["binary"]);
        assert!(
            binary.iter().any(|e| e.contains("is not a valid layout")),
            "{binary:?}"
        );
    }

    /// A layout path naming a device or a FIFO is refused at once, as
    /// `SpeakerLayout::from_file` refuses it, not read without end (`/dev/zero`)
    /// or waited on (a FIFO nobody writes to) on the dispatch thread.
    #[cfg(unix)]
    #[test]
    fn a_layout_that_is_not_a_regular_file_is_refused_at_once() {
        use std::os::unix::ffi::OsStrExt;
        let (dir, path, control) = two_profiles_with_an_unsaved_edit("layout-special");
        let fifo = dir.join("layout.fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let mut config = Config::load_or_default(&path);
        for (profile, file) in [
            ("device", std::path::Path::new("/dev/zero")),
            ("fifo", &fifo),
        ] {
            config.profiles.insert(
                profile.into(),
                RenderConfig {
                    speaker_layout: Some(file.to_path_buf()),
                    ..Default::default()
                },
            );
        }
        config.save(&path).unwrap();
        let before = control.profiles_info().active;
        for profile in ["device", "fifo"] {
            let (tx, rx) = std::sync::mpsc::channel();
            let switching = Arc::clone(&control);
            std::thread::spawn(move || {
                let _ = tx.send(run(
                    &switching,
                    osc_contract::CONTROL_PROFILE_SWITCH,
                    &[profile],
                ));
            });
            let errors = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{profile}: the switch did not return"));
            assert!(
                errors.iter().any(|e| e.contains("cannot be read")),
                "{profile}: {errors:?}"
            );
            assert_eq!(control.profiles_info().active, before, "{profile}");
        }
    }

    /// A save-first switch whose save fails is refused, quoting the name.
    #[test]
    fn a_save_first_refusal_is_bounded() {
        let (_dir, _path, control) = two_profiles_with_an_unsaved_edit("save-refusal");
        control.set_config_status(Some("parse_error".into()));
        let errors = run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &[&long_name(), "save"],
        );
        assert_bounded(&errors);
    }

    /// The config cannot be written: the refusal quotes the cause, bounded.
    #[cfg(unix)]
    #[test]
    fn a_write_failure_is_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("write-refusal");
        let dir = path.parent().unwrap().to_path_buf();
        // Writable again and removed however the test ends.
        struct Restore(std::path::PathBuf, std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::set_permissions(&self.1, std::fs::Permissions::from_mode(0o644));
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _restore = Restore(dir.clone(), path.clone());
        // Neither replaced nor written in place.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // A process that may write anyway (root) cannot see this failure.
        let writable = std::fs::OpenOptions::new().append(true).open(&path).is_ok();
        let errors = run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["b"]);
        if !writable {
            assert_bounded(&errors);
        }
    }

    /// The engine came up on defaults because the file failed to parse, and
    /// the user has since fixed it. Save-and-switch must not write those
    /// defaults into the outgoing profile; a plain switch reads the file into
    /// the live state, after which saving is allowed again.
    #[test]
    fn a_switch_lifts_the_parse_error_refusal_a_save_and_switch_hits() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("parse-error-fixed");
        control.set_config_status(Some("parse_error".into()));
        let before = std::fs::read_to_string(&path).unwrap();

        let errors = run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &["b", "save"],
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert!(
            errors.iter().any(|e| e.contains("press Reload")),
            "{errors:?}"
        );
        assert_eq!(Config::load_or_default(&path).active_profile_name(), "a");

        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert_eq!(Config::load_or_default(&path).active_profile_name(), "b");
        assert_eq!(control.config_status().as_deref(), Some("loaded"));
        runtime_control::persist::save_live_config(&control, None).expect("save after switch");
    }

    /// Whether profile `name`, as the file says, sets surround placement to
    /// `back` (the unsaved edit of the fixture).
    fn saved_back(path: &std::path::Path, name: &str) -> bool {
        let config = Config::load_or_default(path);
        let render = if config.active_profile_name() == name {
            config.render.clone()
        } else {
            config.profiles.get(name).cloned()
        };
        render.expect("profile present").options.surround_placement
            == Some(renderer::live_params::SurroundPlacement::Back)
    }

    /// A switch without "save" discards the unsaved edit: the outgoing
    /// profile's file is left as it was, and the live state is the incoming
    /// profile's.
    #[test]
    fn a_plain_switch_never_saves_the_unsaved_edits() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("switch");
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert!(!saved_back(&path, "a"));
        assert_eq!(Config::load_or_default(&path).active_profile_name(), "b");
        assert!(!control.config_dirty.load(Ordering::Relaxed));
    }

    /// `[name, "save"]` is the Save button, then the switch.
    #[test]
    fn save_and_switch_keeps_the_edits_in_the_outgoing_profile() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("save-switch");
        run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &["b", "save"],
        );
        assert!(saved_back(&path, "a"));
        assert!(!saved_back(&path, "b"));
        assert_eq!(Config::load_or_default(&path).active_profile_name(), "b");
    }

    /// Create copies what the user hears into the new profile; the active one
    /// keeps its file, and its edit stays unsaved.
    #[test]
    fn create_copies_the_live_state_and_leaves_the_active_profile_alone() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("create");
        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);
        assert!(saved_back(&path, "c"));
        assert!(!saved_back(&path, "a"));
        assert!(control.config_dirty.load(Ordering::Relaxed));
    }

    /// A measured filter no Save has written is part of what the user hears:
    /// the created profile gets it as a file of its own, while the active
    /// profile's file is untouched and the filter stays live and unsaved.
    #[test]
    fn create_copies_unsaved_inline_filters_into_the_new_profile() {
        use renderer::output_correction::{FilterSamples, FilterSource, load_filter};
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("create-inline");
        let name = control.editable_layout().speakers[2].name.clone();
        {
            let mut live = control.live.write();
            let mut inline = std::collections::BTreeMap::new();
            inline.insert(
                name.clone(),
                Arc::new(FilterSamples::new(48_000, vec![0.5, 0.25], 48_000).unwrap()),
            );
            live.inline_filters = Arc::new(inline);
        }
        runtime_control::osc::refresh_output_filters(&control);
        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);

        let config = Config::load_or_default(&path);
        let filter = |render: Option<&RenderConfig>| {
            render
                .and_then(|r| r.current_layout.as_ref())
                .and_then(|l| l.speakers.iter().find(|s| s.name == name))
                .and_then(|s| s.correction_filter.clone())
        };
        let file = filter(config.profiles.get("c")).expect("the new profile names a file");
        assert!(file.contains("room-correction"), "{file}");
        let loaded = load_filter(
            &FilterSource::File(file.as_str().into()),
            &renderer::managed_files::StoreRoot::default(),
            48_000,
        )
        .unwrap();
        assert_eq!(loaded.taps, [0.5, 0.25]);
        assert_eq!(
            filter(config.render.as_ref()),
            None,
            "the active profile as saved"
        );
        assert_eq!(control.live.read().inline_filters.len(), 1, "still live");
        assert!(matches!(
            control.live.read().output_filters.source(2),
            Some(FilterSource::Samples(_))
        ));
        assert!(control.config_dirty.load(Ordering::Relaxed));
    }

    /// [`two_profiles_with_an_unsaved_edit`] in a directory that removes
    /// itself, with a measured filter no Save has written: a create writes
    /// it as a file under the new profile's name.
    fn two_profiles_in_a_temp_dir() -> (tempfile::TempDir, std::path::PathBuf, Arc<RendererControl>)
    {
        use renderer::output_correction::FilterSamples;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut config = config_with_layout("7.1.4");
        config.active_profile = Some("a".into());
        config.create_profile("b").unwrap();
        config.save(&path).unwrap();

        let control = fixture_control();
        control.set_config_path(path.clone());
        control.set_profiles_info(config.profiles_info());
        let speaker = control.editable_layout().speakers[2].name.clone();
        {
            let mut live = control.live.write();
            let mut inline = std::collections::BTreeMap::new();
            inline.insert(
                speaker,
                Arc::new(FilterSamples::new(48_000, vec![0.5, 0.25], 48_000).unwrap()),
            );
            live.inline_filters = Arc::new(inline);
        }
        control.mark_dirty();
        (dir, path, control)
    }

    /// Every file under `dir` with its bytes: what a refused operation must
    /// leave as it was.
    fn tree(dir: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.insert(path.clone(), Vec::new());
                    pending.push(path);
                } else {
                    out.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    /// Two bytes a character: the limit exactly, and one byte over it with
    /// the same number of characters plus one.
    fn names_around_the_limit() -> (String, String) {
        let max = renderer::config::PROFILE_NAME_MAX_BYTES;
        let at_limit = "é".repeat(max / 2);
        assert_eq!(at_limit.len(), max);
        let over = format!("{at_limit}x");
        (at_limit, over)
    }

    /// The invariant: no name longer than the limit enters through a control
    /// command. Create and rename are the two that bring a name in; each
    /// refuses on `save_error`, without quoting the name, and leaves the
    /// config, the directory beside it and the published list as they were.
    #[test]
    fn create_and_rename_refuse_an_over_long_name_and_change_nothing() {
        let (dir, path, control) = two_profiles_in_a_temp_dir();
        let before = tree(dir.path());
        let info = control.profiles_info();
        let (_, over) = names_around_the_limit();
        // What the defect was reported with: a name no datagram carries.
        let huge = "n".repeat(70_000);
        // Padding does not count, but does not hide a long name either.
        let padded = format!("  {over}  ");

        for name in [over.as_str(), huge.as_str(), padded.as_str()] {
            for (addr, args) in [
                (osc_contract::CONTROL_PROFILE_CREATE, vec![name]),
                (osc_contract::CONTROL_PROFILE_RENAME, vec!["b", name]),
                // The active profile's name is no more open than another's.
                (osc_contract::CONTROL_PROFILE_RENAME, vec!["a", name]),
                // Nor is a profile that does not exist a way in.
                (osc_contract::CONTROL_PROFILE_RENAME, vec!["nope", name]),
            ] {
                let errors = run(&control, addr, &args);
                assert!(
                    errors
                        .iter()
                        .any(|e| e.contains("too long") && e.len() < 200),
                    "{addr} ({} bytes): {errors:?}",
                    name.len()
                );
                assert_eq!(tree(dir.path()), before, "{addr}");
                let after = control.profiles_info();
                assert_eq!(
                    (after.active, after.names),
                    (info.active.clone(), info.names.clone())
                );
                assert!(control.config_dirty.load(Ordering::Relaxed));
            }
        }
        // A switch brings no name in: an unknown one, however long, is not
        // created.
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &[&over]);
        run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &[&over, "save"],
        );
        let config = Config::load_or_default(&path);
        assert_eq!(config.profile_names(), ["a", "b"]);
        assert_eq!(config.active_profile_name(), "a");
    }

    /// The limit counts bytes of UTF-8, after trimming: a multi-byte name of
    /// exactly that many is accepted by create and by rename.
    #[test]
    fn a_multi_byte_name_at_the_limit_is_accepted() {
        let (_dir, path, control) = two_profiles_in_a_temp_dir();
        let (at_limit, _) = names_around_the_limit();
        let padded = format!(" {at_limit} ");
        let errors = run(&control, osc_contract::CONTROL_PROFILE_CREATE, &[&padded]);
        assert!(errors.iter().all(String::is_empty), "{errors:?}");
        assert!(
            Config::load_or_default(&path)
                .profiles
                .contains_key(&at_limit)
        );

        let other = format!(
            "{}x",
            "音".repeat(renderer::config::PROFILE_NAME_MAX_BYTES / 3)
        );
        assert_eq!(other.len(), renderer::config::PROFILE_NAME_MAX_BYTES);
        let errors = run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &["b", &other],
        );
        assert!(errors.iter().all(String::is_empty), "{errors:?}");
        assert_eq!(
            Config::load_or_default(&path).profile_names(),
            ["a".to_string(), at_limit, other]
        );
    }

    /// A name that is empty once trimmed was already refused by the config;
    /// it now is before create writes the filter files, and it says so.
    #[test]
    fn a_blank_name_is_refused_before_anything_is_written() {
        let (dir, _path, control) = two_profiles_in_a_temp_dir();
        let before = tree(dir.path());
        for (addr, args) in [
            (osc_contract::CONTROL_PROFILE_CREATE, &[" \t "][..]),
            (osc_contract::CONTROL_PROFILE_CREATE, &[""][..]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["b", "  "][..]),
        ] {
            let errors = run(&control, addr, args);
            assert!(
                errors.iter().any(|e| e.contains("name is empty")),
                "{addr}: {errors:?}"
            );
            assert_eq!(tree(dir.path()), before, "{addr}");
        }
    }

    /// A rename of a profile to its own name is a no-op only for a profile
    /// the file holds, and a no-op writes nothing: no save, so the backup
    /// keeps the file as it was before the last real change. The same two
    /// arguments naming no profile are a name coming in, and two blank ones
    /// are a blank name.
    #[test]
    fn a_rename_to_the_same_name_is_a_no_op_only_for_a_profile_that_exists() {
        let (dir, path, control) = two_profiles_in_a_temp_dir();
        let (_, over) = names_around_the_limit();
        let mut config = Config::load_or_default(&path);
        let render = config.render.clone().unwrap();
        config.profiles.insert(over.clone(), render);
        // A second save, so there is a backup a further one would replace.
        config.save(&path).unwrap();
        control.set_profiles_info(config.profiles_info());
        assert!(renderer::config::backup_path(&path).exists());
        let before = tree(dir.path());
        let absent = format!("{over}y");

        // Profiles that exist: the active one, another, one named before
        // the limit. Nothing is said, nothing is written.
        for name in ["a", "b", over.as_str(), &format!(" {over} ")] {
            let errors = run(
                &control,
                osc_contract::CONTROL_PROFILE_RENAME,
                &[name, name],
            );
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(tree(dir.path()), before, "{} bytes", name.len());
        }
        // No such profile, name over the limit: refused as too long.
        let errors = run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &[&absent, &absent],
        );
        assert!(
            errors
                .iter()
                .any(|e| e.contains("too long") && e.len() < 200),
            "{errors:?}"
        );
        assert_eq!(tree(dir.path()), before);
        // No such profile, a name that could be one: nothing to rename.
        let errors = run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &["nope", "nope"],
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(tree(dir.path()), before);
        // Two blank names are not a profile renamed to itself.
        for blank in ["", " \t "] {
            let errors = run(
                &control,
                osc_contract::CONTROL_PROFILE_RENAME,
                &[blank, blank],
            );
            assert!(
                errors.iter().any(|e| e.contains("name is empty")),
                "{errors:?}"
            );
            assert_eq!(tree(dir.path()), before);
        }
        let after = control.profiles_info();
        assert_eq!(after.names, config.profile_names());
    }

    /// The refusal needs the arguments only: an engine started without a
    /// config file (an embedded host may be) still says why.
    #[test]
    fn an_over_long_name_is_refused_without_a_config_path() {
        let control = fixture_control();
        assert!(control.config_path().is_none());
        let (_, over) = names_around_the_limit();
        for (addr, args) in [
            (osc_contract::CONTROL_PROFILE_CREATE, vec![over.as_str()]),
            (osc_contract::CONTROL_PROFILE_RENAME, vec!["a", &over]),
            (osc_contract::CONTROL_PROFILE_RENAME, vec!["", ""]),
        ] {
            let errors = run(&control, addr, &args);
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains("too long") || e.contains("name is empty")),
                "{addr}: {errors:?}"
            );
        }
    }

    /// A `config.yaml` written before the limit may hold a longer name. It is
    /// neither renamed nor dropped: the profile loads, is switched to and
    /// away from, renamed to a valid name and deleted, and renaming it to its
    /// own name stays a no-op. Another over-long name is still refused.
    #[test]
    fn an_over_long_name_already_in_the_file_is_switched_renamed_and_deleted() {
        let (_dir, path, control) = two_profiles_in_a_temp_dir();
        let old = "p".repeat(renderer::config::PROFILE_NAME_MAX_BYTES * 3);
        let older = format!("{old}2");
        let mut config = Config::load_or_default(&path);
        for name in [&old, &older] {
            let render = config.render.clone().unwrap();
            config.profiles.insert(name.clone(), render);
        }
        config.save(&path).unwrap();
        control.set_profiles_info(config.profiles_info());
        let active = |path: &std::path::Path| {
            Config::load_or_default(path)
                .active_profile_name()
                .to_string()
        };

        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &[&old]);
        assert_eq!(active(&path), old);
        assert_eq!(control.profiles_info().active, old);
        // A Save under that name writes a measured filter into a directory
        // named after it (the switch dropped the unsaved one).
        {
            use renderer::output_correction::FilterSamples;
            let speaker = control.editable_layout().speakers[2].name.clone();
            let mut inline = std::collections::BTreeMap::new();
            inline.insert(
                speaker,
                Arc::new(FilterSamples::new(48_000, vec![0.5, 0.25], 48_000).unwrap()),
            );
            control.live.write().inline_filters = Arc::new(inline);
            control.mark_dirty();
        }
        runtime_control::persist::save_live_config(&control, None).expect("save under a long name");
        let filters = path.parent().unwrap().join("room-correction").join(&old);
        assert_eq!(std::fs::read_dir(&filters).unwrap().count(), 1);
        run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &[&old, &old],
        );
        assert_eq!(active(&path), old);
        let errors = run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &[&old, &format!("{old}3")],
        );
        assert!(errors.iter().any(|e| e.contains("too long")), "{errors:?}");
        assert_eq!(active(&path), old);

        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["a"]);
        run(&control, osc_contract::CONTROL_PROFILE_DELETE, &[&older]);
        run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &[&old, "main"],
        );
        assert_eq!(
            Config::load_or_default(&path).profile_names(),
            ["a", "b", "main"]
        );
        assert_eq!(control.profiles_info().names, ["a", "b", "main"]);
    }

    /// What the limit is for: no name can make the profile list too large
    /// for a datagram client by itself. A control character costs six bytes in JSON,
    /// the most a byte of a name can; 160 such names of the longest length
    /// still make one datagram.
    #[test]
    fn the_profiles_state_fits_a_datagram_with_the_worst_names() {
        let control = fixture_control();
        // Distinct names of U+0001 and U+0002 only: every byte of every
        // name costs six.
        let names: Vec<String> = (0..160u32)
            .map(|n| {
                let name: String = (0..renderer::config::PROFILE_NAME_MAX_BYTES)
                    .map(|bit| {
                        if bit < 8 && (n >> bit) & 1 == 1 {
                            '\u{2}'
                        } else {
                            '\u{1}'
                        }
                    })
                    .collect();
                renderer::config::check_new_profile_name(&name).expect("a name create accepts");
                name
            })
            .collect();
        assert!(
            names
                .iter()
                .all(|name| serde_json::to_string(name).unwrap().len() == 6 * name.len() + 2)
        );
        control.set_profiles_info(renderer::live_params::ProfilesInfo {
            active: names[0].clone(),
            names,
        });
        let bundle = rosc::OscPacket::Bundle(rosc::OscBundle {
            timetag: rosc::OscTime {
                seconds: 0,
                fractional: 1,
            },
            content: vec![
                rosc::OscPacket::Message(OscMessage {
                    addr: osc_contract::STATE_PROFILES.to_string(),
                    args: vec![OscType::String(
                        runtime_control::snapshot::profiles_state_json(&control),
                    )],
                }),
                // The generation message a state publication carries.
                super::super::transport::state_generation_message(0, false, 0, 1),
            ],
        });
        let size = rosc::encoder::encode(&bundle).unwrap().len();
        assert!(
            size <= crate::osc::export::MAX_STATE_DATAGRAM,
            "{size} bytes"
        );
    }

    /// Rename and delete are bookkeeping: the edit stays unsaved.
    #[test]
    fn rename_and_delete_leave_the_unsaved_edits_pending() {
        let (_dir, path, control) = two_profiles_with_an_unsaved_edit("rename");
        run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &["a", "main"],
        );
        run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["b"]);
        let config = Config::load_or_default(&path);
        assert_eq!(config.active_profile_name(), "main");
        assert_eq!(config.profile_names(), vec!["main".to_string()]);
        assert!(!saved_back(&path, "main"));
        assert!(control.config_dirty.load(Ordering::Relaxed));
    }

    /// Profile operations, a standby resume and a start are about the
    /// profile the engine runs, which the file may not have active
    /// (docs/persistence-policy.md, "Which profile a write lands in";
    /// mgth/Omniphony#935).
    mod running_profile {
        use super::*;
        use renderer::live_params::{ProfilesInfo, SurroundPlacement};

        /// A file active on `b`, with `a` (unless `with_a` is false) and
        /// `c` beside it, all 7.1.4, each section naming itself in its
        /// output file; and a control running `a` with one unsaved edit,
        /// surround placement `back`.
        fn running_a_over_b(
            tag: &str,
            with_a: bool,
        ) -> (TempDir, std::path::PathBuf, Arc<RendererControl>) {
            let dir = TempDir::new(&format!("orender-running-profile-{tag}"));
            let path = dir.join("config.yaml");
            let named = |name: &str| {
                let mut config = config_with_layout("7.1.4");
                config.render.as_mut().unwrap().output_file = Some(format!("of_{name}"));
                config.render.unwrap()
            };
            let mut config = Config {
                active_profile: Some("b".into()),
                render: Some(named("b")),
                ..Default::default()
            };
            for name in ["a", "c"] {
                if name != "a" || with_a {
                    config.profiles.insert(name.into(), named(name));
                }
            }
            config.save(&path).unwrap();
            let _ = std::fs::remove_file(renderer::config::backup_path(&path));

            let control = fixture_control();
            control.set_config_path(path.clone());
            control.set_profiles_info(ProfilesInfo {
                active: "a".into(),
                names: vec!["a".into(), "b".into(), "c".into()],
            });
            control.live.write().options.surround_placement = SurroundPlacement::Back;
            control.mark_dirty();
            (dir, path, control)
        }

        fn section(config: &Config, name: &str) -> Option<RenderConfig> {
            if config.active_profile_name() == name {
                config.render.clone()
            } else {
                config.profiles.get(name).cloned()
            }
        }

        fn output(config: &Config, name: &str) -> Option<String> {
            section(config, name).and_then(|r| r.output_file)
        }

        fn yaml(render: Option<RenderConfig>) -> String {
            serde_yaml_ng::to_string(&render.expect("section present")).unwrap()
        }

        fn running(control: &RendererControl) -> String {
            control.profiles_info().active
        }

        fn dirty(control: &RendererControl) -> bool {
            control.config_dirty.load(Ordering::Relaxed)
        }

        /// Save-and-switch saves the running profile, not the file's active
        /// one, then switches.
        #[test]
        fn save_and_switch_saves_the_running_profile() {
            let (_dir, path, control) = running_a_over_b("save-switch", true);
            let before = Config::load(&path).unwrap();

            run(
                &control,
                osc_contract::CONTROL_PROFILE_SWITCH,
                &["c", "save"],
            );

            let after = Config::load(&path).unwrap();
            assert_eq!(after.active_profile_name(), "c");
            assert_eq!(running(&control), "c");
            let a = section(&after, "a").unwrap();
            assert_eq!(a.options.surround_placement, Some(SurroundPlacement::Back));
            assert_eq!(a.output_file.as_deref(), Some("of_a"));
            assert_eq!(yaml(section(&after, "b")), yaml(section(&before, "b")));
        }

        /// The file's active profile is a switch target like any other: the
        /// engine switches to it, and runs it saved.
        #[test]
        fn a_switch_to_the_files_active_profile_switches() {
            let (_dir, path, control) = running_a_over_b("switch-to-file", true);

            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);

            assert_eq!(running(&control), "b");
            assert_eq!(
                control.live.read().options.surround_placement,
                SurroundPlacement::Side,
                "b's state runs"
            );
            assert!(!dirty(&control));
            let after = Config::load(&path).unwrap();
            assert_eq!(after.active_profile_name(), "b");
            assert_eq!(output(&after, "a").as_deref(), Some("of_a"));
        }

        /// The file's active profile is preflighted like any other target:
        /// one whose layout file no longer loads refuses the switch, also
        /// when the file keeps it in `render` without a mirror.
        #[test]
        fn a_switch_to_the_files_active_profile_preflights_its_layout() {
            let (_dir, path, control) = running_a_over_b("switch-preflight", true);
            let mut config = Config::load(&path).unwrap();
            let b = config.render.as_mut().unwrap();
            b.current_layout = None;
            b.speaker_layout = Some(path.with_file_name("missing-layout.yaml"));
            config.profiles.remove("b");
            // Written as a build that predates profiles would: no mirror.
            std::fs::write(&path, serde_yaml_ng::to_string(&config).unwrap()).unwrap();
            let file = std::fs::read(&path).unwrap();

            let errors = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);

            assert!(
                errors.iter().any(|e| e.contains("cannot be read")),
                "{errors:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), file);
            assert_eq!(running(&control), "a");
            assert!(dirty(&control));
        }

        /// Switching to the running profile is the no-op, whichever profile
        /// the file has active: nothing written, the edit kept unsaved.
        #[test]
        fn a_switch_to_the_running_profile_is_the_no_op() {
            let (_dir, path, control) = running_a_over_b("switch-to-running", true);
            let file = std::fs::read(&path).unwrap();

            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["a"]);

            assert_eq!(std::fs::read(&path).unwrap(), file);
            assert_eq!(running(&control), "a");
            assert!(dirty(&control));
            assert_eq!(
                control.live.read().options.surround_placement,
                SurroundPlacement::Back
            );
        }

        /// The running profile cannot be deleted, whichever profile the file
        /// has active.
        #[test]
        fn the_running_profile_cannot_be_deleted() {
            let (_dir, path, control) = running_a_over_b("delete-running", true);
            let file = std::fs::read(&path).unwrap();

            run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["a"]);

            assert_eq!(std::fs::read(&path).unwrap(), file);
            assert_eq!(running(&control), "a");
        }

        /// Create, rename and delete keep the running profile running: a
        /// create copies the live state over the running profile's section,
        /// a rename of the running profile renames what runs, and none of
        /// them moves the file's active profile.
        #[test]
        fn bookkeeping_keeps_the_running_profile() {
            let (_dir, path, control) = running_a_over_b("bookkeeping", true);
            let b = yaml(section(&Config::load(&path).unwrap(), "b"));

            run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["copy"]);
            let after = Config::load(&path).unwrap();
            assert_eq!(running(&control), "a");
            assert_eq!(after.active_profile_name(), "b");
            assert_eq!(yaml(section(&after, "b")), b);
            let copy = section(&after, "copy").expect("created");
            assert_eq!(copy.output_file.as_deref(), Some("of_a"), "a's section");
            assert_eq!(
                copy.options.surround_placement,
                Some(SurroundPlacement::Back)
            );
            assert!(dirty(&control));

            run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["c"]);
            assert_eq!(running(&control), "a");

            run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["b", "y"]);
            assert_eq!(running(&control), "a");
            assert_eq!(Config::load(&path).unwrap().active_profile_name(), "y");

            run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"]);
            assert_eq!(running(&control), "z");
            let after = Config::load(&path).unwrap();
            assert_eq!(after.active_profile_name(), "y");
            assert_eq!(output(&after, "z").as_deref(), Some("of_a"));
            assert!(dirty(&control));

            // The next Save lands in the renamed running profile.
            runtime_control::persist::save_live_config(&control, None).expect("save");
            let after = Config::load(&path).unwrap();
            assert_eq!(
                section(&after, "z").unwrap().options.surround_placement,
                Some(SurroundPlacement::Back)
            );
            assert_eq!(yaml(section(&after, "y")), b);
        }

        /// The running profile's name is taken even where the file does not
        /// have it: no other profile can be created under it, or renamed to
        /// it.
        #[test]
        fn the_running_profiles_name_is_taken_while_the_file_lacks_it() {
            let (_dir, path, control) = running_a_over_b("name-taken", false);
            let file = std::fs::read(&path).unwrap();

            run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["a"]);
            assert_eq!(std::fs::read(&path).unwrap(), file, "create");
            run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["c", "a"]);
            assert_eq!(std::fs::read(&path).unwrap(), file, "rename");
            assert_eq!(running(&control), "a");
        }

        /// A standby resume runs the profile of the state it adopts: the
        /// handed-over one's, else the file's active one.
        #[test]
        fn a_standby_resume_runs_the_adopted_profile() {
            let (_dir, path, control) = running_a_over_b("resume", true);
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            let gaintable_cache = Arc::new(GaintableCache::new());
            control.set_profiles_info(ProfilesInfo {
                active: "c".into(),
                names: vec!["a".into(), "b".into(), "c".into()],
            });

            let sidecar = renderer::config::live_sidecar_path(&path);
            let mut handoff = Config::load(&path).unwrap();
            handoff.switch_profile("a").unwrap();
            handoff.save_without_backup(&sidecar).unwrap();
            adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);
            assert_eq!(running(&control), "a");
            assert!(dirty(&control));
            renderer::config::discard_live_sidecar(&path);

            adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);
            assert_eq!(running(&control), "b");
            assert!(!dirty(&control));
        }

        /// A host that restored a live handoff runs the handed-over
        /// profile, which the file may no longer have active.
        #[test]
        fn a_host_runs_the_profile_of_the_handoff_it_restored() {
            let (_dir, path, _) = running_a_over_b("seed", true);
            let seeded = |path: &std::path::Path| {
                let control = fixture_control();
                let (config, live_restored) = Config::load_or_default_with_live(path);
                crate::renderer_build::seed_host_state(
                    &control,
                    &crate::renderer_build::HostStateSeed {
                        config_path: Some(path),
                        config: Some(&config),
                        live_restored,
                        requested_bridge_paths: &[],
                        cadence_defaults_hz: (10.0, 10.0),
                    },
                );
                control
            };
            assert_eq!(running(&seeded(&path)), "b");

            let sidecar = renderer::config::live_sidecar_path(&path);
            let mut handoff = Config::load(&path).unwrap();
            handoff.switch_profile("a").unwrap();
            handoff.save_without_backup(&sidecar).unwrap();
            let control = seeded(&path);
            assert_eq!(running(&control), "a");
            assert_eq!(control.profiles_info().names, ["a", "b", "c"]);
            renderer::config::discard_live_sidecar(&path);
        }

        /// A clean handoff (a Save of the running profile over a file still
        /// active on another) brings that profile up saved: a host restoring
        /// it, and a standby resume adopting it, run it clean.
        #[test]
        fn a_clean_handoff_runs_its_profile_saved() {
            let (_dir, path, control) = running_a_over_b("clean-handoff", true);
            runtime_control::persist::save_live_config(&control, None).expect("save");
            let sidecar = renderer::config::live_sidecar_path(&path);
            let hand_over = || {
                assert!(runtime_control::persist::live_handoff_wanted(
                    &control, &path
                ));
                runtime_control::persist::save_live_config_to_path(&control, None, &path, &sidecar)
                    .expect("handoff");
            };

            hand_over();
            let host = fixture_control();
            let (config, live_restored) = Config::load_or_default_with_live(&path);
            crate::renderer_build::seed_host_state(
                &host,
                &crate::renderer_build::HostStateSeed {
                    config_path: Some(&path),
                    config: Some(&config),
                    live_restored,
                    requested_bridge_paths: &[],
                    cadence_defaults_hz: (10.0, 10.0),
                },
            );
            assert_eq!(running(&host), "a");
            assert!(!dirty(&host), "a host restoring it");
            renderer::config::clear_live_overlay_cache(&path);

            hand_over();
            let resumed = fixture_control();
            resumed.set_config_path(path.clone());
            resumed.mark_dirty();
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            adopt_handoff_live_state(
                &resumed,
                &socket,
                &clients,
                &Arc::new(GaintableCache::new()),
            );
            assert_eq!(running(&resumed), "a");
            assert!(!dirty(&resumed), "a standby resume adopting it");
            assert_eq!(
                resumed.live.read().options.surround_placement,
                SurroundPlacement::Back
            );
            renderer::config::clear_live_overlay_cache(&path);
        }

        /// mgth/Omniphony#1083, review round 1: a section that would not run
        /// (here a distance model no build knows) is refused whole by a
        /// switch, a resume and a reload: the running profile, its live
        /// state, the save flag and the file stay as they were.
        mod a_section_that_would_not_run {
            use super::*;

            fn break_b(path: &std::path::Path) {
                let mut config = Config::load(path).unwrap();
                config.render.as_mut().unwrap().vbap_distance_model = Some("bogus".into());
                config.save(path).unwrap();
            }

            fn placement(control: &RendererControl) -> SurroundPlacement {
                control.live.read().options.surround_placement
            }

            #[test]
            fn a_switch_to_it_is_refused_before_anything_changes() {
                for unsaved in [true, false] {
                    let (_dir, path, control) =
                        running_a_over_b(&format!("bad-switch-{unsaved}"), true);
                    break_b(&path);
                    if !unsaved {
                        control.mark_clean();
                    }
                    let before = std::fs::read(&path).unwrap();

                    let errors = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);

                    assert!(errors.iter().any(|e| e.contains("refused")), "{errors:?}");
                    assert_eq!(running(&control), "a");
                    assert_eq!(dirty(&control), unsaved);
                    assert_eq!(placement(&control), SurroundPlacement::Back);
                    assert_eq!(std::fs::read(&path).unwrap(), before, "file committed");
                }
            }

            /// A number out of its range is no such section: a Cartesian grid
            /// size of zero is read as one cell, as a start reads it
            /// (mgth/Omniphony#1083, review round 8: a switch refuses what a
            /// start refuses, and nothing else). The file keeps its value.
            #[test]
            fn a_switch_to_a_grid_of_no_cell_runs_on_one() {
                let (_dir, path, control) = running_a_over_b("no-cell-switch", true);
                let mut config = Config::load(&path).unwrap();
                let b = config.render.as_mut().unwrap();
                b.render_evaluation_mode = Some("precomputed_cartesian".into());
                b.evaluation_cartesian_x_size = Some(0);
                config.save(&path).unwrap();

                let errors = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);

                assert!(errors.iter().all(String::is_empty), "{errors:?}");
                assert_eq!(running(&control), "b");
                assert_eq!(control.live.read().evaluation.cartesian.x_size, 1);
                let render = Config::load(&path).unwrap().render.unwrap();
                assert_eq!(render.evaluation_cartesian_x_size, Some(0));
            }

            /// A handoff it cannot run (from a build that can) is not
            /// adopted, and this host keeps its state and its save flag. It
            /// is not put back on disk either: the next Reload or restart of
            /// this very process would consume it.
            #[test]
            fn a_resume_does_not_adopt_it() {
                for unsaved in [true, false] {
                    let (_dir, path, control) =
                        running_a_over_b(&format!("bad-resume-{unsaved}"), true);
                    break_b(&path);
                    if !unsaved {
                        control.mark_clean();
                    }
                    let sidecar = renderer::config::live_sidecar_path(&path);
                    std::fs::write(
                        &sidecar,
                        "active_profile: b\nrender:\n  vbap_distance_model: bogus\n  output_file: handed\n",
                    )
                    .unwrap();
                    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                    let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));

                    adopt_handoff_live_state(
                        &control,
                        &socket,
                        &clients,
                        &Arc::new(GaintableCache::new()),
                    );

                    assert_eq!(running(&control), "a");
                    assert_eq!(placement(&control), SurroundPlacement::Back);
                    assert_eq!(dirty(&control), unsaved);
                    assert!(!sidecar.exists(), "not written back");
                    assert!(
                        !renderer::config::live_overlay_active(&path),
                        "not kept for this process's next start"
                    );
                    renderer::config::discard_live_sidecar(&path);
                }
            }

            /// A room given in metres is read as the switch reads it: its
            /// ratio, whatever the file says, is the one the metres make.
            #[test]
            fn a_room_in_metres_is_checked_as_the_switch_reads_it() {
                let (_dir, path, control) = running_a_over_b("metres", true);
                let mut config = Config::load(&path).unwrap();
                config.profiles.insert("b".into(), {
                    let mut b = config.render.clone().unwrap();
                    b.room_ratio = Some("not,a,ratio".into());
                    b.room_width_m = Some(4.0);
                    b
                });
                config.render = None;
                config.active_profile = Some("c".into());
                config.render = config.profiles.get("c").cloned();
                config.save(&path).unwrap();
                let stored = Config::load(&path)
                    .unwrap()
                    .profiles
                    .get("b")
                    .cloned()
                    .unwrap();
                assert!(
                    crate::renderer_build::check_render_config(&stored).is_err(),
                    "the stored ratio alone would not run"
                );

                let errors = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);

                assert!(errors.iter().all(String::is_empty), "{errors:?}");
                assert_eq!(running(&control), "b");
            }

            /// A profile operation that makes a missing file leaves its
            /// host no longer on the defaults of a missing file.
            #[test]
            fn a_profile_operation_that_makes_the_file_updates_its_status() {
                let dir = TempDir::new("orender-profile-op-makes-file");
                let path = dir.join("config.yaml");
                let control = fixture_control();
                control.set_config_path(path.clone());
                control.set_config_status(Some(ConfigLoadStatus::Missing.as_str().into()));

                run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["x"]);

                assert!(path.exists());
                assert_eq!(
                    control.config_status().as_deref(),
                    Some(ConfigLoadStatus::Loaded.as_str())
                );
            }

            #[test]
            fn a_reload_of_it_is_refused() {
                let (_dir, path, control) = running_a_over_b("bad-reload", true);
                break_b(&path);
                let sidecar = renderer::config::live_sidecar_path(&path);
                std::fs::write(&sidecar, "active_profile: a\n").unwrap();
                let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));

                reload_config_in_place(
                    &control,
                    None,
                    &socket,
                    &clients,
                    &Arc::new(GaintableCache::new()),
                );

                assert_eq!(running(&control), "a");
                assert_eq!(placement(&control), SurroundPlacement::Back);
                assert!(dirty(&control));
                assert!(sidecar.exists(), "the pending handoff stays");
                let _ = std::fs::remove_file(&sidecar);
            }
        }

        /// A file that names its active profile without a `render:` section
        /// is switched to as that profile's `profiles` entry: its state runs
        /// and the file gets it as `render`.
        #[test]
        fn a_switch_to_a_render_less_active_profile_runs_its_entry() {
            let (_dir, path, control) = running_a_over_b("switch-render-less", true);
            let mut config = Config::load(&path).unwrap();
            config.render = None;
            config.save_without_backup(&path).unwrap();
            assert!(
                !std::fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .any(|l| l.starts_with("render:")),
                "no render in the file"
            );

            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);

            assert_eq!(running(&control), "b");
            assert_eq!(
                control.live.read().options.surround_placement,
                SurroundPlacement::Side,
                "b's state runs"
            );
            assert!(!dirty(&control));
            let after = Config::load(&path).unwrap();
            assert_eq!(output(&after, "b").as_deref(), Some("of_b"));
            assert_eq!(
                after.render.and_then(|r| r.output_file).as_deref(),
                Some("of_b")
            );
        }

        /// While the file lacks the running profile, a create copies the
        /// live state over the file's active section, the fields the live
        /// state does not hold (host-owned ones) included, not over the
        /// defaults.
        #[test]
        fn a_create_without_the_running_profile_starts_from_the_files_section() {
            for render_less in [false, true] {
                let (_dir, path, control) =
                    running_a_over_b(&format!("create-absent-{render_less}"), false);
                if render_less {
                    let mut config = Config::load(&path).unwrap();
                    config.render = None;
                    config.save_without_backup(&path).unwrap();
                }

                run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["copy"]);

                let after = Config::load(&path).unwrap();
                let copy = section(&after, "copy").expect("created");
                assert_eq!(
                    copy.output_file.as_deref(),
                    Some("of_b"),
                    "render-less: {render_less}"
                );
                assert_eq!(
                    copy.options.surround_placement,
                    Some(SurroundPlacement::Back)
                );
                assert_eq!(running(&control), "a");
            }
        }

        /// A view write lands in the running profile's section and leaves
        /// the config clean; while the file lacks that profile, the write
        /// waits for the Save and the live state is unsaved until then.
        #[test]
        fn a_view_write_the_file_has_no_section_for_is_unsaved() {
            for with_a in [true, false] {
                let (_dir, path, control) =
                    running_a_over_b(&format!("view-write-{with_a}"), with_a);
                control.mark_clean();
                let client = UdpSocket::bind("127.0.0.1:0").unwrap();

                crate::osc::dispatch::handle_control_message(
                    &OscMessage {
                        addr: osc_contract::CONTROL_METERING_RATE_HZ.into(),
                        args: vec![OscType::Float(7.0)],
                    },
                    &crate::osc::peer::Peer::Udp(client.local_addr().unwrap()),
                    &control,
                    None,
                    &mut crate::osc::dispatch::RealtimeSeqState::default(),
                    &mut crate::osc::hrtf_upload::HrtfUpload::default(),
                    &mut runtime_control::file_upload::FileUpload::default(),
                    &Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                    &Arc::new(OscClientRegistry::new(Duration::from_secs(5))),
                    &Arc::new(GaintableCache::new()),
                );

                assert_eq!(dirty(&control), !with_a, "file has a: {with_a}");
                let written =
                    section(&Config::load(&path).unwrap(), "a").and_then(|a| a.meter_rate);
                assert_eq!(written, with_a.then_some(7.0));
            }
        }
    }

    /// mgth/Omniphony#965: the 7.1.4 a decoder-less runtime shows for a
    /// layout that did not load is a stand-in, never saved, handed over or
    /// copied as the section's layout, until the user makes it theirs or a
    /// configured layout loads again.
    mod stand_in_layout {
        use super::*;
        use renderer::live_params::SubstituteLayout;

        /// A config file whose section is `render`, and the decoder-less
        /// runtime an embedded host builds on it with `explicit` as its own
        /// layout file, kept alive with the test.
        fn runtime_on(
            tag: &str,
            render: RenderConfig,
            explicit: Option<std::path::PathBuf>,
        ) -> (TempDir, std::path::PathBuf, crate::NoBridgeRuntime) {
            let dir = TempDir::new(&format!("orender-stand-in-{tag}"));
            let path = dir.join("config.yaml");
            let mut config = Config {
                render: Some(render),
                ..Default::default()
            };
            for (name, preset) in [("c", "5.1"), ("d", "")] {
                let mut section = RenderConfig::default();
                if !preset.is_empty() {
                    section.current_layout = Some(SpeakerLayout::preset(preset).unwrap());
                }
                config.profiles.insert(name.into(), section);
            }
            config.save(&path).unwrap();
            let _ = std::fs::remove_file(renderer::config::backup_path(&path));
            let loaded = Config::load(&path).unwrap();
            let runtime = crate::NoBridgeRuntime::build(crate::NoBridgeSetup::embedded(
                Some(path.clone()),
                Some(loaded),
                false,
                explicit,
                vec![],
                48_000,
                "no bridge".into(),
                None,
            ))
            .expect("runtime");
            (dir, path, runtime)
        }

        fn missing(dir: &TempDir, name: &str) -> std::path::PathBuf {
            dir.join(name)
        }

        fn linked(link: &std::path::Path) -> RenderConfig {
            RenderConfig {
                speaker_layout: Some(link.to_path_buf()),
                ..Default::default()
            }
        }

        /// The layout fields of profile `name`'s section in the file.
        fn layout_of(path: &std::path::Path, name: &str) -> (Option<std::path::PathBuf>, usize) {
            let config = Config::load(path).unwrap();
            let section = config.profile_render(name).cloned().expect("section");
            (
                section.speaker_layout,
                section.current_layout.map_or(0, |l| l.speakers.len()),
            )
        }

        fn save(control: &Arc<RendererControl>) {
            runtime_control::persist::save_live_config(control, None).expect("save");
        }

        /// The command line passes the section's link as its own layout
        /// file: when it does not load, the 7.1.4 shown stands in for it,
        /// and a Save writes the link back, not twelve speakers.
        #[test]
        fn a_link_that_did_not_load_is_saved_as_the_link() {
            let dir = TempDir::new("orender-stand-in-link-path");
            let link = missing(&dir, "room.yaml");
            let (_d, path, runtime) = runtime_on("link", linked(&link), Some(link.clone()));
            let control = runtime.control();
            assert_eq!(control.editable_layout().speakers.len(), 12, "7.1.4 shown");
            assert_eq!(
                control.layout_substitute().map(|s| s.link),
                Some(Some(link.clone()))
            );
            assert_eq!(
                control.host_layout_unavailable(),
                None,
                "the section's link"
            );

            save(&control);

            assert_eq!(layout_of(&path, "default"), (Some(link.clone()), 0));
            assert!(control.layout_substitute().is_some(), "still a stand-in");
        }

        /// The embedded host's own file that did not load, over a section
        /// that embeds no layout: the 7.1.4 is a stand-in for it, and the
        /// section keeps what it had (here a link the embedded start does
        /// not read).
        #[test]
        fn the_hosts_own_file_over_a_section_without_layout_is_not_saved() {
            let dir = TempDir::new("orender-stand-in-host-path");
            let host_file = missing(&dir, "host.yaml");
            for (tag, render, link) in [
                ("host-bare", RenderConfig::default(), None),
                (
                    "host-linked",
                    linked(&missing(&dir, "section.yaml")),
                    Some(missing(&dir, "section.yaml")),
                ),
            ] {
                let (_d, path, runtime) = runtime_on(tag, render, Some(host_file.clone()));
                let control = runtime.control();
                assert!(control.host_layout_unavailable().is_some(), "{tag}");

                save(&control);

                assert_eq!(layout_of(&path, "default"), (link, 0), "{tag}");
            }
        }

        /// A section's own layout playing because the host's file did not
        /// load is the section's, saved as ever; so is the 7.1.4 default a
        /// start without any layout plays.
        #[test]
        fn a_sections_own_layout_and_the_default_are_saved_as_ever() {
            let dir = TempDir::new("orender-stand-in-own-path");
            let (_d, path, runtime) = runtime_on(
                "own",
                config_with_layout("5.1").render.unwrap(),
                Some(missing(&dir, "host.yaml")),
            );
            assert_eq!(runtime.control().layout_substitute(), None);
            save(&runtime.control());
            assert_eq!(layout_of(&path, "default"), (None, 6));

            let (_d, path, runtime) = runtime_on("default", RenderConfig::default(), None);
            assert_eq!(runtime.control().layout_substitute(), None);
            save(&runtime.control());
            assert_eq!(layout_of(&path, "default"), (None, 12));
        }

        /// Every other writer of the live state writes the link too: the
        /// handoff to the next instance, a profile created from the live
        /// state, the Save of a save-and-switch; a targeted write leaves
        /// the layout alone.
        #[test]
        fn no_writer_of_the_live_state_saves_the_stand_in() {
            let dir = TempDir::new("orender-stand-in-writers-path");
            let link = missing(&dir, "room.yaml");
            let (_d, path, runtime) = runtime_on("writers", linked(&link), Some(link.clone()));
            let control = runtime.control();

            let sidecar = renderer::config::live_sidecar_path(&path);
            runtime_control::persist::save_live_config_to_path(&control, None, &path, &sidecar)
                .expect("handoff");
            let handed = Config::load(&sidecar).unwrap().render.unwrap();
            assert_eq!(
                (handed.speaker_layout, handed.current_layout.is_none()),
                (Some(link.clone()), true),
                "handoff"
            );
            renderer::config::discard_live_sidecar(&path);

            control.set_meter_rate_hz(7.0);
            runtime_control::persist::persist_ops(
                &control,
                &[runtime_control::persist::PersistOp::METER_RATE],
            );
            assert_eq!(
                layout_of(&path, "default"),
                (Some(link.clone()), 0),
                "view write"
            );

            run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["copy"]);
            assert_eq!(layout_of(&path, "copy"), (Some(link.clone()), 0), "create");

            control.mark_dirty();
            run(
                &control,
                osc_contract::CONTROL_PROFILE_SWITCH,
                &["c", "save"],
            );
            assert_eq!(
                layout_of(&path, "default"),
                (Some(link.clone()), 0),
                "save-and-switch"
            );
            assert_eq!(control.layout_substitute(), None, "c's own layout loaded");
            assert_eq!(control.editable_layout().speakers.len(), 6);
        }

        fn send(control: &Arc<RendererControl>, addr: &str, args: Vec<OscType>) {
            let client = UdpSocket::bind("127.0.0.1:0").unwrap();
            crate::osc::dispatch::handle_control_message(
                &OscMessage {
                    addr: addr.into(),
                    args,
                },
                &crate::osc::peer::Peer::Udp(client.local_addr().unwrap()),
                control,
                None,
                &mut crate::osc::dispatch::RealtimeSeqState::default(),
                &mut crate::osc::hrtf_upload::HrtfUpload::default(),
                &mut runtime_control::file_upload::FileUpload::default(),
                &Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
                &Arc::new(OscClientRegistry::new(Duration::from_secs(5))),
                &Arc::new(GaintableCache::new()),
            );
        }

        /// An edit of the speakers in use, their delays, filters or trims
        /// makes the layout the user's: saved from then on. The room's size,
        /// a mute, and a value sent unchanged do not.
        #[test]
        fn the_users_own_edit_makes_the_layout_theirs() {
            let json = |v: &str| vec![OscType::String(v.into())];
            let edits: Vec<(&str, &str, Vec<OscType>, bool)> = vec![
                (
                    "radius",
                    osc_contract::CONTROL_CONFIG_LAYOUT,
                    json(r#"{"radiusM":3.0}"#),
                    false,
                ),
                (
                    "mute",
                    osc_contract::CONTROL_CONFIG_SPEAKERS,
                    json(r#"{"speakerEdits":[{"id":0,"muted":true}]}"#),
                    false,
                ),
                (
                    "same-gain",
                    osc_contract::CONTROL_REALTIME_SPEAKER_GAIN,
                    vec![OscType::Int(0), OscType::Float(1.0), OscType::Int(1)],
                    false,
                ),
                (
                    "same-delay",
                    osc_contract::CONTROL_CONFIG_SPEAKERS,
                    json(r#"{"speakerEdits":[{"id":0,"delayMs":0.0}]}"#),
                    false,
                ),
                (
                    "move",
                    osc_contract::CONTROL_CONFIG_LAYOUT,
                    json(r#"{"speakerEdits":[{"id":0,"azimuth":-35.0}]}"#),
                    true,
                ),
                (
                    "remove",
                    osc_contract::CONTROL_CONFIG_LAYOUT,
                    json(r#"{"removeSpeaker":11}"#),
                    true,
                ),
                (
                    "delay",
                    osc_contract::CONTROL_CONFIG_SPEAKERS,
                    json(r#"{"speakerEdits":[{"id":0,"delayMs":2.5}]}"#),
                    true,
                ),
                (
                    "filter",
                    osc_contract::CONTROL_CONFIG_SPEAKERS,
                    json(r#"{"speakerEdits":[{"id":0,"correctionFilter":"/f/a.wav"}]}"#),
                    true,
                ),
                (
                    "gain",
                    osc_contract::CONTROL_REALTIME_SPEAKER_GAIN,
                    vec![OscType::Int(0), OscType::Float(0.5), OscType::Int(1)],
                    true,
                ),
            ];
            for (tag, addr, args, adopts) in edits {
                let dir = TempDir::new(&format!("orender-stand-in-edit-path-{tag}"));
                let link = missing(&dir, "room.yaml");
                let (_d, path, runtime) =
                    runtime_on(&format!("edit-{tag}"), linked(&link), Some(link.clone()));
                let control = runtime.control();
                assert_eq!(
                    control.live.read().speakers.get(&0).map_or(1.0, |p| p.gain),
                    1.0
                );

                send(&control, addr, args);

                assert_eq!(control.layout_substitute().is_none(), adopts, "{tag}");
                save(&control);
                let (saved_link, speakers) = layout_of(&path, "default");
                if adopts {
                    assert_eq!(saved_link, None, "{tag}");
                    assert!(speakers >= 11, "{tag}: the layout in use saved");
                } else {
                    assert_eq!((saved_link, speakers), (Some(link), 0), "{tag}");
                }
            }
        }

        /// mgth/Omniphony#1088, review round 1: a speaker's position sent
        /// again as the layout has it, in either coordinate system, is no
        /// edit, although the other representation derived from it need not
        /// come back bit-identical.
        #[test]
        fn a_position_sent_again_unchanged_keeps_the_stand_in() {
            for system in ["polar", "cartesian"] {
                let dir = TempDir::new(&format!("orender-stand-in-same-pos-path-{system}"));
                let link = missing(&dir, "room.yaml");
                let (_d, path, runtime) = runtime_on(
                    &format!("same-pos-{system}"),
                    linked(&link),
                    Some(link.clone()),
                );
                let control = runtime.control();
                for id in 0..control.editable_layout().speakers.len() {
                    let speaker = control.editable_layout().speakers[id].clone();
                    let edit = match system {
                        "polar" => serde_json::json!({
                            "id": id,
                            "azimuth": speaker.azimuth,
                            "elevation": speaker.elevation,
                            "distance": speaker.distance,
                        }),
                        _ => serde_json::json!({
                            "id": id, "x": speaker.x, "y": speaker.y, "z": speaker.z,
                        }),
                    };
                    let patch = serde_json::json!({ "speakerEdits": [edit] }).to_string();
                    send(
                        &control,
                        osc_contract::CONTROL_CONFIG_LAYOUT,
                        vec![OscType::String(patch)],
                    );
                    assert!(
                        control.layout_substitute().is_some(),
                        "{system}: speaker {id} sent as it is"
                    );
                }
                save(&control);
                assert_eq!(layout_of(&path, "default"), (Some(link), 0), "{system}");
            }
        }

        /// mgth/Omniphony#1088, review round 1: a delay is compared with
        /// the one the speaker plays, its live one, which a reload whose
        /// layout did not load keeps over the layout standing in (here
        /// 2.5 ms over the layout's 0): sent again, it is no edit; brought
        /// to the layout's value, it is one.
        #[test]
        fn a_delay_is_compared_with_the_one_playing() {
            for (tag, sent, adopts) in [("same", 2.5_f32, false), ("back", 0.0, true)] {
                let dir = TempDir::new(&format!("orender-stand-in-live-delay-path-{tag}"));
                let link = missing(&dir, "room.yaml");
                let (_d, path, runtime) = runtime_on(
                    &format!("live-delay-{tag}"),
                    linked(&link),
                    Some(link.clone()),
                );
                let control = runtime.control();
                assert_eq!(control.editable_layout().speakers[0].delay_ms, 0.0);
                control.live.write().speakers.entry(0).or_default().delay_ms = 2.5;

                let patch = format!(r#"{{"speakerEdits":[{{"id":0,"delayMs":{sent}}}]}}"#);
                send(
                    &control,
                    osc_contract::CONTROL_CONFIG_SPEAKERS,
                    vec![OscType::String(patch)],
                );

                assert_eq!(control.layout_substitute().is_none(), adopts, "{tag}");
                assert_eq!(control.live.read().speakers[&0].delay_ms, sent, "{tag}");
                save(&control);
                let (saved_link, speakers) = layout_of(&path, "default");
                if adopts {
                    assert_eq!(saved_link, None, "{tag}");
                    assert_eq!(speakers, 12, "{tag}: the layout in use saved");
                } else {
                    assert_eq!((saved_link, speakers), (Some(link), 0), "{tag}");
                }
            }
        }

        /// mgth/Omniphony#1088, review round 3: a speaker without a live
        /// entry plays its layout's gain (here -6 dB on speaker 0, as a
        /// speaker added with a gain, or kept over a layout that did not
        /// load, has it): that gain sent again is no edit, compared with
        /// the gain it plays and not with unity; another is one. Either way
        /// its delay is kept, and a mute keeps both.
        #[test]
        fn a_gain_is_compared_with_the_one_playing() {
            let minus_six = renderer::live_params::speaker_gain_linear(-6.0);
            for (tag, sent, adopts) in [("same", minus_six, false), ("unity", 1.0, true)] {
                let dir = TempDir::new(&format!("orender-stand-in-live-gain-path-{tag}"));
                let link = missing(&dir, "room.yaml");
                let (_d, path, runtime) = runtime_on(
                    &format!("live-gain-{tag}"),
                    linked(&link),
                    Some(link.clone()),
                );
                let control = runtime.control();
                control.with_editable_layout(|layout| {
                    layout.speakers[0].gain_db = -6.0;
                    layout.speakers[0].delay_ms = 2.0;
                    layout.speakers[1].gain_db = -6.0;
                    layout.speakers[1].delay_ms = 2.0;
                });
                control.live.write().speakers.clear();

                send(
                    &control,
                    osc_contract::CONTROL_REALTIME_SPEAKER_GAIN,
                    vec![OscType::Int(0), OscType::Float(sent), OscType::Int(1)],
                );
                assert_eq!(control.layout_substitute().is_none(), adopts, "{tag}");
                send(
                    &control,
                    osc_contract::CONTROL_CONFIG_SPEAKERS,
                    vec![OscType::String(
                        r#"{"speakerEdits":[{"id":1,"muted":true}]}"#.into(),
                    )],
                );
                {
                    let live = control.live.read();
                    let zero = &live.speakers[&0];
                    assert_eq!((zero.gain, zero.delay_ms), (sent, 2.0), "{tag}: speaker 0");
                    let one = &live.speakers[&1];
                    assert_eq!(
                        (one.gain, one.delay_ms, one.muted),
                        (minus_six, 2.0, true),
                        "{tag}: a mute keeps the rest"
                    );
                }
                save(&control);
                let (saved_link, speakers) = layout_of(&path, "default");
                // A speaker added with a gain plays it from the start, as a
                // layout's speaker does: the live entry seeded with it.
                send(
                    &control,
                    osc_contract::CONTROL_CONFIG_LAYOUT,
                    vec![OscType::String(
                        r#"{"addSpeaker":{"name":"extra","gainDb":-6.0}}"#.into(),
                    )],
                );
                assert_eq!(
                    control.live.read().speakers.get(&12).map(|p| p.gain),
                    Some(minus_six),
                    "{tag}: the added speaker's gain"
                );
                if adopts {
                    assert_eq!((saved_link, speakers), (None, 12), "{tag}");
                } else {
                    assert_eq!((saved_link, speakers), (Some(link), 0), "{tag}");
                }
            }
        }

        /// A room changed in metres on a stand-in is the user's size, which
        /// the configured layout is fitted to once it loads, although the
        /// stand-in is not saved: over a section that stores no room scale
        /// a Save then writes the room in metres, by a new radius or a new
        /// depth at the same width (mgth/Omniphony#1088, review round 4),
        /// and so does a Save in the instance a handoff of that state
        /// starts. Left as it was, the room goes back in ratios alone (see
        /// `a_stored_room_scale_is_played_and_saved_back_on_every_layout`).
        #[test]
        fn a_room_changed_on_a_stand_in_is_saved_at_its_size() {
            let floats = |values: &[f32]| values.iter().map(|v| OscType::Float(*v)).collect();
            for (tag, addr, args) in [
                (
                    "layout radius",
                    osc_contract::CONTROL_CONFIG_LAYOUT,
                    vec![OscType::String(r#"{"radiusM":3.0}"#.into())],
                ),
                (
                    "radius",
                    osc_contract::CONTROL_LAYOUT_RADIUS_M,
                    floats(&[3.0]),
                ),
                (
                    "front",
                    osc_contract::CONTROL_ROOM_RATIO,
                    floats(&[2.0, 4.0, 1.0]),
                ),
                ("none", "", vec![]),
            ] {
                let dir = TempDir::new("orender-stand-in-resized-path");
                let link = missing(&dir, "room.yaml");
                let section = RenderConfig {
                    room_ratio: Some("2,3,1".into()),
                    ..linked(&link)
                };
                let (_d, path, runtime) =
                    runtime_on(&format!("resized-{tag}"), section, Some(link.clone()));
                let control = runtime.control();
                if !addr.is_empty() {
                    send(&control, addr, args);
                }
                assert!(control.layout_substitute().is_some(), "{tag}: no edit");
                let changed = !addr.is_empty();
                // The room as it plays, in metres: the width is 2 × the
                // width ratio × the radius, half of it the scale.
                let scale = control.live.read().room_ratio[0]
                    * control.with_editable_layout(|layout| layout.radius_m);
                let check = |written: &RenderConfig, what: &str| {
                    assert_eq!(written.speaker_layout, Some(link.clone()), "{tag}: {what}");
                    if changed {
                        assert_eq!(written.room_scale(), Some(scale), "{tag}: {what}");
                    } else {
                        assert_eq!(written.room_scale(), None, "{tag}: {what}");
                        assert_eq!(
                            written.room_ratio.as_deref(),
                            Some("2,3,1"),
                            "{tag}: {what}"
                        );
                    }
                };

                // The handoff a quit leaves, then the instance it starts,
                // its link still missing, and that instance's Save.
                control.mark_dirty();
                let sidecar = renderer::config::live_sidecar_path(&path);
                runtime_control::persist::save_live_config_to_path(&control, None, &path, &sidecar)
                    .expect("handoff");
                let (handed_over, restored) = Config::load_or_default_with_live(&path);
                assert!(restored, "{tag}");
                check(handed_over.render.as_ref().unwrap(), "the handoff");
                drop(runtime);
                let next = crate::NoBridgeRuntime::build(crate::NoBridgeSetup::embedded(
                    Some(path.clone()),
                    Some(handed_over),
                    true,
                    Some(link.clone()),
                    vec![],
                    48_000,
                    "no bridge".into(),
                    None,
                ))
                .expect("runtime");
                let next = next.control();
                assert!(next.layout_substitute().is_some(), "{tag}: next instance");
                save(&next);
                let saved = Config::load(&path).unwrap().render.unwrap();
                check(&saved, "the next instance's Save");
                // The link back, at a radius of its own: it plays at the
                // user's room, or at its own radius where that is left.
                let mut back = SpeakerLayout::preset("7.1.4").unwrap();
                back.radius_m = 2.0;
                back.save_to_file(&link).unwrap();
                let plays =
                    crate::start_layout::start_layout(None, Some(&saved)).expect("the link loads");
                assert!(plays.1.is_none(), "{tag}: the link is the section's");
                let expected = if changed { scale } else { 2.0 };
                assert_eq!(plays.0.radius_m, expected, "{tag}: the link plays");
            }
        }

        /// A profile switch, a reload and a resume settle the mark from the
        /// section they bring in: one with a layout that loads is the
        /// section's again; one without a layout keeps the layout playing,
        /// a stand-in only for a host file that did not load; one whose link
        /// does not load keeps the layout playing as a stand-in for it.
        #[test]
        fn a_switch_or_a_reload_settles_the_mark() {
            let dir = TempDir::new("orender-stand-in-switch-path");
            let link = missing(&dir, "room.yaml");
            let (_d, path, runtime) = runtime_on("switch", linked(&link), Some(link.clone()));
            let control = runtime.control();

            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["d"]);
            assert_eq!(control.layout_substitute(), None, "no host file missing");

            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["default"]);
            assert_eq!(running(&control), "d", "the link is refused at the switch");

            let mut config = Config::load(&path).unwrap();
            config.render.as_mut().unwrap().speaker_layout = Some(link.clone());
            config.save(&path).unwrap();
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            reload_config_in_place(
                &control,
                None,
                &socket,
                &clients,
                &Arc::new(GaintableCache::new()),
            );
            assert_eq!(
                control.layout_substitute().map(|s| s.link),
                Some(Some(link.clone())),
                "a reload whose link does not load"
            );
            save(&control);
            assert_eq!(layout_of(&path, "d"), (Some(link.clone()), 0));

            let host_file = missing(&dir, "host.yaml");
            let (_d, _path, runtime) =
                runtime_on("switch-host", RenderConfig::default(), Some(host_file));
            let control = runtime.control();
            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]);
            assert_eq!(control.layout_substitute(), None, "c's own layout");
            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["d"]);
            assert_eq!(
                control.layout_substitute(),
                Some(SubstituteLayout {
                    link: None,
                    reason: control.host_layout_unavailable().unwrap(),
                }),
                "d has no layout of its own: the host's file stands in"
            );
        }

        fn running(control: &RendererControl) -> String {
            control.profiles_info().active
        }

        /// The embedded host (mpv) passes no layout file of its own: its
        /// start reads the section's link, as a profile switch does. One
        /// that does not load leaves a stand-in, saved as the link; one that
        /// loads plays. The same reading serves its real engine start
        /// (`Engine::from_host`).
        #[test]
        fn an_embedded_start_reads_the_sections_link() {
            let dir = TempDir::new("orender-stand-in-embedded-path");
            let link = missing(&dir, "room.yaml");
            let (_d, path, runtime) = runtime_on("embedded-missing", linked(&link), None);
            let control = runtime.control();
            assert_eq!(control.editable_layout().speakers.len(), 12);
            assert_eq!(
                control.layout_substitute().map(|s| s.link),
                Some(Some(link.clone()))
            );
            assert_eq!(control.host_layout_unavailable(), None);
            save(&control);
            assert_eq!(layout_of(&path, "default"), (Some(link.clone()), 0));

            SpeakerLayout::preset("5.1")
                .unwrap()
                .save_to_file(&link)
                .unwrap();
            let (_d, _path, runtime) = runtime_on("embedded-present", linked(&link), None);
            assert_eq!(
                runtime.control().editable_layout().speakers.len(),
                6,
                "the link plays"
            );
            assert_eq!(runtime.control().layout_substitute(), None);

            let section = |render: RenderConfig| {
                crate::degraded::section_start_layout(Some(&render))
                    .map(|(layout, substitute)| (layout.speakers.len(), substitute.is_some()))
                    .unwrap()
            };
            assert_eq!(section(linked(&link)), (6, false));
            assert_eq!(section(linked(&missing(&dir, "gone.yaml"))), (12, true));
            let mut both = linked(&missing(&dir, "gone.yaml"));
            both.current_layout = Some(SpeakerLayout::preset("stereo").unwrap());
            assert_eq!(section(both), (3, false), "the embedded layout wins");
            assert_eq!(section(RenderConfig::default()), (12, false));
            assert_eq!(
                crate::degraded::section_start_layout(None)
                    .map(|(l, s)| (l.speakers.len(), s.is_some()))
                    .unwrap(),
                (12, false)
            );
        }

        /// A reload of a file with no `render:` section brings no layout of
        /// its own: a stand-in for the previous link is not kept.
        #[test]
        fn a_reload_without_a_section_drops_the_mark() {
            let dir = TempDir::new("orender-stand-in-bare-reload-path");
            let link = missing(&dir, "room.yaml");
            let (_d, path, runtime) = runtime_on("bare-reload", linked(&link), Some(link));
            let control = runtime.control();
            assert!(control.layout_substitute().is_some());
            std::fs::write(&path, "active_profile: default\n").unwrap();
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            reload_config_in_place(
                &control,
                None,
                &socket,
                &clients,
                &Arc::new(GaintableCache::new()),
            );
            assert_eq!(control.layout_substitute(), None);
        }
    }

    /// The decoder-less fallback of an embedded start that made another
    /// instance yield (mgth/Omniphony#967): the instance ran profile `a`,
    /// unsaved, over a file active on `b`, and handed it over; the start
    /// failed on the bridge. The fallback runs `a`'s handed-over state under
    /// `a`'s name, and everything it writes lands in `a`: a Save, the handoff
    /// its teardown writes, the Save of a save-and-switch.
    mod a_fallback_after_a_yield {
        use super::*;

        /// A small grid, so the renderer builds fast, and a bridge that is
        /// not there, named by the config.
        const GRID: &str = "  bridge_path: /nonexistent/libnone_bridge.so\n  evaluation_cartesian_x_size: 9\n  evaluation_cartesian_y_size: 9\n  evaluation_cartesian_z_size: 5\n";

        fn section(gain_db: f32) -> String {
            format!("{GRID}  master_gain: {gain_db:?}\n")
        }

        /// `active` at `gain_db` in `render`, `other` at `other_db` under
        /// `profiles`.
        fn file(active: &str, gain_db: f32, other: &str, other_db: f32) -> String {
            let nested: String = section(other_db)
                .lines()
                .map(|line| format!("  {line}\n"))
                .collect();
            format!(
                "active_profile: {active}\nrender:\n{}profiles:\n  {other}:\n{nested}",
                section(gain_db)
            )
        }

        fn gain_of(path: &std::path::Path, name: &str) -> Option<f32> {
            Config::load(path)
                .unwrap()
                .profile_render(name)
                .and_then(|render| render.master_gain)
        }

        fn close(found: Option<f32>, want: f32) -> bool {
            found.is_some_and(|db| (db - want).abs() < 0.01)
        }

        #[test]
        fn it_runs_and_writes_the_handed_over_profile() {
            let dir = TempDir::new("orender-fallback-after-yield-writes");
            let path = dir.join("config.yaml");
            std::fs::write(&path, file("b", -3.0, "a", -6.0)).unwrap();
            let sidecar = renderer::config::live_sidecar_path(&path);
            std::fs::write(&sidecar, file("a", -9.0, "b", -3.0)).unwrap();

            let error = match crate::Engine::from_paths(Some(&path), None, &[], None, 48_000) {
                Ok(_) => panic!("the start was expected to fail"),
                Err(e) => format!("{e:#}"),
            };
            let runtime = crate::degraded::NoBridgeRuntime::build(
                crate::degraded::NoBridgeSetup::embedded_after_failed_start(
                    Some(path.clone()),
                    None,
                    Vec::new(),
                    48_000,
                    error,
                    None,
                ),
            )
            .expect("no-bridge runtime");
            let control = runtime.control();
            assert_eq!(control.profiles_info().active, "a", "under a's name");
            assert_eq!(control.profiles_info().names, ["a", "b"]);
            assert!(control.config_dirty.load(Ordering::Relaxed), "unsaved");

            // A Save writes a's section, the handed-over state; b and the
            // file's active profile stay as they were.
            runtime_control::persist::save_live_config(&control, None).expect("save");
            assert!(
                close(gain_of(&path, "a"), -9.0),
                "{:?}",
                gain_of(&path, "a")
            );
            assert!(close(gain_of(&path, "b"), -3.0));
            assert_eq!(Config::load(&path).unwrap().active_profile_name(), "b");

            // An edit since; the teardown's handoff carries it, as a's.
            runtime_control::osc::set_master_gain(&control, 10f32.powf(-12.0 / 20.0));
            control.mark_dirty();
            assert!(runtime_control::persist::live_handoff_wanted(
                &control, &path
            ));
            runtime_control::persist::save_live_config_to_path(&control, None, &path, &sidecar)
                .expect("teardown handoff");
            let handed = Config::load(&sidecar).unwrap();
            assert_eq!(handed.active_profile_name(), "a");
            assert!(close(handed.render.and_then(|r| r.master_gain), -12.0));
            renderer::config::discard_live_sidecar(&path);

            // Save-and-switch saves the edit into a, then runs b.
            let errors = run(
                &control,
                osc_contract::CONTROL_PROFILE_SWITCH,
                &["b", "save"],
            );
            assert!(errors.iter().all(String::is_empty), "{errors:?}");
            assert!(
                close(gain_of(&path, "a"), -12.0),
                "{:?}",
                gain_of(&path, "a")
            );
            assert!(close(gain_of(&path, "b"), -3.0));
            assert_eq!(control.profiles_info().active, "b");
            drop(runtime);
        }

        /// mgth/Omniphony#965 and #967 together: the handed-over profile
        /// links a layout file that does not load. The fallback's stand-in
        /// is marked against that profile's link, and a Save writes the link
        /// into that profile, never the stand-in nor another profile's.
        #[test]
        fn its_stand_in_layout_is_the_handed_over_profiles() {
            let dir = TempDir::new("orender-fallback-after-yield-stand-in");
            let path = dir.join("config.yaml");
            std::fs::write(&path, file("b", -3.0, "a", -6.0)).unwrap();
            let gone = dir.join("gone-layout.yaml");
            let sidecar = renderer::config::live_sidecar_path(&path);
            std::fs::write(
                &sidecar,
                file("a", -9.0, "b", -3.0).replacen(
                    "render:\n",
                    &format!("render:\n  speaker_layout: {}\n", gone.display()),
                    1,
                ),
            )
            .unwrap();

            let error = match crate::Engine::from_paths(Some(&path), None, &[], None, 48_000) {
                Ok(_) => panic!("the start was expected to fail"),
                Err(e) => format!("{e:#}"),
            };
            let runtime = crate::degraded::NoBridgeRuntime::build(
                crate::degraded::NoBridgeSetup::embedded_after_failed_start(
                    Some(path.clone()),
                    None,
                    Vec::new(),
                    48_000,
                    error,
                    None,
                ),
            )
            .expect("no-bridge runtime");
            let control = runtime.control();
            assert_eq!(control.profiles_info().active, "a");
            let stand_in = control.layout_substitute().expect("a stand-in");
            assert_eq!(stand_in.link.as_deref(), Some(gone.as_path()));

            runtime_control::persist::save_live_config(&control, None).expect("save");
            let saved = Config::load(&path).unwrap();
            let a = saved.profile_render("a").expect("a's section");
            assert_eq!(a.speaker_layout.as_deref(), Some(gone.as_path()));
            assert!(a.current_layout.is_none(), "not the stand-in");
            let b = saved.profile_render("b").expect("b's section");
            assert!(
                b.speaker_layout.is_none() && b.current_layout.is_none(),
                "b untouched"
            );
            assert_eq!(saved.active_profile_name(), "b");
            drop(runtime);
        }
    }
}

#[cfg(test)]
mod room_scale_tests {
    //! A profile's room plays and saves at the scale it stores, on every path
    //! that reads a section into the running engine (switch, save-and-switch,
    //! reload, standby resume) and whichever layout it plays on.

    use super::*;
    use renderer::config::{Config, RenderConfig};
    use renderer::speaker_layout::SpeakerLayout;
    use renderer::test_support::{TempDir, fixture_control};
    use std::path::Path;
    use std::time::Duration;

    /// `[width, front, height, rear, lower]` in metres: the room a section's
    /// ratios stand for at `radius` (width is twice the ratio, as stored).
    fn dimensions(ratio: [f32; 3], rear: f32, lower: f32, radius: f32) -> [f32; 5] {
        [
            2.0 * ratio[0] * radius,
            ratio[1] * radius,
            ratio[2] * radius,
            rear * radius,
            lower * radius,
        ]
    }

    /// The room a start on `render` plays (no host layout).
    fn started_dimensions(render: &RenderConfig) -> [f32; 5] {
        let radius = crate::start_layout::start_layout(None, Some(render))
            .expect("a start plays")
            .0
            .radius_m;
        let room = renderer::config_fields::room::resolve(render).unwrap();
        dimensions(room.ratio, room.rear, room.lower, radius)
    }

    fn close(a: [f32; 5], b: [f32; 5]) -> bool {
        a.iter().zip(b).all(|(a, b)| (a - b).abs() <= 1e-3)
    }

    /// The rooms a section can store, and the radius it plays at (`None`: the
    /// radius of the layout it plays on).
    fn rooms() -> [(&'static str, RenderConfig, Option<f32>); 3] {
        [
            (
                "metres",
                RenderConfig {
                    room_width_m: Some(8.0),
                    room_front_m: Some(12.0),
                    room_rear_m: Some(6.0),
                    ..Default::default()
                },
                Some(4.0),
            ),
            (
                "ratios and scale",
                RenderConfig {
                    room_ratio: Some("2,3,1".into()),
                    room_ratio_rear: Some(1.5),
                    room_scale_m: Some(4.0),
                    ..Default::default()
                },
                Some(4.0),
            ),
            (
                "ratios alone",
                RenderConfig {
                    room_ratio: Some("2,3,1".into()),
                    room_ratio_rear: Some(1.5),
                    ..Default::default()
                },
                None,
            ),
        ]
    }

    fn handle(control: &Arc<RendererControl>, addr: &str, args: &[&str]) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let msg = OscMessage {
            addr: addr.to_string(),
            args: args
                .iter()
                .map(|a| OscType::String(a.to_string()))
                .collect(),
        };
        assert!(handle_profile_message(
            &msg,
            control,
            None,
            &socket,
            &clients,
            &Arc::new(GaintableCache::new()),
        ));
    }

    /// Read the file into the running engine the way `op` does.
    fn apply(op: &str, control: &Arc<RendererControl>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let cache = Arc::new(GaintableCache::new());
        match op {
            "switch" => handle(control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]),
            "save and switch" => handle(
                control,
                osc_contract::CONTROL_PROFILE_SWITCH,
                &["b", "save"],
            ),
            "reload" => reload_config_in_place(control, None, &socket, &clients, &cache),
            "standby resume" => adopt_handoff_live_state(control, &socket, &clients, &cache),
            _ => unreachable!("{op}"),
        }
    }

    /// The file `op` reads: the section under test as profile "b" for a
    /// switch (from an active "a" on another room), as the active section for
    /// a reload or a resume.
    fn write_file(path: &Path, op: &str, section: RenderConfig) {
        let mut config = Config {
            active_profile: Some("a".into()),
            render: Some(RenderConfig {
                room_width_m: Some(3.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        if op.contains("switch") {
            config.create_profile("b").unwrap();
            config.profiles.insert("b".into(), section);
        } else {
            config.render = Some(section);
        }
        config.save(path).unwrap();
    }

    /// A section's room, stored in metres or in ratios next to its scale,
    /// plays at that scale on every layout the section can play on (its own,
    /// a file it links, none: the running one is kept) and through every path
    /// that reads it into the engine. The next Save writes the same room, and
    /// a start on the saved file plays it again. A room in ratios without a
    /// scale (a file from before the key) plays at the layout's own radius,
    /// as before. The Save, a profile created from the live state and the
    /// handoff sidecar each write the room played, in metres, except over a
    /// stand-in for a link that does not load, where a room without a scale
    /// is written in its ratios alone and the link plays at its own radius
    /// once it loads.
    #[test]
    fn a_stored_room_scale_is_played_and_saved_back_on_every_layout() {
        let mut embedded = SpeakerLayout::preset("5.1").unwrap();
        embedded.radius_m = 1.5;
        let mut linked = SpeakerLayout::preset("7.1").unwrap();
        linked.radius_m = 2.5;
        let running_radius = 1.0;
        let mut failed = Vec::new();
        let mut cells = 0;
        for op in ["switch", "save and switch", "reload", "standby resume"] {
            for (room, section, scale) in rooms() {
                for (source, own_radius) in [
                    ("embedded", embedded.radius_m),
                    ("link", linked.radius_m),
                    ("none", running_radius),
                    // A reload or a resume keeps the running layout in place
                    // of a link that does not load; a switch refuses it.
                    ("missing link", running_radius),
                ] {
                    if source == "missing link" && op.contains("switch") {
                        continue;
                    }
                    cells += 1;
                    let cell = format!("{op} × {room} × {source}");
                    let dir = TempDir::new("orender-profile-room-scale");
                    let path = dir.join("config.yaml");
                    let link = dir.join("link.yaml");
                    linked.save_to_file(&link).unwrap();
                    let mut section = section.clone();
                    match source {
                        "embedded" => section.current_layout = Some(embedded.clone()),
                        "link" => section.speaker_layout = Some(link.clone()),
                        "missing link" => section.speaker_layout = Some(dir.join("missing.yaml")),
                        _ => {}
                    }
                    write_file(&path, op, section.clone());

                    let control = fixture_control();
                    control.set_config_path(path.clone());
                    control.with_editable_layout(|layout| layout.radius_m = running_radius);
                    apply(op, &control);

                    let radius = scale.unwrap_or(own_radius);
                    // The running layout kept in place of a link that does
                    // not load stands in for it (mgth/Omniphony#1088).
                    let stand_in = control.layout_substitute().is_some();
                    if stand_in != (source == "missing link") {
                        failed.push(format!("{cell}: stand-in {stand_in}"));
                    }
                    let mut expected_section = section;
                    expected_section.normalize_room_meters();
                    let room_ratios = renderer::config_fields::room::resolve(&expected_section)
                        .expect("the room parses");
                    let expected = dimensions(
                        room_ratios.ratio,
                        room_ratios.rear,
                        room_ratios.lower,
                        radius,
                    );
                    let played = {
                        let live = control.live.read();
                        dimensions(
                            live.room_ratio,
                            live.room_ratio_rear,
                            live.room_ratio_lower,
                            control.editable_layout().radius_m,
                        )
                    };
                    if !close(played, expected) {
                        failed.push(format!("{cell}: plays {played:?}, expected {expected:?}"));
                        continue;
                    }
                    // Every write of the whole live state stores the room it
                    // plays: the Save, a profile created from it, the handoff
                    // sidecar a quit or a yield leaves (of an unsaved state:
                    // a clean one hands over only which profile ran); a start
                    // on what each wrote plays it again.
                    control.mark_dirty();
                    let sidecar = renderer::config::live_sidecar_path(&path);
                    runtime_control::persist::save_live_config_to_path(
                        &control, None, &path, &sidecar,
                    )
                    .expect("handoff");
                    let (handed_over, restored) = Config::load_or_default_with_live(&path);
                    assert!(restored, "{cell}");
                    handle(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);
                    let mut created = Config::load(&path)
                        .unwrap()
                        .profiles
                        .remove("c")
                        .expect("c");
                    created.normalize_room_meters();
                    runtime_control::persist::save_live_config(&control, None).expect("save");
                    let saved = Config::load(&path).unwrap().render.unwrap();
                    // The link comes back for the starts below.
                    linked.save_to_file(dir.join("missing.yaml")).unwrap();
                    for (what, written) in [
                        ("the Save", saved),
                        ("the created profile", created),
                        ("the handoff", handed_over.render.unwrap()),
                    ] {
                        // A stand-in over a room that stores no scale leaves
                        // none: the room in its ratios alone, and the link,
                        // once it loads, plays at its own radius, not the
                        // stand-in's.
                        if stand_in && scale.is_none() {
                            if written.room_scale().is_some() {
                                failed.push(format!("{cell}: {what} stores a room scale"));
                            }
                            let ratios = renderer::config_fields::room::resolve(&written)
                                .expect("the room parses");
                            let written_room =
                                dimensions(ratios.ratio, ratios.rear, ratios.lower, 1.0);
                            let section_room = dimensions(
                                room_ratios.ratio,
                                room_ratios.rear,
                                room_ratios.lower,
                                1.0,
                            );
                            if !close(written_room, section_room) {
                                failed.push(format!(
                                    "{cell}: {what} writes the room {written_room:?}, expected {section_room:?}"
                                ));
                            }
                            let back = crate::start_layout::start_layout(None, Some(&written))
                                .expect("the link loads")
                                .0
                                .radius_m;
                            if back != linked.radius_m {
                                failed.push(format!(
                                    "{cell}: a start on {what} plays the link at {back}, expected {}",
                                    linked.radius_m
                                ));
                            }
                            continue;
                        }
                        let metres = [
                            written.room_width_m,
                            written.room_front_m,
                            written.room_height_m,
                            written.room_rear_m,
                            written.room_lower_m,
                        ]
                        .map(|m| m.unwrap_or(f32::NAN));
                        if !close(metres, expected) {
                            failed.push(format!(
                                "{cell}: {what} writes {metres:?}, expected {expected:?}"
                            ));
                        }
                        if written.room_scale_m.is_some() {
                            failed.push(format!("{cell}: {what} keeps room_scale_m"));
                        }
                        let restarted = started_dimensions(&written);
                        if !close(restarted, expected) {
                            failed.push(format!(
                                "{cell}: a start on {what} plays {restarted:?}, expected {expected:?}"
                            ));
                        }
                    }
                }
            }
        }
        assert_eq!(cells, 42);
        assert!(failed.is_empty(), "\n{}", failed.join("\n"));
    }

    /// A section the engine cannot play (a room ratio that overflows or does
    /// not parse, next to a scale; a distance model it does not know) changes
    /// nothing on any path that reads a section into the running engine
    /// (a switch, a save-and-switch, a reload in place, a standby resume
    /// from the saved file or from a handed-over state), whichever layout the section plays on: the layout keeps its
    /// radius and speakers, the live room and options and the load status
    /// stay the outgoing ones, and the refusal reaches the clients. A switch
    /// is not committed (the file is left as it was); a reload keeps the
    /// profile list and a handoff left behind; a resume does not keep the
    /// refused state as the overlay a later start would read. Every path
    /// keeps the save flag: the engine still runs its own profile.
    #[test]
    fn a_section_the_engine_cannot_play_changes_nothing_on_any_path() {
        let unplayable = [
            (
                "overflowing ratio",
                RenderConfig {
                    room_ratio: Some("1,1e39,1".into()),
                    room_scale_m: Some(4.0),
                    ..Default::default()
                },
            ),
            (
                "ratio that does not parse",
                RenderConfig {
                    room_ratio: Some("1,abc,1".into()),
                    room_scale_m: Some(4.0),
                    ..Default::default()
                },
            ),
            (
                "unknown distance model",
                RenderConfig {
                    room_ratio: Some("2,3,1".into()),
                    room_scale_m: Some(4.0),
                    vbap_distance_model: Some("no such model".into()),
                    ..Default::default()
                },
            ),
        ];
        let ops = [
            "switch",
            "save and switch",
            "reload",
            "standby resume",
            "standby resume from a handed-over state",
        ];
        let mut embedded = SpeakerLayout::preset("5.1").unwrap();
        embedded.radius_m = 1.5;
        let mut linked = SpeakerLayout::preset("7.1").unwrap();
        linked.radius_m = 2.5;
        let failed = std::sync::Mutex::new(Vec::new());
        // One thread per path: each cell builds a renderer.
        std::thread::scope(|scope| {
            for op in ops {
                let (failed, unplayable, embedded, linked) =
                    (&failed, &unplayable, &embedded, &linked);
                scope.spawn(move || {
                    let mut found = Vec::new();
                    for (what, section) in unplayable {
                        for source in ["embedded", "link", "none"] {
                            for unsaved_before in [true, false] {
                                let cell =
                                    format!("{op} × {what} × {source} × unsaved {unsaved_before}");
                                let dir = TempDir::new("orender-profile-unplayable");
                                let path = dir.join("config.yaml");
                                let sidecar = renderer::config::live_sidecar_path(&path);
                                let link = dir.join("link.yaml");
                                linked.save_to_file(&link).unwrap();
                                let mut section = section.clone();
                                match source {
                                    "embedded" => section.current_layout = Some(embedded.clone()),
                                    "link" => section.speaker_layout = Some(link.clone()),
                                    _ => {}
                                }
                                if op == "standby resume from a handed-over state" {
                                    write_file(&path, "reload", RenderConfig::default());
                                    Config {
                                        render: Some(section),
                                        ..Default::default()
                                    }
                                    .save(&sidecar)
                                    .unwrap();
                                } else {
                                    write_file(&path, op, section);
                                }
                                if op == "reload" {
                                    // A handoff another host left behind.
                                    Config::default().save(&sidecar).unwrap();
                                }
                                let before = std::fs::read_to_string(&path).unwrap();

                                let control = fixture_control();
                                control.set_config_path(path.clone());
                                control.with_editable_layout(|layout| layout.radius_m = 1.0);
                                {
                                    let mut live = control.live.write();
                                    live.room_ratio = [1.5, 2.5, 1.25];
                                    live.options.surround_placement =
                                        renderer::live_params::SurroundPlacement::Back;
                                }
                                if unsaved_before {
                                    control.mark_dirty();
                                } else {
                                    control.mark_clean();
                                }
                                let state = |control: &Arc<RendererControl>| {
                                    let layout = control.editable_layout();
                                    let live = control.live.read();
                                    format!(
                                        "radius {} speakers {:?} room {:?} {} {} placement {:?} \
                                 status {:?} profiles {:?}",
                                        layout.radius_m,
                                        layout.speaker_names(),
                                        live.room_ratio,
                                        live.room_ratio_rear,
                                        live.room_ratio_lower,
                                        live.options.surround_placement,
                                        control.config_status(),
                                        control.profiles_info(),
                                    )
                                };
                                let unsaved = |control: &Arc<RendererControl>| {
                                    control
                                        .config_dirty
                                        .load(std::sync::atomic::Ordering::Relaxed)
                                };
                                let running = state(&control);

                                let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                                let clients =
                                    Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
                                let client = UdpSocket::bind("127.0.0.1:0").unwrap();
                                clients.insert_permanent(&crate::osc::peer::Peer::Udp(
                                    client.local_addr().unwrap(),
                                ));
                                let cache = Arc::new(GaintableCache::new());
                                let message = |args: &[&str]| OscMessage {
                                    addr: osc_contract::CONTROL_PROFILE_SWITCH.to_string(),
                                    args: args
                                        .iter()
                                        .map(|a| OscType::String(a.to_string()))
                                        .collect(),
                                };
                                match op {
                                    "switch" | "save and switch" => {
                                        let args: &[&str] = if op == "switch" {
                                            &["b"]
                                        } else {
                                            &["b", "save"]
                                        };
                                        handle_profile_message(
                                            &message(args),
                                            &control,
                                            None,
                                            &socket,
                                            &clients,
                                            &cache,
                                        );
                                    }
                                    "reload" => reload_config_in_place(
                                        &control, None, &socket, &clients, &cache,
                                    ),
                                    _ => adopt_handoff_live_state(
                                        &control, &socket, &clients, &cache,
                                    ),
                                }
                                let errors = super::tests::save_errors(&client);

                                let after = state(&control);
                                if after != running {
                                    found.push(format!("{cell}: runs {after}, was {running}"));
                                }
                                let expected_unsaved = unsaved_before;
                                if unsaved(&control) != expected_unsaved {
                                    found.push(format!(
                                        "{cell}: unsaved {}, expected {expected_unsaved}",
                                        unsaved(&control)
                                    ));
                                }
                                if !errors.iter().any(|e| !e.is_empty()) {
                                    found.push(format!("{cell}: no refusal reported ({errors:?})"));
                                }
                                if op.contains("switch")
                                    && std::fs::read_to_string(&path).unwrap() != before
                                {
                                    found.push(format!("{cell}: the file changed"));
                                }
                                if op == "reload" && !sidecar.exists() {
                                    found.push(format!("{cell}: the handoff left behind is gone"));
                                }
                                if op.starts_with("standby resume") {
                                    let (_, restored) = Config::load_or_default_with_live(&path);
                                    if restored {
                                        found.push(format!("{cell}: the refused state is kept"));
                                    }
                                }
                                renderer::config::clear_live_overlay_cache(&path);
                            }
                        }
                    }
                    failed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend(found);
                });
            }
        });
        let failed = failed.into_inner().unwrap();
        assert!(failed.is_empty(), "\n{}", failed.join("\n"));
    }

    /// A section whose room is stored in metres plays them, whatever ratio
    /// keys sit next to them (the metres win as the section is read): stale,
    /// even malformed, ratio keys refuse no path that reads it into the
    /// engine (a switch, a reload, a standby resume from the file or from a
    /// handed-over state).
    #[test]
    fn stale_ratio_keys_next_to_metres_refuse_nothing() {
        let section = RenderConfig {
            room_width_m: Some(8.0),
            room_ratio: Some("1,abc,1".into()),
            ..Default::default()
        };
        for op in [
            "switch",
            "reload",
            "standby resume",
            "standby resume from a handed-over state",
        ] {
            let dir = TempDir::new("orender-profile-stale-ratio");
            let path = dir.join("config.yaml");
            if op == "standby resume from a handed-over state" {
                write_file(&path, "reload", RenderConfig::default());
                Config {
                    render: Some(section.clone()),
                    ..Default::default()
                }
                .save(&renderer::config::live_sidecar_path(&path))
                .unwrap();
            } else {
                write_file(&path, op, section.clone());
            }
            let control = fixture_control();
            control.set_config_path(path.clone());
            match op {
                "switch" => {
                    handle(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
                    assert_eq!(Config::load(&path).unwrap().active_profile_name(), "b");
                }
                _ => apply(
                    if op == "reload" {
                        "reload"
                    } else {
                        "standby resume"
                    },
                    &control,
                ),
            }
            assert_eq!(control.editable_layout().radius_m, 4.0, "{op}");
            assert_eq!(control.live.read().room_ratio[0], 1.0, "{op}");
            renderer::config::clear_live_overlay_cache(&path);
        }
    }
}

#[cfg(test)]
mod running_profile_tests {
    //! The file can name another active profile than the one the engine
    //! runs: a reload in place or a standby resume that refused the file's
    //! keeps the running one. Every write of the live state then goes into
    //! the running profile, and the file's active profile is left as the
    //! user wrote it.

    use super::*;
    use renderer::config::{Config, RenderConfig};
    use renderer::speaker_layout::SpeakerLayout;
    use renderer::test_support::{TempDir, fixture_control};
    use std::path::Path;
    use std::time::Duration;

    fn handle(control: &Arc<RendererControl>, addr: &str, args: &[&str]) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let msg = OscMessage {
            addr: addr.to_string(),
            args: args
                .iter()
                .map(|a| OscType::String(a.to_string()))
                .collect(),
        };
        assert!(handle_profile_message(
            &msg,
            control,
            None,
            &socket,
            &clients,
            &Arc::new(GaintableCache::new()),
        ));
    }

    fn reload(control: &Arc<RendererControl>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        reload_config_in_place(
            control,
            None,
            &socket,
            &clients,
            &Arc::new(GaintableCache::new()),
        );
    }

    fn resume(control: &Arc<RendererControl>) {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        adopt_handoff_live_state(control, &socket, &clients, &Arc::new(GaintableCache::new()));
    }

    /// A section that plays on `preset`, in a room of `width` metres.
    fn section(preset: &str, width: f32) -> RenderConfig {
        RenderConfig {
            current_layout: Some(SpeakerLayout::preset(preset).unwrap()),
            room_width_m: Some(width),
            ..Default::default()
        }
    }

    /// Profile `name`'s section as the file holds it.
    fn stored(path: &Path, name: &str) -> String {
        let config = Config::load(path).unwrap();
        let section = if config.active_profile_name() == name {
            config.render.clone()
        } else {
            config.profiles.get(name).cloned()
        };
        serde_yaml_ng::to_string(&section).unwrap()
    }

    /// The gain of profile `name`'s first speaker, as the file holds it.
    fn first_gain_db(path: &Path, name: &str) -> Option<f32> {
        let config = Config::load(path).unwrap();
        let section = if config.active_profile_name() == name {
            config.render
        } else {
            config.profiles.get(name).cloned()
        };
        Some(section?.current_layout?.speakers.first()?.gain_db)
    }

    /// The edit the running profile carries and only it may receive.
    const EDITED_GAIN_DB: f32 = -6.0;

    /// A file on profiles "a" (5.1), "b" and "c" (7.1); the engine runs "a"
    /// with an unsaved speaker gain, and the file then names "b" active with
    /// `break_b` done to its section, which `refusal` refuses.
    fn running_a_while_the_file_names_b(
        dir: &TempDir,
        refusal: &str,
        break_b: &str,
    ) -> (std::path::PathBuf, Arc<RendererControl>, String) {
        let path = dir.join("config.yaml");
        let mut config = Config {
            active_profile: Some("a".into()),
            render: Some(section("5.1", 4.0)),
            ..Default::default()
        };
        for name in ["b", "c"] {
            config.create_profile(name).unwrap();
            config.profiles.insert(name.into(), section("7.1", 6.0));
        }
        config.save(&path).unwrap();
        let control = fixture_control();
        control.set_config_path(path.clone());
        reload(&control);
        assert_eq!(control.profiles_info().active, "a");
        control.live.write().speakers.entry(0).or_default().gain = 0.5;
        control.mark_dirty();

        // The user edits the file: "b" active, its section broken.
        let mut edited = Config::load(&path).unwrap();
        edited.switch_profile("b").unwrap();
        let b = edited.render.as_mut().unwrap();
        match break_b {
            "overflowing ratio" => {
                b.room_width_m = None;
                b.room_ratio = Some("1,1e39,1".into());
                b.room_scale_m = Some(4.0);
            }
            "unknown distance model" => {
                b.vbap_distance_model = Some("no such model".into());
            }
            _ => unreachable!("{break_b}"),
        }
        edited.save(&path).unwrap();
        let b_before = stored(&path, "b");

        match refusal {
            "reload" => reload(&control),
            "standby resume" => resume(&control),
            _ => unreachable!("{refusal}"),
        }
        assert_eq!(
            control.profiles_info().active,
            "a",
            "{refusal} × {break_b}: refused"
        );
        (path, control, b_before)
    }

    /// After a refused reload or standby resume, each write of the live
    /// state (the Save, a save-and-switch, a targeted write, the handoff a
    /// quit or a yield leaves and a save by the host that takes it over,
    /// a profile created from the live state, a rename of the running
    /// profile followed by a Save, a delete of the running profile) leaves
    /// the file's "b" as the user wrote it, and its active profile too
    /// unless the write switches; the Saves store the edit into "a". A
    /// switch to the file's active profile, once fixed, is a real one.
    #[test]
    fn a_write_after_a_refused_file_goes_into_the_running_profile() {
        let steps = [
            "save",
            "save and switch",
            "targeted write",
            "handoff then resume and save",
            "handoff then start and save",
            "create",
            "rename then save",
            "delete the running profile",
            "switch to the fixed file profile",
        ];
        let failed = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for step in steps {
                let failed = &failed;
                scope.spawn(move || {
                    let mut found = Vec::new();
                    for refusal in ["reload", "standby resume"] {
                        for break_b in ["overflowing ratio", "unknown distance model"] {
                            let cell = format!("{refusal} × {break_b} × {step}");
                            let dir = TempDir::new("orender-running-profile");
                            let (path, control, b_before) =
                                running_a_while_the_file_names_b(&dir, refusal, break_b);
                            let sidecar = renderer::config::live_sidecar_path(&path);
                            let mut saved_into = Some("a");
                            let mut active_after = "b";
                            match step {
                                "save" => {
                                    runtime_control::persist::save_live_config(&control, None)
                                        .expect("save");
                                }
                                "save and switch" => {
                                    handle(
                                        &control,
                                        osc_contract::CONTROL_PROFILE_SWITCH,
                                        &["c", "save"],
                                    );
                                    active_after = "c";
                                    if control.profiles_info().active != "c" {
                                        found.push(format!(
                                            "{cell}: runs {:?}",
                                            control.profiles_info()
                                        ));
                                    }
                                }
                                "targeted write" => {
                                    saved_into = None;
                                    control.set_meter_rate_hz(7.0);
                                    runtime_control::persist::persist_ops(
                                        &control,
                                        &[runtime_control::persist::PersistOp::METER_RATE],
                                    );
                                    let config = Config::load(&path).unwrap();
                                    let a_rate =
                                        config.profiles.get("a").and_then(|a| a.meter_rate);
                                    if a_rate != Some(7.0) {
                                        found.push(format!("{cell}: \"a\" meter rate {a_rate:?}"));
                                    }
                                }
                                "handoff then resume and save" | "handoff then start and save" => {
                                    runtime_control::persist::save_live_config_to_path(
                                        &control, None, &path, &sidecar,
                                    )
                                    .expect("handoff");
                                    let next = fixture_control();
                                    next.set_config_path(path.clone());
                                    if step == "handoff then resume and save" {
                                        resume(&next);
                                    } else {
                                        let (handed_over, restored) =
                                            Config::load_or_default_with_live(&path);
                                        assert!(restored, "{cell}");
                                        crate::renderer_build::seed_host_state(
                                            &next,
                                            &crate::renderer_build::HostStateSeed {
                                                config_path: Some(&path),
                                                config: Some(&handed_over),
                                                live_restored: restored,
                                                requested_bridge_paths: &[],
                                                cadence_defaults_hz: (30.0, 1.0),
                                            },
                                        );
                                        if let Some(layout) =
                                            handed_over.render.and_then(|r| r.current_layout)
                                        {
                                            next.with_editable_layout(|l| *l = layout.clone());
                                            next.live.write().speakers =
                                                renderer::live_params::speaker_live_from_layout(
                                                    &layout,
                                                );
                                        }
                                    }
                                    if next.profiles_info().active != "a" {
                                        found.push(format!(
                                            "{cell}: the next host runs {:?}",
                                            next.profiles_info()
                                        ));
                                    }
                                    runtime_control::persist::save_live_config(&next, None)
                                        .expect("save");
                                    renderer::config::clear_live_overlay_cache(&path);
                                }
                                "create" => {
                                    saved_into = Some("d");
                                    handle(&control, osc_contract::CONTROL_PROFILE_CREATE, &["d"]);
                                }
                                "rename then save" => {
                                    saved_into = Some("a2");
                                    handle(
                                        &control,
                                        osc_contract::CONTROL_PROFILE_RENAME,
                                        &["a", "a2"],
                                    );
                                    if control.profiles_info().active != "a2" {
                                        found.push(format!(
                                            "{cell}: runs {:?}",
                                            control.profiles_info()
                                        ));
                                    }
                                    runtime_control::persist::save_live_config(&control, None)
                                        .expect("save");
                                }
                                "delete the running profile" => {
                                    saved_into = None;
                                    handle(&control, osc_contract::CONTROL_PROFILE_DELETE, &["a"]);
                                    if !Config::load(&path).unwrap().has_profile("a") {
                                        found.push(format!("{cell}: the running profile is gone"));
                                    }
                                }
                                "switch to the fixed file profile" => {
                                    saved_into = None;
                                    let mut fixed = Config::load(&path).unwrap();
                                    fixed.render = Some(section("7.1", 6.0));
                                    fixed.save(&path).unwrap();
                                    handle(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
                                    if control.profiles_info().active != "b"
                                        || control.editable_layout().speakers.len() != 8
                                    {
                                        found.push(format!(
                                            "{cell}: runs {:?} on {} speakers",
                                            control.profiles_info(),
                                            control.editable_layout().speakers.len()
                                        ));
                                    }
                                }
                                _ => unreachable!("{step}"),
                            }
                            let config = Config::load(&path).unwrap();
                            if step != "switch to the fixed file profile"
                                && stored(&path, "b") != b_before
                            {
                                found.push(format!("{cell}: \"b\" changed"));
                            }
                            if config.active_profile_name() != active_after {
                                found.push(format!(
                                    "{cell}: the file names {:?} active",
                                    config.active_profile_name()
                                ));
                            }
                            if let Some(name) = saved_into
                                && first_gain_db(&path, name) != Some(EDITED_GAIN_DB)
                            {
                                found.push(format!(
                                    "{cell}: {name:?} holds {:?}",
                                    first_gain_db(&path, name)
                                ));
                            }
                            renderer::config::clear_live_overlay_cache(&path);
                        }
                    }
                    failed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .extend(found);
                });
            }
        });
        let failed = failed.into_inner().unwrap();
        assert!(failed.is_empty(), "\n{}", failed.join("\n"));
    }

    /// The running profile gone from the file too (the user removed it while
    /// making another active): a targeted write leaves the file alone, and a
    /// Save makes the running profile again from the live state, the file's
    /// active profile and its section left as they are.
    #[test]
    fn a_running_profile_the_file_dropped_comes_back_only_from_a_save() {
        for refusal in ["reload", "standby resume"] {
            let dir = TempDir::new("orender-running-profile-dropped");
            let (path, control, b_before) =
                running_a_while_the_file_names_b(&dir, refusal, "overflowing ratio");
            let mut dropped = Config::load(&path).unwrap();
            dropped.delete_profile("a").unwrap();
            dropped.save(&path).unwrap();
            let before = std::fs::read_to_string(&path).unwrap();

            control.set_meter_rate_hz(7.0);
            runtime_control::persist::persist_ops(
                &control,
                &[runtime_control::persist::PersistOp::METER_RATE],
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "{refusal}");

            runtime_control::persist::save_live_config(&control, None).expect("save");
            let config = Config::load(&path).unwrap();
            assert_eq!(config.active_profile_name(), "b", "{refusal}");
            assert_eq!(stored(&path, "b"), b_before, "{refusal}");
            assert_eq!(first_gain_db(&path, "a"), Some(EDITED_GAIN_DB), "{refusal}");
        }
    }
}
