//! Process-wide shutdown request: Ctrl-C / SIGINT / SIGTERM, stdin EOF (the
//! engine keeps the write end of the child's stdin, so its death closes it),
//! or a dead stdout. The sources poll it at least every few hundred ms.

use std::io::Read as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tracing::{debug, warn};

#[derive(Clone, Default)]
pub struct Shutdown(Arc<AtomicBool>);

impl Shutdown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Request shutdown on Ctrl-C, SIGINT and SIGTERM (console close on
    /// Windows).
    pub fn install_signal_handler(&self) {
        let me = self.clone();
        if let Err(e) = ctrlc::set_handler(move || me.request()) {
            warn!("cannot install the signal handler: {e}");
        }
    }

    /// Background thread: drain stdin and request shutdown when it reaches
    /// EOF (or fails). Input lines are ignored.
    pub fn watch_stdin_eof(&self) {
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("stdin-eof".into())
            .spawn(move || {
                let mut stdin = std::io::stdin().lock();
                let mut buf = [0_u8; 256];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            debug!("stdin read failed: {e}");
                            break;
                        }
                    }
                }
                debug!("stdin closed — shutting down");
                me.request();
            });
        if let Err(e) = spawned {
            warn!("cannot watch stdin: {e}");
        }
    }
}
