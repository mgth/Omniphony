//! The rendering config a gain table file carries, for a renderer told to run
//! on it (`render.vbap_table_config`), and what that renderer keeps of its own
//! config (`docs/persistence-policy.md`).
//!
//! What is carried is a list, of the keys that say how the room is rendered. A
//! key off the list is neither written into a file nor taken from one: a file
//! can be handed to someone else, and cannot open a port or name a path.

use super::Difference;
use crate::backend_registry::BackendRegistry;
use crate::config::RenderConfig;
use crate::evaluation_grid::EvaluationGrid;
use crate::live_params::{LiveEvaluationMode, RoomRatios, evaluation_build_config_from_live};
use crate::options::{DeclaredOptionsConfig, construction_live_params};
use crate::render_backend::{EvaluationBuildConfig, MAX_EVALUATION_TABLE_BYTES};
use crate::speaker_layout::SpeakerLayout;
use anyhow::{Context, Result, bail, ensure};
use bridge_api::{RVbapCartesianDefaults, RVbapTableMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_yaml_ng::Mapping;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Keys that only mean something together: they come from the file, or are the
/// device's own, as one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Layout,
    Room,
    Crossover,
    Distance,
    Backend,
    Grid,
}

macro_rules! classify {
    (
        carried { $($group:ident { $($field:ident)* ; $($option:ident)* })* }
        own { $($own_field:ident)* ; $($own_option:ident)* }
    ) => {
        impl Group {
            pub const ALL: &'static [Self] = &[$(Self::$group),*];

            fn keys(self) -> &'static [&'static str] {
                match self {
                    $(Self::$group => &[
                        $(stringify!($field),)*
                        $(stringify!($option),)*
                    ],)*
                }
            }

            /// Give `to` the keys of this group as `from` has them, the absent
            /// ones absent.
            fn copy(self, from: &RenderConfig, to: &mut RenderConfig) {
                match self {
                    $(Self::$group => {
                        $(to.$field = from.$field.clone();)*
                        $(to.options.$option = from.options.$option.clone();)*
                    })*
                }
            }

            fn same(self, a: &RenderConfig, b: &RenderConfig) -> bool {
                match self {
                    $(Self::$group => {
                        true
                            $(&& a.$field == b.$field)*
                            $(&& a.options.$option == b.options.$option)*
                    })*
                }
            }
        }

        /// A new key does not compile until it is listed: carried by a file if
        /// it says how the room is rendered, the device's own otherwise.
        #[allow(dead_code)]
        fn every_key_is_classified(render: RenderConfig) {
            let RenderConfig {
                $($($field: _,)*)*
                $($own_field: _,)*
                options: DeclaredOptionsConfig {
                    $($($option: _,)*)*
                    $($own_option: _,)*
                },
                extra: _,
            } = render;
        }
    };
}

