//! Browse the sofacoustics.org SOFA database and manage the local HRTF cache.
//!
//! Ported from `src-tauri/src/commands/sofa_browser.rs`. The site serves plain
//! Apache directory indexes under a fixed root; we list entries
//! (subdirectories + `.sofa` files), download a chosen file into the cache
//! directory, and the caller then activates it through the existing
//! `control_hrir_source` command (`sofa:<local path>`).
//!
//! Two things the Tauri host got from its framework are parameters here. The
//! cache directory is passed in rather than resolved from an `AppHandle`, and
//! download progress is a callback rather than a webview event — the native
//! browser is one window, so the progress goes straight to the widget that
//! draws it.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use rosc::OscType;

use super::{OscControlMsg, SharedState, send_control};
use crate::osc_contract;

/// Fixed browse root. `path` arguments are relative to this and sanitised —
/// the browser can never escape it.
pub const ROOT: &str = "https://sofacoustics.org/data/";

/// One row of an index page.
#[derive(Clone, Debug)]
pub struct SofaEntry {
    /// Percent-encoded path segment as found in the index (append to the
    /// current path for navigation/download).
    pub href: String,
    /// Human-readable (percent-decoded) name.
    pub name: String,
    pub dir: bool,
    /// Size column as shown by the index ("1.6M", "-" for dirs).
    pub size: String,
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reject anything that could walk out of the root.
pub fn sanitize(rel: &str) -> Result<String, String> {
    let decoded = percent_decode(rel);
    if rel.starts_with('/') || rel.contains("://") {
        return Err("invalid path".into());
    }
    for seg in decoded.split('/') {
        if seg == ".." {
            return Err("invalid path".into());
        }
    }
    Ok(rel.to_string())
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(std::time::Duration::from_secs(60))
        .build()
}

pub fn parse_index(html: &str) -> Vec<SofaEntry> {
    let mut entries = Vec::new();
    for line in html.lines() {
        let Some(h0) = line.find("href=\"") else {
            continue;
        };
        let rest = &line[h0 + 6..];
        let Some(h1) = rest.find('"') else { continue };
        let href = &rest[..h1];
        // Skip sort links, parent/absolute links, and external URLs.
        if href.is_empty()
            || href.starts_with('?')
            || href.starts_with('/')
            || href.starts_with('#')
            || href.contains("://")
            || href == "../"
        {
            continue;
        }
        let dir = href.ends_with('/');
        let name = percent_decode(href.trim_end_matches('/'));
        // Files: only .sofa is loadable; hide the rest (docs, meshes, csv…).
        if !dir && !name.to_ascii_lowercase().ends_with(".sofa") {
            continue;
        }
        // Size = second right-aligned cell of the row (first is the date).
        let mut sizes = line
            .split("<td align=\"right\">")
            .skip(2)
            .map(|c| c.split('<').next().unwrap_or("").trim().to_string());
        let size = sizes.next().unwrap_or_default();
        entries.push(SofaEntry {
            href: href.to_string(),
            name,
            dir,
            size,
        });
    }
    // Directories first, then files, each alphabetically.
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then(a.name.cmp(&b.name)));
    entries
}

/// List one directory of the SOFA database. `path` is the percent-encoded
/// path relative to the root ("" = root, "database/hutubs/" …). Blocking:
/// the caller runs it on a worker thread.
pub fn browse(path: &str) -> Result<Vec<SofaEntry>, String> {
    let rel = sanitize(path)?;
    let url = format!("{ROOT}{rel}");
    let body = agent()
        .get(&url)
        .call()
        .map_err(|e| format!("fetch {url}: {e}"))?
        .into_string()
        .map_err(|e| format!("read {url}: {e}"))?;
    Ok(parse_index(&body))
}

/// The global attributes that matter for licensing and attribution.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SofaMeta {
    pub license: String,
    pub author: String,
    pub organization: String,
}

#[derive(Clone, Debug)]
pub struct LocalSofa {
    pub name: String,
    pub path: PathBuf,
    pub size: String,
    pub meta: SofaMeta,
}

