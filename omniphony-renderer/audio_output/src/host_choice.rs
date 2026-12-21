//! Which cpal host Windows realtime output opens: ASIO first, WASAPI shared
//! mode when ASIO cannot serve.
//!
//! The decision is a pure function of what the two hosts report, so it is
//! compiled and tested on every platform; only the glue that asks cpal for
//! those reports (`output_host` in `sync_output/device.rs`) is
//! Windows-specific. It runs once, when the output stream is opened, never on
//! the audio path.

/// The host realtime output plays through on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostChoice {
    /// ASIO: the default and the first choice.
    Asio,
    /// WASAPI, cpal's default Windows host, in shared mode: the Windows mixer
    /// sets the channel count and the rate.
    WasapiFallback(FallbackReason),
}

/// Why output left ASIO for WASAPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    /// cpal could not open its ASIO host, or the host could not list devices.
    AsioUnavailable,
    /// The ASIO host lists no output device: no ASIO driver is installed, or
    /// none of the installed ones could be loaded or offers a sample format
    /// the ASIO host opens (cpal lists Float64 drivers and refuses them).
    NoAsioDevice,
    /// The requested device is not an ASIO device but is a WASAPI one: picked
    /// from the device list ([`pickable_devices`] lists the WASAPI endpoints
    /// beside the ASIO drivers), or chosen while output was on WASAPI and
    /// kept in the config. Asked for, so not a fallback to warn about.
    DeviceOnlyUnderWasapi,
}

impl HostChoice {
    /// The host's short name, for log lines and error messages.
    pub fn host_name(self) -> &'static str {
        match self {
            HostChoice::Asio => "ASIO",
            HostChoice::WasapiFallback(_) => "WASAPI",
        }
    }

    /// What Studio shows as the output host: the host, and why when it is
    /// not the one asked for (a WASAPI device asked for by name plays in
    /// shared mode, which is all there is to say).
    pub fn label(self) -> &'static str {
        match self {
            HostChoice::Asio => "ASIO",
            HostChoice::WasapiFallback(FallbackReason::AsioUnavailable) => {
                "WASAPI (fallback: ASIO unavailable)"
            }
            HostChoice::WasapiFallback(FallbackReason::NoAsioDevice) => {
                "WASAPI (fallback: no ASIO driver)"
            }
            HostChoice::WasapiFallback(FallbackReason::DeviceOnlyUnderWasapi) => {
                "WASAPI (shared mode)"
            }
        }
    }
}

impl FallbackReason {
    /// Whether output left ASIO although ASIO was asked for (the default, or
    /// an ASIO device), which the log warns about. A WASAPI device asked for
    /// by name was not: it plays where it was asked to.
    pub fn is_fallback(self) -> bool {
        !matches!(self, FallbackReason::DeviceOnlyUnderWasapi)
    }

    /// The reason in a sentence, for the log line that announces the fallback.
    pub fn describe(self) -> &'static str {
        match self {
            FallbackReason::AsioUnavailable => "the ASIO host could not be opened",
            FallbackReason::NoAsioDevice => {
                "no ASIO output device was found (no ASIO driver installed, or none could be loaded \
                 or offers a sample format the ASIO host opens)"
            }
            FallbackReason::DeviceOnlyUnderWasapi => {
                "the requested output device is not an ASIO device but is a WASAPI one"
            }
        }
    }
}

