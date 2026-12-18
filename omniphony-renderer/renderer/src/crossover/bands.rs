use crate::speaker_layout::SpeakerLayout;

/// A frequency band with the indices of speakers capable of reproducing it.
#[derive(Debug, Clone)]
pub struct FreqBand {
    /// Lower bound in Hz (0.0 for the sub band).
    pub low_hz: f32,
    /// Upper bound in Hz (`f32::INFINITY` for the top band).
    pub high_hz: f32,
    /// Indices into the full `SpeakerLayout::speakers` vec.
    pub speaker_indices: Vec<usize>,
}

/// Derive crossover bands from the `freq_low` and `freq_high` fields of spatializable speakers.
///
/// Band edges are the union of every speaker cutoff, so each band `[lo, hi)` is either
/// fully inside a speaker's usable range `[freq_low, freq_high)` or fully outside — a
/// band can never straddle a speaker boundary. A speaker is therefore included when the
/// band is *contained* in its range:
/// `freq_low.unwrap_or(0.0) <= lo && hi <= freq_high.unwrap_or(f32::INFINITY)`.
/// (An overlap test would wrongly include a speaker in the band starting exactly at its
/// `freq_high`, e.g. an LFE cut at 80 Hz leaking into the `[80, …)` band.)
///
/// A band with no speaker is a genuine coverage gap (content there is dropped); it is
/// kept in the returned list so the crossover bank still splits at that edge.
///
/// Returns a single all-inclusive band when no speaker defines a finite crossover edge,
/// which preserves the existing single-backend rendering behaviour.
pub fn compute_bands(layout: &SpeakerLayout) -> Vec<FreqBand> {
    compute_bands_with(layout, true)
}

/// [`compute_bands`] for a virtual room heard on headphones, where no speaker has a
/// bass limit: every spatializable speaker reaches down to 0 Hz, whatever its
/// `freq_low` says, so no band below the highest `freq_high` can be a coverage gap
/// (#891). `freq_high` still holds: a subwoofer declared up to 80 Hz stays a
/// low-band speaker, and does not become a full-range source the panner would place
/// mid and high frequencies on. The band above the highest `freq_high` is still a
/// gap when every spatializable speaker declares one, as on the speakers: it is the
/// treble, not the bass.
///
/// The band edges are the speakers' own, `freq_low` included: only who covers each
/// band changes. The crossover bank is then the same filters on the speakers and on
/// the headphones, and its filter memory carries over a switch between them.
pub fn compute_bands_without_bass_limits(layout: &SpeakerLayout) -> Vec<FreqBand> {
    compute_bands_with(layout, false)
}

/// Whether any spatializable speaker of `layout` declares a `freq_low`: the only
/// layouts [`compute_bands_without_bass_limits`] splits otherwise than
/// [`compute_bands`].
pub fn has_bass_limits(layout: &SpeakerLayout) -> bool {
    layout
        .speakers
        .iter()
        .any(|s| s.spatialize && s.freq_low.is_some_and(|hz| hz > 0.0))
}

