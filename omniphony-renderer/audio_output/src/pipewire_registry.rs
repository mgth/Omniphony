//! PipeWire plumbing shared by the output writer and the live-input sinks
//! (`audio_input` builds on this crate): connecting a main loop or a thread
//! loop to the daemon, taking a bounded registry snapshot, and reading the
//! owner of a client.

use anyhow::{Result, anyhow};
use pipewire as pw;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// A loop connected to the PipeWire daemon: the one bootstrap the renderer's
/// PipeWire clients start from (the device list, the sync output, the input
/// sinks). `mainloop` is the loop, a main loop or a thread loop. The context
/// is kept only to hold the connection open; drop the whole struct to
/// disconnect. The core keeps the context alive and the context the loop, so
/// they go in that order however the handles are held.
pub struct Connection<L> {
    pub mainloop: L,
    pub context: pw::context::ContextRc,
    pub core: pw::core::CoreRc,
}

/// A connection on a main loop, which the caller runs on its own thread.
pub type MainLoopConnection = Connection<pw::main_loop::MainLoopRc>;

/// A connection on a thread loop, which runs on a thread of its own once
/// started.
pub type ThreadLoopConnection = Connection<pw::thread_loop::ThreadLoopRc>;

/// `pw::init()`, then a main loop, a context and a core connection on it.
pub fn connect_main_loop() -> Result<MainLoopConnection> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| anyhow!("Failed to create PipeWire main loop: {e:?}"))?;
    connect_on(mainloop)
}

/// `pw::init()`, then a thread loop named `name`, not yet started, and a
/// context and a core connection on it.
///
/// # Safety
///
/// `ThreadLoopRc::new` is `unsafe` without a stated contract (pipewire
/// 0.10). This one is ours, and what the callers rely on: the caller starts
/// and stops the loop on the thread that called this, and keeps the returned
/// connection alive for as long as any object made from its core.
pub unsafe fn connect_thread_loop(name: &str) -> Result<ThreadLoopConnection> {
    pw::init();
    // SAFETY: the contract above, passed on to the caller.
    let thread_loop = unsafe { pw::thread_loop::ThreadLoopRc::new(Some(name), None) }
        .map_err(|e| anyhow!("Failed to create PipeWire thread loop: {e:?}"))?;
    connect_on(thread_loop)
}

/// A context and a core connection on `event_loop`.
fn connect_on<L: pw::loop_::IsLoopRc>(event_loop: L) -> Result<Connection<L>> {
    let context = pw::context::ContextRc::new(&event_loop, None)
        .map_err(|e| anyhow!("Failed to create PipeWire context: {e:?}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| anyhow!("Failed to connect to PipeWire core: {e:?}"))?;
    Ok(Connection {
        mainloop: event_loop,
        context,
        core,
    })
}

/// Take one registry snapshot on `mainloop`: bind the registry, feed every
/// announced global to `on_global`, and return once the daemon has answered
/// a core sync queued after the bind — i.e. once every existing global has
/// been announced. `Ok(false)` when the daemon did not answer within
/// `timeout` (what was announced so far has still been delivered), so a
/// wedged daemon can never hang the caller.
pub fn registry_snapshot<F>(
    mainloop: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    timeout: Duration,
    on_global: F,
) -> Result<bool>
where
    F: Fn(&pw::registry::GlobalObject<&pw::spa::utils::dict::DictRef>) + 'static,
{
    let registry = core
        .get_registry()
        .map_err(|e| anyhow!("Failed to get PipeWire registry: {e:?}"))?;
    // Queued after the registry bind, so its `done` lands after every
    // existing global has been announced.
    let pending = core
        .sync(0)
        .map_err(|e| anyhow!("PipeWire sync failed: {e:?}"))?;

    let done = Rc::new(Cell::new(false));
    let done_for_core = Rc::clone(&done);
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == pending {
                done_for_core.set(true);
            }
        })
        .register();
    let _registry_listener = registry.add_listener_local().global(on_global).register();

    let deadline = Instant::now() + timeout;
    while !done.get() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        let _ = mainloop.loop_().iterate(pipewire::loop_::Timeout::Finite(
            remaining.min(Duration::from_millis(50)),
        ));
    }
    Ok(true)
}

/// A client in the registry. The pid prefers `pipewire.sec.pid`, which the
/// daemon fills from the socket credentials, over the client-declared
/// `application.process.id`; the binary prefers the declared
/// `application.process.binary` over `application.name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientEntry {
    pub id: u32,
    pub pid: Option<u32>,
    pub binary: Option<String>,
}

/// A property value, trimmed, `None` when absent or blank.
pub fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

/// Reads a registry `Client` global.
pub fn client_from_props<'a>(id: u32, get: impl Fn(&str) -> Option<&'a str>) -> ClientEntry {
    let pid = non_empty(get(*pw::keys::SEC_PID))
        .or_else(|| non_empty(get(*pw::keys::APP_PROCESS_ID)))
        .and_then(|v| v.parse().ok());
    let binary = non_empty(get(*pw::keys::APP_PROCESS_BINARY))
        .or_else(|| non_empty(get(*pw::keys::APP_NAME)))
        .map(str::to_owned);
    ClientEntry { id, pid, binary }
}

/// The pid owning the node with `client_id`, when that client is known.
pub fn owner_pid(client_id: Option<u32>, clients: &[ClientEntry]) -> Option<u32> {
    let client_id = client_id?;
    clients
        .iter()
        .find(|client| client.id == client_id)
        .and_then(|client| client.pid)
}
