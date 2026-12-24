use anyhow::Result;

use super::room_transform::room_scaled_position;
use super::{
    BackendCapabilities, GainModel, GainScratch, RenderRequest, SizeToSpreadMode, foreign_scratch,
    reduce_size_to_spread,
};
use crate::backend_tuning::{Choices, FloatRange, Switch, backend_tuning, tuning_choice};
use crate::spatial_vbap::{
    ListenerLayerMode, OutOfHullMode, VbapPanner, VbapScratch, adm_to_spherical,
};
use crate::speaker_layout::SpeakerLayout;

backend_tuning! {
    /// VBAP spread tuning, baked into the backend at build time (read from the
    /// generic backend-param bag, a key it lacks being the live value: see
    /// `backend_registry::resolve_vbap_spread_params`). These are *not*
    /// per-request inputs: changing one triggers a topology rebuild, so the
    /// hot-path `compute_gains` reads them from `self` rather than from the request.
    ///
    /// The only genuinely per-event spread input is `RenderRequest::event_size`,
    /// which carries per-object metadata and stays on the request.
    #[derive(Debug, Clone, Copy)]
    pub struct VbapSpreadParams {
        pub spread_min: f32 = 0.0,
            "Spread min", FloatRange::as_stored(0.0, 1.0, 0.01),
            help: "Lower bound of the spread range. A point source (no size, no distance \
                 spread) pans at this value.";
        pub spread_max: f32 = 1.0,
            "Spread max", FloatRange::as_stored(0.0, 1.0, 0.01),
            help: "Upper bound of the spread range, reached by a full-size object or, with \
                 distance spread, at the listener.";
        pub spread_from_distance: bool = false,
            "Spread from distance", Switch,
            requires: "supports_spread_from_distance",
            help: "Derive spread from the object's distance instead of its size: closer \
                 objects spread wider. This is a pure function of position, so it is \
                 baked into the precomputed table.";
        pub spread_distance_range: f32 = 1.0,
            "Distance range", FloatRange::as_stored(0.01, 4.0, 0.01),
            requires: "supports_spread_from_distance",
            help: "Normalised distance at which distance-based spread falls back to zero.";
        pub spread_distance_curve: f32 = 1.0,
            "Distance curve", FloatRange::as_stored(0.1, 8.0, 0.1),
            requires: "supports_spread_from_distance",
            help: "Curve exponent applied to the distance-based spread ramp.";
        pub size_to_spread_mode: SizeToSpreadMode = SizeToSpreadMode::default(),
            "Object-size policy", Choices(&[
                (SizeToSpreadMode::Max, "Max axis"),
                (SizeToSpreadMode::Mean, "Mean of axes"),
                (SizeToSpreadMode::ProjectionPerpendicular, "Perpendicular projection"),
            ]),
            requires: "supports_event_size",
            help: "How a 3-D object-size triplet (w, d, h) is reduced to a scalar spread. \
                 Object-size spread is applied live and is honoured only in realtime \
                 evaluation.";
    }
}

/// The out-of-hull rendering as it is chosen: [`OutOfHullMode`] without the
/// face blend's sharpness, a parameter of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutOfHullChoice {
    VirtualPoles,
    Blend,
    Fade,
}

impl OutOfHullChoice {
    fn as_str(self) -> &'static str {
        match self {
            Self::VirtualPoles => "virtual_poles",
            Self::Blend => "blend",
            Self::Fade => "fade",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "virtual_poles" => Some(Self::VirtualPoles),
            "blend" | "fold" => Some(Self::Blend),
            "fade" | "original" | "legacy" => Some(Self::Fade),
            _ => None,
        }
    }
}

tuning_choice!(OutOfHullChoice, OutOfHullChoice::parse);
tuning_choice!(ListenerLayerMode, ListenerLayerMode::parse);

