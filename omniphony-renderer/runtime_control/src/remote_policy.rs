//! What a client on another machine may not do.
//!
//! The control port has no authentication: whoever reaches it drives the
//! engine. It listens on loopback by default; a user who opens it to the
//! network (`render.osc_bind: 0.0.0.0`, for head tracking from a phone or a
//! Studio on another machine) gives remote senders the live controls, never
//! the ones that reach the file system, native code or the process. Before
//! this rule a remote sender could point `render/bridge_paths` at a library
//! it had uploaded through `binaural/hrtf_upload`, then `restart`: the engine
//! loaded it, running the sender's code.
//!
//! [`refusal`] says whether, and why, a control is refused for the [`Role`]
//! of its sender: a client on this machine is [`Role::Local`] and gets
//! everything, an unauthenticated one on another machine is
//! [`Role::Operator`]. The engine's dispatcher asks it before any handler
//! runs; the answer goes back as
//! `/omniphony/state/control_error … not_allowed`. `OSC_PROTOCOL.md`
//! (*Listening address*) lists what it refuses, and the tests below keep the
//! two in step.

use rosc::{OscMessage, OscType};

use renderer::backend_params::{ParamKind, ParamValue};
use renderer::live_params::RendererControl;
use renderer::managed_files::{Store, holds};
use renderer::plugin::{PHANTOM_EXTRACT_ID, PluginKind};

use crate::HostControlHandler;
use crate::osc::{parse_param_value, parse_string_arg};
use crate::osc_contract as c;

/// Controls an operator never gets, whatever their arguments: they name
/// files or native libraries, write files, or stop, restart or reload the
/// engine (a restart is what loads a new bridge).
pub const LOCAL_ONLY_ADDRESSES: &[&str] = &[
    // Native libraries the engine loads, the pipe it reads.
    c::CONTROL_RENDER_BRIDGE_PATH,
    c::CONTROL_RENDER_BRIDGE_PATHS,
    c::CONTROL_RENDER_INPUT_PIPE,
    // A file the engine writes (a script the scriptable backend then runs).
    c::CONTROL_BACKEND_FILE_PUT,
    // A file written into the config directory.
    c::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
    c::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
    c::CONTROL_BINAURAL_HRTF_UPLOAD_END,
    c::CONTROL_LAYOUT_EXPORT,
    // Files written into the engine's stores, and their names.
    c::CONTROL_FILE_UPLOAD_BEGIN,
    c::CONTROL_FILE_UPLOAD_CHUNK,
    c::CONTROL_FILE_UPLOAD_END,
    c::CONTROL_FILE_LIST,
    // Config files written, deleted, renamed, or loaded in place of the
    // running one.
    c::CONTROL_PROFILE_SWITCH,
    c::CONTROL_PROFILE_CREATE,
    c::CONTROL_PROFILE_DELETE,
    c::CONTROL_PROFILE_RENAME,
    c::CONTROL_SAVE_CONFIG,
    c::CONTROL_RELOAD_CONFIG,
    // The process.
    c::CONTROL_RESTART,
    c::CONTROL_QUIT,
    c::CONTROL_YIELD_PORT,
    c::CONTROL_RESUME,
];

/// Live options a remote sender may not write: the file the engine writes
/// its output to (created and truncated), and the backend that writes it.
pub const LOCAL_ONLY_OPTIONS: &[&str] = &["output_file", "output_backend"];

/// Who a control comes from, least trusted first (`docs/remote-control.md`).
/// The engine's transports say which: [`refusal`] only reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// Watches: registration, state, telemetry. No control at all.
    Viewer,
    /// The live controls: gains, positions, the live options, head tracking.
    /// What an unauthenticated sender on another machine is.
    Operator,
    /// An authenticated client on another machine: the operator's controls,
    /// and the ones that save, switch profile, upload into the engine's own
    /// stores, or stop and restart it. Never a path on the engine's machine,
    /// never native code.
    Admin,
    /// A client on the engine's machine: everything.
    Local,
}

impl Role {
    /// The name a client is told (`/omniphony/auth` reply, the pairing file).
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Operator => "operator",
            Role::Admin => "admin",
            Role::Local => "local",
        }
    }

    /// A role a client on another machine can be paired with.
    pub fn parse_remote(name: &str) -> Option<Role> {
        match name.trim().to_ascii_lowercase().as_str() {
            "viewer" => Some(Role::Viewer),
            "operator" => Some(Role::Operator),
            "admin" => Some(Role::Admin),
            _ => None,
        }
    }
}

