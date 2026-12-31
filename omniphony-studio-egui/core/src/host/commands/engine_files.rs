//! Files the engine reads, chosen in Studio: a path when Studio and the
//! engine share a file system, an upload into one of the engine's stores
//! when they do not (`docs/remote-control.md`, part A).
//!
//! The engine keeps `hrtf/`, `filters/` and `clips/` under its config
//! directory and takes a bare file name wherever it takes a path. So a file
//! picked here for an engine on another machine is sent whole
//! (`/control/file/upload/*`), then named: by its own name tagged with where
//! it is on this machine ([`store_name`]), so files of the same name from
//! different folders never replace one another in a store.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rosc::OscType;

use super::{OscControlMsg, SharedState, send_control};
use crate::osc::issued::Mark;
use crate::osc::{Setting, Ticket, UploadFate};
use crate::osc_contract;

/// One of the engine's stores, by its name on the wire.
pub const STORE_HRTF: &str = "hrtf";
pub const STORE_FILTERS: &str = "filters";
pub const STORE_CLIPS: &str = "clips";

/// Upload chunk over datagrams: well under a UDP payload.
const DATAGRAM_CHUNK: usize = 32 * 1024;
/// Upload chunk over a stream: a few large packets, under its packet bound
/// (`osc_contract::stream::MAX_PACKET`).
const STREAM_CHUNK: usize = 512 * 1024;
/// How long an upload waits for the listener to make room before it gives up.
const PATIENCE: Duration = Duration::from_secs(10);

/// The probe the engine advertises in its capabilities (`locality`): its
/// path and token, when they have the engine's form. Parsed only: nothing is
/// opened here.
pub fn locality_probe(caps: &serde_json::Value) -> Option<(String, String)> {
    let locality = caps.get("locality")?;
    let path = locality.get("path")?.as_str()?;
    let token = locality.get("token")?.as_str()?;
    Some((path.to_owned(), token.to_owned()))
}

/// The length of the engine's token: 32 lowercase hex digits.
const TOKEN_LEN: usize = 32;

/// Whether `path` names a probe file the engine writes: an absolute path on
/// a local disk, with nothing that leaves a folder, whose file name is the
/// engine's (`omniphony-engine-<pid>-<token>.locality`, or
/// `omniphony-engine-<pid>.locality` from an earlier release). A path from the network is
/// never opened otherwise: on Windows a `\\host\share` path would have
/// this machine authenticate to that host.
fn is_probe_path(path: &Path) -> bool {
    use std::path::Component;
    #[cfg(windows)]
    use std::path::Prefix;
    // A leading double separator names a network host on Windows, and is
    // left to the system's reading elsewhere: never taken.
    let text = path.to_string_lossy();
    if text.starts_with("//") || text.starts_with(r"\\") {
        return false;
    }
    let mut components = path.components();
    let rooted = match components.next() {
        #[cfg(windows)]
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            // A drive letter that is a fixed local disk: a mapped network
            // drive (or a removable or virtual one) is never looked into,
            // so that nothing the peer names reaches the network.
            Prefix::Disk(letter) => {
                is_fixed_drive(letter) && matches!(components.next(), Some(Component::RootDir))
            }
            _ => false,
        },
        #[cfg(not(windows))]
        Some(Component::RootDir) => true,
        _ => false,
    };
    rooted
        && components.all(|c| matches!(c, Component::Normal(_)))
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("omniphony-engine-"))
            .and_then(|rest| rest.strip_suffix(".locality"))
            .is_some_and(is_probe_stem)
}

/// `<pid>` or `<pid>-<token>`: digits, then 32 lowercase hex digits.
fn is_probe_stem(stem: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match stem.split_once('-') {
        None => digits(stem),
        Some((pid, token)) => {
            digits(pid)
                && token.len() == TOKEN_LEN
                && token
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }
    }
}