backend_tuning! {
    /// The parameters that shape the panner's triangulation, baked into it at
    /// build.
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct VbapHullParams {
        pub(crate) out_of_hull_mode: OutOfHullChoice = OutOfHullChoice::VirtualPoles,
            "Out-of-hull mode", Choices(&[
                (OutOfHullChoice::VirtualPoles, "Virtual poles (BS.2127)"),
                (OutOfHullChoice::Blend, "Face blend"),
                (OutOfHullChoice::Fade, "Original (fade out)"),
            ]),
            help: "How directions outside the speaker hull (overhead on layouts without \
                 heights, or below the listener) are rendered. Virtual poles (the \
                 default) follows ITU-R BS.2127: pole energy spreads evenly over the \
                 nearest speaker ring, at full level. Face blend also plays at full \
                 level but keeps the image as localised as the layout allows. Original \
                 is the historical behaviour: level fades with the fold angle, down to \
                 silence at an uncovered pole. A change rebuilds the topology.";
        pub(crate) fold_blend_power: f32 = OutOfHullMode::DEFAULT_BLEND_POWER,
            "Blend sharpness", FloatRange::clamped(1.0, 64.0, 1.0),
            help: "Sharpness of the face blend (score exponent). Higher values snap to the \
                 closest boundary face for a tighter image; lower values blend more speakers \
                 near the poles. Only used in Face blend mode.";
        pub(crate) listener_layer_mode: ListenerLayerMode = ListenerLayerMode::default(),
            "Listener layer", Choices(&[
                (ListenerLayerMode::AsPlaced, "As placed"),
                (ListenerLayerMode::Flatten, "Flattened to ear level"),
                (ListenerLayerMode::Shadow, "Shadows below"),
            ]),
            help: "How the ear-height speakers (L, C, R, surrounds, backs, wides) are \
                 panned when the room puts them off the horizon, L and R beside or \
                 above the screen for instance. As placed pans every speaker where it \
                 stands; with L higher than C, a film's L channel then plays largely \
                 from C and the surround. Flattened pans the ear-height speakers as if \
                 at 0° elevation: each channel plays on its speaker, but content a \
                 little above L already reaches the tops. Shadows below keeps the real \
                 elevations, hangs a virtual speaker under each raised ear-height one \
                 and closes the ear-height ring where the room leaves it open, all \
                 folded back onto the real speakers: each channel plays on its speaker \
                 and the heights blend from where the speakers really are. A change \
                 rebuilds the topology.";
    }
}

impl VbapHullParams {
    /// The out-of-hull rendering the panner is built with.
    pub(crate) fn out_of_hull(&self) -> OutOfHullMode {
        match self.out_of_hull_mode {
            OutOfHullChoice::VirtualPoles => OutOfHullMode::VirtualPoles,
            OutOfHullChoice::Blend => OutOfHullMode::Blend {
                power: self.fold_blend_power,
            },
            OutOfHullChoice::Fade => OutOfHullMode::Fade,
        }
    }
}

pub struct VbapBackend {
    panner: VbapPanner,
    spread: VbapSpreadParams,
}

impl VbapBackend {
    pub fn new(panner: VbapPanner, spread: VbapSpreadParams) -> Self {
        Self { panner, spread }
    }

    pub fn speaker_count(&self) -> usize {
        self.panner.num_speakers()
    }

    /// The panner, for a model built on this one (the volumetric backend
    /// reads its triangulation).
    pub(crate) fn panner(&self) -> &VbapPanner {
        &self.panner
    }

