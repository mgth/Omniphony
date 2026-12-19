//! The upload controls as the listener dispatches them: one slot kept across
//! messages, the sender taken from the packet, every refusal an outcome its
//! sender is told. The transfer itself is tested in `hrtf_upload`, the
//! listener's part (the waits, the close of a connection, a bundle) in
//! `stream_tests`.

use super::*;
use crate::osc::peer::StreamPeer;
use renderer::test_support::fixture_control;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};

/// An engine host, as the one embedded in mpv: it counts what the engine
/// passes on to it.
#[derive(Default)]
struct CountingHost {
    handled: AtomicUsize,
}

impl HostControlHandler for CountingHost {
    fn handle(&self, _: &str, _: &OscMessage) -> Option<ControlEffects> {
        self.handled.fetch_add(1, Ordering::Relaxed);
        None
    }
    fn extend_snapshot(&self) -> Vec<rosc::OscPacket> {
        Vec::new()
    }
    fn amend_saved_config(&self, _: &mut renderer::config::RenderConfig) {}
}

struct Engine {
    control: Arc<RendererControl>,
    upload: HrtfUpload<Peer>,
    store_upload: FileUpload<Peer>,
    socket: Arc<UdpSocket>,
    host: Option<Arc<dyn HostControlHandler>>,
}

impl Engine {
    fn new() -> Self {
        Self {
            control: fixture_control(),
            upload: HrtfUpload::default(),
            store_upload: FileUpload::default(),
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            host: None,
        }
    }

    fn send(&mut self, from: &Peer, addr: &str, args: Vec<OscType>) -> ControlOutcome {
        handle_control_message(
            &OscMessage {
                addr: addr.to_string(),
                args,
            },
            from,
            &self.control,
            self.host.as_ref(),
            &mut RealtimeSeqState::default(),
            &mut self.upload,
            &mut self.store_upload,
            &self.socket,
            &Arc::new(OscClientRegistry::new(std::time::Duration::from_secs(60))),
            &Arc::new(GaintableCache::new()),
        )
    }

    fn begin(&mut self, from: &Peer, name: &str, total: i32) -> ControlOutcome {
        self.send(
            from,
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN,
            vec![OscType::String(name.into()), OscType::Int(total)],
        )
    }

    fn chunk(&mut self, from: &Peer, seq: i32, data: &[u8]) -> ControlOutcome {
        self.send(
            from,
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK,
            vec![OscType::Int(seq), OscType::Blob(data.to_vec())],
        )
    }

    fn end(&mut self, from: &Peer, chunks: i32) -> ControlOutcome {
        self.send(
            from,
            osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END,
            vec![OscType::Int(chunks)],
        )
    }

    /// Nothing was selected and no Save is owed.
    fn assert_nothing_activated(&self, before: &renderer::binaural::HrirSource) {
        assert_eq!(&self.control.live.read().binaural.hrir_source, before);
        assert!(!self.control.config_dirty.load(Ordering::Relaxed));
    }
}

use ControlOutcome::Handled;

fn not_allowed(outcome: &ControlOutcome) -> bool {
    matches!(outcome, ControlOutcome::NotAllowed(_))
}

fn invalid(outcome: &ControlOutcome) -> bool {
    matches!(outcome, ControlOutcome::Invalid(_))
}

fn datagram(port: u16) -> Peer {
    Peer::Udp(([127, 0, 0, 1], port).into())
}

fn stream() -> (Peer, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, address) = listener.accept().unwrap();
    (Peer::Tcp(StreamPeer::new(server, address)), client)
}

