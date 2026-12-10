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
/// watch of its device, from BlueZ alone ([`DeviceLink::frames`]).
pub fn frames(tracker: &Tracker, link: &DeviceLink) -> impl Stream<Item = Frame> + use<> {
    link.frames(tracker.notify_char.service_uuid, tracker.notify_char.uuid)
}
