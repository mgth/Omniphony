//! The raw notification stream for the orientation characteristic.

use btleplug::api::Peripheral as _;
use btleplug::platform::Peripheral;
use futures::{Stream, StreamExt};
use uuid::Uuid;

use super::device::Tracker;
use crate::nx::error::NxError;

/// One raw notification payload from `a015`.
#[derive(Clone, Debug)]
pub struct Frame {
    pub bytes: Vec<u8>,
}

/// Subscribe to `peripheral`'s notifications and yield only payloads on
/// `notify_uuid`.
pub async fn frames_on(
    peripheral: &Peripheral,
    notify_uuid: Uuid,
) -> Result<impl Stream<Item = Frame>, NxError> {
    let notifications = peripheral.notifications().await?;

    let stream = notifications.filter_map(move |vn| async move {
        if vn.uuid == notify_uuid {
            Some(Frame { bytes: vn.value })
        } else {
            None
        }
    });
    Ok(stream)
}

/// Yield only `a015` payloads from a started [`Tracker`].
pub async fn frames(tracker: &Tracker) -> Result<impl Stream<Item = Frame>, NxError> {
    frames_on(&tracker.peripheral, tracker.notify_char.uuid).await
}