/// The transfer belongs to the peer that began it. Whoever else sends a
/// chunk or an `end` — a datagram client on another port of the same
/// machine, one on another machine, a stream connection — is told it is
/// not allowed, and the transfer is as it was. Nothing is selected on
/// the way.
#[test]
fn another_clients_chunks_and_ends_are_refused_and_change_nothing() {
    let mut engine = Engine::new();
    let before = engine.control.live.read().binaural.hrir_source.clone();
    let owner = datagram(40001);
    let (connection, _client) = stream();
    let others = [
        datagram(40002),
        Peer::Udp(([192, 0, 2, 7], 40001).into()),
        connection,
    ];

    assert_eq!(engine.begin(&owner, "set.sofa", 8), Handled);
    assert_eq!(engine.chunk(&owner, 0, b"0123"), Handled);
    for other in &others {
        // The chunk the transfer expects next, one it does not, the
        // `end` that gives up, one that matches nothing, and the one
        // that would complete it once whole.
        assert!(not_allowed(&engine.chunk(other, 1, b"XXXX")), "{other}");
        assert!(not_allowed(&engine.chunk(other, 9, b"XXXX")), "{other}");
        assert!(not_allowed(&engine.end(other, -1)), "{other}");
        assert!(not_allowed(&engine.end(other, 7)), "{other}");
        assert!(not_allowed(&engine.end(other, 2)), "{other}");
        assert_eq!(engine.upload.received_bytes(), 4, "{other}");
    }
    assert_eq!(engine.chunk(&owner, 1, b"4567"), Handled);
    for other in &others {
        assert!(not_allowed(&engine.end(other, 2)), "{other}");
    }
    assert_eq!(
        engine.upload.received_bytes(),
        8,
        "whole, and still the owner's"
    );
    engine.assert_nothing_activated(&before);

    // A negative count never matches: how a sender gives its transfer
    // up, even one whose every byte arrived. Not a refusal.
    assert_eq!(engine.end(&owner, -1), Handled);
    assert!(!engine.upload.is_open());
    engine.assert_nothing_activated(&before);

    // What follows a dropped transfer finds nothing to act on, and says
    // so; giving up again is done already.
    assert!(invalid(&engine.chunk(&owner, 2, b"89ab")));
    assert!(invalid(&engine.end(&owner, 2)));
    assert_eq!(engine.end(&owner, -1), Handled);
    assert_eq!(engine.end(&others[0], -1), Handled);
    assert!(!engine.upload.is_open());
    engine.assert_nothing_activated(&before);
}

/// Another client's `begin` takes the slot (the newer upload wins), and
/// the former owner is from then on anyone else; the same client
/// beginning again replaces its own.
#[test]
fn a_newer_begin_takes_the_slot_whoever_sends_it() {
    let mut engine = Engine::new();
    let before = engine.control.live.read().binaural.hrir_source.clone();
    let (first, second) = (datagram(40011), datagram(40012));

    assert_eq!(engine.begin(&first, "first.sofa", 8), Handled);
    assert_eq!(engine.chunk(&first, 0, b"0123"), Handled);
    assert_eq!(engine.begin(&second, "second.sofa", 12), Handled);
    assert_eq!(engine.upload.received_bytes(), 0);
    assert_eq!(engine.chunk(&second, 0, b"abcd"), Handled);

    // The rest of the first one, and its giving up.
    assert!(not_allowed(&engine.chunk(&first, 1, b"4567")));
    assert!(not_allowed(&engine.end(&first, 2)));
    assert!(not_allowed(&engine.end(&first, -1)));
    assert_eq!(engine.upload.received_bytes(), 4, "the second one's bytes");

    // The same client again: its own transfer is replaced.
    assert_eq!(engine.begin(&second, "third.sofa", 8), Handled);
    assert_eq!(engine.upload.received_bytes(), 0);
    assert_eq!(engine.chunk(&second, 0, b"efgh"), Handled);
    assert_eq!(engine.upload.received_bytes(), 4);
    engine.assert_nothing_activated(&before);
}