/// Read the SOFA global attributes that matter for licensing/attribution.
/// Parsing a big file is not free, so the result is cached in a JSON sidecar
/// (`<file>.meta.json`) written next to the .sofa.
pub fn file_meta(path: &Path) -> SofaMeta {
    let sidecar = path.with_extension("sofa.meta.json");
    if let Ok(bytes) = std::fs::read(&sidecar)
        && let Ok(meta) = serde_json::from_slice::<SofaMeta>(&bytes)
    {
        return meta;
    }
    let meta = match sofar::reader::Sofar::open(path) {
        Ok(sofa) => {
            let attrs = &sofa.hrtf().attributes;
            let get = |k: &str| attrs.get(k).cloned().unwrap_or_default();
            SofaMeta {
                license: get("License"),
                author: get("AuthorContact"),
                organization: get("Organization"),
            }
        }
        Err(_) => SofaMeta::default(),
    };
    if let Ok(bytes) = serde_json::to_vec(&meta) {
        let _ = std::fs::write(&sidecar, bytes);
    }
    meta
}

/// List the already-downloaded `.sofa` files in the cache directory. This is
/// the default browser view — no network involved.
pub fn list_local(dir: &Path) -> Result<Vec<LocalSofa>, String> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(out), // dir not created yet → empty list
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_ascii_lowercase().ends_with(".sofa") {
            continue;
        }
        let size = entry
            .metadata()
            .map(|m| human_size(m.len()))
            .unwrap_or_default();
        let meta = file_meta(&path);
        out.push(LocalSofa {
            name,
            path,
            size,
            meta,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The listing's size column: megabytes once there is a megabyte to show.
pub fn human_size(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{:.0} kB", bytes as f64 / 1024.0)
    }
}

/// Delete cached .sofa files (and their metadata sidecars). Paths must live
/// inside the cache dir — anything else is rejected.
pub fn delete_local(dir: &Path, paths: &[PathBuf]) -> Result<(), String> {
    for path in paths {
        if path.parent() != Some(dir) {
            return Err(format!(
                "refusing to delete outside the cache: {}",
                path.display()
            ));
        }
        if !path
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".sofa")
        {
            return Err(format!("not a .sofa file: {}", path.display()));
        }
        std::fs::remove_file(path).map_err(|e| format!("delete {}: {e}", path.display()))?;
        let _ = std::fs::remove_file(path.with_extension("sofa.meta.json"));
    }
    Ok(())
}

