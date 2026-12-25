use std::collections::HashMap;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use renderer::backend_files;
use renderer::backend_params::ParamValue;
use renderer::live_params::RendererControl;
use rosc::{OscMessage, OscType};
use runtime_control::HostControlHandler;
use runtime_control::command::{RuntimeCommand, parse_process_command};
use runtime_control::command_table::{self, Command};
use runtime_control::context::RuntimeControlContext;
use runtime_control::osc::{
    BroadcastUpdate, BroadcastValue, ControlEffects, Notify, apply_simple_osc_control,
    gaintable_chunk_broadcasts,
};
use runtime_control::osc::{
    parse_bool_arg, parse_f32_arg, parse_nonnegative_u32_arg, parse_positive_u32_arg,
    parse_string_arg,
};
use runtime_control::osc_contract;
use runtime_control::remote_policy::Role;

use super::client_registry::OscClientRegistry;
use super::export::{broadcast_live_state, export_current_layout, save_live_config};
use super::gaintable::GaintableCache;
use super::hrtf_upload::{self, Begin, End, HrtfUpload};
use super::peer::Peer;
use super::recompute::trigger_layout_recompute;
use super::transport::{
    broadcast_args, broadcast_blob, broadcast_fff, broadcast_float, broadcast_int,
    broadcast_string, resolve_register_addr, send_diag_state, send_message_to_client,
    send_metering_state, send_update_to_client,
};
use runtime_control::file_upload::{self, FileUpload};

/// What became of a control message, for its sender
/// ([`osc_contract::STATE_CONTROL_ERROR`]).
#[derive(Debug, PartialEq)]
pub(crate) enum ControlOutcome {
    /// A handler took it. It may still have changed nothing (a value already
    /// in force, a stale realtime sequence number).
    Handled,
    /// Its handler refused it, for this reason.
    Invalid(String),
    /// Well formed, but its handler could not apply it now, for this reason
    /// ([`osc_contract::CONTROL_ERROR_NOT_APPLIED`]).
    NotApplied(String),
    /// No handler took it.
    Unhandled,
    /// Refused because of who sent it, for this reason
    /// ([`osc_contract::CONTROL_ERROR_NOT_ALLOWED`]).
    NotAllowed(String),
    /// Validated for another engine instance or profile state than this one
    /// ([`super::guard`], [`osc_contract::CONTROL_ERROR_STALE_DESTINATION`]).
    Stale(String),
}

impl ControlOutcome {
    fn invalid(reason: impl Into<String>) -> Self {
        Self::Invalid(reason.into())
    }
}

#[derive(Default)]
pub(crate) struct RealtimeSeqState {
    pub master_gain: Option<i32>,
    pub speaker_gain: HashMap<usize, i32>,
}

/// What an engine handler of [`ENGINE_COMMANDS`] reaches.
pub(crate) struct Dispatch<'a> {
    msg: &'a OscMessage,
    /// The sender, for the handlers that reply point-to-point.
    src: &'a Peer,
    control: &'a Arc<RendererControl>,
    host: Option<&'a Arc<dyn HostControlHandler>>,
    realtime_seq: &'a mut RealtimeSeqState,
    hrtf_upload: &'a mut HrtfUpload<Peer>,
    store_upload: &'a mut FileUpload<Peer>,
    socket: &'a Arc<UdpSocket>,
    clients: &'a Arc<OscClientRegistry>,
    gaintable_cache: &'a Arc<GaintableCache>,
}

type EngineHandler = fn(&mut Dispatch) -> ControlOutcome;

/// The engine's control addresses (see `runtime_control::command_table`):
/// the mpv overlay, the per-client subscriptions, the realtime gains, the
/// bridge and input paths, the profiles, the backend files and the layout
/// export. Tried after the live options, before the process commands, the
/// core's table and the host.
pub(crate) static ENGINE_COMMANDS: &[Command<EngineHandler>] = &[
    Command::exact(osc_contract::CONTROL_OVERLAY_ENABLED, overlay_enabled),
    Command::exact(osc_contract::CONTROL_OVERLAY_LABELS, overlay_labels),
    Command::exact(osc_contract::CONTROL_OVERLAY_OBJECTS, overlay_objects),
    Command::exact(
        osc_contract::CONTROL_OVERLAY_HEATMAP_ENABLED,
        overlay_heatmap_enabled,
    ),
    Command::exact(
        osc_contract::CONTROL_OVERLAY_HEATMAP_CUSTOM_STOPS,
        overlay_heatmap_custom_stops,
    ),
    Command::exact(
        osc_contract::CONTROL_OVERLAY_HEATMAP_BANDS,
        overlay_heatmap_bands,
    ),
    Command::exact(
        osc_contract::CONTROL_OVERLAY_HEATMAP_COLORMAP,
        overlay_heatmap_colormap,
    ),
    Command::exact(osc_contract::CONTROL_OVERLAY_TRAILS, overlay_trails),
    Command::exact(osc_contract::CONTROL_OVERLAY_TAG, overlay_tag),
    Command::exact(
        osc_contract::CONTROL_DEBUG_SPEAKER_GAINTABLE_SUBSCRIBE,
        debug_speaker_gaintable_subscribe,
    ),
    Command::exact(
        osc_contract::CONTROL_DEBUG_SPEAKER_GAINTABLE_UNSUBSCRIBE,
        debug_speaker_gaintable_unsubscribe,
    ),
    Command::exact(
        osc_contract::CONTROL_DEBUG_SPEAKER_GAINTABLE_NACK,
        debug_speaker_gaintable_nack,
    ),
    Command::exact(osc_contract::CONTROL_METERING, metering),
    Command::exact(osc_contract::CONTROL_DIAG_ENABLED, diag_enabled),
    Command::exact(osc_contract::CONTROL_INPUT_REFRESH, input_refresh),
    Command::exact(
        osc_contract::CONTROL_REALTIME_MASTER_GAIN,
        realtime_master_gain,
    ),
    Command::exact(
        osc_contract::CONTROL_REALTIME_SPEAKER_GAIN,
        realtime_speaker_gain,
    ),
    Command::exact(osc_contract::CONTROL_RENDER_BRIDGE_PATH, render_bridge_path),
    Command::exact(
        osc_contract::CONTROL_RENDER_BRIDGE_PATHS,
        render_bridge_paths,
    ),
    Command::exact(osc_contract::CONTROL_RENDER_INPUT_PIPE, render_input_pipe),
    Command::exact(osc_contract::CONTROL_BACKEND_FILE_GET, backend_file_get),
    Command::exact(osc_contract::CONTROL_BACKEND_FILE_LIST, backend_file_list),
    Command::exact(osc_contract::CONTROL_BACKEND_FILE_PUT, backend_file_put),
    Command::exact(osc_contract::CONTROL_LAYOUT_EXPORT, layout_export),
    Command::exact(
        osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
        hrtf_upload_begin,
    ),
    Command::exact(
        osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
        hrtf_upload_chunk,
    ),
    Command::exact(
        osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END,
        hrtf_upload_end,
    ),
    Command::exact(osc_contract::CONTROL_FILE_UPLOAD_BEGIN, file_upload_begin),
    Command::exact(osc_contract::CONTROL_FILE_UPLOAD_CHUNK, file_upload_chunk),
    Command::exact(osc_contract::CONTROL_FILE_UPLOAD_END, file_upload_end),
    Command::exact(osc_contract::CONTROL_FILE_LIST, file_list),
    Command::any(
        &[
            osc_contract::CONTROL_PROFILE_SWITCH,
            osc_contract::CONTROL_PROFILE_CREATE,
            osc_contract::CONTROL_PROFILE_DELETE,
            osc_contract::CONTROL_PROFILE_RENAME,
        ],
        profile,
    ),
];