classify! {
    carried {
        // `speaker_layout`, a path, is only here to give way to the layout of
        // the file: see `CARRIED_AS_ABSENT`.
        Layout { current_layout speaker_layout ; }
        Room {
            room_width_m room_front_m room_rear_m room_height_m room_lower_m room_scale_m
            room_ratio room_ratio_rear room_ratio_lower room_ratio_center_blend ;
        }
        Crossover { ; crossover_type crossover_fir_transition_ratio }
        Distance {
            vbap_distance_model distance_model_metric distance_diffuse distance_diffuse_threshold
            distance_diffuse_curve distance_diffuse_metric distance_diffuse_mirror_axes ;
        }
        Backend {
            render_backend backend_params hybrid_external_backend hybrid_internal_backend
            hybrid_curve hybrid_curve_smoothing hybrid_metric
            // From before `backend_params`: a save writes them there.
            spread_from_distance spread_distance_range spread_distance_curve vbap_spread_min
            vbap_spread_max size_to_spread_mode barycenter_localize
            experimental_distance_distance_floor experimental_distance_min_active_speakers
            experimental_distance_max_active_speakers experimental_distance_position_error_floor
            experimental_distance_position_error_nearest_scale
            experimental_distance_position_error_span_scale ;
        }
        Grid {
            evaluation_grid render_evaluation_mode render_evaluation_position_interpolation
            evaluation_cartesian_x_size evaluation_cartesian_y_size evaluation_cartesian_z_size
            evaluation_cartesian_z_neg_size evaluation_object_size_intervals vbap_allow_negative_z
            vbap_azimuth_resolution vbap_elevation_resolution vbap_distance_res vbap_distance_max ;
        }
    }
    own {
        // Input, output, clocks and the machine.
        input_mode input_pipe live_input output_backend output_file output_file_format
        presentation bridge_path bridge_paths continuous output_device latency_target
        output_sample_rate loop_bandwidth_hz realign_threshold_ms source_clock
        enable_adaptive_resampling adaptive_resampling_enable_far_mode
        adaptive_resampling_force_silence_in_far_mode
        adaptive_resampling_hard_recover_high_in_far_mode
        adaptive_resampling_hard_recover_low_in_far_mode
        adaptive_resampling_far_mode_return_fade_in_ms adaptive_resampling_kp_near
        adaptive_resampling_ki adaptive_resampling_integral_discharge_ratio
        adaptive_resampling_max_adjust adaptive_resampling_update_interval_callbacks
        adaptive_resampling_high_recover_entry_margin_ms
        adaptive_resampling_low_recover_settle_stable_ms
        adaptive_resampling_low_recover_entry_margin_ms
        adaptive_resampling_low_recover_exit_margin_ms
        adaptive_resampling_low_recover_settle_margin_ms
        adaptive_resampling_low_recover_refill_delta_alpha
        adaptive_resampling_control_smoothing_cutoff_hz
        adaptive_resampling_control_smoothing_order adaptive_resampling_use_pre_bridge_clock
        adaptive_resampling_use_output_pacing adaptive_resampling_disable_backpressure
        // The network.
        osc osc_metering osc_rx_port osc_host osc_bind osc_port remote_control_port
        remote_control_bind meter_rate diag_rate
        // The file itself.
        vbap_table vbap_table_config vbap_table_config_changes table_read_ahead file_config
        // What is played and how loud, not how the room is rendered.
        master_gain bed_conform channel_render_mode object_generator_params generator_params
        phantom_enabled phantom_params phantom_extract_params virtual_bed placement
        // Headphones, with paths of their own.
        binaural
        // Read by nothing that renders.
        enable_vbap vbap_spread ;
        surround_placement synthetic_objects_enabled decode_thread output_channel_mapping
        object_generator_id phantom_extract_mode auto_gain auto_gain_ceiling_db use_loudness
        assume_dialogue_level assumed_dialogue_level_db
        ramp_mode sample_ramp_stride object_curves drc_mode drc_weight output_correction
        dialogue_gain_db
        binaural_lfe_gain_db
    }
}

/// The key of a carried group that no file holds.
const CARRIED_AS_ABSENT: &str = "speaker_layout";

impl Group {
    /// Its name in [`FileConfigChanges::groups`].
    pub fn name(self) -> &'static str {
        match self {
            Self::Layout => "layout",
            Self::Room => "room",
            Self::Crossover => "crossover",
            Self::Distance => "distance",
            Self::Backend => "backend",
            Self::Grid => "grid",
        }
    }

    /// [`Self::same`], a backend parameter that is absent being its default,
    /// and the correction filters, which are the device's, apart.
    fn alike(self, a: &RenderConfig, b: &RenderConfig) -> bool {
        if !matches!(self, Self::Backend | Self::Layout) {
            return self.same(a, b);
        }
        let [mut one, mut other] = [Box::<RenderConfig>::default(), Default::default()];
        for (from, to) in [(a, &mut one), (b, &mut other)] {
            self.copy(from, to);
            drop_default_params(to);
            drop_filters(to);
        }
        self.same(&one, &other)
    }
}

/// The section of a file for `render`, a config as a Save writes it.
pub(super) fn to_value(render: &RenderConfig) -> Result<Value> {
    let mut carried = Box::<RenderConfig>::default();
    for group in Group::ALL {
        group.copy(render, &mut carried);
    }
    carried.speaker_layout = None;
    ensure!(carried.current_layout.is_some(), "the config has no layout");
    drop_filters(&mut carried);
    keep_declared_params(&mut carried);
    let section = serde_json::to_value(&*carried)?;
    // As a renderer that is to run on it reads it.
    from_value(&section)?;
    Ok(section)
}