/// Whether drive `letter` (`b'C'`) is a fixed local disk, as the system's
/// own table of drives says (no access to the drive itself).
#[cfg(windows)]
fn is_fixed_drive(letter: u8) -> bool {
    const DRIVE_FIXED: u32 = 3;
    let root: Vec<u16> = [letter as u16, b':' as u16, b'\\' as u16, 0].to_vec();
    unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

/// Whether the probe file at `path` holds `token`: a regular file (not a
/// link, a pipe or a device) of exactly the token's length, opened without
/// waiting on anything. `false` for anything that is not the engine's form.
pub fn probe_reads_back(path: &str, token: &str) -> bool {
    let path = Path::new(path);
    if token.len() != TOKEN_LEN
        || !token.bytes().all(|b| b.is_ascii_hexdigit())
        || !is_probe_path(path)
    {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() != TOKEN_LEN as u64 {
        return false;
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut found = Vec::new();
    let read = options.open(path).and_then(|file| {
        if !file.metadata()?.file_type().is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        file.take(TOKEN_LEN as u64 + 1).read_to_end(&mut found)
    });
    read.is_ok() && found == token.as_bytes()
}

/// Whether the engine takes a path from this Studio at all: only from its
/// local role, an unauthenticated connection from its own machine. Never
/// over an authenticated link (paired, or still open after Forget), nor to
/// an address that is not loopback, whose raw datagrams the engine gives
/// the operator role even when it is this machine.
fn local_role(state: &SharedState) -> bool {
    let target = *state.stats.target.lock().unwrap();
    target.is_some_and(|target| super::remote::target_on_this_machine(state, target))
        && state.stats.remote.session().role.is_none()
}

/// Whether a path chosen here can be handed to the engine as it is: never
/// to a paired engine (its authenticated link takes no path from any
/// role but the engine's own machine's local connection: Studio uploads);
/// otherwise the engine's own proof when it gives one, read here once per
/// capabilities, never under the model's lock; failing that its address,
/// as before. May read the probe: off the UI thread, or see
/// [`engine_shares_files_now`].
pub fn engine_shares_files(state: &SharedState) -> bool {
    if !local_role(state) {
        return false;
    }
    let (known, probe) = {
        let inner = state.inner.lock().unwrap();
        (inner.engine_shares_files, inner.locality_probe.clone())
    };
    if let Some(shares) = known {
        return shares;
    }
    if let Some((path, token)) = probe {
        let shares = probe_reads_back(&path, &token);
        let mut inner = state.inner.lock().unwrap();
        // Kept only if the capabilities did not change meanwhile.
        if inner.locality_probe.as_ref() == Some(&(path, token)) {
            inner.engine_shares_files = Some(shares);
        }
        return shares;
    }
    true
}

/// [`engine_shares_files`], reading nothing on the calling thread: what
/// draw code asks before offering a file picker, and what a picked path is
/// checked against before it is sent. While the engine's probe has not
/// been read yet, no (an upload, or no picker); the read is started on a
/// worker then, and the UI woken when its answer is in.
pub fn engine_shares_files_now(state: &SharedState) -> bool {
    if !local_role(state) {
        return false;
    }
    let mut inner = state.inner.lock().unwrap();
    if let Some(shares) = inner.engine_shares_files {
        return shares;
    }
    let Some(probe) = inner.locality_probe.clone() else {
        return true;
    };
    if inner.locality_check.as_ref() != Some(&probe) {
        inner.locality_check = Some(probe.clone());
        drop(inner);
        let live = Arc::clone(&state.inner);
        let wake = state.waker.clone();
        let started = state.jobs_start(move || {
            let shares = probe_reads_back(&probe.0, &probe.1);
            let mut inner = live.lock().unwrap();
            if inner.locality_probe.as_ref() == Some(&probe) {
                inner.engine_shares_files = Some(shares);
            }
            if inner.locality_check.as_ref() == Some(&probe) {
                inner.locality_check = None;
            }
            drop(inner);
            wake();
        });
        if started.is_err() {
            // Shutting down: asked again next time, if there is one.
            state.inner.lock().unwrap().locality_check = None;
        }
    }
    false
}

/// Whether a file picked here can reach the engine at all: by its path, or
/// uploaded into a store, which an engine from contract revision 13 has.
pub fn can_use_picked_files(state: &SharedState) -> bool {
    engine_shares_files_now(state)
        || state
            .inner
            .lock()
            .unwrap()
            .app
            .producer_capabilities
            .as_ref()
            .and_then(|caps| caps.get("contractRevision"))
            .and_then(serde_json::Value::as_u64)
            .is_some_and(|revision| revision >= 13)
}

/// What a picked file is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileUse {
    /// The clip the object test plays.
    ObjectClip,
    /// A speaker's room correction filter.
    /// The speaker it was picked for, and the names of all of them then: rows
    /// can be moved or removed while the file dialog is open or the file is
    /// sent. So can its filter: `replaces` is the unsaved measured one shown
    /// then.
    CorrectionFilter {
        speaker: i32,
        rows: Vec<String>,
        replaces: Option<crate::model::app_state::MeasuredFilterId>,
    },
    /// A room response set (BRIR).
    Brir,
}

impl FileUse {
    /// The setting the file is chosen for.
    pub fn setting(&self) -> Setting {
        match self {
            FileUse::ObjectClip => Setting::ObjectClip,
            FileUse::CorrectionFilter { speaker, .. } => Setting::CorrectionFilter(*speaker),
            FileUse::Brir => Setting::Hrir,
        }
    }

    fn store(&self) -> &'static str {
        match self {
            FileUse::ObjectClip => STORE_CLIPS,
            FileUse::CorrectionFilter { .. } => STORE_FILTERS,
            FileUse::Brir => STORE_HRTF,
        }
    }

    /// This use with its speaker where it is listed now; `None` when it is
    /// no longer there, or the speakers can no longer be edited.
    fn located(self, state: &SharedState) -> Option<Self> {
        match self {
            FileUse::CorrectionFilter {
                speaker,
                rows,
                replaces,
            } => {
                let (speaker, rows) = super::speakers::locate_speaker(state, speaker, &rows)?;
                Some(FileUse::CorrectionFilter {
                    speaker,
                    rows,
                    replaces,
                })
            }
            other => Some(other),
        }
    }

    /// Tell the engine to use `file`: a path, or a name in the store.
    fn select(&self, state: &SharedState, file: String) {
        let Some(purpose) = self.clone().located(state) else {
            super::app::push_log(state, "warn", "files", format!("{file}: {SPEAKER_GONE}"));
            return;
        };
        match &purpose {
            FileUse::ObjectClip => super::gain::control_object_test_clip(state, file),
            FileUse::CorrectionFilter {
                speaker, replaces, ..
            } => super::speakers::control_speaker_correction_filter(
                state,
                *speaker,
                Some(file),
                replaces.clone(),
            ),
            FileUse::Brir => super::binaural::control_brir_file(state, &file),
        }
    }
}

/// Have the engine use the file at `path` on this machine. Sharing a file
/// system, the path is all it needs. Otherwise the file is uploaded to the
/// engine's store on a worker, then selected by name; a failure is logged,
/// and the engine's own refusal arrives on `/state/file/upload`.
pub fn use_file(state: &Arc<SharedState>, purpose: FileUse, path: String) {
    let Some(purpose) = purpose.located(state) else {
        super::app::push_log(state, "warn", "files", format!("{path}: {SPEAKER_GONE}"));
        return;
    };
    // Asked on the UI thread, which reads nothing.
    if engine_shares_files_now(state) {
        // A choice too: an upload still under way loses to it.
        choose(state, purpose.setting(), |_| purpose.select(state, path));
        return;
    }
    // Taken now, at the user's choice: a later choice wins, however long
    // this one's worker takes to open its file.
    let ticket = upload_ticket(state, purpose.setting());
    let worker = Arc::clone(state);
    let started = state.jobs_start(move || {
        // Chosen while the engine's locality proof was still being read:
        // read now, here, and an engine that shares this file system gets
        // the path after all (one with no stores could take nothing else).
        if engine_shares_files(&worker) {
            if !ticket.enact(&worker, || purpose.select(&worker, path.clone())) {
                super::app::push_log(&worker, "info", "upload", format!("{path}: {SUPERSEDED}"));
            }
            return;
        }
        match upload(&worker, purpose.store(), Path::new(&path), ticket) {
            // Stored, but chosen over since: the newer choice stands.
            Ok((name, _)) => {
                if !ticket.select_if_latest(&worker, || purpose.select(&worker, name)) {
                    super::app::push_log(
                        &worker,
                        "info",
                        "upload",
                        format!("{path}: {SUPERSEDED}"),
                    );
                }
            }
            Err(error) => super::app::push_log(
                &worker,
                "error",
                "upload",
                format!("{path}: not sent to the engine: {error}"),
            ),
        }
    });
    if let Err(error) = started {
        super::app::push_log(state, "error", "upload", error);
    }
}

/// An upload's place among the ones the user asked for: only the latest may
/// begin a transfer, and only the latest choice for its setting may select
/// its file. Taken when the user makes the choice, before its worker opens
/// anything, and handed to [`upload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadTicket {
    ticket: Ticket,
    made_in: Place,
}

/// The engine and the profile a choice was made in. Not the session: an
/// upload goes on across a reconnection to the same engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    engine: Option<std::net::SocketAddr>,
    profile_changes: u64,
}

impl Place {
    fn now(state: &SharedState) -> Self {
        // One lock at a time.
        let engine = *state.stats.target.lock().unwrap();
        let profile_changes = state.inner.lock().unwrap().profile_changes;
        Self {
            engine,
            profile_changes,
        }
    }
}

/// A ticket for an upload the user just asked for, for `setting` (see
/// [`UploadTicket`]).
pub fn upload_ticket(state: &SharedState, setting: Setting) -> UploadTicket {
    UploadTicket {
        ticket: state.stats.upload_link.ticket(setting),
        made_in: Place::now(state),
    }
}

/// A choice the user made now for `setting` whose file is still to come
/// (a download): see [`UploadTicket::renew`].
pub fn reserve_choice(state: &SharedState, setting: Setting) -> UploadTicket {
    UploadTicket {
        ticket: state.stats.upload_link.reserve(setting),
        made_in: Place::now(state),
    }
}

/// A choice the user made now for `setting` that needs no upload (a path
/// the engine reads itself, a built-in source, a filter cleared): it wins
/// over every upload for that setting under way, and its `select` lands
/// after any of theirs. Other settings' uploads go on.
pub fn choose<R>(
    state: &SharedState,
    setting: Setting,
    select: impl FnOnce(UploadTicket) -> R,
) -> R {
    let made_in = Place::now(state);
    state
        .stats
        .upload_link
        .choose(setting, |ticket| select(UploadTicket { ticket, made_in }))
}

impl UploadTicket {
    pub(crate) fn raw(self) -> Ticket {
        self.ticket
    }

    /// Whether the engine and the profile are still those of the choice: it
    /// is not carried over to others.
    pub(crate) fn still_here(self, state: &SharedState) -> bool {
        Place::now(state) == self.made_in
    }