/// Controls no client on another machine gets, whatever its role: the native
/// libraries the engine loads and the pipe it reads are configuration, set on
/// the machine itself.
pub const NEVER_REMOTE_ADDRESSES: &[&str] = &[
    c::CONTROL_RENDER_BRIDGE_PATH,
    c::CONTROL_RENDER_BRIDGE_PATHS,
    c::CONTROL_RENDER_INPUT_PIPE,
];

/// What a viewer sends: its own subscriptions to telemetry, which change
/// nothing for anyone else.
pub const VIEWER_ADDRESSES: &[&str] = &[
    c::CONTROL_STATE_REFRESH,
    c::CONTROL_METERING,
    c::CONTROL_DIAG_ENABLED,
    c::CONTROL_DEBUG_SPEAKER_GAINTABLE_SUBSCRIBE,
    c::CONTROL_DEBUG_SPEAKER_GAINTABLE_UNSUBSCRIBE,
    c::CONTROL_DEBUG_SPEAKER_GAINTABLE_NACK,
];

/// Why a control from a client of this `role` is refused, or `None` when it
/// may run. `host` is the engine host's control handler: its own addresses
/// are asked of it ([`HostControlHandler::remote_refusal`]).
pub fn refusal(
    msg: &OscMessage,
    role: Role,
    control: &RendererControl,
    host: Option<&dyn HostControlHandler>,
) -> Option<String> {
    let addr = msg.addr.as_str();
    match role {
        Role::Local => None,
        Role::Viewer => (!VIEWER_ADDRESSES.contains(&addr)).then(|| {
            format!("{addr}: refused, this client is paired as a viewer and changes nothing")
        }),
        Role::Operator => {
            if LOCAL_ONLY_ADDRESSES.contains(&addr) {
                return Some(refused(addr));
            }
            names_a_path(msg, control, host, false)
        }
        Role::Admin => {
            if NEVER_REMOTE_ADDRESSES.contains(&addr) {
                return Some(refused(addr));
            }
            names_a_path(msg, control, host, true)
        }
    }
}

/// Why `msg` is refused for naming a file by its path on the engine's
/// machine, or the file the engine writes: what no client on another machine
/// may do, an administrator included. With `store_names`, the administrator's
/// part: a file of one of the engine's own stores, named there
/// (`renderer::managed_files`, a backend's `backend-files` folder), is not a
/// path and may be selected.
fn names_a_path(
    msg: &OscMessage,
    control: &RendererControl,
    host: Option<&dyn HostControlHandler>,
    store_names: bool,
) -> Option<String> {
    let addr = msg.addr.as_str();
    // A store's file is one it holds now: a name missing from it would be
    // looked for in the working directory, and a link may lead anywhere.
    let dir = store_names.then(|| control.stores().dir()).flatten();
    let held = |store: Store, name: &str| holds(dir.as_deref(), store, name);
    for (key, args) in crate::live_control::written_options(msg, host) {
        if option_write_names_a_path(key, args.first(), &held) {
            return Some(refused(&format!("option {key}")));
        }
    }
    if (addr == c::CONTROL_CONFIG_SPEAKERS || addr == c::CONTROL_CONFIG_LAYOUT)
        && json_names_a_correction_filter(msg.args.first(), &held)
    {
        return Some(refused("a correction filter file"));
    }
    if let Some(what) = plugin_param_names_a_file(msg, control, store_names) {
        return Some(refused(&what));
    }
    // The object test's clip is a file the engine reads; clearing it stays
    // open.
    if addr == c::CONTROL_OBJECT_TEST_CLIP
        && matches!(msg.args.first(), Some(OscType::String(path))
            if !path.trim().is_empty() && !held(Store::Clips, path))
    {
        return Some(refused("an object test clip file"));
    }
    host.and_then(|host| host.remote_refusal(addr, msg))
}

/// The refusal's text, naming what was asked.
pub fn refused(what: &str) -> String {
    format!(
        "{what}: refused from another machine (it reaches files, native code or the \
         process; only a client on the engine's machine may send it)"
    )
}

/// Whether writing option `key` with the wire value `value` is for a local
/// client only: an option of [`LOCAL_ONLY_OPTIONS`], or an HRTF / BRIR source
/// that names a file (`sofa:<path>`, `brir:<path>`). The bare selectors
/// (`sofa`, `brir`, which reopen the file a local client chose) stay open.
pub fn option_write_is_local_only(key: &str, value: Option<&OscType>) -> bool {
    option_write_names_a_path(key, value, &|_, _| false)
}