/// Read a section back: the config it makes, and the keys that no file may
/// give, which are left out. Its values are no more trusted than those of a
/// `config.yaml`: they have the same types here, and the same bounds where the
/// renderer reads them.
fn from_value(section: &Value) -> Result<(Box<RenderConfig>, Vec<String>)> {
    let section = section
        .as_object()
        .context("its config is not a list of settings")?;
    let carried = |key: &str| {
        key != CARRIED_AS_ABSENT && Group::ALL.iter().any(|group| group.keys().contains(&key))
    };
    let (kept, ignored): (serde_json::Map<_, _>, serde_json::Map<_, _>) = section
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .partition(|(key, _)| carried(key));
    let mut render: Box<RenderConfig> =
        serde_json::from_value(Value::Object(kept)).context("its config cannot be read")?;
    // Where a value this build has no name for was put aside.
    if let Some((key, _)) = render.extra.iter().next() {
        bail!("its config has a {key:?} this build does not know");
    }
    render
        .current_layout
        .as_ref()
        .context("its config has no speaker layout")?
        .validate()?;
    let builtin = BackendRegistry::builtin();
    for backend in [
        &render.render_backend,
        &render.hybrid_external_backend,
        &render.hybrid_internal_backend,
    ]
    .into_iter()
    .flatten()
    {
        ensure!(
            builtin.get(backend).is_some(),
            "its config asks for a '{}' backend, which is not one of the renderer's own",
            super::shown(backend)
        );
    }
    check_size(&render)?;
    keep_declared_params(&mut render);
    Ok((render, ignored.into_iter().map(|(key, _)| key).collect()))
}

/// A correction filter is a file of the device, for the speaker it has there.
fn drop_filters(render: &mut RenderConfig) {
    for speaker in render
        .current_layout
        .iter_mut()
        .flat_map(|l| &mut l.speakers)
    {
        speaker.correction_filter = None;
    }
}

/// Only the parameters the renderer's own backends declare: those of a script
/// name files.
fn keep_declared_params(render: &mut RenderConfig) {
    let listings = BackendRegistry::builtin().listings();
    render.backend_params.retain(|id, params| {
        let listing = listings.iter().find(|listing| listing.id == id);
        params.retain(|key, value| {
            listing
                .and_then(|listing| listing.spec(key))
                .is_some_and(|spec| spec.coerce(value).is_some())
        });
        !params.is_empty()
    });
}

/// Which gain table file to use, and whether to run on its config: the two
/// keys of a section, or the flags that go over them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TableKeys {
    pub table: Option<PathBuf>,
    pub config: Option<bool>,
}

impl TableKeys {
    /// Put the keys that are given over those of `render`.
    pub fn put_over(&self, render: &mut RenderConfig) {
        if self.table.is_some() {
            render.vbap_table = self.table.clone();
        }
        if self.config.is_some() {
            render.vbap_table_config = self.config;
        }
    }
}

/// `render.vbap_table_config_changes`: the settings changed on a device that
/// runs on the config of a gain table file. They are kept apart from the
/// section's own keys, which are what the device runs on without the file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileConfigChanges {
    /// The config they were made to ([`config_id`]): they say nothing of
    /// another one.
    #[serde(default)]
    pub config: String,
    /// The groups changed ([`Group::name`]).
    #[serde(default)]
    pub groups: Vec<String>,
    /// Their keys, all of them.
    #[serde(default)]
    pub settings: Box<RenderConfig>,
    #[serde(flatten, default, skip_serializing_if = "Mapping::is_empty")]
    pub extra: Mapping,
}

impl FileConfigChanges {
    /// The groups to take from here, for the config called `id`.
    fn groups_for(&self, id: &str) -> Vec<Group> {
        // A value this build has no name for: of a newer one, which wrote it.
        if self.config != id || !self.settings.extra.is_empty() {
            return Vec::new();
        }
        Group::ALL
            .iter()
            .copied()
            .filter(|group| self.groups.iter().any(|name| name == group.name()))
            .filter(|group| *group != Group::Layout || self.settings.current_layout.is_some())
            .collect()
    }
}

