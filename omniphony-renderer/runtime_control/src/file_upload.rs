//! Upload of a file into one of the engine's stores, and their listing
//! (`renderer::managed_files`, `docs/remote-control.md` part A).
//!
//! A client that does not share a file system with the engine sends the file
//! itself: `begin [store, name, total_bytes]`, `chunk [index, blob]` in
//! order, `end [chunk_count]`. The bytes go to `<name>.part` in the store as
//! they arrive, never held in memory, and the file takes its name only once
//! it is whole and its header is what the store holds. One upload at a time;
//! a new `begin` drops the one in progress.
//!
//! The outcome is published on `/omniphony/state/file/upload`, followed by
//! the store's listing on `/omniphony/state/file/list`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rosc::{OscMessage, OscType};

use renderer::managed_files::{self, Store};

use crate::context::RuntimeControlContext;
use crate::osc::{BroadcastUpdate, BroadcastValue, ControlEffects, parse_string_arg};
use crate::osc_contract as c;

struct Upload {
    store: Store,
    name: String,
    total: u64,
    written: u64,
    chunks: u32,
    part: PathBuf,
    file: File,
}

impl Upload {
    /// Drop the upload and what it wrote.
    fn discard(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.part);
    }
}

fn state() -> &'static Mutex<Option<Upload>> {
    static STATE: OnceLock<Mutex<Option<Upload>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