fn compute_bands_with(layout: &SpeakerLayout, bass_limits: bool) -> Vec<FreqBand> {
    let freq_low = |s: &crate::speaker_layout::Speaker| s.freq_low.filter(|_| bass_limits);
    let mut cutoffs: Vec<f32> = layout
        .speakers
        .iter()
        .filter(|s| s.spatialize)
        .flat_map(|speaker| [speaker.freq_low, speaker.freq_high])
        .flatten()
        .collect();

    cutoffs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    cutoffs.dedup_by(|a, b| (*a - *b).abs() < 0.1);

    if cutoffs.is_empty() {
        let indices = layout
            .speakers
            .iter()
            .enumerate()
            .filter(|(_, s)| s.spatialize)
            .map(|(i, _)| i)
            .collect();
        return vec![FreqBand {
            low_hz: 0.0,
            high_hz: f32::INFINITY,
            speaker_indices: indices,
        }];
    }

    let edges: Vec<f32> = std::iter::once(0.0_f32)
        .chain(cutoffs.iter().copied())
        .chain(std::iter::once(f32::INFINITY))
        .collect();

    edges
        .windows(2)
        .map(|w| {
            let lo = w[0];
            let hi = w[1];
            let speaker_indices = layout
                .speakers
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    if !s.spatialize {
                        return false;
                    }
                    let speaker_lo = freq_low(s).unwrap_or(0.0);
                    let speaker_hi = s.freq_high.unwrap_or(f32::INFINITY);
                    // Contained, not merely overlapping: the band lies entirely
                    // within the speaker's usable range (see fn doc).
                    speaker_lo <= lo && hi <= speaker_hi
                })
                .map(|(i, _)| i)
                .collect();
            FreqBand {
                low_hz: lo,
                high_hz: hi,
                speaker_indices,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{compute_bands, compute_bands_without_bass_limits, has_bass_limits};
    use crate::speaker_layout::{Speaker, SpeakerLayout};

    fn spatial_speaker(name: &str) -> Speaker {
        Speaker::new(name, 0.0, 0.0)
    }

    fn layout(speakers: Vec<Speaker>) -> SpeakerLayout {
        SpeakerLayout {
            radius_m: 1.0,
            speakers,
        }
    }

    #[test]
    fn returns_single_band_without_cutoffs() {
        let bands = compute_bands(&layout(vec![spatial_speaker("full")]));
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0].low_hz, 0.0);
        assert!(bands[0].high_hz.is_infinite());
        assert_eq!(bands[0].speaker_indices, vec![0]);
    }

    #[test]
    fn freq_low_only_keeps_overlap_routing() {
        let bands = compute_bands(&layout(vec![
            spatial_speaker("full"),
            spatial_speaker("mid").with_freq_low(80.0),
        ]));
        assert_eq!(bands.len(), 2);
        assert_eq!(bands[0].speaker_indices, vec![0]);
        assert_eq!(bands[1].speaker_indices, vec![0, 1]);
    }

    #[test]
    fn freq_high_only_limits_upper_bands() {
        let bands = compute_bands(&layout(vec![
            spatial_speaker("top"),
            spatial_speaker("low").with_freq_high(120.0),
            spatial_speaker("super").with_freq_low(150.0),
        ]));
        assert_eq!(bands.len(), 3);
        // [0, 120): top + low. [120, 150): top only — `low` cuts at 120 so it must
        // NOT appear in the band starting at its `freq_high`. [150, inf): top + super.
        assert_eq!(bands[0].speaker_indices, vec![0, 1]);
        assert_eq!(bands[1].speaker_indices, vec![0]);
        assert_eq!(bands[2].speaker_indices, vec![0, 2]);
    }

    /// The documented subwoofer bass-management recipe: an LFE flipped to
    /// `spatialize: true` with `freq_high: N`, while every other spatialized
    /// speaker carries the matching `freq_low: N`, must own the low band
    /// alone and stay out of every band above.
    #[test]
    fn spatialized_lfe_with_freq_high_owns_the_low_band() {
        let bands = compute_bands(&layout(vec![
            spatial_speaker("FL").with_freq_low(120.0),
            spatial_speaker("FR").with_freq_low(120.0),
            spatial_speaker("C").with_freq_low(120.0),
            spatial_speaker("LFE").with_freq_high(120.0),
        ]));
        assert_eq!(bands.len(), 2);
        assert_eq!((bands[0].low_hz, bands[0].high_hz), (0.0, 120.0));
        assert_eq!(
            bands[0].speaker_indices,
            vec![3],
            "the sub must be alone in the low band"
        );
        assert_eq!((bands[1].low_hz, bands[1].high_hz), (120.0, f32::INFINITY));
        assert_eq!(
            bands[1].speaker_indices,
            vec![0, 1, 2],
            "the sub must be excluded from the bands above its freq_high"
        );
    }

    #[test]
    fn mixed_cutoffs_follow_containment_logic() {
        let bands = compute_bands(&layout(vec![
            spatial_speaker("sub").with_freq_high(80.0),
            spatial_speaker("mid")
                .with_freq_low(120.0)
                .with_freq_high(200.0),
            spatial_speaker("top").with_freq_low(250.0),
        ]));
        assert_eq!(bands.len(), 5);
        // sub covers [0, 80), mid [120, 200), top [250, inf). The ranges [80, 120)
        // and [200, 250) are coverage gaps → empty bands (no speaker stretched past
        // its declared cutoff).
        assert_eq!((bands[0].low_hz, bands[0].high_hz), (0.0, 80.0));
        assert_eq!(bands[0].speaker_indices, vec![0]);
        assert_eq!((bands[1].low_hz, bands[1].high_hz), (80.0, 120.0));
        assert!(bands[1].speaker_indices.is_empty());
        assert_eq!((bands[2].low_hz, bands[2].high_hz), (120.0, 200.0));
        assert_eq!(bands[2].speaker_indices, vec![1]);
        assert_eq!((bands[3].low_hz, bands[3].high_hz), (200.0, 250.0));
        assert!(bands[3].speaker_indices.is_empty());
        assert_eq!((bands[4].low_hz, bands[4].high_hz), (250.0, f32::INFINITY));
        assert_eq!(bands[4].speaker_indices, vec![2]);
    }

    /// Headphones (#891): the bass a speaker's `freq_low` leaves out must not
    /// fall into a band no speaker covers. Every speaker reaches 0 Hz, in
    /// bands split where the speakers' are.
    #[test]
    fn without_bass_limits_every_speaker_reaches_0_hz() {
        let mains = layout(vec![
            spatial_speaker("FL").with_freq_low(80.0),
            spatial_speaker("FR").with_freq_low(80.0),
            spatial_speaker("top").with_freq_low(150.0),
        ]);
        assert!(has_bass_limits(&mains));
        let with_limits = compute_bands(&mains);
        assert!(
            with_limits[0].speaker_indices.is_empty(),
            "the speaker room has the gap below 80 Hz"
        );
        let bands = compute_bands_without_bass_limits(&mains);
        let edges = |bands: &[super::FreqBand]| -> Vec<_> {
            bands.iter().map(|b| (b.low_hz, b.high_hz)).collect()
        };
        assert_eq!(edges(&bands), edges(&with_limits), "the speakers' edges");
        assert!(bands.iter().all(|b| b.speaker_indices == vec![0, 1, 2]));
    }

    /// `freq_high` still holds without bass limits: a subwoofer stays a
    /// low-band speaker, joined there by the mains, and out of the bands above.
    #[test]
    fn without_bass_limits_a_subwoofer_keeps_its_freq_high() {
        let room = layout(vec![
            spatial_speaker("FL").with_freq_low(120.0),
            spatial_speaker("FR").with_freq_low(120.0),
            spatial_speaker("LFE").with_freq_high(120.0),
            spatial_speaker("mid")
                .with_freq_low(250.0)
                .with_freq_high(2000.0),
        ]);
        let bands = compute_bands_without_bass_limits(&room);
        let summary: Vec<_> = bands
            .iter()
            .map(|b| (b.low_hz, b.high_hz, b.speaker_indices.clone()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0.0, 120.0, vec![0, 1, 2, 3]),
                (120.0, 250.0, vec![0, 1, 3]),
                (250.0, 2000.0, vec![0, 1, 3]),
                (2000.0, f32::INFINITY, vec![0, 1]),
            ]
        );
        assert!(bands.iter().all(|b| !b.speaker_indices.is_empty()));
    }

    /// Only a spatializable speaker's `freq_low` counts: a direct speaker's is
    /// not in any band, so a layout limiting only that one splits the same
    /// way with or without bass limits. Nor does a `freq_low` of 0 Hz.
    #[test]
    fn a_direct_speakers_freq_low_is_no_bass_limit() {
        let mut lfe = spatial_speaker("LFE").with_freq_low(20.0);
        lfe.spatialize = false;
        let room = layout(vec![
            spatial_speaker("FL"),
            spatial_speaker("FR").with_freq_high(2000.0),
            lfe,
        ]);
        assert!(!has_bass_limits(&room));
        let edges = |bands: Vec<super::FreqBand>| -> Vec<_> {
            bands
                .into_iter()
                .map(|b| (b.low_hz, b.high_hz, b.speaker_indices))
                .collect()
        };
        assert_eq!(
            edges(compute_bands(&room)),
            edges(compute_bands_without_bass_limits(&room))
        );
        assert!(!has_bass_limits(&layout(vec![
            spatial_speaker("FL").with_freq_low(0.0)
        ])));
    }
}
