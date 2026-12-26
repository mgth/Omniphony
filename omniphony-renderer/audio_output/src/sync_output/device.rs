//! One output device for the sync stage, whatever the platform: PipeWire on
//! Linux, cpal (ASIO or WASAPI, CoreAudio) on Windows and macOS.
//!
//! Opening is in two steps, because the two worlds differ on who converts a
//! rate the device does not run at. PipeWire takes any rate and converts in
//! the graph. A cpal device plays the rates it lists and no other, so the
//! output core has to resample to one of them, and it is built from its
//! rates: [`negotiate`] says what rate the device will run at, the caller
//! builds its [`OutputCore`] for it, and [`Negotiated::start`] plays.
//!
//! The `cpal-check` feature selects the cpal side on Linux too (through
//! cpal's ALSA host), so that it is compiled, and can be run, where the
//! project is developed.

use anyhow::Result;

use super::core::OutputCore;

/// What an output is opened for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutputConfig {
    /// The stream's name in the audio system (PipeWire's `node.name`).
    pub node_name: String,
    /// The device to play on, by the name [`list_output_devices`] gives;
    /// `None` is the system's default.
    pub target: Option<String>,
    /// Channels the ring holds.
    pub channels: u32,
    /// How the audio system is to route them to the device's ports, where
    /// it routes by position (PipeWire). Ignored elsewhere: a device's
    /// channels are in order.
    pub channel_map: ChannelMap,
    /// The rate asked for (Hz).
    pub rate: u32,
    /// The cycle asked for (frames at `rate`), where it can be (PipeWire).
    pub quantum: u32,
}

/// How the stream's channels are tagged for the audio system to route them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelMap {
    /// No tags: the audio system links the channels in order, where it can.
    Unpositioned,
    /// The device's own channel map, in order: channel N is tagged with the
    /// device's position N, so that port N carries it. On a device that
    /// states no map, or one the audio system cannot route by, the channels
    /// stay untagged.
    DeviceOrder,
    /// One position per channel (`FL`, `FR`, …): the audio system routes
    /// each to the device port of that position. A name it does not know
    /// leaves its channel untagged.
    Named(Vec<String>),
}

/// A device that agreed to a format, not started yet.
pub struct Negotiated(imp::Negotiated);

impl Negotiated {
    /// The rate the device will run at (Hz): the one asked for when it can,
    /// else one it has. The output core converts to it.
    pub fn rate(&self) -> u32 {
        self.0.rate()
    }

    /// The host the device belongs to, as a client shows it (`ASIO`,
    /// `WASAPI (fallback: …)`, `CoreAudio`); `None` where there is one host
    /// only and nothing to say.
    pub fn host_label(&self) -> Option<&'static str> {
        self.0.host_label()
    }

    /// Start playing what `core` produces.
    pub fn start(self, core: OutputCore) -> Result<SyncOutput> {
        self.0.start(core).map(SyncOutput)
    }
}

/// A running output. Dropping it stops the stream.
pub struct SyncOutput(imp::Output);

impl SyncOutput {
    /// Whether the device is taking audio (PipeWire: the stream is linked
    /// and running; cpal: it was started and reported no error since).
    pub fn is_streaming(&self) -> bool {
        self.0.is_streaming()
    }

    /// Why the audio system refused the stream, when it said so (PipeWire:
    /// no such target, no format in common with it).
    pub fn refusal(&self) -> Option<String> {
        self.0.refusal()
    }

    /// Whether the stream keeps its device loaded and its host from listing
    /// the others (ASIO, one driver per process) for as long as it lives,
    /// failed or not.
    pub fn holds_device(&self) -> bool {
        self.0.holds_device()
    }

    /// Whether the stream must be built again on the same device (cpal: an
    /// ASIO reset or resync request, a rate changed under the stream, a
    /// WASAPI default endpoint change). The owner closes the output and
    /// opens it again.
    pub fn invalidated(&self) -> bool {
        self.0.invalidated()
    }
}

/// Find the device `config` names and agree on a format with it.
pub fn negotiate(config: &SyncOutputConfig) -> Result<Negotiated> {
    imp::negotiate(config).map(Negotiated)
}

/// The devices an output can be opened on: the name to ask for, and a label
/// to show. Where there are several hosts (Windows: ASIO and WASAPI), every
/// host's devices, each on the host an open of its name plays it on, and
/// labelled with that host when the list spans both.
pub fn list_output_devices() -> Vec<(String, String)> {
    imp::list_output_devices()
}

/// The device an output opened for `target` (`None`: the host's default
/// device) would play on, by name, as the open would choose it: `None` when
/// there is none. A named device is listed on the host the open would choose
/// for it. With none named, the default device's name, so a watcher sees the
/// default change even when the list never empties; except on PipeWire, which moves such a stream to the
/// default sink itself, and gives an empty name while any sink is there.
pub fn output_device_for(target: Option<&str>) -> Option<String> {
    imp::output_device_for(target)
}

/// The host an output opened with no device named plays on, as a client
/// shows it (`ASIO`, `WASAPI (fallback: …)`, `CoreAudio`); `None` where
/// there is one host only and nothing to say, or when none can be opened. A
/// named device can play on another host ([`list_output_devices`] says
/// which); a running output's host is its [`Negotiated::host_label`].
pub fn output_host_label() -> Option<&'static str> {
    imp::output_host_label()
}