/// SOFA upload, for a Studio that does not share a filesystem with the
/// renderer: see [`super::hrtf_upload`] for the transfer, whose it is and how
/// it ends. Every refusal is answered to its sender; giving a transfer up is
/// not one.
fn hrtf_upload_begin(d: &mut Dispatch) -> ControlOutcome {
    let name = parse_string_arg(d.msg.args.first()).unwrap_or_default();
    let total = match d.msg.args.get(1) {
        Some(OscType::Int(total)) => i64::from(*total),
        _ => 0,
    };
    match d.hrtf_upload.begin(d.src.clone(), &name, total) {
        Begin::Started {
            name,
            total,
            replaced,
        } => {
            if let Some(replaced) = replaced {
                log::warn!(
                    "hrtf upload of {} dropped: replaced by a new upload from {}",
                    replaced.name,
                    if replaced.own {
                        "its client"
                    } else {
                        "another client"
                    }
                );
            }
            log::info!("hrtf upload started: {name} ({total} bytes) from {}", d.src);
            ControlOutcome::Handled
        }
        // A fixed reason: the name is the sender's, of any length, and a
        // reply that carried it could outgrow what the transport takes.
        Begin::BadName { .. } => ControlOutcome::invalid(format!(
            "not a .sofa file name of at most {} bytes",
            hrtf_upload::MAX_NAME_BYTES
        )),
        Begin::BadSize { .. } => ControlOutcome::invalid(format!(
            "not a file size from 1 to {} bytes: {total}",
            hrtf_upload::MAX_BYTES
        )),
    }
}

/// What a sender is told of a chunk or an `end` when the open transfer is
/// another client's.
const UPLOAD_NOT_OWNER: &str = "another client's upload is in progress: it is not this sender's";
const UPLOAD_NONE: &str = "no upload in progress";

fn hrtf_upload_chunk(d: &mut Dispatch) -> ControlOutcome {
    let (Some(OscType::Int(seq)), Some(OscType::Blob(data))) =
        (d.msg.args.first(), d.msg.args.get(1))
    else {
        return ControlOutcome::invalid("expected a sequence number and a blob");
    };
    let Ok(seq) = u32::try_from(*seq) else {
        return ControlOutcome::invalid(format!("not a sequence number: {seq}"));
    };
    match d.hrtf_upload.chunk(d.src, seq, data) {
        hrtf_upload::Chunk::Accepted => ControlOutcome::Handled,
        hrtf_upload::Chunk::NoTransfer => ControlOutcome::invalid(UPLOAD_NONE),
        hrtf_upload::Chunk::NotOwner => ControlOutcome::NotAllowed(UPLOAD_NOT_OWNER.into()),
        hrtf_upload::Chunk::Aborted => {
            log::info!("hrtf upload aborted: chunk {seq} out of sequence or oversize");
            ControlOutcome::invalid(format!(
                "chunk {seq} is out of sequence or past the announced size: upload dropped"
            ))
        }
    }
}

fn hrtf_upload_end(d: &mut Dispatch) -> ControlOutcome {
    // A negative count gives the transfer up: nothing received matches it.
    // Three outcomes: the owner's upload is dropped (handled); nothing is in
    // progress, so nothing is done (handled); another sender's upload is in
    // progress, and it is not this one's to give up (not allowed).
    let chunks = match d.msg.args.first() {
        Some(OscType::Int(chunks)) => u32::try_from(*chunks).ok(),
        _ => return ControlOutcome::invalid("expected a chunk count"),
    };
    let mut effects = ControlEffects::default();
    match d.hrtf_upload.end(d.src, chunks) {
        End::Complete { name, segments } => {
            // The active config's directory, as for the stores.
            let config_dir = stores_config_dir(d.control);
            let dir = config_dir
                .as_deref()
                .map(|dir| {
                    renderer::managed_files::store_dir(dir, renderer::managed_files::Store::Hrtf)
                })
                .unwrap_or_else(|| PathBuf::from("hrtf"));
            match write_hrtf_file(&dir, &name, &segments) {
                Ok(file) => {
                    // The copy in memory goes before the engine loads the file.
                    drop(segments);
                    // The source it selects may be the one live already (the
                    // same name uploaded again): read anew, as from a store
                    // upload.
                    reload_replaced_file(
                        d.control,
                        config_dir.as_deref(),
                        renderer::managed_files::Store::Hrtf,
                        &file,
                    );
                    let path = file.to_string_lossy().into_owned();
                    let source = renderer::binaural::HrirSource::Sofa(path.as_str().into());
                    let mut live = d.control.live.write();
                    renderer::options::remember_hrir_file(&mut live.binaural, &source);
                    live.binaural.hrir_source = source;
                    drop(live);
                    effects.mark_dirty = true;
                    effects.log_message = Some(format!("hrtf upload complete, activated: {path}"));
                }
                Err(e) => {
                    log::warn!("hrtf upload write failed: {e}");
                    return ControlOutcome::invalid(format!(
                        "upload received but not written, nothing selected: {e}"
                    ));
                }
            }
        }
        End::Incomplete {
            received,
            total,
            chunks,
            expected_chunks: None,
        } => {
            log::info!(
                "hrtf upload given up by its client, dropped: {received}/{total} bytes, \
                 {chunks} chunks"
            );
            return ControlOutcome::Handled;
        }
        End::Incomplete {
            received,
            total,
            chunks,
            expected_chunks: Some(expected),
        } => {
            let reason = format!(
                "upload incomplete, dropped: {received}/{total} bytes, {chunks}/{expected} chunks"
            );
            log::info!("hrtf {reason}");
            return ControlOutcome::invalid(reason);
        }
        End::NotOwner => return ControlOutcome::NotAllowed(UPLOAD_NOT_OWNER.into()),
        // Giving up what is no longer there is done.
        End::NoTransfer if chunks.is_none() => return ControlOutcome::Handled,
        End::NoTransfer => return ControlOutcome::invalid(UPLOAD_NONE),
    }
    apply_control_effects(
        effects,
        d.control,
        d.host,
        d.socket,
        d.clients,
        d.gaintable_cache,
    )
}