/// What a config is called by the changes made to it: a checksum, to tell one
/// file's from another's.
fn config_id(section: &Value) -> String {
    format!("{:08x}", super::crc(section.to_string().as_bytes()))
}

/// Most speakers in the layout of a file, far above any room: the panners'
/// cost grows much faster than their number.
const MAX_SPEAKERS: usize = 256;

/// Refuse a config whose tables, those of all its crossover bands together, are
/// over the budget of one build, before a renderer is built on it: a player then
/// still has its own to go on with.
///
/// The grid is read by what a renderer is built with
/// ([`construction_live_params`]), so a key the section leaves out counts as
/// what the build puts there.
fn check_size(render: &RenderConfig) -> Result<()> {
    let layout = render.current_layout.as_ref();
    let layout = layout.context("its config has no speaker layout")?;
    let speakers = layout.speakers.len();
    ensure!(
        speakers <= MAX_SPEAKERS,
        "its config has {speakers} speakers, over the {MAX_SPEAKERS} a file may have"
    );
    let bands: Vec<usize> = crate::crossover::compute_bands(layout)
        .iter()
        .map(|band| band.speaker_indices.len())
        .collect();
    // The bridge says which grid where the section does not.
    for preferred in [RVbapTableMode::Cartesian, RVbapTableMode::Polar] {
        let hint = EvaluationGrid::from_hint(RVbapCartesianDefaults::BALANCED, preferred);
        let live = construction_live_params(layout, render, hint);
        let config = evaluation_build_config_from_live(
            &live,
            RoomRatios::of_live(&live),
            live.evaluation.allow_negative_z,
        );
        let (grid, cells) = match live.evaluation.mode {
            LiveEvaluationMode::Realtime => continue,
            LiveEvaluationMode::PrecomputedPolar => ("polar", config.polar.cells()),
            LiveEvaluationMode::PrecomputedCartesian | LiveEvaluationMode::Auto => {
                ("cartesian", config.cartesian.cells())
            }
        };
        let gains = gains_per_cell(&bands, speakers, size_steps(render, &config));
        let bytes = cells
            .into_iter()
            .chain([gains, size_of::<f32>()])
            .try_fold(1usize, usize::checked_mul);
        ensure!(
            bytes.is_some_and(|bytes| bytes <= MAX_EVALUATION_TABLE_BYTES),
            "its config is over the {} MiB budget of gain tables: the {grid} grid {cells:?} with \
             {gains} gains in each cell, for {speakers} speakers in {} band(s)",
            MAX_EVALUATION_TABLE_BYTES >> 20,
            bands.len()
        );
    }
    Ok(())
}

/// Tables per band that has a panner: one per object size for the models that
/// honour it, which are VBAP and the one that wraps it.
fn size_steps(render: &RenderConfig, config: &EvaluationBuildConfig) -> usize {
    match render.render_backend.as_deref() {
        None | Some("vbap" | "volumetric") => config.object_size_intervals.saturating_add(1),
        _ => 1,
    }
}

/// The gains a cell of the grid holds over all the tables of a build, each of
/// `bands` given by its number of speakers: those of the bands, each on its own
/// speakers, or those of the table the bands are merged into, which has every
/// speaker in every band and is only made where no band has size steps or is
/// empty.
///
/// A band of one or two speakers is panned without triangulation, by a model
/// that has no object size.
fn gains_per_cell(bands: &[usize], speakers: usize, size_steps: usize) -> usize {
    let steps = |&band: &usize| if band < 3 { 1 } else { size_steps };
    let own = bands.iter().fold(0usize, |sum, band| {
        sum.saturating_add(band.saturating_mul(steps(band)))
    });
    let merged = bands.iter().all(|band| *band > 0 && steps(band) == 1);
    own.max(if merged { bands.len() * speakers } else { 0 })
}