/// The channels to open a device's stream with, for an output `needed`
/// channels wide (the layout's speakers, port N carrying speaker N) on an
/// offer `offered` wide: no wider than needed where the host can open a
/// stream narrower than the device (`host_narrows`: CoreAudio, whose output
/// unit leaves the device's remaining ports silent), else the offer's width,
/// the output core zeroing every channel past the layout's (#886).
#[cfg_attr(
    not(any(target_os = "windows", target_os = "macos", feature = "cpal-check")),
    allow(dead_code)
)]
fn stream_channels(offered: u16, needed: u32, host_narrows: bool) -> u16 {
    if host_narrows {
        needed.clamp(1, u32::from(offered.max(1))) as u16
    } else {
        offered
    }
}

/// The names of the devices `devices` yields, each device dropped before the
/// next is asked for. An ASIO device holds its driver loaded, and ASIO loads
/// one driver at a time per process: while one device is alive, the host's
/// iterator fails to load the next driver and skips it silently. Collecting
/// the devices first therefore lists only the first ASIO driver installed.
#[cfg_attr(
    not(any(target_os = "windows", target_os = "macos", feature = "cpal-check")),
    allow(dead_code)
)]
fn names_one_at_a_time<D>(
    devices: impl Iterator<Item = D>,
    name: impl Fn(&D) -> Option<String>,
) -> Vec<String> {
    // `filter_map` takes each device by value and drops it once its name
    // is read, before `next` loads the following one.
    devices.filter_map(|device| name(&device)).collect()
}

/// `names` with `open` added when it is missing: the device an output plays
/// on, which a host may fail to list while that output holds it.
#[cfg_attr(
    not(any(target_os = "windows", target_os = "macos", feature = "cpal-check")),
    allow(dead_code)
)]
fn with_open_device(mut names: Vec<String>, open: Option<&str>) -> Vec<String> {
    if let Some(open) = open
        && !names.iter().any(|name| name == open)
    {
        names.push(open.to_owned());
    }
    names
}

#[cfg(test)]
mod device_name_tests {
    use super::{names_one_at_a_time, with_open_device};

    /// The device an output plays on is listed once, whatever the host
    /// listed.
    #[test]
    fn the_open_device_is_listed() {
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(
            with_open_device(names(&[]), Some("JackRouter")),
            names(&["JackRouter"])
        );
        assert_eq!(
            with_open_device(names(&["JackRouter"]), Some("JackRouter")),
            names(&["JackRouter"])
        );
        assert_eq!(
            with_open_device(names(&["A", "B"]), Some("C")),
            names(&["A", "B", "C"])
        );
        assert_eq!(with_open_device(names(&["A"]), None), names(&["A"]));
    }

    use std::cell::Cell;
    use std::rc::Rc;

    /// A device that holds its "driver" loaded until dropped.
    struct Loaded {
        name: &'static str,
        alive: Rc<Cell<usize>>,
    }

    impl Drop for Loaded {
        fn drop(&mut self) {
            self.alive.set(self.alive.get() - 1);
        }
    }

    /// A host that, like ASIO, cannot load a driver while another device is
    /// alive, and skips that driver silently (cpal's ASIO `Devices::next`).
    struct OneDriverAtATime {
        drivers: std::vec::IntoIter<&'static str>,
        alive: Rc<Cell<usize>>,
    }

    impl Iterator for OneDriverAtATime {
        type Item = Loaded;

        fn next(&mut self) -> Option<Loaded> {
            for name in self.drivers.by_ref() {
                if self.alive.get() == 0 {
                    self.alive.set(1);
                    return Some(Loaded {
                        name,
                        alive: self.alive.clone(),
                    });
                }
            }
            None
        }
    }

    fn host(drivers: &[&'static str]) -> OneDriverAtATime {
        OneDriverAtATime {
            drivers: Vec::from(drivers).into_iter(),
            alive: Rc::new(Cell::new(0)),
        }
    }

    /// Every driver installed is listed, not only the first.
    #[test]
    fn every_driver_is_listed() {
        let names = names_one_at_a_time(host(&["ASIO4ALL v2", "JackRouter"]), |d| {
            Some(d.name.into())
        });
        assert_eq!(names, ["ASIO4ALL v2", "JackRouter"]);
    }

    /// What the list did before: collecting the devices first keeps the
    /// first one loaded, and the host skips the rest.
    #[test]
    fn collecting_the_devices_first_loses_all_but_one() {
        let devices: Vec<Loaded> = host(&["ASIO4ALL v2", "JackRouter"]).collect();
        assert_eq!(devices.len(), 1);
    }

    /// A device whose name cannot be read is left out, the others kept.
    #[test]
    fn an_unnamed_device_is_skipped() {
        let names = names_one_at_a_time(host(&["A", "", "B"]), |d| {
            (!d.name.is_empty()).then(|| d.name.into())
        });
        assert_eq!(names, ["A", "B"]);
    }
}

#[cfg(test)]
mod width_tests {
    use super::stream_channels;