    /// Select what this upload sent, unless a newer choice was made for its
    /// setting since, or the engine or its profile changed: whether it was
    /// selected.
    pub fn select_if_latest(self, state: &SharedState, select: impl FnOnce()) -> bool {
        // Issued for the profile checked here.
        state.pinned(|| {
            self.still_here(state)
                && state
                    .stats
                    .upload_link
                    .select_if_latest(self.ticket, select)
        })
    }

    /// A choice taken earlier (a download chosen then) made effective now
    /// without an upload: as [`choose`], unless chosen over since, or the
    /// engine or its profile changed. Whether `select` ran.
    pub fn enact(self, state: &SharedState, select: impl FnOnce()) -> bool {
        state
            .pinned(|| self.still_here(state) && state.stats.upload_link.enact(self.ticket, select))
    }

    /// A choice taken earlier (a download chosen then), still the last for
    /// its setting, made an upload asked for now. `None` once chosen over, or
    /// once the engine or its profile changed.
    pub fn renew(self, state: &SharedState) -> Option<UploadTicket> {
        if !self.still_here(state) {
            return None;
        }
        let ticket = state.stats.upload_link.renew(self.ticket)?;
        Some(UploadTicket { ticket, ..self })
    }
}

/// Open a file to upload, refusing anything but a regular file: a pipe
/// (a FIFO named `stream.wav`) would block the open, and the worker with it,
/// which Studio waits for when it closes. Opened without waiting on Unix,
/// then checked on what was opened, not on the name.
fn open_source(path: &Path) -> Result<std::fs::File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    Ok(file)
}

/// The longest name a store takes (the engine's `MAX_NAME_BYTES`).
const MAX_STORE_NAME_BYTES: usize = 255;

/// The name the file at `path` on this machine takes in a store: its own
/// file name, tagged with where it is (`correction-1a2b3c4d.wav`). Two files
/// of the same name in different folders (`left/correction.wav`,
/// `right/correction.wav`) are then two files in the store, not one
/// replacing the other under every speaker that uses it; choosing the same
/// file again gives the same name, so it replaces itself there, and what
/// reads it is reloaded. Taken from the path alone, reading nothing: the
/// SOFA browser finds its active row with it. The tag is the first 32 bits
/// of the SHA-384 of the absolute path (compared as Windows compares names
/// there): a name, not a check of the content.
pub fn store_name(path: &Path) -> Result<String, String> {
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("{}: no file name", path.display()))?;
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut key = absolute.to_string_lossy().into_owned();
    if cfg!(windows) {
        key = key.replace('/', "\\").to_lowercase();
    }
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA384, key.as_bytes());
    let tag: String = digest.as_ref()[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (stem, extension) = match file.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (file, None),
    };
    // Within what a store name may be: the stem gives way, and is never left
    // ending as Windows would not keep it.
    let room =
        MAX_STORE_NAME_BYTES.saturating_sub(tag.len() + 1 + extension.map_or(0, |e| e.len() + 1));
    let mut end = stem.len().min(room);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    let stem = stem[..end].trim_end_matches(['.', ' ']);
    Ok(match extension {
        Some(extension) => format!("{stem}-{tag}.{extension}"),
        None => format!("{stem}-{tag}"),
    })
}