fn outcome(effects: &mut ControlEffects, store: &str, name: &str, status: &str, message: &str) {
    effects.broadcasts.push(BroadcastUpdate {
        addr: c::STATE_FILE_UPLOAD.to_string(),
        value: BroadcastValue::Args(
            [store, name, status, message]
                .into_iter()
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

pub(crate) fn begin(msg: &OscMessage, _ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    Some(begin_in(msg, managed_files::config_dir().as_deref()))
}

fn begin_in(msg: &OscMessage, config_dir: Option<&Path>) -> ControlEffects {
    let mut effects = ControlEffects::default();
    let store_name = parse_string_arg(msg.args.first()).unwrap_or_default();
    let name = parse_string_arg(msg.args.get(1)).unwrap_or_default();
    let name = name.trim();
    let total = total_bytes(msg.args.get(2));
    let mut slot = state().lock().unwrap();
    if let Some(previous) = slot.take() {
        previous.discard();
    }
    let opened = (|| {
        let store =
            Store::from_name(&store_name).ok_or_else(|| format!("unknown store {store_name:?}"))?;
        if !managed_files::is_store_name(store, name) {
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
        let dir = managed_files::store_dir(
            config_dir.ok_or("the engine has no config directory")?,
            store,
        );
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let part = dir.join(format!("{name}.part"));
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part)
            .map_err(|e| format!("{}: {e}", part.display()))?;
        Ok(Upload {
            store,
            name: name.to_string(),
            total,
            written: 0,
            chunks: 0,
            part,
            file,
        })
    })();
    match opened {
        Ok(upload) => {
            effects.log_message = Some(format!(
                "file upload started: {}/{} ({} bytes)",
                upload.store.name(),
                upload.name,
                upload.total
            ));
            *slot = Some(upload);
        }
        Err(message) => outcome(&mut effects, &store_name, name, "error", &message),
    }
    effects
}

pub(crate) fn chunk(msg: &OscMessage, _ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let (Some(OscType::Int(index)), Some(OscType::Blob(data))) =
        (msg.args.first(), msg.args.get(1))
    else {
        return Some(effects);
    };
    let mut slot = state().lock().unwrap();
    let Some(upload) = slot.as_mut() else {
        return Some(effects);
    };
    let failure = if *index < 0 || *index as u32 != upload.chunks {
        Some("chunk out of sequence".to_string())
    } else if upload.written + data.len() as u64 > upload.total {
        Some("more bytes than announced".to_string())
    } else {
        upload.file.write_all(data).err().map(|e| e.to_string())
    };
    match failure {
        None => {
            upload.written += data.len() as u64;
            upload.chunks += 1;
        }
        Some(message) => {
            let upload = slot.take().expect("checked above");
            let (store, name) = (upload.store.name(), upload.name.clone());
            upload.discard();
            outcome(&mut effects, store, &name, "error", &message);
        }
    }
    Some(effects)
}

pub(crate) fn end(msg: &OscMessage, _ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let chunks = match msg.args.first() {
        Some(OscType::Int(n)) if *n >= 0 => *n as u32,
        _ => u32::MAX,
    };
    let Some(mut upload) = state().lock().unwrap().take() else {
        outcome(&mut effects, "", "", "error", "end without begin");
        return Some(effects);
    };
    let (store, name) = (upload.store, upload.name.clone());
    let finished = (|| {
        if upload.chunks != chunks || upload.written != upload.total {
            return Err(format!(
                "incomplete: {}/{} bytes, {}/{} chunks",
                upload.written, upload.total, upload.chunks, chunks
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
        let target = upload.part.with_file_name(&name);
        std::fs::rename(&upload.part, &target).map_err(|e| format!("{}: {e}", target.display()))
    })();
    match finished {
        Ok(()) => {
            outcome(&mut effects, store.name(), &name, "stored", "");
            if let Some(dir) = upload.part.parent().and_then(Path::parent) {
                listing(&mut effects, dir, store);
            }
        }
        Err(message) => {
            upload.discard();
            outcome(&mut effects, store.name(), &name, "error", &message);
        }
    }
    Some(effects)
}

pub(crate) fn list(msg: &OscMessage, _ctx: &RuntimeControlContext) -> Option<ControlEffects> {
    let mut effects = ControlEffects::default();
    let store_name = parse_string_arg(msg.args.first()).unwrap_or_default();
    match (Store::from_name(&store_name), managed_files::config_dir()) {
        (Some(store), Some(dir)) => listing(&mut effects, &dir, store),
        _ => effects.log_message = Some(format!("file list: unknown store {store_name:?}")),
    }
    Some(effects)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The upload slot is one per process: these run as one test.
    #[test]
    fn a_file_is_stored_whole_and_checked_or_not_at_all() {
        let ctx = RuntimeControlContext::new(renderer::test_support::fixture_control());
        let dir = std::env::temp_dir().join(format!("file-upload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let begin = |store: &str, name: &str, total: i32| {
            begin_in(
                &msg(
                    c::CONTROL_FILE_UPLOAD_BEGIN,
                    vec![s(store), s(name), OscType::Int(total)],
                ),
                Some(&dir),
            )
        };
        let send = |index: i32, data: &[u8]| {
            chunk(
                &msg(
                    c::CONTROL_FILE_UPLOAD_CHUNK,
                    vec![OscType::Int(index), OscType::Blob(data.to_vec())],
                ),
                &ctx,
            )
            .unwrap()
        };
        let finish = |chunks: i32| {
            end(
                &msg(c::CONTROL_FILE_UPLOAD_END, vec![OscType::Int(chunks)]),
                &ctx,
            )
            .unwrap()
        };
        let filters = dir.join("filters");
        let wav = b"RIFF\x04\0\0\0WAVEfmt data";

        // Stored: two chunks, the header of a WAV file.
        assert!(status(&begin("filters", "left.wav", wav.len() as i32)).is_none());
        assert!(status(&send(0, &wav[..5])).is_none());
        assert!(status(&send(1, &wav[5..])).is_none());
        let done = finish(2);
        assert_eq!(status(&done), Some(("stored".into(), String::new())));
        assert!(done.broadcasts.iter().any(|u| u.addr == c::STATE_FILE_LIST));
        assert_eq!(std::fs::read(filters.join("left.wav")).unwrap(), wav);
        assert!(!filters.join("left.wav.part").exists());

        // Not what its name says: nothing is kept, the earlier file stays.
        begin("filters", "left.wav", 4);
        send(0, b"\x7fELF");
        assert_eq!(status(&finish(1)).unwrap().0, "error");
        assert_eq!(std::fs::read(filters.join("left.wav")).unwrap(), wav);
        assert!(!filters.join("left.wav.part").exists());

        // Out of sequence, too long, short: dropped.
        begin("filters", "a.wav", 20);
        assert_eq!(status(&send(1, b"x")).unwrap().0, "error");
        begin("filters", "a.wav", 2);
        assert_eq!(status(&send(0, b"xyz")).unwrap().0, "error");
        begin("filters", "a.wav", 20);
        send(0, &wav[..12]);
        assert_eq!(status(&finish(1)).unwrap().0, "error");
        assert!(!filters.join("a.wav").exists() && !filters.join("a.wav.part").exists());

        // Names that are not the store's, sizes out of bounds, no store.
        for (store, name, total) in [
            ("filters", "../a.wav", 4),
            ("filters", "a.so", 4),
            ("filters", "sub/a.wav", 4),
            ("hrtf", "a.wav", 4),
            ("bridges", "a.wav", 4),
            ("filters", "a.wav", 0),
        ] {
            assert_eq!(
                status(&begin(store, name, total)).map(|(status, _)| status),
                Some("error".to_string()),
                "{store}/{name} ({total})"
            );
        }
        assert_eq!(status(&finish(0)).unwrap().0, "error");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
