//! Upload of a file into one of the engine's stores, and their listing
//! (`renderer::managed_files`, `docs/remote-control.md` part A).
//!
//! A client that does not share a file system with the engine sends the file
//! itself: `begin [store, name, total_bytes]`, `chunk [index, blob]` in
//! order, `end [chunk_count]`. The bytes go to a staging file of their own in
//! the store as they arrive, never held in memory, and the file takes its
//! name only once it is whole and its header is what the store holds.
//!
//! The outcome is published on `/omniphony/state/file/upload`, followed by
//! the store's listing on `/omniphony/state/file/list`.
//!
//! One transfer at a time, in a [`FileUpload`] slot the control listener
//! holds (not the process: two listeners, two slots). The same rules as the
//! HRTF upload's (`orender_engine::osc::hrtf_upload`, which explains them):
//!
//! **A transfer is its sender's.** It belongs to the sender of the `begin`
//! that opened it until it ends. A chunk or an `end` from anyone else is
//! refused to that sender ([`Refusal::NotOwner`]) and changes nothing.
//!
//! **A transfer that will never finish is dropped, and leaves nothing on
//! disk.** It ends, its staging file deleted unless it took its name, when:
//!
//! - its owner's `end` matches what was received (stored, once its header
//!   is checked) or does not (dropped);
//! - one of its owner's chunks is out of sequence, overruns the announced
//!   size or cannot be written, or its owner begins again (a valid `begin`
//!   replaces it, a refused one drops it);
//! - another sender begins a transfer: the newer one wins;
//! - the listener waited the idle time in all without accepting anything of
//!   it ([`FileUpload::waited`]);
//! - its owner's stream connection closed ([`FileUpload::closed`]);
//! - the slot is dropped (the listener ends).
//!
//! Each of these but the last publishes the transfer's outcome, `stored` or
//! `error`.
//!
//! The staging file has a name no other transfer has (a second engine
//! writing into the same store included), created anew, never opened
//! through something already there; uploads in progress are not listed.
//! One an engine left when it died without dropping its slot (a crash, a
//! kill) is deleted by a later `begin` in the same store, once nothing has
//! written to it for [`STALE_STAGING`].

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rosc::{OscMessage, OscType};

use renderer::managed_files::{self, Store};

use crate::osc::{BroadcastUpdate, BroadcastValue, ControlEffects, parse_string_arg};
use crate::osc_contract as c;

/// How much of an upload is written between two flushes to storage: what
/// the flush at its end may still have to write, on the control thread.
pub const SYNC_EVERY: u64 = 1 << 20;

/// How long the listener may wait, in all, without accepting a chunk of a
/// transfer before dropping it: the HRTF upload's.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

struct Upload<O> {
    owner: O,
    store: Store,
    name: String,
    /// The id its client gave it at `begin` (empty if none), echoed in its
    /// outcome so that the client knows the outcome is its own.
    id: String,
    total: u64,
    written: u64,
    /// What of `written` was last flushed to storage.
    synced: u64,
    chunks: u32,
    dir: PathBuf,
    /// The staging file, until it takes the upload's name.
    part: Option<PathBuf>,
    file: File,
    /// What the listener waited, in all, since `begin` or the last accepted
    /// chunk.
    waited: Duration,
}

impl<O> Drop for Upload<O> {
    /// An upload that ends without taking its name leaves nothing behind.
    fn drop(&mut self) {
        if let Some(part) = self.part.take() {
            let _ = std::fs::remove_file(part);
        }
    }
}

/// Why a chunk or an `end` was refused to its sender, the open transfer, if
/// any, untouched.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No transfer is open.
    NoTransfer,
    /// The open transfer is another sender's.
    NotOwner,
    /// Not the arguments the address takes.
    Malformed(&'static str),
}

/// What an owner's `end` did: its outcome, and the file it stored, if it
/// did, for the engine to reload what uses it.
pub struct Ended {
    pub effects: ControlEffects,
    pub stored: Option<Stored>,
}

/// A file an upload stored.
pub struct Stored {
    pub store: Store,
    /// Its path.
    pub file: PathBuf,
}

/// The upload slot. `O` identifies a sender (the engine's `Peer`).
pub struct FileUpload<O> {
    open: Option<Upload<O>>,
    idle_timeout: Duration,
}

impl<O> Default for FileUpload<O> {
    fn default() -> Self {
        Self::with_idle_timeout(IDLE_TIMEOUT)
    }
}

