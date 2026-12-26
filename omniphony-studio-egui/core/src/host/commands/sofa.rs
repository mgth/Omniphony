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

fn agent() -> Result<crate::host::https::Client, String> {
    crate::host::https::agent(
        std::time::Duration::from_secs(10),
        std::time::Duration::from_secs(60),
    )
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
    let body = agent()?
        .get(&url)
        .call()
        .map_err(|e| format!("fetch {url}: {e}"))?
        .into_body()
        .read_to_string()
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
    /// The [`META_VERSION`] of the reading that found these, as kept in the
    /// sidecar; 0 for a sidecar written before there was one.
    pub version: u32,
    /// The length of the file they were read from: a sidecar left by a file
    /// since replaced by one of another length (a download of a newer
    /// version) is read again.
    pub file_len: u64,
    /// The licence's class when `license` keeps only its start
    /// ([`MAX_ATTRIBUTE_BYTES`]): that of the whole text, whose terms can be
    /// in the part cut, unless only the part kept warns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cut_license_class: Option<LicenseClass>,
}

impl SofaMeta {
    /// The licence's [`license_class`], kept from its whole text when
    /// [`Self::license`] keeps only its start ([`Self::cut_license_class`]).
    pub fn license_class(&self) -> LicenseClass {
        self.cut_license_class
            .unwrap_or_else(|| license_class(&self.license))
    }
}

/// What a `GLOBAL:License` attribute lets one do with a set, as the browser
/// sorts it ([`license_class`]). A code, kept in the sidecar: the browser
/// words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LicenseClass {
    /// No licence given.
    Missing,
    /// A licence that says there is none.
    NoLicense,
    /// Non-commercial, share alike (CC BY-NC-SA).
    NonCommercialShareAlike,
    /// Non-commercial (CC BY-NC, or a licence that says so).
    NonCommercial,
    /// CC0 or public domain.
    PublicDomain,
    /// CC BY-SA.
    ShareAlike,
    /// CC BY, as a link to it or its short name.
    Attribution,
    /// MIT.
    Mit,
    /// Anything else, shown as it is written (shortened to fit a row).
    Other,
}

impl LicenseClass {
    /// Whether the set may not simply be shipped: a restriction, or no
    /// licence to go by.
    pub fn warns(self) -> bool {
        matches!(
            self,
            Self::Missing | Self::NoLicense | Self::NonCommercialShareAlike | Self::NonCommercial
        )
    }
}

/// How the attributes are read now. A sidecar written by an older reading is
/// read again: one that found nothing (a room set, before the browser read
/// them; any set it refused) would otherwise show no licence line for good.
/// Raise it when a change of the reading can find attributes it missed, or
/// when [`license_class`] changes the class of a licence: a cut one keeps
/// the class it was given ([`SofaMeta::cut_license_class`]).
const META_VERSION: u32 = 1;

/// The most of each attribute kept, in bytes, its closing `…` included.
/// JSON escapes a control character to six bytes, so three fields of this
/// size always fit the sidecar's 64 KiB ([`crate::bounded_file::FileKind::SofaMeta`]): a longer
/// sidecar would be refused at every listing and the set read whole again.
const MAX_ATTRIBUTE_BYTES: usize = 2048;

#[derive(Clone, Debug)]
pub struct LocalSofa {
    pub name: String,
    pub path: PathBuf,
    pub size: String,
    pub meta: SofaMeta,
}

/// Read the SOFA global attributes that matter for licensing/attribution.
/// Only the file's root group is parsed ([`global_attributes`]), but the file
/// is still read whole, hundreds of MB for a room set, so the result is cached
/// in a JSON sidecar (`<file>.meta.json`) written next to the .sofa. The
/// sidecar answers while its reading is current ([`META_VERSION`]) and the
/// file has the length it was read at; a file replaced outside the Studio by
/// another of the very same length is not noticed.
pub fn file_meta(path: &Path) -> SofaMeta {
    file_meta_with(path, global_attributes)
}

/// Where [`file_meta`] keeps what it read of the set at `path`. Whatever
/// writes or removes a set in the cache drops this sidecar ([`forget_meta`]):
/// the sidecar is trusted while the length matches, and a set replaced by
/// another of the same length would otherwise show the old one's licence.
fn sidecar_path(path: &Path) -> PathBuf {
    path.with_extension("sofa.meta.json")
}

/// The set at `path` in the cache was written anew or removed: what was read
/// of the one before is forgotten, and a set there now is read again at the
/// next listing.
fn forget_meta(path: &Path) {
    let sidecar = sidecar_path(path);
    if let Err(e) = std::fs::remove_file(&sidecar)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("stale SOFA metadata kept at {}: {e}", sidecar.display());
    }
}

/// [`file_meta`], with the attributes read from the file's bytes by `read`.
fn file_meta_with(path: &Path, read: impl Fn(&[u8]) -> Option<SofaMeta>) -> SofaMeta {
    use crate::bounded_file::{self, FileKind};
    let sidecar = sidecar_path(path);
    let file_len = std::fs::metadata(path).map(|m| m.len()).ok();
    if let Ok(bytes) = bounded_file::read(&sidecar, FileKind::SofaMeta)
        && let Ok(meta) = serde_json::from_slice::<SofaMeta>(&bytes)
        && meta.version >= META_VERSION
        && Some(meta.file_len) == file_len
    {
        return meta;
    }
    // Bounded like any file the user names: a FIFO or a device in the cache
    // folder is refused (no metadata) rather than read until it ends. Nothing
    // is kept of a file that was not read: one refused costs a `stat` at the
    // next listing, and one that could not be read this time is read then.
    let Ok(bytes) = bounded_file::read(path, FileKind::Sofa) else {
        return SofaMeta::default();
    };
    // The parser is not ours, and a file it panics on would end the
    // listing's job, on every listing since no sidecar gets written: such a
    // file shows no licence line, like any it refuses. Nothing it could
    // leave half-changed is used after a panic: `bytes` is only read.
    let mut meta = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read(&bytes)))
        .ok()
        .flatten()
        .unwrap_or_default();
    // A licence that is cut keeps a class: that of its whole text, whose
    // restrictions can come after the part kept. Unless only the part kept
    // warns: a permissive word further on (a note that the licence text
    // itself is in the public domain, say) would take its warning away.
    let whole = (meta.license.len() > MAX_ATTRIBUTE_BYTES).then(|| license_class(&meta.license));
    let cut = fit_attribute(&mut meta.license);
    meta.cut_license_class = whole.filter(|_| cut).map(|whole| {
        let kept = license_class(&meta.license);
        if kept.warns() && !whole.warns() {
            kept
        } else {
            whole
        }
    });
    fit_attribute(&mut meta.author);
    fit_attribute(&mut meta.organization);
    meta.version = META_VERSION;
    meta.file_len = bytes.len() as u64;
    if let Ok(bytes) = serde_json::to_vec(&meta)
        && let Err(e) = bounded_file::write_replacing(&sidecar, &bytes)
    {
        // Not fatal, but the set is read whole again at every listing.
        log::warn!("SOFA metadata not cached: {e}");
    }
    meta
}

