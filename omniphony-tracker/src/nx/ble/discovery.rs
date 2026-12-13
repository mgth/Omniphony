//! Discovery, run on a bus connection of this process's own rather than
//! through btleplug, whose start first powers the controller on: a controller
//! the user switched off stays off ([`Discovery::powered`] tells the caller to
//! skip it). BlueZ keeps one discovery session per client, ended when the
//! client stops it or leaves the bus: this connection is that client, for as
//! long as the process runs.

use std::sync::Arc;
use std::time::Duration;

use dbus::arg::{PropMap, Variant};
use dbus::blocking::SyncConnection;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties as _;

use crate::nx::error::NxError;

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
/// How long BlueZ has to answer one call.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// This process's discovery client. Clones share it.
#[derive(Clone)]
pub struct Discovery {
    bus: Arc<SyncConnection>,
    /// One call at a time, with the drain after it: two at once on the
    /// connection could each take the other's reply.
    one_at_a_time: Arc<std::sync::Mutex<()>>,
}

impl Discovery {
    pub async fn open() -> Result<Self, NxError> {
        let bus = blocking(SyncConnection::new_system).await?;
        Ok(Self {
            bus: Arc::new(bus),
            one_at_a_time: Arc::default(),
        })
    }

    async fn call<T: Send + 'static>(
        &self,
        adapter: &str,
        work: impl FnOnce(dbus::blocking::Proxy<'_, &SyncConnection>) -> Result<T, dbus::Error>
        + Send
        + 'static,
    ) -> Result<T, dbus::Error> {
        let (bus, path) = (Arc::clone(&self.bus), adapter_path(adapter));
        let lock = Arc::clone(&self.one_at_a_time);
        let (answer, answered) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let _one = lock.lock().unwrap_or_else(|e| e.into_inner());
            // Its caller gave up while it waited for its turn: not sent, so
            // it cannot land after a later call (a stop after the next
            // window's start).
            if answer.is_closed() {
                return;
            }
            let result = work(bus.with_proxy(BLUEZ, path, REPLY_TIMEOUT));
            // Nothing else is expected here: what came meanwhile is dropped.
            while bus.channel().pop_message().is_some() {}
            let _ = answer.send(result);
        });
        answered
            .await
            .unwrap_or_else(|_| Err(dbus::Error::new_failed("the call was not made")))
    }

    /// Whether the controller `adapter` (`hci0`) is powered on.
    pub async fn powered(&self, adapter: &str) -> Result<bool, NxError> {
        self.call(adapter, |p| p.get::<bool>(ADAPTER, "Powered"))
            .await
            .map_err(|e| NxError::Bus(e.to_string()))
    }

    /// Start discovering on `adapter`, never powering it on. Already running
    /// for this client, it is kept only when `left_running` says a stop of
    /// this process's failed there: BlueZ's "in progress" alone does not
    /// show a discovery of ours runs, and the window would wait for nothing.
    pub async fn start(&self, adapter: &str, left_running: bool) -> Result<(), NxError> {
        let started = self
            .call(adapter, |p| {
                let mut filter = PropMap::new();
                filter.insert("Transport".into(), Variant(Box::new("auto".to_string())));
                filter.insert("DuplicateData".into(), Variant(Box::new(true)));
                p.method_call::<(), _, _, _>(ADAPTER, "SetDiscoveryFilter", (filter,))?;
                p.method_call::<(), _, _, _>(ADAPTER, "StartDiscovery", ())
            })
            .await;
        match started {
            Ok(()) => Ok(()),
            Err(e) if left_running && e.name() == Some("org.bluez.Error.InProgress") => {
                tracing::debug!("discovery still running from an earlier window: kept");
                Ok(())
            }
            Err(e) => Err(NxError::Bus(format!("starting discovery failed: {e}"))),
        }
    }

    /// Stop this client's discovery on `adapter`. One that is not running
    /// (any more) is stopped.
    pub async fn stop(&self, adapter: &str) -> Result<(), NxError> {
        let stopped = self
            .call(adapter, |p| {
                p.method_call::<(), _, _, _>(ADAPTER, "StopDiscovery", ())
            })
            .await;
        match stopped {
            Ok(()) => Ok(()),
            Err(e) if is_not_running(&e) => Ok(()),
            Err(e) => Err(NxError::Bus(format!("stopping discovery failed: {e}"))),
        }
    }
}

/// BlueZ's answer to a stop from a client that is not discovering, or for an
/// adapter that is gone (its discovery with it).
fn is_not_running(e: &dbus::Error) -> bool {
    match e.name() {
        Some("org.bluez.Error.Failed") => e.message() == Some("No discovery started"),
        Some("org.freedesktop.DBus.Error.UnknownObject" | "org.bluez.Error.NotReady") => true,
        _ => false,
    }
}

fn adapter_path(adapter: &str) -> String {
    format!("/org/bluez/{adapter}")
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, dbus::Error> + Send + 'static,
) -> Result<T, NxError> {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(NxError::Bus(e.to_string())),
        Err(e) => Err(NxError::Bus(e.to_string())),
    }
}