/// A stream connection's transfer is the connection's: not its client's
/// datagram socket's, not another connection's from the same address,
/// and the other way round.
#[test]
fn a_transfer_stays_on_the_link_it_was_begun_on() {
    let mut engine = Engine::new();
    let (connection, _client) = stream();
    let (reconnected, _client_again) = stream();
    let datagrams = datagram(40021);

    assert_eq!(engine.begin(&connection, "set.sofa", 8), Handled);
    assert_eq!(engine.chunk(&connection, 0, b"0123"), Handled);
    for other in [&reconnected, &datagrams] {
        assert!(not_allowed(&engine.chunk(other, 1, b"4567")), "{other}");
        assert!(not_allowed(&engine.end(other, -1)), "{other}");
    }
    assert_eq!(engine.upload.received_bytes(), 4);

    assert_eq!(engine.begin(&datagrams, "set.sofa", 8), Handled);
    assert_eq!(engine.chunk(&datagrams, 0, b"0123"), Handled);
    assert!(not_allowed(&engine.chunk(&connection, 1, b"4567")));
    assert!(not_allowed(&engine.end(&connection, -1)));
    assert_eq!(engine.upload.received_bytes(), 4);
}

/// Refused arguments are answered, open nothing and leave an open
/// transfer usable; the owner's bad chunk or `end` drops its transfer
/// and says so.
#[test]
fn refused_upload_controls_are_answered() {
    let mut engine = Engine::new();
    let peer = datagram(40003);
    let begin = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_BEGIN;
    assert!(invalid(&engine.send(&peer, begin, Vec::new())));
    assert!(invalid(&engine.send(
        &peer,
        begin,
        vec![OscType::String("a.sofa".into())]
    )));
    assert!(invalid(&engine.begin(&peer, "a.sofa", -5)));
    assert!(invalid(&engine.begin(&peer, "../a.txt", 8)));
    assert!(!engine.upload.is_open());

    assert_eq!(engine.begin(&peer, "a.sofa", 8), Handled);
    let chunk = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_CHUNK;
    assert!(invalid(&engine.send(&peer, chunk, Vec::new())));
    assert!(invalid(&engine.send(&peer, chunk, vec![OscType::Int(0)])));
    assert!(invalid(&engine.send(
        &peer,
        chunk,
        vec![OscType::Int(-1), OscType::Blob(vec![0; 4])],
    )));
    let end = osc_contract::CONTROL_BINAURAL_HRTF_UPLOAD_END;
    assert!(invalid(&engine.send(&peer, end, Vec::new())));
    assert!(engine.upload.is_open());
    assert_eq!(engine.upload.received_bytes(), 0);

    assert_eq!(engine.chunk(&peer, 0, b"0123"), Handled);
    let ControlOutcome::Invalid(reason) = engine.end(&peer, 3) else {
        panic!("an end that does not match is refused");
    };
    assert!(reason.contains("4/8 bytes, 1/3 chunks"), "{reason}");
    assert!(!engine.upload.is_open());

    assert_eq!(engine.begin(&peer, "a.sofa", 8), Handled);
    assert!(invalid(&engine.chunk(&peer, 1, b"0123")));
    assert!(!engine.upload.is_open());
}

/// With a host — the engine embedded in a player — the upload controls
/// are still the engine's: none is passed on to the host, whatever
/// becomes of it, and the binding is the same.
#[test]
fn an_embedded_host_is_never_handed_an_upload_control() {
    let mut engine = Engine::new();
    let host = Arc::new(CountingHost::default());
    engine.host = Some(host.clone());
    let (owner, other) = (datagram(40031), datagram(40032));

    assert_eq!(engine.begin(&owner, "set.sofa", 8), Handled);
    assert_eq!(engine.chunk(&owner, 0, b"0123"), Handled);
    assert!(not_allowed(&engine.chunk(&other, 1, b"4567")));
    assert!(not_allowed(&engine.end(&other, -1)));
    assert!(invalid(&engine.begin(&other, "set.txt", 8)));
    assert_eq!(engine.upload.received_bytes(), 4);
    assert_eq!(engine.end(&owner, -1), Handled);
    assert!(invalid(&engine.chunk(&owner, 1, b"4567")));
    assert_eq!(host.handled.load(Ordering::Relaxed), 0);
}