/// Fit an attribute in [`MAX_ATTRIBUTE_BYTES`]: one too long loses its
/// padding, then what still does not fit, its end marked with a `…`.
/// Whether any of its text was cut.
fn fit_attribute(value: &mut String) -> bool {
    if value.len() <= MAX_ATTRIBUTE_BYTES {
        return false;
    }
    // In place, and the buffer given back: a licence can be most of a
    // file of up to a gigabyte, and the listing keeps what is read.
    value.truncate(value.trim_end().len());
    let padding = value.len() - value.trim_start().len();
    value.drain(..padding);
    if value.len() <= MAX_ATTRIBUTE_BYTES {
        value.shrink_to_fit();
        return false;
    }
    let room = MAX_ATTRIBUTE_BYTES - '…'.len_utf8();
    let end = (0..=room)
        .rev()
        .find(|&i| value.is_char_boundary(i))
        .unwrap_or(0);
    value.truncate(end);
    value.push('…');
    value.shrink_to_fit();
    true
}

/// The licensing attributes of the SOFA file in `bytes`, read from its root
/// group's own header; `None` unless that root says `Conventions` = `SOFA`.
///
/// No variable of the file is parsed, not even its header. A dataset's
/// elements are allocated at the size its dataspace *declares* (up to the
/// reader's 4 GiB per dataset), not at the size the file holds, and the
/// readers of whole sets read every variable but `Data.IR`
/// (`sofar::reader::LazySofa`) or all of them (`Sofar`): a file of a hundred
/// kilobytes declaring a huge `Data.Delay` or `Data.IR` would have the
/// browser allocate gigabytes to show three strings. The root group's own
/// header is parsed by the reader as before, and what that parse costs is
/// the reader's to bound.
///
/// The strings are the ones those readers give for a file they open, from the
/// same parsed root and looked up as they look them up (UTF-8 or padded ones
/// included). A set they refuse for its variables (a `Data.IR` of another
/// shape, say) still shows its attributes.
fn global_attributes(bytes: &[u8]) -> Option<SofaMeta> {
    let parsed = sofar::hdf::parse_with_children(bytes).ok()?;
    let attributes = &parsed.root.parsed_attributes;
    // The first `Conventions`, as the set readers check it before anything
    // else.
    let conventions = attributes.iter().find(|a| a.name == "Conventions");
    if conventions.and_then(|a| a.value.as_deref()) != Some("SOFA") {
        return None;
    }
    // The others as they map them: the last of that name that has a value.
    let get = |name: &str| {
        attributes
            .iter()
            .rev()
            .find_map(|a| a.value.as_ref().filter(|_| a.name == name))
            .cloned()
            .unwrap_or_default()
    };
    Some(SofaMeta {
        license: get("License"),
        author: get("AuthorContact"),
        organization: get("Organization"),
        ..SofaMeta::default()
    })
}

/// The [`LicenseClass`] of a `GLOBAL:License` attribute. SOFA files embed
/// anything from a short identifier to the full licence paragraph; the
/// common cases are recognised by their wording, the rest is
/// [`LicenseClass::Other`].
pub fn license_class(raw: &str) -> LicenseClass {
    let t = raw.trim();
    if t.is_empty() {
        return LicenseClass::Missing;
    }
    let l = t.to_ascii_lowercase();
    let has = |xs: &[&str]| xs.iter().all(|x| l.contains(x));
    if has(&["cc0"]) || has(&["public domain"]) {
        return LicenseClass::PublicDomain;
    }
    if has(&["by-nc-sa"]) || has(&["nc-sa"]) {
        return LicenseClass::NonCommercialShareAlike;
    }
    if has(&["by-nc"]) || has(&["non-commercial"]) {
        return LicenseClass::NonCommercial;
    }
    if has(&["by-sa"]) {
        return LicenseClass::ShareAlike;
    }
    if has(&["creativecommons", "/by/"]) || l.starts_with("cc by") || l == "cc-by" {
        return LicenseClass::Attribution;
    }
    if has(&["mit license"]) || l == "mit" {
        return LicenseClass::Mit;
    }
    if has(&["no license"]) {
        return LicenseClass::NoLicense;
    }
    LicenseClass::Other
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
        forget_meta(path);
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
    // A regular file of at most the SOFA limit, as every file the user names
    // (`bounded_file`): a FIFO is refused rather than waited on.
    crate::bounded_file::copy(src, crate::bounded_file::FileKind::Sofa, &dest)?;
    forget_meta(&dest);
    Ok(dest)
}

/// Select the SOFA file at `path` by its path when the renderer shares this
/// file system (`engine_files::engine_shares_files_now`: the browser asks on
/// the UI thread, which reads nothing). `false` when it does
/// not: the file must be sent to it ([`upload_to_renderer`]), a path on this
/// machine meaning nothing there, and refused over a paired link.
pub fn activate_if_shared(state: &SharedState, path: &Path) -> bool {
    if !super::engine_files::engine_shares_files_now(state) {
        return false;
    }
    // A choice too: an upload still under way loses to it.
    super::engine_files::choose(state, crate::osc::Setting::Hrir, |_| {
        select_path(state, path)
    });
    true
}

fn select_path(state: &SharedState, path: &Path) {
    super::binaural::control_hrir_source(state, format!("sofa:{}", path.display()));
}