/// Write a received upload, in order, as `dir/name`: to a file of its own
/// first, which takes the name only once it is whole. A failed write leaves
/// the file of that name as it was, and two listeners writing the same name
/// (a second engine on this machine) never mix their bytes: the file is one
/// upload's, whole. The name is taken by a rename, so what was there is
/// replaced, not rewritten (a link is not written through).
///
/// A rename asks nothing of the file it replaces, only of the directory, so
/// what rewriting a file in place would have respected is asked here: a file
/// already there that the engine may not write is not replaced, and the one
/// that takes its place has its access permissions, from before the first
/// byte is written to it — less those of its owner or its group when the new
/// file's is not the same (a file made by another user, or for another
/// group: the same bits would then open it to other people).
fn write_hrtf_file(dir: &Path, name: &str, segments: &[Vec<u8>]) -> std::io::Result<PathBuf> {
    use std::io::Write;

    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let replaced = replaceable(&path)?;
    let (partial, mut file) = create_partial(dir, replaced.as_ref())?;
    let written = (|| {
        for segment in segments {
            file.write_all(segment)?;
        }
        drop(file);
        std::fs::rename(&partial, &path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    Ok(path)
}

/// The regular file at `path`, which an upload is about to replace; `None`
/// when nothing is there, or something that is not a regular file (a link, a
/// directory: the rename then decides). An error when the file is there and
/// the engine may not write it — asked by opening it for writing, which
/// changes nothing of it.
fn replaceable(path: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
    let existing = match std::fs::symlink_metadata(path) {
        Ok(existing) if existing.is_file() => existing,
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    std::fs::OpenOptions::new().write(true).open(path)?;
    Ok(Some(existing))
}

/// The access bits of the file that replaces one of mode `replaced`: the
/// same, except that bits granted to an owner or a group that are not the
/// new file's are not handed to the new file's. Its owner can always read
/// and write it.
#[cfg(unix)]
fn access_kept(replaced: u32, same_owner: bool, same_group: bool) -> u32 {
    // The access bits only: not what makes a file run as its owner.
    let mut access = replaced & 0o777;
    if !same_owner {
        access = (access & 0o077) | 0o600;
    }
    if !same_group {
        access &= !0o070;
    }
    access
}

/// A file of this call's own in `dir`, for an upload to be written to before
/// it takes its name: never one that is already there (what a killed engine
/// of the same process id left, another engine's in progress), so the next
/// free name is taken instead. Short, whatever the upload's name, and not a
/// `.sofa`: never listed, never loaded.
///
/// With `replaced`, the file it will replace, it is created readable by its
/// owner alone and given that file's access permissions ([`access_kept`])
/// before anything is written to it: at no time is it open to anyone the
/// replaced file is closed to.
fn create_partial(
    dir: &Path,
    replaced: Option<&std::fs::Metadata>,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SERIAL: AtomicU64 = AtomicU64::new(0);

    let (partial, file) = loop {
        let partial = dir.join(format!(
            ".upload-{}-{}.part",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if replaced.is_some() {
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        }
        match options.open(&partial) {
            Ok(file) => break (partial, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    };
    #[cfg(unix)]
    if let Some(replaced) = replaced {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let given = file.metadata().and_then(|mine| {
            let access = access_kept(
                replaced.mode(),
                mine.uid() == replaced.uid(),
                mine.gid() == replaced.gid(),
            );
            file.set_permissions(std::fs::Permissions::from_mode(access))
        });
        if let Err(e) = given {
            drop(file);
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
    }
    #[cfg(not(unix))]
    let _ = replaced;
    Ok((partial, file))
}

/// The listener waited `wait` for a packet, which it has not dispatched yet:
/// drop the upload it waited [`hrtf_upload::IDLE_TIMEOUT`] for in all. Told
/// of every wait, so other clients' traffic does not keep a dead upload
/// alive (short of a listener so loaded that it never waits at all).
pub(crate) fn hrtf_upload_waited(upload: &mut HrtfUpload<Peer>, wait: std::time::Duration) {
    log_expired_upload(upload.waited(wait));
}

/// A stream connection closed, and everything it sent has been dispatched
/// (its reader queues this behind the last packet it read): drop its upload.
pub(crate) fn hrtf_upload_peer_closed(upload: &mut HrtfUpload<Peer>, peer: &Peer) {
    log_expired_upload(upload.closed(peer));
}

fn log_expired_upload(expired: Option<hrtf_upload::Expired>) {
    if let Some(expired) = expired {
        let why = match expired.why {
            hrtf_upload::Expiry::Idle => "nothing received for too long",
            hrtf_upload::Expiry::OwnerGone => "its client disconnected",
        };
        log::warn!(
            "hrtf upload of {} dropped at {}/{} bytes: {why}",
            expired.name,
            expired.received,
            expired.total
        );
    }
}

/// Upload into one of the engine's stores (`runtime_control::file_upload`,
/// which says whose a transfer is and how it ends). The outcome of a
/// transfer is published to every client on `/state/file/upload`; a chunk
/// or an `end` that is not for the sender's own transfer is refused to it,
/// and changes nothing.
fn file_upload_begin(d: &mut Dispatch) -> ControlOutcome {
    let effects = d.store_upload.begin(
        d.src.clone(),
        d.msg,
        stores_config_dir(d.control).as_deref(),
    );
    d.apply(effects)
}

/// The directory the stores are under: next to this engine's config
/// (`RendererControl::stores`), which is also where its stages look a
/// selected name up. Never another engine's of the same process.
fn stores_config_dir(control: &RendererControl) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_STORES_DIR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return Some(dir);
    }
    control.stores().dir()
}

/// Where the listeners started by a test that holds the tests' serial lock
/// keep their stores, instead of the user's configuration.
#[cfg(test)]
pub(crate) static TEST_STORES_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn file_upload_chunk(d: &mut Dispatch) -> ControlOutcome {
    match d.store_upload.chunk(d.src, d.msg) {
        Ok(effects) => d.apply(effects),
        Err(refusal) => file_upload_refused(refusal),
    }
}

fn file_upload_end(d: &mut Dispatch) -> ControlOutcome {
    match d.store_upload.end(d.src, d.msg) {
        Ok(ended) => {
            if let Some(stored) = &ended.stored {
                // Names resolved as the stages resolve them now: against
                // this engine's stores where they are now.
                let dir = stores_config_dir(d.control);
                reload_replaced_file(d.control, dir.as_deref(), stored.store, &stored.file);
            }
            d.apply(ended.effects)
        }
        Err(refusal) => file_upload_refused(refusal),
    }
}

/// A file was stored under a name it may already have had: what reads it,
/// under that name, a path to it or a link of the store to it
/// ([`managed_files::opens`]), reads it again. The correction filters are
/// reloaded whole under a new generation; the binaural stage that reads it
/// sees its file generation move (`RendererControl::hrir_file_generation`,
/// `brir_file_generation`): each keys on that, not on the unchanged names.
/// The names are resolved here, off the audio thread, with no lock held;
/// the loads stay on the stages' workers.
///
/// [`managed_files::opens`]: renderer::managed_files::opens
fn reload_replaced_file(
    control: &RendererControl,
    config_dir: Option<&Path>,
    store: renderer::managed_files::Store,
    file: &Path,
) {
    use renderer::managed_files::{Store, opens};
    let reads = |name: &str| opens(config_dir, store, name, file);
    match store {
        Store::Filters => loop {
            let filters = control.live.read().output_filters.clone();
            let Some(reloaded) = filters.reloaded(reads) else {
                return;
            };
            let mut live = control.live.write();
            // Edited meanwhile: look again at what is live now.
            if live.output_filters.generation != filters.generation {
                continue;
            }
            live.output_filters = reloaded;
            log::info!(
                "correction filters reloaded: {} was replaced",
                file.display()
            );
            return;
        },
        Store::Hrtf => {
            // What reads the file, by stage, now or when it runs again: the
            // HRIR stage a `Sofa` source's, and the one its grid was last
            // built for (it keeps that until the source changes); the BRIR
            // stage a `Brir` source's, the one it last loaded (its status),
            // and the one a bare `brir` selector reopens (`last_brir_path`).
            // A stage that is not running keeps its key too: what it would
            // reload on coming back is checked as well.
            use renderer::binaural::HrirSource;
            let (sofa, brir) = {
                let live = control.live.read();
                let b = &live.binaural;
                let built = control.binaural_hrir_status();
                let mut sofa = Vec::new();
                let mut brir = vec![
                    b.last_brir_path.clone(),
                    control.binaural_brir_status().path.clone(),
                ];
                for source in [&b.hrir_source, &built.requested] {
                    match source {
                        HrirSource::Sofa(path) => sofa.push(path.to_string()),
                        HrirSource::Brir(path) => brir.push(path.to_string()),
                        _ => {}
                    }
                }
                (sofa, brir)
            };
            let bump = |names: &[String], generation: &std::sync::atomic::AtomicU64| {
                let read = names.iter().any(|name| reads(name));
                if read {
                    // Release: the stage that sees the move sees the new file.
                    generation.fetch_add(1, std::sync::atomic::Ordering::Release);
                }
                read
            };
            let hrir = bump(&sofa, &control.hrir_file_generation);
            let brir = bump(&brir, &control.brir_file_generation);
            if hrir || brir {
                log::info!("binaural set reloaded: {} was replaced", file.display());
            }
        }
        Store::Clips => {}
    }
}

fn file_upload_refused(refusal: file_upload::Refusal) -> ControlOutcome {
    match refusal {
        file_upload::Refusal::NoTransfer => ControlOutcome::invalid(UPLOAD_NONE),
        file_upload::Refusal::NotOwner => ControlOutcome::NotAllowed(UPLOAD_NOT_OWNER.into()),
        file_upload::Refusal::Malformed(reason) => ControlOutcome::invalid(reason),
    }
}

fn file_list(d: &mut Dispatch) -> ControlOutcome {
    let effects = file_upload::list(d.msg, stores_config_dir(d.control).as_deref());
    d.apply(effects)
}

impl Dispatch<'_> {
    fn apply(&self, effects: ControlEffects) -> ControlOutcome {
        apply_control_effects(
            effects,
            self.control,
            self.host,
            self.socket,
            self.clients,
            self.gaintable_cache,
        )
    }
}

/// The listener waited `wait` for a packet, which it has not dispatched yet:
/// drop the store upload it waited the idle time for in all, and say so.
pub(crate) fn store_upload_waited(
    upload: &mut FileUpload<Peer>,
    wait: std::time::Duration,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
) {
    publish_expired_upload(upload.waited(wait), socket, clients);
}

/// A stream connection closed, and everything it sent has been dispatched:
/// drop its store upload, and say so.
pub(crate) fn store_upload_peer_closed(
    upload: &mut FileUpload<Peer>,
    peer: &Peer,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
) {
    publish_expired_upload(upload.closed(peer), socket, clients);
}

/// An expired upload's effects are its outcome and a log line, nothing that
/// needs the renderer.
fn publish_expired_upload(
    effects: Option<ControlEffects>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
) {
    let Some(effects) = effects else { return };
    for update in effects.broadcasts {
        if let BroadcastValue::Args(args) = update.value {
            broadcast_args(socket, clients, &update.addr, args);
        }
    }
    if let Some(message) = effects.log_message {
        log::warn!("{message}");
    }
}

/// Named config profiles: switch / create / delete / rename
/// (docs/config-profiles.md). In the engine's table, so the profile
/// addresses never fall through to the host.
fn profile(d: &mut Dispatch) -> ControlOutcome {
    super::profiles::handle_profile_message(
        d.msg,
        d.control,
        d.host,
        d.socket,
        d.clients,
        d.gaintable_cache,
    );
    ControlOutcome::Handled
}

pub(crate) fn handle_control_message(
    msg: &OscMessage,
    src: &Peer,
    control: &Arc<RendererControl>,
    host: Option<&Arc<dyn HostControlHandler>>,
    realtime_seq: &mut RealtimeSeqState,
    hrtf_upload: &mut HrtfUpload<Peer>,
    store_upload: &mut FileUpload<Peer>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) -> ControlOutcome {
    let addr = msg.addr.as_str();

    // What the sender's role may not send (`runtime_control::remote_policy`):
    // a client on another machine never reaches the controls that touch
    // files by path or native code, and an unauthenticated one (the port
    // opened with `render.osc_bind`) none that save or reach the process
    // either — quit, yield and resume included (#680). Asked before any
    // handler.
    if let Some(reason) =
        runtime_control::remote_policy::refusal(msg, src.role(), control, host.map(|h| h.as_ref()))
    {
        return ControlOutcome::NotAllowed(reason);
    }

    let runtime_ctx = RuntimeControlContext::new(Arc::clone(control));

    // Pure live-state writes (declared live options, monitoring cadences,
    // generator/phantom params, placement): validated and applied by the core;
    // notified and persisted here.
    if let Some(effects) = runtime_control::live_control::apply_live_control(
        msg,
        &runtime_ctx,
        host.map(|h| h.as_ref()),
    ) {
        return apply_control_effects(effects, control, host, socket, clients, gaintable_cache);
    }

    if let Some(run) = command_table::find(ENGINE_COMMANDS, addr) {
        return run(&mut Dispatch {
            msg,
            src,
            control,
            host,
            realtime_seq,
            hrtf_upload,
            store_upload,
            socket,
            clients,
            gaintable_cache,
        });
    }

    if let Some(command) = parse_process_command(msg) {
        // Save, reload, restart, quit, yield and resume from another machine
        // were refused above (`remote_policy`); the log level is open.
        match command {
            RuntimeCommand::SaveConfig => save_live_config(control, host, socket, clients),
            RuntimeCommand::ReloadConfig => {
                log::info!("OSC reload_config requested");
                if sys::shutdown::is_restartable() {
                    sys::shutdown::request_restart_from_config();
                } else {
                    super::profiles::reload_config_in_place(
                        control,
                        host,
                        socket,
                        clients,
                        gaintable_cache,
                    );
                }
            }
            RuntimeCommand::Restart => {
                if sys::shutdown::is_restartable() {
                    log::info!("OSC restart requested (live state kept)");
                    sys::shutdown::request_restart_keeping_live();
                } else {
                    // An embedded host owns the pipeline's lifecycle: a new
                    // bridge takes effect when it restarts the renderer.
                    log::info!("OSC restart ignored (embedded host)");
                }
            }
            RuntimeCommand::Quit => {
                log::info!("OSC quit requested");
                sys::shutdown::request_shutdown();
            }
            RuntimeCommand::YieldPort => {
                if sys::shutdown::is_yieldable() {
                    // Instead of shutting down, allocate a dynamic resume port,
                    // tell the requester (mpv) about it, and enter standby: the
                    // render loop releases the RX port + audio output and idles
                    // until a `resume` arrives on that port (mpv exit).
                    match crate::osc::prepare_standby_resume_port(src.loopback_v4()) {
                        Some(resume_port) => {
                            // The port this engine's authenticated listener
                            // keeps relaying on, when it has one: the
                            // requester opens none of its own and forwards
                            // pairing requests to the resume port.
                            let mut args = vec![OscType::Int(resume_port as i32)];
                            if let Some(relay_port) = super::inbound::running_front_port() {
                                args.push(OscType::Int(relay_port as i32));
                            }
                            let reply = OscMessage {
                                addr: crate::osc::STANDBY_RESUME_REPLY.to_string(),
                                args,
                            };
                            if let Ok(bytes) =
                                rosc::encoder::encode(&rosc::OscPacket::Message(reply))
                            {
                                let _ = src.send(socket, &bytes);
                            }
                            log::info!(
                                "OSC yield_port: entering standby; resume port {resume_port}"
                            );
                            sys::shutdown::request_standby();
                        }
                        None => {
                            log::warn!(
                                "OSC yield_port: could not allocate a resume port; shutting down"
                            );
                            sys::shutdown::request_shutdown();
                        }
                    }
                } else {
                    log::info!("OSC yield_port ignored (instance not yieldable)");
                }
            }
            RuntimeCommand::Resume => {
                log::info!("OSC resume requested");
                sys::shutdown::request_resume();
            }
            RuntimeCommand::SetLogLevel(requested) => {
                live_log::set_runtime_level(requested);
                broadcast_string(
                    socket,
                    clients,
                    osc_contract::STATE_LOG_LEVEL,
                    live_log::current_runtime_level_name(),
                );
                log::info!(
                    "OSC: log_level → {}",
                    live_log::current_runtime_level_name()
                );
            }
        }
        return ControlOutcome::Handled;
    }

    if let Some(effects) = apply_simple_osc_control(msg, &runtime_ctx) {
        return apply_control_effects(effects, control, host, socket, clients, gaintable_cache);
    }

    // Core didn't handle it — delegate to the host (audio output/input).
    if let Some(effects) = host.and_then(|h| h.handle(addr, msg)) {
        return apply_control_effects(effects, control, host, socket, clients, gaintable_cache);
    }

    ControlOutcome::Unhandled
}

/// The one notification path for a control write that changed config-backed
/// live state: mark the config dirty, light every client's Save button
/// (`/state/config/saved = 0`), then publish the new value to every client the
/// way `notify` says (see [`Notify`]). Registry options, the core handlers'
/// `ControlEffects`, the host handler's, and the engine-side writes below all
/// land here, so no write can reach one client and leave the others stale.
fn notify_changed(
    control: &Arc<RendererControl>,
    host: Option<&Arc<dyn HostControlHandler>>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    notify: Notify,
) {
    control.mark_dirty();
    broadcast_int(socket, clients, osc_contract::STATE_CONFIG_SAVED, 0);
    publish_changed(control, host, socket, clients, notify);
}

/// Publish a changed live value to every client the way `notify` says. The
/// tail of [`notify_changed`], and the whole of the announcement for a change
/// no Save is for (view or transient state), which leaves the config clean.
fn publish_changed(
    control: &Arc<RendererControl>,
    host: Option<&Arc<dyn HostControlHandler>>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    notify: Notify,
) {
    match notify {
        Notify::Snapshot => broadcast_live_state(control, host, socket, clients),
        // Picked up by the OSC loop's live-state generation poll.
        Notify::CoalescedSnapshot => control.bump_live_state(),
        Notify::DirtyOnly => {}
    }
}

fn apply_control_effects(
    effects: ControlEffects,
    control: &Arc<RendererControl>,
    host: Option<&Arc<dyn HostControlHandler>>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) -> ControlOutcome {
    // Persist before notifying, so a client reacting to the notification by
    // reading the config finds the change already there.
    let persisted = runtime_control::persist::persist_ops(control, &effects.persist);
    // A view write the file has no running profile for waits for the Save:
    // it is unsaved like any other change until then.
    if effects.mark_dirty || !persisted {
        notify_changed(control, host, socket, clients, effects.notify);
    } else if effects.publish_only {
        publish_changed(control, host, socket, clients, effects.notify);
    }
    for update in effects.broadcasts {
        match update.value {
            BroadcastValue::Int(value) => broadcast_int(socket, clients, &update.addr, value),
            BroadcastValue::Float(value) => broadcast_float(socket, clients, &update.addr, value),
            BroadcastValue::Fff(a, b, c) => broadcast_fff(socket, clients, &update.addr, a, b, c),
            BroadcastValue::String(value) => {
                broadcast_string(socket, clients, &update.addr, &value)
            }
            BroadcastValue::Args(args) => broadcast_args(socket, clients, &update.addr, args),
            BroadcastValue::Blob(bytes) => broadcast_blob(socket, clients, &update.addr, &bytes),
        }
    }
    if let Some(message) = effects.log_message {
        log::info!("{message}");
    }
    if effects.grid_request {
        super::recompute::request_grid(control, socket, clients, gaintable_cache);
    }
    if effects.trigger_layout_recompute {
        // A change that affects the backend geometry (triangulation / decorator
        // metrics) bumps the geometry generation so the upcoming recompute rebuilds
        // the gain models. Evaluation-only changes (mode / grid resolution) leave it
        // untouched, letting the recompute reuse the existing models and rebuild
        // only the evaluation wrapper. Bump BEFORE triggering so the plan captures
        // the new generation.
        if !effects.evaluation_only {
            control.bump_geometry_generation();
        }
        trigger_layout_recompute(control, socket, clients, gaintable_cache);
    }
    match (effects.rejected, effects.not_applied) {
        (Some(reason), _) => ControlOutcome::Invalid(reason),
        (None, Some(reason)) => ControlOutcome::NotApplied(reason),
        (None, None) => ControlOutcome::Handled,
    }
}

/// Max bytes for an editable backend file carried in one OSC datagram. Scripts
/// are tiny, so a save/load stays a single all-or-nothing message (no chunk
/// reassembly), well under the UDP datagram limit.
const BACKEND_FILE_MAX_BYTES: usize = 60_000;

fn str_arg(msg: &OscMessage, index: usize) -> Option<String> {
    match msg.args.get(index) {
        Some(OscType::String(s)) => Some(s.clone()),
        _ => None,
    }
}

/// The directory holding the YAML config, used to root the managed file store.
fn backend_file_config_dir(control: &RendererControl) -> Option<PathBuf> {
    control
        .config_path()
        .and_then(|path| path.parent().map(|dir| dir.to_path_buf()))
}

/// Optional opaque request tag. Older clients omit it; malformed tags never
/// grow a reply unboundedly and are treated as absent.
fn backend_file_request_id(msg: &OscMessage, index: usize) -> Option<String> {
    str_arg(msg, index).filter(|id| !id.is_empty() && id.len() <= 64)
}
fn backend_file_reply(mut args: Vec<OscType>, request_id: Option<&str>) -> Vec<OscType> {
    if let Some(id) = request_id {
        args.push(OscType::String(id.to_owned()));
    }
    args
}

fn send_backend_file_error(
    socket: &UdpSocket,
    src: &Peer,
    backend_id: &str,
    key: &str,
    request_id: Option<&str>,
    message: impl Into<String>,
) {
    let message = message.into();
    log::warn!("backend file {backend_id}.{key}: {message}");
    send_message_to_client(
        socket,
        src,
        osc_contract::STATE_BACKEND_FILE_ERROR,
        backend_file_reply(
            vec![
                OscType::String(backend_id.to_string()),
                OscType::String(key.to_string()),
                OscType::String(message),
            ],
            request_id,
        ),
    );
}

/// `get [backend_id, key, name?]` → read a file's content on the renderer and
/// reply STATE_BACKEND_FILE_CONTENT to the requester. With an explicit `name` the
/// editor previews any managed-store file; without it, the param's current handle
/// is read. An absolute handle is only honoured for a loopback caller (see
/// [`backend_files::resolve`]).
fn handle_backend_file_get(
    msg: &OscMessage,
    src: &Peer,
    control: &Arc<RendererControl>,
    socket: &UdpSocket,
) {
    let (Some(backend_id), Some(key)) = (str_arg(msg, 0), str_arg(msg, 1)) else {
        return;
    };
    let request_id = backend_file_request_id(msg, 3);
    let request_id = request_id.as_deref();
    let handle = match str_arg(msg, 2) {
        Some(name) if !name.trim().is_empty() => name,
        _ => control
            .with_plugin_params(|params| {
                params
                    .get(renderer::plugin::PluginKind::Backend, &backend_id, &key)
                    .and_then(|value| value.as_str().map(str::to_string))
            })
            .unwrap_or_default(),
    };
    let config_dir = backend_file_config_dir(control);
    let allow_absolute = src.role() == Role::Local;
    let Some(path) =
        backend_files::resolve(config_dir.as_deref(), &backend_id, &handle, allow_absolute)
    else {
        send_backend_file_error(
            socket,
            src,
            &backend_id,
            &key,
            request_id,
            "no file selected",
        );
        return;
    };
    // A regular file no larger than the store takes (a local client may name
    // any path, `/dev/zero` included).
    match renderer::bounded_read::read_to_string(&path, BACKEND_FILE_MAX_BYTES as u64) {
        Ok(content) => send_message_to_client(
            socket,
            src,
            osc_contract::STATE_BACKEND_FILE_CONTENT,
            backend_file_reply(
                vec![
                    OscType::String(backend_id),
                    OscType::String(key),
                    OscType::String(handle),
                    OscType::String(content),
                ],
                request_id,
            ),
        ),
        Err(e) => send_backend_file_error(
            socket,
            src,
            &backend_id,
            &key,
            request_id,
            format!("read failed: {e}"),
        ),
    }
}

/// `list [backend_id]` → reply STATE_BACKEND_FILE_LIST with the managed store's
/// file names as a JSON array, so the editor can offer them when the renderer is
/// remote (no native Browse).
fn handle_backend_file_list(
    msg: &OscMessage,
    src: &Peer,
    control: &Arc<RendererControl>,
    socket: &UdpSocket,
) {
    let Some(backend_id) = str_arg(msg, 0) else {
        return;
    };
    let config_dir = backend_file_config_dir(control);
    let names = backend_files::list(config_dir.as_deref(), &backend_id);
    let json = serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_string());
    send_message_to_client(
        socket,
        src,
        osc_contract::STATE_BACKEND_FILE_LIST,
        vec![OscType::String(backend_id), OscType::String(json)],
    );
}

/// `put [backend_id, key, name, content]` → write the content into the managed
/// store (or, for a loopback caller, an absolute path), persist the handle, and
/// rebuild the backend. Replies STATE_BACKEND_FILE_CONTENT as a save ack; build
/// errors surface through the usual recompute-error banner.
fn handle_backend_file_put(
    msg: &OscMessage,
    src: &Peer,
    control: &Arc<RendererControl>,
    host: Option<&Arc<dyn HostControlHandler>>,
    socket: &Arc<UdpSocket>,
    clients: &Arc<OscClientRegistry>,
    gaintable_cache: &Arc<GaintableCache>,
) {
    let (Some(backend_id), Some(key), Some(name)) =
        (str_arg(msg, 0), str_arg(msg, 1), str_arg(msg, 2))
    else {
        return;
    };
    let request_id = backend_file_request_id(msg, 4);
    let request_id = request_id.as_deref();
    let content = str_arg(msg, 3).unwrap_or_default();
    if content.len() > BACKEND_FILE_MAX_BYTES {
        send_backend_file_error(
            socket,
            src,
            &backend_id,
            &key,
            request_id,
            format!(
                "file too large ({} bytes, max {BACKEND_FILE_MAX_BYTES})",
                content.len()
            ),
        );
        return;
    }
    let config_dir = backend_file_config_dir(control);
    let allow_absolute = src.role() == Role::Local;
    let Some(path) =
        backend_files::resolve(config_dir.as_deref(), &backend_id, &name, allow_absolute)
    else {
        send_backend_file_error(
            socket,
            src,
            &backend_id,
            &key,
            request_id,
            "invalid file name",
        );
        return;
    };
    // The handle we persist must resolve back to `path` at build time (which
    // always allows absolute paths): keep an allowed absolute name as-is,
    // otherwise the safe store basename.
    let stored_handle = if allow_absolute && Path::new(name.trim()).is_absolute() {
        name.trim().to_string()
    } else {
        match backend_files::sanitize_name(&name) {
            Some(basename) => basename,
            None => {
                send_backend_file_error(
                    socket,
                    src,
                    &backend_id,
                    &key,
                    request_id,
                    "invalid file name",
                );
                return;
            }
        }
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            send_backend_file_error(
                socket,
                src,
                &backend_id,
                &key,
                request_id,
                format!("cannot create store dir: {e}"),
            );
            return;
        }
    }
    if let Err(e) = std::fs::write(&path, content.as_bytes()) {
        send_backend_file_error(
            socket,
            src,
            &backend_id,
            &key,
            request_id,
            format!("write failed: {e}"),
        );
        return;
    }
    control.set_backend_param(&backend_id, &key, ParamValue::Text(stored_handle.clone()));
    // Ack the save back to the editor.
    send_message_to_client(
        socket,
        src,
        osc_contract::STATE_BACKEND_FILE_CONTENT,
        backend_file_reply(
            vec![
                OscType::String(backend_id.clone()),
                OscType::String(key.clone()),
                OscType::String(stored_handle),
                OscType::String(content),
            ],
            request_id,
        ),
    );
    // Republish state and rebuild the backend with the new content; a bad script
    // surfaces via the recompute-error path like any other build failure.
    apply_control_effects(
        ControlEffects {
            mark_dirty: true,
            trigger_layout_recompute: true,
            log_message: Some(format!("OSC: backend file {backend_id}.{key} saved")),
            ..Default::default()
        },
        control,
        host,
        socket,
        clients,
        gaintable_cache,
    );
}

/// Reply to a gain-table subscribe: push the full chunked table if the client's
/// cached `have_version` is stale (or absent), ack `uptodate` if it already has
/// the current version, or `unavailable` if the active backend has no table.
fn push_gaintable_subscribe(
    socket: &UdpSocket,
    clients: &OscClientRegistry,
    gaintable_cache: &GaintableCache,
    ctx: &RuntimeControlContext,
    client: &Peer,
    speaker: i64,
    have_version: Option<u32>,
) {
    match gaintable_cache.bytes_for_target(ctx, speaker) {
        Some((version, bytes)) => {
            if have_version == Some(version) {
                send_update_to_client(
                    socket,
                    client,
                    &BroadcastUpdate {
                        addr: osc_contract::STATE_DEBUG_SPEAKER_GAINTABLE_UPTODATE.to_string(),
                        value: BroadcastValue::Int(version as i32),
                    },
                );
            } else {
                for update in
                    gaintable_chunk_broadcasts(&bytes, None, client.gaintable_chunk_bytes())
                {
                    send_update_to_client(socket, client, &update);
                }
                clients.set_gaintable_version(client, speaker, version);
            }
        }
        None => send_update_to_client(
            socket,
            client,
            &BroadcastUpdate {
                addr: osc_contract::STATE_DEBUG_SPEAKER_GAINTABLE_UNAVAILABLE.to_string(),
                value: BroadcastValue::String(
                    "{\"reason\":\"no precomputed gain table for the active backend\"}".to_string(),
                ),
            },
        ),
    }
}

/// mpv overlay configuration. The overlay itself is generated in-process by
/// the `overlay` module and pulled over FFI; Studio only configures it here
/// (it no longer transports overlay frames). These are view state
/// (docs/persistence-policy.md): the enabled, labels and trails switches
/// are written to `overlay-prefs.conf` as they change, the rest is
/// transient, and none of them ever marks the config dirty.
fn overlay_enabled(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let enabled = match parse_bool_arg(msg.args.first()) {
        Some(v) => v,
        None => return ControlOutcome::invalid("expected a boolean"),
    };
    crate::overlay::set_enabled(enabled);
    ControlOutcome::Handled
}

fn overlay_labels(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let enabled = match parse_bool_arg(msg.args.first()) {
        Some(v) => v,
        None => return ControlOutcome::invalid("expected a boolean"),
    };
    crate::overlay::set_labels_enabled(enabled);
    ControlOutcome::Handled
}

fn overlay_objects(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let visible = match parse_bool_arg(msg.args.first()) {
        Some(v) => v,
        None => return ControlOutcome::invalid("expected a boolean"),
    };
    crate::overlay::set_objects_visible(visible);
    ControlOutcome::Handled
}

fn overlay_heatmap_enabled(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let enabled = match parse_bool_arg(msg.args.first()) {
        Some(v) => v,
        None => return ControlOutcome::invalid("expected a boolean"),
    };
    crate::overlay::set_heatmap_enabled(enabled);
    ControlOutcome::Handled
}

fn overlay_heatmap_custom_stops(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    // Flat [pos, r, g, b, …] floats → grouped stops for the custom gradient.
    let flat: Vec<f32> = msg
        .args
        .iter()
        .filter_map(|a| match a {
            OscType::Float(f) => Some(*f),
            OscType::Int(i) => Some(*i as f32),
            _ => None,
        })
        .collect();
    let stops: Vec<[f32; 4]> = flat
        .chunks_exact(4)
        .map(|c| [c[0], c[1], c[2], c[3]])
        .collect();
    crate::overlay::set_heatmap_custom_stops(stops);
    ControlOutcome::Handled
}

fn overlay_heatmap_bands(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let count = match parse_positive_u32_arg(msg.args.first()) {
        Some(v) => v as usize,
        None => return ControlOutcome::invalid("expected a positive integer"),
    };
    crate::overlay::set_heatmap_bands(count);
    ControlOutcome::Handled
}

fn overlay_heatmap_colormap(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let idx = match parse_nonnegative_u32_arg(msg.args.first()) {
        Some(v) => v as usize,
        None => return ControlOutcome::invalid("expected a non-negative integer"),
    };
    crate::overlay::set_heatmap_colormap(idx);
    ControlOutcome::Handled
}

fn overlay_trails(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    // Args mirror Studio's former wire fields: enabled, ttl_ms, mode, teleport.
    let enabled = match parse_bool_arg(msg.args.first()) {
        Some(v) => v,
        None => return ControlOutcome::invalid("expected a boolean"),
    };
    let ttl_ms = parse_nonnegative_u32_arg(msg.args.get(1)).unwrap_or(7000);
    let diffuse = matches!(
        msg.args.get(2),
        Some(OscType::String(s)) if s.eq_ignore_ascii_case("diffuse")
    );
    let teleport = parse_f32_arg(msg.args.get(3)).unwrap_or(0.0) as f64;
    crate::overlay::set_trail_config(enabled, ttl_ms, diffuse, teleport);
    ControlOutcome::Handled
}

fn overlay_tag(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    // [id, tag]: tag "A"/"B" sets an override colour, anything else clears it.
    let Some(id) = msg.args.first().and_then(|a| match a {
        OscType::Int(v) if *v >= 0 => Some(*v as u32),
        OscType::Float(v) if *v >= 0.0 => Some(*v as u32),
        OscType::String(s) => s.parse::<u32>().ok(),
        _ => None,
    }) else {
        return ControlOutcome::invalid("expected an object id");
    };
    let tag = match msg.args.get(1) {
        Some(OscType::String(s)) => s
            .chars()
            .next()
            .filter(|c| matches!(c, 'A' | 'a' | 'B' | 'b')),
        _ => None,
    };
    crate::overlay::set_tag(id, tag);
    ControlOutcome::Handled
}

/// Speaker gain-table pub/sub. A client subscribes for one speaker (the heatmap
/// shows one), carrying the version it has cached; the renderer pushes that
/// speaker's per-band field only if the version differs, and keeps pushing on
/// every topology rebuild while subscribed (see `recompute.rs`). Args:
/// [Int have_version, Int speaker_index].
fn debug_speaker_gaintable_subscribe(d: &mut Dispatch) -> ControlOutcome {
    let runtime_ctx = RuntimeControlContext::new(Arc::clone(d.control));
    let msg = d.msg;
    let src = d.src;
    let socket = d.socket;
    let clients = d.clients;
    let gaintable_cache = d.gaintable_cache;
    let have_version = parse_nonnegative_u32_arg(msg.args.first());
    // A negative index selects an all-speaker derived field, not an error:
    // the global heatmaps subscribe through the same path as a per-speaker
    // one. Known sentinels pass through; an unknown negative falls back to
    // the energy field so an older client never gets a field it can't read.
    let speaker = match msg.args.get(1) {
        Some(OscType::Int(i)) if *i >= 0 => *i as i64,
        Some(OscType::Int(i))
            if matches!(
                *i as i64,
                renderer::band_gaintable::GAIN_DISCONTINUITY_INDEX
                    | renderer::band_gaintable::CENTROID_JUMP_INDEX
            ) =>
        {
            *i as i64
        }
        Some(OscType::Int(_)) => renderer::band_gaintable::GLOBAL_ENERGY_INDEX,
        _ => 0,
    };
    let client = &resolve_register_addr(src, &[]);
    // Ensure the client exists in the registry (refreshes liveness) so the
    // subscribe flag sticks and the 5 s heartbeat keeps it alive. A client
    // the full registry does not take is not served a table either.
    if clients.register(client).is_none() {
        return ControlOutcome::NotAllowed(format!(
            "{} clients already: not served",
            super::client_registry::MAX_CLIENTS
        ));
    }
    clients.set_gaintable(client, true);
    // Additive: a client showing several heatmaps subscribes once per
    // target, and each must keep receiving pushes.
    clients.add_gaintable_target(client, speaker);
    push_gaintable_subscribe(
        socket,
        clients,
        gaintable_cache,
        &runtime_ctx,
        client,
        speaker,
        have_version,
    );
    ControlOutcome::Handled
}

fn debug_speaker_gaintable_unsubscribe(d: &mut Dispatch) -> ControlOutcome {
    let src = d.src;
    let clients = d.clients;
    let client = &resolve_register_addr(src, &[]);
    clients.set_gaintable(client, false);
    // Drop the targets too: the next subscribe declares what it wants, and
    // keeping them would push fields nobody is displaying any more.
    clients.clear_gaintable_targets(client);
    ControlOutcome::Handled
}

fn debug_speaker_gaintable_nack(d: &mut Dispatch) -> ControlOutcome {
    let runtime_ctx = RuntimeControlContext::new(Arc::clone(d.control));
    let msg = d.msg;
    let src = d.src;
    let socket = d.socket;
    let clients = d.clients;
    let gaintable_cache = d.gaintable_cache;
    // Args: Int version, Int missing_index… — resend just the lost chunks for
    // the client's subscribed speaker.
    let mut ints = msg.args.iter().filter_map(|a| match a {
        OscType::Int(i) if *i >= 0 => Some(*i as u32),
        _ => None,
    });
    if let Some(version) = ints.next() {
        let missing: Vec<u32> = ints.collect();
        if !missing.is_empty() {
            let client = &resolve_register_addr(src, &[]);
            // Resolve the target from the version the client is missing
            // chunks for, so a NACK is answered with the right field even
            // when several transfers are in flight.
            let target = clients
                .gaintable_target_for_version(client, version)
                .unwrap_or(0);
            if let Some((_v, bytes)) = gaintable_cache.bytes_for_target(&runtime_ctx, target) {
                for update in gaintable_chunk_broadcasts(
                    &bytes,
                    Some((version, missing)),
                    client.gaintable_chunk_bytes(),
                ) {
                    send_update_to_client(socket, client, &update);
                }
            }
        }
    }
    ControlOutcome::Handled
}

fn metering(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let src = d.src;
    let socket = d.socket;
    let clients = d.clients;
    let enabled = match parse_bool_arg(msg.args.first()) {
        Some(v) => v,
        None => return ControlOutcome::invalid("expected a boolean"),
    };
    let client = &resolve_register_addr(src, &[]);
    if clients.set_metering(client, enabled) {
        send_metering_state(socket, client, enabled);
    }
    ControlOutcome::Handled
}

fn diag_enabled(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let src = d.src;
    let socket = d.socket;
    let clients = d.clients;
    let enabled = match parse_bool_arg(msg.args.first()) {
        Some(v) => v,
        None => return ControlOutcome::invalid("expected a boolean"),
    };
    let client = &resolve_register_addr(src, &[]);
    if clients.set_diag(client, enabled) {
        send_diag_state(socket, client, enabled);
    }
    ControlOutcome::Handled
}

fn input_refresh(d: &mut Dispatch) -> ControlOutcome {
    let control = d.control;
    let host = d.host;
    let socket = d.socket;
    let clients = d.clients;
    broadcast_live_state(control, host, socket, clients);
    log::info!("OSC: input state refresh requested");
    ControlOutcome::Handled
}

fn realtime_master_gain(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let control = d.control;
    let host = d.host;
    let realtime_seq = &mut *d.realtime_seq;
    let socket = d.socket;
    let clients = d.clients;
    let Some(value) = msg.args.first().and_then(|arg| match arg {
        OscType::Float(v) => Some(*v),
        OscType::Int(v) => Some(*v as f32),
        _ => None,
    }) else {
        return ControlOutcome::invalid("expected a gain");
    };
    let Some(seq) = msg.args.get(1).and_then(|arg| match arg {
        OscType::Int(v) => Some(*v),
        _ => None,
    }) else {
        return ControlOutcome::invalid("expected a sequence number");
    };
    if realtime_seq.master_gain.is_some_and(|last| seq < last) {
        return ControlOutcome::Handled;
    }
    // Same setter as `/control/gain`: one validation, one field.
    let Some(value) = runtime_control::osc::set_master_gain(control, value) else {
        return ControlOutcome::invalid(format!(
            "the gain must be finite, non-negative and at most {}",
            runtime_control::osc::MAX_LINEAR_GAIN
        ));
    };
    realtime_seq.master_gain = Some(seq);
    // The realtime echo below is for the sender's own sequencing; the
    // other clients read the gain from the live-state bundle, coalesced
    // because a gain slider drag is a burst of writes.
    notify_changed(control, host, socket, clients, Notify::CoalescedSnapshot);
    if let Ok(bytes) = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
        addr: osc_contract::STATE_REALTIME_MASTER_GAIN.to_string(),
        args: vec![OscType::Float(value), OscType::Int(seq)],
    })) {
        super::transport::send_raw(socket, clients, &bytes);
    }
    ControlOutcome::Handled
}

/// Speaker indices a realtime gain may name: far past any layout (the engine
/// is tested to 128 speakers), a bound on the per-speaker entries a client
/// can make.
const MAX_SPEAKER_INDEX: usize = 4096;

fn realtime_speaker_gain(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let control = d.control;
    let host = d.host;
    let realtime_seq = &mut *d.realtime_seq;
    let socket = d.socket;
    let clients = d.clients;
    let Some(idx) = msg.args.first().and_then(|arg| match arg {
        OscType::Int(v) if *v >= 0 => Some(*v as usize),
        OscType::Float(v) if *v >= 0.0 => Some(*v as usize),
        _ => None,
    }) else {
        return ControlOutcome::invalid("expected a speaker index");
    };
    let Some(value) = msg.args.get(1).and_then(|arg| match arg {
        OscType::Float(v) => Some(*v),
        OscType::Int(v) => Some(*v as f32),
        _ => None,
    }) else {
        return ControlOutcome::invalid("expected a gain");
    };
    let Some(seq) = msg.args.get(2).and_then(|arg| match arg {
        OscType::Int(v) => Some(*v),
        _ => None,
    }) else {
        return ControlOutcome::invalid("expected a sequence number");
    };
    if realtime_seq
        .speaker_gain
        .get(&idx)
        .copied()
        .is_some_and(|last| seq < last)
    {
        return ControlOutcome::Handled;
    }
    if !value.is_finite() || !(0.0..=runtime_control::osc::MAX_LINEAR_GAIN).contains(&value) {
        log::warn!("OSC speaker gain: rejected value {value}");
        return ControlOutcome::invalid(format!(
            "the gain must be finite, non-negative and at most {}",
            runtime_control::osc::MAX_LINEAR_GAIN
        ));
    }
    // Each index makes an entry: one past the layout (a stale slider after
    // the layout shrank) is refused, and neither its gain nor its sequence
    // number is stored.
    let (speakers, seed) = control.with_editable_layout(|layout| {
        (
            layout.speakers.len(),
            layout
                .speakers
                .get(idx)
                .map(renderer::live_params::speaker_live_seed),
        )
    });
    if idx >= speakers.min(MAX_SPEAKER_INDEX) {
        return ControlOutcome::invalid(format!(
            "speaker index {idx} out of range ({speakers} speakers)"
        ));
    }
    realtime_seq.speaker_gain.insert(idx, seq);
    let trimmed = {
        // Compared with the gain the snapshot shows for the speaker and a
        // Save writes: its live one, else its layout's (a speaker without a
        // live entry of its own).
        let mut live = control.live.write();
        let params = live
            .speakers
            .entry(idx)
            .or_insert_with(|| seed.unwrap_or_default());
        let trimmed = params.gain != value;
        params.gain = value;
        trimmed
    };
    // A trim of a speaker of a stand-in layout makes it the user's own.
    if trimmed {
        control.adopt_layout_in_use();
    }
    control.mark_speaker_params_dirty();
    notify_changed(control, host, socket, clients, Notify::CoalescedSnapshot);
    if let Ok(bytes) = rosc::encoder::encode(&rosc::OscPacket::Message(rosc::OscMessage {
        addr: osc_contract::STATE_REALTIME_SPEAKER_GAIN.to_string(),
        args: vec![
            OscType::Int(idx as i32),
            OscType::Float(value),
            OscType::Int(seq),
        ],
    })) {
        super::transport::send_raw(socket, clients, &bytes);
    }
    ControlOutcome::Handled
}

fn render_bridge_path(d: &mut Dispatch) -> ControlOutcome {
    let value = match d.msg.args.first() {
        Some(OscType::String(s)) => s.trim(),
        _ => return ControlOutcome::invalid("expected a string"),
    };
    let next = if value.is_empty() {
        Vec::new()
    } else {
        vec![std::path::PathBuf::from(value)]
    };
    set_requested_bridges(d, next)
}

fn render_bridge_paths(d: &mut Dispatch) -> ControlOutcome {
    let mut next = Vec::with_capacity(d.msg.args.len());
    for arg in &d.msg.args {
        match arg {
            OscType::String(s) if !s.trim().is_empty() => {
                next.push(std::path::PathBuf::from(s.trim()));
            }
            OscType::String(_) => {}
            _ => return ControlOutcome::invalid("expected one string per bridge path"),
        }
    }
    set_requested_bridges(d, next)
}

/// Record the bridges asked for: unsaved state, applied at the next restart
/// or config reload.
fn set_requested_bridges(d: &mut Dispatch, next: Vec<std::path::PathBuf>) -> ControlOutcome {
    let control = d.control;
    if control.bridge_paths() != next {
        control.set_bridge_paths(next.clone());
        notify_changed(control, d.host, d.socket, d.clients, Notify::DirtyOnly);
        let first = next
            .first()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        broadcast_string(
            d.socket,
            d.clients,
            osc_contract::STATE_RENDER_BRIDGE_PATH,
            &first,
        );
        broadcast_string(
            d.socket,
            d.clients,
            osc_contract::STATE_RENDER_BRIDGES,
            &runtime_control::snapshot::bridges_state_json(control),
        );
        log::info!(
            "OSC: render.bridge_path(s) → {}",
            if next.is_empty() {
                "<auto>".to_string()
            } else {
                next.iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
    }
    ControlOutcome::Handled
}

fn render_input_pipe(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let control = d.control;
    let host = d.host;
    let socket = d.socket;
    let clients = d.clients;
    let value = match msg.args.first() {
        Some(OscType::String(s)) => s.trim(),
        _ => return ControlOutcome::invalid("expected a string"),
    };
    let next = if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    };
    if control.input_path() != next {
        control.set_input_path(next.clone());
        notify_changed(control, host, socket, clients, Notify::DirtyOnly);
        broadcast_string(
            socket,
            clients,
            osc_contract::STATE_INPUT_PIPE,
            &next.clone().unwrap_or_default(),
        );
        log::info!(
            "OSC: render.input_pipe → {}",
            next.as_deref().unwrap_or("<default>")
        );
    }
    ControlOutcome::Handled
}

/// Editable backend files (e.g. the scriptable backend's `.lua`). The content
/// is owned by the renderer, so the editor reads/writes it here over OSC; these
/// reply point-to-point to the requester (`src`) rather than broadcasting.
fn backend_file_get(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let src = d.src;
    let control = d.control;
    let socket = d.socket;
    handle_backend_file_get(msg, src, control, socket);
    ControlOutcome::Handled
}

fn backend_file_list(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let src = d.src;
    let control = d.control;
    let socket = d.socket;
    handle_backend_file_list(msg, src, control, socket);
    ControlOutcome::Handled
}

fn backend_file_put(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let src = d.src;
    let control = d.control;
    let host = d.host;
    let socket = d.socket;
    let clients = d.clients;
    let gaintable_cache = d.gaintable_cache;
    handle_backend_file_put(msg, src, control, host, socket, clients, gaintable_cache);
    ControlOutcome::Handled
}

fn layout_export(d: &mut Dispatch) -> ControlOutcome {
    let msg = d.msg;
    let control = d.control;
    let requested_name = match msg.args.first() {
        Some(OscType::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        _ => None,
    };
    export_current_layout(control, requested_name);
    ControlOutcome::Handled
}

#[cfg(test)]
mod backend_file_request_tests;
#[cfg(test)]
mod command_table_tests;
#[cfg(test)]
mod hrtf_upload_tests;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod notify_tests;
