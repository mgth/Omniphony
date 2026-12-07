use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use renderer::config::{ConfigLoadStatus, RenderConfig};
use renderer::live_params::{LiveParams, RendererControl};

use crate::HostControlHandler;

pub struct SaveLiveConfigResult {
    pub path: std::path::PathBuf,
    pub restart_required: bool,
}

#[inline]
fn round6(v: f32) -> f32 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

/// Save the live config to disk at the control's config path. The audio-free
/// core writes core fields (renderer/layout/speakers/loudness/DRC/monitoring);
/// the optional host handler (e.g. `host_audio::HostAudio`) appends its own
/// fields (output device, live input, latency target and its loop) via
/// [`HostControlHandler::amend_saved_config`] before the file is written.
///
/// The state is written under the profile the engine runs
/// ([`running_profile_in`]): into `render` when the file has that profile
/// active, into its `profiles` entry otherwise (made if the file has none),
/// and the file's active profile and its `render` are then left as they are.
pub fn save_live_config(
    control: &Arc<RendererControl>,
    host: Option<&dyn HostControlHandler>,
) -> Result<SaveLiveConfigResult> {
    let path = {
        let guard = control.config_path.lock();
        guard
            .as_ref()
            .cloned()
            .ok_or_else(|| anyhow!("no config path available"))?
    };

    refuse_live_state_from_defaults(control, &path)?;
    let mut config = renderer::config::Config::load_for_update(&path)?;
    write_inline_filters(control, &path)?;
    // The tracking-source choices made so far are the ones this Save writes.
    let source_choices = {
        let live = control.live.read();
        let tracking = &live.binaural.tracking;
        tracking.source_chosen.then_some(tracking.source_choices)
    };
    let running = running_profile_for_write(control, &mut config, &path);
    store_live(control, host, config.profile_render_or_new(&running), true);
    // Whether the file keeps a source this build does not know: a choice
    // made after this Save then has that value to replace.
    let stored_unknown = config
        .profile_render(&running)
        .and_then(|r| r.binaural.as_ref())
        .and_then(|b| b.head_tracking.as_ref())
        .and_then(|ht| ht.source.as_deref())
        .is_some_and(|s| renderer::binaural::HeadTrackingSource::parse(s).is_none());
    // A deliberate save supersedes any pending live-handoff overlay.
    commit_config(&path, &config)?;
    control.mark_clean();
    let mut live = control.live.write();
    let tracking = &mut live.binaural.tracking;
    tracking.stored_source_unknown = stored_unknown;
    // The file holds that choice now: it is spent. What the file is given
    // later (a newer build's source) is kept by the next Save, unless a
    // source was chosen meanwhile, which stays pending.
    if source_choices == Some(tracking.source_choices) {
        tracking.source_chosen = false;
    }
    drop(live);
    Ok(SaveLiveConfigResult {
        path,
        restart_required: false,
    })
}

/// Directory, next to the config file, where a Save writes the inline
/// correction filters of the active profile.
pub const INLINE_FILTER_DIR: &str = "room-correction";

/// Write every unsaved inline correction filter (`LiveParams::inline_filters`,
/// a measurement client's upload) as a mono float WAV file under
/// `room-correction/<profile>/` next to the config file at `config_path`
/// ([`write_inline_filter_files`]), point its speaker's `correction_filter`
/// at it, and drop the inline filter: the speaker then plays the file, the
/// same taps. Only the Save does this (docs/persistence-policy.md): inline
/// filters are render state. An inline filter whose speaker no longer exists
/// (renamed or removed) is dropped without a file. Fails before touching the
/// layout if a file cannot be written.
pub fn write_inline_filters(control: &RendererControl, config_path: &Path) -> Result<()> {
    if control.live.read().inline_filters.is_empty() {
        return Ok(());
    }
    let profile = control.profiles_info().active;
    let written = write_inline_filter_files(control, config_path, &profile)?;
    control.with_editable_layout(|layout| {
        for speaker in &mut layout.speakers {
            if let Some((_, file)) = written.iter().find(|(name, _)| *name == speaker.name) {
                speaker.correction_filter = Some(file.clone());
            }
        }
    });
    control.live.write().inline_filters = Default::default();
    crate::osc::refresh_output_filters(control);
    log::info!(
        "saved {} inline correction filter(s) for profile '{profile}'",
        written.len()
    );
    Ok(())
}

/// Profile creation's share of [`write_inline_filters`]: the unsaved inline
/// filters written as files for the new profile `profile` and named in
/// `render`'s layout (the live state [`store_live_into_config`] copied into
/// it), while the live state keeps them unsaved for the active profile.
pub fn store_inline_filters_into(
    control: &RendererControl,
    config_path: &Path,
    profile: &str,
    render: &mut RenderConfig,
) -> Result<()> {
    if control.live.read().inline_filters.is_empty() {
        return Ok(());
    }
    let written = write_inline_filter_files(control, config_path, profile)?;
    if let Some(layout) = render.current_layout.as_mut() {
        for speaker in &mut layout.speakers {
            if let Some((_, file)) = written.iter().find(|(name, _)| *name == speaker.name) {
                speaker.correction_filter = Some(file.clone());
            }
        }
    }
    Ok(())
}

/// Write the inline filter of every speaker of the editable layout that has
/// one under `room-correction/<profile>/`, and say which file each speaker's
/// went to. A file is never rewritten: its name carries the filter's rate and
/// content hash, so a saved configuration that names it (another profile
/// created from this one, an earlier Save) keeps the filter it was saved
/// with. The same filter saved again reuses its file; a name taken by other
/// bytes (a hash collision, a file edited by hand) moves on to a numbered
/// one.
fn write_inline_filter_files(
    control: &RendererControl,
    config_path: &Path,
    profile: &str,
) -> Result<Vec<(String, String)>> {
    let inline = control.live.read().inline_filters.clone();
    let dir = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(INLINE_FILTER_DIR)
        .join(file_stem(profile));
    let layout = control.editable_layout();
    let mut written = Vec::new();
    for speaker in &layout.speakers {
        let Some(samples) = inline.get(&speaker.name) else {
            continue;
        };
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow!("cannot create {}: {e}", dir.display()))?;
        let bytes = renderer::output_correction::filter_wav(samples.sample_rate, &samples.taps);
        let base = format!(
            "{}-{}-{:016x}",
            file_stem(&speaker.name),
            samples.sample_rate,
            samples.hash
        );
        let mut n = 1;
        let file = loop {
            let stem = if n == 1 {
                base.clone()
            } else {
                format!("{base}-{n}")
            };
            let file = dir.join(format!("{stem}.wav"));
            match std::fs::read(&file) {
                Ok(existing) if existing == bytes => break file,
                Ok(_) => {
                    n += 1;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(anyhow!("cannot read {}: {e}", file.display())),
            }
            let temp = dir.join(format!(".{stem}.wav.tmp"));
            std::fs::write(&temp, &bytes)
                .and_then(|()| std::fs::rename(&temp, &file))
                .map_err(|e| {
                    let _ = std::fs::remove_file(&temp);
                    anyhow!(
                        "cannot write the correction filter of {} to {}: {e}",
                        speaker.name,
                        file.display()
                    )
                })?;
            break file;
        };
        written.push((speaker.name.clone(), file.to_string_lossy().into_owned()));
    }
    Ok(written)
}

/// `name` as a file name: letters, digits, `-`, `_` and `.` kept, anything
/// else `_`; never empty or hidden.
fn file_stem(name: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = stem.trim_start_matches('.');
    if stem.is_empty() {
        "output".to_string()
    } else {
        stem.to_string()
    }
}

/// The profile a write by this engine lands in: the one it runs
/// ([`RendererControl::running_profile`]), whichever profile `config`, the
/// file as it is now, has active. A control no host seeded runs none of its
/// own, and follows the file.
fn running_profile_in(control: &RendererControl, config: &renderer::config::Config) -> String {
    control
        .running_profile()
        .unwrap_or_else(|| config.active_profile_name().to_string())
}

/// [`running_profile_in`] for a write that starts from `config`, what
/// `path` holds now. A file that does not exist has no active profile of
/// its own to leave alone: the file the write makes is the running
/// profile's, active under its name, and not a default profile on built-in
/// defaults with the running one beside it.
fn running_profile_for_write(
    control: &RendererControl,
    config: &mut renderer::config::Config,
    path: &Path,
) -> String {
    own_a_missing_file(config, path, control.running_profile().as_deref());
    running_profile_in(control, config)
}

/// A file that does not exist yet is made as the running profile's: it
/// names `running` active. See [`running_profile_for_write`].
pub fn own_a_missing_file(
    config: &mut renderer::config::Config,
    path: &Path,
    running: Option<&str>,
) {
    if let Some(running) = running
        && !path.exists()
    {
        config.active_profile = Some(running.to_string());
    }
}

/// Refuse to write the live state over `path` while it is the defaults the
/// engine fell back to because the file failed to parse when it was loaded
/// (`config_status = parse_error`). Parsing the file again at write time is
/// not enough: once the user has fixed it, it parses, and the Save would then
/// replace their layout with those defaults. Only re-reading the file into the
/// live state lifts this: a reload (a restart on the CLI) or a profile switch,
/// which both set the status again.
fn refuse_live_state_from_defaults(control: &RendererControl, path: &Path) -> Result<()> {
    if control.config_status().as_deref() == Some(ConfigLoadStatus::ParseError.as_str()) {
        bail!(
            "{} failed to parse when it was loaded, so the engine is running on built-in \
             defaults and a save would replace the file with them; fix or remove the file, \
             press Reload, then save",
            path.display()
        );
    }
    Ok(())
}

/// Serialize the current live state into a complete config file at `out_path`,
/// amending a base config loaded from `base_path`. Does NOT mark the live
/// state clean, does NOT notify clients and keeps no `.bak` — used by the
/// shutdown handoff, which writes the live-state sidecar next to the
/// persistent config. A base that fails to parse is read as defaults here:
/// the sidecar then carries what the engine is actually running on, and
/// `out_path` is never the base itself.
///
/// The sidecar is the running profile's ([`running_profile_in`]): it names
/// that profile active and its `render` is the live state over that
/// profile's section of the base, whichever profile the base has active
/// (kept as its `profiles` entry), so that the next instance runs, and
/// saves, the profile this one ran ([`renderer::config::Config::seat_profile`]).
pub fn save_live_config_to_path(
    control: &Arc<RendererControl>,
    host: Option<&dyn HostControlHandler>,
    base_path: &std::path::Path,
    out_path: &std::path::Path,
) -> Result<()> {
    let mut config = renderer::config::Config::load_or_default(base_path);
    let running = running_profile_for_write(control, &mut config, base_path);
    config.seat_profile(&running);
    // A copy of what plays, which the next instance starts from: each
    // sensor's frame as the live state reads it, not what the file got
    // meanwhile.
    store_live(
        control,
        host,
        config.render.get_or_insert_with(Default::default),
        false,
    );
    // The next instance reads `config_status` from the file, which the user
    // may have fixed meanwhile: tell it this state is still the fallback.
    config.live_from_parse_error =
        control.config_status().as_deref() == Some(ConfigLoadStatus::ParseError.as_str());
    config.save_without_backup(out_path)?;

    Ok(())
}

/// Serialize the current live state into `config.render` (creating the render
/// section if needed) without touching disk. The write half of
/// [`save_live_config_to_path`], shared with the OSC profile operations, which
/// commit the live state into the outgoing profile before switching
/// (docs/config-profiles.md).
pub fn store_live_into_config(
    control: &Arc<RendererControl>,
    host: Option<&dyn HostControlHandler>,
    config: &mut renderer::config::Config,
) {
    store_live(
        control,
        host,
        config.render.get_or_insert_with(Default::default),
        true,
    );
}

/// [`store_live_into_config`] for a new config that copies what plays (a
/// profile created from the live state; the handoff sidecar does the same):
/// each sensor's frame is the one the live state reads, neutral included,
/// never what `config` held for it.
pub fn store_live_copy_into_config(
    control: &Arc<RendererControl>,
    config: &mut renderer::config::Config,
) {
    store_live(
        control,
        None,
        config.render.get_or_insert_with(Default::default),
        false,
    );
}

/// Serialize the live state into `render`, the section of the profile the
/// state belongs to. `keep_unread_frames`: whether a sensor the live state
/// never captured nor read keeps the frame `render` holds for it (an update
/// of the file the state came from), or reads neutral like it does live (a
/// copy).
fn store_live(
    control: &Arc<RendererControl>,
    host: Option<&dyn HostControlHandler>,
    render: &mut RenderConfig,
    keep_unread_frames: bool,
) {
    let live = control.live.read();
    // The sensors whose captures the config held, before the options below
    // name the live ones.
    let stored_sensors = renderer::binaural::HeadTrackingSource::EACH.map(|source| {
        render
            .binaural
            .as_ref()
            .and_then(|b| b.head_tracking.as_ref())
            .and_then(|ht| renderer::options::stored_sensor(ht, source))
    });
    render.set_bridges(&control.bridge_paths());
    render.input_pipe = control
        .input_path()
        .map(|value| std::path::PathBuf::from(value.trim()))
        .filter(|path| !path.as_os_str().is_empty());

    let mut layout_snapshot = control.editable_layout();
    for (idx, spk) in layout_snapshot.speakers.iter_mut().enumerate() {
        if let Some(lp) = live.speakers.get(&idx) {
            spk.delay_ms = lp.delay_ms.max(0.0);
            spk.gain_db = renderer::live_params::speaker_gain_db(lp.gain);
        }
    }
    layout_snapshot.radius_m = round6(layout_snapshot.radius_m);
    // A layout without a speaker cannot play (no start, switch or reload
    // takes it), so no write keeps one: the section's layout stays. Every
    // live writer comes through here (the Save, a save-and-switch, a
    // Create, the handoff); the OSC layout edits refuse to empty it first.
    if layout_snapshot.speakers.is_empty() {
        log::warn!("the live layout has no speaker; the configured layout is kept");
    } else {
        render.current_layout = Some(layout_snapshot);
        render.speaker_layout = None;
    }

    // Every plugin's param values — backends, object generators, the phantom
    // stage — persisted verbatim (an empty map is skipped); the legacy keys
    // they were migrated from are dropped.
    control.plugin_params().store_to_config(render);
    // VBAP spread tuning (min/max, from_distance, distance range/curve, size
    // policy) now lives in the generic param bag (`render.backend_params`,
    // written above). Drop the legacy dedicated keys on save; an old config
    // carrying them is still migrated into the bag on load.
    render.vbap_spread_min = None;
    render.vbap_spread_max = None;
    render.spread_from_distance = None;
    render.spread_distance_range = None;
    render.spread_distance_curve = None;
    render.size_to_spread_mode = None;
    // Declared live options (registry rows: auto-gain, loudness, ramp mode,
    // DRC, the fixed-channel family, the room, …) + their param bags and the
    // virtual bed: one call covers what the OSC targeted persists cover, so
    // the full save and the per-option writes cannot drift. After the layout:
    // the room is written in metres against its radius.
    renderer::options::store_live_to_config(
        render,
        &live,
        &renderer::options::OptionEnv::of(control),
    );
    // Monitoring cadences: the renderer is the source of truth, so always
    // persist the current values (read lock-free from RendererControl).
    render.meter_rate = Some(round6(control.meter_rate_hz()));
    render.diag_rate = Some(round6(control.diag_rate_hz()));
    // Binaural: the options are registry rows (stored above). Kept here: the
    // ear mutes, and the head-tracking recenter reference and axis
    // calibration, which a capture writes itself (the persistence policy's
    // exception, at once or left for the Save: its capture table) and an
    // explicit Save carries through; both are
    // omitted when back at identity to keep the YAML clean.
    let bin = render.binaural.get_or_insert_with(Default::default);
    bin.ear_mutes = Some([live.binaural.ears[0].muted, live.binaural.ears[1].muted]);
    let tracking = &live.binaural.tracking;
    let ht = bin.head_tracking.get_or_insert_with(Default::default);
    // A copy of a state that names no OSC sensor (tracking over OSC off,
    // none remembered) names none either: what `config` holds for one is
    // not what plays.
    if !keep_unread_frames && tracking.address.is_none() && tracking.osc_sensor.is_none() {
        ht.osc_sensor = None;
        let (reference, axes) =
            ht.frame_quats_mut(renderer::binaural::HeadTrackingSource::Osc.as_str());
        *reference = None;
        *axes = None;
    }
    // One sensor per source: the one its live address or port names. Its
    // frame as the live state knows it; one the live state never captured
    // nor read keeps what the config holds for it if the config names that
    // very sensor, and has none otherwise (a sensor never captured from).
    for (i, source) in renderer::binaural::HeadTrackingSource::EACH
        .into_iter()
        .enumerate()
    {
        // Tracking over OSC off: the sensor the file names for it
        // (`osc_sensor`, written by the address row above).
        let Some(sensor) = tracking
            .sensor_of(source)
            .or_else(|| renderer::options::stored_sensor(ht, source))
        else {
            // No sensor to file them under: what the file holds stays.
            continue;
        };
        let known = tracking.frames.get(&sensor);
        if keep_unread_frames && known.is_none() && Some(&sensor) == stored_sensors[i].as_ref() {
            continue;
        }
        let frame = known.unwrap_or_default();
        let (reference, axes) = ht.frame_quats_mut(source.as_str());
        put_rotation(reference, frame.reference);
        put_rotation(axes, frame.axes);
    }
    ht.prune_sensors();

    // barycenter / experimental_distance params now live in the generic param bag
    // (`render.backend_params`, written below), so drop the legacy dedicated keys
    // on save. Reading an old config still migrates them into the bag on load.
    render.experimental_distance_distance_floor = None;
    render.experimental_distance_min_active_speakers = None;
    render.experimental_distance_max_active_speakers = None;
    render.experimental_distance_position_error_floor = None;
    render.experimental_distance_position_error_nearest_scale = None;
    render.experimental_distance_position_error_span_scale = None;
    // The hybrid curve is a point list, kept out of the registry; the legs,
    // smoothing and metric are registry rows (stored above).
    let default_curve = renderer::live_params::HybridLiveParams::default().curve;
    render.hybrid_curve = (live.hybrid.curve != default_curve).then(|| live.hybrid.curve.clone());
    render.barycenter_localize = None;

    drop(live);

    // Audio output, live input, latency target and its loop — written
    // by the host's `host_audio::HostAudio` (via the trait). The audio-free
    // core never references those fields directly.
    if let Some(h) = host {
        h.amend_saved_config(render);
    }
}