/// Drop the parameters that are at the default their backend declares.
fn drop_default_params(render: &mut RenderConfig) {
    let listings = BackendRegistry::builtin().listings();
    render.backend_params.retain(|id, params| {
        let listing = listings.iter().find(|listing| listing.id == id);
        params.retain(|key, value| {
            let spec = listing.and_then(|listing| listing.spec(key));
            !spec.is_some_and(|spec| spec.coerce(value) == spec.coerce(&spec.default))
        });
        !params.is_empty()
    });
}

/// The config of a file a renderer runs on, and what of it is the device's.
#[derive(Debug)]
pub struct FileConfig {
    path: PathBuf,
    id: String,
    /// What the file asks for, with what a file leaves to the device (the
    /// correction filters, the parameters of other backends).
    wanted: Box<RenderConfig>,
    /// The groups changed on the device, and saved.
    own: Vec<Group>,
    /// The section as it was loaded, a handed-over one included.
    device: Box<RenderConfig>,
    /// What the renderer runs on: the two together.
    taken: Box<RenderConfig>,
    /// What there is to say of the start.
    notes: Vec<String>,
    /// What the command line asked for over it.
    flags: TableKeys,
    /// The live state as a Save would have written it when the renderer had
    /// just started.
    baseline: OnceLock<Box<RenderConfig>>,
    /// The layout that plays is the file's, or the one changed over it, and not
    /// one the host was given.
    plays_its_layout: OnceLock<bool>,
}