    /// #886: a 12-speaker layout on a 64-output CoreAudio interface opens
    /// 12 channels, not 64.
    #[test]
    fn a_host_that_narrows_opens_only_the_layouts_channels() {
        assert_eq!(stream_channels(64, 12, true), 12);
        assert_eq!(stream_channels(12, 12, true), 12);
        assert_eq!(stream_channels(2, 2, true), 2);
    }

    /// A host that cannot (the Windows mixer, a host whose offers are
    /// already exact) opens the offer: the core zeroes the rest.
    #[test]
    fn a_host_that_does_not_keeps_the_offer() {
        assert_eq!(stream_channels(64, 12, false), 64);
        assert_eq!(stream_channels(8, 6, false), 8);
    }

    /// Never wider than the offer, never zero channels.
    #[test]
    fn the_width_stays_within_the_offer() {
        assert_eq!(stream_channels(8, 12, true), 8);
        assert_eq!(stream_channels(8, 0, true), 1);
    }
}

#[cfg(all(target_os = "linux", not(feature = "cpal-check")))]
mod imp {
    use anyhow::Result;

    use super::{ChannelMap, SyncOutputConfig};
    use crate::pipewire::{channel_position_id, sink_channel_map};
    use crate::sync_output::core::OutputCore;
    use crate::sync_output::pipewire::{PipewireSyncOutput, PipewireSyncOutputConfig};

    pub struct Negotiated {
        config: SyncOutputConfig,
        /// The positions the channels are tagged with, from the map asked
        /// for; `None` leaves them untagged.
        positions: Option<Vec<String>>,
    }

    impl Negotiated {
        pub fn rate(&self) -> u32 {
            self.config.rate
        }

        pub fn host_label(&self) -> Option<&'static str> {
            None
        }

        pub fn start(self, core: OutputCore) -> Result<Output> {
            let Self { config, positions } = self;
            PipewireSyncOutput::start(
                PipewireSyncOutputConfig {
                    node_name: config.node_name,
                    target: config.target,
                    channels: config.channels,
                    positions,
                    rate: config.rate,
                    quantum: config.quantum,
                },
                core,
            )
            .map(Output)
        }
    }

    /// The tags for `channels` channels played in order on `target`, whose
    /// map is `map`: its first `channels` positions. None when the device
    /// states no map, or one made of names PipeWire cannot route by (a null
    /// sink's `1 2 3 …`): the session manager then links in order, which is
    /// the same thing. A device with fewer channels than the stream is
    /// refused: a channel left without a port of its own is not dropped by
    /// the session manager but put on whatever port is free, a MIDI one
    /// included, and the whole stream fails with it.
    fn device_order_positions(
        target: &str,
        map: Option<&[String]>,
        channels: u32,
    ) -> Result<Option<Vec<String>>> {
        let Some(map) = map else {
            return Ok(None);
        };
        if map.iter().any(|name| channel_position_id(name).is_none()) {
            log::info!(
                "PipeWire sync output: {target} has a channel map PipeWire does not route by \
                 ({}): the channels are linked in order, untagged",
                map.join(" ")
            );
            return Ok(None);
        }
        let needed = channels as usize;
        if map.len() < needed {
            anyhow::bail!(
                "{target} has {} channels; this output needs {needed} (by index, port N \
                 carries speaker N)",
                map.len()
            );
        }
        Ok(Some(map[..needed].to_vec()))
    }

    pub struct Output(PipewireSyncOutput);

    impl Output {
        pub fn is_streaming(&self) -> bool {
            self.0.is_streaming()
        }

        /// A PipeWire stream follows its sink's changes by itself.
        pub fn invalidated(&self) -> bool {
            false
        }

        pub fn holds_device(&self) -> bool {
            false
        }

        pub fn refusal(&self) -> Option<String> {
            self.0.refusal()
        }
    }

    /// PipeWire plays any rate: nothing to agree on but the tags the
    /// channels carry, which a device named by the config may give.
    pub fn negotiate(config: &SyncOutputConfig) -> Result<Negotiated> {
        let positions = match &config.channel_map {
            ChannelMap::Unpositioned => None,
            ChannelMap::Named(names) => Some(names.clone()),
            ChannelMap::DeviceOrder => match config.target.as_deref() {
                // The session's default sink is whichever the session
                // manager picks: no map to read until a device is named.
                None => None,
                Some(target) => {
                    // A daemon that does not answer is not a reason to play
                    // nothing: the stream goes out untagged, as before.
                    let map = sink_channel_map(target).unwrap_or_else(|e| {
                        log::warn!(
                            "PipeWire sync output: the channel map of {target} could not be \
                             read ({e:#}); the channels are left untagged"
                        );
                        None
                    });
                    let positions =
                        device_order_positions(target, map.as_deref(), config.channels)?;
                    if let Some(positions) = &positions {
                        log::info!(
                            "PipeWire sync output: {target} routes by position; the channels take \
                             its map in order ({})",
                            positions.join(" ")
                        );
                    }
                    positions
                }
            },
        };
        Ok(Negotiated {
            config: config.clone(),
            positions,
        })
    }

    pub fn list_output_devices() -> Vec<(String, String)> {
        crate::pipewire::list_pipewire_output_devices().unwrap_or_default()
    }

