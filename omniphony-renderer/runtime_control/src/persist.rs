use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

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
/// ([`load_for_write`]): into `render` when the file has that profile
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
    let (mut config, running) = load_for_write(control, &path)?;
    write_inline_filters(control, &path, &running)?;
    let held = path.exists() && config.profile_render(&running).is_some();
    let render = config.profile_render_or_new(&running);
    seed_what_is_not_saved(control, held, render);
    store_live_into_render(control, host, render);
    // The input plumbing saved is the machine's: where the file has another
    // profile active, its `render` is where the next start reads it.
    config.carry_plumbing_to_active(&running, host.is_some());
    // A deliberate save supersedes any pending live-handoff overlay.
    commit_config(&path, &config)?;
    control.set_handed_over(None);
    control.mark_clean();
    note_config_written(control);

    Ok(SaveLiveConfigResult {
        path,
        restart_required: false,
    })
}

/// After a write to the config file: a host that started without one has it
/// now, so it no longer runs on the defaults of a missing file
/// (`config_status`, which [`live_handoff_wanted`] keys on and Studio's
/// About shows). Every writer that can make the file calls it: the Save, a
/// targeted view write, a profile operation.
pub fn note_config_written(control: &RendererControl) {
    if control.config_status().as_deref() == Some(ConfigLoadStatus::Missing.as_str())
        && control.config_path().is_some_and(|path| path.exists())
    {
        control.set_config_status(Some(ConfigLoadStatus::Loaded.as_str().into()));
    }
}

/// Directory, next to the config file, where a Save writes the inline
/// correction filters of the profile it saves.
pub const INLINE_FILTER_DIR: &str = "room-correction";