impl FileConfig {
    /// The file, as an absolute path where there is one.
    pub fn path(&self) -> PathBuf {
        std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone())
    }

    /// The flags of the command line that led to this file.
    pub fn flags(&self) -> &TableKeys {
        &self.flags
    }

    /// Put the `section` of the file at `path`, and what was changed over it on
    /// this device, over `render`, the section as it was loaded.
    pub(super) fn over(
        section: &Value,
        path: &Path,
        render: &mut RenderConfig,
        flags: &TableKeys,
    ) -> Result<Self> {
        let (mut wanted, ignored) = from_value(section)?;
        let mut notes = Vec::new();
        if !ignored.is_empty() {
            let names: Vec<String> = ignored.iter().map(|key| super::shown(key)).collect();
            notes.push(format!(
                "ignored in it, which may not set them: {}",
                names.join(", ")
            ));
        }
        lend_device_parts(render, &mut wanted);
        let id = config_id(section);
        let device = Box::new(render.clone());
        let mut own = Vec::new();
        if let Some(changes) = &device.vbap_table_config_changes {
            own = changes.groups_for(&id);
            if own.is_empty() {
                notes.push(
                    "`vbap_table_config_changes` is not used, it was made to another config"
                        .to_string(),
                );
            }
        }
        for group in Group::ALL.iter().filter(|group| !own.contains(group)) {
            group.copy(&wanted, render);
        }
        let replaced = differences(&values(&device), &values(render));
        notes.extend(replaced.iter().map(Difference::to_string));
        if let Some(changes) = &device.vbap_table_config_changes {
            let mut changed = changes.settings.clone();
            lend_filters(device.current_layout.as_ref(), &mut changed);
            for group in &own {
                group.copy(&changed, render);
            }
        }
        if !own.is_empty() {
            let names: Vec<&str> = own.iter().map(|group| group.name()).collect();
            notes.push(format!(
                "changed on this device since, and kept: {}",
                names.join(", ")
            ));
        }
        // As a load does it, for the room just put there.
        render.normalize_room_meters();
        let config = Self {
            path: path.to_path_buf(),
            id,
            wanted,
            own,
            device,
            taken: Box::new(render.clone()),
            notes,
            flags: flags.clone(),
            baseline: OnceLock::new(),
            plays_its_layout: OnceLock::new(),
        };
        Ok(config)
    }

    /// What there is to say of the start: the settings replaced, and those that
    /// were not.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Record what a Save would write now, right after the start, and whether
    /// the host has a layout of its own, which then plays.
    pub fn set_baseline(&self, now: Box<RenderConfig>, host_layout: bool) {
        let _ = self.plays_its_layout.set(!host_layout);
        let _ = self.baseline.set(now);
    }

    /// The section this renderer loaded, without what it took from the file.
    pub fn section(&self) -> &RenderConfig {
        &self.device
    }

    /// Whether a renderer that leaves the file still has its layout playing.
    pub fn plays_its_layout(&self) -> bool {
        self.plays_its_layout.get().is_some_and(|plays| *plays)
    }

    /// Give `render`, a section the config file does not have, what this
    /// renderer loaded as its own.
    pub fn restore(&self, render: &mut RenderConfig) {
        for group in Group::ALL {
            group.copy(&self.device, render);
        }
        render.vbap_table = self.device.vbap_table.clone();
        render.vbap_table_config = self.device.vbap_table_config;
        render.vbap_table_config_changes = self.device.vbap_table_config_changes.clone();
    }

    /// `render` is about to be saved with the live state written over `own`, the
    /// section it is saved in; `now` is that live state alone. Give it back the
    /// carried keys of that section, and put what was changed since the start
    /// beside them.
    ///
    /// `as_heard`: for a profile made from what is heard. What the flags of the
    /// command line gave counts as changed then, though a Save leaves it out,
    /// and the profile names the file whatever asked for it.
    pub fn keep_own(
        &self,
        render: &mut RenderConfig,
        now: &RenderConfig,
        own: &RenderConfig,
        as_heard: bool,
    ) {
        // Where no bridge settled the grid the store leaves its size out
        // (`RendererControl::keep_grid_as_loaded`): it is the one loaded.
        let whole = |section: &RenderConfig| {
            let mut section = Box::new(section.clone());
            if section.evaluation_grid.is_none() {
                complete_grid(&mut section, &self.taken);
            }
            section
        };
        let now = whole(now);
        let baseline = self.baseline.get().map(|baseline| whole(baseline));
        for group in Group::ALL {
            group.copy(own, render);
        }
        let homeless = self.store_filters(render, &now, baseline.as_deref());
        let baseline = baseline.filter(|_| !as_heard);
        let mut settings = Box::<RenderConfig>::default();
        let mut groups = Vec::new();
        for group in Group::ALL.iter().copied() {
            let as_started = baseline
                .as_ref()
                .is_some_and(|baseline| group.alike(&now, baseline));
            // What was saved before stays as it was: what plays in its place is
            // the command line's, or a layout the host was given.
            let kept = self
                .device
                .vbap_table_config_changes
                .as_ref()
                .filter(|_| as_started && self.own.contains(&group));
            let filter = group == Group::Layout && homeless;
            let changed = !as_started && !group.alike(&now, &self.wanted);
            let from = match kept {
                Some(changes) if !filter => &changes.settings,
                _ if changed || filter => &now,
                _ => continue,
            };
            group.copy(from, &mut settings);
            groups.push(group.name().to_string());
        }
        // A load derives the ratios from a room in metres: they are not what
        // the section holds.
        for render in [&mut *render, &mut *settings] {
            if render.room_width_m.is_some_and(f32::is_finite) {
                render.room_ratio = None;
                render.room_ratio_rear = None;
                render.room_ratio_lower = None;
            }
        }
        if as_heard {
            render.vbap_table = Some(self.path());
            render.vbap_table_config = Some(true);
        }
        let changes = &mut render.vbap_table_config_changes;
        if !groups.is_empty() {
            *changes = Some(FileConfigChanges {
                config: self.id.clone(),
                groups,
                settings,
                extra: Mapping::new(),
            });
        } else if changes
            .as_ref()
            .is_some_and(|changes| !changes.groups_for(&self.id).is_empty())
        {
            *changes = None;
        }
    }

    /// Give the device's own layout in `render` the correction filters changed
    /// since the start, whatever the file. Returns whether one has no speaker of
    /// its name there: it goes with the changed layout then.
    fn store_filters(
        &self,
        render: &mut RenderConfig,
        now: &RenderConfig,
        baseline: Option<&RenderConfig>,
    ) -> bool {
        let baseline = baseline.map(filters).unwrap_or_default();
        let lent = filters(&self.wanted);
        let mut homeless = false;
        for (name, filter) in filters(now) {
            let own = render
                .current_layout
                .iter_mut()
                .flat_map(|layout| &mut layout.speakers)
                .find(|speaker| speaker.name == name);
            match own {
                Some(own) if baseline.get(name) != Some(&filter) => {
                    own.correction_filter = filter.map(str::to_string);
                }
                Some(_) => {}
                None => homeless |= filter != lent.get(name).copied().flatten(),
            }
        }
        homeless
    }
}