    /// PipeWire moves a stream with no target to the default sink itself:
    /// with none named, any sink will do, and the name is empty.
    pub fn output_device_for(target: Option<&str>) -> Option<String> {
        let names: Vec<String> = list_output_devices()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        crate::host_choice::device_listed(target, &names)
            .then(|| target.unwrap_or_default().to_owned())
    }

    pub fn output_host_label() -> Option<&'static str> {
        None
    }

    #[cfg(test)]
    mod tests {
        use super::device_order_positions;

        fn names(list: &[&str]) -> Vec<String> {
            list.iter().map(|s| s.to_string()).collect()
        }

        /// A device's map, in order, as far as the stream is wide.
        #[test]
        fn the_channels_take_the_devices_map_in_order() {
            let sink = names(&[
                "FL", "FR", "FC", "LFE", "SL", "SR", "RL", "RR", "AUX0", "AUX1", "AUX2", "AUX3",
                "AUX4", "AUX5", "AUX6", "AUX7",
            ]);
            assert_eq!(
                device_order_positions("nj2-sink", Some(&sink), 16).unwrap(),
                Some(sink.clone())
            );
            // A narrower stream takes the first ports: a binaural pair on
            // FL and FR.
            assert_eq!(
                device_order_positions("nj2-sink", Some(&sink), 2).unwrap(),
                Some(names(&["FL", "FR"]))
            );
        }

        /// No map, or one PipeWire cannot route by: untagged, linked in
        /// order by the session manager.
        #[test]
        fn a_map_pipewire_does_not_know_leaves_the_channels_untagged() {
            assert_eq!(device_order_positions("sink", None, 16).unwrap(), None);
            let router = names(&["1", "2", "3", "4"]);
            assert_eq!(
                device_order_positions("truehdd_router", Some(&router), 4).unwrap(),
                None
            );
            let partly = names(&["FL", "FR", "3", "4"]);
            assert_eq!(
                device_order_positions("sink", Some(&partly), 4).unwrap(),
                None
            );
        }

        /// A device too narrow for the stream is refused, and the message
        /// says by how much.
        #[test]
        fn a_device_with_fewer_channels_is_refused() {
            let stereo = names(&["FL", "FR"]);
            let error = device_order_positions("usb-dac", Some(&stereo), 16).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("usb-dac has 2 channels"), "{message}");
            assert!(message.contains("needs 16"), "{message}");
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", feature = "cpal-check"))]
mod imp {
    use std::sync::atomic::Ordering;

    use anyhow::{Result, anyhow};
    use cpal::traits::{DeviceTrait, HostTrait};

    use super::SyncOutputConfig;
    use crate::host_choice::too_few_channels_message;
    use crate::sync_output::core::OutputCore;
    use crate::sync_output::cpal_adapter::{CpalSyncOutput, StreamWatch, fill_silence, opens};

    /// One thread at a time opens a host and walks its devices: the engine
    /// thread opens outputs while the control thread lists the devices for a
    /// client, and the ASIO and COM layers under cpal are not to be entered
    /// from two threads at once.
    static HOST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn host_lock() -> std::sync::MutexGuard<'static, ()> {
        HOST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The cpal host outputs are opened on.
    struct OutputHost {
        host: cpal::Host,
        /// Its short name (`ASIO`, `WASAPI`, `CoreAudio`), for messages.
        name: &'static str,
        /// What a client shows, with the fallback's reason on Windows.
        label: &'static str,
        /// WASAPI shared mode: the Windows mixer fixes the channel count.
        shared_mode: bool,
        /// The host can open a stream narrower than the device's own width
        /// though it only lists that width (CoreAudio: the output unit takes
        /// a client format with fewer channels and leaves the device's other
        /// ports silent). ASIO and ALSA list every width they can open, so
        /// [`choose_offer`] already picks the narrowest.
        narrows_streams: bool,
    }

    /// A device's name, the one configs and clients name it by: the WASAPI
    /// endpoint's friendly name, the ASIO driver's name, the CoreAudio
    /// device's name (cpal 0.18's `description().name()`, the strings
    /// cpal 0.15's `name()` returned).
    fn device_name(device: &cpal::Device) -> Option<String> {
        device.description().ok().map(|d| d.name().to_owned())
    }

    /// The device a running [`Output`] holds loaded, on a host that loads
    /// one at a time (ASIO).
    struct OpenOutput {
        host: cpal::HostId,
        name: String,
        /// The stream's [`StreamWatch::failed`]: a failed one is not listed.
        failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    static OPEN_OUTPUT: std::sync::Mutex<Option<OpenOutput>> = std::sync::Mutex::new(None);

    fn open_output() -> std::sync::MutexGuard<'static, Option<OpenOutput>> {
        OPEN_OUTPUT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether a stream on `host` keeps its device loaded and the host from
    /// listing the others: ASIO, one driver per process.
    fn holds_device(host: cpal::HostId) -> bool {
        #[cfg(target_os = "windows")]
        {
            host == cpal::HostId::Asio
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = host;
            false
        }
    }

    /// Whether `host` can open `device`'s output in a format the adapter
    /// plays ([`opens`]): not an ASIO driver that offers Float64 only, which
    /// cpal lists and then refuses to open. Other hosts list what they open,
    /// and their devices are not asked for their formats again (the lists
    /// are polled). A device that cannot say what it offers is let through:
    /// opening it says why it cannot play.
    fn host_opens(host: cpal::HostId, device: &cpal::Device) -> bool {
        #[cfg(target_os = "windows")]
        if host == cpal::HostId::Asio {
            return device
                .supported_output_configs()
                .map(|mut ranges| ranges.any(|range| opens(host, range.sample_format())))
                .unwrap_or(true);
        }
        let _ = (host, device);
        true
    }

    /// The device an output with none named opens: the host's default, and
    /// on ASIO, which has none (cpal takes the first driver), the first
    /// driver it can open, as [`device_names`] lists them. One driver is
    /// loaded at a time: `find` drops each refused one before the next.
    fn default_device(host: &cpal::Host) -> Option<cpal::Device> {
        #[cfg(target_os = "windows")]
        if host.id() == cpal::HostId::Asio {
            return host
                .output_devices()
                .ok()?
                .find(|device| host_opens(cpal::HostId::Asio, device));
        }
        host.default_output_device()
    }

    /// The host's output devices by name, one device alive at a time
    /// ([`super::names_one_at_a_time`]: ASIO loads one driver at a time),
    /// with the ASIO driver an output is playing on.
    ///
    /// While a stream holds an ASIO driver loaded, cpal 0.18 stops listing
    /// at the first other driver (0.15 skipped it and went on): the list is
    /// empty unless the open driver sorts first, and an empty ASIO list falls
    /// back to WASAPI. The drivers are then read from the registry, and the
    /// open one is added back. Not once its stream has failed: the device's
    /// return is then told by the list.
    fn device_names(host: &cpal::Host) -> Option<Vec<String>> {
        let host_id = host.id();
        let names = host
            .output_devices()
            .map(|devices| {
                super::names_one_at_a_time(devices, |device| {
                    device_name(device).filter(|_| host_opens(host_id, device))
                })
            })
            .map_err(|e| log::debug!("{:?} host cannot list output devices: {e}", host.id()))
            .ok()?;
        let open = open_output();
        let playing = open
            .as_ref()
            .filter(|open| open.host == host.id() && !open.failed.load(Ordering::Relaxed))
            .map(|open| open.name.as_str());
        // cpal cannot list the other ASIO drivers while one is loaded (with
        // 0.15 it could): their names come from the registry then, which
        // loads none. Those cpal would have skipped (no output, or failing
        // to load) are listed too; opening one says why it cannot play.
        #[cfg(target_os = "windows")]
        let names = if playing.is_some() {
            let mut all = asio_sys::Asio::new().driver_names();
            for name in names {
                if !all.contains(&name) {
                    all.push(name);
                }
            }
            all
        } else {
            names
        };
        Some(super::with_open_device(names, playing))
    }

    /// The ASIO host when it has an output device, else WASAPI in shared
    /// mode (`host_choice::choose_host`, the legacy output's rule). A device
    /// only WASAPI lists selects WASAPI.
    #[cfg(target_os = "windows")]
    fn output_host(requested: Option<&str>) -> Result<OutputHost> {
        use crate::host_choice::HostChoice;

        let (host, choice) = choose_output_host(requested)?;
        if let HostChoice::WasapiFallback(reason) = choice {
            if reason.is_fallback() {
                log::warn!(
                    "ASIO output not used: {}; falling back to WASAPI (shared mode)",
                    reason.describe()
                );
            } else {
                log::info!(
                    "{}: playing it through WASAPI (shared mode)",
                    reason.describe()
                );
            }
        }
        Ok(OutputHost {
            host,
            name: choice.host_name(),
            label: choice.label(),
            shared_mode: matches!(choice, HostChoice::WasapiFallback(_)),
            narrows_streams: false,
        })
    }

    /// [`output_host`]'s choice, and the host it opens, without its log.
    #[cfg(target_os = "windows")]
    fn choose_output_host(
        requested: Option<&str>,
    ) -> Result<(cpal::Host, crate::host_choice::HostChoice)> {
        use crate::host_choice::{HostChoice, choose_host};

        let asio = cpal::host_from_id(cpal::HostId::Asio)
            .map_err(|e| log::debug!("ASIO host not available: {e:?}"))
            .ok();
        let asio_devices = asio.as_ref().and_then(device_names);
        let choice = choose_host(asio_devices.as_deref(), requested, wasapi_device_names);
        let host = match (choice, asio) {
            (HostChoice::Asio, Some(host)) => host,
            (HostChoice::Asio, None) => return Err(anyhow!("ASIO host not available")),
            (HostChoice::WasapiFallback(_), _) => cpal::host_from_id(cpal::HostId::Wasapi)
                .map_err(|e| anyhow!("WASAPI host not available either: {e:?}"))?,
        };
        Ok((host, choice))
    }

    /// The WASAPI host's output device names; none when it cannot be opened.
    #[cfg(target_os = "windows")]
    fn wasapi_device_names() -> Vec<String> {
        cpal::host_from_id(cpal::HostId::Wasapi)
            .ok()
            .as_ref()
            .and_then(device_names)
            .unwrap_or_default()
    }

    #[cfg(target_os = "macos")]
    fn output_host(_requested: Option<&str>) -> Result<OutputHost> {
        Ok(OutputHost {
            host: cpal::default_host(),
            name: "CoreAudio",
            label: "CoreAudio",
            shared_mode: false,
            narrows_streams: true,
        })
    }

    /// `cpal-check` on Linux: cpal's default host there (ALSA).
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    fn output_host(_requested: Option<&str>) -> Result<OutputHost> {
        Ok(OutputHost {
            host: cpal::default_host(),
            name: "ALSA",
            label: "ALSA",
            shared_mode: false,
            narrows_streams: false,
        })
    }

    pub struct Negotiated {
        device: cpal::Device,
        config: cpal::StreamConfig,
        format: cpal::SampleFormat,
        label: &'static str,
        host: cpal::HostId,
        /// The device's name ([`device_name`]).
        name: String,
    }

    impl Negotiated {
        pub fn rate(&self) -> u32 {
            self.config.sample_rate
        }

        pub fn host_label(&self) -> Option<&'static str> {
            Some(self.label)
        }

        pub fn start(self, core: OutputCore) -> Result<Output> {
            let _one_at_a_time = host_lock();
            let watch = StreamWatch::default();
            let stream = CpalSyncOutput::start_watched(
                &self.device,
                self.config,
                self.format,
                core,
                watch.clone(),
            )?;
            let holds = holds_device(self.host);
            if holds {
                *open_output() = Some(OpenOutput {
                    host: self.host,
                    name: self.name,
                    failed: std::sync::Arc::clone(&watch.failed),
                });
            }
            Ok(Output {
                stream: Some(stream),
                watch,
                holds,
            })
        }
    }

    pub struct Output {
        /// Always `Some` until dropped.
        stream: Option<CpalSyncOutput>,
        /// What the stream's error callback reported.
        watch: StreamWatch,
        /// The stream holds its device loaded and is in [`OPEN_OUTPUT`].
        holds: bool,
    }

    impl Drop for Output {
        /// The stream is stopped under the host lock, and only then taken out
        /// of [`OPEN_OUTPUT`]: a listing in between would find the driver
        /// still loaded and not listed.
        fn drop(&mut self) {
            let _one_at_a_time = host_lock();
            drop(self.stream.take());
            if self.holds {
                let mut open = open_output();
                if open
                    .as_ref()
                    .is_some_and(|open| std::sync::Arc::ptr_eq(&open.failed, &self.watch.failed))
                {
                    *open = None;
                }
            }
        }
    }

    impl Output {
        pub fn is_streaming(&self) -> bool {
            !self.watch.failed.load(Ordering::Relaxed)
        }

        pub fn invalidated(&self) -> bool {
            self.watch.invalidated.load(Ordering::Relaxed)
        }

        pub fn holds_device(&self) -> bool {
            self.holds
        }

        /// (A cpal device that cannot be opened fails at `negotiate`.)
        pub fn refusal(&self) -> Option<String> {
            None
        }
    }

    /// One format a device lists: a channel count, a range of rates, a
    /// sample format.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Offer {
        pub channels: u16,
        pub min_rate: u32,
        pub max_rate: u32,
        pub f32: bool,
        /// The sample format's resolution.
        pub bits: u32,
    }

    /// The offer to open and the rate to open it at, for `channels` at
    /// `rate`: among the offers wide enough, the rate asked for when one
    /// has it, else the device's own (`default_rate`) when one has that,
    /// else the nearest one the first of them has; then the narrowest
    /// offer at that rate, in `f32` when there is a choice, else in the
    /// finest resolution. `None` when no offer is wide enough.
    pub(super) fn choose_offer(
        offers: &[Offer],
        channels: u32,
        rate: u32,
        default_rate: Option<u32>,
    ) -> Option<(usize, u32)> {
        let wide = |o: &&Offer| u32::from(o.channels) >= channels;
        let has = |o: &Offer, rate: u32| o.min_rate <= rate && rate <= o.max_rate;
        let any_has = |rate: u32| offers.iter().filter(wide).any(|o| has(o, rate));
        let first = offers.iter().find(wide)?;
        let rate = if any_has(rate) {
            rate
        } else if let Some(own) = default_rate.filter(|own| any_has(*own)) {
            own
        } else {
            rate.clamp(first.min_rate, first.max_rate)
        };
        offers
            .iter()
            .enumerate()
            .filter(|(_, o)| wide(o) && has(o, rate))
            .min_by_key(|(_, o)| (o.channels, !o.f32, std::cmp::Reverse(o.bits)))
            .map(|(index, _)| (index, rate))
    }

    pub fn negotiate(config: &SyncOutputConfig) -> Result<Negotiated> {
        let _one_at_a_time = host_lock();
        let OutputHost {
            host,
            name,
            label,
            shared_mode,
            narrows_streams,
        } = output_host(config.target.as_deref())?;
        let device = match config.target.as_deref() {
            Some(target) => host
                .output_devices()?
                .find(|device| device_name(device).is_some_and(|n| n == target))
                .ok_or_else(|| anyhow!("{name} output device '{target}' not found"))?,
            None => {
                default_device(&host).ok_or_else(|| anyhow!("no default {name} output device"))?
            }
        };
        let device_name = device_name(&device).unwrap_or_default();
        let host_id = host.id();
        let offered: Vec<cpal::SupportedStreamConfigRange> =
            device.supported_output_configs()?.collect();
        // Only formats the adapter plays and the host opens (DSD is not PCM;
        // ASIO refuses Float64): a device whose other ranges are wide enough
        // is played in those.
        let ranges: Vec<_> = offered
            .iter()
            .filter(|r| opens(host_id, r.sample_format()))
            .cloned()
            .collect();
        if ranges.is_empty() && !offered.is_empty() {
            // Each format once: a device lists one range per rate and width.
            let mut formats: Vec<cpal::SampleFormat> = Vec::new();
            for format in offered.iter().map(|r| r.sample_format()) {
                if !formats.contains(&format) {
                    formats.push(format);
                }
            }
            return Err(anyhow!(
                "{name} device '{device_name}' offers no format {name} can play: {formats:?}"
            ));
        }
        let offers: Vec<Offer> = ranges
            .iter()
            .map(|r| Offer {
                channels: r.channels(),
                min_rate: r.min_sample_rate(),
                max_rate: r.max_sample_rate(),
                f32: r.sample_format() == cpal::SampleFormat::F32,
                bits: r.sample_format().bits_per_sample(),
            })
            .collect();
        let default_rate = device.default_output_config().ok().map(|c| c.sample_rate());
        let Some((index, rate)) = choose_offer(&offers, config.channels, config.rate, default_rate)
        else {
            // A device with fewer channels than the output is refused, never
            // played with channels dropped.
            let offered = offers.iter().map(|o| o.channels).max().unwrap_or(0);
            return Err(anyhow!(too_few_channels_message(
                name,
                shared_mode,
                &device_name,
                offered,
                config.channels,
            )));
        };
        let range = &ranges[index];
        if rate != config.rate {
            log::info!(
                "{name} device '{device_name}' does not run at {} Hz: playing at {rate} Hz",
                config.rate
            );
        }
        let format = range.sample_format();
        let mut stream_config = range.with_sample_rate(rate).config();
        let narrow = super::stream_channels(range.channels(), config.channels, narrows_streams);
        if narrow < stream_config.channels {
            // Open no more ports than the layout uses (#886). A device that
            // refuses the narrower stream is played at its own width: the
            // output core zeroes every channel past the layout's.
            let narrowed = cpal::StreamConfig {
                channels: narrow,
                ..stream_config
            };
            match accepts(&device, narrowed, format) {
                Ok(()) => stream_config = narrowed,
                Err(e) => log::warn!(
                    "{name} device '{device_name}' refused a {narrow}-channel stream ({e}): \
                     opening its {} channels, the ones past the layout silent",
                    stream_config.channels
                ),
            }
        }
        log::info!(
            "{label} output on '{device_name}': {} of its {} channels at {rate} Hz, {format:?}",
            stream_config.channels,
            range.channels(),
        );
        Ok(Negotiated {
            format,
            config: stream_config,
            device,
            label,
            host: host_id,
            name: device_name,
        })
    }

    /// Whether `device` opens a stream of `config`: one is built, playing
    /// silence, and dropped at once. Only asked for a width the device does
    /// not list (see `OutputHost::narrows_streams`).
    fn accepts(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        format: cpal::SampleFormat,
    ) -> Result<(), cpal::Error> {
        let silent = move |data: &mut cpal::Data, _: &cpal::OutputCallbackInfo| fill_silence(data);
        let probe = device.build_output_stream_raw(config, format, silent, |_| {}, None)?;
        drop(probe);
        Ok(())
    }

    /// On Windows, every device an open can play, on the host the open would
    /// choose for its name (`host_choice::pickable_devices`): the ASIO
    /// drivers and the WASAPI endpoints, not the host an open with no device
    /// named picks, which is ASIO whenever it has a driver.
    pub fn list_output_devices() -> Vec<(String, String)> {
        let _one_at_a_time = host_lock();
        // Names only: holding the devices would keep the first ASIO driver
        // loaded and hide every other one.
        pickable_devices()
    }

    /// While an ASIO stream plays, [`device_names`] reads the drivers from
    /// the registry, which can name a driver cpal would skip (input only,
    /// Float64 only, failing to load); a WASAPI endpoint of the same name is
    /// then listed as that driver until the stream stops. A name collision
    /// only; the open, made once the stream is closed, still plays the
    /// endpoint.
    #[cfg(target_os = "windows")]
    fn pickable_devices() -> Vec<(String, String)> {
        let asio_devices = cpal::host_from_id(cpal::HostId::Asio)
            .map_err(|e| log::debug!("ASIO host not available: {e:?}"))
            .ok()
            .as_ref()
            .and_then(device_names);
        crate::host_choice::pickable_devices(asio_devices.as_deref(), wasapi_device_names)
    }

    /// One host elsewhere: the one every open plays on.
    #[cfg(not(target_os = "windows"))]
    fn pickable_devices() -> Vec<(String, String)> {
        output_host(None)
            .map_err(|e| log::debug!("listing the output devices: {e:#}"))
            .ok()
            .and_then(|opened| device_names(&opened.host))
            .unwrap_or_default()
            .into_iter()
            .map(|name| (name.clone(), name))
            .collect()
    }

    /// The host an output opened with no device named plays on, without
    /// [`output_host`]'s fallback warning: a listing is not an open.
    #[cfg(target_os = "windows")]
    pub fn output_host_label() -> Option<&'static str> {
        let _one_at_a_time = host_lock();
        choose_output_host(None)
            .ok()
            .map(|(_, choice)| choice.label())
    }

    #[cfg(not(target_os = "windows"))]
    pub fn output_host_label() -> Option<&'static str> {
        let _one_at_a_time = host_lock();
        output_host(None).ok().map(|opened| opened.label)
    }

    /// Asked on every poll of a lost output: the host is chosen as
    /// [`output_host`] chooses it, from the same reports, without its
    /// fallback warning. With no device named, the default device's name, as
    /// [`negotiate`] takes it: a WASAPI default endpoint that changes is seen
    /// changing.
    pub fn output_device_for(target: Option<&str>) -> Option<String> {
        let _one_at_a_time = host_lock();
        match target {
            Some(name) => {
                #[cfg(target_os = "windows")]
                let listed = {
                    let asio_devices = cpal::host_from_id(cpal::HostId::Asio)
                        .ok()
                        .as_ref()
                        .and_then(device_names);
                    crate::host_choice::listed_on_chosen_host(
                        asio_devices.as_deref(),
                        target,
                        wasapi_device_names,
                    )
                };
                #[cfg(not(target_os = "windows"))]
                let listed = output_host(target)
                    .ok()
                    .and_then(|opened| device_names(&opened.host))
                    .is_some_and(|names| crate::host_choice::device_listed(target, &names));
                listed.then(|| name.to_owned())
            }
            None => {
                #[cfg(target_os = "windows")]
                let host = choose_output_host(None).ok()?.0;
                #[cfg(not(target_os = "windows"))]
                let host = output_host(None).ok()?.host;
                default_device(&host).and_then(|device| device_name(&device))
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn offer(channels: u16, min_rate: u32, max_rate: u32, f32: bool) -> Offer {
            Offer {
                channels,
                min_rate,
                max_rate,
                f32,
                bits: if f32 { 32 } else { 16 },
            }
        }

        /// With no `f32` offer, the finest integer one, whatever the order
        /// the device lists them in (an 8-bit one is playable too).
        #[test]
        fn without_f32_the_finest_resolution_is_chosen() {
            let at = |bits| Offer {
                bits,
                ..offer(8, 48_000, 48_000, false)
            };
            let offers = [at(8), at(16), at(24), at(32)];
            assert_eq!(choose_offer(&offers, 8, 48_000, None), Some((3, 48_000)));
            let offers = [at(24), at(8), at(16)];
            assert_eq!(choose_offer(&offers, 8, 48_000, None), Some((0, 48_000)));
            // A float offer still comes first.
            let offers = [at(32), offer(8, 48_000, 48_000, true)];
            assert_eq!(choose_offer(&offers, 8, 48_000, None), Some((1, 48_000)));
        }

        /// The rate asked for when the device has it, on the narrowest
        /// offer wide enough, in `f32` when there is a choice.
        #[test]
        fn the_rate_asked_for_on_the_narrowest_offer() {
            let offers = [
                offer(2, 44_100, 192_000, true),
                offer(16, 44_100, 96_000, false),
                offer(12, 44_100, 96_000, false),
                offer(12, 44_100, 96_000, true),
            ];
            assert_eq!(
                choose_offer(&offers, 12, 48_000, Some(96_000)),
                Some((3, 48_000))
            );
            assert_eq!(choose_offer(&offers, 2, 192_000, None), Some((0, 192_000)));
            assert_eq!(choose_offer(&offers, 14, 48_000, None), Some((1, 48_000)));
        }

        /// A device that does not run at the rate asked for plays at its
        /// own, or at the nearest it has: the output core converts. (The
        /// Windows mixer has one rate; an ASIO device often has one too.)
        #[test]
        fn a_rate_the_device_lacks_becomes_one_it_has() {
            let mixer = [offer(8, 48_000, 48_000, true)];
            assert_eq!(
                choose_offer(&mixer, 6, 44_100, Some(48_000)),
                Some((0, 48_000))
            );
            assert_eq!(choose_offer(&mixer, 6, 96_000, None), Some((0, 48_000)));
            let ranged = [offer(8, 88_200, 192_000, true)];
            assert_eq!(
                choose_offer(&ranged, 8, 44_100, Some(96_000)),
                Some((0, 96_000))
            );
            assert_eq!(
                choose_offer(&ranged, 8, 44_100, Some(32_000)),
                Some((0, 88_200))
            );
        }

        /// Too few channels is no offer at all: nothing is dropped.
        #[test]
        fn a_device_too_narrow_is_refused() {
            let stereo = [offer(2, 44_100, 48_000, true)];
            assert_eq!(choose_offer(&stereo, 6, 48_000, Some(48_000)), None);
            assert_eq!(choose_offer(&[], 2, 48_000, None), None);
        }
    }
}
