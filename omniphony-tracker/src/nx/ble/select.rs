//! Which of the devices a scan found to try: the matches by name, and the
//! order they are tried in. Platform-neutral; each backend's scan feeds it.

use btleplug::api::PeripheralProperties;
use btleplug::platform::{Peripheral, PeripheralId};
use std::time::Duration;

/// How long a window leaves live trackers to show up before one that is only
/// cached, or was already tried, is taken.
pub(crate) const LIVE_FIRST: Duration = Duration::from_secs(3);

/// Which of the `candidates` (id, heard now or connected) to connect to (see
/// [`super::backend::scan_for_match`]).
pub(crate) fn choose<Id: PartialEq>(
    candidates: &[(Id, bool)],
    tried: &[Id],
    settled: bool,
    expired: bool,
) -> Option<usize> {
    let rank = |id: &Id| tried.iter().position(|t| t == id);
    let new = candidates
        .iter()
        .enumerate()
        .filter(|(_, (id, live))| rank(id).is_none() && (*live || settled || expired))
        .min_by_key(|(_, (_, live))| !*live);
    if let Some((i, _)) = new {
        return Some(i);
    }
    candidates
        .iter()
        .enumerate()
        // All tried, or new ones still given time to be heard.
        .filter(|(_, (id, live))| rank(id).is_some() && (expired || (settled && *live)))
        .min_by_key(|(_, (id, live))| (!*live, rank(id)))
        .map(|(i, _)| i)
}

/// Whether either of the device's names contains `wanted` (lower case): the
/// one shown (`local_name`, under BlueZ the alias the user may have given it)
/// or the one it advertises, which a rename leaves alone.
pub(crate) fn name_matches(props: &PeripheralProperties, wanted: &str) -> bool {
    [&props.local_name, &props.advertisement_name]
        .into_iter()
        .flatten()
        .any(|name| name.to_lowercase().contains(wanted))
}

/// The command line's default name (`--nx-name`): any tracker with the Nx
/// service is one, whatever the system calls it.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) const DEFAULT_NAME: &str = "nx tracker";

/// Whether a tracker the system holds connected (it has the Nx service) is
/// the one looked for by `wanted` (lower case), given the system's `name`
/// for it, if it could be had. Any is one for the default name.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn held_matches(name: Option<String>, wanted: &str) -> bool {
    if wanted == DEFAULT_NAME {
        return true;
    }
    let props = PeripheralProperties {
        local_name: name,
        ..Default::default()
    };
    name_matches(&props, wanted)
}

/// What one look at an adapter's devices found.
// Only BlueZ's look can be cut short: its reads wait on the bus.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct Look {
    /// The matches, and whether each is live.
    pub(crate) found: Vec<(Peripheral, bool)>,
    /// Whether the deadline cut the look short, and where. `None`: every
    /// device listed was read (or its read failed).
    pub(crate) cut_short: Option<CutShort>,
}

/// Where the deadline cut a look short.
// Only BlueZ's look can be cut short: its reads wait on the bus.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum CutShort {
    /// Before the listing came: nothing is known of any device.
    Unlisted,
    /// Among the reads: the devices listed and not read.
    Unread(Vec<PeripheralId>),
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl CutShort {
    /// Whether the look left `id` unread, so a match made on it before is
    /// kept as last seen.
    pub(crate) fn unread(&self, id: &PeripheralId) -> bool {
        match self {
            CutShort::Unlisted => true,
            CutShort::Unread(unread) => unread.contains(id),
        }
    }
}

