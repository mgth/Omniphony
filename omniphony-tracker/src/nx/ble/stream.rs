//! The orientation characteristic's notifications.

use futures::Stream;

use super::device::Tracker;
use super::link::DeviceLink;

/// One raw notification payload from `a015`.
#[derive(Clone, Debug)]
pub struct Frame {
    pub bytes: Vec<u8>,
}

/// The `a015` notifications of a subscribed [`Tracker`], received by the
/// watch of its device, from BlueZ alone ([`DeviceLink::frames`]), and the
/// answer that they are taken: the start command goes after it.
pub fn frames(
    tracker: &Tracker,
    link: &DeviceLink,
) -> (
    impl Stream<Item = Frame> + use<>,
    tokio::sync::oneshot::Receiver<()>,
) {
    link.frames(tracker.notify_char.service_uuid, tracker.notify_char.uuid)
}