/// The listener's two reports to the slot: the waits add up to the idle
/// time, and a closed connection takes its own transfer only.
#[test]
fn the_listener_drops_an_idle_upload_and_a_closed_connections() {
    let mut engine = Engine::new();
    let owner = datagram(40006);
    let half = hrtf_upload::IDLE_TIMEOUT / 2;

    assert_eq!(engine.begin(&owner, "set.sofa", 8), Handled);
    hrtf_upload_waited(&mut engine.upload, half);
    assert!(engine.upload.is_open());
    hrtf_upload_waited(&mut engine.upload, half);
    assert!(!engine.upload.is_open());
    assert!(invalid(&engine.chunk(&owner, 0, b"0123")));

    let (connection, _client) = stream();
    let (bystander, _other_client) = stream();
    assert_eq!(engine.begin(&connection, "set.sofa", 8), Handled);
    hrtf_upload_peer_closed(&mut engine.upload, &bystander);
    hrtf_upload_peer_closed(&mut engine.upload, &owner);
    assert!(engine.upload.is_open());
    hrtf_upload_peer_closed(&mut engine.upload, &connection);
    assert!(!engine.upload.is_open());
}

fn scratch_dir(test: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("orender-hrtf-upload-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_received_file_is_written_in_order() {
    let dir = scratch_dir("order");
    let hrtf = dir.join("hrtf");
    let segments = vec![b"0123".to_vec(), b"4567".to_vec(), b"89".to_vec()];
    let path = write_hrtf_file(&hrtf, "set.sofa", &segments).unwrap();
    assert_eq!(path, hrtf.join("set.sofa"));
    assert_eq!(std::fs::read(&path).unwrap(), b"0123456789");
    // A second upload of the same name replaces the file, and nothing
    // else is left beside it.
    write_hrtf_file(&hrtf, "set.sofa", &segments[..1]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"0123");
    assert_eq!(names_in(&hrtf), ["set.sofa"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A write that fails leaves the file of that name as it was, and no
/// partial file behind. The failure here is the last step — the name is
/// taken by a directory — after every byte was written.
#[test]
fn a_failed_write_leaves_the_previous_file_and_no_partial_one() {
    let dir = scratch_dir("failed");
    let hrtf = dir.join("hrtf");
    // A partial file left by a killed engine of this process id is
    // neither written into nor removed.
    std::fs::create_dir_all(&hrtf).unwrap();
    let stale: Vec<PathBuf> = (0..64)
        .map(|serial| hrtf.join(format!(".upload-{}-{serial}.part", std::process::id())))
        .collect();
    for path in &stale {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map(|mut file| std::io::Write::write_all(&mut file, b"stale"));
    }
    std::fs::create_dir_all(hrtf.join("set.sofa")).unwrap();
    std::fs::write(hrtf.join("set.sofa").join("kept"), b"kept").unwrap();
    assert!(write_hrtf_file(&hrtf, "set.sofa", &[b"0123".to_vec()]).is_err());
    let mut left = names_in(&hrtf);
    left.retain(|name| !stale.iter().any(|path| path.ends_with(name)));
    assert_eq!(left, ["set.sofa"], "no partial file of this write");
    for path in stale.iter().filter(|path| path.exists()) {
        assert_eq!(std::fs::read(path).unwrap(), b"stale");
    }
    // And a name as long as a file name may be still gets written (where
    // the whole path may be that long).
    if cfg!(unix) {
        let long = format!("{}.sofa", "n".repeat(250));
        let path = write_hrtf_file(&hrtf, &long, &[b"0123".to_vec()]).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"0123");
    }
    assert_eq!(
        std::fs::read(hrtf.join("set.sofa").join("kept")).unwrap(),
        b"kept"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Replacing a file keeps its access permissions — the rename would
/// otherwise install whatever a new file gets — and the file written
/// meanwhile has them before it holds a byte.
#[cfg(unix)]
#[test]
fn a_replaced_file_keeps_its_access_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    let dir = scratch_dir("permissions");
    let hrtf = dir.join("hrtf");
    std::fs::create_dir_all(&hrtf).unwrap();
    let path = hrtf.join("set.sofa");
    for private in [0o600, 0o640, 0o666, 0o200] {
        std::fs::write(&path, b"before").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(private)).unwrap();

        let replaced = replaceable(&path).unwrap();
        assert_eq!(
            replaced.as_ref().map(|file| file.permissions().mode()),
            Some(0o100000 | private)
        );
        let (partial, file) = create_partial(&hrtf, replaced.as_ref()).unwrap();
        assert_eq!(mode(&partial), private, "before anything is written");
        assert_eq!(file.metadata().unwrap().len(), 0);
        drop(file);
        std::fs::remove_file(partial).unwrap();

        write_hrtf_file(&hrtf, "set.sofa", &[b"after".to_vec()]).unwrap();
        assert_eq!(mode(&path), private, "{private:o}");
        // Not readable at 0o200: restore before reading it back.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"after");
        assert_eq!(names_in(&hrtf), ["set.sofa"]);
    }
    // A file of another owner or group does not pass that one's rights
    // on to the new file's owner or group; nor any special bit.
    assert_eq!(access_kept(0o4640, true, true), 0o640);
    assert_eq!(access_kept(0o660, true, false), 0o600);
    assert_eq!(access_kept(0o464, false, true), 0o664);
    assert_eq!(access_kept(0o777, false, false), 0o607);
    // Nothing to replace: a new file is created as any file is.
    std::fs::remove_file(&path).unwrap();
    assert!(replaceable(&path).unwrap().is_none());
    write_hrtf_file(&hrtf, "set.sofa", &[b"new".to_vec()]).unwrap();
    let (probe, _) = create_partial(&hrtf, None).unwrap();
    assert_eq!(mode(&path), mode(&probe));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A file the engine may not write is not replaced through the rename,
/// which would only ask for the directory: it is refused, and stays as
/// it was, bytes and permissions.
#[cfg(unix)]
#[test]
fn a_file_the_engine_may_not_write_is_not_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("read-only");
    let hrtf = dir.join("hrtf");
    std::fs::create_dir_all(&hrtf).unwrap();
    let path = hrtf.join("set.sofa");
    std::fs::write(&path, b"before").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    // Whoever may write anything (root) is not refused: nothing to test.
    if std::fs::OpenOptions::new().write(true).open(&path).is_err() {
        let refused = write_hrtf_file(&hrtf, "set.sofa", &[b"after".to_vec()]).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&path).unwrap(), b"before");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o444
        );
        assert_eq!(names_in(&hrtf), ["set.sofa"], "no partial file");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Writers of one name at once — a second engine on this machine — each
/// write a file of their own before taking the name: what is there at
/// the end is one of the uploads, whole, never a mix.
#[test]
fn concurrent_writes_of_one_name_leave_one_whole_file() {
    let dir = scratch_dir("concurrent");
    let hrtf = dir.join("hrtf");
    let uploads: Vec<Vec<Vec<u8>>> = (0..8u8).map(|n| vec![vec![n; 4 << 10]; 8]).collect();
    // Where a rename onto a name being replaced can fail (Windows), a
    // writer may be refused: it then leaves nothing.
    let wrote = std::thread::scope(|scope| {
        let writers: Vec<_> = uploads
            .iter()
            .map(|segments| {
                let hrtf = &hrtf;
                scope.spawn(move || write_hrtf_file(hrtf, "set.sofa", segments).is_ok())
            })
            .collect();
        writers
            .into_iter()
            .map(|writer| writer.join().unwrap())
            .filter(|wrote| *wrote)
            .count()
    });
    assert!(wrote > 0);
    let written = std::fs::read(hrtf.join("set.sofa")).unwrap();
    assert!(
        uploads.iter().any(|segments| segments.concat() == written),
        "the file is one upload's, whole"
    );
    assert_eq!(names_in(&hrtf), ["set.sofa"]);
    std::fs::remove_dir_all(&dir).unwrap();
}