/// The longest upload id a client may give: what it carries back.
pub const MAX_UPLOAD_ID: usize = 64;

/// The upload id in `arg`, if it is one: up to [`MAX_UPLOAD_ID`] visible
/// ASCII characters. Anything else is no id.
fn upload_id(arg: Option<&OscType>) -> String {
    match arg {
        Some(OscType::String(id))
            if !id.is_empty()
                && id.len() <= MAX_UPLOAD_ID
                && id.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            id.clone()
        }
        _ => String::new(),
    }
}

/// `/state/file/upload [store, name, status, message, id?]`: `id` only when
/// the upload's client gave one.
fn outcome(
    effects: &mut ControlEffects,
    store: &str,
    name: &str,
    status: &str,
    message: &str,
    id: &str,
) {
    let fields: &[&str] = if id.is_empty() {
        &[store, name, status, message]
    } else {
        &[store, name, status, message, id]
    };
    effects.broadcasts.push(BroadcastUpdate {
        addr: c::STATE_FILE_UPLOAD.to_string(),
        value: BroadcastValue::Args(
            fields
                .iter()
                .map(|text| OscType::String(text.to_string()))
                .collect(),
        ),
    });
    effects.log_message = Some(if message.is_empty() {
        format!("file upload {status}: {store}/{name}")
    } else {
        format!("file upload {status}: {store}/{name}: {message}")
    });
}

fn listing(effects: &mut ControlEffects, config_dir: &Path, store: Store) {
    let files: Vec<serde_json::Value> = managed_files::list(config_dir, store)
        .into_iter()
        .map(|(name, bytes)| serde_json::json!({ "name": name, "bytes": bytes }))
        .collect();
    effects.broadcasts.push(BroadcastUpdate {
        addr: c::STATE_FILE_LIST.to_string(),
        value: BroadcastValue::Args(vec![
            OscType::String(store.name().to_string()),
            OscType::String(serde_json::Value::Array(files).to_string()),
        ]),
    });
}

fn total_bytes(arg: Option<&OscType>) -> u64 {
    match arg {
        Some(OscType::Int(n)) if *n > 0 => *n as u64,
        Some(OscType::Long(n)) if *n > 0 => *n as u64,
        _ => 0,
    }
}

/// How long a staging file may go unwritten before a `begin` in its store
/// deletes it: left by an engine that ended without dropping its upload (a
/// crash, a kill). Far above [`IDLE_TIMEOUT`], after which a live transfer
/// is dropped by its own listener.
pub const STALE_STAGING: Duration = Duration::from_secs(600);

fn is_staging_name(name: &str) -> bool {
    name.starts_with(".upload-") && name.ends_with(".part")
}

