//! A question on screen about the current profile: discard its edits, clear its
//! placement, overwrite its delays.
//!
//! The answer is about the renderer session and profile that were asked about.
//! Once another client switches to another profile, or the renderer changes, the
//! question goes away rather than be answered for a profile nobody asked about.

use crate::host::commands::SharedState;
use crate::host::commands::layout_io::SessionToken;

#[derive(Clone, Debug)]
pub struct Asked<T> {
    about: T,
    context: SessionToken,
}

impl<T: Clone> Asked<T> {
    pub fn new(host: &SharedState, about: T) -> Self {
        Self {
            about,
            context: SessionToken::new(host),
        }
    }

    /// What `question` is about, while it is still about the current profile;
    /// otherwise the question is withdrawn.
    pub fn current(question: &mut Option<Self>, host: &SharedState) -> Option<T> {
        if question.as_ref()?.context.is_current(host) {
            return question.as_ref().map(|asked| asked.about.clone());
        }
        *question = None;
        withdrawn(host);
        None
    }

    /// The answer was yes: `act`, unless the profile changed since the
    /// question was drawn. Either way, it is answered.
    pub fn accept(question: &mut Option<Self>, host: &SharedState, act: impl FnOnce(T)) {
        if let Some(asked) = question.take() {
            let done = asked.context.with_current(host, || act(asked.about));
            if done.is_none() {
                withdrawn(host);
            }
        }
    }
}

/// Said in the log: a question that goes away by itself, or a yes that does
/// nothing, would look like a fault.
fn withdrawn(host: &SharedState) {
    crate::host::commands::app::push_log(
        host,
        "warn",
        "studio",
        "Question withdrawn: the renderer session or profile changed, or a connection is under way"
            .to_owned(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_question_is_withdrawn_with_the_profile_it_is_about() {
        let live = Arc::new(Mutex::new(crate::osc::dispatch::Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (tx, _rx) = std::sync::mpsc::channel();
        let host = SharedState::new(
            live.clone(),
            tx,
            "/nonexistent/omniphony-studio-test".into(),
            0,
            crate::host::commands::HostPaths::default(),
            crate::osc::OscStats::new(),
            Arc::new(|| {}),
        );
        let run = |profile: &str| live.lock().unwrap().app.active_profile = Some(profile.into());
        run("A");
        let mut question = Some(Asked::new(&host, "delays"));
        assert_eq!(Asked::current(&mut question, &host), Some("delays"));
        let mut done = false;
        Asked::accept(&mut question.clone(), &host, |_| done = true);
        assert!(done, "answered in its own profile");

        // The listener announces B between the drawing and the click.
        run("B");
        Asked::accept(&mut question.clone(), &host, |_| panic!("answered for B"));
        assert_eq!(Asked::current(&mut question, &host), None);
        assert!(question.is_none(), "and B is not asked");
        assert_eq!(host.read().log.len(), 2, "each time, the log says why");
        run("A");
        assert_eq!(Asked::current(&mut question, &host), None);
    }
}