/// [`option_write_is_local_only`], for a client that may name a file the
/// HRTF store holds, as `held` says (`sofa:<name>`, `brir:<name>`).
fn option_write_names_a_path(
    key: &str,
    value: Option<&OscType>,
    held: &dyn Fn(Store, &str) -> bool,
) -> bool {
    if LOCAL_ONLY_OPTIONS.contains(&key) {
        return true;
    }
    if key == "hrir_source" {
        let Some(OscType::String(value)) = value else {
            return false;
        };
        let value = value.trim();
        return ["sofa:", "brir:"].iter().any(|prefix| {
            value
                .get(..prefix.len())
                .filter(|head| head.eq_ignore_ascii_case(prefix))
                .map(|_| value[prefix.len()..].trim())
                .is_some_and(|file| !file.is_empty() && !held(Store::Hrtf, file))
        });
    }
    false
}

/// Whether a `config/speakers` or `config/layout` JSON patch gives a speaker
/// a correction filter file: a non-empty `correctionFilter` anywhere in it.
/// Removing one (`null`, `""`) stays open. A patch that is not JSON names
/// nothing (its handler drops it).
fn json_names_a_correction_filter(
    arg: Option<&OscType>,
    held: &dyn Fn(Store, &str) -> bool,
) -> bool {
    fn walk(value: &serde_json::Value, held: &dyn Fn(Store, &str) -> bool) -> bool {
        match value {
            serde_json::Value::Object(map) => map.iter().any(|(key, value)| {
                (key == "correctionFilter"
                    && value
                        .as_str()
                        .is_some_and(|path| !path.trim().is_empty() && !held(Store::Filters, path)))
                    || walk(value, held)
            }),
            serde_json::Value::Array(items) => items.iter().any(|item| walk(item, held)),
            _ => false,
        }
    }
    let Some(OscType::String(text)) = arg else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(text).is_ok_and(|value| walk(&value, held))
}