/// Copy a user-picked .sofa file from anywhere on this machine into the
/// cache dir (metadata sidecar is built on the next listing).
pub fn import_local(dir: &Path, src: &Path) -> Result<PathBuf, String> {
    let name = src
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.to_ascii_lowercase().ends_with(".sofa") {
        return Err(format!("not a .sofa file: {}", src.display()));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let dest = dir.join(&name);
    std::fs::copy(src, &dest).map_err(|e| format!("copy {}: {e}", src.display()))?;
    let _ = std::fs::remove_file(dest.with_extension("sofa.meta.json"));
    Ok(dest)
}

/// Push a cached .sofa to the renderer over OSC (chunked blobs) — for setups
/// where Studio does not share a filesystem with the renderer. The renderer
/// stores it under its own config dir and activates it on completion.
///
/// Takes the control sender rather than the whole `SharedState` so the upload
/// can run on a worker thread: a file is up to a gigabyte, and chunking it on
/// the frame loop would stop the window for the duration.
/// Send a cached SOFA file to the renderer in chunks.
///
/// Takes the state rather than the channel: handing a `ControlTx` out to a
/// caller is handing out the ability to send anything, which is the one thing
/// the UI is not allowed to have.
///
/// The upload ends by activating the file, so it is the choice of a
/// profile: `owner` is the session and profile it was asked under. Nothing
/// is begun and nothing is activated once they are no longer current: the
/// beginning (the file read may have taken a while) and the end that
/// activates are committed for the owner, and the chunks stop at the first
/// one that finds it ended. A transfer left without its end activates
/// nothing; the next one begins anew.
pub fn upload_to_renderer(
    state: &SharedState,
    owner: &super::layout_io::DraftContext,
    dir: &Path,
    path: &Path,
) -> Result<u32, String> {
    const ENDED: &str = "not uploaded: the renderer connection or profile changed meanwhile";
    const REPLACED: &str =
        "not uploaded: given up for another upload or a connection to another renderer";
    let tx = &state.osc_tx;
    if path.parent() != Some(dir) {
        return Err("upload source must be a cached file".into());
    }
    let name = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let data = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let total = data.len();
    if total == 0 || total > (1 << 30) {
        return Err(format!("bad file size: {total}"));
    }
    // The renderer holds one transfer, and an `end` ends whichever it
    // holds: this one is numbered, and every message of it is queued under
    // the model's lock only while it is still the one begun, so that
    // nothing of it follows another's beginning. One still begun is given
    // up first. (The beginning, and the giving up ahead of it, are of the
    // commit's group: they reach the queue when the commit ends, still
    // under its gate and the connection lock, which keep a reconnection
    // and any other commit out until then.)
    //
    // `issued` is the renderer and profile the upload is for: every part
    // of it carries them, so none lands on another renderer or profile,
    // even one this Studio has caught up with by the time a later chunk is
    // queued.
    let (transfer, issued) = owner
        .commit(state, || {
            let mut live = state.inner.lock().unwrap();
            if live.hrtf_upload.take().is_some() {
                send_give_up(tx);
            }
            live.hrtf_upload_serial += 1;
            live.hrtf_upload = Some(live.hrtf_upload_serial);
            send_control(
                tx,
                OscControlMsg::SendArgs {
                    address: osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN.to_string(),
                    args: vec![OscType::String(name), OscType::Int(total as i32)],
                },
            );
            (live.hrtf_upload_serial, tx.issued())
        })
        // Refused under the same session and profile: the renderer's
        // answer or values are still awaited. Not a change, and said so.
        .ok_or_else(|| {
            if owner.is_current(state) {
                "not uploaded: the renderer was busy; try again".to_owned()
            } else {
                ENDED.to_owned()
            }
        })?;
    // A transfer begun and not finished is given up, so the renderer does
    // not keep what it received: an `end` whose count cannot match makes
    // it drop the transfer without activating the file. Only while the
    // transfer is still the one begun, which says the renderer is still
    // the one it was begun on (its profile may have changed, a connection
    // may be being attempted: the transfer is its all the same): a
    // connection to another renderer gave it up before leaving
    // (`abandon_upload`), a renderer that came back holds nothing, and a
    // later transfer is not this one's to end.
    let give_up = || {
        let mut live = state.inner.lock().unwrap();
        if live.hrtf_upload == Some(transfer) {
            live.hrtf_upload = None;
            send_give_up(tx);
        }
    };
    let mut ended = false;
    let mut replaced = false;
    let window = &state.stats.send_window;
    let seq = send_upload_chunks(
        &data,
        || {
            state
                .stats
                .stream_link
                .load(std::sync::atomic::Ordering::Relaxed)
        },
        |seq, chunk| {
            // Wait for the listener to have sent enough of what is queued:
            // a file must never sit whole in the control queue.
            if !window.reserve(chunk.len(), UPLOAD_PATIENCE) {
                return false;
            }
            // Also when only the owner moved (another client's profile
            // operation, a reload): the renderer refuses the rest, which
            // carries the owner of the begin, and the upload did not happen.
            if !owner.is_current(state) || tx.issued() != issued {
                window.release(chunk.len());
                ended = true;
                return false;
            }
            let live = state.inner.lock().unwrap();
            if live.hrtf_upload != Some(transfer) {
                window.release(chunk.len());
                replaced = true;
                return false;
            }
            let _ = tx.send_as(
                issued,
                crate::osc::Control::SendCounted {
                    address: osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK.to_string(),
                    args: vec![OscType::Int(seq), OscType::Blob(chunk.to_vec())],
                    bytes: chunk.len(),
                },
            );
            true
        },
        std::thread::sleep,
    )
    .ok_or_else(|| {
        give_up();
        if ended {
            ENDED.to_string()
        } else if replaced {
            REPLACED.to_string()
        } else {
            "upload stalled: the renderer link stopped taking data".to_string()
        }
    })?;
    // The end that activates: only while the transfer is still the one
    // begun, and for the owner of its beginning. (`None` inside: the owner
    // moved since the last chunk.)
    let finished = owner.commit(state, || {
        let mut live = state.inner.lock().unwrap();
        if live.hrtf_upload != Some(transfer) {
            return Some(false);
        }
        if tx.issued() != issued {
            return None;
        }
        live.hrtf_upload = None;
        let _ = tx.send_as(
            issued,
            crate::osc::Control::Send {
                address: osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END.to_string(),
                args: vec![OscType::Int(seq)],
            },
        );
        Some(true)
    });
    match finished {
        Some(Some(true)) => {}
        // No longer the transfer begun: already given up.
        Some(Some(false)) => return Err(REPLACED.to_string()),
        Some(None) | None => {
            give_up();
            return Err(ENDED.to_string());
        }
    }
    Ok(seq as u32)
}

/// The `end` that gives a transfer up: its count cannot match.
fn send_give_up(tx: &super::ControlTx) {
    send_control(
        tx,
        OscControlMsg::SendArgs {
            address: osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END.to_string(),
            args: vec![OscType::Int(-1)],
        },
    );
}

/// Give up the upload begun on the renderer connected to, before another
/// one is connected to: nothing can be told to it afterwards, and it would
/// keep what it received. The upload's own thread finds the transfer ended.
pub(crate) fn abandon_upload(state: &SharedState) {
    let mut live = state.inner.lock().unwrap();
    if live.hrtf_upload.take().is_some() {
        send_give_up(&state.osc_tx);
    }
}

/// HRTF upload chunk over datagrams: well under a UDP payload.
const UPLOAD_DATAGRAM_CHUNK: usize = 32 * 1024;
/// HRTF upload chunk over the stream transport: a few large packets, under
/// its packet bound (`osc_contract::stream::MAX_PACKET`) (#680, step 3).
const UPLOAD_STREAM_CHUNK: usize = 512 * 1024;
/// How long an upload waits for the listener to make room before it gives up.
const UPLOAD_PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

/// Send `data` as numbered chunks, sized for the link at the moment each one
/// goes (`stream()`). `send` queues one chunk and says whether it could: it
/// waits on the listener's send window, which is the backpressure. Over
/// datagrams a pause every 16 chunks keeps hundreds of datagrams from leaving
/// back to back. The renderer takes chunks of any size, in sequence, so a link
/// that changes mid-upload changes only the size of the next one. Returns the
/// chunk count, or `None` when a chunk could not be queued.
fn send_upload_chunks(
    data: &[u8],
    stream: impl Fn() -> bool,
    mut send: impl FnMut(i32, &[u8]) -> bool,
    mut pause: impl FnMut(std::time::Duration),
) -> Option<i32> {
    let mut seq: i32 = 0;
    let mut offset = 0;
    while offset < data.len() {
        let on_stream = stream();
        let size = if on_stream {
            UPLOAD_STREAM_CHUNK
        } else {
            UPLOAD_DATAGRAM_CHUNK
        };
        let end = (offset + size).min(data.len());
        if !send(seq, &data[offset..end]) {
            return None;
        }
        seq += 1;
        offset = end;
        if !on_stream && seq % 16 == 0 {
            pause(std::time::Duration::from_millis(2));
        }
    }
    Some(seq)
}

/// Download one `.sofa` file into the cache dir and return its local path. The
/// file name flattens the relative path so different databases cannot collide.
/// Streams in chunks, reporting `(bytes, total)` through `progress` and
/// honouring `cancel`. No size limit — some database entries are hundreds of
/// MB; the progress bar and the cancel button are the safety valve. An
/// already-downloaded file whose size matches the server's Content-Length is
/// reused as-is.
pub fn download(
    dir: &Path,
    rel: &str,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf, String> {
    let rel = sanitize(rel)?;
    if !percent_decode(&rel).to_ascii_lowercase().ends_with(".sofa") {
        return Err("not a .sofa file".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let flat = percent_decode(&rel).replace('/', "_");
    let dest = dir.join(flat);
    let url = format!("{ROOT}{rel}");
    let resp = agent()
        .get(&url)
        .call()
        .map_err(|e| format!("fetch {url}: {e}"))?;
    let total: Option<u64> = resp.header("Content-Length").and_then(|v| v.parse().ok());

    // Cached copy with the expected size → reuse, no network transfer.
    if let (Some(expected), Ok(meta)) = (total, std::fs::metadata(&dest))
        && meta.len() == expected
    {
        progress(expected, Some(expected));
        return Ok(dest);
    }

    let mut reader = resp.into_reader();
    let tmp = dest.with_extension("part");
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut done: u64 = 0;
    let mut last_emit = std::time::Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err("cancelled".into());
        }
        let n = reader.read(&mut buf).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("download {url}: {e}")
        })?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("write {}: {e}", tmp.display())
        })?;
        done += n as u64;
        if last_emit.elapsed() >= std::time::Duration::from_millis(100) {
            last_emit = std::time::Instant::now();
            progress(done, total);
        }
    }
    progress(done, total);
    std::fs::rename(&tmp, &dest).map_err(|e| format!("finalize {}: {e}", dest.display()))?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upload(data: &[u8], stream: impl Fn(i32) -> bool) -> (Vec<(i32, usize)>, usize) {
        let sent = std::cell::RefCell::new(Vec::new());
        let mut pauses = 0;
        let count = send_upload_chunks(
            data,
            || stream(sent.borrow().len() as i32),
            |seq, chunk| {
                sent.borrow_mut().push((seq, chunk.len()));
                true
            },
            |_| pauses += 1,
        )
        .unwrap();
        let sent = sent.into_inner();
        assert_eq!(count as usize, sent.len());
        assert_eq!(sent.iter().map(|(_, len)| len).sum::<usize>(), data.len());
        assert!(
            sent.iter()
                .enumerate()
                .all(|(i, (seq, _))| *seq == i as i32)
        );
        (sent, pauses)
    }

    /// The real upload against a listener that takes nothing: it waits with
    /// at most the send window (plus one chunk) queued, instead of queueing
    /// the whole file; once the listener sends, it finishes.
    #[test]
    fn an_upload_waits_for_the_listener_instead_of_queueing_the_file() {
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.sofa");
        let size = 8 << 20;
        std::fs::write(&file, vec![7u8; size]).unwrap();
        let stats = crate::osc::OscStats::new();
        let (tx, rx) = crate::osc::control_channel(stats.issue.clone());
        stats.stream_link.store(true, Ordering::Relaxed);
        let state = Arc::new(SharedState::new(
            Arc::new(Mutex::new(crate::osc::dispatch::Live::new(
                crate::model::app_state::AppState::new(Vec::new()),
            ))),
            tx,
            dir.path().join("config"),
            0,
            crate::host::commands::HostPaths::default(),
            stats.clone(),
            Arc::new(|| {}),
        ));
        let uploader = {
            let state = state.clone();
            let dir = dir.path().to_path_buf();
            let owner = super::super::layout_io::DraftContext::of(&state);
            std::thread::spawn(move || upload_to_renderer(&state, &owner, &dir, &file))
        };

        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut queued = 0;
        let mut chunks = 0;
        for control in rx.try_iter() {
            if let crate::osc::Control::SendCounted { bytes, .. } = control {
                queued += bytes;
                chunks += 1;
            }
        }
        assert!(
            queued <= crate::osc::SEND_WINDOW_BYTES + UPLOAD_STREAM_CHUNK,
            "{queued} bytes queued for a window of {}",
            crate::osc::SEND_WINDOW_BYTES
        );
        assert!(!uploader.is_finished(), "the upload waits for the listener");

        // The listener sends what it was given, then everything else. Drained
        // by count, not until the uploader finishes: once the window is free
        // it can queue its last chunks and finish before this loop looks.
        stats.send_window.release(queued);
        let expected = size.div_ceil(UPLOAD_STREAM_CHUNK);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while chunks < expected && std::time::Instant::now() < deadline {
            if let Ok(crate::osc::Control::SendCounted { bytes, .. }) =
                rx.recv_timeout(std::time::Duration::from_millis(50))
            {
                stats.send_window.release(bytes);
                chunks += 1;
            }
        }
        assert_eq!(chunks, expected, "every chunk reached the listener");
        assert_eq!(uploader.join().unwrap(), Ok(chunks as u32));
    }

    /// An upload activates its file when it ends: one asked under a
    /// profile sends nothing once the renderer shows another, whether the
    /// change came before the transfer began (while the file was read) or
    /// in the middle of it, where the end that activates is not sent.
    #[test]
    fn an_upload_is_for_the_profile_it_was_asked_under() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("small.sofa");
        std::fs::write(&file, vec![7u8; 3 * UPLOAD_DATAGRAM_CHUNK]).unwrap();
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let addresses = |rx: &crate::osc::ControlRx| {
            rx.try_iter()
                .filter_map(|control| match control {
                    crate::osc::Control::Send { address, .. }
                    | crate::osc::Control::SendCounted { address, .. } => Some(address),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        state.inner.lock().unwrap().app.active_profile = Some("A".into());
        let owner = super::super::layout_io::DraftContext::of(&state);

        state.inner.lock().unwrap().app.active_profile = Some("B".into());
        assert!(upload_to_renderer(&state, &owner, dir.path(), &file).is_err());
        assert!(addresses(&rx).is_empty(), "nothing begun under B");

        // Back under A, and B announced while the first chunk waits for
        // room in the listener's window.
        state.inner.lock().unwrap().app.active_profile = Some("A".into());
        let window = &state.stats.send_window;
        assert!(window.reserve(crate::osc::SEND_WINDOW_BYTES, UPLOAD_PATIENCE));
        let uploaded = std::thread::scope(|scope| {
            let uploader = scope.spawn(|| upload_to_renderer(&state, &owner, dir.path(), &file));
            let first = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the transfer begins");
            assert!(matches!(first, crate::osc::Control::Send { .. }));
            state.inner.lock().unwrap().app.active_profile = Some("B".into());
            window.release(crate::osc::SEND_WINDOW_BYTES);
            uploader.join().unwrap()
        });
        assert!(uploaded.is_err());
        // No chunk under B, and the transfer begun is given up: an `end`
        // that cannot match, to the same renderer, frees what it holds.
        let given_up: Vec<_> = rx
            .try_iter()
            .filter_map(|control| match control {
                crate::osc::Control::Send { address, args } => Some((address, args)),
                crate::osc::Control::SendCounted { address, .. } => Some((address, vec![])),
                _ => None,
            })
            .collect();
        assert_eq!(
            given_up,
            vec![(
                osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END.to_string(),
                vec![OscType::Int(-1)]
            )]
        );
        // What the refused chunk had reserved was given back.
        assert!(window.reserve(crate::osc::SEND_WINDOW_BYTES, UPLOAD_PATIENCE));
    }

    /// Every part of an upload is for the renderer and profile state its
    /// first part was for. A profile generation that moves meanwhile
    /// (another client renamed a profile, say: the profile shown is the
    /// same) ends it, and it is not reported done: the renderer refuses
    /// what was sent for the generation of before, and nothing is sent for
    /// the new one.
    #[test]
    fn an_upload_keeps_the_owner_it_began_under() {
        use crate::osc::{Issued, Owner};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("small.sofa");
        std::fs::write(&file, vec![7u8; 3 * UPLOAD_DATAGRAM_CHUNK]).unwrap();
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let owner_at = |generation| {
            Issued::Guarded(Owner {
                instance_epoch: 7,
                profile_generation: generation,
            })
        };
        state.inner.lock().unwrap().app.active_profile = Some("A".into());
        state.stats.issue.set(owner_at(3), 0);
        let owner = super::super::layout_io::DraftContext::of(&state);
        let window = &state.stats.send_window;
        assert!(window.reserve(crate::osc::SEND_WINDOW_BYTES, UPLOAD_PATIENCE));
        let mut stamps = Vec::new();
        let uploaded = std::thread::scope(|scope| {
            let uploader = scope.spawn(|| upload_to_renderer(&state, &owner, dir.path(), &file));
            // The transfer begins, and its first chunk waits for room.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while stamps.is_empty() {
                assert!(std::time::Instant::now() < deadline, "the transfer begins");
                match rx.try_recv_queued() {
                    Ok(queued) => stamps.push(queued.issued),
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(2)),
                }
            }
            state.stats.issue.set(owner_at(4), 0);
            window.release(crate::osc::SEND_WINDOW_BYTES);
            uploader.join().unwrap()
        });
        assert!(uploaded.is_err(), "not reported done: {uploaded:?}");
        stamps.extend(std::iter::from_fn(|| rx.try_recv_queued().ok()).map(|queued| queued.issued));
        // The begin, and no chunk for the new generation: only the end
        // that gives the transfer up, which is for the renderer as it is
        // now (its profile may have changed, the transfer is its all the
        // same), and is refused by another instance.
        assert_eq!(stamps, vec![owner_at(3), owner_at(4)]);

        // Undisturbed, every part carries the owner of the begin.
        let owner = super::super::layout_io::DraftContext::of(&state);
        assert_eq!(upload_to_renderer(&state, &owner, dir.path(), &file), Ok(3));
        let stamps: Vec<_> = std::iter::from_fn(|| rx.try_recv_queued().ok())
            .map(|queued| queued.issued)
            .collect();
        // The begin, three chunks, the end.
        assert_eq!(stamps, vec![owner_at(4); 5]);
    }

    /// The renderer holds one transfer, and an `end` ends whichever it
    /// holds. An upload begun while another is still begun gives that one
    /// up before its own beginning; the first one then sends nothing more,
    /// not even its giving up, which would end the second.
    #[test]
    fn an_upload_given_up_does_not_end_the_one_begun_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("small.sofa");
        std::fs::write(&file, vec![7u8; 3 * UPLOAD_DATAGRAM_CHUNK]).unwrap();
        let (state, rx) =
            crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
        let owner = super::super::layout_io::DraftContext::of(&state);
        let window = &state.stats.send_window;
        assert!(window.reserve(crate::osc::SEND_WINDOW_BYTES, UPLOAD_PATIENCE));
        let next = || match rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a message of the uploads")
        {
            crate::osc::Control::Send { address, args } => (address, args),
            crate::osc::Control::SendCounted { address, args, .. } => {
                (address, args.into_iter().take(1).collect())
            }
            _ => panic!("not an upload's"),
        };
        let begin = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN;
        let chunk = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK;
        let end = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END;
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| upload_to_renderer(&state, &owner, dir.path(), &file));
            assert_eq!(next().0, begin);
            let second = scope.spawn(|| upload_to_renderer(&state, &owner, dir.path(), &file));
            assert_eq!(next(), (end.to_string(), vec![OscType::Int(-1)]));
            assert_eq!(next().0, begin);
            window.release(crate::osc::SEND_WINDOW_BYTES);
            (first.join().unwrap(), second.join().unwrap())
        });
        assert!(first.is_err());
        assert_eq!(second, Ok(3));
        // The second one's, whole, and nothing of the first.
        let rest: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|control| match control {
                crate::osc::Control::Send { address, args } => (address, args),
                crate::osc::Control::SendCounted { address, .. } => (address, vec![]),
                _ => panic!("not an upload's"),
            })
            .collect();
        assert_eq!(
            rest,
            vec![
                (chunk.to_string(), vec![]),
                (chunk.to_string(), vec![]),
                (chunk.to_string(), vec![]),
                (end.to_string(), vec![OscType::Int(3)]),
            ]
        );
        assert!(state.inner.lock().unwrap().hrtf_upload.is_none());
    }

    /// An upload under way when another renderer is connected to is given
    /// up on the one it was begun on, before the reconnection, and its
    /// thread then sends nothing and gives back what it had reserved. One
    /// under way when a connection is only attempted (a name that does not
    /// resolve) is given up by its own thread, on the same renderer.
    #[test]
    fn an_upload_under_way_is_given_up_when_a_connection_is_made_or_attempted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("small.sofa");
        std::fs::write(&file, vec![7u8; 3 * UPLOAD_DATAGRAM_CHUNK]).unwrap();
        let end = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END;
        for connected in [true, false] {
            let (state, rx) =
                crate::host::commands::tests::state_with_outbox(std::sync::Arc::new(|| {}));
            let owner = super::super::layout_io::DraftContext::of(&state);
            let window = &state.stats.send_window;
            assert!(window.reserve(crate::osc::SEND_WINDOW_BYTES, UPLOAD_PATIENCE));
            let uploaded = std::thread::scope(|scope| {
                let uploader =
                    scope.spawn(|| upload_to_renderer(&state, &owner, dir.path(), &file));
                let first = rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("the transfer begins");
                assert!(matches!(first, crate::osc::Control::Send { .. }));
                if connected {
                    crate::host::commands::app::connect_to(&state, "127.0.0.2", 9000).unwrap();
                } else {
                    crate::host::commands::app::begin_connection(&state);
                }
                window.release(crate::osc::SEND_WINDOW_BYTES);
                uploader.join().unwrap()
            });
            assert!(uploaded.is_err());
            let sent: Vec<_> = rx.try_iter().collect();
            assert!(
                matches!(
                    &sent[0],
                    crate::osc::Control::Send { address, args }
                        if address == end && args == &[OscType::Int(-1)]
                ),
                "given up on the renderer it was begun on"
            );
            assert_eq!(sent.len(), if connected { 2 } else { 1 });
            if connected {
                assert!(matches!(&sent[1], crate::osc::Control::Reconnect { .. }));
            }
            assert!(state.inner.lock().unwrap().hrtf_upload.is_none());
            assert!(window.reserve(crate::osc::SEND_WINDOW_BYTES, UPLOAD_PATIENCE));
        }
    }

    /// Datagram-sized chunks with a pause every 16 over UDP; large chunks over
    /// the stream (#680, step 3); and a link that changes mid-upload changes
    /// only the size of what follows, in sequence.
    #[test]
    fn upload_chunks_follow_the_link() {
        let data = vec![1u8; 3 * UPLOAD_STREAM_CHUNK + 5];
        let (sent, pauses) = upload(&data, |_| false);
        assert!(sent.iter().all(|(_, len)| *len <= UPLOAD_DATAGRAM_CHUNK));
        assert_eq!(sent.len(), data.len().div_ceil(UPLOAD_DATAGRAM_CHUNK));
        assert_eq!(pauses, sent.len() / 16);

        let (sent, _) = upload(&data, |_| true);
        assert_eq!(
            sent.iter().map(|(_, len)| *len).collect::<Vec<_>>(),
            [
                UPLOAD_STREAM_CHUNK,
                UPLOAD_STREAM_CHUNK,
                UPLOAD_STREAM_CHUNK,
                5
            ]
        );

        let (sent, _) = upload(&data, |seq| seq < 2);
        assert_eq!(sent[0].1, UPLOAD_STREAM_CHUNK);
        assert_eq!(sent[1].1, UPLOAD_STREAM_CHUNK);
        assert!(
            sent[2..]
                .iter()
                .all(|(_, len)| *len <= UPLOAD_DATAGRAM_CHUNK)
        );
    }

    #[test]
    fn parses_apache_index_rows() {
        let html = r#"
<tr><td><img alt="[PARENTDIR]"></td><td><a href="/data/">Parent Directory</a></td><td>&nbsp;</td><td align="right">  - </td></tr>
<tr><td><img alt="[DIR]"></td><td><a href="hutubs/">hutubs/</a></td><td align="right">2020-01-01 10:00  </td><td align="right">  - </td></tr>
<tr><td><img alt="[FILE]"></td><td><a href="pp1_HRIRs_measured.sofa">pp1_HRIRs_measured.sofa</a></td><td align="right">2020-01-01 10:00  </td><td align="right">1.6M</td></tr>
<tr><td><img alt="[FILE]"></td><td><a href="Documentation.pdf">Documentation.pdf</a></td><td align="right">2020-01-01 10:00  </td><td align="right">2M</td></tr>
<tr><th><a href="?C=N;O=D">Name</a></th></tr>
"#;
        let entries = parse_index(html);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].dir && entries[0].name == "hutubs");
        assert!(!entries[1].dir && entries[1].name == "pp1_HRIRs_measured.sofa");
        assert_eq!(entries[1].size, "1.6M");
    }

    #[test]
    fn sanitize_rejects_escapes() {
        assert!(sanitize("../etc/").is_err());
        assert!(sanitize("a/%2e%2e/b").is_err());
        assert!(sanitize("/abs").is_err());
        assert!(sanitize("http://x").is_err());
        assert!(sanitize("database/hutubs/").is_ok());
    }

    #[test]
    fn decodes_percent_names() {
        assert_eq!(
            percent_decode("aachen%20(high-resolution)"),
            "aachen (high-resolution)"
        );
    }

    /// Deleting is confined to the cache directory, and to `.sofa` files: the
    /// list the button acts on comes from the cache, but the path is a string
    /// by the time it gets here.
    #[test]
    fn delete_refuses_anything_outside_the_cache() {
        let dir = Path::new("/cache/hrtf");
        assert!(delete_local(dir, &[PathBuf::from("/etc/passwd")]).is_err());
        assert!(delete_local(dir, &[PathBuf::from("/cache/hrtf/notes.txt")]).is_err());
        assert!(delete_local(dir, &[PathBuf::from("/cache/other/a.sofa")]).is_err());
    }

    /// A downloaded file is the network's: a corrupt one leaves the licence
    /// line blank, it never panics (sofar's parser did, in debug builds).
    #[test]
    fn file_meta_reads_a_set_and_shrugs_off_a_corrupt_one() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../omniphony-renderer/renderer/tests/sofa");
        let dir = tempfile::tempdir().unwrap();
        let copy = |from: &Path| {
            let to = dir.path().join(from.file_name().unwrap());
            std::fs::copy(from, &to).unwrap();
            to
        };
        let meta = file_meta(&copy(&fixtures.join("Pulse.sofa")));
        assert!(!meta.license.is_empty(), "{meta:?}");

        let mut corrupt: Vec<_> = std::fs::read_dir(fixtures.join("malformed"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        corrupt.sort();
        assert!(!corrupt.is_empty());
        for file in corrupt {
            file_meta(&copy(&file));
        }
        let bytes = std::fs::read(fixtures.join("Pulse.sofa")).unwrap();
        let cut = dir.path().join("cut.sofa");
        std::fs::write(&cut, &bytes[..bytes.len() / 3]).unwrap();
        let meta = file_meta(&cut);
        assert!(meta.license.is_empty() && meta.organization.is_empty());
    }

    #[test]
    fn sizes_switch_unit_at_a_megabyte() {
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(512 * 1024), "512 kB");
    }
}