/// Write `config` to `path` as the new persistent config, then drop the
/// live-handoff sidecar and overlay cache next to it.
///
/// Every write of the *whole* live state to `config.yaml` goes through here —
/// the full save and a profile operation — because each one supersedes
/// whatever a previous instance left in the sidecar when it fell back and tore
/// down: a stale sidecar must not override the file on the next boot. A
/// targeted per-field persist does not: it writes one field and amends the
/// overlay instead ([`persist_render_fields_to_path`]). (The shutdown handoff,
/// which *writes* the sidecar, is the other writer that does not.)
pub fn commit_config(path: &Path, config: &renderer::config::Config) -> Result<()> {
    config.save(path)?;
    renderer::config::discard_live_sidecar(path);
    Ok(())
}

/// One targeted write-back: the config field(s) a live change must reach the
/// file right away, instead of waiting for an explicit Save.
///
/// `store` reads the live value and writes it into the render section; a
/// skip-if-default writer keeps a default value out of the file entirely.
/// Only view state is written this way (docs/persistence-policy.md). Carried in
/// [`crate::osc::ControlEffects::persist`] by the handlers and performed by the
/// engine, which owns the I/O.
#[derive(Debug, Clone, Copy)]
pub struct PersistOp {
    /// What is written, for the log.
    pub what: &'static str,
    pub store: PersistStore,
}

/// Where a [`PersistOp`] reads the value it writes.
#[derive(Debug, Clone, Copy)]
pub enum PersistStore {
    /// A capture of the live parameters, which the file must hold: `false`
    /// when it has no place there yet (a capture of a sensor the file does
    /// not name, other than neutral): it stays unsaved, for the Save, as it
    /// does when the write fails.
    Live(fn(&mut RenderConfig, &LiveParams) -> bool),
    /// A value `RendererControl` holds outside them (the cadence atomics).
    Control(fn(&mut RenderConfig, &RendererControl)),
}

impl PersistOp {
    /// The head-tracking recenter reference, so the chosen "forward" survives
    /// an engine rebuild (mpv track change) and a restart.
    pub const HEAD_CENTER: Self = Self {
        what: "head recenter",
        // Of the sensor that supplied the capture, under its own name, and
        // of no other: the source selected may have changed since, the file
        // may name yet another (a choice not saved), and what the file holds
        // for the other sensors is not this write's to touch.
        store: PersistStore::Live(|render, live| store_capture(render, live, false)),
    };

    /// The sensor-to-head axis calibration, next to the recenter reference.
    pub const HEAD_AXES: Self = Self {
        what: "head axes",
        store: PersistStore::Live(|render, live| store_capture(render, live, true)),
    };

    /// The meter publication cadence: view state (when it waits for a Save:
    /// the cadence table of docs/persistence-policy.md, "Which profile a write lands in").
    pub const METER_RATE: Self = Self {
        what: "meter rate",
        store: PersistStore::Control(|render, control| {
            render.meter_rate = Some(round6(control.meter_rate_hz()));
        }),
    };

    /// The diagnostics publication cadence: view state, like the meter's.
    pub const DIAG_RATE: Self = Self {
        what: "diag rate",
        store: PersistStore::Control(|render, control| {
            render.diag_rate = Some(round6(control.diag_rate_hz()));
        }),
    };
}

/// Write the frame of the sensor last captured from (its axes, or its
/// reference) into `render`, only when the config names that very sensor
/// (its OSC address, its Sony port; no section names the default ones, as
/// at boot). With another address or port set and not saved yet, or none in
/// the file, the config's captures are another sensor's, or no one's: the
/// new one's wait for the Save, which writes them with what names their
/// sensor. `false` when such a capture leaves something to save (it is not
/// neutral). A neutral capture creates no section that is not there.
fn store_capture(render: &mut RenderConfig, live: &LiveParams, axes: bool) -> bool {
    let tracking = &live.binaural.tracking;
    let Some(sensor) = tracking.captured.as_ref() else {
        return true;
    };
    let Some(frame) = tracking.frames.get(sensor) else {
        return true;
    };
    let pose = if axes { frame.axes } else { frame.reference };
    let value = non_identity_quat(pose);
    let held = render
        .binaural
        .as_ref()
        .and_then(|b| b.head_tracking.as_ref());
    let default = renderer::config::HeadTrackingConfig::default();
    let named = renderer::options::stored_sensor(held.unwrap_or(&default), sensor.source);
    if named.as_ref() != Some(sensor) {
        return value.is_none();
    }
    // The rotation the file holds already (in the other sign, identity
    // written out, or none at identity): nothing to touch, not even the
    // sections around it.
    let source = sensor.source.as_str();
    let in_file = held.map_or((None, None), |ht| ht.frame_quats(source));
    let in_file = if axes { in_file.1 } else { in_file.0 };
    if in_file.map_or_else(
        renderer::binaural::HeadPose::identity,
        renderer::binaural::HeadPose::from_quat_array,
    ) == pose
    {
        return true;
    }
    let ht = head_tracking_config(render);
    let (reference, axes_quat) = ht.frame_quats_mut(source);
    put_rotation(if axes { axes_quat } else { reference }, pose);
    ht.prune_sensor(source);
    // An address the file names, calibrated itself now, is the sensor
    // calibrated last: no other is remembered next to it.
    if value.is_some()
        && sensor.source == renderer::binaural::HeadTrackingSource::Osc
        && ht
            .osc_address
            .as_deref()
            .is_some_and(|a| !a.trim().is_empty())
    {
        ht.osc_sensor = None;
    }
    true
}

/// Store `pose` in a quaternion `slot` of the config (`None` at identity),
/// unless the slot already holds that rotation: in the other sign, or
/// identity written out. A capture of the pose the file has changes
/// nothing there.
fn put_rotation(slot: &mut Option<[f32; 4]>, pose: renderer::binaural::HeadPose) {
    let held = slot.map_or_else(
        renderer::binaural::HeadPose::identity,
        renderer::binaural::HeadPose::from_quat_array,
    );
    if held != pose {
        *slot = non_identity_quat(pose);
    }
}

fn head_tracking_config(render: &mut RenderConfig) -> &mut renderer::config::HeadTrackingConfig {
    render
        .binaural
        .get_or_insert_with(Default::default)
        .head_tracking
        .get_or_insert_with(Default::default)
}

/// `None` at identity, so an "uncentered" / uncalibrated tracker leaves a
/// clean config rather than persisting a no-op quaternion.
fn non_identity_quat(pose: renderer::binaural::HeadPose) -> Option<[f32; 4]> {
    (pose != renderer::binaural::HeadPose::identity()).then(|| pose.to_quat_array())
}

/// Perform targeted write-backs against the control's config file, if it has
/// one. Best-effort: a failure is logged, never raised; the live change has
/// already been applied. Returns whether the change is saved: `false` when it
/// waits for the Save, which the caller then marks unsaved. Which writes
/// those are is the two tables of docs/persistence-policy.md, "Which profile
/// a write lands in" (tested by `a_cadence_write_follows_whether_the_file_
/// has_the_running_profile` and `a_capture_write_follows_the_running_profile_
/// and_its_sensor`). A destination nothing changes is not rewritten.
#[must_use]
pub fn persist_ops(control: &RendererControl, ops: &[PersistOp]) -> bool {
    if ops.is_empty() {
        return true;
    }
    let Some(path) = control.config_path() else {
        return true;
    };
    let running = control.running_profile();
    let running = running.as_deref();
    let store = |render: &mut RenderConfig| {
        let live = control.live.read();
        let mut placed = true;
        for op in ops {
            placed &= match op.store {
                PersistStore::Live(store) => store(render, &live),
                PersistStore::Control(store) => {
                    store(render, control);
                    true
                }
            };
        }
        placed
    };
    let written = write_render_fields(&path, running, store);
    amend_overlay_of(&path, written.profile.as_deref(), |render| {
        store(render);
    });
    let what: Vec<&str> = ops.iter().map(|op| op.what).collect();
    log::debug!("persisted {} to {}", what.join(", "), path.display());
    let captures = ops
        .iter()
        .any(|op| matches!(op.store, PersistStore::Live(_)));
    written.placed && !(captures && written.failed)
}

/// Targeted config write: load the existing config, let `store` set *only*
/// its fields (every other key survives, unknown ones included via the
/// config's flattened `extra`) and save it. Best-effort; logs on error, and
/// leaves a file that fails to parse untouched.
///
/// `running` is the profile the writing engine runs
/// ([`RendererControl::running_profile`]; `None` follows the file's active
/// one): the fields go into that profile's section, `render` or its
/// `profiles` entry. When the file is left as it is, and when it is made
/// ([`running_profile_for_write`]): the tables of docs/persistence-policy.md,
/// "Which profile a write lands in". A pending overlay is amended only when
/// it is that same profile's (none when the file does not load and no
/// running profile is known).
///
/// The same fields are written into a pending live-handoff overlay, if there
/// is one, rather than discarding it: the overlay holds the *other* edits the
/// user has not saved yet, which a one-field write must neither commit nor
/// throw away, and amending it keeps its stale copy of this field from
/// reverting the write on the next boot.
pub fn persist_render_fields_to_path(
    path: &Path,
    running: Option<&str>,
    store: impl Fn(&mut RenderConfig),
) {
    let written = write_render_fields(path, running, |render| {
        store(render);
        true
    });
    amend_overlay_of(path, written.profile.as_deref(), store);
}

/// The overlay half of [`persist_render_fields_to_path`]: an overlay is one
/// profile's unsaved state, in its `render`, and only the one of `profile`,
/// the profile the file write resolved to, is amended; none without one.
/// An overlay without a `render` gets one only when `store` puts something
/// in it: an empty section is no change, and would rewrite the sidecar.
fn amend_overlay_of(path: &Path, profile: Option<&str>, store: impl Fn(&mut RenderConfig)) {
    renderer::config::amend_live_overlay(path, |overlay| {
        if profile == Some(overlay.active_profile_name()) {
            let made = overlay.render.is_none();
            let render = overlay.render.get_or_insert_with(Default::default);
            store(render);
            if made && serde_yaml_ng::to_value(&*render).ok() == empty_render_yaml() {
                overlay.render = None;
            }
        }
    });
}

fn empty_render_yaml() -> Option<serde_yaml_ng::Value> {
    serde_yaml_ng::to_value(RenderConfig::default()).ok()
}

/// What [`write_render_fields`] did.
struct Written {
    /// `store` found a place for every value, in a file that has a section
    /// for the running profile.
    placed: bool,
    /// The file could not be read or written: a value `store` changed (or
    /// would have, the file unread) is not there.
    failed: bool,
    /// The profile the write was for: the running one, or, for a control
    /// no host seeded, the file's active one. `None` when the file does not
    /// load (no active profile to follow). A pending overlay is amended
    /// only when it is this profile's.
    profile: Option<String>,
}