/// The correction filter of every speaker, by name.
fn filters(render: &RenderConfig) -> BTreeMap<&str, Option<&str>> {
    render
        .current_layout
        .iter()
        .flat_map(|layout| &layout.speakers)
        .map(|speaker| (speaker.name.as_str(), speaker.correction_filter.as_deref()))
        .collect()
}

/// Give the speakers of `to` the correction filters they have in the device's
/// `layout`, where it has them.
fn lend_filters(layout: Option<&SpeakerLayout>, to: &mut RenderConfig) {
    for speaker in to.current_layout.iter_mut().flat_map(|l| &mut l.speakers) {
        let own = layout
            .into_iter()
            .flat_map(|layout| &layout.speakers)
            .find(|own| own.name == speaker.name);
        if let Some(own) = own {
            speaker.correction_filter = own.correction_filter.clone();
        }
    }
}

/// Give the grid of `to` the keys it lacks, as `from` has them.
fn complete_grid(to: &mut RenderConfig, from: &RenderConfig) {
    let mut grid = Box::<RenderConfig>::default();
    Group::Grid.copy(from, &mut grid);
    macro_rules! over {
        ($($key:ident)*) => {
            $(if to.$key.is_some() { grid.$key = to.$key; })*
        };
    }
    over!(
        render_evaluation_position_interpolation evaluation_object_size_intervals
        vbap_allow_negative_z vbap_azimuth_resolution vbap_elevation_resolution
        vbap_distance_res vbap_distance_max
    );
    Group::Grid.copy(&grid, to);
}

/// The names of the carried groups on which two sections differ.
pub fn differing_groups(a: &RenderConfig, b: &RenderConfig) -> Vec<&'static str> {
    let groups = Group::ALL.iter().filter(|group| !group.alike(a, b));
    groups.map(|group| group.name()).collect()
}

/// Give `wanted` what a file never holds and its groups have a place for: the
/// correction filters of the device's speakers, by name, and the parameters of
/// the backends that are not the renderer's own.
fn lend_device_parts(device: &RenderConfig, wanted: &mut RenderConfig) {
    let linked = match (&device.current_layout, &device.speaker_layout) {
        (None, Some(link)) => SpeakerLayout::from_file(link)
            .inspect_err(|error| {
                log::warn!("the correction filters of the device's layout are not used: {error:#}")
            })
            .ok(),
        _ => None,
    };
    let device_layout = device.current_layout.as_ref().or(linked.as_ref());
    // Every speaker's: a filter the file names is not opened.
    drop_filters(wanted);
    lend_filters(device_layout, wanted);
    let builtin = BackendRegistry::builtin();
    for (id, params) in &device.backend_params {
        if builtin.get(id).is_none() {
            wanted.backend_params.insert(id.clone(), params.clone());
        }
    }
}

/// The carried keys of `render` and their values, for the log.
fn values(render: &RenderConfig) -> BTreeMap<String, String> {
    let mut carried = Box::<RenderConfig>::default();
    for group in Group::ALL {
        group.copy(render, &mut carried);
    }
    let Ok(Value::Object(keys)) = serde_json::to_value(&*carried) else {
        return BTreeMap::new();
    };
    keys.into_iter()
        .map(|(key, value)| (key, value.to_string()))
        .collect()
}

fn differences(own: &BTreeMap<String, String>, file: &BTreeMap<String, String>) -> Vec<Difference> {
    let keys: std::collections::BTreeSet<&String> = own.keys().chain(file.keys()).collect();
    keys.into_iter()
        .filter(|key| own.get(*key) != file.get(*key))
        .map(|key| Difference {
            name: key.clone(),
            wanted: own.get(key).cloned(),
            stored: file.get(key).cloned(),
        })
        .collect()
}

#[cfg(test)]
mod tests;
