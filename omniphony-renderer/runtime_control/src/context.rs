use std::sync::Arc;

use renderer::live_params::RendererControl;

/// Per-message context for the core OSC dispatch (`apply_simple_osc_control`).
/// The audio-free core only needs the renderer control; audio-output/audio-input
/// live in `host_audio::HostAudio` and reach the OSC server via
/// [`crate::HostControlHandler`].
#[derive(Clone)]
pub struct RuntimeControlContext {
    pub renderer: Arc<RendererControl>,
    /// Whether the message comes from a client on this machine. A write to a
    /// [`LOCAL_ONLY`] option from anywhere else is refused. `false` unless
    /// the transport says otherwise ([`Self::with_local_caller`]): a context
    /// that does not know where a message came from treats it as remote.
    ///
    /// [`LOCAL_ONLY`]: renderer::options::OptionFlags::LOCAL_ONLY
    pub local_caller: bool,
}

impl RuntimeControlContext {
    pub fn new(renderer: Arc<RendererControl>) -> Self {
        Self {
            renderer,
            local_caller: false,
        }
    }

    /// The context of a message whose sender's locality the transport knows.
    pub fn with_local_caller(mut self, local_caller: bool) -> Self {
        self.local_caller = local_caller;
        self
    }
}