/// Choose the host for one output open.
///
/// - `asio_devices`: the ASIO host's output device names, or `None` when the
///   host could not be opened or could not list its devices.
/// - `requested`: the configured output device name, `None` for the default.
/// - `wasapi_devices`: lists the WASAPI output device names. Called only when
///   a requested device is not under ASIO, so the usual open enumerates one
///   host.
///
/// ASIO wins whenever it has an output device and the request does not name a
/// device only WASAPI has. A requested device found under neither host stays
/// on ASIO, so the open fails naming the device and the ASIO list rather than
/// silently playing somewhere else.
pub fn choose_host(
    asio_devices: Option<&[String]>,
    requested: Option<&str>,
    wasapi_devices: impl FnOnce() -> Vec<String>,
) -> HostChoice {
    let Some(asio_devices) = asio_devices else {
        return HostChoice::WasapiFallback(FallbackReason::AsioUnavailable);
    };
    if asio_devices.is_empty() {
        return HostChoice::WasapiFallback(FallbackReason::NoAsioDevice);
    }
    match requested {
        Some(name) if !asio_devices.iter().any(|device| device == name) => {
            if wasapi_devices().iter().any(|device| device == name) {
                HostChoice::WasapiFallback(FallbackReason::DeviceOnlyUnderWasapi)
            } else {
                HostChoice::Asio
            }
        }
        _ => HostChoice::Asio,
    }
}

/// Whether the device `requested` names is among `devices`; with none
/// requested, whether there is any device.
pub fn device_listed(requested: Option<&str>, devices: &[String]) -> bool {
    match requested {
        Some(name) => devices.iter().any(|device| device == name),
        None => !devices.is_empty(),
    }
}

/// Whether an open of `requested` would find its device: listed on the host
/// [`choose_host`] picks for it, from the same reports. A WASAPI endpoint
/// asked for while an ASIO driver has devices is looked for under WASAPI,
/// where the open plays it, not in the ASIO list. WASAPI is enumerated at
/// most once, and only when the choice needs it.
pub fn listed_on_chosen_host(
    asio_devices: Option<&[String]>,
    requested: Option<&str>,
    wasapi_devices: impl FnOnce() -> Vec<String>,
) -> bool {
    let mut wasapi_devices = Some(wasapi_devices);
    let mut wasapi_listed = None;
    let choice = choose_host(asio_devices, requested, || {
        let listed = wasapi_devices.take().map_or_else(Vec::new, |list| list());
        wasapi_listed = Some(listed.clone());
        listed
    });
    match choice {
        HostChoice::Asio => device_listed(requested, asio_devices.unwrap_or_default()),
        HostChoice::WasapiFallback(_) => {
            let listed = wasapi_listed
                .or_else(|| wasapi_devices.take().map(|list| list()))
                .unwrap_or_default();
            device_listed(requested, &listed)
        }
    }
}

/// The devices a client can pick, as `(name, label)`: every device an open
/// can play, the ASIO ones first, then the WASAPI ones. Each name is listed
/// under the host [`choose_host`] gives it, from the same reports, so picking
/// it opens what was shown:
///
/// - a WASAPI endpoint is listed beside the ASIO drivers, since an open of
///   its name plays it under WASAPI (the list used to be the host of an open
///   with no device named, ASIO whenever it has a driver, which hid every
///   WASAPI endpoint, the configured one included);
/// - a WASAPI endpoint named like an ASIO driver is left out: an open of that
///   name plays the ASIO driver;
/// - a name a host lists twice is listed once.
///
/// When the list spans both hosts, each label names the device's host
/// (`JackRouter — ASIO`); with one host only, the label is the name, as
/// before. The name stays what a client asks for.
pub fn pickable_devices(
    asio_devices: Option<&[String]>,
    wasapi_devices: impl FnOnce() -> Vec<String>,
) -> Vec<(String, String)> {
    let wasapi_devices = wasapi_devices();
    let mut listed: Vec<(String, HostChoice)> = Vec::new();
    let candidates = asio_devices
        .unwrap_or_default()
        .iter()
        .map(|name| (name, true))
        .chain(wasapi_devices.iter().map(|name| (name, false)));
    for (name, under_asio) in candidates {
        if listed.iter().any(|(seen, _)| seen == name) {
            continue;
        }
        let host = choose_host(asio_devices, Some(name), || wasapi_devices.clone());
        // Only where the open would play it: a WASAPI name that resolves to
        // ASIO is an ASIO driver's, already listed.
        if matches!(host, HostChoice::Asio) == under_asio {
            listed.push((name.clone(), host));
        }
    }
    let both_hosts = listed
        .iter()
        .any(|(_, host)| matches!(host, HostChoice::Asio))
        && listed
            .iter()
            .any(|(_, host)| matches!(host, HostChoice::WasapiFallback(_)));
    listed
        .into_iter()
        .map(|(name, host)| {
            let label = if both_hosts {
                format!("{name} — {}", host.host_name())
            } else {
                name.clone()
            };
            (name, label)
        })
        .collect()
}

