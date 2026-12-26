use super::*;
#[test]
fn request_ids_are_optional_bounded_and_echoed_on_error() {
    let msg = OscMessage {
        addr: String::new(),
        args: vec![OscType::String("id-a".into())],
    };
    assert_eq!(backend_file_request_id(&msg, 0).as_deref(), Some("id-a"));
    assert!(backend_file_request_id(&msg, 1).is_none());
    let too_long = OscMessage {
        addr: String::new(),
        args: vec![OscType::String("x".repeat(65))],
    };
    assert!(backend_file_request_id(&too_long, 0).is_none());
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
    receiver
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    for id in [None, Some("id-a")] {
        send_backend_file_error(
            &socket,
            &Peer::Udp(receiver.local_addr().unwrap()),
            "script",
            "file",
            id,
            "test failure",
        );
        let mut bytes = [0; 1024];
        let count = receiver.recv(&mut bytes).unwrap();
        let (_, rosc::OscPacket::Message(reply)) =
            rosc::decoder::decode_udp(&bytes[..count]).unwrap()
        else {
            panic!("expected message");
        };
        assert_eq!(reply.addr, osc_contract::STATE_BACKEND_FILE_ERROR);
        assert_eq!(reply.args.len(), if id.is_some() { 4 } else { 3 });
        if let Some(id) = id {
            assert_eq!(reply.args[3], OscType::String(id.into()));
        }
    }
    let content = vec![
        OscType::String("script".into()),
        OscType::String("file".into()),
        OscType::String("file.lua".into()),
        OscType::String("return 1".into()),
    ];
    assert_eq!(backend_file_reply(content.clone(), None), content);
    assert_eq!(
        backend_file_reply(content, Some("id-b"))[4],
        OscType::String("id-b".into())
    );
}