    /// The spread the request's object pans with, at its room-scaled
    /// position `scaled`: the per-event size through the baked policy, or
    /// the distance ramp.
    pub(crate) fn effective_spread(&self, req: &RenderRequest, scaled: [f32; 3]) -> f32 {
        // Per-event 3-D size → scalar policy. `[0; 3]` yields 0, preserving the
        // legacy behaviour for streams that don't carry size metadata.
        // `event_size` is the only per-request spread input; the policy and the
        // output range are baked tuning (see `VbapSpreadParams`).
        let intrinsic =
            reduce_size_to_spread(req.event_size, scaled, self.spread.size_to_spread_mode);

        if self.spread.spread_from_distance {
            let (_, _, dist) = adm_to_spherical(scaled[0], scaled[1], scaled[2]);
            let t = (1.0 - dist / self.spread.spread_distance_range)
                .clamp(0.0, 1.0)
                .powf(self.spread.spread_distance_curve);
            (self.spread.spread_min + t * (self.spread.spread_max - self.spread.spread_min))
                .clamp(0.0, 1.0)
        } else {
            // `[spread_min, spread_max]` is now used as the output range that
            // bounds the per-event intrinsic. This also fixes the latent bug
            // where `spread_max` was ignored when `spread_from_distance` was
            // off: an `event_size = [0;3]` still yields `spread_min` (legacy
            // compatibility), while `intrinsic = 1.0` reaches `spread_max`.
            (self.spread.spread_min + intrinsic * (self.spread.spread_max - self.spread.spread_min))
                .clamp(0.0, 1.0)
        }
    }

    /// The working memory of one caller: the panner's, sized for the layout
    /// (virtual speakers included), so that panning allocates nothing.
    pub fn new_scratch(&self) -> GainScratch {
        GainScratch::new(self.panner.new_scratch())
    }

    pub fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]) {
        let Some(scratch) = scratch.state::<VbapScratch>() else {
            return foreign_scratch(out);
        };
        self.compute_gains_on(req, scratch, out)
    }

    /// [`Self::compute_gains`] on the panner's own scratch, for a model built
    /// on this one that keeps it inside its own.
    pub(crate) fn compute_gains_on(
        &self,
        req: &RenderRequest,
        scratch: &mut VbapScratch,
        out: &mut [f32],
    ) {
        let scaled = room_scaled_position(
            req.adm_position.map(|v| v as f32),
            req.room_ratio,
            req.room_ratio_rear,
            req.room_ratio_lower,
            req.room_ratio_center_blend,
        );
        let effective_spread = self.effective_spread(req, scaled);

        // Distance diffuse blending is applied by the shared DistanceDiffuseModel
        // decorator; VBAP returns pure panning gains.
        self.panner.gains_cartesian_into(
            scaled[0],
            scaled[1],
            scaled[2],
            effective_spread,
            scratch,
            out,
        );
    }

    pub fn save_to_file(
        &self,
        path: &std::path::Path,
        speaker_layout: &SpeakerLayout,
    ) -> Result<()> {
        let _ = (path, speaker_layout);
        // The VBAP backend holds no precomputed table to serialize (the panner is
        // geometry-only). Precomputed tables are exported from the evaluation
        // layer (`render_backend::evaluation_artifact`), not from the backend.
        anyhow::bail!(
            "VBAP backend is geometry-only; export the precomputed table via the evaluator"
        )
    }
}

impl GainModel for VbapBackend {
    fn backend_id(&self) -> &'static str {
        "vbap"
    }

    fn backend_label(&self) -> &'static str {
        "VBAP"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            supports_realtime: true,
            supports_precomputed_polar: true,
            supports_precomputed_cartesian: true,
            supports_position_interpolation: true,
            supports_distance_model: true,
            supports_spread: true,
            supports_spread_from_distance: true,
            supports_event_size: true,
            supports_distance_diffuse: true,
            supports_table_export: true,
        }
    }

    fn speaker_count(&self) -> usize {
        VbapBackend::speaker_count(self)
    }

    fn new_scratch(&self) -> GainScratch {
        VbapBackend::new_scratch(self)
    }

    fn compute_gains(&self, req: &RenderRequest, scratch: &mut GainScratch, out: &mut [f32]) {
        VbapBackend::compute_gains(self, req, scratch, out)
    }

    fn save_to_file(&self, path: &std::path::Path, speaker_layout: &SpeakerLayout) -> Result<()> {
        VbapBackend::save_to_file(self, path, speaker_layout)
    }
}