/// The file half of [`persist_render_fields_to_path`]. A failed load or
/// write is logged. A file `store` leaves as it was is not rewritten (nor
/// created): its comments and layout stay. A file made by the write leaves
/// the values unplaced: the rest of the running profile is not in it. A file that cannot be loaded
/// (it fails to parse, a newer build wrote it) is a failure whatever
/// `store` would have done: what it holds, and so whether the value is
/// already there, is unknown. A file that does not have the running
/// profile (named active, with or without a `render`, or in `profiles`) is
/// left as it is, the value unplaced. (The tables of
/// docs/persistence-policy.md, "Which profile a write lands in".)
fn write_render_fields(
    path: &Path,
    running: Option<&str>,
    store: impl Fn(&mut RenderConfig) -> bool,
) -> Written {
    let warn = |e: &dyn std::fmt::Display| {
        log::warn!("failed to persist a live change to {}: {e}", path.display());
    };
    let mut config = match renderer::config::Config::load_for_update(path) {
        Ok(config) => config,
        Err(e) => {
            warn(&e);
            return Written {
                placed: true,
                failed: true,
                profile: running.map(str::to_string),
            };
        }
    };
    // Before the snapshot: neither naming a file that does not exist yet
    // after the running profile nor an empty section is a change by itself.
    let missing = !path.exists();
    own_a_missing_file(&mut config, path, running);
    let name = running.unwrap_or(config.active_profile_name()).to_string();
    if config.profile_render_mut(&name).is_none() {
        log::debug!(
            "{} has no profile '{name}': the live change waits for the Save",
            path.display()
        );
        return Written {
            placed: false,
            failed: false,
            profile: Some(name),
        };
    }
    let before = renderer::config::yaml_of(&config);
    let placed = config.profile_render_mut(&name).is_some_and(&store);
    let changed = !renderer::config::yaml_unchanged(&before, &renderer::config::yaml_of(&config));
    if !changed {
        return Written {
            placed,
            failed: false,
            profile: Some(name),
        };
    }
    // No `.bak`: a view write must not rotate away the file as it was
    // before the last Save, and it runs on the OSC thread.
    let failed = config
        .save_without_backup(path)
        .inspect_err(|e| warn(e))
        .is_err();
    // A file this write made holds these fields and nothing else of the
    // running profile (its source, its layout): that state is unsaved until
    // the Save writes it.
    Written {
        placed: placed && !missing,
        failed,
        profile: Some(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use renderer::live_params::ChannelRenderMode;
    use std::path::PathBuf;

    /// A targeted persist amends a pending handoff sidecar in place: it now
    /// holds every `present` line and none of the `absent` keys.
    fn assert_sidecar(sidecar: &Path, present: &[&str], absent: &[&str]) {
        let text = std::fs::read_to_string(sidecar).expect("pending sidecar kept");
        for line in present {
            assert!(text.contains(line), "sidecar lacks {line:?}: {text}");
        }
        for key in absent {
            assert!(!text.contains(key), "sidecar still has {key:?}: {text}");
        }
    }

    /// No live writer stores a layout without a speaker: the Save, the
    /// handoff and a Create keep the section's layout. (The OSC layout
    /// edits refuse to empty it; this is the write side of the same rule.)
    #[test]
    fn no_write_stores_a_layout_without_a_speaker() {
        let path = temp_config_path("no-empty-layout");
        let stereo = {
            let mut l = renderer::speaker_layout::SpeakerLayout::preset("stereo").unwrap();
            l.speakers.truncate(2);
            l
        };
        let file = renderer::config::Config {
            render: Some(RenderConfig {
                current_layout: Some(stereo.clone()),
                ..Default::default()
            }),
            ..Default::default()
        };
        file.save(&path).unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        control.with_editable_layout(|layout| layout.speakers.clear());
        let stored = |config: &renderer::config::Config| {
            config
                .render
                .as_ref()
                .and_then(|r| r.current_layout.clone())
        };
        // The Save.
        save_live_config(&control, None).expect("save");
        assert_eq!(
            stored(&renderer::config::Config::load(&path).unwrap()),
            Some(stereo.clone()),
            "save"
        );
        // The handoff.
        let out = path.with_file_name("handoff.yaml");
        save_live_config_to_path(&control, None, &path, &out).expect("handoff");
        assert_eq!(
            stored(&renderer::config::Config::load(&out).unwrap()),
            Some(stereo.clone()),
            "handoff"
        );
        // A Create, a copy into a new section.
        let mut created = renderer::config::Config::default();
        store_live_copy_into_config(&control, &mut created);
        assert_eq!(stored(&created), None, "create");
        // A stereo live layout is stored as it is.
        control.with_editable_layout(|layout| *layout = stereo.clone());
        save_live_config(&control, None).expect("save");
        assert_eq!(
            stored(&renderer::config::Config::load(&path).unwrap()).map(|l| l.speakers.len()),
            Some(2),
            "stereo"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The realtime speaker gain lights the Save button, so the Save writes
    /// it — as the layout's `gain_db` — and the next boot seeds it back.
    #[test]
    fn a_save_keeps_the_speaker_output_gains() {
        let control = crate::test_support::fixture_control();
        control.live.write().speakers.entry(2).or_default().gain = 0.5;
        control.live.write().speakers.entry(3).or_default().gain = 0.0;
        let mut config = renderer::config::Config::default();
        store_live_into_config(&control, None, &mut config);
        let layout = config
            .render
            .as_ref()
            .and_then(|r| r.current_layout.as_ref())
            .expect("layout stored");
        assert_eq!(layout.speakers[2].gain_db, -6.0);
        assert_eq!(
            layout.speakers[3].gain_db,
            renderer::live_params::SPEAKER_GAIN_FLOOR_DB
        );

        let seeded = renderer::live_params::speaker_live_from_layout(layout);
        assert!((seeded[&2].gain - 0.501).abs() < 1e-3);
        assert_eq!(seeded[&3].gain, 0.0);
        assert!(!seeded.contains_key(&0), "unity speakers need no entry");
    }

    /// Inline correction filters reach the disk only through the Save: each
    /// becomes a mono float WAV under `room-correction/<profile>/` next to
    /// config.yaml, its speaker's `correction_filter` names it, the live
    /// state plays the file instead (the same taps), and reading the saved
    /// config back finds the same filter, sample for sample. One whose
    /// speaker is gone is dropped.
    #[test]
    fn a_save_writes_inline_filters_as_files_the_config_reads_back() {
        use renderer::output_correction::{FilterSamples, FilterSource, load_filter};
        let path = temp_config_path("inline-filters");
        let dir = path.parent().unwrap().join(INLINE_FILTER_DIR);
        let _ = std::fs::remove_dir_all(&dir);
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        let name = control.editable_layout().speakers[1].name.clone();
        let taps: Vec<f32> = (0..3000)
            .map(|i| (-(i as f32) / 400.0).exp() * 0.5)
            .collect();
        let samples = Arc::new(FilterSamples::new(44_100, taps.clone(), 48_000).unwrap());
        {
            let mut live = control.live.write();
            let mut inline = std::collections::BTreeMap::new();
            inline.insert(name.clone(), Arc::clone(&samples));
            inline.insert("gone".to_string(), Arc::clone(&samples));
            live.inline_filters = Arc::new(inline);
        }
        crate::osc::refresh_output_filters(&control);
        assert!(matches!(
            control.live.read().output_filters.source(1),
            Some(FilterSource::Samples(_))
        ));
        assert!(!path.exists(), "nothing on disk before the Save");

        save_live_config(&control, None).expect("save");
        let file = dir.join(control.profiles_info().active).join(format!(
            "{}-44100-{:016x}.wav",
            file_stem(&name),
            samples.hash
        ));
        assert!(file.exists(), "{}", file.display());
        let file = file.to_string_lossy().into_owned();
        assert_eq!(
            control.editable_layout().speakers[1]
                .correction_filter
                .as_deref(),
            Some(file.as_str())
        );
        assert!(control.live.read().inline_filters.is_empty());
        assert_eq!(
            control.live.read().output_filters.source(1),
            Some(&FilterSource::File(file.as_str().into()))
        );
        let written = Path::new(&file).parent().unwrap();
        assert_eq!(
            std::fs::read_dir(written).unwrap().count(),
            1,
            "no temporary left"
        );

        // The next boot (or a Reload) reads the config: the same filter.
        let config = renderer::config::Config::load_or_default(&path);
        let layout = config
            .render
            .as_ref()
            .and_then(|r| r.current_layout.as_ref())
            .expect("layout saved");
        let saved = layout.speakers[1].correction_filter.clone().expect("named");
        assert_eq!(saved, file);
        let loaded = load_filter(&FilterSource::File(saved.into()), 44_100).unwrap();
        assert_eq!(loaded.taps, taps);
        assert_eq!(
            (loaded.hash, loaded.source_taps),
            (samples.hash, taps.len())
        );
    }

    /// A saved filter file is never rewritten: another configuration may name
    /// it (a profile created from this one keeps the path). A new filter for
    /// the same speaker, or for a speaker whose name maps to the same file
    /// name, goes to a file of its own; the same filter saved again reuses
    /// its file.
    #[test]
    fn a_save_never_rewrites_a_filter_file_a_configuration_may_name() {
        use renderer::output_correction::FilterSamples;
        let path = temp_config_path("inline-immutable");
        let _ = std::fs::remove_dir_all(path.parent().unwrap().join(INLINE_FILTER_DIR));
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        control.with_editable_layout(|layout| {
            layout.speakers[0].name = "A B".into();
            layout.speakers[1].name = "A_B".into();
        });
        let save = |name: &str, tap: f32| -> String {
            {
                let mut live = control.live.write();
                let mut inline = std::collections::BTreeMap::new();
                inline.insert(
                    name.to_string(),
                    Arc::new(FilterSamples::new(48_000, vec![tap], 48_000).unwrap()),
                );
                live.inline_filters = Arc::new(inline);
            }
            save_live_config(&control, None).expect("save");
            let layout = control.editable_layout();
            let speaker = layout.speakers.iter().find(|s| s.name == name).unwrap();
            speaker.correction_filter.clone().expect("named")
        };
        let taps = |file: &str| {
            renderer::output_correction::load_filter(
                &renderer::output_correction::FilterSource::File(file.into()),
                48_000,
            )
            .unwrap()
            .taps
        };
        let first = save("A B", 0.25);
        let replaced = save("A B", 0.75);
        let neighbour = save("A_B", 0.5);
        assert_ne!(first, replaced);
        assert_ne!(first, neighbour);
        assert_eq!(taps(&first), [0.25], "the first file is left as saved");
        assert_eq!(taps(&replaced), [0.75]);
        assert_eq!(taps(&neighbour), [0.5]);
        assert_eq!(save("A B", 0.25), first, "the same filter reuses its file");
    }

    /// A config.yaml that fails to parse runs the engine on defaults; neither
    /// the Save nor a targeted write may then replace it with them.
    #[test]
    fn a_file_that_fails_to_parse_survives_save_and_targeted_writes() {
        let path = temp_config_path("parse-error");
        let corrupt = "render:\n  current_layout: [ unterminated\n";
        std::fs::write(&path, corrupt).unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());

        let err = save_live_config(&control, None)
            .err()
            .expect("save refused");
        assert!(err.to_string().contains("left untouched"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);

        persist_render_fields_to_path(&path, None, |render| render.output_file = Some("x".into()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt);
        assert!(!renderer::config::backup_path(&path).exists());
    }

    /// The engine came up on defaults because the file failed to parse; the
    /// user then fixes the file. A Save must still be refused, or it would
    /// write those defaults over the fixed file. Once the file has been read
    /// back into the live state (a reload sets the status again), it goes
    /// through.
    #[test]
    fn save_is_refused_while_the_live_state_is_the_parse_error_fallback() {
        let path = temp_config_path("parse-error-fixed");
        let fixed = "render:\n  output_file: kept\n";
        std::fs::write(&path, fixed).unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        control.set_config_status(Some(ConfigLoadStatus::ParseError.as_str().into()));

        let err = save_live_config(&control, None)
            .err()
            .expect("save refused");
        assert!(err.to_string().contains("press Reload"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), fixed);

        control.set_config_status(Some(ConfigLoadStatus::Loaded.as_str().into()));
        save_live_config(&control, None).expect("save after reload");
        assert_ne!(std::fs::read_to_string(&path).unwrap(), fixed);
    }

    /// A newer build saved enum values this one does not know. The engine
    /// runs on their defaults, and a Save of a state the user did not touch
    /// writes the newer build's values back, not those defaults.
    #[test]
    fn a_save_keeps_the_enum_values_a_newer_build_wrote() {
        let path = temp_config_path("unknown-enum");
        std::fs::write(
            &path,
            "render:\n  crossover_type: brickwall\n  surround_placement: ceiling\n  \
             placement:\n    generic:\n      mode: hemisphere\n",
        )
        .unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        let (config, status) = renderer::config::Config::load_or_default_with_status(&path);
        assert_eq!(status, ConfigLoadStatus::Loaded);
        renderer::options::seed_live_from_config(
            &mut control.live.write(),
            config.render.as_ref().unwrap(),
            &renderer::options::OptionEnv::of(&control),
        );

        save_live_config(&control, None).expect("save");
        let yaml = std::fs::read_to_string(&path).unwrap();
        let saved: serde_yaml_ng::Value = serde_yaml_ng::from_str(&yaml).unwrap();
        let render = &saved["render"];
        assert_eq!(render["crossover_type"], "brickwall", "{yaml}");
        assert_eq!(render["surround_placement"], "ceiling", "{yaml}");
        assert_eq!(
            render["placement"]["generic"]["mode"], "hemisphere",
            "{yaml}"
        );

        // A setting changed in this build is its own choice, and is saved.
        control.live.write().options.crossover_type = renderer::live_params::CrossoverType::Fir;
        save_live_config(&control, None).expect("save");
        let saved = renderer::config::Config::load(&path).unwrap();
        let render = saved.render.unwrap();
        assert_eq!(
            render.options.crossover_type,
            Some(renderer::live_params::CrossoverType::Fir)
        );
        assert!(!render.extra.contains_key("crossover_type"));
        assert!(render.extra.contains_key("surround_placement"));
    }

    /// A placement mode a newer build wrote is kept until the user chooses
    /// one: replaced by `sphere`, it must not come back when the family is
    /// then set to inherit.
    #[test]
    fn a_chosen_placement_mode_drops_the_kept_one_for_good() {
        use renderer::placement::{PlacementMode, SourceFamily};
        let path = temp_config_path("placement-kept-mode");
        std::fs::write(
            &path,
            "render:\n  placement:\n    generic:\n      mode: hemisphere\n",
        )
        .unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        let config = renderer::config::Config::load(&path).unwrap();
        renderer::options::seed_live_from_config(
            &mut control.live.write(),
            config.render.as_ref().unwrap(),
            &renderer::options::OptionEnv::of(&control),
        );
        let saved_mode = || {
            let yaml = std::fs::read_to_string(&path).unwrap();
            let saved: serde_yaml_ng::Value = serde_yaml_ng::from_str(&yaml).unwrap();
            saved["render"]["placement"]["generic"]["mode"].clone()
        };
        let set_mode = |mode| {
            control
                .live
                .write()
                .placement
                .family_mut(SourceFamily::GENERIC)
                .set_mode(mode)
        };

        // Inherit while inheriting: no choice, the kept mode stays.
        assert!(!set_mode(None));
        save_live_config(&control, None).expect("save");
        assert_eq!(saved_mode(), "hemisphere");

        assert!(set_mode(Some(PlacementMode::Sphere)));
        save_live_config(&control, None).expect("save");
        assert_eq!(saved_mode(), "sphere");

        assert!(set_mode(None));
        save_live_config(&control, None).expect("save");
        assert_eq!(
            saved_mode(),
            serde_yaml_ng::Value::Null,
            "inherit writes no mode"
        );
    }

    /// A file a newer build saved is read, but no Save, view write or
    /// handoff base write touches it.
    #[test]
    fn a_file_from_a_newer_build_is_never_written() {
        let path = temp_config_path("newer-schema");
        let newer = format!(
            "schema_version: {}\nrender:\n  output_file: kept\n",
            renderer::config::CONFIG_SCHEMA_VERSION + 1
        );
        std::fs::write(&path, &newer).unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        control.set_config_status(Some(ConfigLoadStatus::NewerSchema.as_str().into()));

        let err = save_live_config(&control, None)
            .err()
            .expect("save refused");
        assert!(err.to_string().contains("newer Omniphony"), "{err}");
        persist_render_fields_to_path(&path, None, |render| render.output_file = Some("x".into()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
    }

    /// A targeted view write keeps the `.bak` the last Save left: it is the
    /// file as it was before that Save, the one worth going back to.
    #[test]
    fn a_targeted_write_leaves_the_backup_alone() {
        let path = temp_config_path("bak-kept");
        let _ = std::fs::remove_file(renderer::config::backup_path(&path));
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        save_live_config(&control, None).expect("first save");
        let before_save = std::fs::read(&path).unwrap();
        control.set_meter_rate_hz(7.0);
        save_live_config(&control, None).expect("second save");
        assert_eq!(
            std::fs::read(renderer::config::backup_path(&path)).unwrap(),
            before_save
        );

        persist_render_fields_to_path(&path, None, |render| render.output_file = Some("x".into()));
        let saved = renderer::config::Config::load(&path).unwrap();
        assert_eq!(saved.render.unwrap().output_file.as_deref(), Some("x"));
        assert_eq!(
            std::fs::read(renderer::config::backup_path(&path)).unwrap(),
            before_save
        );
    }

    /// The engine came up on the parse-error defaults, the user fixed the
    /// file, then the engine handed its live state over (a restart keeping it,
    /// mpv taking over). The next instance runs on that handed-over fallback,
    /// so although the file now parses it must keep refusing the Save, which
    /// would write the fallback over the fixed file. A handoff from a state
    /// that did load carries no such mark.
    #[test]
    fn a_handoff_keeps_the_parse_error_refusal_across_instances() {
        use renderer::config::{Config, boot_load_status, live_sidecar_path};
        let path = temp_config_path("handoff-parse-error");
        let fixed = "render:\n  output_file: fixed\n";
        let sidecar = live_sidecar_path(&path);

        let before = crate::test_support::fixture_control();
        *before.config_path.lock() = Some(path.clone());
        before.set_config_status(Some(ConfigLoadStatus::ParseError.as_str().into()));
        std::fs::write(&path, fixed).unwrap();
        save_live_config_to_path(&before, None, &path, &sidecar).unwrap();

        let (_, restored) = Config::load_or_default_with_live(&path);
        assert!(restored);
        let status = boot_load_status(&path);
        assert_eq!(status, ConfigLoadStatus::ParseError);
        let after = crate::test_support::fixture_control();
        *after.config_path.lock() = Some(path.clone());
        after.set_config_status(Some(status.as_str().into()));
        assert!(save_live_config(&after, None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), fixed);

        renderer::config::discard_live_sidecar(&path);
        before.set_config_status(Some(ConfigLoadStatus::Loaded.as_str().into()));
        save_live_config_to_path(&before, None, &path, &sidecar).unwrap();
        let (handed_over, _) = Config::load_or_default_with_live(&path);
        assert!(!handed_over.live_from_parse_error);
        renderer::config::discard_live_sidecar(&path);
    }

    /// The handoff carries what plays: a sensor whose live frame is neutral
    /// hands over neutral, even where the file got a reference meanwhile
    /// (which a Save would keep, the live state never having read it).
    #[test]
    fn a_handoff_carries_the_live_sensor_frame_not_the_files() {
        use renderer::config::{Config, live_sidecar_path};
        let path = temp_config_path("handoff-live-frame");
        let sidecar = live_sidecar_path(&path);
        let turned = [0.0, 0.0, 0.0, 1.0];
        std::fs::write(
            &path,
            format!(
                "render:\n  binaural:\n    head_tracking:\n      osc_address: /rot\n      reference_quat: {turned:?}\n"
            ),
        )
        .unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        control.live.write().binaural.tracking.address = Some("/rot".into());
        save_live_config_to_path(&control, None, &path, &sidecar).unwrap();
        let ht = |config: &Config| {
            config
                .render
                .as_ref()
                .and_then(|r| r.binaural.as_ref())
                .and_then(|b| b.head_tracking.as_ref())
                .map(|ht| ht.frame_quats("osc"))
        };
        assert_eq!(ht(&Config::load_or_default(&sidecar)), Some((None, None)));
        // The file is untouched, and a Save of the same state keeps its
        // reference.
        let mut saved = Config::load_or_default(&path);
        store_live_into_config(&control, None, &mut saved);
        assert_eq!(ht(&saved), Some((Some(turned), None)));
        renderer::config::discard_live_sidecar(&path);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn temp_config_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orender-crm-persist-{}-{}",
            std::process::id(),
            tag
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.yaml")
    }

    /// The global `channel_render_mode` key is legacy (issue #858): a file
    /// still carrying `host` loads, the engine stays on the spatial path
    /// (mpv's `--ad-orender-channel-mode=auto` keeps the engine's mode), and
    /// the next Save drops the key, from the file and from a pending handoff.
    #[test]
    fn a_save_drops_the_legacy_channel_render_mode() {
        let path = temp_config_path("legacy-crm");
        std::fs::write(&path, "render:\n  channel_render_mode: host\n").unwrap();
        let control = crate::test_support::fixture_control();
        *control.config_path.lock() = Some(path.clone());
        let (config, status) = renderer::config::Config::load_or_default_with_status(&path);
        assert_eq!(status, ConfigLoadStatus::Loaded);
        renderer::options::seed_live_from_config(
            &mut control.live.write(),
            config.render.as_ref().unwrap(),
            &renderer::options::OptionEnv::of(&control),
        );
        assert_eq!(
            control.live.read().channel_render_mode,
            ChannelRenderMode::Spatial,
            "the legacy key must not seed the live mode"
        );

        save_live_config(&control, None).expect("save");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            !written.contains("channel_render_mode"),
            "legacy key written back: {written}"
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persist_surround_placement_writes_back_and_amends_sidecar() {
        use renderer::live_params::SurroundPlacement;
        let path = temp_config_path("surround-back");
        std::fs::write(
            &path,
            "render:\n  bridge_path: /tmp/libbridge.so\n  some_future_key: 42\n",
        )
        .unwrap();
        let sidecar = renderer::config::live_sidecar_path(&path);
        std::fs::write(&sidecar, "render:\n  crossover_type: fir\n").unwrap();

        persist_render_fields_to_path(&path, None, |render| {
            renderer::options::store::surround_placement(render, SurroundPlacement::Back)
        });

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("surround_placement: back"),
            "back not written: {written}"
        );
        assert!(
            written.contains("bridge_path: /tmp/libbridge.so"),
            "known key lost: {written}"
        );
        assert!(
            written.contains("some_future_key: 42"),
            "unknown key lost: {written}"
        );
        assert_sidecar(
            &sidecar,
            &["surround_placement: back", "crossover_type: fir"],
            &[],
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persist_head_center_writes_reference_and_amends_sidecar() {
        let path = temp_config_path("head-center");
        std::fs::write(
            &path,
            "render:\n  bridge_path: /tmp/libbridge.so\n  binaural:\n    head_tracking:\n      osc_address: /android/rotationvector\n",
        )
        .unwrap();
        // A sidecar is a whole config, which replaces the file at the next
        // boot: it names the sensor its captures go with.
        let sidecar = renderer::config::live_sidecar_path(&path);
        std::fs::write(
            &sidecar,
            "render:\n  surround_placement: back\n  binaural:\n    head_tracking:\n      osc_address: /android/rotationvector\n",
        )
        .unwrap();

        let control = crate::test_support::fixture_control();
        let reference = [0.5, 0.5, 0.5, 0.5];
        {
            let mut live = control.live.write();
            live.binaural.tracking.address = Some("/android/rotationvector".into());
            live.binaural
                .tracking
                .capture(|f| f.reference = renderer::binaural::HeadPose::from_quat_array(reference))
                .unwrap();
        }
        control.set_config_path(path.clone());
        let _ = persist_ops(&control, &[PersistOp::HEAD_CENTER]);

        // Written under binaural.head_tracking, the existing osc_address kept,
        // bridge_path preserved, and the pending sidecar amended.
        let cfg = renderer::config::Config::load_or_default(&path);
        let ht = cfg
            .render
            .as_ref()
            .and_then(|r| r.binaural.as_ref())
            .and_then(|b| b.head_tracking.as_ref())
            .expect("head_tracking present");
        assert_eq!(ht.reference_quat, Some(reference));
        assert_eq!(ht.osc_address.as_deref(), Some("/android/rotationvector"));
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("bridge_path: /tmp/libbridge.so"),
            "known key lost"
        );
        assert_sidecar(
            &sidecar,
            &["reference_quat", "surround_placement: back"],
            &[],
        );

        // Recentering back to identity drops the key entirely.
        control
            .live
            .write()
            .binaural
            .tracking
            .capture(|f| f.reference = renderer::binaural::HeadPose::identity())
            .unwrap();
        let _ = persist_ops(&control, &[PersistOp::HEAD_CENTER]);
        let cfg = renderer::config::Config::load_or_default(&path);
        let ht = cfg
            .render
            .as_ref()
            .and_then(|r| r.binaural.as_ref())
            .and_then(|b| b.head_tracking.as_ref())
            .expect("head_tracking present");
        assert_eq!(ht.reference_quat, None, "identity should omit the key");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A recenter and a calibration are written at once to the sensor that
    /// supplied the capture, and to that one only: the file may name another
    /// source (a choice not saved yet), the source may have changed by the
    /// time the write runs, and what the file holds for the other sensors,
    /// edited there since startup included, is not this write's to touch.
    #[test]
    fn head_captures_are_written_to_the_sensor_that_supplied_them() {
        use renderer::binaural::{CalibrationStep, HeadPose, HeadTrackingSource};
        let path = temp_config_path("head-sensors");
        std::fs::write(
            &path,
            "render:\n  binaural:\n    head_tracking:\n      osc_address: /rot\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n      axes_quat: [0.5, -0.5, 0.5, 0.5]\n      sensors:\n        nx:\n          reference_quat: [0.0, 0.0, 1.0, 0.0]\n          axes_quat: [0.0, 1.0, 0.0, 0.0]\n        sony:\n          axes_quat: [0.0, 1.0, 0.0, 0.0]\n",
        )
        .unwrap();
        let osc = ([0.5, 0.5, 0.5, 0.5], [0.5, -0.5, 0.5, 0.5]);
        let on_disk = ([0.0, 0.0, 1.0, 0.0], [0.0, 1.0, 0.0, 0.0]);
        let load = || {
            renderer::config::Config::load_or_default(&path)
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .expect("head_tracking present")
        };

        // The live params know nothing of what the file holds for the
        // helper sources' sensors (written there after startup).
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        control.live.write().binaural.tracking.address = Some("/rot".into());
        let turned = HeadPose::from_euler_deg(40.0, 0.0, 0.0);
        let capture = |f: &dyn Fn(&mut renderer::binaural::HeadTracking)| {
            let mut live = control.live.write();
            let tracking = &mut live.binaural.tracking;
            tracking.ingest(turned, HeadPose::identity(), std::time::Instant::now());
            f(tracking);
        };
        let frame = |source: HeadTrackingSource| {
            let frame = control.live.read().binaural.tracking.frame_of(source);
            (
                non_identity_quat(frame.reference),
                non_identity_quat(frame.axes),
            )
        };

        // An OSC recenter, then a calibration reset: the OSC keys only.
        capture(&|t| t.recenter().unwrap());
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]), "placed");
        let ht = load();
        assert_eq!(
            ht.frame_quats("osc"),
            (frame(HeadTrackingSource::Osc).0, Some(osc.1))
        );
        assert_ne!(ht.frame_quats("osc").0, Some(osc.0));
        assert_eq!(ht.frame_quats("nx"), (Some(on_disk.0), Some(on_disk.1)));
        capture(&|t| drop(t.calibrate(CalibrationStep::Reset)));
        let _ = persist_ops(&control, &[PersistOp::HEAD_AXES]);
        let ht = load();
        assert_eq!(ht.frame_quats("osc").1, None);
        assert_eq!(ht.frame_quats("nx"), (Some(on_disk.0), Some(on_disk.1)));
        assert_eq!(ht.frame_quats("sony"), (None, Some(on_disk.1)));

        // Nx chosen, not saved: its capture goes under its own name, also
        // when the source changed before the write ran.
        control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
        capture(&|t| t.recenter().unwrap());
        let nx = frame(HeadTrackingSource::Nx);
        assert!(nx.0.is_some());
        control.live.write().binaural.tracking.source = HeadTrackingSource::Sony;
        let before = load();
        let _ = persist_ops(&control, &[PersistOp::HEAD_CENTER]);
        let ht = load();
        assert_eq!(ht.source, None, "the choice waits for the Save");
        assert_eq!(ht.frame_quats("nx"), (nx.0, Some(on_disk.1)));
        assert_eq!(ht.frame_quats("osc"), before.frame_quats("osc"));
        assert_eq!(ht.frame_quats("sony"), (None, Some(on_disk.1)));

        // Another OSC address set, not saved: the file's OSC captures are
        // the sensor of before's, and a capture from the new one waits for
        // the Save, which writes it with its address.
        {
            let mut live = control.live.write();
            live.binaural.tracking.source = HeadTrackingSource::Osc;
            live.binaural.tracking.address = Some("/elsewhere".into());
        }
        capture(&|t| t.recenter().unwrap());
        capture(&|t| drop(t.calibrate(CalibrationStep::Reset)));
        let before = load();
        // Not placed: the caller marks the capture unsaved, for the Save.
        assert!(!persist_ops(
            &control,
            &[PersistOp::HEAD_CENTER, PersistOp::HEAD_AXES]
        ));
        let ht = load();
        assert_eq!(ht.osc_address.as_deref(), Some("/rot"));
        assert_eq!(ht.frame_quats("osc"), before.frame_quats("osc"));
        assert_eq!(ht.frame_quats("nx"), before.frame_quats("nx"));
        // Back on the file's address (with spaces around it): its own again.
        control.live.write().binaural.tracking.address = Some(" /rot ".into());
        capture(&|t| t.recenter().unwrap());
        let _ = persist_ops(&control, &[PersistOp::HEAD_CENTER]);
        assert_eq!(
            load().frame_quats("osc").0,
            frame(HeadTrackingSource::Osc).0
        );

        // Back to identity: the key goes, and an emptied sensor with it.
        control.live.write().binaural.tracking.source = HeadTrackingSource::Nx;
        control
            .live
            .write()
            .binaural
            .tracking
            .capture(|f| f.reference = HeadPose::identity())
            .unwrap();
        capture(&|t| drop(t.calibrate(CalibrationStep::Reset)));
        let _ = persist_ops(&control, &[PersistOp::HEAD_CENTER, PersistOp::HEAD_AXES]);
        let ht = load();
        assert!(!ht.sensors.contains_key("nx"));
        assert_eq!(ht.frame_quats("sony"), (None, Some(on_disk.1)));

        // The Save writes the live state: every sensor's, under its name. A
        // sensor the live state never captured from nor read keeps what the
        // file holds for it, the file naming that very sensor (the Sony
        // calibration written there after startup).
        capture(&|t| t.recenter().unwrap());
        let mut config = renderer::config::Config::load_or_default(&path);
        store_live_into_config(&control, None, &mut config);
        let ht = config
            .render
            .and_then(|r| r.binaural)
            .and_then(|b| b.head_tracking)
            .unwrap();
        assert_eq!(ht.source.as_deref(), Some("nx"));
        assert_eq!(ht.frame_quats("nx"), frame(HeadTrackingSource::Nx));
        assert_eq!(ht.frame_quats("osc"), frame(HeadTrackingSource::Osc));
        assert_eq!(ht.frame_quats("sony"), (None, Some(on_disk.1)));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The tracking source in use goes to the next engine instance with the
    /// unsaved state, whatever the file's `source` says, and so does a
    /// choice not saved yet: an unknown stored value neither takes the
    /// place of the live source nor survives a choice, and without a choice
    /// it goes through untouched.
    #[test]
    fn the_live_source_and_its_choice_survive_the_handoff() {
        use renderer::binaural::HeadTrackingSource;
        use renderer::config::{Config, live_sidecar_path};
        use renderer::options::{OptionEnv, RawOptionValue, find, seed_live_from_config};
        let source_of = |config: &Config| {
            config
                .render
                .as_ref()
                .and_then(|r| r.binaural.as_ref())
                .and_then(|b| b.head_tracking.as_ref())
                .and_then(|h| h.source.clone())
        };
        let spec = find("head_tracking_source").unwrap();
        let port = find("head_tracking_sony_port").unwrap();
        // (the file at startup, the choice, the live source after the
        // handoff, what the successor's Save leaves in the file)
        let cases: [(&str, Option<&str>, &str, Option<&str>); 6] = [
            ("future_tracker", None, "osc", Some("future_tracker")),
            ("future_tracker", Some("osc"), "osc", None),
            ("future_tracker", Some("nx"), "nx", Some("nx")),
            ("sony", None, "sony", Some("future_tracker")),
            ("sony", Some("nx"), "nx", Some("nx")),
            ("sony", Some("osc"), "osc", None),
        ];
        for (i, (startup, chosen, live_source, saved)) in cases.into_iter().enumerate() {
            let path = temp_config_path(&format!("head-source-handoff-{i}"));
            let yaml = |source: &str| {
                format!("render:\n  binaural:\n    head_tracking:\n      source: {source}\n")
            };
            std::fs::write(&path, yaml(startup)).unwrap();
            let sidecar = live_sidecar_path(&path);

            // The instance that starts on the file, which is then given a
            // source this build does not know; an unrelated option is
            // edited, a source chosen or not, and the state handed over.
            let before = crate::test_support::fixture_control();
            let env = OptionEnv::of(&before);
            let base = Config::load_or_default(&path);
            seed_live_from_config(
                &mut before.live.write(),
                base.render.as_ref().unwrap(),
                &env,
            );
            std::fs::write(&path, yaml("future_tracker")).unwrap();
            (port.set)(
                &mut before.live.write(),
                &RawOptionValue::Number(5000.0),
                &env,
            )
            .unwrap();
            if let Some(chosen) = chosen {
                (spec.set)(&mut before.live.write(), &RawOptionValue::Str(chosen), &env).unwrap();
            }
            save_live_config_to_path(&before, None, &path, &sidecar).unwrap();

            // The next one runs on what was handed over…
            let after = crate::test_support::fixture_control();
            let env = OptionEnv::of(&after);
            let handed = Config::load_or_default(&sidecar);
            seed_live_from_config(
                &mut after.live.write(),
                handed.render.as_ref().unwrap(),
                &env,
            );
            {
                let live = after.live.read();
                assert_eq!(
                    live.binaural.tracking.source,
                    HeadTrackingSource::parse(live_source).unwrap(),
                    "case {i}"
                );
                assert_eq!(live.binaural.tracking.sony_port, 5000, "case {i}");
            }
            // …and its Save writes the choice, or keeps the unknown value.
            after.set_config_path(path.clone());
            save_live_config(&after, None).unwrap();
            assert_eq!(
                source_of(&Config::load_or_default(&path)).as_deref(),
                saved,
                "case {i}"
            );
            // The mark is the handoff's only: the permanent file has none.
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("live_source"), "case {i}: {text}");

            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// The permanent file never holds the handoff's mark, by whatever way a
    /// config that carries one is saved there (the command line's
    /// `--save-config` saves the config it was handed), in the render block
    /// and in the profiles.
    #[test]
    fn the_handoff_mark_stays_out_of_the_permanent_file() {
        use renderer::config::{Config, LiveSourceMark, live_sidecar_path};
        let path = temp_config_path("head-source-mark");
        let mark = || {
            Some(LiveSourceMark {
                source: "nx".to_owned(),
                chosen: true,
            })
        };
        let mut config = Config::default();
        let render = config.render.get_or_insert_with(Default::default);
        head_tracking_config(render).live_source = mark();
        head_tracking_config(render).osc_address = Some("/rot".to_owned());
        let mut profile = RenderConfig::default();
        head_tracking_config(&mut profile).live_source = mark();
        config.profiles.insert("other".to_owned(), profile);

        config.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("live_source"), "{text}");
        assert!(text.contains("osc_address: /rot"), "{text}");
        commit_config(&path, &config).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("live_source"), "{text}");
        // The handoff keeps it.
        let sidecar = live_sidecar_path(&path);
        config.save_without_backup(&sidecar).unwrap();
        let handed = Config::load_or_default(&sidecar);
        let marked = |render: Option<&RenderConfig>| {
            render
                .and_then(|r| r.binaural.as_ref())
                .and_then(|b| b.head_tracking.as_ref())
                .is_some_and(|h| h.live_source.is_some())
        };
        assert!(marked(handed.render.as_ref()));
        // Of the live state only: a profile entry tells none, in any file.
        assert!(!marked(handed.profiles.get("other")));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// An immediate capture write goes only into a config that names the
    /// sensor captured from: with another Sony port or a first OSC address
    /// set and not saved, the file's captures belong to another sensor, or
    /// to none, and the capture waits for the Save, which writes it with
    /// what names its sensor.
    #[test]
    fn a_capture_is_written_at_once_only_where_its_sensor_is_named() {
        use renderer::binaural::{CalibrationStep, HeadPose, HeadTrackingSource};
        let path = temp_config_path("head-sensor-named");
        let on_disk = "render:\n  binaural:\n    head_tracking:\n      sensors:\n        sony:\n          axes_quat: [0.0, 1.0, 0.0, 0.0]\n";
        std::fs::write(&path, on_disk).unwrap();
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        let turned = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        let stored = || {
            renderer::config::Config::load_or_default(&path)
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .unwrap()
        };
        let untouched = |ht: renderer::config::HeadTrackingConfig| {
            assert_eq!(ht.frame_quats("sony"), (None, Some([0.0, 1.0, 0.0, 0.0])));
            assert_eq!(ht.frame_quats("osc"), (None, None));
        };
        let feed = |f: &dyn Fn(&mut renderer::binaural::HeadTracking)| {
            let mut live = control.live.write();
            let tracking = &mut live.binaural.tracking;
            tracking.ingest(turned, HeadPose::identity(), std::time::Instant::now());
            f(tracking);
        };

        // Sony on another port than the file's: a reset of its calibration
        // leaves the file's (port 4243) alone.
        {
            let mut live = control.live.write();
            live.binaural.tracking.source = HeadTrackingSource::Sony;
            live.binaural.tracking.sony_port = 5000;
        }
        feed(&|t| t.calibrate(CalibrationStep::Reset).map(drop).unwrap());
        let _ = persist_ops(&control, &[PersistOp::HEAD_AXES]);
        untouched(stored());

        // A first OSC address, not saved: the file names none.
        {
            let mut live = control.live.write();
            live.binaural.tracking.source = HeadTrackingSource::Osc;
            live.binaural.tracking.address = Some("/a".into());
        }
        feed(&|t| t.recenter().unwrap());
        let _ = persist_ops(&control, &[PersistOp::HEAD_CENTER]);
        untouched(stored());

        // The Save writes both with what names their sensor.
        save_live_config(&control, None).unwrap();
        let ht = stored();
        assert_eq!(ht.osc_address.as_deref(), Some("/a"));
        assert!(ht.reference_quat.is_some());
        assert_eq!(ht.sony_port, Some(5000));
        assert_eq!(
            ht.frame_quats("sony"),
            (None, None),
            "the port in use's, reset"
        );

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Tracking turned off and saved keeps the OSC sensor's captures, named
    /// by `osc_sensor`: they come back with that address, not another. A
    /// file whose captures name no sensor at all keeps them as they are.
    #[test]
    fn a_save_with_tracking_off_keeps_the_osc_sensors_captures() {
        use renderer::binaural::HeadPose;
        let path = temp_config_path("head-off-saved");
        std::fs::write(
            &path,
            "render:\n  binaural:\n    head_tracking:\n      osc_address: /a\n",
        )
        .unwrap();
        let stored = || {
            renderer::config::Config::load_or_default(&path)
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .unwrap()
        };
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        let turned = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        {
            let mut live = control.live.write();
            let tracking = &mut live.binaural.tracking;
            tracking.address = Some("/a".into());
            tracking.ingest(turned, HeadPose::identity(), std::time::Instant::now());
            tracking.recenter().unwrap();
        }
        let _ = persist_ops(&control, &[PersistOp::HEAD_CENTER]);
        let reference = stored().reference_quat;
        assert!(reference.is_some());

        control.live.write().binaural.tracking.address = None;
        save_live_config(&control, None).unwrap();
        let ht = stored();
        assert_eq!(ht.osc_address, None);
        assert_eq!(ht.osc_sensor.as_deref(), Some("/a"));
        assert_eq!(ht.reference_quat, reference);
        // Saved again, still off: unchanged.
        save_live_config(&control, None).unwrap();
        assert_eq!(stored().reference_quat, reference);
        // On again with the address: the sensor is named by it again.
        control.live.write().binaural.tracking.address = Some("/a".into());
        save_live_config(&control, None).unwrap();
        let ht = stored();
        assert_eq!(
            (ht.osc_address.as_deref(), ht.osc_sensor.as_deref()),
            (Some("/a"), None)
        );
        assert_eq!(ht.reference_quat, reference);

        // Captures naming no sensor (a file from before `osc_sensor`) stay.
        std::fs::write(
            &path,
            "render:\n  binaural:\n    head_tracking:\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n",
        )
        .unwrap();
        control.live.write().binaural.tracking.address = None;
        save_live_config(&control, None).unwrap();
        assert_eq!(stored().reference_quat, Some([0.5; 4]));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A view write the file refuses (it fails to parse) is only logged:
    /// it reports nothing unsaved, and leaves the file as it was. A capture
    /// with no place in the file creates no section for it either.
    #[test]
    fn only_a_capture_without_a_place_is_reported_unwritten() {
        let path = temp_config_path("persist-refused");
        let broken = "render: [not a mapping\n";
        std::fs::write(&path, broken).unwrap();
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        assert!(persist_ops(
            &control,
            &[PersistOp::METER_RATE, PersistOp::DIAG_RATE]
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);

        std::fs::write(&path, "render: {}\n").unwrap();
        {
            let mut live = control.live.write();
            let tracking = &mut live.binaural.tracking;
            tracking.address = Some("/a".into());
            let turned = renderer::binaural::HeadPose::from_euler_deg(90.0, 0.0, 0.0);
            tracking.ingest(
                turned,
                renderer::binaural::HeadPose::identity(),
                std::time::Instant::now(),
            );
            tracking.recenter().unwrap();
        }
        assert!(!persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("head_tracking"), "{text}");

        // No section names the default sensors: a capture from Nx has its
        // place there.
        {
            let mut live = control.live.write();
            let tracking = &mut live.binaural.tracking;
            tracking.source = renderer::binaural::HeadTrackingSource::Nx;
            tracking.address = None;
            let turned = renderer::binaural::HeadPose::from_euler_deg(90.0, 0.0, 0.0);
            tracking.ingest(
                turned,
                renderer::binaural::HeadPose::identity(),
                std::time::Instant::now(),
            );
            tracking.recenter().unwrap();
        }
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("nx"), "{text}");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Recenter `control`'s tracking on a sample turned by `yaw` degrees
    /// (`0.0`: the identity sample, a neutral reference).
    fn recenter_at(control: &RendererControl, yaw: f32) {
        use renderer::binaural::HeadPose;
        let mut live = control.live.write();
        let tracking = &mut live.binaural.tracking;
        tracking.ingest(
            HeadPose::from_euler_deg(yaw, 0.0, 0.0),
            HeadPose::identity(),
            std::time::Instant::now(),
        );
        tracking.recenter().unwrap();
    }

    /// A capture is saved when it reaches the file. It stays unsaved when
    /// the file has no place for it, or a place the write cannot reach (a
    /// read-only file, one that fails to parse). A neutral capture without
    /// a place leaves nothing to save.
    #[test]
    fn a_capture_is_unsaved_unless_the_file_holds_it() {
        use renderer::binaural::CalibrationStep;
        let path = temp_config_path("capture-outcome");
        let named = "render:\n  binaural:\n    head_tracking:\n      osc_address: /a\n";
        std::fs::write(&path, named).unwrap();
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        control.live.write().binaural.tracking.address = Some("/a".into());
        recenter_at(&control, 90.0);
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]));

        // Read-only: the file and its directory.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = path.parent().unwrap();
            let mode = |p: &Path, m: u32| {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
            };
            mode(&path, 0o444);
            mode(dir, 0o555);
            // Not enforced for every user (root): nothing to observe then.
            let enforced = std::fs::File::create(dir.join("probe")).is_err();
            recenter_at(&control, 45.0);
            let saved = persist_ops(&control, &[PersistOp::HEAD_CENTER]);
            mode(dir, 0o755);
            mode(&path, 0o644);
            if enforced {
                assert!(!saved, "a read-only file");
            }
        }

        let broken = "render: [not a mapping\n";
        std::fs::write(&path, broken).unwrap();
        recenter_at(&control, 30.0);
        assert!(
            !persist_ops(&control, &[PersistOp::HEAD_CENTER]),
            "unparsable"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        // Neutral too: what the file holds, a calibration the reset undoes
        // or none, is unknown.
        control
            .live
            .write()
            .binaural
            .tracking
            .calibrate(CalibrationStep::Reset)
            .unwrap();
        assert!(
            !persist_ops(&control, &[PersistOp::HEAD_AXES]),
            "neutral, unparsable"
        );

        // A sensor the file does not name: only a neutral capture has
        // nothing to save.
        std::fs::write(&path, named).unwrap();
        control.live.write().binaural.tracking.address = Some("/only".into());
        recenter_at(&control, 0.0);
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]), "neutral");
        control
            .live
            .write()
            .binaural
            .tracking
            .calibrate(CalibrationStep::Reset)
            .unwrap();
        assert!(persist_ops(&control, &[PersistOp::HEAD_AXES]), "reset");
        recenter_at(&control, 90.0);
        assert!(!persist_ops(&control, &[PersistOp::HEAD_CENTER]), "turned");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A targeted write that changes nothing in a destination leaves it as
    /// it was: the config keeps its comments, a missing one is not created,
    /// and a pending handoff is not rewritten (which would restart its
    /// lifetime).
    #[test]
    fn a_write_that_changes_nothing_leaves_the_files_alone() {
        let path = temp_config_path("unchanged-destinations");
        let text = "# mine\nrender:\n  binaural:\n    head_tracking:\n      osc_address: /other\n";
        std::fs::write(&path, text).unwrap();
        let sidecar = renderer::config::live_sidecar_path(&path);
        std::fs::write(&sidecar, text).unwrap();
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        control.live.write().binaural.tracking.address = Some("/only".into());
        recenter_at(&control, 90.0);
        assert!(!persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), text);

        std::fs::remove_file(&sidecar).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        assert!(!path.exists(), "no file created for nothing");

        // A neutral capture of a sensor named by default (Nx) creates no
        // section, nor the file; a file without `render` stays as it is.
        {
            let mut live = control.live.write();
            live.binaural.tracking.address = None;
            live.binaural.tracking.source = renderer::binaural::HeadTrackingSource::Nx;
        }
        recenter_at(&control, 0.0);
        for text in [
            None,
            Some("# mine\nrender:\n  meter_rate: 5.0\n"),
            Some("# mine\n{}\n"),
        ] {
            if let Some(text) = text {
                std::fs::write(&path, text).unwrap();
                renderer::config::Config::load(&path).expect("loads");
            }
            assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]), "{text:?}");
            assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), text);
            let _ = std::fs::remove_file(&path);
        }

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A rotation is the same in either quaternion sign: a capture of the
    /// one the file holds, written in the other sign, or identity written
    /// out, changes nothing (the file keeps its comments) and is saved; a
    /// neutral capture in identity's other sign of a sensor the file does
    /// not name leaves nothing unsaved.
    #[test]
    fn a_rotation_in_its_other_sign_is_no_change() {
        use renderer::binaural::HeadPose;
        let path = temp_config_path("quat-sign");
        let turned = HeadPose::from_euler_deg(90.0, 0.0, 0.0).to_quat_array();
        let text = format!(
            "# mine\nrender:\n  binaural:\n    head_tracking:\n      osc_address: /a\n      reference_quat: {turned:?}\n      axes_quat: [-1.0, 0.0, 0.0, 0.0]\n"
        );
        std::fs::write(&path, &text).unwrap();
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        {
            let config = renderer::config::Config::load(&path).unwrap();
            let env = renderer::options::OptionEnv::of(&control);
            let mut live = control.live.write();
            renderer::options::seed_live_from_config(
                &mut live,
                config.render.as_ref().unwrap(),
                &env,
            );
            assert_eq!(live.binaural.tracking.address.as_deref(), Some("/a"));
        }
        let capture = |change: &dyn Fn(&mut renderer::binaural::SensorFrame)| {
            control
                .live
                .write()
                .binaural
                .tracking
                .capture(change)
                .unwrap();
        };
        capture(&|f| f.reference = HeadPose::from_quat_array(turned.map(|c| -c)));
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        capture(&|f| f.axes = HeadPose::identity());
        assert!(persist_ops(&control, &[PersistOp::HEAD_AXES]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // The exact negation of the stored value, normalised again: the
        // same rotation, short of rounding.
        capture(&|f| f.reference = HeadPose::from_quat_array(turned).normalized());
        capture(&|f| {
            let held = HeadPose::from_quat_array(turned.map(|c| -c));
            f.reference = HeadPose::from_quat(held.w, held.x, held.y, held.z);
        });
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // A sensor only the command line names: identity's other sign, and
        // a pure real part off by rounding, are neutral, nothing to save,
        // as identity is.
        control.live.write().binaural.tracking.address = Some("/cli".into());
        for w in [-1.0, 0.99, -0.99] {
            capture(&|f| f.reference = HeadPose::from_quat(w, 0.0, 0.0, 0.0));
            assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]), "{w}");
            capture(&|f| f.axes = HeadPose::from_quat(w, 0.0, 0.0, 0.0));
            assert!(persist_ops(&control, &[PersistOp::HEAD_AXES]), "{w}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // A neutral recenter of a named sensor, which removes its stored
        // reference, leaves another sensor's empty entry as the file has
        // it.
        let sony = format!("{text}      sensors:\n        sony: {{}}\n");
        std::fs::write(&path, &sony).unwrap();
        control.live.write().binaural.tracking.address = Some("/a".into());
        capture(&|f| f.reference = HeadPose::identity());
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("reference_quat"), "{written}");
        assert!(written.contains("sony: {}"), "{written}");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A capture that waits for the Save leaves a pending handoff without
    /// a `render` as it is: no empty section is added, the file is not
    /// rewritten (which would restart its lifetime).
    #[test]
    fn a_deferred_capture_adds_no_section_to_the_handoff() {
        let path = temp_config_path("overlay-no-section");
        std::fs::write(
            &path,
            "render:\n  binaural:\n    head_tracking:\n      osc_address: /other\n",
        )
        .unwrap();
        let sidecar = renderer::config::live_sidecar_path(&path);
        let handoff = "active_profile: default\n";
        std::fs::write(&sidecar, handoff).unwrap();
        let modified = std::fs::metadata(&sidecar).unwrap().modified().unwrap();
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        control.live.write().binaural.tracking.address = Some("/only".into());
        recenter_at(&control, 90.0);
        assert!(!persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), handoff);
        assert_eq!(
            std::fs::metadata(&sidecar).unwrap().modified().unwrap(),
            modified
        );
        // A value to place: the section is made for it.
        assert!(persist_ops(&control, &[PersistOp::METER_RATE]));
        let amended = renderer::config::Config::load(&sidecar).unwrap();
        assert!(amended.render.and_then(|r| r.meter_rate).is_some());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The sensor calibrated last stays remembered while another address
    /// is only tried, through a handoff and the command line: turning
    /// tracking off after a restart, by OSC or by a flag, names it again
    /// with its calibration, in the Save, `--save-config`'s config and a
    /// new profile.
    #[test]
    fn a_tried_address_keeps_the_calibrated_sensor_through_a_handoff() {
        use renderer::options::{
            OptionEnv, RawOptionValue, find, seed_live_from_config, store_client_values,
        };
        let path = temp_config_path("tried-through-handoff");
        let saved = "render:\n  binaural:\n    head_tracking:\n      osc_address: /saved\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n";
        std::fs::write(&path, saved).unwrap();
        let tracking_of = |render: &RenderConfig| {
            render
                .binaural
                .as_ref()
                .and_then(|b| b.head_tracking.clone())
                .unwrap()
        };
        let seeded = |file: &Path| {
            let control = crate::test_support::fixture_control();
            control.set_config_path(path.clone());
            let config = renderer::config::Config::load(file).unwrap();
            let env = OptionEnv::of(&control);
            seed_live_from_config(
                &mut control.live.write(),
                config.render.as_ref().unwrap(),
                &env,
            );
            // As an engine starts: /saved's frame from the saved file.
            let sensor = renderer::binaural::SensorId::of(
                renderer::binaural::HeadTrackingSource::Osc,
                Some("/saved"),
                0,
            )
            .unwrap();
            let frame = renderer::binaural::SensorFrame {
                reference: renderer::binaural::HeadPose::from_quat_array([0.5; 4]),
                axes: renderer::binaural::HeadPose::identity(),
            };
            assert!(
                control
                    .live
                    .write()
                    .binaural
                    .tracking
                    .frames
                    .set(sensor, frame)
            );
            control
        };
        let address = find("head_tracking_osc_address").unwrap();
        let set = |control: &RendererControl, value: &str| {
            let env = OptionEnv::of(control);
            (address.set)(&mut control.live.write(), &RawOptionValue::Str(value), &env).unwrap();
        };

        // Quit on /tried: the handoff names /saved next to it.
        let control = seeded(&path);
        set(&control, "/tried");
        let sidecar = renderer::config::live_sidecar_path(&path);
        save_live_config_to_path(&control, None, &path, &sidecar).unwrap();
        let handoff = renderer::config::Config::load(&sidecar).unwrap();
        let ht = tracking_of(handoff.render.as_ref().unwrap());
        assert_eq!(ht.osc_address.as_deref(), Some("/tried"));
        assert_eq!(ht.osc_sensor.as_deref(), Some("/saved"));

        // Restarted on the handoff, tracking turned off over OSC: the Save
        // and a new profile name /saved with its calibration.
        let control = seeded(&sidecar);
        set(&control, "");
        let mut created = renderer::config::Config::load(&path).unwrap();
        store_live_copy_into_config(&control, &mut created);
        save_live_config(&control, None).unwrap();
        for (what, ht) in [
            ("new profile", tracking_of(created.render.as_ref().unwrap())),
            (
                "save",
                tracking_of(
                    renderer::config::Config::load(&path)
                        .unwrap()
                        .render
                        .as_ref()
                        .unwrap(),
                ),
            ),
        ] {
            assert_eq!(ht.osc_address, None, "{what}");
            assert_eq!(ht.osc_sensor.as_deref(), Some("/saved"), "{what}");
            assert_eq!(ht.reference_quat, Some([0.5; 4]), "{what}");
        }

        // Turned off by a flag over the handoff instead: the effective
        // config names /saved, and takes its saved calibration.
        std::fs::write(&path, saved).unwrap();
        let mut render = handoff.render.clone().unwrap();
        let env = OptionEnv::of(&control);
        let refused = store_client_values(
            &mut render,
            &[("head_tracking_osc_address", RawOptionValue::Str(""))],
            &env,
        );
        assert!(refused.is_empty(), "{refused:?}");
        renderer::options::adopt_saved_frames(
            &mut render,
            handoff.render.as_ref(),
            renderer::config::Config::load(&path)
                .unwrap()
                .render
                .as_ref(),
        );
        let ht = tracking_of(&render);
        assert_eq!(ht.osc_address, None);
        assert_eq!(ht.osc_sensor.as_deref(), Some("/saved"));
        assert_eq!(ht.reference_quat, Some([0.5; 4]));

        // /tried calibrated itself, then saved: it is the sensor calibrated
        // last, none other is named next to it, and a flag turning
        // tracking off keeps it with its calibration.
        let control = seeded(&path);
        set(&control, "/tried");
        recenter_at(&control, 90.0);
        save_live_config(&control, None).unwrap();
        let file = renderer::config::Config::load(&path)
            .unwrap()
            .render
            .unwrap();
        let ht = tracking_of(&file);
        let tried = ht.reference_quat.expect("/tried's reference");
        assert_eq!(ht.osc_sensor, None);
        let mut render = file.clone();
        store_client_values(
            &mut render,
            &[("head_tracking_osc_address", RawOptionValue::Str(""))],
            &env,
        );
        renderer::options::adopt_saved_frames(&mut render, Some(&file), Some(&file));
        let ht = tracking_of(&render);
        assert_eq!(ht.osc_sensor.as_deref(), Some("/tried"));
        assert_eq!(ht.reference_quat, Some(tried));
        std::fs::write(&path, saved).unwrap();

        // /tried saved while only tried, then calibrated by a targeted write:
        // it is the sensor calibrated last in the file too, and a flag
        // turning tracking off keeps it with its calibration.
        std::fs::write(
            &path,
            "render:\n  binaural:\n    head_tracking:\n      osc_address: /tried\n      osc_sensor: /saved\n",
        )
        .unwrap();
        let control = seeded(&path);
        assert_eq!(
            control.live.read().binaural.tracking.address.as_deref(),
            Some("/tried")
        );
        recenter_at(&control, 45.0);
        assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]));
        let file = renderer::config::Config::load(&path)
            .unwrap()
            .render
            .unwrap();
        let ht = tracking_of(&file);
        assert_eq!(
            ht.osc_sensor, None,
            "/saved still remembered next to /tried"
        );
        let tried = ht.reference_quat.expect("/tried's reference");
        let mut render = file.clone();
        store_client_values(
            &mut render,
            &[("head_tracking_osc_address", RawOptionValue::Str(""))],
            &env,
        );
        renderer::options::adopt_saved_frames(&mut render, Some(&file), Some(&file));
        let ht = tracking_of(&render);
        assert_eq!(ht.osc_sensor.as_deref(), Some("/tried"));
        assert_eq!(ht.reference_quat, Some(tried));
        std::fs::write(&path, saved).unwrap();

        // A flag trying /tried over the saved file, whose frames the
        // command line does not read: /saved stays remembered next to it.
        let mut render = renderer::config::Config::load(&path)
            .unwrap()
            .render
            .unwrap();
        let refused = store_client_values(
            &mut render,
            &[("head_tracking_osc_address", RawOptionValue::Str("/tried"))],
            &env,
        );
        assert!(refused.is_empty(), "{refused:?}");
        let ht = tracking_of(&render);
        assert_eq!(ht.osc_address.as_deref(), Some("/tried"));
        assert_eq!(ht.osc_sensor.as_deref(), Some("/saved"));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// With tracking over OSC off, the sensor the frames belong to is the
    /// last one left with a frame, not one only tried since: the Save and
    /// every copy name it, with its frame.
    #[test]
    fn the_remembered_osc_sensor_is_the_last_one_with_a_frame() {
        use renderer::options::{OptionEnv, RawOptionValue, find, seed_live_from_config};
        let path = temp_config_path("remembered-sensor");
        std::fs::write(
            &path,
            "render:\n  binaural:\n    head_tracking:\n      osc_sensor: /old\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n",
        )
        .unwrap();
        let tracking_of = |config: renderer::config::Config| {
            config
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .unwrap()
        };
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        {
            let config = renderer::config::Config::load_or_default(&path);
            let env = OptionEnv::of(&control);
            let mut live = control.live.write();
            seed_live_from_config(&mut live, config.render.as_ref().unwrap(), &env);
        }
        let address = find("head_tracking_osc_address").unwrap();
        let set = |value: &str| {
            let env = OptionEnv::of(&control);
            (address.set)(&mut control.live.write(), &RawOptionValue::Str(value), &env).unwrap();
        };
        set("/new");
        recenter_at(&control, 90.0);
        save_live_config(&control, None).unwrap();
        let reference = tracking_of(renderer::config::Config::load_or_default(&path))
            .reference_quat
            .expect("/new's reference saved");
        set("/tried");
        // A neutral capture there is no frame to remember either, in
        // either sign of identity, short of rounding.
        for (address, w) in [("/minus", -1.0), ("/round", 0.99)] {
            set(address);
            control
                .live
                .write()
                .binaural
                .tracking
                .capture(|f| {
                    f.reference = renderer::binaural::HeadPose::from_quat(w, 0.0, 0.0, 0.0)
                })
                .unwrap();
        }
        set("/reset");
        control
            .live
            .write()
            .binaural
            .tracking
            .calibrate(renderer::binaural::CalibrationStep::Reset)
            .unwrap();
        set("");
        assert_eq!(
            control.live.read().binaural.tracking.osc_sensor.as_deref(),
            Some("/new")
        );

        let sidecar = path.with_file_name("live.yaml");
        save_live_config_to_path(&control, None, &path, &sidecar).unwrap();
        let mut created = renderer::config::Config::load_or_default(&path);
        store_live_copy_into_config(&control, &mut created);
        save_live_config(&control, None).unwrap();
        for (what, ht) in [
            (
                "handoff",
                tracking_of(renderer::config::Config::load_or_default(&sidecar)),
            ),
            ("new profile", tracking_of(created)),
            (
                "save",
                tracking_of(renderer::config::Config::load_or_default(&path)),
            ),
        ] {
            assert_eq!(ht.osc_sensor.as_deref(), Some("/new"), "{what}");
            assert_eq!(ht.reference_quat, Some(reference), "{what}");
        }

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A state that names no OSC sensor (tracking off from the start, none
    /// remembered) is copied naming none: the sensor the file gained
    /// meanwhile keeps its calibration on disk, unmasked by a neutral copy.
    /// The Save, an update, keeps what the file holds.
    #[test]
    fn a_copy_of_a_state_without_an_osc_sensor_names_none() {
        let path = temp_config_path("no-osc-sensor");
        std::fs::write(&path, "render: {}\n").unwrap();
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        let gained = "render:\n  binaural:\n    head_tracking:\n      osc_sensor: /second\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n";
        std::fs::write(&path, gained).unwrap();
        let tracking_of = |config: renderer::config::Config| {
            config
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .unwrap_or_default()
        };
        let sidecar = path.with_file_name("live.yaml");
        save_live_config_to_path(&control, None, &path, &sidecar).unwrap();
        let mut created = renderer::config::Config::load_or_default(&path);
        store_live_copy_into_config(&control, &mut created);
        for (what, ht) in [
            (
                "handoff",
                tracking_of(renderer::config::Config::load_or_default(&sidecar)),
            ),
            ("new profile", tracking_of(created)),
        ] {
            assert_eq!(ht.osc_sensor, None, "{what}");
            assert_eq!(ht.frame_quats("osc"), (None, None), "{what}");
        }
        save_live_config(&control, None).unwrap();
        let ht = tracking_of(renderer::config::Config::load_or_default(&path));
        assert_eq!(ht.osc_sensor.as_deref(), Some("/second"));
        assert_eq!(ht.reference_quat, Some([0.5; 4]));

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A copy of what plays with tracking over OSC turned off (the handoff
    /// sidecar, a profile created from the live state) names the sensor the
    /// running state was on and carries its frame, not the sensor the file
    /// names meanwhile. The address read off a config is remembered the
    /// same way.
    #[test]
    fn a_copy_with_tracking_off_keeps_the_running_osc_sensor() {
        use renderer::binaural::HeadPose;
        use renderer::options::{OptionEnv, RawOptionValue, find, seed_live_from_config};
        let path = temp_config_path("head-off-copy");
        let sidecar = path.with_file_name("live.yaml");
        std::fs::write(
            &path,
            "render:\n  binaural:\n    head_tracking:\n      osc_sensor: /second\n      reference_quat: [0.5, 0.5, 0.5, 0.5]\n",
        )
        .unwrap();
        let tracking_of = |config: renderer::config::Config| {
            config
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .unwrap()
        };
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        let address = find("head_tracking_osc_address").unwrap();
        let set = |raw: RawOptionValue| {
            let env = OptionEnv::of(&control);
            (address.set)(&mut control.live.write(), &raw, &env).unwrap();
        };
        set(RawOptionValue::Str("/first"));
        let turned = HeadPose::from_euler_deg(90.0, 0.0, 0.0);
        {
            let mut live = control.live.write();
            let tracking = &mut live.binaural.tracking;
            tracking.ingest(turned, HeadPose::identity(), std::time::Instant::now());
            tracking.recenter().unwrap();
        }
        set(RawOptionValue::Str(""));
        assert_eq!(
            control.live.read().binaural.tracking.osc_sensor.as_deref(),
            Some("/first")
        );

        save_live_config_to_path(&control, None, &path, &sidecar).unwrap();
        let mut created = renderer::config::Config::load_or_default(&path);
        store_live_copy_into_config(&control, &mut created);
        for (what, ht) in [
            (
                "handoff",
                tracking_of(renderer::config::Config::load_or_default(&sidecar)),
            ),
            ("new profile", tracking_of(created)),
        ] {
            assert_eq!(ht.osc_address, None, "{what}");
            assert_eq!(ht.osc_sensor.as_deref(), Some("/first"), "{what}");
            let reference = ht.reference_quat.expect(what);
            assert_ne!(reference, [0.5; 4], "{what}: /second's frame");
        }

        // An address only tried, never captured from nor read, turned off
        // again: the frames are still /first's, and so is the sensor.
        set(RawOptionValue::Str("/tried"));
        set(RawOptionValue::Str(""));
        assert_eq!(
            control.live.read().binaural.tracking.osc_sensor.as_deref(),
            Some("/first")
        );
        let mut created = renderer::config::Config::default();
        store_live_copy_into_config(&control, &mut created);
        let ht = tracking_of(created);
        assert_eq!(ht.osc_sensor.as_deref(), Some("/first"));
        assert!(ht.reference_quat.is_some(), "/first's frame carried");

        // The sensor a config names is remembered as it, with tracking off
        // or on an address being tried, and not when that address is it.
        for (yaml, address, remembered) in [
            ("osc_sensor: ' /seeded '", None, Some("/seeded")),
            (
                "osc_address: /on\n      osc_sensor: /seeded",
                Some("/on"),
                Some("/seeded"),
            ),
            ("osc_address: /on\n      osc_sensor: /on", Some("/on"), None),
        ] {
            let text = format!("render:\n  binaural:\n    head_tracking:\n      {yaml}\n");
            std::fs::write(&path, text).unwrap();
            let config = renderer::config::Config::load_or_default(&path);
            let mut live = control.live.write();
            live.binaural.tracking.address = None;
            let env = OptionEnv::of(&control);
            seed_live_from_config(&mut live, config.render.as_ref().unwrap(), &env);
            let tracking = &live.binaural.tracking;
            assert_eq!(tracking.address.as_deref(), address, "{yaml}");
            assert_eq!(tracking.osc_sensor.as_deref(), remembered, "{yaml}");
        }

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A Save writes the tracking source chosen, and the choice is spent:
    /// a source this build does not know written to the file after it is
    /// kept by the next Save, the live source being a helper's or not. A
    /// source chosen since is written in its turn.
    #[test]
    fn a_saved_source_choice_is_spent() {
        use renderer::options::{OptionEnv, RawOptionValue, find};
        let path = temp_config_path("head-source-choice");
        let yaml = |source: &str| {
            format!("render:\n  binaural:\n    head_tracking:\n      source: {source}\n")
        };
        std::fs::write(&path, yaml("future_tracker")).unwrap();
        let stored = || {
            renderer::config::Config::load_or_default(&path)
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .and_then(|h| h.source)
        };
        let control = crate::test_support::fixture_control();
        control.set_config_path(path.clone());
        let source = find("head_tracking_source").unwrap();
        let port = find("head_tracking_sony_port").unwrap();
        let set = |spec: &renderer::options::OptionSpec, raw: RawOptionValue| {
            let env = OptionEnv::of(&control);
            (spec.set)(&mut control.live.write(), &raw, &env).unwrap();
        };
        for (chosen, saved) in [("nx", Some("nx")), ("osc", None), ("sony", Some("sony"))] {
            set(source, RawOptionValue::Str(chosen));
            save_live_config(&control, None).unwrap();
            assert_eq!(stored().as_deref(), saved, "{chosen}");
            assert!(!control.live.read().binaural.tracking.source_chosen);

            // Written to the file after that Save; only a port is edited.
            std::fs::write(&path, yaml("future_tracker")).unwrap();
            set(port, RawOptionValue::Number(5000.0));
            save_live_config(&control, None).unwrap();
            assert_eq!(stored().as_deref(), Some("future_tracker"), "{chosen}");
            // That Save kept a value to replace: the source in use chosen
            // again is a change to save, and the Save writes it.
            control.mark_clean();
            let applied =
                renderer::options::apply_to_control(&control, source, &RawOptionValue::Str(chosen))
                    .unwrap();
            assert!(
                applied.changed
                    && control
                        .config_dirty
                        .load(std::sync::atomic::Ordering::Relaxed),
                "{chosen}"
            );
            save_live_config(&control, None).unwrap();
            assert_eq!(stored().as_deref(), saved, "{chosen} chosen again");
            set(port, RawOptionValue::Number(4243.0));
        }
        // A choice made after the Save read the options is not spent by it.
        set(source, RawOptionValue::Str("nx"));
        let choices = control.live.read().binaural.tracking.source_choices;
        set(source, RawOptionValue::Str("osc"));
        assert_ne!(
            control.live.read().binaural.tracking.source_choices,
            choices
        );
        save_live_config(&control, None).unwrap();
        assert_eq!(stored(), None);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A source given on the command line is a choice like a client's: the
    /// config it is folded into carries it to the control that starts on
    /// it, whose Save then writes it over a stored source this build does
    /// not know, also where the flag names the source stored at startup.
    #[test]
    fn a_source_from_the_command_line_is_a_choice_the_save_writes() {
        use renderer::config::Config;
        use renderer::options::{
            OptionEnv, RawOptionValue, seed_live_from_config, store_client_values,
        };
        for (i, (on_disk, flag, saved)) in [
            ("future_tracker", "nx", Some("nx")),
            ("future_tracker", "sony", Some("sony")),
            ("future_tracker", "osc", None),
            ("sony", "nx", Some("nx")),
            ("sony", "osc", None),
            ("sony", "sony", Some("sony")),
        ]
        .into_iter()
        .enumerate()
        {
            let path = temp_config_path(&format!("head-source-cli-{i}"));
            std::fs::write(
                &path,
                format!("render:\n  binaural:\n    head_tracking:\n      source: {on_disk}\n"),
            )
            .unwrap();
            // The command line: the file, with the flag folded in.
            let mut effective = Config::load_or_default(&path);
            let refused = store_client_values(
                effective.render.as_mut().unwrap(),
                &[("head_tracking_source", RawOptionValue::Str(flag))],
                &OptionEnv::detached(),
            );
            assert!(refused.is_empty());

            // The control that starts on it publishes the flag's source…
            let control = crate::test_support::fixture_control();
            let env = OptionEnv::of(&control);
            seed_live_from_config(
                &mut control.live.write(),
                effective.render.as_ref().unwrap(),
                &env,
            );
            assert_eq!(control.live.read().binaural.tracking.source.as_str(), flag);
            // …and its Save records it.
            control.set_config_path(path.clone());
            save_live_config(&control, None).unwrap();
            let stored = Config::load_or_default(&path)
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .and_then(|h| h.source);
            assert_eq!(stored.as_deref(), saved, "{on_disk} with --{flag}");
            // `--save-config` saves the effective config itself.
            effective.save(&path).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains("live_source"), "{text}");

            // The flag is a choice also where it names the stored source:
            // a value written to the file while the engine runs is replaced
            // by the Save.
            std::fs::write(
                &path,
                format!("render:\n  binaural:\n    head_tracking:\n      source: {flag}\n"),
            )
            .unwrap();
            let mut effective = Config::load_or_default(&path);
            store_client_values(
                effective.render.as_mut().unwrap(),
                &[("head_tracking_source", RawOptionValue::Str(flag))],
                &OptionEnv::detached(),
            );
            let control = crate::test_support::fixture_control();
            seed_live_from_config(
                &mut control.live.write(),
                effective.render.as_ref().unwrap(),
                &OptionEnv::of(&control),
            );
            control.set_config_path(path.clone());
            std::fs::write(
                &path,
                "render:\n  binaural:\n    head_tracking:\n      source: future_tracker\n",
            )
            .unwrap();
            save_live_config(&control, None).unwrap();
            let stored = Config::load_or_default(&path)
                .render
                .and_then(|r| r.binaural)
                .and_then(|b| b.head_tracking)
                .and_then(|h| h.source);
            assert_eq!(
                stored.as_deref(),
                (flag != "osc").then_some(flag),
                "--{flag} over {flag}"
            );

            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    #[test]
    fn persist_surround_placement_side_omits_key_and_amends_sidecar() {
        use renderer::live_params::SurroundPlacement;
        let path = temp_config_path("surround-side");
        std::fs::write(
            &path,
            "render:\n  bridge_path: /tmp/libbridge.so\n  surround_placement: back\n",
        )
        .unwrap();
        let sidecar = renderer::config::live_sidecar_path(&path);
        std::fs::write(
            &sidecar,
            "render:\n  surround_placement: back\n  crossover_type: fir\n",
        )
        .unwrap();

        persist_render_fields_to_path(&path, None, |render| {
            renderer::options::store::surround_placement(render, SurroundPlacement::Side)
        });

        let written = std::fs::read_to_string(&path).unwrap();
        // Side is the default → skip-if-default omits the key entirely.
        assert!(
            !written.contains("surround_placement"),
            "default side should omit the key: {written}"
        );
        assert!(
            written.contains("bridge_path: /tmp/libbridge.so"),
            "known key lost: {written}"
        );
        assert_sidecar(&sidecar, &["crossover_type: fir"], &["surround_placement"]);

        let cfg = renderer::config::Config::load_or_default(&path);
        let placement = cfg
            .render
            .as_ref()
            .and_then(|render| render.options.surround_placement)
            .unwrap_or(SurroundPlacement::Side);
        assert_eq!(placement, SurroundPlacement::Side);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A running engine writes the profile it runs, whichever profile the
    /// file has active (docs/persistence-policy.md): the Save, the handoff
    /// and every targeted write, with the file active on another profile,
    /// without the running one, and on the running one.
    mod running_profile {
        use super::*;
        use renderer::config::{Config, live_sidecar_path, running_profile_name};
        use renderer::options::{OptionEnv, RawOptionValue, find, seed_live_from_config};

        const REFERENCE_OF_B: [f32; 4] = [0.5, 0.5, 0.5, 0.5];

        /// A file with the profiles `a` and `b`, `active` the active one,
        /// both tracking over the same OSC address; `b` has a reference, a
        /// Sony port and a source of its own, and each has a key this build
        /// does not model. `with_a: false` leaves `a` out.
        fn two_profile_file(tag: &str, active: &str, with_a: bool) -> PathBuf {
            let path = temp_config_path(&format!("running-{tag}"));
            renderer::config::discard_live_sidecar(&path);
            let section = |name: &str, pad: &str| {
                let own = if name == "b" {
                    format!(
                        "{pad}      source: future_b\n{pad}      sony_port: 4100\n{pad}      reference_quat: [0.5, 0.5, 0.5, 0.5]\n"
                    )
                } else {
                    String::new()
                };
                format!(
                    "{pad}osc: true\n{pad}future_key: of_{name}\n{pad}binaural:\n{pad}  head_tracking:\n{pad}      osc_address: /rot\n{own}"
                )
                .replace(&format!("{pad}      "), &format!("{pad}    "))
            };
            let mut text = format!(
                "top_level_future: kept\nactive_profile: {active}\nrender:\n{}profiles:\n",
                section(active, "  ")
            );
            for name in ["a", "b"] {
                if name != active && (name == "b" || with_a) {
                    text.push_str(&format!("  {name}:\n{}", section(name, "    ")));
                }
            }
            std::fs::write(&path, text).unwrap();
            // As a build that knows profiles leaves it: the active one
            // mirrored.
            Config::load(&path).unwrap().save(&path).unwrap();
            let _ = std::fs::remove_file(renderer::config::backup_path(&path));
            path
        }

        fn yaml(render: Option<&RenderConfig>) -> String {
            serde_yaml_ng::to_string(render.expect("section present")).unwrap()
        }

        fn head_tracking(render: Option<&RenderConfig>) -> renderer::config::HeadTrackingConfig {
            render
                .and_then(|r| r.binaural.as_ref())
                .and_then(|b| b.head_tracking.clone())
                .expect("head_tracking present")
        }

        /// The file still has the active profile `before` had, and profile
        /// `b` is as it was there: its section, and its mirror when it is
        /// the active one.
        fn assert_b_untouched(path: &Path, before: &Config) -> Config {
            let after = Config::load(path).expect("the file still parses");
            assert_eq!(after.active_profile_name(), before.active_profile_name());
            assert_eq!(
                yaml(after.profile_render("b")),
                yaml(before.profile_render("b")),
                "profile b changed"
            );
            assert_eq!(
                yaml(after.profiles.get("b")),
                yaml(before.profiles.get("b")),
                "the mirror of profile b changed"
            );
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("top_level_future: kept"), "{text}");
            after
        }

        /// A control running `profile` of the file at `path`, seeded from
        /// that profile's section as a host seeds it.
        fn control_running(path: &Path, profile: &str) -> Arc<RendererControl> {
            let control = crate::test_support::fixture_control();
            control.set_config_path(path.to_path_buf());
            let file = Config::load_or_default(path);
            if let Some(render) = file.profile_render(profile) {
                seed_live_from_config(&mut control.live.write(), render, &OptionEnv::of(&control));
            }
            control.set_profiles_info(file.profiles_info_running(profile));
            control
        }

        /// An unsaved edit: another Sony port.
        fn edit_port(control: &Arc<RendererControl>) {
            let port = find("head_tracking_sony_port").unwrap();
            (port.set)(
                &mut control.live.write(),
                &RawOptionValue::Number(5000.0),
                &OptionEnv::of(control),
            )
            .unwrap();
            control.mark_dirty();
        }

        #[test]
        fn the_save_writes_the_running_profile_not_the_files_active_one() {
            let path = two_profile_file("save", "b", true);
            let before = Config::load(&path).unwrap();
            let control = control_running(&path, "a");
            edit_port(&control);

            save_live_config(&control, None).expect("save");

            let after = assert_b_untouched(&path, &before);
            let a = after.profiles.get("a");
            assert_eq!(head_tracking(a).sony_port, Some(5000));
            assert_eq!(head_tracking(a).source, None, "b's source in a");
            assert!(yaml(a).contains("future_key: of_a"), "{}", yaml(a));
            assert!(a.unwrap().current_layout.is_some(), "the whole state");
            assert!(
                !control
                    .config_dirty
                    .load(std::sync::atomic::Ordering::Relaxed)
            );
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }

        /// A running profile the file does not have is made by the Save,
        /// from what a new file starts from: nothing of the active one's.
        #[test]
        fn the_save_makes_a_running_profile_the_file_does_not_have() {
            let path = two_profile_file("save-absent", "b", false);
            let before = Config::load(&path).unwrap();
            assert!(!before.profiles.contains_key("a"));
            let control = control_running(&path, "a");
            control.live.write().binaural.tracking.address = Some("/rot".into());
            edit_port(&control);

            save_live_config(&control, None).expect("save");

            let after = assert_b_untouched(&path, &before);
            let a = after.profiles.get("a");
            assert_eq!(head_tracking(a).sony_port, Some(5000));
            assert_eq!(head_tracking(a).osc_address.as_deref(), Some("/rot"));
            assert_eq!(head_tracking(a).source, None);
            assert_eq!(head_tracking(a).reference_quat, None, "b's reference");
            assert_eq!(a.unwrap().osc, Some(true), "as a new file records it");
            assert!(!yaml(a).contains("future_key"), "{}", yaml(a));
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }

        /// With the running profile active in the file, the Save writes
        /// `render` and its mirror, as it always did, and no other profile.
        #[test]
        fn the_save_of_the_files_active_profile_writes_render() {
            let path = two_profile_file("save-active", "a", true);
            let before = Config::load(&path).unwrap();
            // Seeded by a host or not, the profile is the file's active one.
            for seeded in [true, false] {
                let control = if seeded {
                    control_running(&path, "a")
                } else {
                    let control = control_running(&path, "a");
                    let unseeded = crate::test_support::fixture_control();
                    unseeded.set_config_path(path.clone());
                    *unseeded.live.write() = control.live.read().clone();
                    assert_eq!(unseeded.running_profile(), None);
                    unseeded
                };
                edit_port(&control);
                save_live_config(&control, None).expect("save");
                let after = assert_b_untouched(&path, &before);
                assert_eq!(after.active_profile_name(), "a");
                assert_eq!(head_tracking(after.render.as_ref()).sony_port, Some(5000));
                assert_eq!(
                    head_tracking(after.profiles.get("a")).sony_port,
                    Some(5000),
                    "the mirror, seeded: {seeded}"
                );
                assert!(yaml(after.render.as_ref()).contains("future_key: of_a"));
                std::fs::write(&path, serde_yaml_ng::to_string(&before).unwrap()).unwrap();
            }
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }

        /// The handoff is the running profile's: the sidecar names it
        /// active and carries its unsaved state, the file is not touched,
        /// and the next instance runs that profile and saves into it.
        #[test]
        fn the_handoff_is_labelled_with_the_running_profile() {
            for (tag, active, with_a) in [
                ("handoff", "b", true),
                ("handoff-absent", "b", false),
                ("handoff-active", "a", true),
            ] {
                let path = two_profile_file(tag, active, with_a);
                let on_disk = std::fs::read_to_string(&path).unwrap();
                let before = Config::load(&path).unwrap();
                let sidecar = live_sidecar_path(&path);
                let control = control_running(&path, "a");
                control.live.write().binaural.tracking.address = Some("/rot".into());
                edit_port(&control);

                save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");

                assert_eq!(std::fs::read_to_string(&path).unwrap(), on_disk, "{tag}");
                let handed = Config::load(&sidecar).unwrap();
                assert_eq!(handed.active_profile_name(), "a", "{tag}");
                let ht = head_tracking(handed.render.as_ref());
                assert_eq!(ht.sony_port, Some(5000), "{tag}");
                assert_eq!(ht.source, None, "{tag}: b's source handed over as a's");
                assert_eq!(ht.reference_quat, None, "{tag}: b's reference");
                assert_eq!(
                    yaml(handed.render.as_ref()).contains("future_key: of_a"),
                    with_a,
                    "{tag}"
                );
                // The file's own profile b goes along as it is.
                assert_eq!(
                    yaml(handed.profiles.get("b")),
                    yaml(before.profile_render("b")),
                    "{tag}"
                );

                // The next instance runs what was handed over…
                let (restored, live) = Config::load_or_default_with_live(&path);
                assert!(live, "{tag}");
                assert_eq!(running_profile_name(&path).as_deref(), Some("a"), "{tag}");
                let after = crate::test_support::fixture_control();
                after.set_config_path(path.clone());
                seed_live_from_config(
                    &mut after.live.write(),
                    restored.render.as_ref().unwrap(),
                    &OptionEnv::of(&after),
                );
                after.set_profiles_info(restored.profiles_info());
                assert_eq!(after.running_profile().as_deref(), Some("a"), "{tag}");
                // …and its Save writes that profile.
                save_live_config(&after, None).expect("save");
                let saved = assert_b_untouched(&path, &before);
                assert_eq!(
                    head_tracking(saved.profile_render("a")).sony_port,
                    Some(5000),
                    "{tag}"
                );
                assert!(!sidecar.exists(), "{tag}: the Save supersedes the handoff");
                let _ = std::fs::remove_dir_all(path.parent().unwrap());
            }
        }

        /// One live change per targeted write, and what the section it was
        /// written to then holds.
        type Targeted = (
            PersistOp,
            fn(&Arc<RendererControl>),
            fn(&RenderConfig) -> bool,
        );

        fn targeted_writes() -> [Targeted; 4] {
            use renderer::binaural::HeadPose;
            fn capture(
                control: &Arc<RendererControl>,
                set: fn(&mut renderer::binaural::SensorFrame, HeadPose),
            ) {
                let pose = HeadPose::from_euler_deg(40.0, 0.0, 0.0);
                control
                    .live
                    .write()
                    .binaural
                    .tracking
                    .capture(|f| set(f, pose))
                    .expect("a sensor to capture from");
            }
            fn own(quat: Option<[f32; 4]>) -> bool {
                quat.is_some_and(|q| q != REFERENCE_OF_B)
            }
            [
                (
                    PersistOp::HEAD_CENTER,
                    |c| capture(c, |f, pose| f.reference = pose),
                    |r| own(head_tracking(Some(r)).reference_quat),
                ),
                (
                    PersistOp::HEAD_AXES,
                    |c| capture(c, |f, pose| f.axes = pose),
                    |r| own(head_tracking(Some(r)).axes_quat),
                ),
                (
                    PersistOp::METER_RATE,
                    |c| c.set_meter_rate_hz(7.0),
                    |r| r.meter_rate == Some(7.0),
                ),
                (
                    PersistOp::DIAG_RATE,
                    |c| c.set_diag_rate_hz(3.0),
                    |r| r.diag_rate == Some(3.0),
                ),
            ]
        }

        /// A recenter, a calibration step and the cadences go to the
        /// running profile's section, although the file's active profile
        /// names the same sensor; a pending handoff is amended when it is
        /// that profile's, and left alone when it is another's.
        #[test]
        fn a_targeted_write_goes_to_the_running_profile() {
            for (i, (op, change, written)) in targeted_writes().into_iter().enumerate() {
                for sidecar_of in ["a", "b"] {
                    let path = two_profile_file(&format!("targeted-{i}-{sidecar_of}"), "b", true);
                    let before = Config::load(&path).unwrap();
                    let sidecar = live_sidecar_path(&path);
                    std::fs::write(
                        &sidecar,
                        format!(
                            "active_profile: {sidecar_of}\nrender:\n  binaural:\n    head_tracking:\n      osc_address: /rot\n"
                        ),
                    )
                    .unwrap();
                    let control = control_running(&path, "a");
                    control.live.write().binaural.tracking.address = Some("/rot".into());
                    change(&control);

                    assert!(persist_ops(&control, &[op]), "{}: placed", op.what);

                    let after = assert_b_untouched(&path, &before);
                    let a = after.profiles.get("a").expect("profile a");
                    assert!(written(a), "{}: not in a: {}", op.what, yaml(Some(a)));
                    assert!(yaml(Some(a)).contains("future_key: of_a"), "{}", op.what);
                    let pending = Config::load(&sidecar).unwrap();
                    assert_eq!(
                        written(pending.render.as_ref().unwrap()),
                        sidecar_of == "a",
                        "{}: the handoff of {sidecar_of}",
                        op.what
                    );
                    renderer::config::discard_live_sidecar(&path);
                    let _ = std::fs::remove_dir_all(path.parent().unwrap());
                }
            }
        }

        /// A control no host seeded writes into the file's active profile,
        /// and amends a pending or cached handoff only when it is that same
        /// profile's: one resolved name for both, never another profile's
        /// handoff.
        #[test]
        fn an_unseeded_write_amends_only_the_handoff_of_the_profile_it_wrote() {
            for (i, (op, change, written)) in targeted_writes().into_iter().enumerate() {
                for (sidecar_of, cached) in [("a", false), ("b", false), ("a", true), ("b", true)] {
                    let path =
                        two_profile_file(&format!("unseeded-{i}-{sidecar_of}-{cached}"), "a", true);
                    let sidecar = live_sidecar_path(&path);
                    std::fs::write(
                        &sidecar,
                        format!(
                            "active_profile: {sidecar_of}\nrender:\n  binaural:\n    head_tracking:\n      osc_address: /rot\n"
                        ),
                    )
                    .unwrap();
                    if cached {
                        // Consumed: the sidecar is gone, the overlay cached.
                        let (_, restored) = Config::load_or_default_with_live(&path);
                        assert!(restored && !sidecar.exists());
                    }
                    let control = crate::test_support::fixture_control();
                    control.set_config_path(path.clone());
                    control.live.write().binaural.tracking.address = Some("/rot".into());
                    change(&control);

                    let _ = persist_ops(&control, &[op]);

                    let after = Config::load(&path).unwrap();
                    assert!(
                        written(after.render.as_ref().unwrap()),
                        "{}: not in the file's active a",
                        op.what
                    );
                    let pending = if cached {
                        Config::load_or_default_with_live(&path).0
                    } else {
                        Config::load(&sidecar).unwrap()
                    };
                    assert_eq!(pending.active_profile_name(), sidecar_of);
                    assert_eq!(
                        written(pending.render.as_ref().unwrap()),
                        sidecar_of == "a",
                        "{}: the {} handoff of {sidecar_of}",
                        op.what,
                        if cached { "cached" } else { "pending" }
                    );
                    renderer::config::discard_live_sidecar(&path);
                    let _ = std::fs::remove_dir_all(path.parent().unwrap());
                }
            }
        }

        /// A file without the running profile has no section for a targeted
        /// write: it is left byte for byte, and the Save, which makes the
        /// profile, writes the value.
        #[test]
        fn a_targeted_write_waits_for_the_save_without_the_running_profile() {
            for (i, (op, change, written)) in targeted_writes().into_iter().enumerate() {
                let path = two_profile_file(&format!("targeted-absent-{i}"), "b", false);
                let on_disk = std::fs::read_to_string(&path).unwrap();
                let before = Config::load(&path).unwrap();
                let control = control_running(&path, "a");
                control.live.write().binaural.tracking.address = Some("/rot".into());
                change(&control);

                assert!(!persist_ops(&control, &[op]), "{}: unsaved", op.what);
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    on_disk,
                    "{}",
                    op.what
                );

                save_live_config(&control, None).expect("save");
                let after = assert_b_untouched(&path, &before);
                assert!(written(after.profiles.get("a").unwrap()), "{}", op.what);
                let _ = std::fs::remove_dir_all(path.parent().unwrap());
            }
        }

        /// With the running profile active in the file, a targeted write
        /// goes to `render`, as it always did, seeded by a host or not.
        #[test]
        fn a_targeted_write_of_the_files_active_profile_goes_to_render() {
            for (i, (op, change, written)) in targeted_writes().into_iter().enumerate() {
                for seeded in [true, false] {
                    let path =
                        two_profile_file(&format!("targeted-active-{i}-{seeded}"), "a", true);
                    let before = Config::load(&path).unwrap();
                    let control = if seeded {
                        control_running(&path, "a")
                    } else {
                        let control = crate::test_support::fixture_control();
                        control.set_config_path(path.clone());
                        control
                    };
                    control.live.write().binaural.tracking.address = Some("/rot".into());
                    change(&control);

                    assert!(persist_ops(&control, &[op]), "{}: placed", op.what);

                    let after = assert_b_untouched(&path, &before);
                    assert!(written(after.render.as_ref().unwrap()), "{}", op.what);
                    let _ = std::fs::remove_dir_all(path.parent().unwrap());
                }
            }
        }

        /// The state of the file a view write meets: what the code branches
        /// on (docs/persistence-policy.md, "Which profile a write lands in").
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Disk {
            /// No file; its directory takes one.
            Missing,
            /// No file, and its directory refuses one.
            MissingUncreatable,
            /// A file that loads, in a directory that takes writes.
            Writable,
            /// A read-only file in a directory that takes writes.
            FileReadOnly,
            /// A writable file in a read-only directory (a save that cannot
            /// make its temporary file writes the file in place).
            DirReadOnly,
            /// A read-only file in a read-only directory.
            ReadOnly,
            /// A file that does not parse.
            Unloadable,
            /// A file that cannot be read (mode 000).
            Unreadable,
            /// A file a newer build wrote (a later `schema_version`).
            Newer,
        }

        /// Whether, and how, the file has the running profile (`a`, or the
        /// implicit default for `{}`).
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Section {
            ActiveWithRender,
            ActiveWithoutRender,
            /// Active without a `render`, its keys only in `profiles`.
            ActiveInProfilesOnly,
            ImplicitDefault,
            InProfiles,
            Absent,
        }

        const EXISTING: [Disk; 4] = [
            Disk::Writable,
            Disk::FileReadOnly,
            Disk::DirReadOnly,
            Disk::ReadOnly,
        ];
        const UNLOADABLE: [Disk; 3] = [Disk::Unloadable, Disk::Unreadable, Disk::Newer];
        const SECTIONS: [Section; 6] = [
            Section::ActiveWithRender,
            Section::ActiveWithoutRender,
            Section::ActiveInProfilesOnly,
            Section::ImplicitDefault,
            Section::InProfiles,
            Section::Absent,
        ];

        /// The running profile, and the file for `section` holding
        /// `head_tracking` (its keys, one per line, unindented) where the
        /// running profile's section is.
        fn file_for(section: Section, head_tracking: &str) -> (&'static str, String) {
            let block = |indent: &str| -> String {
                if head_tracking.is_empty() {
                    return String::new();
                }
                let keys: String = head_tracking
                    .lines()
                    .map(|l| format!("{indent}    {l}\n"))
                    .collect();
                format!("{indent}binaural:\n{indent}  head_tracking:\n{keys}")
            };
            match section {
                Section::ActiveWithRender => (
                    "a",
                    format!("active_profile: a\nrender:\n  osc: true\n{}", block("  ")),
                ),
                Section::ActiveWithoutRender => ("a", "active_profile: a\n".into()),
                Section::ActiveInProfilesOnly => (
                    "a",
                    format!(
                        "active_profile: a\nprofiles:\n  a:\n    osc: true\n{}",
                        block("    ")
                    ),
                ),
                Section::ImplicitDefault => (renderer::config::DEFAULT_PROFILE, "{}\n".into()),
                Section::InProfiles => (
                    "a",
                    format!(
                        "active_profile: b\nrender:\n  osc: true\nprofiles:\n  a:\n    osc: true\n{}",
                        block("    ")
                    ),
                ),
                // The keys go to the profile that is not running.
                Section::Absent => (
                    "a",
                    format!("active_profile: b\nrender:\n  osc: true\n{}", block("  ")),
                ),
            }
        }

        /// Put `path` (and its directory) in `disk`'s state, from `text`.
        /// `false` when the state cannot be made here (permissions not
        /// enforced for this user: root).
        fn lay_out(path: &Path, disk: Disk, text: &str) -> bool {
            let dir = path.parent().unwrap();
            restore_modes(path);
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(dir.join("probe"));
            renderer::config::discard_live_sidecar(path);
            match disk {
                Disk::Missing | Disk::MissingUncreatable => {}
                Disk::Unloadable => std::fs::write(path, "render: [\n").unwrap(),
                Disk::Newer => std::fs::write(
                    path,
                    format!(
                        "schema_version: {}\n{text}",
                        renderer::config::CONFIG_SCHEMA_VERSION + 1
                    ),
                )
                .unwrap(),
                _ => std::fs::write(path, text).unwrap(),
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |p: &Path, m: u32| {
                    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
                };
                match disk {
                    Disk::FileReadOnly => mode(path, 0o444),
                    Disk::DirReadOnly => mode(dir, 0o555),
                    Disk::ReadOnly => {
                        mode(path, 0o444);
                        mode(dir, 0o555);
                    }
                    Disk::MissingUncreatable => mode(dir, 0o555),
                    Disk::Unreadable => mode(path, 0o000),
                    _ => return true,
                }
                // Each restriction must hold for this user (root, in a user
                // namespace too, passes them): probe it without changing
                // anything, and skip the state when it does not hold.
                let file_refuses_writes =
                    || std::fs::OpenOptions::new().write(true).open(path).is_err();
                let dir_refuses_files = || {
                    let probe = dir.join("probe");
                    let made = std::fs::File::create(&probe).is_ok();
                    let _ = std::fs::remove_file(&probe);
                    !made
                };
                match disk {
                    Disk::FileReadOnly => file_refuses_writes(),
                    Disk::DirReadOnly | Disk::MissingUncreatable => dir_refuses_files(),
                    Disk::ReadOnly => file_refuses_writes() && dir_refuses_files(),
                    Disk::Unreadable => std::fs::read(path).is_err(),
                    _ => true,
                }
            }
            #[cfg(not(unix))]
            {
                !matches!(
                    disk,
                    Disk::FileReadOnly
                        | Disk::DirReadOnly
                        | Disk::ReadOnly
                        | Disk::MissingUncreatable
                        | Disk::Unreadable
                )
            }
        }

        fn restore_modes(path: &Path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir = path.parent().unwrap();
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644));
            }
        }

        /// A control no host seeded with a running profile runs the file's
        /// active one: the section a write meets is that profile's.
        fn as_unseeded(section: Section) -> Section {
            match section {
                // The file's active `b`, with its `render`.
                Section::InProfiles | Section::Absent => Section::ActiveWithRender,
                other => other,
            }
        }

        /// The cadence table, generated: every file state and section, for
        /// a control seeded with the running profile and one not seeded,
        /// against the table's model. (Its rows for a file that does not
        /// load, and for a read-only file that has the running
        /// profile, leave `saved` as it was although nothing was written:
        /// reported, not endorsed.)
        #[test]
        fn a_cadence_write_follows_whether_the_file_has_the_running_profile() {
            let path = temp_config_path("cadence-table");
            // (saved, the value in the file afterwards)
            let model = |disk: Disk, section: Section| -> (bool, bool) {
                match disk {
                    Disk::Unloadable | Disk::Unreadable | Disk::Newer => (true, false),
                    Disk::Missing => (false, true),
                    Disk::MissingUncreatable => (false, false),
                    _ if section == Section::Absent => (false, false),
                    Disk::ReadOnly | Disk::FileReadOnly => (true, false),
                    _ => (true, true),
                }
            };
            let mut cases: Vec<(Disk, Section)> = vec![
                (Disk::Missing, Section::Absent),
                (Disk::MissingUncreatable, Section::Absent),
            ];
            for disk in UNLOADABLE {
                cases.push((disk, Section::ActiveWithRender));
            }
            for disk in EXISTING {
                for section in SECTIONS {
                    cases.push((disk, section));
                }
            }
            let mut wrong = Vec::new();
            let mut ran = 0;
            for (disk, section) in cases {
                for seeded in [true, false] {
                    let (running, text) = file_for(section, "");
                    if !lay_out(&path, disk, &text) {
                        continue;
                    }
                    ran += 1;
                    let before = std::fs::read(&path).ok();
                    let control = crate::test_support::fixture_control();
                    control.set_config_path(path.clone());
                    if seeded {
                        control.set_profiles_info(Config::default().profiles_info_running(running));
                    }
                    control.set_meter_rate_hz(7.0);
                    let saved = persist_ops(&control, &[PersistOp::METER_RATE]);
                    let after = std::fs::read(&path).ok();
                    restore_modes(&path);
                    let value = Config::load(&path).ok().and_then(|c| {
                        let name = if seeded {
                            running.to_string()
                        } else {
                            c.active_profile_name().to_string()
                        };
                        c.profile_render(&name).and_then(|r| r.meter_rate)
                    });
                    let got = (saved, value == Some(7.0));
                    let expected = if seeded {
                        model(disk, section)
                    } else {
                        model(disk, as_unseeded(section))
                    };
                    if got != expected {
                        wrong.push(format!(
                            "{disk:?} {section:?} seeded {seeded}: got {got:?}, the table says {expected:?}"
                        ));
                    }
                    if !got.1 && after != before {
                        wrong.push(format!(
                            "{disk:?} {section:?} seeded {seeded}: the file changed"
                        ));
                    }
                }
            }
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
            assert!(ran >= 3, "ran {ran}");
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// What the file holds for the captured sensor's frame.
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Held {
            Nothing,
            /// Another rotation than the capture.
            Other,
            /// The capture's own rotation (written out).
            Same,
        }

        /// The capture table, generated: every file state, section, sensor
        /// key the file may hold for the captured source (an OSC address,
        /// an `osc_sensor`, a Sony port, against a default and another live
        /// port, odd values included; Nx), held frame (none, another, the
        /// same), turned or neutral, for a recenter and a calibration's
        /// axes, on a control seeded with the running profile and one not
        /// seeded, against the table's model.
        #[test]
        fn a_capture_write_follows_the_running_profile_and_its_sensor() {
            use renderer::binaural::{HeadPose, HeadTrackingSource as Src};
            let path = temp_config_path("capture-table");
            const OTHER: [f32; 4] = [0.8660254, 0.0, 0.0, 0.5];
            // The default Sony port, which a file without `sony_port` names.
            const D: u16 = renderer::binaural::DEFAULT_SONY_PORT;
            // (source, live Sony port, the keys the file holds, whether
            // they name the captured sensor)
            let sensors: Vec<(Src, u16, &str, bool)> = vec![
                (Src::Osc, D, "", false),
                (Src::Osc, D, "osc_address: /rot", true),
                (Src::Osc, D, "osc_address: \" /rot \"", true),
                (Src::Osc, D, "osc_address: /other", false),
                (Src::Osc, D, "osc_sensor: /rot", true),
                (Src::Osc, D, "osc_sensor: /other", false),
                (Src::Osc, D, "osc_address: /other\nosc_sensor: /rot", false),
                (Src::Osc, D, "osc_address: \"  \"\nosc_sensor: /rot", true),
                (Src::Sony, D, "", true),
                (Src::Sony, 5001, "", false),
                (Src::Sony, D, "sony_port: 4243", true),
                (Src::Sony, 5001, "sony_port: 4243", false),
                (Src::Sony, D, "sony_port: 5001", false),
                (Src::Sony, 5001, "sony_port: 5001", true),
                (Src::Sony, 5001, "sony_port: \"5001\"", true),
                (Src::Sony, 5001, "sony_port: 5000.6", true),
                (Src::Sony, 1, "sony_port: 0", true),
                (Src::Sony, 65535, "sony_port: 70000", true),
                (Src::Sony, D, "sony_port: true", true),
                (Src::Nx, D, "", true),
            ];
            // What a file without `head_tracking` names for the source.
            let names_by_default = |source: Src, port: u16| match source {
                Src::Osc => false,
                Src::Sony => port == D,
                Src::Nx => true,
            };
            let quat = |q: [f32; 4]| format!("[{}, {}, {}, {}]", q[0], q[1], q[2], q[3]);
            // The frame the file holds for `source`'s sensor.
            let held_keys = |source: Src, reference: [f32; 4], axes: [f32; 4]| -> String {
                let keys = format!(
                    "reference_quat: {}\naxes_quat: {}",
                    quat(reference),
                    quat(axes)
                );
                match source {
                    Src::Osc => keys,
                    Src::Sony | Src::Nx => {
                        let name = if source == Src::Sony { "sony" } else { "nx" };
                        let keys: String = keys.lines().map(|l| format!("    {l}\n")).collect();
                        format!("sensors:\n  {name}:\n{}", keys.trim_end())
                    }
                }
            };
            // (saved, the file changed)
            let model = |disk: Disk, section: Section, stored: bool, held: Held, turned: bool| {
                let missing = matches!(disk, Disk::Missing | Disk::MissingUncreatable);
                if UNLOADABLE.contains(&disk) || (!missing && section == Section::Absent) {
                    return (false, false);
                }
                if !stored {
                    return (!turned, false);
                }
                if held == Held::Same || !(turned || held == Held::Other) {
                    return (true, false);
                }
                match disk {
                    Disk::Missing => (false, true),
                    Disk::MissingUncreatable | Disk::ReadOnly | Disk::FileReadOnly => {
                        (false, false)
                    }
                    _ => (true, true),
                }
            };
            let mut cases = Vec::new();
            for &(source, port, keys, names) in &sensors {
                for turned in [true, false] {
                    if keys.is_empty() {
                        // A new file holds no keys.
                        for disk in [Disk::Missing, Disk::MissingUncreatable] {
                            cases.push((
                                disk,
                                Section::Absent,
                                source,
                                port,
                                keys,
                                names,
                                Held::Nothing,
                                turned,
                            ));
                        }
                        for disk in UNLOADABLE {
                            cases.push((
                                disk,
                                Section::ActiveWithRender,
                                source,
                                port,
                                keys,
                                names,
                                Held::Nothing,
                                turned,
                            ));
                        }
                    }
                    for disk in EXISTING {
                        for section in SECTIONS {
                            let keyless = matches!(
                                section,
                                Section::ActiveWithoutRender | Section::ImplicitDefault
                            );
                            if keyless && !keys.is_empty() {
                                continue;
                            }
                            // Keys only in `profiles` for the active profile
                            // are not read: the default sensors are named.
                            let stored = if section == Section::ActiveInProfilesOnly {
                                names_by_default(source, port)
                            } else {
                                names
                            };
                            let helds: &[Held] = if names && !keyless {
                                &[Held::Nothing, Held::Other, Held::Same]
                            } else {
                                &[Held::Nothing]
                            };
                            for &held in helds {
                                // A held frame in `profiles` for the active
                                // profile is not read either.
                                if section == Section::ActiveInProfilesOnly && held != Held::Nothing
                                {
                                    continue;
                                }
                                cases.push((
                                    disk, section, source, port, keys, stored, held, turned,
                                ));
                            }
                        }
                    }
                }
            }
            let seeded_control = crate::test_support::fixture_control();
            seeded_control.set_config_path(path.clone());
            // Never seeded: it runs the file's active profile.
            let unseeded_control = crate::test_support::fixture_control();
            unseeded_control.set_config_path(path.clone());
            let mut wrong = Vec::new();
            let mut ran = 0;
            for (disk, section, source, port, keys, stored, held, turned) in cases {
                for (axes, seeded) in [(false, true), (true, true), (false, false), (true, false)] {
                    let control = if seeded {
                        seeded_control.set_profiles_info(
                            Config::default().profiles_info_running(file_for(section, "").0),
                        );
                        &seeded_control
                    } else {
                        &unseeded_control
                    };
                    let pose = if turned {
                        HeadPose::from_euler_deg(36.0, 0.0, 0.0)
                    } else {
                        HeadPose::identity()
                    };
                    let frame = {
                        let mut live = control.live.write();
                        let tracking = &mut live.binaural.tracking;
                        *tracking = Default::default();
                        tracking.address = Some("/rot".into());
                        tracking.source = source;
                        tracking.sony_port = port;
                        tracking.ingest(pose, HeadPose::identity(), std::time::Instant::now());
                        tracking.recenter().unwrap();
                        let sensor = tracking.captured.clone().expect("captured");
                        let mut frame = tracking.frames.get(&sensor).expect("frame");
                        if axes {
                            frame.axes = pose;
                            tracking.frames.set(sensor, frame);
                        }
                        frame
                    };
                    let mut text = keys.to_string();
                    let held_text = match held {
                        Held::Nothing => None,
                        Held::Other => Some(held_keys(source, OTHER, OTHER)),
                        Held::Same => Some(held_keys(
                            source,
                            frame.reference.to_quat_array(),
                            frame.axes.to_quat_array(),
                        )),
                    };
                    if let Some(h) = held_text {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&h);
                    }
                    let (_, file) = file_for(section, &text);
                    if !lay_out(&path, disk, &file) {
                        continue;
                    }
                    ran += 1;
                    let before = std::fs::read(&path).ok();
                    let op = if axes {
                        PersistOp::HEAD_AXES
                    } else {
                        PersistOp::HEAD_CENTER
                    };
                    let saved = persist_ops(control, &[op]);
                    let after = std::fs::read(&path).ok();
                    restore_modes(&path);
                    let got = (saved, after != before);
                    // Unseeded, the write meets the file's active profile,
                    // `b` for these two: over `Absent` its `render` holds
                    // the keys; over `InProfiles` it holds none (the
                    // default sensors, no frame).
                    let expected = match section {
                        Section::Absent if !seeded => {
                            model(disk, as_unseeded(section), stored, held, turned)
                        }
                        Section::InProfiles if !seeded => model(
                            disk,
                            as_unseeded(section),
                            names_by_default(source, port),
                            Held::Nothing,
                            turned,
                        ),
                        _ => model(disk, section, stored, held, turned),
                    };
                    if got != expected {
                        wrong.push(format!(
                            "{disk:?} {section:?} seeded {seeded} {source:?} port {port} keys {keys:?} held {held:?} turned {turned} axes {axes}: got {got:?}, the table says {expected:?}"
                        ));
                    }
                }
            }
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
            assert!(ran > 100, "ran {ran}");
            assert!(
                wrong.is_empty(),
                "{} row(s):\n{}",
                wrong.len(),
                wrong.join("\n")
            );
        }

        /// A file that does not exist has no active profile to leave
        /// alone: whichever write makes it, it is the running profile's,
        /// active under its name, and the next start runs that state.
        #[test]
        fn a_missing_file_is_made_as_the_running_profiles() {
            let path = temp_config_path("running-missing-file");
            let sidecar = live_sidecar_path(&path);
            let fresh = || {
                let _ = std::fs::remove_file(&path);
                renderer::config::discard_live_sidecar(&path);
                let control = crate::test_support::fixture_control();
                control.set_config_path(path.clone());
                control.set_profiles_info(Config::default().profiles_info_running("studio"));
                control.live.write().binaural.tracking.address = Some("/rot".into());
                edit_port(&control);
                control
            };
            let assert_studio = |config: &Config, what: &str| {
                assert_eq!(config.active_profile_name(), "studio", "{what}");
                assert!(
                    !config
                        .profiles
                        .contains_key(renderer::config::DEFAULT_PROFILE),
                    "{what}: a default profile nobody ran"
                );
            };

            let control = fresh();
            save_live_config(&control, None).expect("save");
            let saved = Config::load(&path).unwrap();
            assert_studio(&saved, "save");
            assert_eq!(head_tracking(saved.render.as_ref()).sony_port, Some(5000));
            assert_eq!(saved.render.as_ref().unwrap().osc, Some(true));

            let control = fresh();
            save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");
            assert!(!path.exists(), "the handoff never writes the file");
            let handed = Config::load(&sidecar).unwrap();
            assert_studio(&handed, "handoff");
            assert_eq!(head_tracking(handed.render.as_ref()).sony_port, Some(5000));

            // A write that changes nothing makes no file, named after the
            // running profile or not.
            let control = fresh();
            assert!(persist_ops(&control, &[PersistOp::HEAD_CENTER]));
            assert!(!path.exists(), "a neutral capture made the file");

            // A write that makes the file puts its value there, and leaves
            // the rest of what runs unsaved (the caller marks it so): the
            // file holds that value alone. Either cadence.
            for op in [PersistOp::METER_RATE, PersistOp::DIAG_RATE] {
                let _ = std::fs::remove_file(&path);
                let control = fresh();
                control.set_meter_rate_hz(7.0);
                control.set_diag_rate_hz(3.0);
                assert!(!persist_ops(&control, &[op]), "{}", op.what);
                assert!(path.exists(), "{}", op.what);
                // The file made, the next one is placed.
                control.set_meter_rate_hz(8.0);
                control.set_diag_rate_hz(4.0);
                assert!(persist_ops(&control, &[op]), "{}", op.what);
            }
            let control = fresh();
            control.set_meter_rate_hz(7.0);
            let _ = std::fs::remove_file(&path);
            assert!(!persist_ops(&control, &[PersistOp::METER_RATE]));
            let written = Config::load(&path).unwrap();
            assert_studio(&written, "targeted write");
            assert_eq!(written.render.as_ref().unwrap().meter_rate, Some(7.0));

            renderer::config::discard_live_sidecar(&path);
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }
}