/// The error an open gives when the device offers fewer channels than the
/// output needs, instead of dropping the channels it has no room for.
///
/// `shared_mode` is WASAPI's: there the Windows mixer, set by the speaker
/// setup, fixes the channel count (often 2 or 8), so the message says where to
/// raise it.
pub fn too_few_channels_message(
    host_name: &str,
    shared_mode: bool,
    device: &str,
    offered: u16,
    needed: u32,
) -> String {
    let mut message = format!(
        "{host_name} device '{device}' offers at most {offered} output channel(s); \
         this output needs {needed}"
    );
    if shared_mode {
        message.push_str(
            ". WASAPI shared mode plays through the Windows mixer, whose channel count \
             is the device's speaker setup: raise it (Settings > System > Sound > the \
             device > Speaker setup), choose a smaller layout or headphones, or install \
             an ASIO driver for the device",
        );
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    fn unused() -> Vec<String> {
        panic!("WASAPI must not be enumerated for this request")
    }

    #[test]
    fn asio_with_a_device_is_chosen_for_the_default_device() {
        let asio = names(&["Focusrite USB ASIO"]);
        assert_eq!(choose_host(Some(&asio), None, unused), HostChoice::Asio);
    }

    #[test]
    fn a_requested_asio_device_stays_on_asio() {
        let asio = names(&["ASIO4ALL v2", "Focusrite USB ASIO"]);
        assert_eq!(
            choose_host(Some(&asio), Some("Focusrite USB ASIO"), unused),
            HostChoice::Asio
        );
    }

    #[test]
    fn an_unavailable_asio_host_falls_back_to_wasapi() {
        assert_eq!(
            choose_host(None, None, unused),
            HostChoice::WasapiFallback(FallbackReason::AsioUnavailable)
        );
        assert_eq!(
            choose_host(None, Some("Speakers (Realtek(R) Audio)"), unused),
            HostChoice::WasapiFallback(FallbackReason::AsioUnavailable)
        );
    }

    #[test]
    fn no_asio_driver_falls_back_to_wasapi() {
        assert_eq!(
            choose_host(Some(&[]), None, unused),
            HostChoice::WasapiFallback(FallbackReason::NoAsioDevice)
        );
        // The requested name is then looked up under WASAPI by the open
        // itself, which fails naming the WASAPI list if it is not there.
        assert_eq!(
            choose_host(Some(&[]), Some("Anything"), unused),
            HostChoice::WasapiFallback(FallbackReason::NoAsioDevice)
        );
    }

    #[test]
    fn a_requested_device_only_wasapi_has_selects_wasapi() {
        let asio = names(&["ASIO4ALL v2"]);
        let choice = choose_host(Some(&asio), Some("Speakers (Realtek(R) Audio)"), || {
            names(&["Speakers (Realtek(R) Audio)", "HDMI (NVIDIA)"])
        });
        assert_eq!(
            choice,
            HostChoice::WasapiFallback(FallbackReason::DeviceOnlyUnderWasapi)
        );
    }

    #[test]
    fn a_requested_device_neither_host_has_stays_on_asio() {
        let asio = names(&["ASIO4ALL v2"]);
        let choice = choose_host(Some(&asio), Some("Unplugged interface"), || {
            names(&["Speakers (Realtek(R) Audio)"])
        });
        assert_eq!(choice, HostChoice::Asio);
    }

    /// The device asked for is there when it is listed; with none asked
    /// for, when anything is.
    #[test]
    fn a_device_is_listed_when_its_name_is() {
        let devices = names(&["dac", "headset"]);
        assert!(device_listed(Some("headset"), &devices));
        assert!(!device_listed(Some("usb"), &devices));
        assert!(device_listed(None, &devices));
        assert!(!device_listed(None, &[]));
        assert!(!device_listed(Some("dac"), &[]));
    }

    /// A WASAPI endpoint asked for while an ASIO driver has devices is
    /// found where the open plays it, under WASAPI (#1080's recovery poll
    /// looked for it in the ASIO list and never saw it return).
    #[test]
    fn a_wasapi_only_target_beside_an_asio_driver_is_looked_for_under_wasapi() {
        let asio = names(&["ASIO4ALL v2"]);
        let target = Some("Speakers (Realtek(R) Audio)");
        let mut enumerations = 0;
        assert!(listed_on_chosen_host(Some(&asio), target, || {
            enumerations += 1;
            names(&["Speakers (Realtek(R) Audio)", "HDMI (NVIDIA)"])
        }));
        assert_eq!(enumerations, 1, "WASAPI is listed once");
        // Unplugged: under neither host, so the open would stay on ASIO and
        // fail; the device is not there.
        let mut enumerations = 0;
        assert!(!listed_on_chosen_host(Some(&asio), target, || {
            enumerations += 1;
            names(&["HDMI (NVIDIA)"])
        }));
        assert_eq!(enumerations, 1, "WASAPI is listed once");
    }

    #[test]
    fn an_asio_target_or_the_default_is_looked_for_under_asio_alone() {
        let asio = names(&["ASIO4ALL v2", "Focusrite USB ASIO"]);
        assert!(listed_on_chosen_host(
            Some(&asio),
            Some("Focusrite USB ASIO"),
            unused
        ));
        assert!(listed_on_chosen_host(Some(&asio), None, unused));
    }

    #[test]
    fn without_asio_devices_the_target_is_looked_for_under_wasapi() {
        let wasapi = || names(&["Speakers (Realtek(R) Audio)"]);
        for asio in [None, Some(&[][..])] {
            assert!(listed_on_chosen_host(
                asio,
                Some("Speakers (Realtek(R) Audio)"),
                wasapi
            ));
            assert!(listed_on_chosen_host(asio, None, wasapi));
            assert!(!listed_on_chosen_host(asio, Some("Unplugged"), wasapi));
            assert!(!listed_on_chosen_host(asio, None, Vec::new));
        }
    }

    /// Every listed name opens on the host its label shows: the list and
    /// the open read the same reports through [`choose_host`].
    fn assert_each_name_opens_where_listed(
        asio: Option<&[String]>,
        wasapi: &[String],
        listed: &[(String, String)],
    ) {
        for (name, label) in listed {
            let host = choose_host(asio, Some(name), || wasapi.to_vec());
            assert!(
                label == name || label == &format!("{name} — {}", host.host_name()),
                "{label} is shown, {name} opens on {}",
                host.host_name()
            );
            let device_list = match host {
                HostChoice::Asio => asio.unwrap_or_default(),
                HostChoice::WasapiFallback(_) => wasapi,
            };
            assert!(device_list.contains(name), "{name} is not on its host");
        }
    }

    /// The bug this list fixes: with an ASIO driver installed, the list was
    /// ASIO's alone, and a WASAPI endpoint, which an open of its name plays,
    /// could not be picked, nor seen while it was the configured device.
    #[test]
    fn wasapi_endpoints_are_listed_beside_the_asio_drivers() {
        let asio = names(&["ASIO4ALL v2", "JackRouter"]);
        let wasapi = names(&["Speakers (Realtek(R) Audio)", "HDMI (NVIDIA)"]);
        let listed = pickable_devices(Some(&asio), || wasapi.clone());
        assert_eq!(
            listed,
            [
                ("ASIO4ALL v2", "ASIO4ALL v2 — ASIO"),
                ("JackRouter", "JackRouter — ASIO"),
                (
                    "Speakers (Realtek(R) Audio)",
                    "Speakers (Realtek(R) Audio) — WASAPI"
                ),
                ("HDMI (NVIDIA)", "HDMI (NVIDIA) — WASAPI"),
            ]
            .map(|(name, label)| (name.to_owned(), label.to_owned()))
        );
        assert_each_name_opens_where_listed(Some(&asio), &wasapi, &listed);
    }

    /// Without ASIO (no host, or no driver), WASAPI's endpoints alone, by
    /// their names, as before.
    #[test]
    fn without_asio_the_wasapi_endpoints_are_listed_by_name() {
        let wasapi = names(&["Speakers (Realtek(R) Audio)", "HDMI (NVIDIA)"]);
        for asio in [None, Some(&[][..])] {
            let listed = pickable_devices(asio, || wasapi.clone());
            assert_eq!(
                listed,
                wasapi
                    .iter()
                    .map(|name| (name.clone(), name.clone()))
                    .collect::<Vec<_>>()
            );
            assert_each_name_opens_where_listed(asio, &wasapi, &listed);
        }
    }

    /// ASIO drivers alone (WASAPI lists nothing): their names, unlabelled.
    #[test]
    fn asio_drivers_alone_are_listed_by_name() {
        let asio = names(&["ASIO4ALL v2"]);
        let listed = pickable_devices(Some(&asio), Vec::new);
        assert_eq!(
            listed,
            [("ASIO4ALL v2".to_owned(), "ASIO4ALL v2".to_owned())]
        );
        assert!(pickable_devices(None, Vec::new).is_empty());
    }

    /// An endpoint named like an ASIO driver cannot be opened under WASAPI
    /// (the open of that name plays the driver): listed once, as ASIO. A
    /// name a host lists twice is listed once.
    #[test]
    fn a_name_is_listed_once_on_the_host_its_open_plays() {
        let asio = names(&["Focusrite USB", "Focusrite USB"]);
        let wasapi = names(&["Focusrite USB", "Speakers", "Speakers"]);
        let listed = pickable_devices(Some(&asio), || wasapi.clone());
        assert_eq!(
            listed,
            [
                ("Focusrite USB", "Focusrite USB — ASIO"),
                ("Speakers", "Speakers — WASAPI"),
            ]
            .map(|(name, label)| (name.to_owned(), label.to_owned()))
        );
        assert_each_name_opens_where_listed(Some(&asio), &wasapi, &listed);
    }

    #[test]
    fn labels_name_the_host_and_the_reason() {
        assert_eq!(HostChoice::Asio.label(), "ASIO");
        assert_eq!(HostChoice::Asio.host_name(), "ASIO");
        let fallback = HostChoice::WasapiFallback(FallbackReason::NoAsioDevice);
        assert_eq!(fallback.host_name(), "WASAPI");
        assert_eq!(fallback.label(), "WASAPI (fallback: no ASIO driver)");
        for reason in [
            FallbackReason::AsioUnavailable,
            FallbackReason::NoAsioDevice,
        ] {
            let label = HostChoice::WasapiFallback(reason).label();
            assert!(label.starts_with("WASAPI (fallback: "), "{label}");
            assert!(!reason.describe().is_empty());
            assert!(reason.is_fallback());
        }
        // A WASAPI device picked by name is no fallback: it plays where it
        // was asked to, and its label says how.
        let picked = FallbackReason::DeviceOnlyUnderWasapi;
        assert!(!picked.is_fallback());
        assert_eq!(
            HostChoice::WasapiFallback(picked).label(),
            "WASAPI (shared mode)"
        );
        assert!(!picked.describe().is_empty());
    }

    #[test]
    fn too_few_channels_names_the_counts_and_the_wasapi_remedy() {
        let asio = too_few_channels_message("ASIO", false, "Card", 8, 12);
        assert_eq!(
            asio,
            "ASIO device 'Card' offers at most 8 output channel(s); this output needs 12"
        );
        let wasapi = too_few_channels_message("WASAPI", true, "Speakers", 2, 12);
        assert!(wasapi.starts_with(
            "WASAPI device 'Speakers' offers at most 2 output channel(s); this output needs 12."
        ));
        assert!(wasapi.contains("Speaker setup"), "{wasapi}");
        assert!(wasapi.contains("ASIO driver"), "{wasapi}");
    }
}