/// What a backend, generator or phantom-extraction parameter write names, when
/// the parameter is a file: a `Path` or `File` parameter (the scriptable
/// backend's script), or text for a parameter its plugin does not declare
/// (stored as given, and read by whatever declares it later). Arguments as
/// the handlers read them: `[target?, key, value]`.
fn plugin_param_names_a_file(
    msg: &OscMessage,
    control: &RendererControl,
    store_names: bool,
) -> Option<String> {
    let addr = msg.addr.as_str();
    let (kind, explicit_target) = match addr {
        a if a == c::CONTROL_BACKEND_PARAM => (PluginKind::Backend, true),
        a if a == c::CONTROL_OBJECT_GENERATOR_PARAM => (PluginKind::ObjectGenerator, true),
        a if a == c::CONTROL_PHANTOM_EXTRACT_PARAM => (PluginKind::PhantomExtract, false),
        _ => return None,
    };
    let (target, key, value) = if explicit_target && msg.args.len() >= 3 {
        (
            parse_string_arg(msg.args.first()),
            msg.args.get(1),
            msg.args.get(2),
        )
    } else {
        (None, msg.args.first(), msg.args.get(1))
    };
    let Some(OscType::String(key)) = key else {
        return None;
    };
    let key = key.trim();
    let value = value.and_then(parse_param_value)?;
    let id = match kind {
        PluginKind::Backend => {
            target.unwrap_or_else(|| control.live.read().backend_id().to_string())
        }
        PluginKind::ObjectGenerator => {
            target.unwrap_or_else(|| control.live.read().options.object_generator_id.clone())
        }
        PluginKind::PhantomExtract => PHANTOM_EXTRACT_ID.to_string(),
    };
    let id = id.trim();
    // The generator handler lowercases its keys; look both spellings up.
    let spec = control
        .plugin_param_spec(kind, id, key)
        .or_else(|| control.plugin_param_spec(kind, id, &key.to_ascii_lowercase()));
    // A `File` parameter's bare name is a file of the backend's own store
    // (`renderer::backend_files`); a `Path` parameter is always a path.
    let stored = |value: &ParamValue| {
        store_names
            && matches!(value, ParamValue::Text(name)
                if renderer::managed_files::store_name(name).is_some())
    };
    let names_a_file = match spec {
        Some(spec) => match spec.kind {
            ParamKind::Path => true,
            ParamKind::File { .. } => !stored(&value),
            _ => false,
        },
        None => matches!(value, ParamValue::Text(_)),
    };
    names_a_file.then(|| format!("parameter {id}.{key}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use renderer::test_support::fixture_control;

    fn msg(addr: &str, args: Vec<OscType>) -> OscMessage {
        OscMessage {
            addr: addr.to_string(),
            args,
        }
    }

    fn s(value: &str) -> OscType {
        OscType::String(value.to_string())
    }

    fn refusal(addr: &str, args: Vec<OscType>) -> Option<String> {
        super::refusal(&msg(addr, args), Role::Operator, &fixture_control(), None)
    }

    fn refusal_for(role: Role, addr: &str, args: Vec<OscType>) -> Option<String> {
        super::refusal(&msg(addr, args), role, &fixture_control(), None)
    }

    #[test]
    fn a_local_client_is_refused_nothing() {
        for addr in LOCAL_ONLY_ADDRESSES {
            assert!(
                refusal_for(Role::Local, addr, vec![s("/abs/path")]).is_none(),
                "{addr}"
            );
        }
        assert!(
            refusal_for(
                Role::Local,
                c::CONTROL_OBJECT_TEST_CLIP,
                vec![s("/abs/clip.wav")]
            )
            .is_none()
        );
    }

    #[test]
    fn a_viewer_only_subscribes() {
        for addr in VIEWER_ADDRESSES {
            assert!(
                refusal_for(Role::Viewer, addr, vec![OscType::Int(1)]).is_none(),
                "{addr}"
            );
            assert!(
                !LOCAL_ONLY_ADDRESSES.contains(addr) && c::is_known_control(addr),
                "{addr}"
            );
        }
        for addr in LOCAL_ONLY_ADDRESSES {
            assert!(
                refusal_for(Role::Viewer, addr, Vec::new()).is_some(),
                "{addr}"
            );
        }
        assert!(
            refusal_for(
                Role::Viewer,
                c::CONTROL_REALTIME_MASTER_GAIN,
                vec![OscType::Float(0.5)]
            )
            .is_some()
        );
    }

    #[test]
    fn an_admin_gets_what_saves_and_restarts_but_never_native_code_or_a_path() {
        for addr in LOCAL_ONLY_ADDRESSES {
            let refused = refusal_for(Role::Admin, addr, vec![s("x")]).is_some();
            assert_eq!(refused, NEVER_REMOTE_ADDRESSES.contains(addr), "{addr}");
        }
        assert!(
            refusal_for(
                Role::Admin,
                c::CONTROL_OBJECT_TEST_CLIP,
                vec![s("/abs/clip.wav")]
            )
            .is_some()
        );
        assert!(
            refusal_for(
                Role::Admin,
                c::CONTROL_OPTION,
                vec![s("hrir_source"), s("sofa:/abs/h.sofa")]
            )
            .is_some()
        );
    }

    #[test]
    fn an_admin_names_a_file_of_a_store_and_an_operator_does_not() {
        use renderer::managed_files::{Store, store_dir};
        // An engine whose stores hold the files named below.
        let dir = std::env::temp_dir().join(format!("remote-policy-stores-{}", std::process::id()));
        for (store, name) in [
            (Store::Hrtf, "kemar.sofa"),
            (Store::Hrtf, "room.sofa"),
            (Store::Clips, "voice.wav"),
            (Store::Filters, "left.wav"),
        ] {
            std::fs::create_dir_all(store_dir(&dir, store)).unwrap();
            std::fs::write(store_dir(&dir, store).join(name), b"x").unwrap();
        }
        let control = fixture_control();
        control.set_config_path(dir.join("config.yaml"));
        let refusal_for = |role: Role, addr: &str, args: Vec<OscType>| {
            super::refusal(&msg(addr, args), role, &control, None)
        };
        let cases: Vec<(&str, Vec<OscType>)> = vec![
            (
                c::CONTROL_OPTION,
                vec![s("hrir_source"), s("sofa:kemar.sofa")],
            ),
            (
                c::CONTROL_OPTION,
                vec![s("hrir_source"), s("BRIR:room.sofa")],
            ),
            (c::CONTROL_OBJECT_TEST_CLIP, vec![s("voice.wav")]),
            (
                c::CONTROL_CONFIG_SPEAKERS,
                vec![s(r#"[{"correctionFilter":"left.wav"}]"#)],
            ),
        ];
        for (addr, args) in cases {
            assert!(
                refusal_for(Role::Admin, addr, args.clone()).is_none(),
                "{addr} {args:?}"
            );
            assert!(
                refusal_for(Role::Operator, addr, args.clone()).is_some(),
                "{addr} {args:?}"
            );
        }
        // A name of another store's kind, or anything with a folder in it,
        // is not a store name.
        let paths: Vec<(&str, Vec<OscType>)> = vec![
            (c::CONTROL_OPTION, vec![s("hrir_source"), s("sofa:lib.so")]),
            (
                c::CONTROL_OPTION,
                vec![s("hrir_source"), s("sofa:../kemar.sofa")],
            ),
            (
                c::CONTROL_OPTION,
                vec![s("hrir_source"), s("sofa:C:kemar.sofa")],
            ),
            (c::CONTROL_OBJECT_TEST_CLIP, vec![s("clips/voice.wav")]),
            (
                c::CONTROL_CONFIG_SPEAKERS,
                vec![s(r#"[{"correctionFilter":"/etc/left.wav"}]"#)],
            ),
            // A store name the store does not hold: the engine would look
            // for it in its working directory.
            (
                c::CONTROL_OPTION,
                vec![s("hrir_source"), s("sofa:missing.sofa")],
            ),
            (c::CONTROL_OBJECT_TEST_CLIP, vec![s("missing.wav")]),
            (
                c::CONTROL_CONFIG_SPEAKERS,
                vec![s(r#"[{"correctionFilter":"right.wav"}]"#)],
            ),
            // Held, but by another store.
            (c::CONTROL_OBJECT_TEST_CLIP, vec![s("left.wav")]),
        ];
        for (addr, args) in paths {
            assert!(
                refusal_for(Role::Admin, addr, args.clone()).is_some(),
                "{addr} {args:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_no_remote_client_gets_is_part_of_what_an_operator_is_refused() {
        for addr in NEVER_REMOTE_ADDRESSES {
            assert!(LOCAL_ONLY_ADDRESSES.contains(addr), "{addr}");
        }
    }

    #[test]
    fn roles_are_ordered_and_named() {
        assert!(
            Role::Viewer < Role::Operator
                && Role::Operator < Role::Admin
                && Role::Admin < Role::Local
        );
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            assert_eq!(Role::parse_remote(role.as_str()), Some(role));
        }
        assert_eq!(Role::parse_remote("local"), None);
    }

    #[test]
    fn controls_reaching_files_code_or_the_process_are_refused_whatever_their_arguments() {
        for addr in LOCAL_ONLY_ADDRESSES {
            assert!(refusal(addr, Vec::new()).is_some(), "{addr}");
            assert!(refusal(addr, vec![s("x")]).is_some(), "{addr}");
        }
    }

    /// The remote-code chain this module exists for: each step is refused.
    #[test]
    fn a_remote_sender_cannot_load_a_library() {
        assert!(refusal(c::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN, vec![s("x.sofa")]).is_some());
        assert!(refusal(c::CONTROL_RENDER_BRIDGE_PATHS, vec![s("/tmp/x.so")]).is_some());
        assert!(
            refusal(
                c::CONTROL_RENDER_BRIDGE_PATH,
                vec![s(r"\\host\share\x.dll")]
            )
            .is_some()
        );
        assert!(refusal(c::CONTROL_SAVE_CONFIG, Vec::new()).is_some());
        assert!(refusal(c::CONTROL_RESTART, Vec::new()).is_some());
        assert!(refusal(c::CONTROL_RELOAD_CONFIG, Vec::new()).is_some());
    }

    #[test]
    fn the_hrir_source_is_refused_only_when_it_names_a_file() {
        let hrir = |value: &str| {
            [
                refusal(c::CONTROL_OPTION, vec![s("hrir_source"), s(value)]),
                refusal(c::CONTROL_BINAURAL_HRIR_SOURCE, vec![s(value)]),
                refusal(
                    c::CONTROL_OPTIONS,
                    vec![s("binaural_mode"), s("direct"), s("hrir_source"), s(value)],
                ),
            ]
        };
        for named in [
            "sofa:/etc/x.sofa",
            "BRIR:/srv/room.sofa",
            " sofa: C:\\x.sofa",
        ] {
            assert!(hrir(named).iter().all(Option::is_some), "{named}");
        }
        for open in [
            "saf",
            "sofa",
            "brir",
            "sofa:",
            "synthetic",
            "pinna:pbnh:100:100",
        ] {
            assert!(hrir(open).iter().all(Option::is_none), "{open}");
        }
    }

    #[test]
    fn correction_filter_files_are_refused_and_their_removal_is_not() {
        let speakers = |json: &str| refusal(c::CONTROL_CONFIG_SPEAKERS, vec![s(json)]);
        assert!(
            speakers(r#"{"speakerEdits":[{"id":0,"correctionFilter":"/dev/zero"}]}"#).is_some()
        );
        assert!(speakers(r#"{"speakerEdits":[{"id":0,"correctionFilter":null}]}"#).is_none());
        assert!(speakers(r#"{"speakerEdits":[{"id":0,"correctionFilter":""}]}"#).is_none());
        assert!(speakers(r#"{"speakerEdits":[{"id":0,"delayMs":3}]}"#).is_none());
        let layout = r#"{"replaceLayout":{"speakers":[{"name":"L","correctionFilter":"l.wav"}]}}"#;
        assert!(refusal(c::CONTROL_CONFIG_LAYOUT, vec![s(layout)]).is_some());
    }

    #[test]
    fn file_parameters_are_refused_and_the_others_are_not() {
        let control = fixture_control();
        let backend_param = |args: Vec<OscType>| {
            super::refusal(
                &msg(c::CONTROL_BACKEND_PARAM, args),
                Role::Operator,
                &control,
                None,
            )
        };
        // A parameter no plugin declares, given text: refused.
        assert!(backend_param(vec![s("nobody"), s("path"), s("/tmp/x.lua")]).is_some());
        // A number for an undeclared one is not a file.
        assert!(backend_param(vec![s("nobody"), s("gain"), OscType::Float(0.5)]).is_none());
    }

    /// A host declaring the audio output's string options, as `host_audio`.
    struct OutputHost;

    impl HostControlHandler for OutputHost {
        fn handle(&self, _addr: &str, _msg: &OscMessage) -> Option<crate::osc::ControlEffects> {
            None
        }
        fn extend_snapshot(&self) -> Vec<rosc::OscPacket> {
            Vec::new()
        }
        fn amend_saved_config(&self, _render: &mut renderer::config::RenderConfig) {}
        fn option_kind(&self, key: &str) -> Option<renderer::options::OptionKind> {
            ["output_file", "output_backend", "output_device"]
                .contains(&key)
                .then_some(renderer::options::OptionKind::Str)
        }
    }

    #[test]
    fn the_output_file_and_backend_are_refused_through_the_generic_setters() {
        let control = fixture_control();
        let with_host = |addr: &str, args: Vec<OscType>| {
            super::refusal(
                &msg(addr, args),
                Role::Operator,
                &control,
                Some(&OutputHost),
            )
        };
        assert!(
            with_host(
                c::CONTROL_OPTION,
                vec![s("output_file"), s("/home/u/.bashrc")]
            )
            .is_some()
        );
        assert!(
            with_host(
                c::CONTROL_OPTIONS,
                vec![
                    s("output_device"),
                    s("hw:0"),
                    s("output_backend"),
                    s("file")
                ]
            )
            .is_some()
        );
        assert!(with_host(c::CONTROL_OPTION, vec![s("output_device"), s("hw:0")]).is_none());
    }

    #[test]
    fn object_test_clip_files_are_refused_and_clearing_is_not() {
        assert!(refusal(c::CONTROL_OBJECT_TEST_CLIP, vec![s("/dev/zero")]).is_some());
        assert!(refusal(c::CONTROL_OBJECT_TEST_CLIP, vec![s("  ")]).is_none());
        assert!(refusal(c::CONTROL_OBJECT_TEST_CLIP, Vec::new()).is_none());
    }

    #[test]
    fn live_controls_stay_open_to_the_network() {
        assert!(refusal(c::CONTROL_GAIN, vec![OscType::Float(0.5)]).is_none());
        assert!(refusal(c::CONTROL_HEAD_RECENTER, Vec::new()).is_none());
        assert!(refusal(c::CONTROL_HEAD_QUAT, vec![OscType::Float(1.0); 4]).is_none());
        assert!(refusal(c::CONTROL_BACKEND_FILE_LIST, Vec::new()).is_none());
        assert!(refusal(c::CONTROL_OPTION, vec![s("binaural_mode"), s("direct")]).is_none());
    }
}