/// Delete the staging files in `dir` nothing has written to for
/// [`STALE_STAGING`]. Only regular files are touched, never a link.
fn sweep_stale_staging(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_staging_name) {
            continue;
        }
        let path = entry.path();
        let stale = std::fs::symlink_metadata(&path).is_ok_and(|meta| {
            meta.file_type().is_file()
                && meta
                    .modified()
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|age| age >= STALE_STAGING)
        });
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Create a staging file in `dir`, under a name no other one has: created
/// anew (never through a file or a link already there), and a hidden name
/// with no store extension, so never listed nor selected. Of a fixed length,
/// whatever the upload's name: a name the store takes always has one.
fn create_part(dir: &Path) -> std::io::Result<(PathBuf, File)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut attempt = 0;
    loop {
        let part = dir.join(format!(
            ".upload-{}-{}-{nanos:08x}.part",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&part)
        {
            Ok(file) => return Ok((part, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

impl<O> FileUpload<O> {
    pub fn with_idle_timeout(idle_timeout: Duration) -> Self {
        Self {
            open: None,
            idle_timeout,
        }
    }

    /// A transfer is open.
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }
}

impl<O: PartialEq> FileUpload<O> {
    /// Drop the open transfer if it is `sender`'s.
    fn drop_own(&mut self, sender: &O) -> Option<Upload<O>> {
        if self.open.as_ref().is_some_and(|up| up.owner == *sender) {
            self.open.take()
        } else {
            None
        }
    }

    /// `begin [store, name, total_bytes]` from `sender`, into the stores
    /// under `config_dir`.
    pub fn begin(
        &mut self,
        sender: O,
        msg: &OscMessage,
        config_dir: Option<&Path>,
    ) -> ControlEffects {
        let mut effects = ControlEffects::default();
        let store_name = parse_string_arg(msg.args.first()).unwrap_or_default();
        // Validated as sent: trimmed, "Room.wav " would silently become
        // another file's name.
        // `parse_string_arg` trims: read the name as it came.
        let name = match msg.args.get(1) {
            Some(OscType::String(name)) => name.as_str(),
            _ => "",
        };
        let total = total_bytes(msg.args.get(2));
        let id = upload_id(msg.args.get(3));
        let opened = (|| {
            let store = Store::from_name(&store_name)
                .ok_or_else(|| format!("unknown store {store_name:?}"))?;
            if !managed_files::is_creatable_store_name(store, name) {
                return Err(format!(
                    "not a file name this store takes (a bare name ending in .{})",
                    store.extensions().join(" or .")
                ));
            }
            if total == 0 || total > store.max_bytes() {
                return Err(format!(
                    "size {total} out of bounds (1 to {} bytes)",
                    store.max_bytes()
                ));
            }
            let config_dir = config_dir.ok_or("the engine has no config directory")?;
            let dir = managed_files::store_dir(config_dir, store);
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            sweep_stale_staging(&dir);
            let (part, file) = create_part(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            Ok((store, config_dir.to_path_buf(), part, file))
        })();
        match opened {
            Ok((store, dir, part, file)) => {
                if let Some(replaced) = self.open.take() {
                    let by = if replaced.owner == sender {
                        "its client"
                    } else {
                        "another client"
                    };
                    outcome(
                        &mut effects,
                        replaced.store.name(),
                        &replaced.name,
                        "error",
                        &format!("dropped: a new upload was begun by {by}"),
                        &replaced.id,
                    );
                }
                let started = format!(
                    "file upload started: {}/{name} ({total} bytes)",
                    store.name()
                );
                effects.log_message = Some(match effects.log_message.take() {
                    Some(replaced) => format!("{replaced}; {started}"),
                    None => started,
                });
                self.open = Some(Upload {
                    owner: sender,
                    store,
                    name: name.to_string(),
                    id: id.clone(),
                    total,
                    written: 0,
                    synced: 0,
                    chunks: 0,
                    dir,
                    part: Some(part),
                    file,
                    waited: Duration::ZERO,
                });
            }
            Err(message) => {
                // The sender's own transfer goes, and is reported; another's
                // stays.
                if let Some(dropped) = self.drop_own(&sender) {
                    outcome(
                        &mut effects,
                        dropped.store.name(),
                        &dropped.name,
                        "error",
                        "dropped: its client began another upload, which was refused",
                        &dropped.id,
                    );
                }
                let dropped_log = effects.log_message.take();
                outcome(&mut effects, &store_name, name, "error", &message, &id);
                if let Some(dropped_log) = dropped_log {
                    effects.log_message = effects
                        .log_message
                        .take()
                        .map(|refused| format!("{dropped_log}; {refused}"));
                }
            }
        }
        effects
    }

    /// `chunk [index, blob]` from `sender`.
    pub fn chunk(&mut self, sender: &O, msg: &OscMessage) -> Result<ControlEffects, Refusal> {
        let (Some(OscType::Int(index)), Some(OscType::Blob(data))) =
            (msg.args.first(), msg.args.get(1))
        else {
            return Err(Refusal::Malformed("expected a chunk index and a blob"));
        };
        let upload = self.open.as_mut().ok_or(Refusal::NoTransfer)?;
        if upload.owner != *sender {
            return Err(Refusal::NotOwner);
        }
        let mut effects = ControlEffects::default();
        // The count of chunks is 32 bits: one more than it holds (of empty
        // chunks, which nothing else bounds) is out of sequence.
        let failure = if u32::try_from(*index) != Ok(upload.chunks) || upload.chunks == u32::MAX {
            Some("chunk out of sequence".to_string())
        } else if data.len() as u64 > upload.total - upload.written {
            Some("more bytes than announced".to_string())
        } else {
            upload
                .file
                .write_all(data)
                .and_then(|()| {
                    // Flushed as it comes, a little at a time: the end's
                    // flush, on the control thread every client waits on,
                    // is then of the last few MB only, not of the file.
                    let written = upload.written + data.len() as u64;
                    if written - upload.synced >= SYNC_EVERY {
                        upload.file.sync_data()?;
                        upload.synced = written;
                    }
                    Ok(())
                })
                .err()
                .map(|e| e.to_string())
        };
        match failure {
            None => {
                upload.written += data.len() as u64;
                upload.chunks += 1;
                upload.waited = Duration::ZERO;
            }
            Some(message) => {
                if let Some(upload) = self.open.take() {
                    outcome(
                        &mut effects,
                        upload.store.name(),
                        &upload.name,
                        "error",
                        &format!("dropped: {message}"),
                        &upload.id,
                    );
                }
            }
        }
        Ok(effects)
    }

    /// `end [chunk_count]` from `sender`: the transfer is stored if it is
    /// whole and its header is the store's, dropped otherwise.
    pub fn end(&mut self, sender: &O, msg: &OscMessage) -> Result<Ended, Refusal> {
        let Some(OscType::Int(chunks)) = msg.args.first() else {
            return Err(Refusal::Malformed("expected a chunk count"));
        };
        match self.open.as_ref() {
            None => return Err(Refusal::NoTransfer),
            Some(up) if up.owner != *sender => return Err(Refusal::NotOwner),
            Some(_) => {}
        }
        let mut upload = self.open.take().ok_or(Refusal::NoTransfer)?;
        let mut effects = ControlEffects::default();
        let (store, name, id) = (upload.store, upload.name.clone(), upload.id.clone());
        let finished = (|| {
            if u32::try_from(*chunks) != Ok(upload.chunks) || upload.written != upload.total {
                return Err(format!(
                    "incomplete: {}/{} bytes, {}/{chunks} chunks",
                    upload.written, upload.total, upload.chunks
                ));
            }
            let mut head = [0u8; 16];
            let read = upload
                .file
                .seek(SeekFrom::Start(0))
                .and_then(|_| upload.file.read(&mut head))
                .map_err(|e| e.to_string())?;
            store.check_header(&name, &head[..read])?;
            upload.file.sync_all().map_err(|e| e.to_string())?;
            let part = upload.part.as_ref().ok_or("no staging file")?;
            let target = managed_files::store_dir(&upload.dir, store).join(&name);
            std::fs::rename(part, &target).map_err(|e| format!("{}: {e}", target.display()))?;
            // It took its name: nothing left to delete.
            upload.part = None;
            Ok(target)
        })();
        let stored = match finished {
            Ok(target) => {
                outcome(&mut effects, store.name(), &name, "stored", "", &id);
                listing(&mut effects, &upload.dir, store);
                Some(Stored {
                    store,
                    file: target,
                })
            }
            Err(message) => {
                outcome(&mut effects, store.name(), &name, "error", &message, &id);
                None
            }
        };
        Ok(Ended { effects, stored })
    }

    /// The listener waited `wait` for a packet, which it has not dispatched
    /// yet: the transfer it waited the idle time for in all, without
    /// accepting anything of it, is dropped.
    pub fn waited(&mut self, wait: Duration) -> Option<ControlEffects> {
        let up = self.open.as_mut()?;
        up.waited = up.waited.saturating_add(wait);
        if up.waited < self.idle_timeout {
            return None;
        }
        self.expire("nothing received for too long")
    }

    /// `peer`'s stream connection closed, and everything it sent before has
    /// been dispatched: its transfer is dropped. Anyone else's stays.
    pub fn closed(&mut self, peer: &O) -> Option<ControlEffects> {
        if self.open.as_ref()?.owner != *peer {
            return None;
        }
        self.expire("its client disconnected")
    }

    fn expire(&mut self, why: &str) -> Option<ControlEffects> {
        let up = self.open.take()?;
        let mut effects = ControlEffects::default();
        outcome(
            &mut effects,
            up.store.name(),
            &up.name,
            "error",
            &format!("dropped at {}/{} bytes: {why}", up.written, up.total),
            &up.id,
        );
        Some(effects)
    }
}

/// `list [store]`: the store's listing, under `config_dir`.
pub fn list(msg: &OscMessage, config_dir: Option<&Path>) -> ControlEffects {
    let mut effects = ControlEffects::default();
    let store_name = parse_string_arg(msg.args.first()).unwrap_or_default();
    match (Store::from_name(&store_name), config_dir) {
        (Some(store), Some(dir)) => listing(&mut effects, dir, store),
        _ => effects.log_message = Some(format!("file list: unknown store {store_name:?}")),
    }
    effects
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sender as the engine knows one.
    type Who = u8;
    const A: Who = 1;
    const B: Who = 2;

    const WAV: &[u8] = b"RIFF\x04\0\0\0WAVEfmt data";

    fn msg(addr: &str, args: Vec<OscType>) -> OscMessage {
        OscMessage {
            addr: addr.to_string(),
            args,
        }
    }

    fn s(text: &str) -> OscType {
        OscType::String(text.to_string())
    }

    fn status(effects: &ControlEffects) -> Option<(String, String)> {
        effects.broadcasts.iter().find_map(|update| {
            if update.addr != c::STATE_FILE_UPLOAD {
                return None;
            }
            let BroadcastValue::Args(args) = &update.value else {
                return None;
            };
            match (&args[2], &args[3]) {
                (OscType::String(status), OscType::String(message)) => {
                    Some((status.clone(), message.clone()))
                }
                _ => None,
            }
        })
    }

    fn status_of(effects: &ControlEffects) -> Option<String> {
        status(effects).map(|(status, _)| status)
    }

    /// A store of its own, deleted with it.
    struct Stores(PathBuf);

    impl Stores {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "file-upload-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn filters(&self) -> PathBuf {
            self.0.join("filters")
        }

        /// Everything in the filters store, staging files included.
        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.filters())
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }

        fn staged(&self) -> usize {
            self.entries()
                .iter()
                .filter(|name| name.ends_with(".part"))
                .count()
        }
    }

    impl Drop for Stores {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Slot<'a> {
        slot: FileUpload<Who>,
        stores: &'a Stores,
    }

    impl<'a> Slot<'a> {
        fn new(stores: &'a Stores) -> Self {
            Self {
                slot: FileUpload::default(),
                stores,
            }
        }

        fn begin_in(&mut self, who: Who, store: &str, name: &str, total: i32) -> ControlEffects {
            self.slot.begin(
                who,
                &msg(
                    c::CONTROL_FILE_UPLOAD_BEGIN,
                    vec![s(store), s(name), OscType::Int(total)],
                ),
                Some(&self.stores.0),
            )
        }

        fn begin(&mut self, who: Who, name: &str, total: usize) -> ControlEffects {
            self.begin_in(who, "filters", name, total as i32)
        }

        fn chunk(&mut self, who: Who, index: i32, data: &[u8]) -> Result<ControlEffects, Refusal> {
            self.slot.chunk(
                &who,
                &msg(
                    c::CONTROL_FILE_UPLOAD_CHUNK,
                    vec![OscType::Int(index), OscType::Blob(data.to_vec())],
                ),
            )
        }

        fn end(&mut self, who: Who, chunks: i32) -> Result<ControlEffects, Refusal> {
            self.slot
                .end(
                    &who,
                    &msg(c::CONTROL_FILE_UPLOAD_END, vec![OscType::Int(chunks)]),
                )
                .map(|ended| ended.effects)
        }
    }

    /// A name is judged as it came on the wire: one with a space at either
    /// end is refused, never trimmed into another file's name, and the
    /// transfer in progress is left alone.
    #[test]
    fn an_upload_name_is_judged_as_sent() {
        let stores = Stores::new("untrimmed");
        let mut up = Slot::new(&stores);
        assert!(status(&up.begin(A, "Room.wav", WAV.len())).is_none());
        for name in ["Room.wav ", " Room.wav"] {
            let refused = up.begin(B, name, WAV.len());
            assert_eq!(
                status(&refused).map(|(s, _)| s),
                Some("error".into()),
                "{name:?}"
            );
        }
        up.chunk(A, 0, WAV).unwrap();
        assert_eq!(
            status(&up.end(A, 1).unwrap()),
            Some(("stored".into(), String::new()))
        );
    }

    /// The id a client gives its upload comes back in every outcome of it,
    /// so that among the outcomes every client receives it knows its own;
    /// an upload begun without one is answered as before.
    #[test]
    fn an_upload_id_comes_back_in_its_outcome() {
        let stores = Stores::new("id");
        let mut up = Slot::new(&stores);
        let ids = |effects: &ControlEffects| -> Vec<Option<String>> {
            effects
                .broadcasts
                .iter()
                .filter(|u| u.addr == c::STATE_FILE_UPLOAD)
                .map(|u| match &u.value {
                    BroadcastValue::Args(args) => match args.get(4) {
                        Some(OscType::String(id)) => Some(id.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        };
        let begin = |up: &mut Slot, who, id: &str| {
            up.slot.begin(
                who,
                &msg(
                    c::CONTROL_FILE_UPLOAD_BEGIN,
                    vec![
                        s("filters"),
                        s("left.wav"),
                        OscType::Int(WAV.len() as i32),
                        s(id),
                    ],
                ),
                Some(&stores.0),
            )
        };
        assert!(ids(&begin(&mut up, A, "studio-1")).is_empty());
        // Displaced by another client: its outcome carries its own id.
        assert_eq!(
            ids(&begin(&mut up, B, "studio-2")),
            [Some("studio-1".into())]
        );
        up.chunk(B, 0, WAV).unwrap();
        assert_eq!(ids(&up.end(B, 1).unwrap()), [Some("studio-2".into())]);
        // A refused begin carries the id it was sent with.
        assert_eq!(ids(&up.begin_in(A, "filters", "x.txt", 4)), [None]);
        // An id that is not one is no id.
        let long = "x".repeat(MAX_UPLOAD_ID + 1);
        assert!(ids(&begin(&mut up, A, &long)).is_empty());
        up.chunk(A, 0, WAV).unwrap();
        assert_eq!(ids(&up.end(A, 1).unwrap()), [None]);
    }

    #[test]
    fn a_file_is_stored_whole_and_checked_or_not_at_all() {
        let stores = Stores::new("whole");
        let mut up = Slot::new(&stores);
        let filters = stores.filters();

        // Stored: two chunks, the header of a WAV file.
        assert!(status(&up.begin(A, "left.wav", WAV.len())).is_none());
        assert_eq!(stores.staged(), 1, "staged while it comes");
        assert!(status(&up.chunk(A, 0, &WAV[..5]).unwrap()).is_none());
        assert!(status(&up.chunk(A, 1, &WAV[5..]).unwrap()).is_none());
        let done = up.end(A, 2).unwrap();
        assert_eq!(status(&done), Some(("stored".into(), String::new())));
        assert!(done.broadcasts.iter().any(|u| u.addr == c::STATE_FILE_LIST));
        assert_eq!(std::fs::read(filters.join("left.wav")).unwrap(), WAV);
        assert_eq!(stores.entries(), ["left.wav"]);

        // Not what its name says: nothing is kept, the earlier file stays.
        up.begin(A, "left.wav", 4);
        up.chunk(A, 0, b"\x7fELF").unwrap();
        assert_eq!(status_of(&up.end(A, 1).unwrap()).unwrap(), "error");
        assert_eq!(std::fs::read(filters.join("left.wav")).unwrap(), WAV);

        // Out of sequence, too long, short: dropped.
        up.begin(A, "a.wav", 20);
        assert_eq!(status_of(&up.chunk(A, 1, b"x").unwrap()).unwrap(), "error");
        assert!(!up.slot.is_open());
        up.begin(A, "a.wav", 2);
        assert_eq!(
            status_of(&up.chunk(A, 0, b"xyz").unwrap()).unwrap(),
            "error"
        );
        up.begin(A, "a.wav", 20);
        up.chunk(A, 0, &WAV[..12]).unwrap();
        assert_eq!(status_of(&up.end(A, 1).unwrap()).unwrap(), "error");
        // A negative count, which nothing received matches: given up.
        up.begin(A, "a.wav", 20);
        assert_eq!(status_of(&up.end(A, -1).unwrap()).unwrap(), "error");
        assert_eq!(stores.entries(), ["left.wav"]);

        // Names that are not the store's, sizes out of bounds, no store.
        for (store, name, total) in [
            ("filters", "../a.wav", 4),
            ("filters", "a.so", 4),
            ("filters", "sub/a.wav", 4),
            ("filters", ".upload-1-2-3.part", 4),
            ("hrtf", "a.wav", 4),
            ("bridges", "a.wav", 4),
            ("filters", "a.wav", 0),
        ] {
            assert_eq!(
                status_of(&up.begin_in(A, store, name, total)),
                Some("error".to_string()),
                "{store}/{name} ({total})"
            );
        }
        assert_eq!(up.end(A, 0).err(), Some(Refusal::NoTransfer));
        assert_eq!(stores.entries(), ["left.wav"]);
    }

    /// A large upload is flushed to storage as it comes, every
    /// [`SYNC_EVERY`]: what the end still has to flush is less than that.
    #[test]
    fn a_large_upload_is_flushed_as_it_comes() {
        let stores = Stores::new("flushed");
        let mut up = Slot::new(&stores);
        let chunk = 512 * 1024;
        let mut file = WAV.to_vec();
        file.resize(3 * SYNC_EVERY as usize + 7, 0);
        assert!(status(&up.begin(A, "long.wav", file.len())).is_none());
        let mut chunks = 0;
        for (index, data) in file.chunks(chunk).enumerate() {
            assert!(status(&up.chunk(A, index as i32, data).unwrap()).is_none());
            let open = up.slot.open.as_ref().unwrap();
            assert!(open.written - open.synced < SYNC_EVERY, "chunk {index}");
            chunks += 1;
        }
        assert_eq!(up.slot.open.as_ref().unwrap().synced, 3 * SYNC_EVERY);
        let done = up.end(A, chunks).unwrap();
        assert_eq!(status(&done), Some(("stored".into(), String::new())));
        assert_eq!(
            std::fs::read(stores.filters().join("long.wav")).unwrap(),
            file
        );
    }

    /// Nothing another sender sends feeds, ends or gives up a transfer: it is
    /// refused, and the owner's upload completes as if it had not been.
    #[test]
    fn a_transfer_is_its_senders() {
        let stores = Stores::new("owner");
        let mut up = Slot::new(&stores);
        up.begin(A, "left.wav", WAV.len());
        up.chunk(A, 0, &WAV[..5]).unwrap();
        assert_eq!(up.chunk(B, 1, b"XXXXXXX").err(), Some(Refusal::NotOwner));
        assert_eq!(up.end(B, 1).err(), Some(Refusal::NotOwner));
        assert_eq!(up.end(B, -1).err(), Some(Refusal::NotOwner));
        assert_eq!(up.end(B, 2).err(), Some(Refusal::NotOwner));
        // A malformed message is refused before it is anyone's.
        assert!(matches!(
            up.slot
                .chunk(&B, &msg(c::CONTROL_FILE_UPLOAD_CHUNK, vec![])),
            Err(Refusal::Malformed(_))
        ));
        // A refused begin of another sender's leaves the transfer alone.
        assert_eq!(status_of(&up.begin(B, "../x.wav", 4)).unwrap(), "error");
        assert!(up.slot.is_open());

        up.chunk(A, 1, &WAV[5..]).unwrap();
        assert_eq!(status_of(&up.end(A, 2).unwrap()).unwrap(), "stored");
        assert_eq!(
            std::fs::read(stores.filters().join("left.wav")).unwrap(),
            WAV
        );
        assert_eq!(up.chunk(A, 2, b"x").err(), Some(Refusal::NoTransfer));
    }

    /// A newer begin wins, the owner's or another's; a refused begin drops
    /// only its sender's own. Each dropped transfer is reported and leaves
    /// nothing on disk.
    #[test]
    fn a_newer_begin_replaces_and_a_refused_one_drops_only_its_own() {
        let stores = Stores::new("replace");
        let mut up = Slot::new(&stores);
        up.begin(A, "a.wav", WAV.len());
        up.chunk(A, 0, &WAV[..5]).unwrap();
        let replaced = up.begin(B, "b.wav", WAV.len());
        assert_eq!(
            status(&replaced),
            Some((
                "error".into(),
                "dropped: a new upload was begun by another client".into()
            ))
        );
        assert_eq!(stores.staged(), 1);
        assert_eq!(up.chunk(A, 1, &WAV[5..]).err(), Some(Refusal::NotOwner));
        // B's own refused begin drops B's transfer, and both are reported.
        let refused = up.begin(B, "b.so", 4);
        let reported: Vec<_> = refused
            .broadcasts
            .iter()
            .filter(|u| u.addr == c::STATE_FILE_UPLOAD)
            .filter_map(|u| match &u.value {
                BroadcastValue::Args(args) => match &args[1] {
                    OscType::String(name) => Some(name.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(reported, ["b.wav", "b.so"]);
        assert!(!up.slot.is_open());
        assert_eq!(stores.staged(), 0);

        // The owner begins again: the new one replaces its old one.
        up.begin(A, "a.wav", 20);
        let again = up.begin(A, "a.wav", WAV.len());
        assert_eq!(
            status(&again).unwrap().1,
            "dropped: a new upload was begun by its client"
        );
        assert_eq!(stores.staged(), 1);
        up.chunk(A, 0, WAV).unwrap();
        assert_eq!(status_of(&up.end(A, 1).unwrap()).unwrap(), "stored");
        assert_eq!(stores.entries(), ["a.wav"]);
    }

    /// Idle time, the owner's connection closing, the slot dropped: the
    /// transfer goes and its staging file with it. Another sender's close
    /// takes nothing, and an accepted chunk restarts the idle count.
    #[test]
    fn a_transfer_that_will_never_finish_leaves_nothing() {
        let stores = Stores::new("expire");
        let mut up = Slot::new(&stores);
        let half = IDLE_TIMEOUT / 2;

        up.begin(A, "a.wav", WAV.len());
        assert!(up.slot.waited(half).is_none());
        up.chunk(A, 0, &WAV[..5]).unwrap();
        assert!(
            up.slot.waited(half).is_none(),
            "the chunk restarted the count"
        );
        assert!(
            up.slot.closed(&B).is_none(),
            "another's close takes nothing"
        );
        let expired = up.slot.waited(half).expect("idle");
        assert_eq!(
            status(&expired),
            Some((
                "error".into(),
                format!(
                    "dropped at 5/{} bytes: nothing received for too long",
                    WAV.len()
                )
            ))
        );
        assert_eq!(stores.staged(), 0);
        assert_eq!(up.chunk(A, 1, &WAV[5..]).err(), Some(Refusal::NoTransfer));

        up.begin(A, "a.wav", WAV.len());
        let closed = up.slot.closed(&A).expect("closed");
        assert!(
            status(&closed)
                .unwrap()
                .1
                .ends_with("its client disconnected")
        );
        assert_eq!(stores.staged(), 0);
        assert!(up.slot.closed(&A).is_none());

        up.begin(A, "a.wav", WAV.len());
        assert_eq!(stores.staged(), 1);
        drop(up);
        assert_eq!(stores.entries(), Vec::<String>::new());
    }

    /// Two slots (two listeners, or two engines on one store) never share a
    /// staging file, and each stores whole what its own sender sent.
    #[test]
    fn two_slots_on_one_store_do_not_mix_their_bytes() {
        let stores = Stores::new("two");
        let mut first = Slot::new(&stores);
        let mut second = Slot::new(&stores);
        let other = b"RF64\x04\0\0\0WAVEfmt more";
        first.begin(A, "same.wav", WAV.len());
        second.begin(A, "same.wav", other.len());
        assert_eq!(stores.staged(), 2);
        first.chunk(A, 0, WAV).unwrap();
        second.chunk(A, 0, other).unwrap();
        assert_eq!(status_of(&first.end(A, 1).unwrap()).unwrap(), "stored");
        assert_eq!(
            std::fs::read(stores.filters().join("same.wav")).unwrap(),
            WAV
        );
        assert_eq!(status_of(&second.end(A, 1).unwrap()).unwrap(), "stored");
        assert_eq!(
            std::fs::read(stores.filters().join("same.wav")).unwrap(),
            other
        );
        assert_eq!(stores.entries(), ["same.wav"]);
    }

    /// A staging file a dead engine left is deleted by the next `begin` in
    /// its store once nothing has written to it for the stale time; a recent
    /// one, a link, and a file of the store are not.
    #[test]
    fn a_begin_sweeps_staging_files_left_by_a_dead_engine() {
        let stores = Stores::new("sweep");
        let dir = stores.filters();
        std::fs::create_dir_all(&dir).unwrap();
        let old = std::time::SystemTime::now() - STALE_STAGING - Duration::from_secs(5);
        let make = |name: &str, aged: bool| {
            let file = File::create(dir.join(name)).unwrap();
            if aged {
                file.set_modified(old).unwrap();
            }
        };
        make(".upload-1-2-00000003.part", true);
        make(".upload-4-5-00000006.part", false);
        make("kept.wav", true);
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("kept.wav"), dir.join(".upload-7-8-00000009.part"))
            .unwrap();

        let mut up = Slot::new(&stores);
        up.begin(A, "a.wav", WAV.len());
        let left = stores.entries();
        assert!(
            !left.contains(&".upload-1-2-00000003.part".to_string()),
            "{left:?}"
        );
        assert!(left.contains(&".upload-4-5-00000006.part".to_string()));
        assert!(left.contains(&"kept.wav".to_string()));
        #[cfg(unix)]
        assert!(left.contains(&".upload-7-8-00000009.part".to_string()));
        assert_eq!(stores.staged(), if cfg!(unix) { 3 } else { 2 });
    }

    /// The longest name a store takes can be uploaded: the staging file's
    /// name does not grow with it.
    #[test]
    fn the_longest_store_name_is_uploaded() {
        let stores = Stores::new("long");
        let mut up = Slot::new(&stores);
        let name = format!("{}.wav", "n".repeat(251));
        assert!(status(&up.begin(A, &name, WAV.len())).is_none());
        up.chunk(A, 0, WAV).unwrap();
        assert_eq!(status_of(&up.end(A, 1).unwrap()).unwrap(), "stored");
    }
}
