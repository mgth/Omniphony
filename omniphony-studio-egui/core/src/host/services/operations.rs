//! Bounded user-triggered host work. Drawing can submit one operation and read
//! its result; DNS, files and service-manager processes run on the worker.

use crate::host::commands::{SharedState, app, orender};
use std::sync::{
    Arc,
    mpsc::{Receiver, TryRecvError},
};

pub enum Action {
    Refresh,
    Connect {
        host: String,
        port: u16,
    },
    /// Pair with the engine a pairing link names, then connect to it.
    Pair {
        link: String,
    },
    /// Forget the pairing with the engine Studio is pointed at.
    ForgetPairing,
    /// Forget the engine recorded under this name at the address Studio is
    /// pointed at (several were last reached there).
    ForgetPairingNamed {
        host: String,
        port: u16,
    },
    Launch,
    /// Quit the renderer this Studio launched and launch it again, so a
    /// rebuilt binary is the one running.
    Restart,
    Stop,
    InstallService,
    RestartService,
    UninstallService,
    RestartPipewire,
}

struct Completion {
    result: Result<(), String>,
    status: Option<Result<orender::OrenderServiceStatus, String>>,
    /// A pairing done: the host and port Studio now connects to.
    paired: Option<(String, u16)>,
}

#[derive(Default)]
pub struct Operations {
    pending: Option<Receiver<Completion>>,
    /// The pending operation launches a renderer.
    launching: bool,
    pub status: Option<Result<orender::OrenderServiceStatus, String>>,
    pub error: Option<String>,
    /// The engine a pairing just connected to (host, port), for the
    /// connection form to show and connect to next; taken by the panel.
    pub paired: Option<(String, u16)>,
}

impl Operations {
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether the operation under way launches a renderer: what the "Start
    /// the audio engine" button shows as starting before the child exists.
    pub fn launching(&self) -> bool {
        self.pending() && self.launching
    }

    pub fn request(&mut self, state: &Arc<SharedState>, action: Action) -> bool {
        if self.pending() {
            return false;
        }
        self.error = None;
        self.launching = matches!(action, Action::Launch | Action::Restart);
        let host = state.clone();
        self.pending = Some(super::jobs::run(state, move || {
            let refresh = !matches!(
                &action,
                Action::Connect { .. }
                    | Action::Pair { .. }
                    | Action::ForgetPairing
                    | Action::ForgetPairingNamed { .. }
            );
            let pairing = matches!(&action, Action::Pair { .. });
            let result = execute(&host, action);
            let paired = (pairing && result.is_ok()).then(|| {
                let config = host.config.snapshot();
                (config.host, config.osc_rx_port)
            });
            if let Err(error) = &result {
                app::push_log(&host, "error", "host", error.clone());
            }
            Completion {
                result,
                status: refresh.then(orender::get_orender_service_status),
                paired,
            }
        }));
        true
    }

    /// The action that restarts the local renderer, when Studio manages it:
    /// the one it launched, else the OS service once its status says it runs.
    /// `None` for a renderer started some other way, or on another machine.
    pub fn restart_action(&self, state: &SharedState) -> Option<Action> {
        if !crate::host::capabilities::ActionPolicy::of(state).manage_process {
            None
        } else if orender::launched_renderer_running(state) {
            Some(Action::Restart)
        } else if self
            .status
            .as_ref()
            .is_some_and(|status| status.as_ref().is_ok_and(|s| s.running))
        {
            Some(Action::RestartService)
        } else {
            None
        }
    }

    pub fn poll(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        match pending.try_recv() {
            Ok(done) => {
                self.pending = None;
                self.error = done.result.err();
                if done.paired.is_some() {
                    self.paired = done.paired;
                }
                if let Some(status) = done.status {
                    self.status = Some(status);
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.error = Some("Host worker disconnected".into());
            }
            Err(TryRecvError::Empty) => {}
        }
    }
}

fn execute(state: &SharedState, action: Action) -> Result<(), String> {
    match action {
        Action::Refresh => Ok(()),
        Action::Connect { host, port } => {
            app::connect_to(state, &host, port)?;
            let metering = state.read().app.osc_metering_enabled.unwrap_or(0) != 0;
            state.config.update(|config| {
                config.host = host.trim().to_owned();
                config.osc_rx_port = port;
                config.osc_metering_enabled = metering;
            })
        }
        Action::Pair { link } => crate::host::commands::remote::pair(state, &link),
        Action::ForgetPairing => crate::host::commands::remote::forget(state),
        Action::ForgetPairingNamed { host, port } => {
            crate::host::commands::remote::forget_named(state, &host, port)
        }
        Action::Stop => {
            orender::stop_orender(state);
            Ok(())
        }
        Action::RestartService => orender::restart_orender_service(),
        Action::UninstallService => orender::uninstall_orender_service(&state.paths),
        Action::RestartPipewire => orender::restart_pipewire_services(),
        action @ (Action::Launch | Action::Restart | Action::InstallService) => {
            let config = state.config.snapshot();
            let paths = &state.paths;
            let result = match action {
                Action::Restart => orender::restart_launched_renderer(
                    paths,
                    state,
                    config.host,
                    config.osc_rx_port,
                    config.osc_port,
                ),
                Action::Launch => orender::launch_orender(
                    paths,
                    state,
                    config.host,
                    config.osc_rx_port,
                    config.osc_port,
                    None,
                    None,
                ),
                _ => orender::install_orender_service(
                    paths,
                    state,
                    config.host,
                    config.osc_rx_port,
                    config.osc_port,
                    None,
                    None,
                ),
            }?;
            app::push_log(state, "info", "host", result.to_string());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_work_never_blocks_polling_or_accepts_a_duplicate() {
        let state = Arc::new(crate::host::commands::tests::state());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut operations = Operations {
            pending: Some(rx),
            ..Default::default()
        };
        operations.poll();
        assert!(operations.pending());
        assert!(!operations.request(&state, Action::Refresh));
        tx.send(Completion {
            result: Err("failed".into()),
            status: None,
            paired: None,
        })
        .unwrap();
        operations.poll();
        assert!(!operations.pending());
        assert_eq!(operations.error.as_deref(), Some("failed"));
        assert_eq!(operations.paired, None);
    }

    /// A pairing done hands the form the engine it connected to, until
    /// the form takes it, whichever poll received it.
    #[test]
    fn a_pairing_hands_back_the_engine_it_connected_to() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut operations = Operations {
            pending: Some(rx),
            ..Default::default()
        };
        tx.send(Completion {
            result: Ok(()),
            status: None,
            paired: Some(("htpc.local".into(), 9000)),
        })
        .unwrap();
        operations.poll();
        operations.poll();
        assert_eq!(operations.paired.take(), Some(("htpc.local".into(), 9000)));
    }
}