/// `kept` updated by a look the deadline cut short: the matches it found as
/// it saw them, then the kept ones on devices it left `unread` (one it read
/// and found no longer matching, or no longer listed, is dropped).
// Only BlueZ's look can be cut short: its reads wait on the bus.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn merge_matches<P, I: PartialEq>(
    kept: Vec<(P, bool)>,
    seen: Vec<(P, bool)>,
    unread: impl Fn(&I) -> bool,
    id: impl Fn(&P) -> I,
) -> Vec<(P, bool)> {
    let mut merged = seen;
    for (p, live) in kept {
        let i = id(&p);
        if unread(&i) && !merged.iter().any(|(q, _)| id(q) == i) {
            merged.push((p, live));
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tracker_held_elsewhere_matches_a_custom_name_only_by_its_system_name() {
        // The default name: any tracker with the Nx service.
        assert!(held_matches(None, DEFAULT_NAME));
        // Another name: the system's name has to show it.
        assert!(held_matches(Some("Nx Tracker (desk)".into()), "desk"));
        assert!(held_matches(Some("NX TRACKER".into()), "tracker"));
        assert!(!held_matches(Some("Nx Tracker".into()), "desk"));
        assert!(!held_matches(None, "tracker"));
    }

    #[test]
    fn a_look_cut_short_keeps_the_matches_it_did_not_reach() {
        let kept = vec![(1, false), (2, false), (3, true)];
        // Reached 2 (now live) and a new 4, not 1 nor 3.
        let seen = vec![(2, true), (4, false)];
        let merged = merge_matches(kept, seen, |i| [1, 3].contains(i), |p| *p);
        assert_eq!(merged, vec![(2, true), (4, false), (1, false), (3, true)]);
        assert_eq!(
            merge_matches(Vec::new(), vec![(5, true)], |_| true, |p| *p),
            vec![(5, true)]
        );
    }

    #[test]
    fn a_look_cut_short_drops_the_matches_it_read_as_no_longer_matching() {
        let kept = vec![(1, true), (2, false), (3, false)];
        // Read 1 (renamed: no match) and 2 (still a match), not 3.
        let seen = vec![(2, true)];
        let merged = merge_matches(kept, seen, |i| *i == 3, |p| *p);
        assert_eq!(merged, vec![(2, true), (3, false)]);
    }

    #[test]
    fn a_look_cut_short_drops_the_matches_no_longer_listed() {
        let kept = vec![(1, false), (2, false)];
        // 1 is gone from the listing; 2 listed, not read.
        let merged = merge_matches(kept, Vec::new(), |i| *i == 2, |p| *p);
        assert_eq!(merged, vec![(2, false)]);
    }

    #[test]
    fn a_renamed_tracker_matches_by_its_advertised_name() {
        let named = |local: Option<&str>, advertised: Option<&str>| PeripheralProperties {
            local_name: local.map(Into::into),
            advertisement_name: advertised.map(Into::into),
            ..Default::default()
        };
        for (local, advertised, matches) in [
            (Some("Studio headphones"), Some("Nx Tracker 2"), true),
            (Some("Nx Tracker"), None, true),
            (None, Some("NX TRACKER"), true),
            (Some("Studio headphones"), Some("Other"), false),
            (None, None, false),
        ] {
            assert_eq!(
                name_matches(&named(local, advertised), DEFAULT_NAME),
                matches,
                "{local:?} {advertised:?}"
            );
        }
    }

    #[test]
    fn another_tracker_comes_before_those_already_tried() {
        // (candidates (id, live), tried, settled, expired) -> index
        type Case = (
            &'static [(u8, bool)],
            &'static [u8],
            bool,
            bool,
            Option<usize>,
        );
        let cases: [Case; 10] = [
            // Only cached: after the live ones had time to show up.
            (&[(1, false)], &[], true, false, Some(0)),
            (&[(1, false), (2, true)], &[2], false, false, None),
            // Of two new ones, the one heard now.
            (&[(1, false), (2, true)], &[], false, false, Some(1)),
            (&[(1, false)], &[], false, false, None),
            (&[(1, true), (2, false)], &[1], true, false, Some(1)),
            // Only the tried one: not at once, not while unheard.
            (&[(1, true)], &[1], false, false, None),
            (&[(1, false)], &[1], true, false, None),
            (&[(1, true)], &[1], true, false, Some(0)),
            // At the end of the window, the least recently tried.
            (&[(1, false), (2, false)], &[2, 1], true, true, Some(1)),
            (&[], &[1], true, true, None),
        ];
        for (candidates, tried, settled, expired, expected) in cases {
            assert_eq!(
                choose(candidates, tried, settled, expired),
                expected,
                "{candidates:?} {tried:?} {settled} {expired}"
            );
        }
    }
}