/// Write every unsaved inline correction filter (`LiveParams::inline_filters`,
/// a measurement client's upload) as a mono float WAV file under
/// `room-correction/<profile>/` (the profile the Save writes, the running
/// one) next to the config file at `config_path`
/// ([`write_inline_filter_files`]), point its speaker's `correction_filter`
/// at it, and drop the inline filter: the speaker then plays the file, the
/// same taps. Only the Save does this (docs/persistence-policy.md): inline
/// filters are render state. An inline filter whose speaker no longer exists
/// (renamed or removed) is dropped without a file. Fails before touching the
/// layout if a file cannot be written.
pub fn write_inline_filters(
    control: &RendererControl,
    config_path: &Path,
    profile: &str,
) -> Result<()> {
    if control.live.read().inline_filters.is_empty() {
        return Ok(());
    }
    let written = write_inline_filter_files(control, config_path, profile)?;
    control.with_editable_layout(|layout| {
        for speaker in &mut layout.speakers {
            if let Some((_, file)) = written.iter().find(|(name, _)| *name == speaker.name) {
                speaker.correction_filter = Some(file.clone());
            }
        }
    });
    control.live.write().inline_filters = Default::default();
    crate::osc::refresh_output_filters(control);
    // The name a client chose, shortened for the log; the files are under
    // its whole name.
    log::info!(
        "saved {} inline correction filter(s) for profile '{}'",
        written.len(),
        renderer::diag::name(profile)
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
            .map_err(|e| anyhow!("cannot create {}: {e}", renderer::diag::path(&dir)))?;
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
                Err(e) => return Err(anyhow!("cannot read {}: {e}", renderer::diag::path(&file))),
            }
            let temp = dir.join(format!(".{stem}.wav.tmp"));
            std::fs::write(&temp, &bytes)
                .and_then(|()| std::fs::rename(&temp, &file))
                .map_err(|e| {
                    let _ = std::fs::remove_file(&temp);
                    anyhow!(
                        "cannot write the correction filter of {} to {}: {e}",
                        renderer::diag::name(&speaker.name),
                        renderer::diag::path(&file)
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

/// Load `path` for a write by this engine ([`renderer::config::Config::load_for_update`])
/// and name the profile the write lands in: the one the engine runs
/// ([`RendererControl::running_profile`]), whichever profile the file has
/// active (docs/persistence-policy.md, "Which profile a write lands in").
pub fn load_for_write(
    control: &RendererControl,
    path: &Path,
) -> Result<(renderer::config::Config, String)> {
    let mut config = renderer::config::Config::load_for_update(path)?;
    let running = running_profile_in(&mut config, path, control.running_profile());
    Ok((config, running))
}

/// The profile a write by an engine running `running` lands in, `config`
/// being what `path` holds now. A control no host seeded runs no profile of
/// its own and follows the file's active one. A file that does not exist
/// has no active profile of its own to leave alone: the file the write makes
/// is the running profile's, active under its name, and not a `default`
/// profile on built-in defaults with the running one beside it.
fn running_profile_in(
    config: &mut renderer::config::Config,
    path: &Path,
    running: Option<String>,
) -> String {
    match running {
        Some(running) => {
            if !path.exists() {
                config.active_profile = Some(running.clone());
            }
            running
        }
        None => config.active_profile_name().to_string(),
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
/// The sidecar is the running profile's ([`load_for_write`]): it names that
/// profile active and its `render` is the live state over that profile's
/// section of the base, whichever profile the base has active (kept as its
/// `profiles` entry), so that the next instance runs, and saves, the profile
/// this one ran ([`renderer::config::Config::seat_profile`]). A sidecar
/// written from a state with nothing unsaved ([`live_handoff_wanted`]) is
/// marked so ([`renderer::config::Config::live_saved`]): the next instance
/// runs that profile and starts clean.
pub fn save_live_config_to_path(
    control: &Arc<RendererControl>,
    host: Option<&dyn HostControlHandler>,
    base_path: &std::path::Path,
    out_path: &std::path::Path,
) -> Result<()> {
    let mut config = renderer::config::Config::load_or_default(base_path);
    let running = running_profile_in(&mut config, base_path, control.running_profile());
    // Only a profile the file holds is saved: one it lacks (deleted under
    // the engine, or the file gone) lives in the handoff alone.
    let held = base_path.exists() && config.has_profile(&running);
    let in_file = base_path.exists() && config.profile_render(&running).is_some();
    config.seat_profile(&running);
    seed_what_is_not_saved(
        control,
        in_file,
        config.render.get_or_insert_with(Default::default),
    );
    store_live_into_config(control, host, &mut config);
    // The next instance reads `config_status` from the file, which the user
    // may have fixed meanwhile: tell it this state is still the fallback.
    config.live_from_parse_error =
        control.config_status().as_deref() == Some(ConfigLoadStatus::ParseError.as_str());
    // A parse-error fallback runs on defaults, not on anything saved.
    config.live_saved =
        !control.config_dirty.load(Ordering::Relaxed) && !config.live_from_parse_error && held;
    config.save_without_backup(out_path)?;

    Ok(())
}

/// Whether a host leaving `config_path` should hand its live state over
/// ([`save_live_config_to_path`]): when it holds unsaved changes, and when it
/// runs another profile than the one the file has active, which the next
/// instance would otherwise run instead (docs/persistence-policy.md, "Which
/// profile a write lands in"), and when the file it started on is gone,
/// which leaves its state nowhere else. A state running on the built-in
/// defaults of a file that failed to parse, or of a file that was missing
/// from the start, hands over only what is unsaved.
pub fn live_handoff_wanted(control: &RendererControl, config_path: &Path) -> bool {
    if control.config_dirty.load(Ordering::Relaxed) {
        return true;
    }
    let status = control.config_status();
    if status.as_deref() == Some(ConfigLoadStatus::ParseError.as_str()) {
        return false;
    }
    // Removed under a host that ran on it: told apart from a host that never
    // had one by the status it published, which a Save that makes the file
    // updates.
    if !config_path.exists() {
        return status.as_deref() != Some(ConfigLoadStatus::Missing.as_str());
    }
    control.running_profile().is_some_and(|running| {
        renderer::config::Config::load_or_default(config_path).active_profile_name() != running
    })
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
    store_live_into_render(
        control,
        host,
        config.render.get_or_insert_with(Default::default),
    );
}

/// [`store_live_into_config`] into `render`, the section of the profile the
/// live state is written to: the running profile's
/// ([`renderer::config::Config::profile_render_or_new`]), which the file may
/// keep under `profiles` rather than in `render`.
///
/// A renderer that runs on the config of a gain table file writes what was
/// changed since beside the keys of the section it loaded, which are the
/// device's, and nothing else of what it took from the file
/// ([`renderer::gain_tables::file_config::FileConfig::keep_own`]).
pub fn store_live_into_render(
    control: &Arc<RendererControl>,
    host: Option<&dyn HostControlHandler>,
    render: &mut RenderConfig,
) {
    let from_file = control
        .file_config()
        .map(|config| (config, Box::new(render.clone())));
    store_whole_live_state(control, host, render);
    if let Some((config, own)) = from_file {
        config.keep_own(render, &live_section(control), &own, false);
    }
}

/// Before the live state is stored in `render`: give it what this renderer
/// loaded of a section and does not play, where the config file does not have
/// it. That is what another instance handed over unsaved (the device's own
/// settings for a renderer on a gain table file, the changes made to such a
/// file for one that is not), and, for a section that is gone from the file
/// (`held` is false), the device's own settings.
fn seed_what_is_not_saved(control: &RendererControl, held: bool, render: &mut RenderConfig) {
    let handed_over = control.handed_over();
    match control.file_config() {
        Some(config) if !held || handed_over.is_some() => config.restore(render),
        None => {
            if let Some(section) = handed_over {
                render.vbap_table_config_changes = section.vbap_table_config_changes;
            }
        }
        Some(_) => {}
    }
}

/// [`store_live_into_render`] for the new profile `profile`, which is to play
/// what is heard: also what the command line gave over the config of a gain
/// table file, and the measured filters no Save has written yet
/// ([`store_inline_filters_into`]). On the settings of the section alone, it
/// does not ask for a file's: that one could not be used.
pub fn store_heard_into_render(
    control: &Arc<RendererControl>,
    config_path: &Path,
    profile: &str,
    render: &mut RenderConfig,
) -> Result<()> {
    let own = Box::new(render.clone());
    store_whole_live_state(control, None, render);
    store_inline_filters_into(control, config_path, profile, render)?;
    if let Some(config) = control.file_config() {
        let mut now = live_section(control);
        now.current_layout = render.current_layout.clone();
        config.keep_own(render, &now, &own, true);
    } else {
        render.vbap_table_config = render.vbap_table_config.filter(|asked| !asked);
    }
    Ok(())
}

/// The live state as a Save writes it over an empty section.
pub fn live_section(control: &Arc<RendererControl>) -> Box<RenderConfig> {
    let mut section = Box::<RenderConfig>::default();
    store_whole_live_state(control, None, &mut section);
    section
}

/// Have the Saves of a renderer that has just started, or switched profile, on
/// `render` leave out what it took from a gain table file. `handed_over`: the
/// section carries the unsaved state of another instance. `host_layout`: the
/// host was given a layout, which plays instead of the section's.
pub fn record_file_config(
    control: &Arc<RendererControl>,
    render: Option<&RenderConfig>,
    handed_over: bool,
    host_layout: bool,
) {
    control.set_handed_over(render.filter(|_| handed_over).cloned().map(Box::new));
    let config = render.and_then(|render| render.file_config.clone());
    if let Some(config) = &config {
        config.set_baseline(live_section(control), host_layout);
    }
    control.set_file_config(config);
}

fn store_whole_live_state(
    control: &Arc<RendererControl>,
    host: Option<&dyn HostControlHandler>,
    render: &mut RenderConfig,
) {
    let live = control.live.read();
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
    render.current_layout = Some(layout_snapshot);
    render.speaker_layout = None;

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
    // the room is written against its radius (in metres, or in ratios next
    // to `room_scale_m` when the metres would not read back).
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
    // calibration, which the recenter writes at once (the persistence
    // policy's exception) and an explicit Save carries through; both are
    // omitted when back at identity to keep the YAML clean.
    let bin = render.binaural.get_or_insert_with(Default::default);
    bin.ear_mutes = Some([live.binaural.ears[0].muted, live.binaural.ears[1].muted]);
    let tracking = &live.binaural.tracking;
    let ht = bin.head_tracking.get_or_insert_with(Default::default);
    let identity = renderer::binaural::HeadPose::identity();
    ht.reference_quat =
        (tracking.reference != identity).then(|| tracking.reference.to_quat_array());
    ht.axes_quat = (tracking.axes != identity).then(|| tracking.axes.to_quat_array());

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

    // The layout in use stands in for the configured one, which did not
    // load (`SubstituteLayout`): the configured one is written, as the
    // runtime found it, never the stand-in. The room above is written in
    // metres against the layout in use, as it plays, where the section the
    // stand-in plays for stores a scale (the stand-in was fitted to it) or
    // the user changed the room in metres meanwhile (that size is theirs:
    // the configured layout is fitted to it once it loads). Over a section
    // that stores none, a room left as it was goes back as the section
    // stored it, in ratios alone, or the stand-in's radius would become the
    // scale the configured layout is fitted to (`StandInRoom`).
    if let Some(configured) = control.layout_substitute() {
        render.speaker_layout = configured.link;
        render.current_layout = None;
        if let Some(room) = control.stand_in_room().filter(|room| !room.scaled) {
            let radius_m = control.with_editable_layout(|layout| layout.radius_m);
            let unchanged = {
                let live = control.live.read();
                room.same_metres(
                    live.room_ratio,
                    live.room_ratio_rear,
                    live.room_ratio_lower,
                    radius_m,
                )
            };
            if unchanged {
                renderer::config_fields::room::store_unscaled(
                    render,
                    room.ratios,
                    room.rear,
                    room.lower,
                );
            }
        }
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
    /// A field of the live parameters.
    Live(fn(&mut RenderConfig, &LiveParams)),
    /// A value `RendererControl` holds outside them (the cadence atomics).
    Control(fn(&mut RenderConfig, &RendererControl)),
}

impl PersistOp {
    /// The head-tracking recenter reference, so the chosen "forward" survives
    /// an engine rebuild (mpv track change) and a restart.
    pub const HEAD_CENTER: Self = Self {
        what: "head recenter",
        store: PersistStore::Live(|render, live| {
            let ht = head_tracking_config(render);
            ht.reference_quat = non_identity_quat(live.binaural.tracking.reference);
        }),
    };

    /// The sensor-to-head axis calibration, next to the recenter reference.
    pub const HEAD_AXES: Self = Self {
        what: "head axes",
        store: PersistStore::Live(|render, live| {
            let ht = head_tracking_config(render);
            ht.axes_quat = non_identity_quat(live.binaural.tracking.axes);
        }),
    };

    /// The meter publication cadence: view state, it never waits for a Save.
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
/// one. Best-effort: a failure is logged, never raised — the live change has
/// already been applied, and the explicit Save still covers it.
///
/// Returns `false` when the change is not saved by this write, and the
/// caller then marks the live state unsaved, or it would be lost on a clean
/// quit: when the file has no section for the running profile, so the fields
/// wait for the Save that makes it, when the write fails or the file no
/// longer loads ([`persist_render_fields_to_path`]), and when the write ends
/// a handoff the rest of the state still needed ([`write_ends_handoff`]).
/// The one exception is a state that is the defaults of a file that failed
/// to parse when it was loaded (`config_status = parse_error`): nothing it
/// holds is the user's to keep, no Save writes over it
/// ([`refuse_live_state_from_defaults`]), so a file it still cannot load
/// leaves it as it was.
pub fn persist_ops(control: &RendererControl, ops: &[PersistOp]) -> bool {
    if ops.is_empty() {
        return true;
    }
    let Some(path) = control.config_path() else {
        return true;
    };
    let running = control.running_profile();
    let handoff_wanted = handoff_before_partial_write(control, &path);
    let write = persist_render_fields_to_path(&path, running.as_deref(), |render| {
        let live = control.live.read();
        for op in ops {
            match op.store {
                PersistStore::Live(store) => store(render, &live),
                PersistStore::Control(store) => store(render, control),
            }
        }
    });
    let placed = match write {
        FieldWrite::Written => true,
        FieldWrite::NotWritten => false,
        FieldWrite::Refused => {
            control.config_status().as_deref() == Some(ConfigLoadStatus::ParseError.as_str())
        }
    };
    let what: Vec<&str> = ops.iter().map(|op| op.what).collect();
    if write == FieldWrite::Written {
        note_config_written(control);
        log::debug!("persisted {} to {}", what.join(", "), path.display());
    }
    placed && !write_ends_handoff(control, &path, handoff_wanted)
}

/// Taken before a write that stores only part of the running state (a
/// targeted view write, a profile's bookkeeping), for
/// [`write_ends_handoff`]: whether the host's state needs a handoff because
/// the file it ran on is gone. Such a write leaves the running profile and
/// the one the file has active as they were, or renames both alike, so a
/// file it remakes is the one way it ends a handoff; a file that is there is
/// not read for this.
///
/// A file made again so holds none of the settings a renderer on a gain table
/// file has and does not play: they are kept for the next Save or handoff.
pub fn handoff_before_partial_write(control: &RendererControl, path: &Path) -> bool {
    if path.exists() {
        return false;
    }
    if let Some(config) = control.file_config()
        && control.handed_over().is_none()
    {
        control.set_handed_over(Some(Box::new(config.section().clone())));
    }
    live_handoff_wanted(control, path)
}

/// Whether a write that stores only part of the running state has just
/// ended the handoff that state needed: `handoff_wanted` is
/// [`handoff_before_partial_write`] from before the write. Remaking a file
/// removed under the host, as the running profile's with the written fields
/// alone, is such a write: the next start would run that file and drop the
/// rest. What the write did not store is then unsaved, until a Save writes
/// it or a switch replaces it; the caller marks it so, and the host hands it
/// over as it leaves the port (a quit, a yield).
pub fn write_ends_handoff(control: &RendererControl, path: &Path, handoff_wanted: bool) -> bool {
    handoff_wanted && !live_handoff_wanted(control, path)
}

/// Targeted config write: load the existing config, let `store` set *only*
/// its fields (every other key survives, unknown ones included via the
/// config's flattened `extra`) and save it. Best-effort; logs on error, and
/// leaves a file that fails to parse untouched.
///
/// `running` is the profile the writing engine runs
/// ([`RendererControl::running_profile`]; `None` follows the file's active
/// one): the fields go into that profile's section, `render` or its
/// `profiles` entry. A file that has no such profile is left as it is — the
/// value stays in the live state, and the Save, which makes the profile,
/// writes it — while a file that does not exist is made, as that profile's.
/// A pending overlay is amended only when it is that profile's. Says whether
/// the fields reached the file ([`FieldWrite`]).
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
) -> FieldWrite {
    let loaded = renderer::config::Config::load_for_update(path);
    let mut placed = true;
    // The profile written, in the file and in a pending overlay alike; only
    // an unseeded write over a file that does not load names none.
    let profile = running.map(str::to_string).or_else(|| {
        loaded
            .as_ref()
            .ok()
            .map(|config| config.active_profile_name().to_string())
    });
    // A file this build refuses (it fails to parse, it cannot be read, or a
    // newer build wrote it) is left untouched.
    let refused = loaded.is_err();
    let written = loaded.and_then(|mut config| {
        let name = running_profile_in(&mut config, path, running.map(str::to_string));
        let Some(render) = config.profile_render_mut(&name) else {
            log::debug!(
                "{} has no profile '{}': the live change waits for the Save",
                path.display(),
                renderer::diag::name(&name)
            );
            placed = false;
            return Ok(());
        };
        store(render);
        // No `.bak`: a view write must not rotate away the file as it was
        // before the last Save, and it runs on the OSC thread.
        config.save_without_backup(path)
    });
    if let Err(e) = written {
        log::warn!("failed to persist a live change to {}: {e}", path.display());
        // A write that failed: the value is the live state's alone, unsaved
        // until a Save writes it (and handed over as such when the host
        // leaves).
        placed = false;
    }
    renderer::config::amend_live_overlay(path, |overlay| {
        // An overlay is one profile's unsaved state, in its `render`.
        let ours = profile
            .as_deref()
            .is_none_or(|name| overlay.active_profile_name() == name);
        if ours {
            store(overlay.render.get_or_insert_with(Default::default));
        }
        ours
    });
    match (refused, placed) {
        (true, _) => FieldWrite::Refused,
        (false, true) => FieldWrite::Written,
        (false, false) => FieldWrite::NotWritten,
    }
}

/// What a targeted write ([`persist_render_fields_to_path`]) did with the
/// fields it was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldWrite {
    /// They are in the file.
    Written,
    /// They are not: the file has no section for the profile (the Save that
    /// makes it writes them) or the write failed (logged).
    NotWritten,
    /// The file is one this build refuses, which it left untouched: it does
    /// not load (it fails to parse, or it cannot be read) or a newer build
    /// wrote it. Logged.
    Refused,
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
        let (_dir, path) = temp_config_path("inline-filters");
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
        let loaded =
            load_filter(&FilterSource::File(saved.into()), &control.stores(), 44_100).unwrap();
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
        let (_dir, path) = temp_config_path("inline-immutable");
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
                &control.stores(),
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
        let (_dir, path) = temp_config_path("parse-error");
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
        let (_dir, path) = temp_config_path("parse-error-fixed");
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
        let (_dir, path) = temp_config_path("unknown-enum");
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
        let (_dir, path) = temp_config_path("placement-kept-mode");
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
        let (_dir, path) = temp_config_path("newer-schema");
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
        let (_dir, path) = temp_config_path("bak-kept");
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
        let (_dir, path) = temp_config_path("handoff-parse-error");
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

    /// A config path in a scratch directory of its own, removed when the
    /// returned guard is dropped.
    fn temp_config_path(tag: &str) -> (renderer::test_support::TempDir, PathBuf) {
        let dir = renderer::test_support::TempDir::new(&format!("orender-crm-persist-{tag}"));
        let path = dir.join("config.yaml");
        (dir, path)
    }

    /// The global `channel_render_mode` key is legacy (issue #858): a file
    /// still carrying `host` loads, the engine stays on the spatial path
    /// (mpv's `--ad-orender-channel-mode=auto` keeps the engine's mode), and
    /// the next Save drops the key, from the file and from a pending handoff.
    #[test]
    fn a_save_drops_the_legacy_channel_render_mode() {
        let (_dir, path) = temp_config_path("legacy-crm");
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
    }

    #[test]
    fn persist_surround_placement_writes_back_and_amends_sidecar() {
        use renderer::live_params::SurroundPlacement;
        let (_dir, path) = temp_config_path("surround-back");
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
    }

    #[test]
    fn persist_head_center_writes_reference_and_amends_sidecar() {
        let (_dir, path) = temp_config_path("head-center");
        std::fs::write(
            &path,
            "render:\n  bridge_path: /tmp/libbridge.so\n  binaural:\n    head_tracking:\n      osc_address: /android/rotationvector\n",
        )
        .unwrap();
        let sidecar = renderer::config::live_sidecar_path(&path);
        std::fs::write(&sidecar, "render:\n  surround_placement: back\n").unwrap();

        let control = crate::test_support::fixture_control();
        let reference = [0.5, 0.5, 0.5, 0.5];
        control.live.write().binaural.tracking.reference =
            renderer::binaural::HeadPose::from_quat_array(reference);
        control.set_config_path(path.clone());
        persist_ops(&control, &[PersistOp::HEAD_CENTER]);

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
        control.live.write().binaural.tracking.reference = renderer::binaural::HeadPose::identity();
        persist_ops(&control, &[PersistOp::HEAD_CENTER]);
        let cfg = renderer::config::Config::load_or_default(&path);
        let ht = cfg
            .render
            .as_ref()
            .and_then(|r| r.binaural.as_ref())
            .and_then(|b| b.head_tracking.as_ref())
            .expect("head_tracking present");
        assert_eq!(ht.reference_quat, None, "identity should omit the key");
    }

    #[test]
    fn persist_surround_placement_side_omits_key_and_amends_sidecar() {
        use renderer::live_params::SurroundPlacement;
        let (_dir, path) = temp_config_path("surround-side");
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
    }

    /// A running engine writes the profile it runs, whichever profile the
    /// file has active (docs/persistence-policy.md, "Which profile a write
    /// lands in"; mgth/Omniphony#935): the Save, the handoff and every
    /// targeted write, with the file active on another profile, without the
    /// running one, and on the running one.
    mod running_profile {
        use super::*;
        use renderer::config::{Config, live_sidecar_path};
        use renderer::live_params::{ProfilesInfo, SurroundPlacement};

        /// `config.yaml` with the profiles `a` and `b`, `active` the active
        /// one, as a build that knows profiles leaves it (the active one
        /// mirrored). Each section names itself in its output file and in a
        /// key this build does not model; `with_a: false` leaves `a` out.
        fn two_profile_file(
            tag: &str,
            active: &str,
            with_a: bool,
        ) -> (renderer::test_support::TempDir, PathBuf) {
            let (dir, path) = temp_config_path(&format!("running-{tag}"));
            let section = |name: &str, pad: &str| {
                format!("{pad}output_file: of_{name}\n{pad}future_key: of_{name}\n")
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
            Config::load(&path).unwrap().save(&path).unwrap();
            let _ = std::fs::remove_file(renderer::config::backup_path(&path));
            (dir, path)
        }

        /// Profile `name`'s section as the file holds it: `render` for the
        /// active one, its `profiles` entry otherwise.
        fn section(config: &Config, name: &str) -> Option<RenderConfig> {
            if config.active_profile_name() == name {
                config.render.clone()
            } else {
                config.profiles.get(name).cloned()
            }
        }

        fn yaml(render: Option<RenderConfig>) -> String {
            serde_yaml_ng::to_string(&render.expect("section present")).unwrap()
        }

        /// The file still has the active profile it had, and profile `b` is
        /// as it was: its section, its mirror, and the top-level key this
        /// build does not model.
        fn assert_b_untouched(path: &Path, before: &Config) -> Config {
            let after = Config::load(path).expect("the file still parses");
            assert_eq!(after.active_profile_name(), before.active_profile_name());
            assert_eq!(
                yaml(section(&after, "b")),
                yaml(section(before, "b")),
                "profile b changed"
            );
            assert_eq!(
                yaml(after.profiles.get("b").cloned()),
                yaml(before.profiles.get("b").cloned()),
                "the mirror of profile b changed"
            );
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("top_level_future: kept"), "{text}");
            after
        }

        /// A control running `profile` of the file at `path`, as a host
        /// seeds it, with one unsaved edit: surround placement `back`.
        fn running(path: &Path, profile: &str) -> Arc<RendererControl> {
            let control = crate::test_support::fixture_control();
            control.set_config_path(path.to_path_buf());
            control.set_profiles_info(ProfilesInfo {
                active: profile.to_string(),
                names: vec!["a".into(), "b".into()],
            });
            control.live.write().options.surround_placement = SurroundPlacement::Back;
            control.mark_dirty();
            control
        }

        fn placement(render: &RenderConfig) -> Option<SurroundPlacement> {
            render.options.surround_placement
        }

        fn own_key(render: &RenderConfig) -> Option<String> {
            render
                .extra
                .get("future_key")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        }

        /// Running `a` over a file active on `b`, the Save writes `a`'s
        /// section, keeps `a`'s own keys, and leaves `b` and the file's
        /// active profile alone.
        #[test]
        fn the_save_writes_the_running_profile_not_the_files_active_one() {
            let (_dir, path) = two_profile_file("save", "b", true);
            let before = Config::load(&path).unwrap();
            let control = running(&path, "a");

            save_live_config(&control, None).expect("save");

            let after = assert_b_untouched(&path, &before);
            let a = section(&after, "a").expect("a kept");
            assert_eq!(placement(&a), Some(SurroundPlacement::Back));
            assert_eq!(a.output_file.as_deref(), Some("of_a"));
            assert_eq!(own_key(&a).as_deref(), Some("of_a"));
            assert!(
                !control
                    .config_dirty
                    .load(std::sync::atomic::Ordering::Relaxed)
            );
        }

        /// A running profile the file does not have is made by the Save,
        /// from what a new file starts from and nothing of the file's
        /// active profile.
        #[test]
        fn the_save_makes_a_running_profile_the_file_lacks() {
            let (_dir, path) = two_profile_file("save-absent", "b", false);
            let before = Config::load(&path).unwrap();
            let control = running(&path, "a");

            save_live_config(&control, None).expect("save");

            let after = assert_b_untouched(&path, &before);
            let a = section(&after, "a").expect("a made");
            assert_eq!(placement(&a), Some(SurroundPlacement::Back));
            assert_eq!(a.osc, Some(true), "a new file's OSC state");
            assert_eq!(a.output_file, None, "nothing of b");
            assert_eq!(own_key(&a), None, "nothing of b");
        }

        /// A file that does not exist (any more) is made as the running
        /// profile's, by the Save and by a targeted write alike: active
        /// under its name, not a `default` profile beside it.
        #[test]
        fn a_missing_file_is_made_as_the_running_profiles() {
            for targeted in [false, true] {
                let (_dir, path) = two_profile_file(&format!("missing-{targeted}"), "b", true);
                std::fs::remove_file(&path).unwrap();
                let control = running(&path, "a");
                control.set_meter_rate_hz(7.0);

                if targeted {
                    persist_ops(&control, &[PersistOp::METER_RATE]);
                } else {
                    save_live_config(&control, None).expect("save");
                }

                let made = Config::load(&path).expect("file made");
                assert_eq!(made.active_profile_name(), "a", "targeted: {targeted}");
                assert_eq!(made.profile_names(), ["a"], "targeted: {targeted}");
                let a = made.render.clone().unwrap();
                assert_eq!(a.meter_rate, Some(7.0), "targeted: {targeted}");
                assert_eq!(a.osc, Some(true), "a new file's OSC state");
            }
        }

        /// With the running profile active in the file, the Save is what it
        /// was: `render` and its mirror, `b` untouched.
        #[test]
        fn the_save_of_the_files_active_profile_is_unchanged() {
            let (_dir, path) = two_profile_file("save-aligned", "a", true);
            let before = Config::load(&path).unwrap();
            let control = running(&path, "a");

            save_live_config(&control, None).expect("save");

            let after = assert_b_untouched(&path, &before);
            assert_eq!(after.active_profile_name(), "a");
            let render = after.render.clone().expect("render");
            assert_eq!(placement(&render), Some(SurroundPlacement::Back));
            assert_eq!(own_key(&render).as_deref(), Some("of_a"));
            // The mirror is the same state (only `render` is normalised on
            // load, so the two are compared by what the Save wrote).
            let mirror = after.profiles.get("a").expect("mirror");
            assert_eq!(placement(mirror), Some(SurroundPlacement::Back));
            assert_eq!(own_key(mirror).as_deref(), Some("of_a"));
        }

        /// A control no host seeded runs no profile of its own: its Save
        /// follows the file's active profile, as before.
        #[test]
        fn an_unseeded_save_follows_the_files_active_profile() {
            let (_dir, path) = two_profile_file("save-unseeded", "b", true);
            let control = crate::test_support::fixture_control();
            control.set_config_path(path.clone());
            control.live.write().options.surround_placement = SurroundPlacement::Back;

            save_live_config(&control, None).expect("save");

            let after = Config::load(&path).unwrap();
            assert_eq!(after.active_profile_name(), "b");
            let b = after.render.clone().expect("render");
            assert_eq!(placement(&b), Some(SurroundPlacement::Back));
            assert_eq!(own_key(&b).as_deref(), Some("of_b"));
            let a = section(&after, "a").unwrap();
            assert_eq!(placement(&a), None);
        }

        /// The handoff is the running profile's: it names `a` active, holds
        /// the live state over `a`'s section, and keeps the file's `b` as a
        /// profile, so the next instance runs, and saves, `a`. The file is
        /// not touched.
        #[test]
        fn the_handoff_is_labelled_with_the_running_profile() {
            for (tag, with_a) in [("handoff", true), ("handoff-absent", false)] {
                let (_dir, path) = two_profile_file(tag, "b", with_a);
                let file = std::fs::read(&path).unwrap();
                let before = Config::load(&path).unwrap();
                let control = running(&path, "a");
                let sidecar = live_sidecar_path(&path);

                save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");

                assert_eq!(std::fs::read(&path).unwrap(), file, "{tag}");
                let handed = Config::load(&sidecar).unwrap();
                assert_eq!(handed.active_profile_name(), "a", "{tag}");
                let a = handed.render.clone().expect("render");
                assert_eq!(placement(&a), Some(SurroundPlacement::Back), "{tag}");
                let expected = with_a.then(|| "of_a".to_string());
                assert_eq!(own_key(&a), expected, "{tag}");
                assert_eq!(
                    yaml(handed.profiles.get("b").cloned()),
                    yaml(section(&before, "b")),
                    "{tag}: b is the file's"
                );
                renderer::config::discard_live_sidecar(&path);
            }
        }

        /// The handoff of the file's active profile is what it was.
        #[test]
        fn the_handoff_of_the_files_active_profile_is_unchanged() {
            let (_dir, path) = two_profile_file("handoff-aligned", "a", true);
            let before = Config::load(&path).unwrap();
            let control = running(&path, "a");
            let sidecar = live_sidecar_path(&path);

            save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");

            let handed = Config::load(&sidecar).unwrap();
            assert_eq!(handed.active_profile_name(), "a");
            let render = handed.render.clone().unwrap();
            assert_eq!(placement(&render), Some(SurroundPlacement::Back));
            assert_eq!(own_key(&render).as_deref(), Some("of_a"));
            assert_eq!(
                yaml(handed.profiles.get("b").cloned()),
                yaml(section(&before, "b"))
            );
            renderer::config::discard_live_sidecar(&path);
        }

        /// Whether a section holds what a targeted write wrote.
        type Written = fn(&RenderConfig) -> bool;

        /// Every targeted write, each with a value of its own in the live
        /// state, and what it writes into a section.
        fn targeted_writes(control: &RendererControl) -> Vec<(PersistOp, Written)> {
            let pose = renderer::binaural::HeadPose::from_euler_deg(30.0, 0.0, 0.0);
            {
                let mut live = control.live.write();
                live.binaural.tracking.reference = pose;
                live.binaural.tracking.axes = pose;
            }
            control.set_meter_rate_hz(7.0);
            control.set_diag_rate_hz(3.0);
            fn ht(render: &RenderConfig) -> Option<&renderer::config::HeadTrackingConfig> {
                render
                    .binaural
                    .as_ref()
                    .and_then(|b| b.head_tracking.as_ref())
            }
            vec![
                (PersistOp::HEAD_CENTER, |r| {
                    ht(r).is_some_and(|h| h.reference_quat.is_some())
                }),
                (PersistOp::HEAD_AXES, |r| {
                    ht(r).is_some_and(|h| h.axes_quat.is_some())
                }),
                (PersistOp::METER_RATE, |r| r.meter_rate == Some(7.0)),
                (PersistOp::DIAG_RATE, |r| r.diag_rate == Some(3.0)),
            ]
        }

        /// A recenter, a calibration step and the cadences go to the running
        /// profile's section, and leave `b` alone; with the running profile
        /// active in the file, they go to `render` as before.
        #[test]
        fn a_targeted_write_goes_to_the_running_profile() {
            for active in ["b", "a"] {
                let probe = crate::test_support::fixture_control();
                for (op, written) in targeted_writes(&probe) {
                    let (_dir, path) =
                        two_profile_file(&format!("targeted-{active}-{}", op.what), active, true);
                    let before = Config::load(&path).unwrap();
                    let control = running(&path, "a");
                    targeted_writes(&control);

                    assert!(persist_ops(&control, &[op]), "{} placed", op.what);

                    let after = assert_b_untouched(&path, &before);
                    let a = section(&after, "a").unwrap();
                    assert!(written(&a), "{} not in a (file on {active})", op.what);
                    assert_eq!(own_key(&a).as_deref(), Some("of_a"));
                    assert_eq!(placement(&a), None, "only the field: {}", op.what);
                }
            }
        }

        /// A file without the running profile is left as it is by a
        /// targeted write: the value stays in the live state for the Save,
        /// which makes the profile.
        #[test]
        fn a_targeted_write_waits_for_the_save_without_the_running_profile() {
            let probe = crate::test_support::fixture_control();
            for (op, written) in targeted_writes(&probe) {
                let (_dir, path) =
                    two_profile_file(&format!("targeted-absent-{}", op.what), "b", false);
                let file = std::fs::read(&path).unwrap();
                let control = running(&path, "a");
                targeted_writes(&control);

                assert!(
                    !persist_ops(&control, &[op]),
                    "{} waits: the caller marks it unsaved",
                    op.what
                );
                assert_eq!(std::fs::read(&path).unwrap(), file, "{}", op.what);

                save_live_config(&control, None).expect("save");
                let a = section(&Config::load(&path).unwrap(), "a").unwrap();
                assert!(written(&a), "{} saved", op.what);
            }
        }

        /// A pending handoff is one profile's unsaved state: a targeted
        /// write amends it when it is the running profile's, never another
        /// profile's.
        #[test]
        fn a_targeted_write_amends_only_the_running_profiles_handoff() {
            for (handoff_of, amended) in [("a", true), ("b", false)] {
                let (_dir, path) =
                    two_profile_file(&format!("targeted-handoff-{handoff_of}"), "b", true);
                let sidecar = live_sidecar_path(&path);
                let mut handoff = Config::load(&path).unwrap();
                handoff.active_profile = Some(handoff_of.to_string());
                handoff.render = section(&handoff, handoff_of);
                handoff.save_without_backup(&sidecar).unwrap();
                let pending = std::fs::read(&sidecar).unwrap();
                let control = running(&path, "a");
                control.set_meter_rate_hz(7.0);

                persist_ops(&control, &[PersistOp::METER_RATE]);

                if amended {
                    let handed = Config::load(&sidecar).unwrap();
                    assert_eq!(handed.render.unwrap().meter_rate, Some(7.0));
                } else {
                    assert_eq!(std::fs::read(&sidecar).unwrap(), pending);
                }
                renderer::config::discard_live_sidecar(&path);
            }
        }

        /// The inline filters a Save writes go under the directory of the
        /// profile it saves: the running one, or the file's active one for a
        /// control no host seeded.
        #[test]
        fn the_save_writes_inline_filters_for_the_profile_it_saves() {
            use renderer::output_correction::FilterSamples;
            for (seeded, saved, other) in [(true, "a", "b"), (false, "b", "a")] {
                let (_dir, path) = two_profile_file(&format!("inline-{seeded}"), "b", true);
                let control = if seeded {
                    running(&path, "a")
                } else {
                    let control = crate::test_support::fixture_control();
                    control.set_config_path(path.clone());
                    control
                };
                let name = control.editable_layout().speakers[1].name.clone();
                let samples = Arc::new(FilterSamples::new(48_000, vec![0.5; 64], 48_000).unwrap());
                {
                    let mut live = control.live.write();
                    let mut inline = std::collections::BTreeMap::new();
                    inline.insert(name.clone(), Arc::clone(&samples));
                    live.inline_filters = Arc::new(inline);
                }

                save_live_config(&control, None).expect("save");

                let filter = control.editable_layout().speakers[1]
                    .correction_filter
                    .clone()
                    .expect("the speaker plays the written file");
                let dir = path.parent().unwrap().join(INLINE_FILTER_DIR);
                assert_eq!(
                    Path::new(&filter).parent(),
                    Some(dir.join(saved).as_path()),
                    "{filter}"
                );
                assert!(!dir.join(other).exists());
            }
        }

        /// Whether the departing host hands over: unsaved changes always;
        /// a clean state when it runs another profile than the file's
        /// active one, and not otherwise; never a clean state running on
        /// the defaults of a file that failed to parse.
        #[test]
        fn a_clean_host_hands_over_only_a_profile_the_file_does_not_run() {
            let (_dir, path) = two_profile_file("wanted", "b", true);
            for (profile, dirty, status, wanted) in [
                ("a", false, None, true),
                ("b", false, None, false),
                ("b", true, None, true),
                ("a", false, Some(ConfigLoadStatus::ParseError), false),
                ("a", true, Some(ConfigLoadStatus::ParseError), true),
            ] {
                let control = running(&path, profile);
                if !dirty {
                    control.mark_clean();
                }
                if let Some(status) = status {
                    control.set_config_status(Some(status.as_str().into()));
                }
                assert_eq!(
                    live_handoff_wanted(&control, &path),
                    wanted,
                    "running {profile}, dirty {dirty}, {status:?}"
                );
            }
            let unseeded = crate::test_support::fixture_control();
            unseeded.set_config_path(path.clone());
            assert!(!live_handoff_wanted(&unseeded, &path), "unseeded, clean");
        }

        /// After a Save of `a` over a file still active on `b`, nothing is
        /// unsaved, yet the next instance must run `a`: the clean handoff
        /// carries it, marked saved, and its successor starts on `a` clean.
        /// A dirty one stays unsaved.
        #[test]
        fn a_clean_handoff_runs_the_profile_saved_and_clean() {
            for dirty in [false, true] {
                let (_dir, path) = two_profile_file(&format!("clean-handoff-{dirty}"), "b", true);
                let control = running(&path, "a");
                save_live_config(&control, None).expect("save");
                if dirty {
                    control.mark_dirty();
                }
                let sidecar = live_sidecar_path(&path);

                save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");
                let (next, restored) = Config::load_or_default_with_live(&path);

                assert_eq!(next.active_profile_name(), "a", "dirty {dirty}");
                assert_eq!(
                    next.render.as_ref().and_then(placement),
                    Some(SurroundPlacement::Back)
                );
                assert_eq!(restored, dirty, "unsaved only when it was");
                let (_, restored_again) = Config::load_or_default_with_live(&path);
                assert_eq!(restored_again, dirty, "the overlay consumed earlier");
                assert_eq!(renderer::config::live_overlay_unsaved(&path), dirty);
                // The mark never reaches the persistent file.
                let file = std::fs::read_to_string(&path).unwrap();
                assert!(!file.contains("live_saved"), "{file}");
                renderer::config::clear_live_overlay_cache(&path);
            }
        }

        /// A Save of a running profile the file does not have active writes
        /// the machine's input plumbing into the file's `render` too, where
        /// the next start, a reload and a switch read it: a later switch to
        /// the saved profile keeps it.
        #[test]
        fn the_save_writes_the_machines_plumbing_where_a_start_reads_it() {
            use renderer::config::{InputModeConfig, LiveInputConfig};
            /// A host that owns the input mode and the live input, as the
            /// command line's does.
            struct InputHost;
            impl crate::HostControlHandler for InputHost {
                fn handle(
                    &self,
                    _: &str,
                    _: &rosc::OscMessage,
                ) -> Option<crate::osc::ControlEffects> {
                    None
                }
                fn extend_snapshot(&self) -> Vec<rosc::OscPacket> {
                    Vec::new()
                }
                fn amend_saved_config(&self, render: &mut RenderConfig) {
                    render.input_mode = Some(InputModeConfig::Bridge);
                    render.live_input = Some(LiveInputConfig {
                        node: Some("host-node".into()),
                        ..Default::default()
                    });
                }
            }
            let node =
                |render: &RenderConfig| render.live_input.as_ref().and_then(|l| l.node.clone());
            // A host without input fields of its own (the embedded one)
            // leaves the machine's input mode and live input as they are.
            let (_dir, path) = two_profile_file("save-plumbing-hostless", "b", true);
            let mut file = Config::load(&path).unwrap();
            let b = file.render.as_mut().unwrap();
            b.input_mode = Some(InputModeConfig::Pipewire);
            b.live_input = Some(LiveInputConfig {
                node: Some("machine-node".into()),
                channels: Some(8),
                ..Default::default()
            });
            // A's stored copy of settings no host writes, stale.
            file.profiles.get_mut("a").unwrap().live_input = Some(LiveInputConfig {
                channels: Some(2),
                ..Default::default()
            });
            file.save_without_backup(&path).unwrap();
            let channels =
                |render: &RenderConfig| render.live_input.as_ref().and_then(|l| l.channels);
            save_live_config(&running(&path, "a"), None).expect("save");
            let b = Config::load(&path).unwrap().render.unwrap();
            assert_eq!(b.input_mode, Some(InputModeConfig::Pipewire));
            assert_eq!(node(&b).as_deref(), Some("machine-node"));
            // One that has them writes them where a start reads them.
            save_live_config(&running(&path, "a"), Some(&InputHost)).expect("save");
            let b = Config::load(&path).unwrap().render.unwrap();
            assert_eq!(b.input_mode, Some(InputModeConfig::Bridge));
            assert_eq!(node(&b).as_deref(), Some("host-node"));
            assert_eq!(channels(&b), Some(8), "the machine's, no host writes it");

            let (_dir, path) = two_profile_file("save-plumbing", "b", true);
            let control = running(&path, "a");
            control.set_input_path(Some("new.pipe".into()));
            control.set_bridge_paths(vec!["new-bridge".into()]);

            save_live_config(&control, None).expect("save");

            let mut after = Config::load(&path).unwrap();
            assert_eq!(after.active_profile_name(), "b");
            let b = after.render.clone().unwrap();
            assert_eq!(b.input_pipe.as_deref(), Some(Path::new("new.pipe")));
            assert_eq!(b.bridges(), [PathBuf::from("new-bridge")]);
            assert_eq!(own_key(&b).as_deref(), Some("of_b"), "b's own content");
            assert_eq!(placement(&b), None, "b's own content");
            assert_eq!(
                after.profiles.get("b").and_then(|m| m.input_pipe.clone()),
                Some(PathBuf::from("new.pipe")),
                "the mirror follows"
            );
            after.switch_profile("a").unwrap();
            let a = after.render.unwrap();
            assert_eq!(a.input_pipe.as_deref(), Some(Path::new("new.pipe")));
            assert_eq!(placement(&a), Some(SurroundPlacement::Back));
        }

        /// A clean host running a profile the file does not hold (deleted
        /// under it, or the file gone) hands it over unsaved: it exists in
        /// the handoff alone.
        #[test]
        fn a_handoff_of_a_profile_the_file_lacks_is_unsaved() {
            for missing_file in [false, true] {
                let (_dir, path) = two_profile_file(&format!("lacks-{missing_file}"), "b", false);
                if missing_file {
                    std::fs::remove_file(&path).unwrap();
                }
                let control = running(&path, "a");
                control.mark_clean();
                assert!(live_handoff_wanted(&control, &path));
                let sidecar = live_sidecar_path(&path);

                save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");

                let (next, restored) = Config::load_or_default_with_live(&path);
                assert_eq!(next.active_profile_name(), "a");
                assert!(restored, "missing file: {missing_file}");
                renderer::config::clear_live_overlay_cache(&path);
            }
        }

        /// The handoff carries the machine's input mode and live input from
        /// the file's active section, as a switch does, not the running
        /// profile's; the pipe and bridges are the ones the host recorded.
        #[test]
        fn the_handoff_keeps_the_machines_input_plumbing() {
            use renderer::config::{InputModeConfig, LiveInputConfig};
            let (_dir, path) = two_profile_file("plumbing", "b", true);
            let mut file = Config::load(&path).unwrap();
            let b = file.render.as_mut().unwrap();
            b.input_mode = Some(InputModeConfig::Pipewire);
            b.live_input = Some(LiveInputConfig {
                node: Some("machine-node".into()),
                ..Default::default()
            });
            let a = file.profiles.get_mut("a").unwrap();
            a.input_mode = Some(InputModeConfig::Bridge);
            file.save_without_backup(&path).unwrap();
            let control = running(&path, "a");
            control.set_input_path(Some("machine.pipe".into()));
            let sidecar = live_sidecar_path(&path);

            save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");

            let handed = Config::load(&sidecar).unwrap();
            let a = handed.render.as_ref().unwrap();
            assert_eq!(a.input_mode, Some(InputModeConfig::Pipewire));
            assert_eq!(
                a.live_input.as_ref().and_then(|l| l.node.as_deref()),
                Some("machine-node")
            );
            assert_eq!(a.input_pipe.as_deref(), Some(Path::new("machine.pipe")));
            assert_eq!(own_key(a).as_deref(), Some("of_a"));
            renderer::config::discard_live_sidecar(&path);
        }

        /// A file that names its active profile without a `render:` section
        /// keeps that profile's `profiles` entry through a Save and a
        /// handoff of another running profile.
        #[test]
        fn a_render_less_active_profile_keeps_its_entry() {
            let (_dir, path) = two_profile_file("render-less", "b", true);
            let mut file = Config::load(&path).unwrap();
            file.render = None;
            file.save_without_backup(&path).unwrap();
            let before = Config::load(&path).unwrap();
            assert!(
                !std::fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .any(|l| l.starts_with("render:")),
                "no render in the file"
            );
            let b = yaml(before.profiles.get("b").cloned());
            let control = running(&path, "a");
            let sidecar = live_sidecar_path(&path);

            save_live_config_to_path(&control, None, &path, &sidecar).expect("handoff");
            let handed = Config::load(&sidecar).unwrap();
            assert_eq!(handed.active_profile_name(), "a");
            assert_eq!(yaml(handed.profiles.get("b").cloned()), b, "handoff");
            renderer::config::discard_live_sidecar(&path);

            save_live_config(&control, None).expect("save");
            let after = Config::load(&path).unwrap();
            assert_eq!(after.active_profile_name(), "b");
            assert_eq!(
                own_key(after.profile_render("b").expect("b kept")).as_deref(),
                Some("of_b"),
                "save"
            );
            let a = after.profile_render("a").unwrap();
            assert_eq!(placement(a), Some(SurroundPlacement::Back));
        }
    }

    /// mgth/Omniphony#1083, review round 1: a restored handoff read against
    /// the file as it is now, a file removed under a host, and a targeted
    /// write next to another profile's handoff.
    mod handoff_against_the_file {
        use super::*;
        use renderer::config::{
            Config, clear_live_overlay_cache, live_overlay_unsaved, live_sidecar_path,
        };
        use renderer::live_params::ProfilesInfo;

        /// `config.yaml` active on `b`, with `a` beside it, each section
        /// naming itself in its output file, plus a top-level key this build
        /// does not model.
        fn a_beside_b(tag: &str) -> (renderer::test_support::TempDir, PathBuf) {
            let (dir, path) = temp_config_path(&format!("against-file-{tag}"));
            std::fs::write(
                &path,
                "top_level_future: kept\nactive_profile: b\nrender:\n  output_file: of_b\nprofiles:\n  a:\n    output_file: of_a\n",
            )
            .unwrap();
            Config::load(&path).unwrap().save(&path).unwrap();
            let _ = std::fs::remove_file(renderer::config::backup_path(&path));
            (dir, path)
        }

        /// A clean host running `profile` of the file at `path`, which it
        /// loaded.
        fn clean_running(path: &Path, profile: &str) -> Arc<RendererControl> {
            let control = crate::test_support::fixture_control();
            control.set_config_path(path.to_path_buf());
            control.set_config_status(Some(ConfigLoadStatus::Loaded.as_str().into()));
            control.set_profiles_info(ProfilesInfo {
                active: profile.to_string(),
                names: vec!["a".into(), "b".into()],
            });
            control
        }

        fn hand_over(control: &Arc<RendererControl>, path: &Path) {
            save_live_config_to_path(control, None, path, &live_sidecar_path(path))
                .expect("handoff");
        }

        fn edit(path: &Path, change: impl FnOnce(&mut Config)) {
            let mut config = Config::load(path).unwrap();
            change(&mut config);
            config.save(path).unwrap();
        }

        fn output(config: &Config, name: &str) -> Option<String> {
            config
                .profile_render(name)
                .and_then(|r| r.output_file.clone())
        }

        /// A clean handoff carries which profile ran, not a copy of the
        /// file: what the user changed in the file since (another profile
        /// edited, one added) is what the next instance runs and what its
        /// command line's `--save-config` writes back.
        #[test]
        fn a_clean_handoff_runs_the_file_as_it_is_now() {
            let (_dir, path) = a_beside_b("now");
            hand_over(&clean_running(&path, "a"), &path);
            edit(&path, |config| {
                config.profiles.get_mut("b").unwrap().output_file = Some("of_b2".into());
                config.render.as_mut().unwrap().output_file = Some("of_b2".into());
                config.create_profile("c").unwrap();
                config.profiles.get_mut("a").unwrap().output_file = Some("of_a2".into());
            });

            for pass in ["consumed", "cached"] {
                let (config, unsaved) = Config::load_or_default_with_live(&path);
                assert!(!unsaved, "{pass}");
                assert_eq!(config.active_profile_name(), "a", "{pass}");
                assert_eq!(output(&config, "a").as_deref(), Some("of_a2"), "{pass}");
                assert_eq!(output(&config, "b").as_deref(), Some("of_b2"), "{pass}");
                assert!(config.has_profile("c"), "{pass}");
                assert!(config.extra.contains_key("top_level_future"), "{pass}");
                assert!(!live_overlay_unsaved(&path), "{pass}");
            }
            clear_live_overlay_cache(&path);
        }

        /// A clean handoff of a profile the file has lost since (deleted,
        /// or the file gone) is the only copy of it: restored unsaved, at
        /// every read.
        #[test]
        fn a_clean_handoff_of_a_profile_the_file_lost_is_unsaved() {
            for gone in ["profile", "file"] {
                let (_dir, path) = a_beside_b(&format!("lost-{gone}"));
                hand_over(&clean_running(&path, "a"), &path);
                if gone == "profile" {
                    edit(&path, |config| {
                        config.profiles.remove("a");
                    });
                } else {
                    std::fs::remove_file(&path).unwrap();
                }

                for pass in ["consumed", "cached"] {
                    let (config, unsaved) = Config::load_or_default_with_live(&path);
                    assert!(unsaved, "{gone} {pass}");
                    assert_eq!(config.active_profile_name(), "a", "{gone} {pass}");
                    assert_eq!(
                        output(&config, "a").as_deref(),
                        Some("of_a"),
                        "{gone} {pass}"
                    );
                    assert!(live_overlay_unsaved(&path), "{gone} {pass}");
                }
                clear_live_overlay_cache(&path);
            }
        }

        /// A handoff with unsaved state runs that state, over the file as
        /// it is now: what the user changed in the file since (another
        /// profile edited, one added) is kept too.
        #[test]
        fn an_unsaved_handoff_runs_its_state_over_the_file_as_it_is_now() {
            let (_dir, path) = a_beside_b("unsaved-now");
            let control = clean_running(&path, "a");
            control.live.write().options.surround_placement =
                renderer::live_params::SurroundPlacement::Back;
            control.mark_dirty();
            hand_over(&control, &path);
            edit(&path, |config| {
                config.render.as_mut().unwrap().output_file = Some("of_b2".into());
                config.create_profile("c").unwrap();
            });

            for pass in ["consumed", "cached"] {
                let (config, unsaved) = Config::load_or_default_with_live(&path);
                assert!(unsaved, "{pass}");
                assert_eq!(config.active_profile_name(), "a", "{pass}");
                let a = config.render.clone().unwrap();
                assert_eq!(
                    a.options.surround_placement,
                    Some(renderer::live_params::SurroundPlacement::Back),
                    "{pass}: the state handed over"
                );
                assert_eq!(output(&config, "b").as_deref(), Some("of_b2"), "{pass}");
                assert!(config.has_profile("c"), "{pass}");
                assert!(config.extra.contains_key("top_level_future"), "{pass}");
            }
            clear_live_overlay_cache(&path);
        }

        /// Over a file that fails to parse, a handoff is taken as it was
        /// written, a clean one restored clean: that file is refused until
        /// a Reload, which the state need not be relabelled for.
        #[test]
        fn a_clean_handoff_over_a_broken_file_is_taken_as_written() {
            let (_dir, path) = a_beside_b("broken");
            hand_over(&clean_running(&path, "a"), &path);
            std::fs::write(&path, "render: [unclosed\n").unwrap();
            let (config, unsaved) = Config::load_or_default_with_live(&path);
            assert!(!unsaved);
            assert_eq!(config.active_profile_name(), "a");
            assert_eq!(output(&config, "a").as_deref(), Some("of_a"));
            assert!(!config.live_from_parse_error);
            clear_live_overlay_cache(&path);
        }

        /// A clean handoff of a profile the file does not have active runs
        /// that profile's room as a load reads the active section's: given
        /// in metres, its ratios are the ones the metres make.
        #[test]
        fn a_clean_handoff_reads_its_room_in_metres() {
            let (_dir, path) = a_beside_b("metres");
            edit(&path, |config| {
                let a = config.profiles.get_mut("a").unwrap();
                a.room_width_m = Some(4.0);
                a.room_front_m = Some(6.0);
                a.room_ratio = None;
            });
            hand_over(&clean_running(&path, "a"), &path);
            let (config, unsaved) = Config::load_or_default_with_live(&path);
            assert!(!unsaved);
            let a = config.render.unwrap();
            assert_eq!(
                a.room_ratio,
                a.room_ratios_from_meters().map(|room| room.ratio),
                "normalized"
            );
            assert!(a.room_ratio.is_some());
            clear_live_overlay_cache(&path);
        }

        /// A handoff over a file removed since restores the profile it ran
        /// and nothing else of the file it was taken over: that file's other
        /// profiles and top-level keys went with it. From the sidecar and
        /// from the cache alike, clean handoff or not.
        #[test]
        fn a_handoff_over_a_removed_file_restores_its_profile_alone() {
            for dirty in [false, true] {
                let (_dir, path) = a_beside_b(&format!("handoff-removed-{dirty}"));
                let control = clean_running(&path, "a");
                if dirty {
                    control.mark_dirty();
                }
                hand_over(&control, &path);
                std::fs::remove_file(&path).unwrap();
                for read in ["sidecar", "cache"] {
                    let (config, unsaved) = Config::load_or_default_with_live(&path);
                    assert!(unsaved, "{dirty} {read}");
                    assert_eq!(config.profile_names(), ["a"], "{dirty} {read}");
                    assert!(
                        !config.extra.contains_key("top_level_future"),
                        "{dirty} {read}"
                    );
                    assert_eq!(
                        config
                            .render
                            .as_ref()
                            .and_then(|r| r.output_file.as_deref()),
                        Some("of_a"),
                        "{dirty} {read}"
                    );
                    assert!(!config.live_saved, "{dirty} {read}");
                }
                assert!(renderer::config::live_overlay_unsaved(&path), "{dirty}");
                clear_live_overlay_cache(&path);
            }
        }

        /// A file removed under a clean host that ran on it, the implicit
        /// `default` profile included, leaves the state nowhere else: it is
        /// handed over, unsaved. A host that started without a file has
        /// nothing to hand over, until a Save makes one.
        #[test]
        fn a_file_removed_under_a_clean_host_is_handed_over() {
            let (_dir, path) = temp_config_path("removed");
            std::fs::write(&path, "render:\n  output_file: kept\n").unwrap();
            let control = clean_running(&path, "default");
            assert!(!live_handoff_wanted(&control, &path), "the file runs it");

            std::fs::remove_file(&path).unwrap();
            assert!(live_handoff_wanted(&control, &path), "removed under it");
            hand_over(&control, &path);
            let (config, unsaved) = Config::load_or_default_with_live(&path);
            assert!(unsaved);
            assert_eq!(config.active_profile_name(), "default");
            clear_live_overlay_cache(&path);

            let control = clean_running(&path, "default");
            control.set_config_status(Some(ConfigLoadStatus::Missing.as_str().into()));
            assert!(!live_handoff_wanted(&control, &path), "never had one");
            save_live_config(&control, None).expect("save makes the file");
            assert_eq!(
                control.config_status().as_deref(),
                Some(ConfigLoadStatus::Loaded.as_str())
            );
            std::fs::remove_file(&path).unwrap();
            assert!(
                live_handoff_wanted(&control, &path),
                "the saved one removed"
            );

            // A view write that lands nowhere (the file, made by another
            // process, has no section for the running profile) does not.
            std::fs::write(&path, "active_profile: other\nrender:\n  output_file: x\n").unwrap();
            let control = clean_running(&path, "default");
            control.set_config_status(Some(ConfigLoadStatus::Missing.as_str().into()));
            control.set_meter_rate_hz(7.0);
            assert!(!persist_ops(&control, &[PersistOp::METER_RATE]));
            assert_eq!(
                control.config_status().as_deref(),
                Some(ConfigLoadStatus::Missing.as_str()),
                "nothing written"
            );
            std::fs::remove_file(&path).unwrap();

            // A view write that makes the file counts as well.
            let control = clean_running(&path, "default");
            control.set_config_status(Some(ConfigLoadStatus::Missing.as_str().into()));
            control.set_meter_rate_hz(7.0);
            persist_ops(&control, &[PersistOp::METER_RATE]);
            assert!(path.exists());
            assert_eq!(
                control.config_status().as_deref(),
                Some(ConfigLoadStatus::Loaded.as_str()),
                "view write"
            );
        }

        /// A view write that remakes a file removed under a clean host that
        /// ran on it stores its own fields alone: the rest of the running
        /// state is not in that file, so the write does not count as saved
        /// (the caller marks the state unsaved), and the quit hands it over.
        /// A view write that ends nothing is saved as before.
        #[test]
        fn a_view_write_that_remakes_a_removed_file_leaves_the_rest_unsaved() {
            let (_dir, path) = temp_config_path("remade");
            std::fs::write(&path, "render:\n  output_file: kept\n").unwrap();
            let control = clean_running(&path, "default");
            control.set_meter_rate_hz(7.0);
            assert!(
                persist_ops(&control, &[PersistOp::METER_RATE]),
                "ends nothing"
            );

            std::fs::remove_file(&path).unwrap();
            control.set_meter_rate_hz(17.0);
            control.set_diag_rate_hz(3.0);
            assert!(
                !persist_ops(&control, &[PersistOp::DIAG_RATE]),
                "the write left the rest unsaved"
            );
            let remade = Config::load(&path).expect("the write made the file");
            assert_eq!(remade.render.as_ref().and_then(|r| r.meter_rate), None);
            // As the OSC dispatch does with a write that is not saved.
            control.mark_dirty();
            assert!(live_handoff_wanted(&control, &path));
            hand_over(&control, &path);
            let (handed, unsaved) = Config::load_or_default_with_live(&path);
            assert!(unsaved);
            let render = handed.render.unwrap();
            assert_eq!(render.meter_rate, Some(17.0));
            assert_eq!(render.diag_rate, Some(3.0));
            clear_live_overlay_cache(&path);
        }

        /// A targeted write that does not reach the file (one it cannot
        /// write, one that does not load) is not reported as saved: the
        /// dispatch then marks the state unsaved, so the value is handed
        /// over as such, not restored clean from a section that never got it.
        #[cfg(unix)]
        #[test]
        fn a_targeted_write_that_fails_leaves_the_value_unsaved() {
            use std::os::unix::fs::PermissionsExt;
            let (_dir, path) = a_beside_b("unwritable");
            let parent = path.parent().unwrap().to_path_buf();
            let set_mode = |mode: u32| {
                for p in [&path, &parent] {
                    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
                }
            };
            let control = clean_running(&path, "a");
            control.set_meter_rate_hz(11.0);
            assert!(
                persist_ops(&control, &[PersistOp::METER_RATE]),
                "a write that lands"
            );

            set_mode(0o555);
            let probe = parent.join("probe");
            if std::fs::write(&probe, "").is_ok() {
                // Permissions do not bind this user (root): nothing to test.
                let _ = std::fs::remove_file(&probe);
                set_mode(0o755);
                return;
            }
            control.set_meter_rate_hz(17.0);
            let placed = persist_ops(&control, &[PersistOp::METER_RATE]);
            set_mode(0o755);
            assert!(!placed, "a write that failed was reported as saved");
            let on_disk = Config::load(&path).unwrap();
            assert_eq!(
                on_disk.profile_render("a").and_then(|r| r.meter_rate),
                Some(11.0)
            );
            // As the OSC dispatch does with a write that is not saved.
            control.mark_dirty();
            hand_over(&control, &path);
            let (handed, unsaved) = Config::load_or_default_with_live(&path);
            assert!(unsaved, "the value is handed over unsaved");
            assert_eq!(handed.active_profile_name(), "a");
            assert_eq!(handed.render.and_then(|r| r.meter_rate), Some(17.0));
            clear_live_overlay_cache(&path);

            // A file that no longer loads under a host that ran on it (one the
            // user is editing, one it cannot read, one a newer build wrote
            // over it) is left as it is, and the value is unsaved: the Save
            // writes it once the file loads again.
            let good = std::fs::read_to_string(&path).unwrap();
            let broken = "render: [not, a, section\n";
            let newer = format!(
                "schema_version: {}\nrender:\n  output_file: kept\n",
                renderer::config::CONFIG_SCHEMA_VERSION + 1
            );
            for (case, text, mode) in [
                ("malformed", broken, 0o644),
                ("unreadable", good.as_str(), 0o200),
                ("newer", newer.as_str(), 0o644),
            ] {
                std::fs::write(&path, text).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                control.set_meter_rate_hz(23.0);
                let placed = persist_ops(&control, &[PersistOp::METER_RATE]);
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
                assert!(!placed, "{case}: reported as saved");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{case}");
            }
            // So does one a host started on: a newer build's file holds the
            // user's state, which this build runs and does not write over.
            std::fs::write(&path, &newer).unwrap();
            control.set_config_status(Some(ConfigLoadStatus::NewerSchema.as_str().into()));
            control.set_meter_rate_hz(27.0);
            assert!(
                !persist_ops(&control, &[PersistOp::METER_RATE]),
                "newer_schema host"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);

            // A state that is the defaults of a file that failed to parse
            // when it was loaded holds nothing of the user's: the file it
            // still cannot load is left as it is, and so is the state, which
            // no Save writes over.
            std::fs::write(&path, broken).unwrap();
            control.set_config_status(Some(ConfigLoadStatus::ParseError.as_str().into()));
            control.set_meter_rate_hz(29.0);
            assert!(persist_ops(&control, &[PersistOp::METER_RATE]));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        }

        /// A file that names its active profile without a `render:` section
        /// runs, saves and hands over that profile's entry, its own keys
        /// included.
        #[test]
        fn a_render_less_active_profile_is_read_as_its_entry() {
            let (_dir, path) = temp_config_path("render-less");
            let text =
                "active_profile: a\nprofiles:\n  a:\n    output_file: of_a\n    future_key: of_a\n";
            std::fs::write(&path, text).unwrap();
            let loaded = Config::load(&path).unwrap();
            let render = loaded.render.clone().expect("the entry, read as render");
            assert_eq!(render.output_file.as_deref(), Some("of_a"));
            assert!(render.extra.contains_key("future_key"));

            let control = clean_running(&path, "a");
            control.live.write().options.surround_placement =
                renderer::live_params::SurroundPlacement::Back;
            control.mark_dirty();
            hand_over(&control, &path);
            let handed = Config::load(&live_sidecar_path(&path))
                .unwrap()
                .render
                .unwrap();
            assert_eq!(handed.output_file.as_deref(), Some("of_a"), "handoff");
            assert!(handed.extra.contains_key("future_key"), "handoff");
            renderer::config::discard_live_sidecar(&path);

            save_live_config(&control, None).expect("save");
            let saved = Config::load(&path).unwrap();
            let a = saved.profile_render("a").unwrap();
            assert_eq!(a.output_file.as_deref(), Some("of_a"), "save");
            assert!(a.extra.contains_key("future_key"), "save");
        }

        /// A targeted write for one profile leaves another profile's handoff
        /// as it was, its age included: an expired one stays expired.
        #[test]
        fn a_targeted_write_leaves_another_profiles_handoff_alone() {
            let (_dir, path) = a_beside_b("targeted");
            let control = clean_running(&path, "b");
            control.mark_dirty();
            hand_over(&control, &path);
            let sidecar = live_sidecar_path(&path);
            let expired = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
            std::fs::File::options()
                .write(true)
                .open(&sidecar)
                .unwrap()
                .set_modified(expired)
                .unwrap();
            let before = std::fs::read(&sidecar).unwrap();

            // Another profile's write, and one for the expired handoff's own
            // profile alike.
            for profile in ["a", "b"] {
                persist_render_fields_to_path(&path, Some(profile), |render| {
                    render.output_file = Some("written".into());
                });
                assert_eq!(std::fs::read(&sidecar).unwrap(), before, "{profile}");
                assert_eq!(
                    std::fs::metadata(&sidecar).unwrap().modified().unwrap(),
                    expired,
                    "{profile}: the expired handoff was rewritten"
                );
            }
            let (config, unsaved) = Config::load_or_default_with_live(&path);
            assert!(!unsaved, "expired, not restored");
            assert_eq!(config.active_profile_name(), "b");
            clear_live_overlay_cache(&path);
        }
    }
}
