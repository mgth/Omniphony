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
use renderer::live_params::RendererControl;
use rosc::{OscMessage, OscType};
use runtime_control::HostControlHandler;
use runtime_control::osc_contract;

use super::client_registry::OscClientRegistry;
use super::export::broadcast_live_state;
use super::gaintable::GaintableCache;
use super::recompute::trigger_layout_recompute;
use super::transport::{broadcast_int, broadcast_string};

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
    // Before anything can refuse the operation: what runs is saved only
    // while it is durably on disk.
    if let Some(path) = control.config_path() {
        mark_unsaved_unless_on_disk(control, &path, socket, clients);
    }

    let Some(OscType::String(name)) = msg.args.first() else {
        log::warn!("OSC {addr}: missing profile name");
        return true;
    };
    let name = name.trim().to_string();
    let Some(path) = control.config_path() else {
        log::warn!("OSC {addr}: no config path available");
        return true;
    };

    // A file that fails to parse is refused outright: every operation below
    // ends in a write, which would replace it with defaults.
    let refuse = |e: anyhow::Error| {
        let message = format!("profile operation '{name}' refused: {e}");
        log::warn!("OSC {addr}: {message}");
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
        broadcast_profiles_state(control, socket, clients);
    };
    let mut config = match renderer::config::Config::load_for_update(&path) {
        Ok(config) => config,
        Err(e) => {
            refuse(e);
            return true;
        }
    };

    // The profile this engine runs, which the operations below are about:
    // the file may have another one active (a handoff restored over a file
    // switched meanwhile), and that one is the file's business.
    let running = control
        .running_profile()
        .unwrap_or_else(|| config.active_profile_name().to_string());
    // A file gone since it was loaded is made as the running profile's, as
    // a live write makes it, not as a `default` profile beside it; what
    // runs is not in it then, and stays unsaved.
    let file_was_missing = !path.exists();
    runtime_control::persist::own_a_missing_file(&mut config, &path, Some(&running));
    // The running profile may live in a handoff only, the file having no
    // section for it: there is nothing of it there to rename.
    let file_has_running = config.profile_names().contains(&running);

    // The target's layout as the preflight read it, which the switch then
    // stages: the file it names is not read a second time.
    let mut switched_layout = None;
    if is_switch {
        // Switching to the profile already running must be a true no-op: the
        // full switch path would wipe runtime speaker gains/mutes and force a
        // gratuitous rebuild. Re-broadcast so an optimistic client resyncs.
        // The profile the file has active is a target like any other while
        // another one runs.
        if name == running {
            broadcast_profiles_state(control, socket, clients);
            return true;
        }
        // Preflight the target BEFORE committing anything (the Save of a
        // save-and-switch included): a profile the file does not have, one
        // whose layout file went missing, or whose render options a re-seed
        // refuses, must fail the switch outright, not half-apply its params
        // while publishing its name and reporting success. Checked as the
        // switch installs it: its room in metres already derived into its
        // layout and ratios.
        let target = {
            let mut switched = config.clone();
            switched.switch_profile(&name).map(|()| switched)
        };
        if let Err(e) = target
            .and_then(|switched| {
                preflight_profile(
                    switched.render.as_ref(),
                    control,
                    crate::layout_choice::LayoutChoice::Switch,
                )
            })
            .map(|layout| switched_layout = Some(layout))
        {
            let message = format!("profile switch '{name}' refused: {e}");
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
            let message = format!("profile switch '{name}' not done: save failed: {e}");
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
        config = match renderer::config::Config::load_for_update(&path) {
            Ok(config) => config,
            Err(e) => {
                refuse(e);
                return true;
            }
        };
    }
    // The running profile exists to every client, also where the file does
    // not have it (yet): a second one under its name would be overwritten by
    // its next Save. Refused before the create writes anything, its filter
    // files included.
    if addr == osc_contract::CONTROL_PROFILE_CREATE && name == running {
        log::warn!("OSC {addr} '{name}': profile '{name}' already exists");
        broadcast_profiles_state(control, socket, clients);
        return true;
    }
    let created_from_live = if addr == osc_contract::CONTROL_PROFILE_CREATE {
        let mut live = config.clone();
        // Over the running profile's section, not the file's active one.
        live.seat_profile(&running);
        // Without the host amend, as a switch-in re-seeds: host-owned fields
        // (output device, live input, resampling, latency) only take effect
        // at engine start, so the new profile keeps the file's. The sensor
        // frames are the ones the listener hears, not the file's.
        runtime_control::persist::store_live_copy_into_config(control, &mut live);
        let mut render = live.render.unwrap_or_default();
        // A copy of what plays, tracking source included: the active
        // profile may keep a stored source this build does not know, the
        // new one says the source in use.
        if let Some(ht) = render
            .binaural
            .as_mut()
            .and_then(|b| b.head_tracking.as_mut())
        {
            ht.settle_live_source();
        }
        // What the user hears includes the measured filters no Save has
        // written yet: the new profile gets files of its own, and the
        // active profile keeps them unsaved.
        if let Err(e) =
            runtime_control::persist::store_inline_filters_into(control, &path, &name, &mut render)
        {
            refuse(e);
            return true;
        }
        Some(render)
    } else {
        None
    };

    let rename_to = match msg.args.get(1) {
        Some(OscType::String(new)) => Some(new.clone()),
        _ => None,
    };
    // `in_file`: applied to the file, not to the handoff overlay.
    let operation = |config: &mut renderer::config::Config, in_file: bool| -> anyhow::Result<()> {
        if is_switch {
            config.switch_profile(&name)
        } else if let Some(render) = &created_from_live {
            config.create_profile(&name)?;
            config.profiles.insert(name.clone(), render.clone());
            Ok(())
        } else if addr == osc_contract::CONTROL_PROFILE_DELETE {
            // The running profile is the active one to every client, even
            // where the file has another active: its Save would bring it
            // back.
            if name == running {
                anyhow::bail!("cannot delete the active profile '{name}'");
            }
            config.delete_profile(&name)
        } else {
            match &rename_to {
                Some(new) if new.trim() == running && name != running => {
                    anyhow::bail!("profile '{}' already exists", new.trim())
                }
                // Nothing of the running profile to rename in a file without
                // it, only names the new one must not take.
                Some(new) if in_file && name == running && !file_has_running => {
                    let new = new.trim();
                    if new.is_empty() {
                        anyhow::bail!("profile name is empty");
                    }
                    if config.profile_names().iter().any(|n| n == new) {
                        anyhow::bail!("profile '{new}' already exists");
                    }
                    Ok(())
                }
                Some(new) => config.rename_profile(&name, new),
                None => anyhow::bail!("rename needs [old, new]"),
            }
        }
    };
    let before = renderer::config::yaml_of(&config);
    if let Err(e) = operation(&mut config, true) {
        log::warn!("OSC {addr} '{name}': {e}");
        broadcast_profiles_state(control, socket, clients);
        return true;
    }

    // A switch replaces the live state with the file's, so a pending handoff
    // overlay (the outgoing profile's unsaved edits) goes with it. The others
    // leave those edits pending: the overlay gets the same bookkeeping, or a
    // handoff would bring the old profile list back.
    // A file the operation leaves as it was is not rewritten.
    let written = if is_switch {
        runtime_control::persist::commit_config(&path, &config)
    } else {
        let unchanged =
            renderer::config::yaml_unchanged(&before, &renderer::config::yaml_of(&config));
        (if unchanged {
            Ok(())
        } else {
            config.save(&path)
        })
        .map(|()| {
            renderer::config::amend_live_overlay(&path, |overlay| {
                if let Err(e) = operation(overlay, false) {
                    log::warn!("OSC {addr} '{name}': not applied to the handoff overlay: {e}");
                }
            });
        })
    };
    if let Err(e) = written {
        let message = format!("profile operation failed to save config: {e}");
        log::error!("OSC {addr} '{name}': {message}");
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
        return true;
    }

    // What runs after the operation: the target of a switch, the running
    // profile under its new name, or the same one. Not the file's active
    // profile, which a create, a rename or a delete leaves where it was.
    let running = if is_switch {
        name.clone()
    } else if addr == osc_contract::CONTROL_PROFILE_RENAME && name == running {
        rename_to
            .as_deref()
            .map_or(running, |new| new.trim().to_string())
    } else {
        running
    };
    control.set_profiles_info(config.profiles_info_running(&running));

    // Checked again after the operation: a file this operation made holds
    // none of what runs, and a rename of the running profile the file did
    // not have leaves it under no entry. A switch runs the target as its
    // file says.
    let running_on_disk = config.profile_names().contains(&running);
    if !is_switch && (file_was_missing || !running_on_disk) {
        control.mark_dirty();
        broadcast_int(socket, clients, osc_contract::STATE_CONFIG_SAVED, 0);
    }
    if is_switch {
        // Preflighted above: a failure here is unexpected.
        if let Err(e) = apply_switched_profile(
            &config,
            switched_layout,
            control,
            socket,
            clients,
            gaintable_cache,
        ) {
            log::error!("OSC {addr} '{name}': {e}");
        }
        // The live state is now the switched-in profile, as its file says.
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
    log::info!("OSC {addr}: '{name}' done (running profile '{running}')");
    true
}

/// Mark the running state unsaved (`saved 0`, handed over at shutdown)
/// unless the running profile is durably on disk: the file at `path`
/// exists, parses, and has an entry for it (named active, with or without
/// a `render`, or in `profiles`). A file gone, one that fails to parse or
/// cannot be read, and one holding only other profiles all keep nothing of
/// what runs. A file a newer build wrote is read like any other: it may
/// hold the running profile, which this build only cannot write.
fn mark_unsaved_unless_on_disk(
    control: &RendererControl,
    path: &std::path::Path,
    socket: &UdpSocket,
    clients: &OscClientRegistry,
) {
    let on_disk = path.exists()
        && renderer::config::Config::load(path).is_ok_and(|config| {
            let running = control
                .running_profile()
                .unwrap_or_else(|| config.active_profile_name().to_string());
            config.profile_names().contains(&running)
        });
    if !on_disk {
        control.mark_dirty();
        broadcast_int(socket, clients, osc_contract::STATE_CONFIG_SAVED, 0);
    }
}

/// Everything about a profile's section installing it can fail on, checked
/// before anything is committed: its layout, chosen as `choice` says
/// ([`crate::layout_choice::resolve_layout`]: the target's own on a switch,
/// the host's explicit one first on a reload or a resume, as at a start),
/// and the render options a live re-seed refuses. A profile without a
/// section is the defaults.
fn preflight_profile(
    render: Option<&renderer::config::RenderConfig>,
    control: &RendererControl,
    choice: crate::layout_choice::LayoutChoice,
) -> anyhow::Result<renderer::speaker_layout::SpeakerLayout> {
    let defaults;
    let render = match render {
        Some(render) => render,
        None => {
            defaults = renderer::config::RenderConfig::default();
            &defaults
        }
    };
    crate::renderer_build::check_render_config(render)?;
    crate::layout_choice::resolve_layout(
        Some(render),
        control.host_layout().as_ref(),
        choice,
        false,
    )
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
    let Some(path) = control.config_path.lock().as_ref().cloned() else {
        return;
    };
    let (config, restored) = renderer::config::Config::load_or_default_with_live(&path);
    // The adopted state may be another instance's parse-error fallback, or
    // the file this instance once failed to parse may since load: the status
    // the Save refusal keys on follows the state, as at boot.
    let status = renderer::config::live_load_status(&path, &config, restored);
    // A state the engine cannot run is not adopted, nor named: the state
    // from before the standby plays on.
    if let Err(e) = apply_switched_profile(&config, None, control, socket, clients, gaintable_cache)
    {
        log::error!("standby resume: the handed-over state is not adopted: {e}");
        // Nor kept as the state a later engine of this process starts from.
        renderer::config::clear_live_overlay_cache(&path);
        return;
    }
    // The adopted state's profile is the one that runs from here on: the
    // departing host may have switched, and every later write follows it.
    // The profiles there are to switch to are the file's, as saved.
    control.set_profiles_info(renderer::config::running_profiles_info(
        &path,
        config.active_profile_name(),
    ));
    // As at a start: the saved profile's frames for the sensors the adopted
    // state does not name.
    crate::renderer_build::seed_saved_frames(
        control,
        &path,
        config.active_profile_name(),
        config.render.as_ref(),
    );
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
    // A file the engine cannot run is refused before anything changes: the
    // live state, its unsaved edits and their handoff stay.
    if let Err(e) = apply_switched_profile(&config, None, control, socket, clients, gaintable_cache)
    {
        let message = format!("reload refused: {e}");
        log::warn!("OSC reload_config: {message}");
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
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
        "OSC reload_config: reloaded {} in place (active profile '{}')",
        path.display(),
        config.active_profile_name()
    );
}

/// Apply the freshly switched-in `render:` section to the running engine:
/// stage the profile's layout, re-seed the live params through the shared
/// construction seeds, and kick the background topology rebuild. Audio keeps
/// playing on the previous topology until the rebuilt one is published; a
/// rebuild failure surfaces through the standard recompute_error broadcast.
///
/// Checked first ([`preflight_profile`]): a section the engine cannot run
/// changes nothing and is the error. `layout`: the one a switch's preflight
/// already resolved for it; `None` for a reload or a resume, which resolve
/// it as a start does (the host's explicit layout first).
fn apply_switched_profile(
    config: &renderer::config::Config,
    layout: Option<renderer::speaker_layout::SpeakerLayout>,
    control: &Arc<RendererControl>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) -> anyhow::Result<()> {
    // A profile named without a `render` (the file's active one, a `{}`
    // file) runs on the defaults, whether switched to, reloaded or adopted,
    // and on the layout an engine starts it on: what plays then is that
    // profile, not the state of the one left (its layout, its speakers'
    // unsaved edits included).
    let layout = match layout {
        Some(layout) => layout,
        None => preflight_profile(
            config.render.as_ref(),
            control,
            crate::layout_choice::LayoutChoice::Start,
        )?,
    };
    let defaults;
    let render = match config.render.as_ref() {
        Some(render) => render,
        None => {
            defaults = renderer::config::RenderConfig::default();
            &defaults
        }
    };
    // Before anything changes: what the switch carried over (the input
    // plumbing, the room in metres) is checked too.
    crate::renderer_build::check_render_config(render)?;

    // Per-speaker live params follow the layout: re-seed the delays the same
    // way construction does (shared helper), dropping the previous profile's
    // runtime gains/mutes and unsaved inline filters (they belong to the
    // speakers we just left).
    {
        let mut live = control.live.write();
        live.speakers = renderer::live_params::speaker_live_from_layout(&layout);
        live.output_filters = renderer::output_correction::OutputFilters::from_layout(&layout);
        live.inline_filters = Default::default();
    }
    control.with_editable_layout(|l| *l = layout);

    crate::renderer_build::apply_render_config_live(control, render)?;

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
    use renderer::test_support::fixture_control;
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
        let dir =
            std::env::temp_dir().join(format!("orender-reload-in-place-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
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

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Reload discards unsaved edits, the inline correction filters a
    /// measurement client set included: the speakers play the files the
    /// saved layout names again.
    #[test]
    fn reload_drops_unsaved_inline_filters_for_the_saved_files() {
        use renderer::output_correction::{FilterSamples, FilterSource};
        let dir =
            std::env::temp_dir().join(format!("orender-reload-inline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Codex's standby sequence: this instance loaded the file and went to
    /// standby; the file broke, the incoming instance ran on the defaults,
    /// the file was fixed, and that instance handed its fallback over. On
    /// resume the adopted state is still the fallback, so the Save must be
    /// refused although this instance loaded the file and it parses again.
    /// Adopting a state that is not a fallback lifts an old parse_error.
    #[test]
    fn a_standby_resume_adopts_the_parse_error_status_of_the_handed_over_state() {
        let dir =
            std::env::temp_dir().join(format!("orender-standby-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A standby resume adopting a handoff on another sensor keeps the saved
    /// profile's frames for the sensor the file names, as a start does.
    #[test]
    fn a_standby_resume_keeps_the_saved_sensors_frames() {
        use renderer::binaural::{HeadPose, HeadTrackingSource};
        let dir =
            std::env::temp_dir().join(format!("orender-resume-frames-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        let tracked = |yaml: &str| -> Config {
            let mut config = config_with_layout("7.1.4");
            config.render.as_mut().unwrap().binaural = Some(serde_yaml_ng::from_str(yaml).unwrap());
            config
        };
        tracked("head_tracking:\n  osc_address: /first\n  axes_quat: [0.5, 0.5, 0.5, 0.5]\n")
            .save(&path)
            .unwrap();
        tracked("head_tracking:\n  osc_address: /second\n")
            .save_without_backup(&renderer::config::live_sidecar_path(&path))
            .unwrap();

        let control = fixture_control();
        control.set_config_path(path.clone());
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        let gaintable_cache = Arc::new(GaintableCache::new());
        adopt_handoff_live_state(&control, &socket, &clients, &gaintable_cache);

        let frame = |address: &str| {
            control.live.write().binaural.tracking.address = Some(address.into());
            control
                .live
                .read()
                .binaural
                .tracking
                .frame_of(HeadTrackingSource::Osc)
        };
        assert_eq!(frame("/second").axes, HeadPose::identity());
        assert_eq!(frame("/first").axes, HeadPose::from_quat_array([0.5; 4]));

        renderer::config::discard_live_sidecar(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A config holding two profiles, "a" (active) and "b", both 7.1.4 with
    /// every option at its default, and a control running "a" with one
    /// unsaved edit: surround placement set to `back`.
    fn two_profiles_with_an_unsaved_edit(tag: &str) -> (std::path::PathBuf, Arc<RendererControl>) {
        let dir =
            std::env::temp_dir().join(format!("orender-profile-ops-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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
        (path, control)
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
    fn save_errors(client: &UdpSocket) -> Vec<String> {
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

    /// Every profile operation ends in a write, so on a file that fails to
    /// parse each one is refused and the file left byte-identical.
    #[test]
    fn profile_operations_leave_a_file_that_fails_to_parse_untouched() {
        let (path, control) = two_profiles_with_an_unsaved_edit("parse-error");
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

    /// The engine came up on defaults because the file failed to parse, and
    /// the user has since fixed it. Save-and-switch must not write those
    /// defaults into the outgoing profile; a plain switch reads the file into
    /// the live state, after which saving is allowed again.
    #[test]
    fn a_switch_lifts_the_parse_error_refusal_a_save_and_switch_hits() {
        let (path, control) = two_profiles_with_an_unsaved_edit("parse-error-fixed");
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
        let (path, control) = two_profiles_with_an_unsaved_edit("switch");
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert!(!saved_back(&path, "a"));
        assert_eq!(Config::load_or_default(&path).active_profile_name(), "b");
        assert!(!control.config_dirty.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `[name, "save"]` is the Save button, then the switch.
    #[test]
    fn save_and_switch_keeps_the_edits_in_the_outgoing_profile() {
        let (path, control) = two_profiles_with_an_unsaved_edit("save-switch");
        run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &["b", "save"],
        );
        assert!(saved_back(&path, "a"));
        assert!(!saved_back(&path, "b"));
        assert_eq!(Config::load_or_default(&path).active_profile_name(), "b");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Create copies what the user hears into the new profile; the active one
    /// keeps its file, and its edit stays unsaved.
    #[test]
    fn create_copies_the_live_state_and_leaves_the_active_profile_alone() {
        let (path, control) = two_profiles_with_an_unsaved_edit("create");
        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);
        assert!(saved_back(&path, "c"));
        assert!(!saved_back(&path, "a"));
        assert!(control.config_dirty.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The new profile is what plays, tracking source included, also where
    /// the active profile's file holds a source this build does not know
    /// (kept there) or the choice is not saved yet.
    #[test]
    fn create_stores_the_tracking_source_in_use() {
        use renderer::binaural::HeadTrackingSource;
        let source_of = |path: &std::path::Path, profile: &str| {
            let config = Config::load_or_default(path);
            let render = if profile == config.active_profile_name() {
                config.render.clone().unwrap_or_default()
            } else {
                config.profiles[profile].clone()
            };
            render
                .binaural
                .and_then(|b| b.head_tracking)
                .and_then(|h| h.source)
        };
        let on_disk = |path: &std::path::Path, source: &str| {
            let mut config = Config::load_or_default(path);
            let render = config.render.get_or_insert_with(Default::default);
            render
                .binaural
                .get_or_insert_with(Default::default)
                .head_tracking
                .get_or_insert_with(Default::default)
                .source = Some(source.to_owned());
            config.save(path).unwrap();
        };
        // (live source, chosen since the load, what the file says meanwhile)
        let cases = [
            (HeadTrackingSource::Sony, false, Some("future_tracker")),
            (HeadTrackingSource::Osc, false, Some("future_tracker")),
            (HeadTrackingSource::Nx, true, Some("future_tracker")),
            (HeadTrackingSource::Osc, true, Some("sony")),
            (HeadTrackingSource::Sony, true, None),
        ];
        for (i, (live_source, chosen, file)) in cases.into_iter().enumerate() {
            let (path, control) = two_profiles_with_an_unsaved_edit(&format!("create-source-{i}"));
            if let Some(file) = file {
                on_disk(&path, file);
            }
            {
                let mut live = control.live.write();
                live.binaural.tracking.source = live_source;
                live.binaural.tracking.source_chosen = chosen;
            }
            run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);
            let expected = live_source
                .uses_helper()
                .then(|| live_source.as_str().to_owned());
            assert_eq!(source_of(&path, "c"), expected, "case {i}");
            // The active profile's file is as it was.
            assert_eq!(source_of(&path, "a").as_deref(), file, "case {i}");
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("live_source"), "case {i}: {text}");
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// The new profile hears what the listener hears: each sensor's frame
    /// as the live state reads it, neutral included, also where the active
    /// profile's file got a reference meanwhile (kept there).
    #[test]
    fn create_copies_the_live_sensor_frame_not_the_files() {
        let frame_of = |path: &std::path::Path, profile: &str| {
            let config = Config::load_or_default(path);
            let render = if profile == config.active_profile_name() {
                config.render.clone().unwrap_or_default()
            } else {
                config.profiles[profile].clone()
            };
            let ht = render
                .binaural
                .and_then(|b| b.head_tracking)
                .unwrap_or_default();
            (ht.osc_address.clone(), ht.frame_quats("osc"))
        };
        let turned = [0.0, 0.0, 0.0, 1.0];
        let (path, control) = two_profiles_with_an_unsaved_edit("create-frame");
        control.live.write().binaural.tracking.address = Some("/rot".into());
        // The file of the active profile names the same sensor, with a
        // reference the live state never read.
        let mut config = Config::load_or_default(&path);
        let ht = config
            .render
            .get_or_insert_with(Default::default)
            .binaural
            .get_or_insert_with(Default::default)
            .head_tracking
            .get_or_insert_with(Default::default);
        ht.osc_address = Some("/rot".into());
        ht.reference_quat = Some(turned);
        config.save(&path).unwrap();
        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);
        assert_eq!(frame_of(&path, "c"), (Some("/rot".into()), (None, None)));
        assert_eq!(
            frame_of(&path, "a"),
            (Some("/rot".into()), (Some(turned), None))
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A measured filter no Save has written is part of what the user hears:
    /// the created profile gets it as a file of its own, while the active
    /// profile's file is untouched and the filter stays live and unsaved.
    #[test]
    fn create_copies_unsaved_inline_filters_into_the_new_profile() {
        use renderer::output_correction::{FilterSamples, FilterSource, load_filter};
        let (path, control) = two_profiles_with_an_unsaved_edit("create-inline");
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
        let loaded = load_filter(&FilterSource::File(file.as_str().into()), 48_000).unwrap();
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
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Rename and delete are bookkeeping: the edit stays unsaved.
    #[test]
    fn rename_and_delete_leave_the_unsaved_edits_pending() {
        let (path, control) = two_profiles_with_an_unsaved_edit("rename");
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
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The fixture of the tests below: a file active on `b` with the
    /// profiles `a`, `b` (marked by a meter rate of its own) and `c`, and a
    /// control running `a` — a handoff for `a` restored over a file that
    /// was switched to `b` meanwhile — with an unsaved edit.
    fn running_a_over_a_file_on_b(tag: &str) -> (std::path::PathBuf, Arc<RendererControl>) {
        let (path, control) = two_profiles_with_an_unsaved_edit(tag);
        let mut config = Config::load(&path).unwrap();
        config.create_profile("c").unwrap();
        config.switch_profile("b").unwrap();
        config.render.as_mut().unwrap().meter_rate = Some(11.0);
        config.save(&path).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.active_profile_name(), "b");
        control.set_profiles_info(config.profiles_info_running("a"));
        (path, control)
    }

    /// Profile `b` of the file, as text: its section, and its mirror.
    fn profile_b(path: &std::path::Path) -> (String, String) {
        let config = Config::load(path).unwrap();
        let yaml = |render: Option<&RenderConfig>| {
            serde_yaml_ng::to_string(render.expect("profile b present")).unwrap()
        };
        (
            yaml(config.profile_render("b")),
            yaml(config.profiles.get("b")),
        )
    }

    /// A switch between the edit and the Save: the edit is discarded with
    /// the profile it was made in, and the Save writes the profile switched
    /// to, which is the one running.
    #[test]
    fn a_save_after_a_switch_writes_the_profile_switched_to() {
        let (path, control) = two_profiles_with_an_unsaved_edit("switch-then-save");
        control.set_profiles_info(Config::load(&path).unwrap().profiles_info());
        assert_eq!(control.running_profile().as_deref(), Some("a"));
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert_eq!(control.running_profile().as_deref(), Some("b"));
        assert_ne!(
            control.live.read().options.surround_placement,
            renderer::live_params::SurroundPlacement::Back,
            "the edit went with the profile left"
        );
        control.live.write().options.surround_placement =
            renderer::live_params::SurroundPlacement::Back;
        control.mark_dirty();
        runtime_control::persist::save_live_config(&control, None).expect("save");
        assert!(saved_back(&path, "b"));
        assert!(!saved_back(&path, "a"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// While another profile runs, the one the file has active is a switch
    /// target like any other, and switching to the running one is the
    /// no-op.
    #[test]
    fn a_switch_is_about_the_running_profile_not_the_files_active_one() {
        let (path, control) = running_a_over_a_file_on_b("switch-running");
        let before = std::fs::read_to_string(&path).unwrap();
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["a"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(control.running_profile().as_deref(), Some("a"));
        assert!(
            control.config_dirty.load(Ordering::Relaxed),
            "still unsaved"
        );

        let b = profile_b(&path);
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert_eq!(control.running_profile().as_deref(), Some("b"));
        assert!(!control.config_dirty.load(Ordering::Relaxed));
        assert_eq!(control.meter_rate_hz(), 11.0, "b's state runs");
        assert_eq!(profile_b(&path), b);
        assert!(!saved_back(&path, "a"), "a's edit was discarded");
        assert_eq!(Config::load(&path).unwrap().active_profile_name(), "b");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `[name, "save"]` saves the running profile, not the file's active
    /// one, before the switch.
    #[test]
    fn save_and_switch_saves_the_running_profile() {
        let (path, control) = running_a_over_a_file_on_b("save-switch-running");
        let b = profile_b(&path);
        run(
            &control,
            osc_contract::CONTROL_PROFILE_SWITCH,
            &["c", "save"],
        );
        assert!(saved_back(&path, "a"));
        assert!(!saved_back(&path, "b"));
        assert!(!saved_back(&path, "c"));
        let config = Config::load(&path).unwrap();
        assert_eq!(config.active_profile_name(), "c");
        assert_eq!(
            serde_yaml_ng::to_string(&config.profiles["b"]).unwrap(),
            b.1,
            "b as it was"
        );
        assert_eq!(control.running_profile().as_deref(), Some("c"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Create, rename and delete leave the file's active profile where it
    /// is and the running one running: a new profile is a copy of what
    /// plays, the running profile keeps running under its new name (and is
    /// saved under it), and it cannot be deleted.
    #[test]
    fn profile_bookkeeping_keeps_the_running_profile() {
        let (path, control) = running_a_over_a_file_on_b("bookkeeping-running");
        let b = profile_b(&path);

        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["d"]);
        assert!(saved_back(&path, "d"), "a copy of what plays");
        assert_eq!(
            Config::load(&path).unwrap().profiles["d"].meter_rate,
            Some(control.meter_rate_hz()),
            "not over b's section"
        );
        assert_eq!(control.running_profile().as_deref(), Some("a"));
        assert_eq!(profile_b(&path), b);

        let before = std::fs::read_to_string(&path).unwrap();
        run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["a"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(control.running_profile().as_deref(), Some("a"));

        run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"]);
        assert_eq!(control.running_profile().as_deref(), Some("z"));
        let config = Config::load(&path).unwrap();
        assert_eq!(config.active_profile_name(), "b");
        assert_eq!(config.profile_names(), ["b", "c", "d", "z"]);
        assert_eq!(control.profiles_info().names, ["b", "c", "d", "z"]);
        assert!(
            control.config_dirty.load(Ordering::Relaxed),
            "still unsaved"
        );

        runtime_control::persist::save_live_config(&control, None).expect("save");
        assert!(saved_back(&path, "z"));
        assert_eq!(profile_b(&path), b);
        assert_eq!(Config::load(&path).unwrap().active_profile_name(), "b");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A standby resume runs the profile of the state it adopts: the host
    /// that held the port meanwhile may have switched, and the writes that
    /// follow are that profile's.
    #[test]
    fn a_standby_resume_runs_the_adopted_profile() {
        let (path, control) = two_profiles_with_an_unsaved_edit("resume-running");
        control.set_profiles_info(Config::load(&path).unwrap().profiles_info());
        // The other host switched the file to b and left it saved.
        let mut config = Config::load(&path).unwrap();
        config.switch_profile("b").unwrap();
        config.save(&path).unwrap();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        adopt_handoff_live_state(
            &control,
            &socket,
            &clients,
            &Arc::new(GaintableCache::new()),
        );
        assert_eq!(control.running_profile().as_deref(), Some("b"));

        control.live.write().options.surround_placement =
            renderer::live_params::SurroundPlacement::Back;
        runtime_control::persist::save_live_config(&control, None).expect("save");
        assert!(saved_back(&path, "b"));
        assert!(!saved_back(&path, "a"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The running profile's name is taken, also while the file does not
    /// have that profile: another one created under it, or renamed to it,
    /// would be overwritten by the running profile's next Save.
    #[test]
    fn the_running_profiles_name_is_taken_while_the_file_lacks_it() {
        let (path, control) = running_a_over_a_file_on_b("running-name-taken");
        let mut config = Config::load(&path).unwrap();
        config.delete_profile("a").unwrap();
        config.save(&path).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        // A measured filter no Save has written: a create writes it as a
        // file under the new profile's name, ahead of the config.
        let speaker = control.editable_layout().speakers[2].name.clone();
        let samples =
            renderer::output_correction::FilterSamples::new(48_000, vec![0.5, 0.25], 48_000);
        control.live.write().inline_filters =
            Arc::new([(speaker, Arc::new(samples.unwrap()))].into());

        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["a"]);
        run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &["c", " a "],
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert!(
            !path.parent().unwrap().join("room-correction").exists(),
            "the refused create wrote filter files"
        );
        assert_eq!(control.running_profile().as_deref(), Some("a"));
        assert!(control.config_dirty.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The file's active profile named without a `render` runs on the
    /// defaults whichever way it comes to run: switched to, reloaded, or
    /// adopted at a standby resume. A's unsaved state never runs as it, so
    /// the next Save does not write A's edit into it.
    #[test]
    fn a_profile_without_a_render_plays_the_defaults_on_every_path() {
        for way in ["switch", "reload", "resume"] {
            let (path, control) = running_a_over_a_file_on_b(&format!("no-render-{way}"));
            let mut config = Config::load(&path).unwrap();
            config.render = None;
            config.profiles.remove("b");
            std::fs::write(&path, serde_yaml_ng::to_string(&config).unwrap()).unwrap();
            assert!(Config::load(&path).unwrap().render.is_none());

            // A's layout, an unsaved speaker edit in it, and A's Nx source.
            control.with_editable_layout(|l| *l = SpeakerLayout::preset("9.1.6").unwrap());
            control.live.write().speakers.entry(0).or_default().gain = 0.5;
            control.live.write().binaural.tracking.source =
                renderer::binaural::HeadTrackingSource::Nx;

            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            let cache = Arc::new(GaintableCache::new());
            match way {
                "switch" => {
                    run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
                }
                "reload" => reload_config_in_place(&control, None, &socket, &clients, &cache),
                _ => adopt_handoff_live_state(&control, &socket, &clients, &cache),
            }
            assert_eq!(control.running_profile().as_deref(), Some("b"), "{way}");
            assert_ne!(
                control.live.read().options.surround_placement,
                renderer::live_params::SurroundPlacement::Back,
                "{way}: a's unsaved edit must not run as b"
            );
            assert_eq!(
                control.editable_layout().speaker_names(),
                SpeakerLayout::preset("7.1.4").unwrap().speaker_names(),
                "{way}: the layout an engine starts b on"
            );
            assert_ne!(
                control.live.read().speakers.get(&0).map(|s| s.gain),
                Some(0.5),
                "{way}: a's speaker edit"
            );
            assert_eq!(
                control.live.read().binaural.tracking.source,
                renderer::live_params::BinauralLiveParams::default()
                    .tracking
                    .source,
                "{way}: a's tracking source"
            );
            runtime_control::persist::save_live_config(&control, None).expect("save");
            assert!(!saved_back(&path, "b"), "{way}: a's edit saved as b");
            assert_eq!(source_of(&path, "b"), None, "{way}: a's source saved as b");
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// A section the engine cannot run (a distance model it does not know)
    /// is refused whichever way it comes: a switch to it writes nothing,
    /// publishes nothing and keeps the running profile and its unsaved
    /// edit; a reload keeps the live state and its handoff; a standby
    /// resume adopts nothing.
    #[test]
    fn a_section_the_engine_cannot_run_changes_nothing_on_every_path() {
        for way in ["switch", "reload", "resume"] {
            let (path, control) = running_a_over_a_file_on_b(&format!("invalid-{way}"));
            let mut config = Config::load(&path).unwrap();
            config.render.as_mut().unwrap().vbap_distance_model = Some("nonsense".into());
            config.save(&path).unwrap();
            let sidecar = renderer::config::live_sidecar_path(&path);
            if way == "reload" {
                std::fs::write(&sidecar, "active_profile: a\n").unwrap();
            }
            if way == "resume" {
                config.save_without_backup(&sidecar).unwrap();
            }
            let before = std::fs::read_to_string(&path).unwrap();
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            let cache = Arc::new(GaintableCache::new());
            match way {
                "switch" => {
                    let errors = run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
                    assert!(
                        errors.iter().any(|e| e.contains("distance model")),
                        "{errors:?}"
                    );
                }
                "reload" => reload_config_in_place(&control, None, &socket, &clients, &cache),
                _ => adopt_handoff_live_state(&control, &socket, &clients, &cache),
            }
            assert_eq!(control.running_profile().as_deref(), Some("a"), "{way}");
            assert_eq!(
                control.live.read().options.surround_placement,
                renderer::live_params::SurroundPlacement::Back,
                "{way}: a's unsaved edit"
            );
            assert!(control.config_dirty.load(Ordering::Relaxed), "{way}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "{way}");
            if way == "reload" {
                assert!(sidecar.exists(), "the refused reload dropped the handoff");
            }
            if way == "resume" {
                assert!(
                    !renderer::config::live_overlay_active(&path),
                    "the refused state is kept for a later engine"
                );
            }
            renderer::config::discard_live_sidecar(&path);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// A profile stored with its room in metres is switched to as it loads:
    /// whichever layout it plays on (its own, the file it links, 7.1.4, the
    /// host's) gets the radius derived from the room, not the radius it was
    /// stored or loaded with; and an obsolete ratio next to valid metres
    /// does not refuse it. On a plain switch, a save-and-switch, a reload.
    #[test]
    fn a_switch_stages_the_targets_room_as_it_loads() {
        for layout in ["embedded", "linked", "none", "host"] {
            for way in ["switch", "save", "reload"] {
                let tag = format!("room-{layout}-{way}");
                let (path, control) = running_a_over_a_file_on_b(&tag);
                let mut config = Config::load(&path).unwrap();
                let linked = path.with_file_name("linked.yaml");
                let mut one_metre = SpeakerLayout::preset("5.1").unwrap();
                one_metre.radius_m = 1.0;
                one_metre.save_to_file(&linked).unwrap();
                let c = config.profiles.get_mut("c").unwrap();
                c.room_width_m = Some(8.0);
                c.room_ratio = Some("not a ratio".into());
                match layout {
                    "embedded" => {
                        if let Some(layout) = c.current_layout.as_mut() {
                            layout.radius_m = 1.0;
                        }
                    }
                    "linked" => {
                        c.current_layout = None;
                        c.speaker_layout = Some(linked.clone());
                    }
                    _ => c.current_layout = None,
                }
                if layout == "host" {
                    control.set_host_layout(linked.clone(), Some(one_metre.clone()));
                }
                if way == "reload" {
                    config.switch_profile("c").unwrap();
                }
                config.save(&path).unwrap();
                let errors = match way {
                    "reload" => {
                        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
                        let cache = Arc::new(GaintableCache::new());
                        reload_config_in_place(&control, None, &socket, &clients, &cache);
                        Vec::new()
                    }
                    "save" => run(
                        &control,
                        osc_contract::CONTROL_PROFILE_SWITCH,
                        &["c", "save"],
                    ),
                    _ => run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]),
                };
                assert_eq!(
                    control.running_profile().as_deref(),
                    Some("c"),
                    "{tag}: {errors:?}"
                );
                assert_eq!(control.editable_layout().radius_m, 4.0, "{tag}");
                let _ = std::fs::remove_dir_all(path.parent().unwrap());
            }
        }
    }

    /// A profile whose room is kept in ratios with its scale stored
    /// (`room_scale_m`, a width other than 1) is played at that scale with
    /// those ratios, whichever layout it plays on: 7.1.4, a link, a link
    /// with an embedded layout behind it, the host's, the embedded one. On
    /// a plain switch, a save-and-switch, a reload and a standby resume.
    /// The Save that follows writes the same room in metres (16 m wide, 12 m to the
    /// front), and a start on what it wrote plays a room of that size.
    #[test]
    fn a_stored_room_scale_is_played_and_saved_back_on_every_layout() {
        for layout in ["implicit", "link", "restored link", "host", "embedded"] {
            for way in ["switch", "save", "reload", "resume"] {
                let tag = format!("scale-{}-{way}", layout.replace(' ', "-"));
                let (path, control) = running_a_over_a_file_on_b(&tag);
                let mut config = Config::load(&path).unwrap();
                let linked = path.with_file_name("linked.yaml");
                let mut one_metre = SpeakerLayout::preset("5.1").unwrap();
                one_metre.radius_m = 1.0;
                one_metre.save_to_file(&linked).unwrap();
                let c = config.profiles.get_mut("c").unwrap();
                c.room_ratio = Some("2,3,1".into());
                c.room_ratio_rear = Some(1.5);
                c.room_ratio_lower = Some(0.25);
                c.room_scale_m = Some(4.0);
                c.speaker_layout =
                    matches!(layout, "link" | "restored link").then(|| linked.clone());
                c.current_layout =
                    matches!(layout, "embedded" | "restored link").then(|| one_metre.clone());
                let host = (layout == "host").then(|| one_metre.clone());
                if let Some(host) = host.clone() {
                    control.set_host_layout(linked.clone(), Some(host));
                }
                if matches!(way, "reload" | "resume") {
                    config.switch_profile("c").unwrap();
                }
                config.save(&path).unwrap();
                let errors = match way {
                    "reload" | "resume" => {
                        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
                        let cache = Arc::new(GaintableCache::new());
                        if way == "reload" {
                            reload_config_in_place(&control, None, &socket, &clients, &cache);
                        } else {
                            adopt_handoff_live_state(&control, &socket, &clients, &cache);
                        }
                        Vec::new()
                    }
                    "save" => run(
                        &control,
                        osc_contract::CONTROL_PROFILE_SWITCH,
                        &["c", "save"],
                    ),
                    _ => run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]),
                };
                assert_eq!(
                    control.running_profile().as_deref(),
                    Some("c"),
                    "{tag}: {errors:?}"
                );
                assert_eq!(control.editable_layout().radius_m, 4.0, "{tag}");
                {
                    let live = control.live.read();
                    assert_eq!(live.room_ratio, [2.0, 3.0, 1.0], "{tag}");
                    assert_eq!(live.room_ratio_rear, 1.5, "{tag}");
                    assert_eq!(live.room_ratio_lower, 0.25, "{tag}");
                }

                // The Save writes the room in metres at the scale played.
                runtime_control::persist::save_live_config(&control, None).expect("save");
                let saved = Config::load(&path).unwrap();
                assert_eq!(saved.active_profile_name(), "c", "{tag}");
                let section = saved.render.as_ref().unwrap();
                assert_eq!(section.room_width_m, Some(16.0), "{tag}");
                assert_eq!(section.room_front_m, Some(12.0), "{tag}");
                assert_eq!(section.room_rear_m, Some(6.0), "{tag}");
                assert_eq!(section.room_height_m, Some(4.0), "{tag}");
                assert_eq!(section.room_lower_m, Some(1.0), "{tag}");
                assert_eq!(section.room_scale_m, None, "{tag}");
                assert_eq!(saved.profiles.get("c").unwrap().room_scale_m, None, "{tag}");
                // A start on it: the same size.
                let started = crate::layout_choice::resolve_layout(
                    Some(section),
                    host.as_ref(),
                    crate::layout_choice::LayoutChoice::Start,
                    false,
                )
                .unwrap();
                let room = renderer::config_fields::room::resolve(section).unwrap();
                let metres = |ratio: f32| (ratio * started.radius_m * 1e3).round() / 1e3;
                assert_eq!(metres(room.ratio[0] * 2.0), 16.0, "{tag}");
                assert_eq!(metres(room.ratio[1]), 12.0, "{tag}");
                assert_eq!(metres(room.rear), 6.0, "{tag}");
                assert_eq!(metres(room.ratio[2]), 4.0, "{tag}");
                assert_eq!(metres(room.lower), 1.0, "{tag}");
                let _ = std::fs::remove_dir_all(path.parent().unwrap());
            }
        }
    }

    /// One layout rule (`layout_choice`) on each path that installs a
    /// profile: a switch plays the target's own layout (its link, else its
    /// embedded one), the host's explicit layout only standing in for a
    /// target without one; a reload and a standby resume play the host's
    /// explicit layout first, as a start does. A reload after a switch is a
    /// reload: the host's layout again.
    #[test]
    fn one_layout_rule_on_switch_reload_and_resume() {
        let names = |preset: &str| SpeakerLayout::preset(preset).unwrap().speaker_names().len();
        for own in ["embedded", "link", "none"] {
            for host in [false, true] {
                for way in ["switch", "reload", "resume"] {
                    let tag = format!("rule-{own}-{host}-{way}");
                    let (path, control) = running_a_over_a_file_on_b(&tag);
                    let linked = path.with_file_name("linked.yaml");
                    SpeakerLayout::preset("5.1")
                        .unwrap()
                        .save_to_file(&linked)
                        .unwrap();
                    let mut config = Config::load(&path).unwrap();
                    let c = config.profiles.get_mut("c").unwrap();
                    c.current_layout = None;
                    c.speaker_layout = None;
                    match own {
                        "embedded" => {
                            c.current_layout = Some(SpeakerLayout::preset("9.1.6").unwrap())
                        }
                        "link" => {
                            // Both: the link is the profile's layout.
                            c.speaker_layout = Some(linked.clone());
                            c.current_layout = Some(SpeakerLayout::preset("9.1.6").unwrap());
                        }
                        _ => {}
                    }
                    let host_file = path.with_file_name("host.yaml");
                    if host {
                        let seven_one = SpeakerLayout::preset("7.1").unwrap();
                        seven_one.save_to_file(&host_file).unwrap();
                        control.set_host_layout(host_file.clone(), Some(seven_one));
                    }
                    if way != "switch" {
                        config.switch_profile("c").unwrap();
                    }
                    config.save(&path).unwrap();
                    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                    let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
                    let cache = Arc::new(GaintableCache::new());
                    match way {
                        "switch" => {
                            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]);
                        }
                        "reload" => {
                            reload_config_in_place(&control, None, &socket, &clients, &cache)
                        }
                        _ => adopt_handoff_live_state(&control, &socket, &clients, &cache),
                    }
                    assert_eq!(control.running_profile().as_deref(), Some("c"), "{tag}");
                    let own_layout = match own {
                        "embedded" => Some("9.1.6"),
                        "link" => Some("5.1"),
                        _ => None,
                    };
                    let expected = match (way, host, own_layout) {
                        ("switch", _, Some(own)) => own,
                        (_, true, _) => "7.1",
                        (_, false, Some(own)) => own,
                        (_, false, None) => "7.1.4",
                    };
                    assert_eq!(
                        control.editable_layout().speaker_names().len(),
                        names(expected),
                        "{tag}"
                    );
                    if way == "switch" && host {
                        // Reloaded after the switch: the host's layout wins.
                        reload_config_in_place(&control, None, &socket, &clients, &cache);
                        assert_eq!(
                            control.editable_layout().speaker_names().len(),
                            names("7.1"),
                            "{tag}: reload after the switch"
                        );
                        // The host's file as it is now, as a start reads it.
                        SpeakerLayout::preset("9.1.6")
                            .unwrap()
                            .save_to_file(&host_file)
                            .unwrap();
                        reload_config_in_place(&control, None, &socket, &clients, &cache);
                        assert_eq!(
                            control.editable_layout().speaker_names().len(),
                            names("9.1.6"),
                            "{tag}: reload after the host's file changed"
                        );
                    }
                    let _ = std::fs::remove_dir_all(path.parent().unwrap());
                }
            }
        }
    }

    /// A mono or a stereo layout a profile embeds plays like any other: a
    /// switch to it, away and back, a Save and a reload keep it. A live
    /// layout without a speaker is never written: a save-and-switch and a
    /// Create from it keep the layout of the profile they write or copy.
    #[test]
    fn mono_and_stereo_profiles_switch_save_and_reload() {
        for speakers in [1, 2] {
            let tag = format!("small-{speakers}");
            let (path, control) = running_a_over_a_file_on_b(&tag);
            let mut small = SpeakerLayout::preset("7.1.4").unwrap();
            small.speakers.truncate(speakers);
            let mut config = Config::load(&path).unwrap();
            let c = config.profiles.get_mut("c").unwrap();
            c.speaker_layout = None;
            c.current_layout = Some(small.clone());
            config.save(&path).unwrap();
            let count = || control.editable_layout().speakers.len();
            let stored = |name: &str| {
                Config::load(&path)
                    .unwrap()
                    .profile_render(name)
                    .and_then(|r| r.current_layout.as_ref().map(|l| l.speakers.len()))
            };
            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]);
            assert_eq!(control.running_profile().as_deref(), Some("c"), "{tag}");
            assert_eq!(count(), speakers, "{tag}: switch");
            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
            assert_eq!(control.running_profile().as_deref(), Some("b"), "{tag}");
            assert_ne!(count(), speakers, "{tag}: away");
            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]);
            assert_eq!(count(), speakers, "{tag}: back");
            runtime_control::persist::save_live_config(&control, None).expect("save");
            assert_eq!(stored("c"), Some(speakers), "{tag}: save");
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
            let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
            let cache = Arc::new(GaintableCache::new());
            reload_config_in_place(&control, None, &socket, &clients, &cache);
            assert_eq!(control.running_profile().as_deref(), Some("c"), "{tag}");
            assert_eq!(count(), speakers, "{tag}: reload");
            // A live layout without a speaker (no OSC edit leaves one; this
            // is the write side of the rule): a Create from it keeps the
            // layout of the profile it copies, a save-and-switch keeps the
            // profile's.
            control.with_editable_layout(|layout| layout.speakers.clear());
            run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["d"]);
            assert_eq!(stored("d"), Some(speakers), "{tag}: create");
            run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]);
            control.with_editable_layout(|layout| layout.speakers.clear());
            run(
                &control,
                osc_contract::CONTROL_PROFILE_SWITCH,
                &["b", "save"],
            );
            assert_eq!(control.running_profile().as_deref(), Some("b"), "{tag}");
            assert_eq!(stored("c"), Some(speakers), "{tag}: save-and-switch");
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// A host given a layout explicitly plays a profile without a layout on
    /// it, as at its start, not on 7.1.4.
    #[test]
    fn a_profile_without_a_layout_plays_on_the_hosts_layout() {
        let (path, control) = running_a_over_a_file_on_b("host-layout");
        let mut config = Config::load(&path).unwrap();
        config.render = None;
        config.profiles.remove("b");
        std::fs::write(&path, serde_yaml_ng::to_string(&config).unwrap()).unwrap();
        let host_file = path.with_file_name("host.yaml");
        let five_one = SpeakerLayout::preset("5.1").unwrap();
        five_one.save_to_file(&host_file).unwrap();
        control.set_host_layout(host_file, Some(five_one));
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert_eq!(control.running_profile().as_deref(), Some("b"));
        assert_eq!(
            control.editable_layout().speaker_names(),
            SpeakerLayout::preset("5.1").unwrap().speaker_names()
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The file's active profile B named without a `render` is the
    /// defaults to every operation that moves it out of `render`: a switch
    /// away keeps it, as the defaults (not its stale mirror, nor dropped),
    /// and so does a rename of it.
    #[test]
    fn the_files_active_profile_without_a_render_stays_the_defaults() {
        for (way, stale_mirror) in [
            ("switch", false),
            ("switch", true),
            ("rename", false),
            ("rename", true),
        ] {
            let (path, control) =
                running_a_over_a_file_on_b(&format!("b-empty-{way}-{stale_mirror}"));
            let mut config = Config::load(&path).unwrap();
            config.render = None;
            if stale_mirror {
                // A Sony source left in the mirror of an older section.
                let b = config.profiles.get_mut("b").unwrap();
                b.binaural
                    .get_or_insert_with(Default::default)
                    .head_tracking
                    .get_or_insert_with(Default::default)
                    .source = Some("sony".into());
            } else {
                config.profiles.remove("b");
            }
            std::fs::write(&path, serde_yaml_ng::to_string(&config).unwrap()).unwrap();

            let (target, b_now) = match way {
                "switch" => {
                    run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]);
                    assert_eq!(control.running_profile().as_deref(), Some("c"));
                    ("c", "b")
                }
                _ => {
                    run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["b", "e"]);
                    ("a", "e")
                }
            };
            let config = Config::load(&path).unwrap();
            let b = config
                .profile_render(b_now)
                .unwrap_or_else(|| panic!("{way} {stale_mirror}: {b_now} dropped"));
            assert_eq!(
                serde_yaml_ng::to_string(b).unwrap(),
                serde_yaml_ng::to_string(&RenderConfig::default()).unwrap(),
                "{way} {stale_mirror}: {b_now} is not the defaults"
            );
            assert_eq!(control.running_profile().as_deref(), Some(target));
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// A file whose active profile `a` has no `render` and keeps its keys,
    /// one this build does not know included, only under `profiles.a`.
    const A_ONLY_IN_PROFILES: &str = "active_profile: a\nprofiles:\n  a:\n    master_gain: -9.0\n    zz_unknown: 1\n  b:\n    osc: true\n";

    /// [`A_ONLY_IN_PROFILES`] on disk, with `running` running.
    fn a_only_in_profiles(tag: &str, running: &str) -> (std::path::PathBuf, Arc<RendererControl>) {
        let (path, control) = two_profiles_with_an_unsaved_edit(tag);
        std::fs::write(&path, A_ONLY_IN_PROFILES).unwrap();
        control.set_profiles_info(Config::load(&path).unwrap().profiles_info_running(running));
        (path, control)
    }

    /// Profile `name`'s `profiles` entry as the file has it (unknown keys
    /// included), and whether the file has a `render`.
    fn stored_entry(path: &std::path::Path, name: &str) -> (Option<serde_yaml_ng::Value>, bool) {
        let file: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        (
            file.get("profiles").and_then(|p| p.get(name)).cloned(),
            file.get("render").is_some(),
        )
    }

    fn a_as_stored() -> Option<serde_yaml_ng::Value> {
        Some(serde_yaml_ng::from_str("master_gain: -9.0\nzz_unknown: 1").unwrap())
    }

    fn the_defaults() -> Option<serde_yaml_ng::Value> {
        Some(serde_yaml_ng::to_value(RenderConfig::default()).unwrap())
    }

    /// Renaming another profile does not take the active one out of
    /// `render`: its `profiles` entry stays as stored, and no `render` is
    /// made (as on main before #914).
    #[test]
    fn a_rename_of_another_profile_keeps_the_active_profiles_entry() {
        let (path, control) = a_only_in_profiles("keep-rename-other", "a");
        run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["b", "c"]);
        assert_eq!(stored_entry(&path, "a"), (a_as_stored(), false));
        assert!(stored_entry(&path, "c").0.is_some());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Deleting another profile keeps the active one's entry (as on main).
    #[test]
    fn a_delete_of_another_profile_keeps_the_active_profiles_entry() {
        let (path, control) = a_only_in_profiles("keep-delete", "a");
        run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["b"]);
        assert_eq!(stored_entry(&path, "a"), (a_as_stored(), false));
        assert!(stored_entry(&path, "b").0.is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Creating a profile keeps the active one's entry (as on main).
    #[test]
    fn a_create_keeps_the_active_profiles_entry() {
        let (path, control) = a_only_in_profiles("keep-create", "a");
        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["c"]);
        assert_eq!(stored_entry(&path, "a"), (a_as_stored(), false));
        assert!(stored_entry(&path, "c").0.is_some());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A view write while another profile runs lands in that profile and
    /// keeps the active one's entry.
    #[test]
    fn a_view_write_into_another_profile_keeps_the_active_profiles_entry() {
        let (path, _control) = a_only_in_profiles("keep-write-other", "b");
        runtime_control::persist::persist_render_fields_to_path(&path, Some("b"), |r| {
            r.meter_rate = Some(7.0)
        });
        assert_eq!(stored_entry(&path, "a"), (a_as_stored(), false));
        let b = Config::load(&path).unwrap().profiles["b"].clone();
        assert_eq!(b.meter_rate, Some(7.0));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A switch away takes the active profile out of `render`: it is kept
    /// as what it ran, the defaults, not its stale entry (main kept the
    /// entry; the defaults were asked for on #914, review 4823740801).
    #[test]
    fn a_switch_away_keeps_the_active_profile_as_the_defaults() {
        let (path, control) = a_only_in_profiles("defaults-switch", "a");
        run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert_eq!(control.running_profile().as_deref(), Some("b"));
        assert_eq!(stored_entry(&path, "a").0, the_defaults());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A rename of the active profile takes it out of `render` too: the
    /// new name holds the defaults (main moved the entry as stored; the
    /// defaults were asked for on #914, review 4823740801).
    #[test]
    fn a_rename_of_the_active_profile_keeps_it_as_the_defaults() {
        let (path, control) = a_only_in_profiles("defaults-rename", "a");
        run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"]);
        assert_eq!(stored_entry(&path, "z").0, the_defaults());
        assert!(stored_entry(&path, "a").0.is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Clean `a` running over an existing file that holds only other
    /// profiles (`b` active, `c`): a bookkeeping operation that leaves `a`
    /// with no entry there marks the running state unsaved (`saved 0`, and
    /// the shutdown hands it over); a switch runs its target as the file
    /// says; and over a file that has `a`, the operation leaves it saved.
    fn bookkeeping_without_the_running_profile(way: &str, file_has_a: bool) -> bool {
        let (path, control) =
            two_profiles_with_an_unsaved_edit(&format!("absent-{way}-{file_has_a}"));
        let others = "active_profile: b\nrender:\n  osc: true\nprofiles:\n  b:\n    osc: true\n  c:\n    osc: true\n";
        let text = if file_has_a {
            format!("{others}  a:\n    osc: true\n")
        } else {
            others.to_string()
        };
        std::fs::write(&path, text).unwrap();
        control.set_profiles_info(Config::load(&path).unwrap().profiles_info_running("a"));
        control.mark_clean();
        let (addr, args): (&str, &[&str]) = match way {
            "create" => (osc_contract::CONTROL_PROFILE_CREATE, &["d"]),
            "rename-it" => (osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"]),
            "rename-another" => (osc_contract::CONTROL_PROFILE_RENAME, &["c", "e"]),
            "delete-another" => (osc_contract::CONTROL_PROFILE_DELETE, &["c"]),
            _ => (osc_contract::CONTROL_PROFILE_SWITCH, &["c"]),
        };
        assert!(
            run(&control, addr, args).iter().all(String::is_empty),
            "{way}"
        );
        let dirty = control
            .config_dirty
            .load(std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        dirty
    }

    #[test]
    fn a_create_without_the_running_profile_on_disk_leaves_it_unsaved() {
        assert!(bookkeeping_without_the_running_profile("create", false));
        assert!(!bookkeeping_without_the_running_profile("create", true));
    }

    #[test]
    fn a_rename_of_the_running_profile_absent_from_disk_leaves_it_unsaved() {
        assert!(bookkeeping_without_the_running_profile("rename-it", false));
        assert!(!bookkeeping_without_the_running_profile("rename-it", true));
    }

    #[test]
    fn a_rename_of_another_profile_without_the_running_one_leaves_it_unsaved() {
        assert!(bookkeeping_without_the_running_profile(
            "rename-another",
            false
        ));
        assert!(!bookkeeping_without_the_running_profile(
            "rename-another",
            true
        ));
    }

    #[test]
    fn a_delete_without_the_running_profile_on_disk_leaves_it_unsaved() {
        assert!(bookkeeping_without_the_running_profile(
            "delete-another",
            false
        ));
        assert!(!bookkeeping_without_the_running_profile(
            "delete-another",
            true
        ));
    }

    /// Refused operations find the running profile missing too: unsaved.
    #[test]
    fn a_refused_operation_without_the_running_profile_on_disk_leaves_it_unsaved() {
        for (addr, args) in [
            (osc_contract::CONTROL_PROFILE_DELETE, &["a"][..]),
            (osc_contract::CONTROL_PROFILE_DELETE, &["x"][..]),
            (osc_contract::CONTROL_PROFILE_CREATE, &["a"][..]),
            (osc_contract::CONTROL_PROFILE_CREATE, &["b"][..]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["c", "a"][..]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["a", "b"][..]),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["x"][..]),
        ] {
            let (path, control) = two_profiles_with_an_unsaved_edit("absent-refused");
            std::fs::write(
                &path,
                "active_profile: b\nrender:\n  osc: true\nprofiles:\n  b:\n    osc: true\n  c:\n    osc: true\n",
            )
            .unwrap();
            control.set_profiles_info(Config::load(&path).unwrap().profiles_info_running("a"));
            control.mark_clean();
            run(&control, addr, args);
            assert!(
                control
                    .config_dirty
                    .load(std::sync::atomic::Ordering::Relaxed),
                "{addr} {args:?}"
            );
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// Every profile operation, accepted or refused, over a file that does
    /// not durably hold the running profile `a` (only other profiles in it,
    /// no file, a file that does not parse) leaves the running state
    /// unsaved, and the shutdown hands it over (written here as the engine
    /// writes it, gated on the same flag). Only a switch that goes through
    /// runs its target saved. A file a newer build wrote that has `a` holds
    /// it: saved.
    #[test]
    fn no_profile_operation_leaves_saved_while_the_running_profile_is_off_disk() {
        let ops: &[(&str, &[&str])] = &[
            (osc_contract::CONTROL_PROFILE_SWITCH, &[]),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["a"]),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["x"]),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["b"]),
            (osc_contract::CONTROL_PROFILE_SWITCH, &["b", "save"]),
            (osc_contract::CONTROL_PROFILE_CREATE, &["a"]),
            (osc_contract::CONTROL_PROFILE_CREATE, &["d"]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["c", "e"]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["x", "y"]),
            (osc_contract::CONTROL_PROFILE_RENAME, &["c", "a"]),
            (osc_contract::CONTROL_PROFILE_DELETE, &["a"]),
            (osc_contract::CONTROL_PROFILE_DELETE, &["x"]),
            (osc_contract::CONTROL_PROFILE_DELETE, &["c"]),
        ];
        let others = "active_profile: b\nrender:\n  osc: true\nprofiles:\n  b:\n    osc: true\n  c:\n    osc: true\n";
        let newer = format!(
            "schema_version: {}\nactive_profile: a\nrender:\n  osc: true\nprofiles:\n  a:\n    osc: true\n  c:\n    osc: true\n",
            renderer::config::CONFIG_SCHEMA_VERSION + 1
        );
        let mut wrong = Vec::new();
        for state in [
            "entry-absent",
            "file-missing",
            "unparsable",
            "unreadable",
            "newer-with-a",
        ] {
            for (i, &(addr, args)) in ops.iter().enumerate() {
                let (path, control) =
                    two_profiles_with_an_unsaved_edit(&format!("off-disk-{state}-{i}"));
                // `a` saved, then the file changes under the engine.
                control.set_profiles_info(Config::load(&path).unwrap().profiles_info_running("a"));
                control.mark_clean();
                match state {
                    "entry-absent" => std::fs::write(&path, others).unwrap(),
                    "file-missing" => std::fs::remove_file(&path).unwrap(),
                    "unparsable" => std::fs::write(&path, "render: [\n").unwrap(),
                    "unreadable" => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
                                .unwrap();
                        }
                        // Root (in a user namespace too) reads it anyway.
                        if std::fs::read(&path).is_ok() {
                            let _ = std::fs::remove_dir_all(path.parent().unwrap());
                            continue;
                        }
                    }
                    _ => std::fs::write(&path, &newer).unwrap(),
                }
                renderer::config::discard_live_sidecar(&path);
                run(&control, addr, args);
                let dirty = control
                    .config_dirty
                    .load(std::sync::atomic::Ordering::Relaxed);
                let switched = state == "entry-absent"
                    && addr == osc_contract::CONTROL_PROFILE_SWITCH
                    && args.first() == Some(&"b");
                let expected = !(switched || state == "newer-with-a");
                if dirty != expected {
                    wrong.push(format!("{state} {addr} {args:?}: saved {}", !dirty));
                }
                if dirty {
                    // The shutdown handoff, as the engine writes it.
                    let sidecar = renderer::config::live_sidecar_path(&path);
                    let handed = runtime_control::persist::save_live_config_to_path(
                        &control, None, &path, &sidecar,
                    );
                    let running = control.running_profile().unwrap();
                    match handed.and_then(|()| Config::load(&sidecar)) {
                        Ok(h) if h.active_profile_name() == running => {}
                        other => wrong.push(format!(
                            "{state} {addr} {args:?}: no handoff of {running}: {:?}",
                            other.map(|h| h.active_profile_name().to_string())
                        )),
                    }
                }
                renderer::config::discard_live_sidecar(&path);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
                }
                let _ = std::fs::remove_dir_all(path.parent().unwrap());
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// A switch runs its target as the file has it: saved, whether or not
    /// the file had the profile left.
    #[test]
    fn a_switch_away_from_a_profile_absent_from_disk_runs_its_target_saved() {
        assert!(!bookkeeping_without_the_running_profile("switch", false));
        assert!(!bookkeeping_without_the_running_profile("switch", true));
    }

    /// The rule is about the file's active profile, whichever profile
    /// runs. Running `b`: a rename of `a`, and a switch from `b` to `c`,
    /// take `a` out of `render` and keep it as the defaults; a switch to
    /// `a` keeps its entry as stored.
    #[test]
    fn the_rule_holds_for_the_files_active_profile_while_another_runs() {
        for (way, kept_as) in [
            ("rename", the_defaults()),
            ("switch-to-c", the_defaults()),
            ("switch-to-a", a_as_stored()),
        ] {
            let (path, control) = a_only_in_profiles(&format!("other-runs-{way}"), "b");
            std::fs::write(&path, format!("{A_ONLY_IN_PROFILES}  c:\n    osc: true\n")).unwrap();
            let name = match way {
                "rename" => {
                    run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"]);
                    "z"
                }
                "switch-to-c" => {
                    run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["c"]);
                    assert_eq!(control.running_profile().as_deref(), Some("c"));
                    "a"
                }
                _ => {
                    run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["a"]);
                    assert_eq!(control.running_profile().as_deref(), Some("a"));
                    "a"
                }
            };
            assert_eq!(stored_entry(&path, name).0, kept_as, "{way}");
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// The Save, alone or before a switch, writes the running state into
    /// the active profile: it edits that profile (as on main).
    #[test]
    fn the_save_writes_the_running_state_into_the_active_profile() {
        for way in ["save", "save-and-switch"] {
            let (path, control) = a_only_in_profiles(&format!("save-{way}"), "a");
            if way == "save" {
                runtime_control::persist::save_live_config(&control, None).unwrap();
            } else {
                run(
                    &control,
                    osc_contract::CONTROL_PROFILE_SWITCH,
                    &["b", "save"],
                );
            }
            let a = Config::load(&path).unwrap().profiles["a"].clone();
            assert_eq!(
                a.options.surround_placement,
                Some(renderer::live_params::SurroundPlacement::Back),
                "{way}"
            );
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// A view write into the active profile starts from its `render`, the
    /// defaults, and realigns the entry: what the entry held alone is lost.
    /// A known defect, the same on main at f3ca5376 (docs/persistence-policy.md);
    /// pinned so a change to it is deliberate.
    #[test]
    fn a_view_write_into_the_active_profile_realigns_its_entry() {
        let (path, _control) = a_only_in_profiles("realign-write", "a");
        runtime_control::persist::persist_render_fields_to_path(&path, Some("a"), |r| {
            r.meter_rate = Some(7.0)
        });
        assert_eq!(
            stored_entry(&path, "a"),
            (
                Some(serde_yaml_ng::from_str("meter_rate: 7.0").unwrap()),
                true
            )
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The command-line save over this file: running another profile, it
    /// keeps `a` as what it ran, the defaults (review 4811163487); running
    /// `a`, it writes its own state there.
    #[test]
    fn the_command_line_save_keeps_the_active_profile_as_what_it_ran() {
        let permanent: Config = serde_yaml_ng::from_str(A_ONLY_IN_PROFILES).unwrap();
        let mut out = Config {
            active_profile: Some("b".into()),
            render: Some(RenderConfig::default()),
            ..Default::default()
        };
        out.keep_inactive_profiles(&permanent);
        assert_eq!(
            serde_yaml_ng::to_value(&out.profiles["a"]).ok(),
            the_defaults()
        );
        let mut out = Config {
            active_profile: Some("a".into()),
            render: Some(RenderConfig {
                meter_rate: Some(7.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        out.keep_inactive_profiles(&permanent);
        out.sync_active_profile();
        assert_eq!(out.profiles["a"].meter_rate, Some(7.0));
        assert_eq!(out.profiles["b"].osc, Some(true));
    }

    /// Operations about a running profile the file does not have: a create
    /// after the file went away makes it as the running profile's (not a
    /// `default` one's), and a rename of a profile only a handoff holds
    /// renames the running one, leaving the file as it was.
    #[test]
    fn operations_on_a_running_profile_the_file_lacks() {
        // What runs is not in the file made anew: it stays unsaved, for
        // a create and a rename alike. A switch to a profile the file does
        // not have is refused before the Save that comes with it makes it.
        for way in ["create", "rename", "switch"] {
            let (path, control) = running_a_over_a_file_on_b(&format!("gone-{way}"));
            control.mark_clean();
            std::fs::remove_file(&path).unwrap();
            match way {
                "create" => {
                    run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["d"]);
                    let config = Config::load(&path).unwrap();
                    assert_eq!(config.active_profile_name(), "a");
                    assert_eq!(config.profile_names(), ["a", "d"]);
                    assert_eq!(control.profiles_info().names, ["a", "d"]);
                }
                "rename" => {
                    run(
                        &control,
                        osc_contract::CONTROL_PROFILE_RENAME,
                        &["a", "main"],
                    );
                    assert_eq!(control.running_profile().as_deref(), Some("main"));
                }
                _ => {
                    let errors = run(
                        &control,
                        osc_contract::CONTROL_PROFILE_SWITCH,
                        &["default", "save"],
                    );
                    assert!(
                        errors.iter().any(|e| e.contains("unknown profile")),
                        "{errors:?}"
                    );
                    assert!(!path.exists(), "the refused switch saved");
                    assert_eq!(control.running_profile().as_deref(), Some("a"));
                    let _ = std::fs::remove_dir_all(path.parent().unwrap());
                    continue;
                }
            }
            assert!(
                control.config_dirty.load(Ordering::Relaxed),
                "{way}: shown saved"
            );
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }

        let (path, control) = running_a_over_a_file_on_b("handoff-only-rename");
        let mut config = Config::load(&path).unwrap();
        let mut handoff = config.clone();
        handoff.seat_profile("a");
        let sidecar = renderer::config::live_sidecar_path(&path);
        handoff.save_without_backup(&sidecar).unwrap();
        config.profiles.remove("a");
        config.save(&path).unwrap();
        control.set_profiles_info(Config::load(&path).unwrap().profiles_info_running("a"));
        let before = std::fs::read_to_string(&path).unwrap();
        let errors = run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["a", "c"]);
        assert_eq!(
            control.running_profile().as_deref(),
            Some("a"),
            "{errors:?}"
        );
        run(
            &control,
            osc_contract::CONTROL_PROFILE_RENAME,
            &["a", "main"],
        );
        assert_eq!(control.running_profile().as_deref(), Some("main"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(control.profiles_info().names, ["b", "c", "main"]);
        assert!(control.config_dirty.load(Ordering::Relaxed));
        assert_eq!(
            Config::load(&sidecar).unwrap().active_profile_name(),
            "main",
            "the handoff renamed with it"
        );
        renderer::config::discard_live_sidecar(&path);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A standby resume names the handed-over profile running, among the
    /// profiles the file has as saved: not the list the handoff carried
    /// (one deleted since listed, one created since missing).
    #[test]
    fn a_standby_resume_lists_the_files_profiles() {
        let (path, control) = running_a_over_a_file_on_b("resume-names");
        let mut handoff = Config::load(&path).unwrap();
        handoff.seat_profile("a");
        handoff.create_profile("deleted").unwrap();
        handoff
            .save_without_backup(&renderer::config::live_sidecar_path(&path))
            .unwrap();
        let mut config = Config::load(&path).unwrap();
        config.create_profile("new").unwrap();
        config.save(&path).unwrap();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let clients = Arc::new(OscClientRegistry::new(Duration::from_secs(5)));
        adopt_handoff_live_state(
            &control,
            &socket,
            &clients,
            &Arc::new(GaintableCache::new()),
        );
        let info = control.profiles_info();
        assert_eq!(info.active, "a");
        assert_eq!(info.names, ["a", "b", "c", "new"]);
        renderer::config::discard_live_sidecar(&path);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A profile created while A runs over a file active on B starts from
    /// A's section, not B's: what the live state does not model (a key
    /// this build does not know) is A's.
    #[test]
    fn a_create_starts_from_the_running_profiles_section() {
        let (path, control) = running_a_over_a_file_on_b("create-seat");
        let mut config = Config::load(&path).unwrap();
        let key = serde_yaml_ng::Value::from("future_key");
        config
            .render
            .as_mut()
            .unwrap()
            .extra
            .insert(key.clone(), "of_b".into());
        config
            .profiles
            .get_mut("a")
            .unwrap()
            .extra
            .insert(key.clone(), "of_a".into());
        config.save(&path).unwrap();

        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["d"]);
        let config = Config::load(&path).unwrap();
        let created = config.profile_render("d").expect("d created");
        assert_eq!(created.extra.get(&key), Some(&"of_a".into()));
        assert_eq!(
            config.profile_render("b").unwrap().extra.get(&key),
            Some(&"of_b".into()),
            "b as it was"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The stored tracking source of a profile of the file.
    fn source_of(path: &std::path::Path, profile: &str) -> Option<String> {
        Config::load(path)
            .unwrap()
            .profile_render(profile)
            .and_then(|r| r.binaural.clone())
            .and_then(|b| b.head_tracking)
            .and_then(|h| h.source)
    }

    /// The review's fixture (#914, thread 4796822313): a handoff for A with
    /// a chosen Nx source over a file active on B, which stores a source
    /// this build does not know.
    fn nx_for_a_over_future_b(tag: &str) -> (std::path::PathBuf, Arc<RendererControl>) {
        let (path, control) = running_a_over_a_file_on_b(tag);
        let mut config = Config::load(&path).unwrap();
        config
            .render
            .as_mut()
            .unwrap()
            .binaural
            .get_or_insert_with(Default::default)
            .head_tracking
            .get_or_insert_with(Default::default)
            .source = Some("future_b".into());
        config.save(&path).unwrap();
        let mut live = control.live.write();
        live.binaural.tracking.source = renderer::binaural::HeadTrackingSource::Nx;
        live.binaural.tracking.source_chosen = true;
        drop(live);
        (path, control)
    }

    /// The review's case: `switch [C, "save"]` writes Nx into A and leaves
    /// B's source alone; `switch [B]` switches.
    #[test]
    fn save_and_switch_writes_the_chosen_source_into_the_running_profile() {
        for target in ["c", "b"] {
            let (path, control) = nx_for_a_over_future_b(&format!("switch-source-{target}"));
            if target == "c" {
                run(
                    &control,
                    osc_contract::CONTROL_PROFILE_SWITCH,
                    &["c", "save"],
                );
                assert_eq!(source_of(&path, "a").as_deref(), Some("nx"));
            } else {
                run(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
                assert_eq!(source_of(&path, "a"), None, "no save asked");
            }
            assert_eq!(source_of(&path, "b").as_deref(), Some("future_b"));
            assert_eq!(control.running_profile().as_deref(), Some(target));
            assert_eq!(Config::load(&path).unwrap().active_profile_name(), target);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// The same case, for the operations that are not a switch: each one
    /// leaves A advertised as the profile running (it is A's Nx state that
    /// plays), never B, and B's section as the file has it. Running A cannot
    /// be deleted; a new profile is a copy of A's state, not of B's; a
    /// rename of A is followed; B, the file's active profile, is not A's to
    /// delete.
    #[test]
    fn every_bookkeeping_operation_advertises_the_running_profile() {
        let (path, control) = nx_for_a_over_future_b("bookkeeping-source");
        let advertised = |expected: &str, after: &str| {
            assert_eq!(control.profiles_info().active, expected, "after {after}");
            assert_eq!(
                control.running_profile().as_deref(),
                Some(expected),
                "after {after}"
            );
            assert_eq!(
                control.live.read().binaural.tracking.source,
                renderer::binaural::HeadTrackingSource::Nx,
                "after {after}"
            );
            assert_eq!(
                source_of(&path, "b").as_deref(),
                Some("future_b"),
                "after {after}"
            );
            assert_eq!(
                Config::load(&path).unwrap().active_profile_name(),
                "b",
                "after {after}"
            );
        };

        let before = std::fs::read_to_string(&path).unwrap();
        run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["a"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        advertised("a", "delete of the running profile");
        run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["b"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        advertised("a", "delete of the file's active profile");

        run(&control, osc_contract::CONTROL_PROFILE_DELETE, &["c"]);
        assert_eq!(control.profiles_info().names, ["a", "b"]);
        advertised("a", "delete of another profile");

        run(&control, osc_contract::CONTROL_PROFILE_CREATE, &["d"]);
        assert_eq!(source_of(&path, "d").as_deref(), Some("nx"));
        assert_eq!(source_of(&path, "a"), None, "a create saves nothing");
        advertised("a", "create");

        run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["d", "e"]);
        assert_eq!(control.profiles_info().names, ["a", "b", "e"]);
        advertised("a", "rename of another profile");

        run(&control, osc_contract::CONTROL_PROFILE_RENAME, &["a", "z"]);
        assert_eq!(control.profiles_info().names, ["b", "e", "z"]);
        advertised("z", "rename of the running profile");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