/// Send the file at `path` into the engine's `store`, in chunks read from
/// disk as they go: a file is never held whole, here or in the control
/// queue. Blocks until the last chunk is queued; run it on a worker. Returns
/// the name the file has in the store, and the number of chunks sent.
pub fn upload(
    state: &SharedState,
    store: &str,
    path: &Path,
    ticket: UploadTicket,
) -> Result<(String, u32), String> {
    let name = store_name(path)?;
    // Uploads are an admin's (the engine's remote policy): a Studio paired
    // with another role is told so now, not after sending the file. Only
    // once registered with the engine now chosen: until then, the role is
    // the last link's.
    if state
        .stats
        .registered
        .load(std::sync::atomic::Ordering::Relaxed)
        && let Some(role) = state.stats.remote.session().role
        && role != "admin"
    {
        return Err(format!(
            "this Studio is paired with the engine as {role}: only an admin can upload files"
        ));
    }
    let mut file = open_source(path)?;
    let total = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?
        .len();
    if total == 0 {
        return Err("empty file".into());
    }
    let tx = &state.osc_tx;
    // A long past 2 GiB: an OSC int is 32 bits.
    let size = i32::try_from(total).map_or(OscType::Long(total as i64), OscType::Int);
    const STALLED: &str = "the engine link stopped taking data";
    let window = &state.stats.send_window;
    let link = &state.stats.upload_link;
    // As for the HRTF upload (`sofa::upload_to_renderer`): the listener
    // sends nothing of a transfer on another link than its `begin`, and
    // says so; the transfer is then begun again from the start of the file,
    // on the link there is now. The engine drops the one it had for it.
    // The engine this upload is for: if Studio is pointed elsewhere before it
    // ends, it is given up rather than sent on to another engine.
    let engine = *state.stats.target.lock().unwrap();
    let ticket = ticket.raw();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            // Begun again only once the same engine is back: an attempt
            // spent while the link reconnects would be spent for nothing.
            wait_for_engine(state, engine, RECONNECT_PATIENCE)?;
            file.seek(SeekFrom::Start(0))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let Some(transfer) = link.begin_as(ticket) else {
            return Err(SUPERSEDED.to_string());
        };
        // Its id, echoed in the engine's outcome of it: every client gets
        // every outcome, and another may upload the same name meanwhile.
        let id = upload_id(ticket.number(), attempt);
        let queued = std::cell::Cell::new(0u32);
        let queue = |first: bool, address: &str, args: Vec<OscType>, bytes: usize| {
            send_control(
                tx,
                OscControlMsg::SendUpload {
                    transfer,
                    first,
                    address: address.to_string(),
                    args,
                    bytes,
                },
            );
            queued.set(queued.get() + 1);
        };
        // The engine's outcomes so far: its answer to this attempt comes
        // after, a refused `begin` included (it is answered before the
        // chunks are, and the `end` then gets no outcome of its own).
        let (outcomes_before, refusals_before) = {
            let inner = state.inner.lock().unwrap();
            (inner.file_upload_seq, inner.upload_refusal_seq)
        };
        let sent_at = state.osc_tx.mark();
        let answered = || {
            state.osc_tx.refused_since(sent_at)
                || answered_early(state, &id, outcomes_before, refusals_before)
        };
        queue(
            true,
            osc_contract::CONTROL_FILE_UPLOAD_BEGIN,
            vec![
                OscType::String(store.to_owned()),
                OscType::String(name.clone()),
                size.clone(),
                OscType::String(id.clone()),
            ],
            0,
        );
        // The chunks are sized for the link the `begin` left on.
        let on_stream = match link.begun(transfer, PATIENCE) {
            Ok(on_stream) => on_stream,
            Err(UploadFate::Superseded) => return Err(SUPERSEDED.to_string()),
            Err(UploadFate::Stalled) => return Err(STALLED.to_string()),
            Err(_) => continue,
        };
        let mut stalled = false;
        let mut stopped = false;
        // What the size said, and no more: a file that grew since is not
        // sent past what the `begin` announced.
        let chunks = send_chunks(
            &mut (&mut file).take(total),
            || on_stream,
            |index, chunk| {
                // The rest of a transfer the link was lost for is not sent,
                // nor any of it once Studio is pointed at another engine.
                if !link.steady(transfer) || *state.stats.target.lock().unwrap() != engine {
                    return false;
                }
                // The engine already answered (refused the `begin`, or
                // dropped the transfer): nothing more of it is sent.
                if answered() {
                    stopped = true;
                    return false;
                }
                // Wait for the listener to have sent enough of what is queued.
                if !window.reserve(chunk.len(), PATIENCE) {
                    stalled = true;
                    return false;
                }
                queue(
                    false,
                    osc_contract::CONTROL_FILE_UPLOAD_CHUNK,
                    vec![OscType::Int(index), OscType::Blob(chunk.to_vec())],
                    chunk.len(),
                );
                true
            },
            std::thread::sleep,
        )?;
        if stalled {
            return Err(STALLED.to_string());
        }
        if stopped {
            // Its answer is the outcome: no `end`, nothing more to wait for
            // on the link.
            match wait_for_stored(
                state,
                store,
                &name,
                &id,
                !on_stream,
                (outcomes_before, refusals_before),
                sent_at,
                PATIENCE,
            ) {
                Stored::Yes => return Err("the engine answered before the upload ended".into()),
                Stored::LinkLost => continue,
                Stored::No(reason) => return Err(reason),
            }
        }
        if let Some(chunks) = chunks {
            // A file that grew past what the `begin` announced (still being
            // copied or exported) is not stored as its first `total` bytes:
            // the `end` then names no count the engine can accept, so it
            // drops the transfer rather than keep it open, and the user is
            // told the file changed.
            // One that can no longer be read is given up the same way.
            let grew = grew_past(&mut file, total);
            let whole = matches!(grew, Ok(false));
            queue(
                false,
                osc_contract::CONTROL_FILE_UPLOAD_END,
                vec![OscType::Int(if whole { chunks } else { -1 })],
                0,
            );
            match grew {
                Ok(false) => {}
                Ok(true) => return Err(FILE_CHANGED.to_string()),
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        // Not done until the listener has sent the `end` too, on that link.
        match (link.settled(transfer, queued.get(), PATIENCE), chunks) {
            (UploadFate::Delivered, Some(chunks)) => {
                // Sent is not stored: the engine says which. A link lost
                // before it does is a retry, as one lost while sending.
                match wait_for_stored(
                    state,
                    store,
                    &name,
                    &id,
                    !on_stream,
                    (outcomes_before, refusals_before),
                    sent_at,
                    PATIENCE,
                ) {
                    Stored::Yes => return Ok((name, chunks as u32)),
                    Stored::LinkLost => continue,
                    Stored::No(reason) => return Err(reason),
                }
            }
            (UploadFate::Delivered | UploadFate::LinkLost, _) => {}
            (UploadFate::Superseded, _) => return Err(SUPERSEDED.to_string()),
            (UploadFate::Stalled, _) => return Err(STALLED.to_string()),
        }
    }
    Err("the link to the engine kept changing, or there is no engine".to_string())
}

/// The longest an upload waits for the engine to say it stored it, however
/// long the engine keeps answering meanwhile: about 2 MB/s for the most
/// Studio and the engine may hold of it after its end.
const STORE_PATIENCE_MAX: Duration = Duration::from_secs(60);

/// Whether the engine answered upload `id` before its end: refused one of
/// its messages, or gave its outcome (a refused `begin`, a dropped
/// transfer), received after `outcomes_before` and `refusals_before`.
fn answered_early(
    state: &SharedState,
    id: &str,
    outcomes_before: u64,
    refusals_before: u64,
) -> bool {
    let inner = state.inner.lock().unwrap();
    inner.upload_refusal_seq > refusals_before
        || inner.file_uploads.iter().any(|(seq, outcome)| {
            *seq > outcomes_before && !outcome.id.is_empty() && outcome.id == id
        })
}

/// How many times an upload is begun before it is given up: once, and again
/// for each change of link under it.
const ATTEMPTS: u32 = 3;
/// How long an upload waits for the engine to be back before it begins
/// again: well past the link's reconnect backoffs (1 s, 3 s when paired).
const RECONNECT_PATIENCE: Duration = Duration::from_secs(15);
/// How often a wait looks again.
const POLL: Duration = Duration::from_millis(50);

/// Wait until Studio is registered again with `engine`, the one the upload
/// is for, and it has said what it is, without which nothing is sent to it.
/// `Err` when it is pointed at another, or not back in `patience`.
fn wait_for_engine(
    state: &SharedState,
    engine: Option<std::net::SocketAddr>,
    patience: Duration,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + patience;
    loop {
        if *state.stats.target.lock().unwrap() != engine {
            return Err("Studio was pointed at another engine during the upload".to_string());
        }
        if state.jobs.closing() {
            return Err("Studio is closing".to_string());
        }
        // A pause first: the registration flag of the link that was just
        // lost can still read true.
        std::thread::sleep(POLL);
        if state
            .stats
            .registered
            .load(std::sync::atomic::Ordering::Relaxed)
            && state.renderer_known()
        {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err("the engine did not come back in time".to_string());
        }
    }
}

/// Whether `file`, read up to `total` bytes, has more after them, or no
/// longer has that size: it grew while it was sent. One that shrank is the
/// engine's to see (its bytes fall short of the `begin`'s).
fn grew_past(file: &mut std::fs::File, total: u64) -> std::io::Result<bool> {
    let mut probe = [0u8; 1];
    let more = loop {
        match file.read(&mut probe) {
            Ok(read) => break read > 0,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    };
    Ok(more || file.metadata()?.len() > total)
}

/// An id for attempt `attempt` of upload `ticket`, unique among the
/// clients of one engine: this process, the time, the upload, the attempt.
fn upload_id(ticket: u64, attempt: u32) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{:x}-{nanos:x}-{ticket}-{attempt}", std::process::id())
}

/// Whether the engine dropped a transfer for its link (its client gone,
/// nothing received for too long, or over `datagrams` a chunk missing or
/// out of order), which a new attempt can mend. Any other
/// drop (more bytes than announced, a write error) would come again: it is
/// the upload's error, not a retry.
fn is_lost_link_drop(message: &str, datagrams: bool) -> bool {
    (message.starts_with("dropped")
        && (message.ends_with("its client disconnected")
            || message.ends_with("nothing received for too long")))
        // Over datagrams a chunk lost or out of order is the link's doing;
        // every chunk arrived with the bytes short or over is not.
        || (datagrams
            && (message == "dropped: chunk out of sequence"
                || (message.starts_with("incomplete:") && !file_changed(message))))
}

/// The engine's `incomplete: W/T bytes, C/E chunks` with every chunk there
/// (C = E) and the bytes not (W ≠ T): the chunks were in sequence, so none
/// was lost; the file was not the size it had when the upload began. Sent
/// again, it would be refused again while it keeps changing.
fn file_changed(message: &str) -> bool {
    let Some(rest) = message.strip_prefix("incomplete: ") else {
        return false;
    };
    let pair = |part: &str, unit: &str| -> Option<(u64, u64)> {
        let (got, want) = part.trim().strip_suffix(unit)?.trim().split_once('/')?;
        Some((got.parse().ok()?, want.parse().ok()?))
    };
    let Some((bytes, chunks)) = rest.split_once(',') else {
        return false;
    };
    matches!(
        (pair(bytes, "bytes"), pair(chunks, "chunks")),
        (Some((written, total)), Some((got, sent))) if got == sent && written != total
    )
}

/// What the user is told of [`file_changed`].
const FILE_CHANGED: &str = "the file changed during the upload; send it again once it is complete";

/// An upload given up for a newer one, or for the place it was made in.
pub(crate) const SUPERSEDED: &str = "another upload was started meanwhile, the renderer or its \
     profile changed, or the pairing it was sent under was forgotten";

/// A correction filter whose speaker cannot take it any more.
const SPEAKER_GONE: &str =
    "not used: the speaker it was chosen for is no longer there, or cannot be edited now";

/// What became of a transfer the engine was sent whole.
#[derive(Debug, PartialEq, Eq)]
enum Stored {
    Yes,
    /// The link went before the engine answered, or the engine dropped the
    /// transfer: begin again once it is back.
    LinkLost,
    /// The engine refused it, or did not answer: why.
    No(String),
}

/// Wait for the engine's outcome of this transfer, `id`, received after
/// `after`. An engine that echoes no id answers for `name` in `store`, minus
/// a dropped transfer's (an earlier attempt's, reported late). The link
/// going meanwhile (Studio no longer registered) is [`Stored::LinkLost`], and
/// so is a refusal of what was sent at `sent_at` as meant for another profile.
///
/// `patience` is how long it waits without hearing from the engine at all,
/// up to [`STORE_PATIENCE_MAX`] in all: an engine on slow storage still
/// working through the end of a large file keeps answering between its
/// flushes, and is waited for rather than taken for a lost link (which
/// would upload it all again).
fn wait_for_stored(
    state: &SharedState,
    store: &str,
    name: &str,
    id: &str,
    datagrams: bool,
    (after, refusals_after): (u64, u64),
    sent_at: Mark,
    patience: Duration,
) -> Stored {
    let start = std::time::Instant::now();
    loop {
        {
            let inner = state.inner.lock().unwrap();
            // A message of it the engine refused (its role, a `begin` it
            // would not take): that is the answer, and no outcome follows.
            if let Some((_, refusal)) = inner
                .upload_refusals
                .iter()
                .find(|(seq, _)| *seq > refusals_after)
            {
                return Stored::No(format!("the engine refused the upload: {refusal}"));
            }
            // An engine that echoes ids answers this upload with its id: an
            // outcome without one is another client's, never ours by name.
            let echoes_ids = inner
                .app
                .producer_capabilities
                .as_ref()
                .and_then(|caps| caps.get("uploadIds"))
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            let mine = inner
                .file_uploads
                .iter()
                .filter(|(seq, _)| *seq > after)
                .map(|(_, outcome)| outcome)
                .find(|o| {
                    if o.id.is_empty() && !echoes_ids {
                        o.store == store && o.name == name && !o.message.starts_with("dropped")
                    } else {
                        o.id == id
                    }
                });
            if let Some(outcome) = mine {
                return if outcome.stored {
                    Stored::Yes
                } else if outcome.message.contains("a new upload was begun") {
                    // Displaced by a newer upload, this client's or another's:
                    // over, and never begun again over it.
                    Stored::No(SUPERSEDED.to_string())
                } else if file_changed(&outcome.message) {
                    Stored::No(format!("{FILE_CHANGED} ({})", outcome.message))
                } else if is_lost_link_drop(&outcome.message, datagrams)
                    || state.osc_tx.refused_since(sent_at)
                {
                    // Its link went, or it went idle: begin again.
                    Stored::LinkLost
                } else {
                    Stored::No(format!("the engine did not store it: {}", outcome.message))
                };
            }
        }
        // Or a message of it was refused, the profile having changed under it:
        // what the engine holds of it is not whole. A store is no profile's,
        // so it is begun again.
        if state.osc_tx.refused_since(sent_at)
            || !state
                .stats
                .registered
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Stored::LinkLost;
        }
        let waited = start.elapsed();
        let quiet = state
            .stats
            .since_last_packet()
            .is_none_or(|since| since >= patience);
        if waited >= patience && (quiet || waited >= STORE_PATIENCE_MAX) {
            return Stored::No("the engine did not confirm the upload".to_string());
        }
        std::thread::sleep(POLL);
    }
}