/// [`activate_if_shared`] for a choice made earlier under `ticket` (a
/// download chosen then, finished now): `None` when the file must be sent,
/// else whether it was selected, which it is not once a newer choice was
/// made meanwhile.
pub fn activate_if_shared_as(
    state: &SharedState,
    path: &Path,
    ticket: super::engine_files::UploadTicket,
) -> Option<bool> {
    if !super::engine_files::engine_shares_files_now(state) {
        return None;
    }
    // A choice made effective now: an older HRIR transfer still under way
    // is over (an old engine would activate it on its `end`).
    Some(ticket.enact(state, || select_path(state, path)))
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
/// `ticket` is taken when the user chooses the file
/// ([`super::engine_files::upload_ticket`]): a later choice wins.
pub fn upload_to_renderer(
    state: &SharedState,
    dir: &Path,
    path: &Path,
    ticket: super::engine_files::UploadTicket,
) -> Result<u32, String> {
    if path.parent() != Some(dir) {
        return Err("upload source must be a cached file".into());
    }
    // Chosen while the engine's locality proof was still being read
    // (`activate_if_shared` reads nothing): read now, on this worker, and an
    // engine that shares this file system gets the path after all, as an
    // engine with no stores needs.
    if super::engine_files::engine_shares_files(state) {
        return if ticket.enact(state, || select_path(state, path)) {
            Ok(0)
        } else {
            Err(super::engine_files::SUPERSEDED.to_string())
        };
    }
    // An engine with stores (contract revision 13): the file goes into its
    // `hrtf` store, read from disk as it is sent, then is selected by name.
    let engine_revision = state
        .inner
        .lock()
        .unwrap()
        .app
        .producer_capabilities
        .as_ref()
        .and_then(|caps| caps.get("contractRevision"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if engine_revision >= 13 {
        let (name, chunks) =
            super::engine_files::upload(state, super::engine_files::STORE_HRTF, path, ticket)?;
        // Stored, but chosen over since: the newer choice stands.
        if !ticket.select_if_latest(state, || {
            super::binaural::control_hrir_source(state, format!("sofa:{name}"))
        }) {
            return Err(super::engine_files::SUPERSEDED.to_string());
        }
        return Ok(chunks);
    }
    let tx = &state.osc_tx;
    let name = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A regular file of at most the engine's upload limit, read no further
    // than that (`bounded_file`): a FIFO or device in the cache is refused,
    // not read until it ends.
    let data = crate::bounded_file::read(path, crate::bounded_file::FileKind::Sofa)?;
    let total = data.len();
    if total == 0 {
        return Err(format!("{}: empty file", path.display()));
    }
    const NO_RENDERER: &str =
        "not uploaded: the link to the renderer kept changing, or there is no renderer";
    const STALLED: &str = "upload stalled: the renderer link stopped taking data";
    const SUPERSEDED: &str = "not uploaded: another upload was started meanwhile";
    let window = &state.stats.send_window;
    let link = &state.stats.upload_link;
    // The renderer takes a transfer from one sender only, the one of its
    // `begin`, and the listener changes link on its own (to the stream when
    // it connects, back to datagrams when it ends): it sends nothing of a
    // transfer on another link than its `begin`, and says so. The transfer
    // is then begun again, from `begin` and chunk zero, on the link there is
    // now; the renderer drops the one it had for the new one.
    for attempt in 0..UPLOAD_ATTEMPTS {
        if attempt > 0 {
            // The listener settles on its new link first, and what is at the
            // end of it says what it is: nothing is sent to it before.
            std::thread::sleep(UPLOAD_RETRY_PAUSE);
            let since = std::time::Instant::now();
            while !state.renderer_known() {
                if state.jobs.closing()
                    || state.stats.target.lock().unwrap().is_none()
                    || since.elapsed() >= UPLOAD_PATIENCE
                {
                    return Err(NO_RENDERER.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        // Not begun on a renderer or under a profile it was not chosen for.
        if !ticket.still_here(state) {
            return Err(super::engine_files::SUPERSEDED.to_string());
        }
        let Some(transfer) = link.begin_as(ticket.raw()) else {
            return Err(SUPERSEDED.to_string());
        };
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
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
            vec![OscType::String(name.clone()), OscType::Int(total as i32)],
            0,
        );
        // The chunks are sized for the link the `begin` left on, which the
        // listener alone knows, once it has sent it.
        let on_stream = match link.begun(transfer, UPLOAD_PATIENCE) {
            Ok(on_stream) => on_stream,
            Err(crate::osc::UploadFate::Superseded) => return Err(SUPERSEDED.to_string()),
            Err(crate::osc::UploadFate::Stalled) => return Err(STALLED.to_string()),
            Err(_) => continue,
        };
        let mut stalled = false;
        let mut moved = false;
        let seq = send_upload_chunks(
            &data,
            || on_stream,
            |seq, chunk| {
                // The rest of a transfer the link was lost for is not sent.
                if !link.steady(transfer) {
                    return false;
                }
                // Nor, once the renderer or its profile changed, any of it:
                // this engine activates the file on its `end`.
                if !ticket.still_here(state) {
                    moved = true;
                    return false;
                }
                // Wait for the listener to have sent enough of what is
                // queued: a file must never sit whole in the control queue.
                if !window.reserve(chunk.len(), UPLOAD_PATIENCE) {
                    stalled = true;
                    return false;
                }
                queue(
                    false,
                    osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
                    vec![OscType::Int(seq), OscType::Blob(chunk.to_vec())],
                    chunk.len(),
                );
                true
            },
            std::thread::sleep,
        );
        if stalled {
            return Err(STALLED.to_string());
        }
        if moved || !ticket.still_here(state) {
            // A count the engine cannot accept: it drops the transfer rather
            // than hold what it got of it.
            queue(
                false,
                osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END,
                vec![OscType::Int(-1)],
                0,
            );
            return Err(super::engine_files::SUPERSEDED.to_string());
        }
        if let Some(seq) = seq {
            queue(
                false,
                osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END,
                vec![OscType::Int(seq)],
                0,
            );
        }
        // Not done until the listener has sent the `end` too, on that link.
        match (link.settled(transfer, queued.get(), UPLOAD_PATIENCE), seq) {
            (crate::osc::UploadFate::Delivered, Some(seq)) => return Ok(seq as u32),
            (crate::osc::UploadFate::Delivered | crate::osc::UploadFate::LinkLost, _) => {}
            (crate::osc::UploadFate::Superseded, _) => return Err(SUPERSEDED.to_string()),
            (crate::osc::UploadFate::Stalled, _) => return Err(STALLED.to_string()),
        }
    }
    Err(NO_RENDERER.to_string())
}

/// How many times an upload is begun before it is given up: once, and again
/// for each change of link under it. A link does not change that often.
const UPLOAD_ATTEMPTS: u32 = 3;
/// How long an upload waits before it begins again.
const UPLOAD_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(250);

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
/// back to back. The renderer takes chunks of any size, in sequence; a link
/// that changes mid-upload ends the transfer, which the caller begins again
/// (`send` says no). Returns the chunk count, or `None` when a chunk could
/// not be queued.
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
    let resp = agent()?
        .get(&url)
        .call()
        .map_err(|e| format!("fetch {url}: {e}"))?;
    let total: Option<u64> = resp
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());

    // Cached copy with the expected size → reuse, no network transfer.
    if let (Some(expected), Ok(meta)) = (total, std::fs::metadata(&dest))
        && meta.len() == expected
    {
        progress(expected, Some(expected));
        return Ok(dest);
    }

    // Unbounded, unlike `read_to_string` (10 MB): a SOFA file can be larger.
    let mut reader = resp.into_body().into_reader();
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
    finish_download(&tmp, &dest)?;
    Ok(dest)
}

/// Put a finished download in its place in the cache. A server that sends no
/// Content-Length skips the cached-copy check above, so this can replace a
/// set already there, of the same length as well.
fn finish_download(tmp: &Path, dest: &Path) -> Result<(), String> {
    std::fs::rename(tmp, dest).map_err(|e| format!("finalize {}: {e}", dest.display()))?;
    forget_meta(dest);
    Ok(())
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
        let mut live =
            crate::osc::dispatch::Live::new(crate::model::app_state::AppState::new(Vec::new()));
        live.said.capabilities(Some(0));
        let (tx, rx) = crate::osc::control_queue(&live);
        let stats = crate::osc::OscStats::new();
        stats.stream_link.store(true, Ordering::Relaxed);
        let state = Arc::new(SharedState::new(
            Arc::new(Mutex::new(live)),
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
            std::thread::spawn(move || {
                upload_to_renderer(
                    &state,
                    &dir,
                    &file,
                    crate::host::commands::engine_files::upload_ticket(
                        &state,
                        crate::osc::Setting::Hrir,
                    ),
                )
            })
        };

        // The listener's part: every message of the upload counts as sent
        // on the link of its `begin`; a chunk is one that reserved bytes.
        let take = |control: crate::osc::Control| match control {
            crate::osc::Control::SendUpload {
                transfer, bytes, ..
            } => {
                stats.upload_link.handled(transfer, true, true);
                bytes
            }
            _ => 0,
        };
        // The `begin` leaves at once (on a stream, says this listener); the
        // chunks are then left to queue.
        take(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut queued = 0;
        let mut chunks = 0;
        for control in rx.try_iter() {
            let bytes = take(control);
            if bytes > 0 {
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
        // Until the uploader is done: it waits for its `end` to be sent.
        while !uploader.is_finished() && std::time::Instant::now() < deadline {
            if let Ok(control) = rx.recv_timeout(std::time::Duration::from_millis(50)) {
                let bytes = take(control);
                if bytes > 0 {
                    stats.send_window.release(bytes);
                    chunks += 1;
                }
            }
        }
        assert_eq!(chunks, expected, "every chunk reached the listener");
        assert_eq!(uploader.join().unwrap(), Ok(chunks as u32));
    }

    /// An engine that activates the file on its `end` gets none once the
    /// profile changed: it is told to drop what it holds.
    #[test]
    fn an_upload_to_an_old_engine_ends_with_the_profile_it_was_chosen_in() {
        use crate::osc::{Control, dispatch::apply_event, parser::OscEvent};
        use std::sync::{Arc, atomic::Ordering};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.sofa");
        std::fs::write(&file, vec![7u8; crate::osc::SEND_WINDOW_BYTES * 2]).unwrap();
        let (state, rx) = crate::host::commands::tests::state_with_outbox(Arc::new(|| {}));
        state.stats.stream_link.store(true, Ordering::Relaxed);
        let announce = |profile: &str| {
            let value = format!(r#"{{"active":"{profile}"}}"#);
            apply_event(
                &mut state.inner.lock().unwrap(),
                OscEvent::StateProfiles { value },
            );
        };
        announce("A");
        let ticket =
            crate::host::commands::engine_files::upload_ticket(&state, crate::osc::Setting::Hrir);
        let mut last = None;
        let result = std::thread::scope(|scope| {
            let uploader = scope.spawn(|| upload_to_renderer(&state, dir.path(), &file, ticket));
            let mut chunks = 0;
            while !uploader.is_finished() || last.is_none() {
                let Ok(Control::SendUpload {
                    transfer,
                    address,
                    args,
                    bytes,
                    ..
                }) = rx.recv_timeout(std::time::Duration::from_millis(50))
                else {
                    continue;
                };
                state.stats.upload_link.handled(transfer, true, true);
                chunks += usize::from(bytes > 0);
                if chunks == 2 {
                    // Its window is full by now or soon: the rest waits.
                    announce("B");
                }
                state.stats.send_window.release(bytes);
                last = Some((address, args));
            }
            uploader.join().unwrap()
        });
        assert_eq!(
            result.unwrap_err(),
            crate::host::commands::engine_files::SUPERSEDED
        );
        for control in rx.try_iter() {
            if let Control::SendUpload { address, args, .. } = control {
                last = Some((address, args));
            }
        }
        let (address, args) = last.unwrap();
        assert_eq!(address, osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END);
        assert_eq!(args, [OscType::Int(-1)], "dropped, not activated");
        // Nor is it begun again there.
        assert!(upload_to_renderer(&state, dir.path(), &file, ticket).is_err());
        assert!(rx.try_iter().next().is_none());
    }

    /// A renderer on this machine, as a test holds one: its datagram socket
    /// and, once `serve_stream` is called, its stream transport on the same
    /// port number.
    struct Renderer {
        udp: std::net::UdpSocket,
        /// Bound to the same port number and not listening: the port stays
        /// this renderer's, and a connection to it is refused. Taken by
        /// [`Self::serve_stream`].
        tcp: Option<socket2::Socket>,
    }

    impl Renderer {
        /// On a port whose TCP side is free too, and not listening yet: a
        /// Studio that tries the stream is refused and uses datagrams.
        fn datagrams_only() -> Self {
            let (udp, tcp) = crate::osc::test_ports::datagram_renderer();
            udp.set_read_timeout(Some(std::time::Duration::from_millis(50)))
                .unwrap();
            Self {
                udp,
                tcp: Some(tcp),
            }
        }

        fn addr(&self) -> std::net::SocketAddr {
            self.udp.local_addr().unwrap()
        }

        /// Serve the stream transport: until the listener returned is
        /// dropped, which gives the port up.
        fn serve_stream(&mut self) -> std::net::TcpListener {
            let tcp = self.tcp.take().expect("served once");
            tcp.listen(8).unwrap();
            tcp.into()
        }

        /// Say what it is, as an engine does to a Studio that registers.
        fn announce(&self, studio: &Studio) {
            let capabilities = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
                addr: osc_contract::STATE_CAPABILITIES.to_string(),
                args: vec![OscType::String("{}".into())],
            }))
            .unwrap();
            let port = studio
                .stats
                .listen_port
                .load(std::sync::atomic::Ordering::Relaxed);
            self.udp
                .send_to(&capabilities, ("127.0.0.1", port as u16))
                .unwrap();
        }

        /// The upload messages among the datagrams received until `done`
        /// says so of them, or for `within`.
        fn upload_datagrams(
            &self,
            within: std::time::Duration,
            done: impl Fn(&[rosc::OscMessage]) -> bool,
        ) -> Vec<rosc::OscMessage> {
            let deadline = std::time::Instant::now() + within;
            let mut buf = vec![0u8; 65536];
            let mut messages = Vec::new();
            while !done(&messages) && std::time::Instant::now() < deadline {
                if let Ok((n, _)) = self.udp.recv_from(&mut buf)
                    && let Ok((_, rosc::OscPacket::Message(message))) =
                        rosc::decoder::decode_udp(&buf[..n])
                    && is_upload(&message)
                {
                    messages.push(message);
                }
            }
            messages
        }
    }

    fn is_upload(message: &rosc::OscMessage) -> bool {
        [
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END,
        ]
        .contains(&message.addr.as_str())
    }

    /// What a renderer that binds a transfer to the sender of its `begin`
    /// ends up with from the upload messages one sender sent it, in order:
    /// the file of the last transfer begun, if it is whole and ended.
    fn received_file(messages: &[rosc::OscMessage]) -> Option<(String, Vec<u8>)> {
        let mut open: Option<(String, usize, Vec<u8>, i32)> = None;
        let mut file = None;
        for message in messages {
            match (message.addr.as_str(), message.args.as_slice()) {
                (
                    osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
                    [OscType::String(name), OscType::Int(total)],
                ) => open = Some((name.clone(), *total as usize, Vec::new(), 0)),
                (
                    osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
                    [OscType::Int(seq), OscType::Blob(data)],
                ) => match open.as_mut() {
                    Some((_, _, bytes, next)) if seq == next => {
                        bytes.extend_from_slice(data);
                        *next += 1;
                    }
                    _ => open = None,
                },
                (osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END, [OscType::Int(count)]) => {
                    file = open
                        .take()
                        .filter(|(_, total, bytes, next)| count == next && bytes.len() == *total)
                        .map(|(name, _, bytes, _)| (name, bytes));
                }
                _ => {}
            }
        }
        file
    }

    /// The real uploader and the real listener of a Studio registered with
    /// `renderer`, and a file to upload.
    struct Studio {
        stats: std::sync::Arc<crate::osc::OscStats>,
        state: std::sync::Arc<SharedState>,
        listener: crate::host::runtime::Worker,
        dir: tempfile::TempDir,
        file: PathBuf,
        data: Vec<u8>,
    }

    impl Studio {
        fn registered_with(renderer: &Renderer) -> Self {
            use std::sync::{Arc, Mutex};
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("set.sofa");
            let data: Vec<u8> = (0..3 * UPLOAD_DATAGRAM_CHUNK + 7)
                .map(|i| (i % 251) as u8)
                .collect();
            std::fs::write(&file, &data).unwrap();
            let stats = crate::osc::OscStats::new();
            let mut live =
                crate::osc::dispatch::Live::new(crate::model::app_state::AppState::new(Vec::new()));
            // As it said when Studio registered.
            live.said.capabilities(Some(0));
            let live = Arc::new(Mutex::new(live));
            let (_, tx, listener) = crate::osc::spawn_listener(
                live.clone(),
                Arc::new(|| {}),
                stats.clone(),
                crate::osc::ListenerConfig {
                    listen_port: 0,
                    register: Some(renderer.addr()),
                    metering: false,
                    playout_sync: false,
                },
            )
            .unwrap();
            // The listener names its renderer on its own thread. An upload
            // chosen before that is chosen for no renderer, and refused once
            // there is one.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while *stats.target.lock().unwrap() != Some(renderer.addr()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the listener names its renderer"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let state = Arc::new(SharedState::new(
                live,
                tx,
                dir.path().join("config"),
                0,
                crate::host::commands::HostPaths::default(),
                stats.clone(),
                Arc::new(|| {}),
            ));
            // An engine on another machine, reached on loopback (a tunnel):
            // the file is sent, not named by its path here.
            state.inner.lock().unwrap().engine_shares_files = Some(false);
            Self {
                stats,
                state,
                listener,
                dir,
                file,
                data,
            }
        }

        fn on_stream(&self) -> bool {
            self.stats
                .stream_link
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        fn wait_for_link(&self, stream: bool) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while self.on_stream() != stream {
                assert!(
                    std::time::Instant::now() < deadline,
                    "stream link: {stream}"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        /// Start the upload with the send window full: its `begin` leaves,
        /// its chunks wait for [`Self::open_window`].
        fn upload_held(&self) -> std::thread::JoinHandle<Result<u32, String>> {
            assert!(self.stats.send_window.reserve(
                crate::osc::SEND_WINDOW_BYTES,
                std::time::Duration::from_secs(1)
            ));
            let state = self.state.clone();
            let dir = self.dir.path().to_path_buf();
            let file = self.file.clone();
            std::thread::spawn(move || {
                upload_to_renderer(
                    &state,
                    &dir,
                    &file,
                    crate::host::commands::engine_files::upload_ticket(
                        &state,
                        crate::osc::Setting::Hrir,
                    ),
                )
            })
        }

        fn open_window(&self) {
            self.stats
                .send_window
                .release(crate::osc::SEND_WINDOW_BYTES);
        }
    }

    /// The renderer's end of the connection Studio opens once `stream`
    /// listens: accepted, and answered as an engine answers.
    fn accept_studio(stream: &std::net::TcpListener) -> std::net::TcpStream {
        use std::io::Write;
        use std::time::Duration;
        stream.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut connection = loop {
            if let Ok((connection, _)) = stream.accept() {
                break connection;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Studio tries the stream"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        connection.set_nonblocking(false).unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let ack = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
            addr: osc_contract::HEARTBEAT_ACK.to_string(),
            args: Vec::new(),
        }))
        .unwrap();
        connection
            .write_all(&osc_contract::stream::frame(&ack).unwrap())
            .unwrap();
        connection
    }

    /// The upload messages read off `connection` until `done` says so.
    fn upload_frames(
        connection: &mut std::net::TcpStream,
        done: impl Fn(&[rosc::OscMessage]) -> bool,
    ) -> Vec<rosc::OscMessage> {
        let mut messages = Vec::new();
        while !done(&messages) {
            let packet =
                osc_contract::stream::read_frame(connection, osc_contract::stream::MAX_PACKET)
                    .expect("the upload arrives over the stream")
                    .expect("the connection stays open");
            if let Ok((_, rosc::OscPacket::Message(message))) = rosc::decoder::decode_udp(&packet)
                && is_upload(&message)
            {
                messages.push(message);
            }
        }
        messages
    }

    fn addresses(messages: &[rosc::OscMessage]) -> Vec<&str> {
        messages.iter().map(|m| m.addr.as_str()).collect()
    }

    /// Upload messages with the number each carries (a chunk's sequence
    /// number, the count an `end` announces), for a failure's log to say
    /// which are missing: `begin, chunk 0, chunk 2, end 3`.
    fn outline(messages: &[rosc::OscMessage]) -> String {
        let one = |m: &rosc::OscMessage| {
            let name = m.addr.rsplit('/').next().unwrap_or_default();
            match m.args.first() {
                Some(OscType::Int(n)) => format!("{name} {n}"),
                _ => name.to_string(),
            }
        };
        messages.iter().map(one).collect::<Vec<_>>().join(", ")
    }

    /// The real uploader and the real listener, against a renderer on this
    /// machine whose stream transport comes up while a transfer begun over
    /// datagrams waits for the send window. The listener moves to the
    /// stream on its own; nothing of the transfer follows it there (the
    /// renderer would refuse a chunk or an `end` from another sender than
    /// the `begin`'s): the upload is begun again on the stream, and all of
    /// it arrives there.
    #[test]
    fn an_upload_whose_link_changes_is_begun_again_on_the_new_link() {
        use std::time::Duration;
        let mut renderer = Renderer::datagrams_only();
        let mut studio = Studio::registered_with(&renderer);

        let uploader = studio.upload_held();
        let over_datagrams =
            renderer.upload_datagrams(Duration::from_secs(5), |seen| !seen.is_empty());
        assert_eq!(
            addresses(&over_datagrams),
            [osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN],
            "the transfer begins over datagrams"
        );
        assert!(!studio.on_stream());

        // The stream transport comes up, and the listener finds it.
        let stream = renderer.serve_stream();
        let mut connection = accept_studio(&stream);
        studio.wait_for_link(true);

        // The window opens: the chunks would now leave on the stream.
        studio.open_window();
        let over_stream = upload_frames(&mut connection, |seen| received_file(seen).is_some());
        assert_eq!(
            over_stream[0].addr,
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
            "nothing of the first transfer came over the stream: {:?}",
            addresses(&over_stream)
        );
        assert_eq!(
            received_file(&over_stream),
            Some(("set.sofa".to_string(), studio.data.clone())),
            "the renderer holds the whole file, from one sender"
        );
        let chunks = over_stream.len() as u32 - 2;
        assert_eq!(uploader.join().unwrap(), Ok(chunks));
        // And nothing more of it went over datagrams.
        assert_eq!(
            renderer
                .upload_datagrams(Duration::from_millis(300), |_| false)
                .len(),
            0
        );
        studio.listener.shutdown();
    }

    /// The other way: a transfer begun on the stream, whose connection ends
    /// while it waits. The listener is back on datagrams; the upload is
    /// begun again there, in chunks a datagram can carry, and all of it
    /// arrives from that one sender.
    #[test]
    fn an_upload_whose_stream_ends_is_begun_again_over_datagrams() {
        use std::time::Duration;
        let mut renderer = Renderer::datagrams_only();
        let stream = renderer.serve_stream();
        let mut studio = Studio::registered_with(&renderer);
        let mut connection = accept_studio(&stream);
        studio.wait_for_link(true);

        let uploader = studio.upload_held();
        let over_stream = upload_frames(&mut connection, |seen| !seen.is_empty());
        assert_eq!(
            addresses(&over_stream),
            [osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN],
            "the transfer begins on the stream"
        );

        // The stream transport goes away, port and all.
        drop(connection);
        drop(stream);
        studio.wait_for_link(false);

        studio.open_window();
        assert!(
            renderer
                .upload_datagrams(Duration::from_secs(2), |_| false)
                .is_empty(),
            "whoever answers there now has not said what it is"
        );
        renderer.announce(&studio);
        let over_datagrams = renderer.upload_datagrams(Duration::from_secs(10), |seen| {
            received_file(seen).is_some()
        });
        // Not `assert_eq!`: the file's bytes would bury the outline.
        assert!(
            received_file(&over_datagrams) == Some(("set.sofa".to_string(), studio.data.clone())),
            "the renderer does not hold the whole file, from one sender: {}",
            outline(&over_datagrams)
        );
        assert_eq!(
            over_datagrams[0].addr,
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
            "nothing of the first transfer came over datagrams"
        );
        let chunks = over_datagrams.len() as u32 - 2;
        assert_eq!(
            chunks as usize,
            studio.data.len().div_ceil(UPLOAD_DATAGRAM_CHUNK),
            "chunks sized for datagrams"
        );
        assert_eq!(uploader.join().unwrap(), Ok(chunks));
        studio.listener.shutdown();
    }

    /// With no renderer to send to, an upload says so instead of reporting
    /// a file sent.
    #[test]
    fn an_upload_with_no_renderer_is_not_reported_sent() {
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("set.sofa");
        std::fs::write(&file, vec![7u8; 100]).unwrap();
        let stats = crate::osc::OscStats::new();
        let live = Arc::new(Mutex::new(crate::osc::dispatch::Live::new(
            crate::model::app_state::AppState::new(Vec::new()),
        )));
        let (_, tx, mut listener) = crate::osc::spawn_listener(
            live.clone(),
            Arc::new(|| {}),
            stats.clone(),
            crate::osc::ListenerConfig {
                listen_port: 0,
                register: None,
                metering: false,
                playout_sync: false,
            },
        )
        .unwrap();
        let state = SharedState::new(
            live,
            tx,
            dir.path().join("config"),
            0,
            crate::host::commands::HostPaths::default(),
            stats,
            Arc::new(|| {}),
        );
        let started = std::time::Instant::now();
        let refused = upload_to_renderer(
            &state,
            dir.path(),
            &file,
            crate::host::commands::engine_files::upload_ticket(&state, crate::osc::Setting::Hrir),
        )
        .unwrap_err();
        assert!(refused.contains("no renderer"), "{refused}");
        assert!(
            started.elapsed() < UPLOAD_PATIENCE / 2,
            "said at once, not after waiting for a listener that sends nothing"
        );
        listener.shutdown();
    }

    /// Datagram-sized chunks with a pause every 16 over UDP; large chunks over
    /// the stream (#680, step 3); the size follows what the link is said to
    /// be at each chunk (an upload says the same for all of a transfer, the
    /// link of its `begin`: a transfer does not survive a change of link,
    /// see `an_upload_whose_link_changes_is_begun_again_on_the_new_link`).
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
        // A room set, `Data.IR` as `[M][R][E][N]`, shows its own like any other.
        let meta = file_meta(&copy(&fixtures.join("chunked_multispeaker_brir.sofa")));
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

    /// The root-only read gives the attributes the set reader gave, on every
    /// file of the repository's fixtures it opens, fuzzed ones included; the
    /// ones it refuses are only required not to panic.
    #[test]
    fn global_attributes_match_the_set_reader_on_the_fixtures() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../omniphony-renderer/renderer/tests/sofa");
        let mut files: Vec<_> = [fixtures.clone(), fixtures.join("malformed")]
            .iter()
            .flat_map(|dir| std::fs::read_dir(dir).unwrap())
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "sofa"))
            .collect();
        files.sort();
        let (mut compared, mut top_folder) = (0, 0);
        for file in &files {
            let bytes = std::fs::read(file).unwrap();
            let ours = global_attributes(&bytes);
            let Ok(sofa) = sofar::reader::LazySofa::open(&bytes) else {
                continue;
            };
            let attrs = &sofa.hrtf().attributes;
            let get = |k: &str| attrs.get(k).cloned().unwrap_or_default();
            let ours = ours.unwrap_or_else(|| panic!("{}: not read", file.display()));
            assert_eq!(ours.license, get("License"), "{}", file.display());
            assert_eq!(ours.author, get("AuthorContact"), "{}", file.display());
            assert_eq!(ours.organization, get("Organization"), "{}", file.display());
            compared += 1;
            top_folder += usize::from(file.parent() == Some(fixtures.as_path()));
        }
        // The 12 sets of the top folder open (it may gain more), and some
        // fuzzed ones.
        assert!(top_folder >= 12, "{compared} of {} compared", files.len());
        assert!(compared > top_folder);

        let pulse = std::fs::read(fixtures.join("Pulse.sofa")).unwrap();
        // Where the one attribute named `name` is named, in `bytes`.
        let named = |bytes: &[u8], name: &str| {
            let name = [b"\0\0", name.as_bytes(), b"\0"].concat();
            let at: Vec<_> = bytes
                .windows(name.len())
                .enumerate()
                .filter(|(_, w)| *w == name.as_slice())
                .map(|(i, _)| i + 2)
                .collect();
            assert_eq!(at.len(), 1, "{}", String::from_utf8_lossy(&name));
            at[0]
        };

        // Two attributes of one name, as a crafted file can have: the set
        // reader keeps the last that has a value. `Comment`, before
        // `License`, and `DatabaseName`, after `Organization`, renamed to
        // them (same lengths).
        let mut bytes = pulse.clone();
        assert!(named(&bytes, "Comment") < named(&bytes, "License"));
        assert!(named(&bytes, "DatabaseName") > named(&bytes, "Organization"));
        let at = named(&bytes, "Comment");
        bytes[at..at + 7].copy_from_slice(b"License");
        let at = named(&bytes, "DatabaseName");
        bytes[at..at + 12].copy_from_slice(b"Organization");
        let before = global_attributes(&pulse).unwrap();
        let ours = global_attributes(&bytes).unwrap();
        let sofa = sofar::reader::LazySofa::open(&bytes).unwrap();
        let attrs = &sofa.hrtf().attributes;
        assert_eq!(ours.license, attrs["License"]);
        assert_eq!(ours.organization, attrs["Organization"]);
        // The renaming took: the organisation is now the database's name.
        assert_eq!(ours.license, before.license);
        assert_ne!(ours.organization, before.organization);

        // A set the set reader refuses for its variables still shows its
        // attributes: `Pulse.sofa` with `Data.IR` renamed `Data.IX`.
        let mut bytes = pulse.clone();
        let at: Vec<_> = bytes
            .windows(7)
            .enumerate()
            .filter(|(_, w)| *w == b"Data.IR")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(at.len(), 1);
        bytes[at[0] + 6] = b'X';
        assert!(sofar::reader::LazySofa::open(&bytes).is_err());
        let ours = global_attributes(&bytes).unwrap();
        assert_eq!(ours.license, before.license);
        assert!(!ours.license.is_empty());

        // An HDF5 file that is not a SOFA set has no licence line to show,
        // as the set reader has none: `Pulse.sofa` with its `Conventions`
        // attribute rewritten from `SOFA` to `SOFX`, which parses.
        let mut bytes = pulse;
        // The name, then the datatype and dataspace before the value.
        let value = named(&bytes, "Conventions") + "Conventions\0".len() + 12;
        assert_eq!(&bytes[value..value + 4], b"SOFA");
        bytes[value + 3] = b'X';
        assert!(sofar::hdf::parse_with_children(&bytes).is_ok());
        assert!(sofar::reader::LazySofa::open(&bytes).is_err());
        assert!(global_attributes(&bytes).is_none());
    }

    /// A sidecar written by an older reading is read again, so a set it found
    /// nothing in gets its licence line; so is one left by a file of another
    /// length; a current one is trusted.
    #[test]
    fn an_older_sidecar_is_read_again() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../omniphony-renderer/renderer/tests/sofa");
        let dir = tempfile::tempdir().unwrap();
        let set = dir.path().join("set.sofa");
        std::fs::copy(fixtures.join("chunked_multispeaker_brir.sofa"), &set).unwrap();
        let sidecar = set.with_extension("sofa.meta.json");

        // What a Studio wrote for a room set before it read their attributes,
        // given the file's length here so that its version alone is stale.
        let len = std::fs::metadata(&set).unwrap().len();
        let old = format!(r#"{{"license":"","author":"","organization":"","file_len":{len}}}"#);
        std::fs::write(&sidecar, old).unwrap();
        let meta = file_meta(&set);
        assert!(!meta.license.is_empty(), "{meta:?}");
        assert_eq!(meta.version, META_VERSION);
        let kept: SofaMeta = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert_eq!((&kept.license, kept.version), (&meta.license, META_VERSION));

        assert_eq!(kept.file_len, len);
        let current = |file_len| SofaMeta {
            license: "kept".into(),
            version: META_VERSION,
            file_len,
            ..SofaMeta::default()
        };
        std::fs::write(&sidecar, serde_json::to_vec(&current(len)).unwrap()).unwrap();
        assert_eq!(file_meta(&set).license, "kept");
        // One written by a newer Studio too.
        let newer = SofaMeta {
            version: META_VERSION + 1,
            ..current(len)
        };
        std::fs::write(&sidecar, serde_json::to_vec(&newer).unwrap()).unwrap();
        assert_eq!(file_meta(&set).license, "kept");
        // The file was replaced by one of another length since.
        std::fs::write(&sidecar, serde_json::to_vec(&current(len + 1)).unwrap()).unwrap();
        assert_eq!(file_meta(&set).license, meta.license);
    }

    /// A file the parser panics on shows no licence line and gets its
    /// sidecar, instead of ending the listing's job on every listing.
    #[test]
    fn a_reader_that_panics_leaves_the_licence_line_blank() {
        let dir = tempfile::tempdir().unwrap();
        let set = dir.path().join("set.sofa");
        std::fs::write(&set, b"not read").unwrap();
        let meta = file_meta_with(&set, |_| panic!("the parser's own panic"));
        assert!(meta.license.is_empty());
        let kept: SofaMeta =
            serde_json::from_slice(&std::fs::read(set.with_extension("sofa.meta.json")).unwrap())
                .unwrap();
        assert_eq!(kept.version, META_VERSION);
        // Not read again: the sidecar answers.
        let meta = file_meta_with(&set, |_| Some(read_again()));
        assert!(meta.license.is_empty());
    }

    fn read_again() -> SofaMeta {
        SofaMeta {
            license: "read again".into(),
            ..SofaMeta::default()
        }
    }

    /// A set put in the cache over another of the same length, by a download
    /// or an import, shows its own attributes and not those its sidecar kept
    /// of the set before: the sidecar is only checked against the length.
    #[test]
    fn a_set_replaced_by_one_of_the_same_length_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let read = |bytes: &[u8]| {
            Some(SofaMeta {
                license: String::from_utf8_lossy(bytes).into_owned(),
                ..SofaMeta::default()
            })
        };
        let set = dir.path().join("set.sofa");
        std::fs::write(&set, b"licence A").unwrap();
        assert_eq!(file_meta_with(&set, read).license, "licence A");

        let part = set.with_extension("part");
        std::fs::write(&part, b"licence B").unwrap();
        finish_download(&part, &set).unwrap();
        assert_eq!(file_meta_with(&set, read).license, "licence B");

        let picked = tempfile::tempdir().unwrap();
        let src = picked.path().join("set.sofa");
        std::fs::write(&src, b"licence C").unwrap();
        assert_eq!(import_local(dir.path(), &src).unwrap(), set);
        assert_eq!(file_meta_with(&set, read).license, "licence C");

        // And the cached copy, untouched, keeps answering from its sidecar.
        assert_eq!(
            file_meta_with(&set, |_| Some(read_again())).license,
            "licence C"
        );
    }

    /// A file that is not read leaves no sidecar: what kept it from being
    /// read may not last, and a sidecar would keep its blank line for good.
    #[test]
    fn a_file_not_read_leaves_no_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let set = dir.path().join("gone.sofa");
        assert!(
            file_meta_with(&set, |_| Some(read_again()))
                .license
                .is_empty()
        );
        assert!(!set.with_extension("sofa.meta.json").exists());
        std::fs::write(&set, b"there now").unwrap();
        assert_eq!(
            file_meta_with(&set, |_| Some(read_again())).license,
            "read again"
        );
    }

    /// Attributes as long as a crafted file likes, control characters that
    /// JSON writes six bytes long included, still fit their sidecar: one
    /// that did not would be refused, and the set read whole, at every
    /// listing.
    #[test]
    fn long_attributes_are_cut_to_fit_their_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let set = dir.path().join("set.sofa");
        std::fs::write(&set, b"read by the closure").unwrap();
        // A two-byte character straddling the room left for the `…`, then
        // control characters.
        let room = MAX_ATTRIBUTE_BYTES - '…'.len_utf8();
        let long = format!("{}é{}", "a".repeat(room - 1), "\u{1}".repeat(70_000));
        let meta = file_meta_with(&set, |_| {
            Some(SofaMeta {
                license: long.clone(),
                author: "\u{1}".repeat(70_000),
                organization: "\u{1}".repeat(70_000),
                ..SofaMeta::default()
            })
        });
        // Cut before the two-byte character that would end past the room.
        assert_eq!(meta.license, format!("{}…", "a".repeat(room - 1)));
        assert_eq!(meta.author.len(), MAX_ATTRIBUTE_BYTES);
        assert!(meta.author.ends_with('…'));
        let sidecar = std::fs::read(set.with_extension("sofa.meta.json")).unwrap();
        let max = crate::bounded_file::FileKind::SofaMeta.max_bytes();
        assert!(sidecar.len() as u64 <= max, "{} B", sidecar.len());
        // Kept: the sidecar answers the next listing.
        let again = file_meta_with(&set, |_| Some(read_again()));
        assert_eq!(again.license, meta.license);
        assert_eq!(again.organization, meta.organization);
    }

    /// A licence longer than what is kept of it is classified whole: a
    /// restriction past the cut still warns, at the first reading and at
    /// every listing the sidecar answers. One that is not cut is classified
    /// from its text, and its sidecar holds no class.
    #[test]
    fn a_cut_licence_keeps_the_class_of_its_whole_text() {
        let dir = tempfile::tempdir().unwrap();
        let set = dir.path().join("set.sofa");
        std::fs::write(&set, b"read by the closure").unwrap();
        let long = format!(
            "{} Non-commercial use only.",
            "These measurements are provided as they are. ".repeat(48)
        );
        assert!(long.len() > MAX_ATTRIBUTE_BYTES);
        let meta = file_meta_with(&set, |_| {
            Some(SofaMeta {
                license: long.clone(),
                ..SofaMeta::default()
            })
        });
        assert!(!meta.license.contains("commercial"), "the cut kept the end");
        assert_eq!(license_class(&meta.license), LicenseClass::Other);
        assert_eq!(meta.license_class(), LicenseClass::NonCommercial);
        let again = file_meta_with(&set, |_| Some(read_again()));
        assert_eq!(again.license, meta.license);
        assert_eq!(again.license_class(), LicenseClass::NonCommercial);

        let short = dir.path().join("short.sofa");
        std::fs::write(&short, b"read by the closure").unwrap();
        let meta = file_meta_with(&short, |_| {
            Some(SofaMeta {
                license: "CC BY 4.0".into(),
                ..SofaMeta::default()
            })
        });
        assert_eq!(meta.cut_license_class, None);
        assert_eq!(meta.license_class(), LicenseClass::Attribution);
        let sidecar = std::fs::read_to_string(short.with_extension("sofa.meta.json")).unwrap();
        assert!(!sidecar.contains("cut_license_class"), "{sidecar}");
        // No licence at all, a set that could not be read included, warns.
        assert_eq!(SofaMeta::default().license_class(), LicenseClass::Missing);
        assert!(LicenseClass::Missing.warns());
    }

    /// A cut licence whose part kept warns keeps its warning when a word
    /// further on would classify the whole text as free (a note that the
    /// licence text itself is in the public domain); when both warn, the
    /// whole text's class is kept. Padding is dropped before anything is
    /// cut, and only from a value too long to keep.
    #[test]
    fn a_cut_licence_keeps_a_warning_either_part_gives() {
        let dir = tempfile::tempdir().unwrap();
        let set = dir.path().join("set.sofa");
        std::fs::write(&set, b"read by the closure").unwrap();
        let long = format!(
            "Licensed under CC BY-NC-SA 4.0. {} This legal code is dedicated to the \
             public domain under CC0.",
            "Section text. ".repeat(200)
        );
        assert_eq!(license_class(&long), LicenseClass::PublicDomain);
        let meta = file_meta_with(&set, |_| {
            Some(SofaMeta {
                license: long.clone(),
                ..SofaMeta::default()
            })
        });
        assert!(meta.license.ends_with('…'));
        assert_eq!(meta.license_class(), LicenseClass::NonCommercialShareAlike);
        let again = file_meta_with(&set, |_| Some(read_again()));
        assert_eq!(again.license_class(), LicenseClass::NonCommercialShareAlike);

        // Padding is not text: a short licence padded past the limit is
        // kept whole, and classified from its text.
        let padded = dir.path().join("padded.sofa");
        std::fs::write(&padded, b"read by the closure").unwrap();
        let meta = file_meta_with(&padded, |_| {
            Some(SofaMeta {
                license: format!("{}CC BY 4.0{}", " ".repeat(3000), " ".repeat(3000)),
                organization: format!("Lab{}", "\n".repeat(3000)),
                ..SofaMeta::default()
            })
        });
        assert_eq!(meta.license, "CC BY 4.0");
        assert_eq!(meta.organization, "Lab");
        assert_eq!(meta.cut_license_class, None);
        assert_eq!(meta.license_class(), LicenseClass::Attribution);

        // A value that fits is kept as it is, padding included, up to the
        // limit itself.
        let short = dir.path().join("short.sofa");
        std::fs::write(&short, b"read by the closure").unwrap();
        let meta = file_meta_with(&short, |_| {
            Some(SofaMeta {
                license: " CC0 ".into(),
                author: format!(" {} ", "a".repeat(MAX_ATTRIBUTE_BYTES - 2)),
                organization: "  Lab  ".into(),
                ..SofaMeta::default()
            })
        });
        assert_eq!(
            (
                meta.license.as_str(),
                meta.author.as_str(),
                meta.organization.as_str()
            ),
            (
                " CC0 ",
                format!(" {} ", "a".repeat(MAX_ATTRIBUTE_BYTES - 2)).as_str(),
                "  Lab  "
            )
        );

        // Both parts warn: the whole text's class, the more precise one.
        let both = dir.path().join("both.sofa");
        std::fs::write(&both, b"read by the closure").unwrap();
        let meta = file_meta_with(&both, |_| {
            Some(SofaMeta {
                license: format!(
                    "CC BY-NC 4.0. {} Derivatives: by-nc-sa.",
                    "Terms. ".repeat(400)
                ),
                ..SofaMeta::default()
            })
        });
        assert_eq!(license_class(&meta.license), LicenseClass::NonCommercial);
        assert_eq!(meta.license_class(), LicenseClass::NonCommercialShareAlike);
    }

    /// The classifier's job is to say "you may not ship this" at a glance: the
    /// non-commercial variants and a missing licence are the warnings, the
    /// permissive ones are not.
    #[test]
    fn non_commercial_and_missing_licences_warn() {
        use LicenseClass::*;
        for (licence, class) in [
            ("CC BY-NC-SA 4.0", NonCommercialShareAlike),
            ("Creative Commons non-commercial", NonCommercial),
            ("CC BY-NC 4.0", NonCommercial),
            ("  ", Missing),
            ("No license", NoLicense),
            ("CC0", PublicDomain),
            ("Public domain", PublicDomain),
            ("CC BY-SA 4.0", ShareAlike),
            ("https://creativecommons.org/licenses/by/4.0/", Attribution),
            ("CC BY 4.0", Attribution),
            ("cc-by", Attribution),
            ("MIT", Mit),
            ("Ask the lab", Other),
        ] {
            assert_eq!(license_class(licence), class, "{licence}");
        }
        for warns in [Missing, NoLicense, NonCommercialShareAlike, NonCommercial] {
            assert!(warns.warns(), "{warns:?}");
        }
        for free in [PublicDomain, ShareAlike, Attribution, Mit, Other] {
            assert!(!free.warns(), "{free:?}");
        }
    }

    #[test]
    fn sizes_switch_unit_at_a_megabyte() {
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(512 * 1024), "512 kB");
    }

    /// The SOFA readers take bounded regular files (`bounded_file`): a FIFO
    /// in the cache, or picked for import, is refused without waiting for a
    /// writer, and a link to a real set still reads.
    #[cfg(unix)]
    #[test]
    fn sofa_readers_refuse_a_fifo_and_follow_a_link() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../omniphony-renderer/renderer/tests/sofa");
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let fifo = dir.path().join("pipe.sofa");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path; mkfifo only creates the node.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let link = dir.path().join("linked.sofa");
        std::os::unix::fs::symlink(fixtures.join("Pulse.sofa"), &link).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let (fifo2, cache2) = (fifo.clone(), cache.clone());
        std::thread::spawn(move || {
            let meta = file_meta(&fifo2);
            let import = import_local(&cache2, &fifo2);
            let _ = tx.send((meta, import));
        });
        let (meta, import) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a FIFO named like a SOFA set must not block its readers");
        assert!(meta.license.is_empty());
        // Nothing kept of a file not read.
        assert!(!fifo.with_extension("sofa.meta.json").exists());
        let err = import.unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
        assert!(!cache.join("pipe.sofa").exists());

        assert!(!file_meta(&link).license.is_empty());
        let imported = import_local(&cache, &link).unwrap();
        assert_eq!(
            std::fs::read(&imported).unwrap(),
            std::fs::read(fixtures.join("Pulse.sofa")).unwrap()
        );
    }
}
