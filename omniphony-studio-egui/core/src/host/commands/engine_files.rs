//! Files the engine reads, chosen in Studio: a path when Studio and the
//! engine share a file system, an upload into one of the engine's stores
//! when they do not (`docs/remote-control.md`, part A).
//!
//! The engine keeps `hrtf/`, `filters/` and `clips/` under its config
//! directory and takes a bare file name wherever it takes a path. So a file
//! picked here for an engine on another machine is sent whole
//! (`/control/file/upload/*`), then named.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rosc::OscType;

use super::{OscControlMsg, SharedState, send_control};
use crate::osc::UploadFate;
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

/// Whether the engine's capabilities prove it is on this file system: the
/// probe file it advertises (`locality`) holds the token it advertises.
/// `None` when the engine advertises no probe (before contract revision 13).
pub fn capabilities_share_files(caps: &serde_json::Value) -> Option<bool> {
    let locality = caps.get("locality")?;
    let path = locality.get("path")?.as_str()?;
    let token = locality.get("token")?.as_str()?;
    if token.is_empty() {
        return None;
    }
    // A short file of the engine's own: read at most what the token takes.
    let mut found = Vec::new();
    let read = std::fs::File::open(path)
        .and_then(|file| file.take(token.len() as u64 + 1).read_to_end(&mut found));
    Some(read.is_ok() && found == token.as_bytes())
}

/// Whether a path chosen here means the same file to the engine. The
/// engine's own proof when it gives one; otherwise its address, as before.
pub fn engine_shares_files(state: &SharedState) -> bool {
    if let Some(shares) = state.inner.lock().unwrap().engine_shares_files {
        return shares;
    }
    state
        .stats
        .target
        .lock()
        .unwrap()
        .is_some_and(|target| target.ip().is_loopback())
}

/// What a picked file is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileUse {
    /// The clip the object test plays.
    ObjectClip,
    /// A speaker's room correction filter.
    CorrectionFilter { speaker: i32 },
    /// A room response set (BRIR).
    Brir,
}

impl FileUse {
    fn store(&self) -> &'static str {
        match self {
            FileUse::ObjectClip => STORE_CLIPS,
            FileUse::CorrectionFilter { .. } => STORE_FILTERS,
            FileUse::Brir => STORE_HRTF,
        }
    }

    /// Tell the engine to use `file`: a path, or a name in the store.
    fn select(&self, state: &SharedState, file: String) {
        match self {
            FileUse::ObjectClip => super::gain::control_object_test_clip(state, file),
            FileUse::CorrectionFilter { speaker } => {
                super::speakers::control_speaker_correction_filter(state, *speaker, Some(file))
            }
            FileUse::Brir => super::binaural::control_brir_file(state, &file),
        }
    }
}

/// Have the engine use the file at `path` on this machine. Sharing a file
/// system, the path is all it needs. Otherwise the file is uploaded to the
/// engine's store on a worker, then selected by name; a failure is logged,
/// and the engine's own refusal arrives on `/state/file/upload`.
pub fn use_file(state: &Arc<SharedState>, purpose: FileUse, path: String) {
    if engine_shares_files(state) {
        purpose.select(state, path);
        return;
    }
    let worker = Arc::clone(state);
    let started =
        state.jobs_start(
            move || match upload(&worker, purpose.store(), Path::new(&path)) {
                Ok((name, _)) => purpose.select(&worker, name),
                Err(error) => super::app::push_log(
                    &worker,
                    "error",
                    "upload",
                    format!("{path}: not sent to the engine: {error}"),
                ),
            },
        );
    if let Err(error) = started {
        super::app::push_log(state, "error", "upload", error);
    }
}

/// The name a file takes in a store: its own file name.
fn store_name(path: &Path) -> Result<String, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{}: no file name", path.display()))
}

/// Send the file at `path` into the engine's `store`, in chunks read from
/// disk as they go: a file is never held whole, here or in the control
/// queue. Blocks until the last chunk is queued; run it on a worker. Returns
/// the name the file has in the store, and the number of chunks sent.
pub fn upload(state: &SharedState, store: &str, path: &Path) -> Result<(String, u32), String> {
    let name = store_name(path)?;
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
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
    const SUPERSEDED: &str = "another upload was started meanwhile";
    let window = &state.stats.send_window;
    let link = &state.stats.upload_link;
    // As for the HRTF upload (`sofa::upload_to_renderer`): the listener
    // sends nothing of a transfer on another link than its `begin`, and
    // says so; the transfer is then begun again from the start of the file,
    // on the link there is now. The engine drops the one it had for it.
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(RETRY_PAUSE);
            file.seek(SeekFrom::Start(0))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let transfer = link.begin();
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
        queue(
            true,
            osc_contract::CONTROL_FILE_UPLOAD_BEGIN,
            vec![
                OscType::String(store.to_owned()),
                OscType::String(name.clone()),
                size.clone(),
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
        let chunks = send_chunks(
            &mut file,
            || on_stream,
            |index, chunk| {
                // The rest of a transfer the link was lost for is not sent.
                if !link.steady(transfer) {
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
        if let Some(chunks) = chunks {
            queue(
                false,
                osc_contract::CONTROL_FILE_UPLOAD_END,
                vec![OscType::Int(chunks)],
                0,
            );
        }
        // Not done until the listener has sent the `end` too, on that link.
        match (link.settled(transfer, queued.get(), PATIENCE), chunks) {
            (UploadFate::Delivered, Some(chunks)) => return Ok((name, chunks as u32)),
            (UploadFate::Delivered | UploadFate::LinkLost, _) => {}
            (UploadFate::Superseded, _) => return Err(SUPERSEDED.to_string()),
            (UploadFate::Stalled, _) => return Err(STALLED.to_string()),
        }
    }
    Err("the link to the engine kept changing, or there is no engine".to_string())
}

/// How many times an upload is begun before it is given up: once, and again
/// for each change of link under it.
const ATTEMPTS: u32 = 3;
/// How long an upload waits before it begins again.
const RETRY_PAUSE: Duration = Duration::from_millis(250);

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

    #[test]
    fn the_engine_shares_files_when_its_probe_reads_back() {
        let path = std::env::temp_dir().join(format!("studio-locality-{}", std::process::id()));
        std::fs::write(&path, "abc123").unwrap();
        let caps = |path: &str, token: &str| serde_json::json!({ "locality": { "path": path, "token": token } });
        let here = path.to_string_lossy();
        assert_eq!(capabilities_share_files(&caps(&here, "abc123")), Some(true));
        // Another token at that path, a longer file, no file: another machine.
        assert_eq!(
            capabilities_share_files(&caps(&here, "zzz999")),
            Some(false)
        );
        assert_eq!(capabilities_share_files(&caps(&here, "abc12")), Some(false));
        assert_eq!(
            capabilities_share_files(&caps("/nonexistent/omniphony.locality", "abc123")),
            Some(false)
        );
        // No probe advertised: no proof either way.
        assert_eq!(capabilities_share_files(&serde_json::json!({})), None);
        assert_eq!(
            capabilities_share_files(&serde_json::json!({ "locality": null })),
            None
        );
        let _ = std::fs::remove_file(&path);
    }
}