/// Read `source` to its end and hand it to `send` as numbered chunks, sized
/// for the link at the moment each one goes (`stream()`). Over datagrams a
/// pause every 16 chunks keeps hundreds of them from leaving back to back.
/// Returns the chunk count, or `None` when a chunk could not be queued; an
/// `Err` is a failure to read the file.
fn send_chunks(
    source: &mut impl Read,
    stream: impl Fn() -> bool,
    mut send: impl FnMut(i32, &[u8]) -> bool,
    mut pause: impl FnMut(Duration),
) -> Result<Option<i32>, String> {
    let mut buffer = vec![0u8; STREAM_CHUNK];
    let mut index: i32 = 0;
    loop {
        let on_stream = stream();
        let size = if on_stream {
            STREAM_CHUNK
        } else {
            DATAGRAM_CHUNK
        };
        // Fill the chunk: a read may return less than asked before the end.
        let mut filled = 0;
        while filled < size {
            match source.read(&mut buffer[filled..size]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        if filled == 0 {
            return Ok(Some(index));
        }
        if !send(index, &buffer[..filled]) {
            return Ok(None);
        }
        index += 1;
        if !on_stream && index % 16 == 0 {
            pause(Duration::from_millis(5));
        }
    }
}

/// Ask the engine for the files of `store` (`/state/file/list`).
pub fn request_list(state: &SharedState, store: &str) {
    send_control(
        &state.osc_tx,
        OscControlMsg::SendString {
            address: osc_contract::CONTROL_FILE_LIST.to_string(),
            value: store.to_owned(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two files of one name in two folders take two names in a store; the
    /// same file always takes the same one; a name stays one a store takes.
    #[test]
    fn a_store_name_tells_files_of_the_same_name_apart() {
        let root = std::env::temp_dir();
        let left = root.join("left").join("correction.wav");
        let right = root.join("right").join("correction.wav");
        let name = |path: &Path| store_name(path).unwrap();
        assert_ne!(name(&left), name(&right));
        assert_eq!(name(&left), name(&left.clone()));
        assert!(name(&left).starts_with("correction-"), "{}", name(&left));
        assert!(name(&left).ends_with(".wav"));
        assert_eq!(name(&left).len(), "correction-".len() + 8 + ".wav".len());
        assert!(name(&root.join("noext")).starts_with("noext-"));
        let long = root.join(format!("{}.sofa", "é".repeat(200)));
        let long = name(&long);
        assert!(long.len() <= MAX_STORE_NAME_BYTES, "{}", long.len());
        assert!(long.ends_with(".sofa"));
        assert!(store_name(Path::new("/")).is_err());
    }

    #[test]
    fn a_file_goes_out_in_numbered_chunks_sized_for_the_link() {
        let data: Vec<u8> = (0..(DATAGRAM_CHUNK * 2 + 10)).map(|i| i as u8).collect();
        let mut sent = Vec::new();
        let mut sizes = Vec::new();
        let chunks = send_chunks(
            &mut data.as_slice(),
            || false,
            |index, chunk| {
                assert_eq!(index as usize, sizes.len());
                sizes.push(chunk.len());
                sent.extend_from_slice(chunk);
                true
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(chunks, Some(3));
        assert_eq!(sizes, [DATAGRAM_CHUNK, DATAGRAM_CHUNK, 10]);
        assert_eq!(sent, data);

        let mut count = 0;
        let chunks = send_chunks(
            &mut data.as_slice(),
            || true,
            |_, _| {
                count += 1;
                true
            },
            |_| {},
        );
        assert_eq!((chunks, count), (Ok(Some(1)), 1));
    }

    #[test]
    fn a_link_that_stops_taking_data_ends_the_upload() {
        let data = vec![0u8; DATAGRAM_CHUNK * 3];
        let result = send_chunks(&mut data.as_slice(), || false, |index, _| index < 1, |_| {});
        assert_eq!(result, Ok(None));
    }

    fn outcome(state: &SharedState, name: &str, stored: bool, message: &str, id: &str) {
        let mut inner = state.inner.lock().unwrap();
        inner.file_upload_seq += 1;
        let seq = inner.file_upload_seq;
        inner.file_uploads.push_back((
            seq,
            crate::osc::dispatch::FileUploadOutcome {
                store: STORE_FILTERS.into(),
                name: name.into(),
                stored,
                message: message.into(),
                id: id.into(),
            },
        ));
    }

    /// An upload succeeds only on the engine's `stored` for it, received
    /// after its `begin`: an earlier outcome, another file's, another
    /// client's of the same name (another id) are not its answer; its own
    /// refusal is its error; its own drop, or the link going, is a retry.
    #[test]
    fn an_upload_is_done_when_the_engine_stored_it() {
        use std::sync::atomic::Ordering;
        let state = crate::host::commands::tests::state();
        state.stats.registered.store(true, Ordering::Relaxed);
        let wait = Duration::from_millis(300);
        let stored = |before| {
            wait_for_stored(
                &state,
                STORE_FILTERS,
                "a.wav",
                "mine",
                false,
                (before, 0),
                state.osc_tx.mark(),
                wait,
            )
        };
        outcome(&state, "a.wav", true, "", "mine");
        let before = state.inner.lock().unwrap().file_upload_seq;
        assert!(matches!(stored(before), Stored::No(_)), "an earlier one");

        outcome(&state, "b.wav", true, "", "");
        outcome(&state, "a.wav", true, "", "another studio");
        assert!(matches!(stored(before), Stored::No(_)), "not ours");

        // Ours, behind another received after it: still found.
        outcome(&state, "a.wav", false, "a.wav: not a .wav file", "mine");
        outcome(&state, "a.wav", true, "", "another studio");
        let Stored::No(refused) = stored(before) else {
            panic!()
        };
        assert!(refused.contains("not a .wav file"), "{refused}");

        let before = state.inner.lock().unwrap().file_upload_seq;
        outcome(
            &state,
            "a.wav",
            false,
            "dropped at 5/9 bytes: its client disconnected",
            "mine",
        );
        assert_eq!(stored(before), Stored::LinkLost);

        // Displaced by another Studio's upload of the same name: given up,
        // not begun again over it (the two would displace each other).
        let before = state.inner.lock().unwrap().file_upload_seq;
        outcome(
            &state,
            "a.wav",
            false,
            "dropped: a new upload was begun by another client",
            "mine",
        );
        assert_eq!(stored(before), Stored::No(SUPERSEDED.to_string()));

        // No answer yet, but the engine still heard from (still flushing
        // the end of a large file): waited for past `patience`.
        let before = state.inner.lock().unwrap().file_upload_seq;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..12 {
                    state.stats.packets.fetch_add(1, Ordering::Relaxed);
                    state.stats.last_packet_ms.store(
                        state.stats.start.elapsed().as_millis() as u64,
                        Ordering::Relaxed,
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                outcome(&state, "a.wav", true, "", "mine");
            });
            assert_eq!(stored(before), Stored::Yes, "waited for while heard from");
        });
        // Heard from no more: given up after `patience`.
        let before = state.inner.lock().unwrap().file_upload_seq;
        let started = std::time::Instant::now();
        assert!(matches!(stored(before), Stored::No(_)));
        assert!(started.elapsed() < 3 * wait, "{:?}", started.elapsed());

        // Over datagrams a chunk lost or out of order is a retry; over a
        // stream it is not the link's doing.
        for (datagrams, expected) in [(true, Stored::LinkLost), (false, Stored::No(String::new()))]
        {
            let before = state.inner.lock().unwrap().file_upload_seq;
            outcome(
                &state,
                "a.wav",
                false,
                "dropped: chunk out of sequence",
                "mine",
            );
            let got = wait_for_stored(
                &state,
                STORE_FILTERS,
                "a.wav",
                "mine",
                datagrams,
                (before, 0),
                state.osc_tx.mark(),
                wait,
            );
            assert_eq!(
                std::mem::discriminant(&got),
                std::mem::discriminant(&expected),
                "datagrams {datagrams}: {got:?}"
            );
        }

        // Over datagrams: a chunk missing is the link's, every chunk there
        // with the bytes off is the file's, told as such and not retried.
        let before = state.inner.lock().unwrap().file_upload_seq;
        outcome(
            &state,
            "a.wav",
            false,
            "incomplete: 8/9 bytes, 1/2 chunks",
            "mine",
        );
        assert_eq!(
            wait_for_stored(
                &state,
                STORE_FILTERS,
                "a.wav",
                "mine",
                true,
                (before, 0),
                state.osc_tx.mark(),
                wait
            ),
            Stored::LinkLost
        );
        for datagrams in [true, false] {
            let before = state.inner.lock().unwrap().file_upload_seq;
            outcome(
                &state,
                "a.wav",
                false,
                "incomplete: 8/9 bytes, 2/2 chunks",
                "mine",
            );
            let got = wait_for_stored(
                &state,
                STORE_FILTERS,
                "a.wav",
                "mine",
                datagrams,
                (before, 0),
                state.osc_tx.mark(),
                wait,
            );
            let Stored::No(reason) = got else {
                panic!("datagrams {datagrams}: {got:?}")
            };
            assert!(reason.starts_with(FILE_CHANGED), "{reason}");
        }

        // A drop that would come again is the upload's error, not a retry.
        for permanent in ["dropped: more bytes than announced", "dropped: disk full"] {
            let before = state.inner.lock().unwrap().file_upload_seq;
            outcome(&state, "a.wav", false, permanent, "mine");
            let Stored::No(reason) = stored(before) else {
                panic!("{permanent}")
            };
            assert!(reason.contains(permanent), "{reason}");
        }
        let before = state.inner.lock().unwrap().file_upload_seq;
        outcome(
            &state,
            "a.wav",
            false,
            "dropped at 0/9 bytes: nothing received for too long",
            "mine",
        );
        assert_eq!(stored(before), Stored::LinkLost);

        let before = state.inner.lock().unwrap().file_upload_seq;
        outcome(&state, "a.wav", true, "", "mine");
        assert_eq!(stored(before), Stored::Yes);

        // From an engine that echoes no id: matched by name.
        let before = state.inner.lock().unwrap().file_upload_seq;
        outcome(&state, "a.wav", true, "", "");
        assert_eq!(stored(before), Stored::Yes);

        // From an engine that echoes ids: an outcome without one is another
        // client's (one that sent none), whatever its name.
        state.inner.lock().unwrap().app.producer_capabilities =
            Some(serde_json::json!({ "uploadIds": true }));
        let before = state.inner.lock().unwrap().file_upload_seq;
        outcome(&state, "a.wav", true, "", "");
        assert!(matches!(stored(before), Stored::No(_)), "another client's");
        outcome(&state, "a.wav", false, "a.wav: not a .wav file", "mine");
        assert!(matches!(stored(before), Stored::No(r) if r.contains("not a .wav")));

        // The link going before the answer: a retry.
        let before = state.inner.lock().unwrap().file_upload_seq;
        state.stats.registered.store(false, Ordering::Relaxed);
        assert_eq!(stored(before), Stored::LinkLost);
    }

    /// The profile changed under an upload and one of its messages was refused
    /// for it: the engine does not hold the whole file, and an answer to the
    /// rest of it is not final.
    #[test]
    fn an_upload_refused_for_another_profile_is_begun_again() {
        let state = crate::host::commands::tests::state();
        state
            .stats
            .registered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        crate::host::commands::tests::announce_guarding(&state, 1, 1);
        let sent_at = state.osc_tx.mark();
        let stored = || {
            wait_for_stored(
                &state,
                STORE_FILTERS,
                "a.wav",
                "mine",
                false,
                (0, 0),
                sent_at,
                Duration::from_millis(200),
            )
        };
        crate::host::commands::tests::refuse_as_stale(&state);
        assert!(
            matches!(stored(), Stored::No(_)),
            "there is nothing newer to begin it again for"
        );
        crate::host::commands::tests::announce_guarding(&state, 1, 2);
        assert_eq!(stored(), Stored::LinkLost);
        outcome(
            &state,
            "a.wav",
            false,
            "dropped: chunk out of sequence",
            "mine",
        );
        assert_eq!(stored(), Stored::LinkLost);
    }

    /// The file dialog leaves the window usable, and an upload takes a while:
    /// the rows can have moved when the filter is there.
    #[test]
    fn a_correction_filter_goes_to_the_speaker_it_was_picked_for() {
        use crate::model::layouts::{Layout, Speaker};
        let (state, rx) = crate::host::commands::tests::state_with_outbox(Arc::new(|| {}));
        let list = |names: &[&str]| {
            let speakers = names
                .iter()
                .map(|name| {
                    serde_json::from_value::<Speaker>(
                        serde_json::json!({"id": name, "x": 0.0, "y": 1.0, "z": 0.0}),
                    )
                    .unwrap()
                })
                .collect();
            let mut live = state.inner.lock().unwrap();
            live.app.layouts = vec![Layout {
                key: "omniphony-live".into(),
                name: "live".into(),
                radius_m: 1.0,
                speakers,
            }];
            live.app.selected_layout_key = Some("omniphony-live".into());
        };
        // The index the filter picked for row 1 of `rows` is sent for, if it
        // is sent.
        let sent_for = |rows: &[&str]| {
            let picked = FileUse::CorrectionFilter {
                speaker: 1,
                rows: rows.iter().map(|name| name.to_string()).collect(),
                replaces: None,
            };
            picked.select(&state, "filter.wav".into());
            rx.try_iter()
                .map(|message| {
                    let message = format!("{message:?}");
                    let at = message.find(r#"\"id\":"#).expect("a speaker edit") + 7;
                    message[at..=at].parse::<i32>().unwrap()
                })
                .next()
        };
        for (then, now, expected) in [
            (&["L", "R", "C"][..], &["L", "R", "C"][..], Some(1)),
            (&["L", "R", "C"], &["R", "L", "C"], Some(0)),
            (&["L", "R", "C"], &["L", "C"], None),
            (&["L", "R", "C"], &["L", "Right", "C"], Some(1)),
            // Of two with one name, which one it was is known only while
            // nothing moved.
            (&["L", "R", "R"], &["L", "R", "R"], Some(1)),
            (&["L", "R", "R"], &["L", "R"], None),
            (&["L", "R", "C"], &["R", "L", "R"], None),
        ] {
            list(now);
            assert_eq!(sent_for(then), expected, "{then:?} then {now:?}");
        }
        list(&["L", "R"]);
        state
            .inner
            .lock()
            .unwrap()
            .app
            .render_backend_state
            .frozen_speakers = true;
        assert_eq!(sent_for(&["L", "R"]), None, "no longer editable");
    }

    /// A file picked for a speaker replaces the measured filter shown when
    /// the choice began, not one a measurement put there while the file was
    /// picked or sent.
    #[test]
    fn a_picked_file_replaces_the_measured_filter_it_was_picked_over() {
        use crate::model::app_state::MeasuredFilterId;
        let (state, rx) = crate::host::commands::tests::state_with_outbox(Arc::new(|| {}));
        let filter = |hash: &str| MeasuredFilterId {
            hash: hash.into(),
            source_rate: 48_000,
        };
        for replaces in [None, Some(filter("aaaa"))] {
            {
                let mut live = state.inner.lock().unwrap();
                crate::osc::apply::apply_layout_domain_state(
                    &mut live.app,
                    r#"{"speakers":[{"name":"L","azimuth":-30,"elevation":0,"distance":1}]}"#,
                );
                live.app.selected_layout_key = Some("omniphony-live".into());
                live.app
                    .speaker_live_corrections
                    .insert("0".into(), filter("bbbb"));
            }
            let picked = FileUse::CorrectionFilter {
                speaker: 0,
                rows: vec!["L".into()],
                replaces: replaces.clone(),
            };
            let ticket = upload_ticket(&state, picked.setting());
            assert!(ticket.select_if_latest(&state, || picked.select(&state, "new.wav".into())));
            let sent = format!("{:?}", rx.try_iter().last().expect("an edit"));
            assert!(sent.contains("new.wav"), "{sent}");
            assert!(!sent.contains("bbbb"), "{sent}");
            assert_eq!(sent.contains("aaaa"), replaces.is_some(), "{sent}");
        }
    }

    /// A newer upload asked for wins over an older one beginning again:
    /// the older can no longer begin a transfer.
    #[test]
    fn a_newer_upload_stays_ahead_of_an_older_retry() {
        let state = crate::host::commands::tests::state();
        let link = &state.stats.upload_link;
        // Chosen first, its worker slow to open its file: the second choice,
        // made meanwhile, wins even though the first begins after it.
        let first = upload_ticket(&state, Setting::ObjectClip);
        let second = upload_ticket(&state, Setting::CorrectionFilter(0));
        assert!(link.begin_as(second.raw()).is_some());
        assert!(link.begin_as(first.raw()).is_none());
        // Its pairing forgotten, the upload under way is over and never
        // begun again (it would resend the whole file in the clear).
        let third = upload_ticket(&state, Setting::Hrir);
        let transfer = link.begin_as(third.raw()).unwrap();
        link.revoke();
        assert_eq!(
            link.settled(transfer, 1, Duration::from_millis(10)),
            crate::osc::UploadFate::Superseded
        );
        assert!(link.begin_as(third.raw()).is_none());
        let older = link.ticket(Setting::Hrir);
        assert!(link.begin_as(older).is_some());
        let newer = link.ticket(Setting::ObjectClip);
        assert!(link.begin_as(older).is_none(), "the older one retrying");
        assert!(link.begin_as(newer).is_some());
    }

    /// A Studio paired with a role that may not upload is told so before
    /// anything is sent (review remark 64).
    #[test]
    fn an_upload_is_an_admins() {
        let state = crate::host::commands::tests::state();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("left.wav");
        std::fs::write(&path, b"RIFF....WAVE").unwrap();
        state
            .stats
            .registered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        state.stats.remote.set_session(crate::osc::secure::Session {
            role: Some("operator".into()),
            error: None,
        });
        let ticket = upload_ticket(&state, Setting::CorrectionFilter(0));
        let started = std::time::Instant::now();
        let refused = upload(&state, STORE_FILTERS, &path, ticket).unwrap_err();
        assert!(refused.contains("only an admin"), "{refused}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// A pipe with no writer chosen for upload is refused at once, rather
    /// than blocking the worker (and Studio's closing, which waits for it)
    /// until something writes to it (review remark 65). A directory too.
    #[cfg(unix)]
    #[test]
    fn an_upload_source_that_is_not_a_regular_file_is_refused() {
        let state = crate::host::commands::tests::state();
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("stream.wav");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        let ticket = upload_ticket(&state, Setting::ObjectClip);
        let refused = upload(&state, STORE_FILTERS, &fifo, ticket).unwrap_err();
        assert!(refused.contains("not a regular file"), "{refused}");
        assert!(started.elapsed() < Duration::from_secs(1), "not blocked");
        let refused = open_source(dir.path()).unwrap_err();
        assert!(refused.contains("not a regular file"), "{refused}");
        let file = dir.path().join("ok.wav");
        std::fs::write(&file, b"RIFF").unwrap();
        assert!(open_source(&file).is_ok());
    }

    /// A file that grows after its size was announced (still being copied
    /// or exported) is sent no further than that size, and is then seen to
    /// have grown, so the prefix is not stored (review remark 66). One left
    /// as it was is not.
    #[test]
    fn a_source_that_grows_while_it_is_sent_is_caught() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.wav");
        let send = |append: usize| {
            std::fs::write(&path, vec![1u8; 65_536]).unwrap();
            let mut file = open_source(&path).unwrap();
            let total = file.metadata().unwrap().len();
            let mut sent = 0;
            let chunks = send_chunks(
                &mut (&mut file).take(total),
                || false,
                |index, chunk| {
                    if index == 0 && append > 0 {
                        let mut writer = std::fs::OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .unwrap();
                        writer.write_all(&vec![2u8; append]).unwrap();
                    }
                    sent += chunk.len();
                    true
                },
                |_| {},
            )
            .unwrap();
            assert!(chunks.is_some());
            assert_eq!(sent as u64, total, "no more than announced");
            grew_past(&mut file, total).unwrap()
        };
        assert!(send(30_508), "grew");
        assert!(send(1), "grew by a byte");
        assert!(!send(0), "unchanged");
    }

    /// The engine refusing a message of the upload, or answering it early
    /// (a refused `begin`, a dropped transfer), ends the sending of it, and
    /// the refusal is its answer: no outcome of it follows.
    #[test]
    fn an_upload_stops_on_the_engines_answer() {
        let state = crate::host::commands::tests::state();
        state
            .stats
            .registered
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let refuse = |message: &str| {
            let mut inner = state.inner.lock().unwrap();
            inner.upload_refusal_seq += 1;
            let seq = inner.upload_refusal_seq;
            inner.upload_refusals.push_back((seq, message.into()));
        };
        let seqs = || {
            let inner = state.inner.lock().unwrap();
            (inner.file_upload_seq, inner.upload_refusal_seq)
        };
        let before = seqs();
        assert!(!answered_early(&state, "mine", before.0, before.1));
        outcome(&state, "a.wav", false, "a.wav: not a .wav file", "theirs");
        assert!(
            !answered_early(&state, "mine", before.0, before.1),
            "another's"
        );
        outcome(&state, "a.wav", false, "a.wav: not a .wav file", "mine");
        assert!(
            answered_early(&state, "mine", before.0, before.1),
            "its own"
        );

        let before = seqs();
        refuse("operator may not send this control");
        assert!(
            answered_early(&state, "mine", before.0, before.1),
            "refused"
        );
        let started = std::time::Instant::now();
        let got = wait_for_stored(
            &state,
            STORE_FILTERS,
            "a.wav",
            "mine",
            false,
            before,
            state.osc_tx.mark(),
            Duration::from_secs(5),
        );
        assert_eq!(
            got,
            Stored::No("the engine refused the upload: operator may not send this control".into())
        );
        assert!(started.elapsed() < Duration::from_secs(1), "at once");
        // An earlier refusal is not this upload's.
        let before = seqs();
        assert!(!answered_early(&state, "mine", before.0, before.1));
    }

    /// A retry waits for the same engine to be registered again, and gives
    /// up when Studio is pointed at another.
    #[test]
    fn a_retry_waits_for_the_same_engine() {
        use std::sync::atomic::Ordering;
        let state = crate::host::commands::tests::state();
        let engine: std::net::SocketAddr = "192.0.2.1:9000".parse().unwrap();
        *state.stats.target.lock().unwrap() = Some(engine);
        state.stats.registered.store(false, Ordering::Relaxed);
        let short = Duration::from_millis(200);
        assert!(wait_for_engine(&state, Some(engine), short).is_err());
        state.stats.registered.store(true, Ordering::Relaxed);
        crate::host::commands::tests::announce_nothing(&state);
        assert!(wait_for_engine(&state, Some(engine), short).is_err());
        crate::host::commands::tests::announce(&state);
        assert_eq!(wait_for_engine(&state, Some(engine), short), Ok(()));
        state.jobs.shutdown();
        let closing = wait_for_engine(&state, Some(engine), short).unwrap_err();
        assert!(closing.contains("closing"), "{closing}");
        *state.stats.target.lock().unwrap() = Some("192.0.2.2:9000".parse().unwrap());
        let moved = wait_for_engine(&state, Some(engine), short).unwrap_err();
        assert!(moved.contains("another engine"), "{moved}");
    }

    #[test]
    fn the_engine_shares_files_when_its_probe_reads_back() {
        let dir = std::env::temp_dir();
        let token = "0123456789abcdef0123456789abcdef";
        // Named as the engine names it now: its pid, then its token.
        let path = dir.join(format!(
            "omniphony-engine-{}9-{token}.locality",
            std::process::id()
        ));
        std::fs::write(&path, token).unwrap();
        let here = path.to_string_lossy();
        assert!(probe_reads_back(&here, token));
        // Another token, a short one, no file: no proof.
        assert!(!probe_reads_back(&here, "ffffffffffffffffffffffffffffffff"));
        assert!(!probe_reads_back(&here, &token[..31]));
        let missing = dir.join("omniphony-engine-1.locality");
        let _ = std::fs::remove_file(&missing);
        assert!(!probe_reads_back(&missing.to_string_lossy(), token));
        // Parsed from the capabilities, nothing opened.
        let caps = serde_json::json!({ "locality": { "path": here, "token": token } });
        assert_eq!(
            locality_probe(&caps),
            Some((here.to_string(), token.to_string()))
        );
        assert_eq!(locality_probe(&serde_json::json!({})), None);
        assert_eq!(
            locality_probe(&serde_json::json!({ "locality": null })),
            None
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Only an engine's probe file on a local disk is ever opened: never a
    /// network path, a path that climbs, a relative one, or another name.
    #[test]
    fn only_a_local_probe_file_is_opened() {
        let ok = std::env::temp_dir().join("omniphony-engine-42.locality");
        assert!(is_probe_path(&ok));
        let named = std::env::temp_dir()
            .join("omniphony-engine-42-0123456789abcdef0123456789abcdef.locality");
        assert!(is_probe_path(&named));
        for refused in [
            r"\\attacker\share\omniphony-engine-1.locality",
            r"\\?\UNC\attacker\share\omniphony-engine-1.locality",
            "//attacker/share/omniphony-engine-1.locality",
            "omniphony-engine-1.locality",
            "/tmp/../etc/omniphony-engine-1.locality",
            "/tmp/omniphony-engine-.locality",
            "/tmp/omniphony-engine-1.txt",
            "/tmp/omniphony-engine-1-.locality",
            "/tmp/omniphony-engine-1-0123.locality",
            "/tmp/omniphony-engine--0123456789abcdef0123456789abcdef.locality",
            "/tmp/omniphony-engine-1-0123456789ABCDEF0123456789abcdef.locality",
            "/tmp/omniphony-engine-1-0123456789abcdef0123456789abcdef-2.locality",
            "/tmp/passwd",
        ] {
            assert!(!is_probe_path(Path::new(refused)), "{refused}");
        }
    }

    /// A pipe at the probe's path is never waited on.
    #[cfg(unix)]
    #[test]
    fn a_pipe_at_the_probe_path_is_not_read() {
        let path =
            std::env::temp_dir().join(format!("omniphony-engine-{}7.locality", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        if made.is_ok_and(|s| s.success()) {
            assert!(!probe_reads_back(
                &path.to_string_lossy(),
                "0123456789abcdef0123456789abcdef"
            ));
            let _ = std::fs::remove_file(&path);
        }
    }
}
