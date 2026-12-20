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
        let message = format!("profile operation refused: {e}");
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
    let Some(path) = control.config_path() else {
        log::warn!("OSC {addr}: no config path available");
        return true;
    };

    // A file that fails to parse is refused outright: every operation below
    // ends in a write, which would replace it with defaults, or (a rename to
    // the same name) needs the file to say whether the profile exists.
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
                Ok(()) => log::warn!("OSC {addr} '{name}': unknown profile"),
            }
        }
        broadcast_profiles_state(control, socket, clients);
        return true;
    }

    let mut switched_layout = None;
    if is_switch {
        // Switching to the already-active profile must be a true no-op: the
        // full switch path would wipe runtime speaker gains/mutes and force a
        // gratuitous rebuild. Re-broadcast so an optimistic client resyncs.
        if name == config.active_profile_name() {
            broadcast_profiles_state(control, socket, clients);
            return true;
        }
        // Preflight the target BEFORE committing anything: a profile whose
        // layout file went missing, or whose room or distance model the
        // engine cannot take, must fail the switch outright, not half-apply
        // its params on the previous layout while reporting success.
        match preflight_profile(config.profiles.get(&name)) {
            // Applied as checked: once the switch is committed, nothing is
            // read again that could fail.
            Ok(layout) => switched_layout = layout,
            Err(e) => {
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
    let created_from_live = if addr == osc_contract::CONTROL_PROFILE_CREATE {
        let mut live = config.clone();
        // Without the host amend, as a switch-in re-seeds: host-owned fields
        // (output device, live input, resampling, latency) only take effect
        // at engine start, so the new profile keeps the file's.
        runtime_control::persist::store_live_into_config(control, None, &mut live);
        let mut render = live.render.unwrap_or_default();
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
        log::warn!("OSC {addr} '{name}': {e}");
        broadcast_profiles_state(control, socket, clients);
        return true;
    }

    // A switch replaces the live state with the file's, so a pending handoff
    // overlay (the outgoing profile's unsaved edits) goes with it. The others
    // leave those edits pending: the overlay gets the same bookkeeping, or a
    // handoff would bring the old profile list back.
    let written = if is_switch {
        runtime_control::persist::commit_config(&path, &config)
    } else {
        config.save(&path).map(|()| {
            renderer::config::amend_live_overlay(&path, |overlay| {
                if let Err(e) = operation(overlay) {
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

    control.set_profiles_info(config.profiles_info());

    if is_switch {
        let applied = match config.render.as_ref() {
            Some(render) => apply_checked_section(
                render,
                switched_layout,
                control,
                socket,
                clients,
                gaintable_cache,
            ),
            None => Ok(()),
        };
        if let Err(e) = applied {
            // Checked before the commit, so not expected: the engine keeps
            // the state it ran, which no longer is the file's.
            refused_section_is_unsaved(control);
            let message = format!("profile switch '{name}' not applied: {e}");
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
    log::info!(
        "OSC {addr}: '{name}' done (active profile '{}')",
        config.active_profile_name()
    );
    true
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
        Some(path) => renderer::speaker_layout::SpeakerLayout::from_file(path)
            .map(Some)
            .map_err(|e| anyhow::anyhow!("layout '{}' failed to load: {e}", path.display())),
        None => Ok(None),
    }
}

/// The layout a profile's render section plays on ([`resolve_profile_layout`]),
/// once the section is known to be one the running engine can take
/// (`renderer_build::check_render_config_live`): the checks a section read
/// into the engine must pass before anything is changed. The section is
/// read as a switch reads it: a room stored in metres is derived into its
/// ratio keys first, so stale ratio keys next to the metres that win over
/// them refuse nothing.
fn preflight_profile(
    render: Option<&renderer::config::RenderConfig>,
) -> anyhow::Result<Option<renderer::speaker_layout::SpeakerLayout>> {
    let Some(render) = render else {
        return Ok(None);
    };
    let mut section = render.clone();
    section.normalize_room_meters();
    crate::renderer_build::check_render_config_live(&section)?;
    resolve_profile_layout(Some(&section))
}

/// A refused section leaves the engine on the state it ran, which is not
/// the file's any more: it is unsaved, and the clients' save indicator says
/// so even if the refusal itself reached none of them.
fn refused_section_is_unsaved(control: &RendererControl) {
    control.mark_dirty();
    control.bump_live_state();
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
    if let Err(e) = apply_switched_profile(&config, control, socket, clients, gaintable_cache) {
        // The engine keeps the state it ran before the yield, coherent, and
        // says why it did not take the handed-over one.
        // Not kept as the overlay a later restart or engine would start
        // from either.
        renderer::config::clear_live_overlay_cache(&path);
        refused_section_is_unsaved(control);
        let message = format!("standby resume: the handed-over state was not adopted: {e}");
        log::error!("{message}");
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_CONFIG_SAVE_ERROR,
            &message,
        );
        return;
    }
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
    if let Err(e) = apply_switched_profile(&config, control, socket, clients, gaintable_cache) {
        // The engine keeps the state it ran, coherent, and unsaved; the
        // profile list and a handoff left behind stay as they were.
        refused_section_is_unsaved(control);
        let message = format!("reload refused: {e}");
        log::warn!("OSC reload_config: {message}");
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
/// A section the engine cannot take (a layout file that does not load, a
/// room or distance model that does not parse) is an error before anything
/// changes: the engine keeps the state it ran, layout and live params alike.
fn apply_switched_profile(
    config: &renderer::config::Config,
    control: &Arc<RendererControl>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) -> anyhow::Result<()> {
    let Some(render) = config.render.as_ref() else {
        return Ok(());
    };

    let new_layout = preflight_profile(Some(render))?;
    apply_checked_section(
        render,
        new_layout,
        control,
        socket,
        clients,
        gaintable_cache,
    )
}

/// [`apply_switched_profile`] for a section [`preflight_profile`] passed,
/// with the layout it resolved.
fn apply_checked_section(
    render: &renderer::config::RenderConfig,
    new_layout: Option<renderer::speaker_layout::SpeakerLayout>,
    control: &Arc<RendererControl>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) -> anyhow::Result<()> {
    // Nothing changes on a section the engine cannot take, whoever calls.
    crate::renderer_build::check_render_config_live(render)?;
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

    // Checked on entry, before the layout was staged.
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
    /// handoff sidecar each write the room played, in metres.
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
                ] {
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
                        _ => {}
                    }
                    write_file(&path, op, section.clone());

                    let control = fixture_control();
                    control.set_config_path(path.clone());
                    control.with_editable_layout(|layout| layout.radius_m = running_radius);
                    apply(op, &control);

                    let radius = scale.unwrap_or(own_radius);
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
                    // sidecar a quit or a yield leaves; a start on what each
                    // wrote plays it again.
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
                    for (what, written) in [
                        ("the Save", saved),
                        ("the created profile", created),
                        ("the handoff", handed_over.render.unwrap()),
                    ] {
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
        assert_eq!(cells, 36);
        assert!(failed.is_empty(), "\n{}", failed.join("\n"));
    }

    /// A section the engine cannot play (a room ratio that overflows or does
    /// not parse, next to a scale; a distance model it does not know) changes
    /// nothing on any path that reads a section into the running engine
    /// (a switch, a save-and-switch, a reload in place, a standby resume
    /// from the saved file or from a handed-over state), whichever layout the section plays on: the layout keeps its
    /// radius and speakers, the live room and options and the load status
    /// stay the outgoing ones, and the refusal reaches the clients. A switch
    /// is not committed (the file is left as it was, and a clean state stays
    /// clean); a reload keeps the profile list and a handoff left behind; a
    /// resume does not keep the refused state as the overlay a later start
    /// would read. The state a reload or a resume keeps is no longer the
    /// file's, so it is unsaved even when it was clean.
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
                                let expected_unsaved = unsaved_before || !op.contains("switch");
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

    /// A profile whose room is stored in metres plays them, whatever ratio
    /// keys sit next to them (the metres win at a switch): stale, even
    /// malformed, ratio keys do not refuse the switch.
    #[test]
    fn stale_ratio_keys_next_to_metres_do_not_refuse_a_switch() {
        let dir = TempDir::new("orender-profile-stale-ratio");
        let path = dir.join("config.yaml");
        write_file(
            &path,
            "switch",
            RenderConfig {
                room_width_m: Some(8.0),
                room_ratio: Some("1,abc,1".into()),
                ..Default::default()
            },
        );
        let control = fixture_control();
        control.set_config_path(path.clone());
        handle(&control, osc_contract::CONTROL_PROFILE_SWITCH, &["b"]);
        assert_eq!(Config::load(&path).unwrap().active_profile_name(), "b");
        assert_eq!(control.editable_layout().radius_m, 4.0);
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
            "missing layout link" => {
                b.current_layout = None;
                b.speaker_layout = Some(dir.join("missing.yaml"));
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
                        for break_b in ["overflowing ratio", "missing layout link"] {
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
                                                render_cfg: handed_over.render.as_ref(),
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
}
