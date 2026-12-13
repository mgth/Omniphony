//! The orientation characteristic's notifications.

use futures::Stream;

use super::backend::DeviceLink;
use super::tracker::Tracker;

/// One raw notification payload from `a015`.
#[derive(Clone, Debug)]
pub struct Frame {
    pub bytes: Vec<u8>,
}

/// The `a015` notifications of a subscribed [`Tracker`], as its backend's
/// link receives them ([`DeviceLink::frames`]; under BlueZ, from BlueZ
/// alone), and the answer that they are taken: the start command goes after
/// it.
pub fn frames(
    tracker: &Tracker,
    link: &DeviceLink,
) -> (
    impl Stream<Item = Frame> + use<>,
    tokio::sync::oneshot::Receiver<()>,
) {
    link.frames(tracker.notify_char.service_uuid, tracker.notify_char.uuid)
}
