use super::*;
use crate::config::ResolvedRuleConfig;
use crate::resolver::NativeResolver;
use crate::v2node::UserTable;
use crate::v2node::limiter;
use crate::v2node::panel::UserInfo;
use crate::v2node::user::UserKey;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

const A: &str = "b0e80a62-8a51-47f0-91f1-f0f7faf8d9d4";

fn users() -> [UserInfo; 1] {
    [UserInfo {
        id: 7,
        uuid: A.to_string(),
        speed_limit: 0,
        device_limit: 0,
    }]
}

fn table(tag: &str) -> (Arc<UserTable>, Arc<UserHandle>) {
    limiter::add("vless", tag, &users(), Default::default());
    let table = UserTable::new(tag, UserKey::Uuid);
    table.add(&users());
    let user = table
        .find_uuid(&crate::uuid_util::parse_uuid(A).unwrap())
        .unwrap();
    (table, user)
}

fn selector(resolver: &Arc<dyn Resolver>) -> ClientProxySelector {
    let mut rules = vec![ResolvedRuleConfig::default()];
    let mut compiler = crate::rules::Compiler::default();
    for rule in &mut rules {
        rule.compile(&mut compiler).unwrap();
    }
    crate::tcp::tcp_client_handler_factory::create_tcp_client_proxy_selector(
        rules,
        resolver.clone(),
    )
    .unwrap()
}

fn context(udp_only: bool) -> MuxContext {
    let resolver: Arc<dyn Resolver> = Arc::new(NativeResolver::new());
    MuxContext {
        peer: Some("198.51.100.10:4000".parse().unwrap()),
        selector: Arc::new(selector(&resolver)),
        resolver,
        udp_only,
    }
}

/// A Mux connection served for `user`; the test speaks for the client on the returned end.
fn start(user: &Arc<UserHandle>, udp_only: bool) -> (DuplexStream, tokio::task::JoinHandle<()>) {
    let (server, client) = tokio::io::duplex(1 << 20);
    let TcpServerSetupResult::Session(session) = mux_session(
        Box::new(server),
        Vec::new(),
        user.clone(),
        context(udp_only),
    ) else {
        panic!("a mux connection is a session");
    };
    (client, tokio::spawn(session))
}

fn new_frame(
    id: u16,
    network: u8,
    target: &NetLocation,
    global_id: Option<[u8; 8]>,
    data: Option<&[u8]>,
) -> Vec<u8> {
    let mut meta = id.to_be_bytes().to_vec();
    meta.push(STATUS_NEW);
    meta.push(if data.is_some() { OPTION_DATA } else { 0 });
    meta.push(network);
    put_address_port(&mut meta, target);
    if let Some(global_id) = global_id {
        meta.extend_from_slice(&global_id);
    }
    let mut frame = (meta.len() as u16).to_be_bytes().to_vec();
    frame.extend_from_slice(&meta);
    if let Some(data) = data {
        frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
        frame.extend_from_slice(data);
    }
    frame
}

fn keep_frame(id: u16, data: &[u8]) -> Vec<u8> {
    stream_frame(id, data)
}

/// Reads one frame: its metadata and data.
async fn read_frame(client: &mut DuplexStream) -> (Meta, Vec<u8>) {
    let meta = read_meta(client).await.unwrap().expect("a frame");
    let data = if meta.has_data() {
        read_chunk(client, None).await.unwrap().to_vec()
    } else {
        Vec::new()
    };
    (meta, data)
}

fn local(port: u16) -> NetLocation {
    NetLocation::new(Address::Ipv4(Ipv4Addr::LOCALHOST), port)
}

async fn tcp_echo() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let (mut r, mut w) = socket.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    (port, task)
}

/// Echoes every datagram, prefixed with the sender's port.
async fn udp_echo() -> (u16, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let (n, from) = socket.recv_from(&mut buf).await.unwrap();
            let mut reply = from.port().to_be_bytes().to_vec();
            reply.extend_from_slice(&buf[..n]);
            socket.send_to(&reply, from).await.unwrap();
        }
    });
    (port, task)
}

#[test]
fn frame_metadata_is_parsed_as_xray_reads_it() {
    let target = NetLocation::new(Address::Hostname("example.com".into()), 443);
    let frame = new_frame(3, NETWORK_TCP, &target, None, Some(b"x"));
    let meta = parse_meta(&frame[2..frame.len() - 3]).unwrap();
    assert_eq!(meta.id, 3);
    assert_eq!(meta.status, STATUS_NEW);
    assert!(meta.has_data());
    assert_eq!(meta.target, Some((Network::Tcp, target.clone())));
    assert_eq!(meta.global_id, None);

    // XUDP: New UDP with data carries a Global ID after the address; zero means none.
    let gid = [1, 2, 3, 4, 5, 6, 7, 8];
    let udp = local(53);
    let frame = new_frame(0, NETWORK_UDP, &udp, Some(gid), Some(b"q"));
    let meta = parse_meta(&frame[2..frame.len() - 3]).unwrap();
    assert_eq!(meta.global_id, Some(gid));
    assert_eq!(meta.target, Some((Network::Udp, udp.clone())));
    let frame = new_frame(0, NETWORK_UDP, &udp, Some([0; 8]), Some(b"q"));
    assert_eq!(
        parse_meta(&frame[2..frame.len() - 3]).unwrap().global_id,
        None
    );
    // Without data the id is not read.
    let frame = new_frame(0, NETWORK_UDP, &udp, Some(gid), None);
    assert_eq!(parse_meta(&frame[2..]).unwrap().global_id, None);

    // Keep: an address only with network UDP; End, KeepAlive: none.
    let frame = packet_frame(9, b"data", &udp);
    let meta_len = u16::from_be_bytes([frame[0], frame[1]]) as usize;
    let meta = parse_meta(&frame[2..2 + meta_len]).unwrap();
    assert_eq!((meta.id, meta.status), (9, STATUS_KEEP));
    assert_eq!(meta.target, Some((Network::Udp, udp)));
    assert_eq!(&frame[2 + meta_len..], b"\x00\x04data");
    let frame = stream_frame(9, b"abc");
    assert_eq!(frame, b"\x00\x04\x00\x09\x02\x01\x00\x03abc");
    assert_eq!(parse_meta(&frame[2..6]).unwrap().target, None);
    assert_eq!(end_frame(9, false), b"\x00\x04\x00\x09\x03\x00");
    assert_eq!(end_frame(9, true), b"\x00\x04\x00\x09\x03\x02");

    // Malformed metadata.
    assert!(parse_meta(&[0, 1, 2]).is_err());
    assert!(parse_meta(&[0, 1, STATUS_NEW, 0, 1, 0]).is_err());
    assert!(parse_meta(&[0, 1, STATUS_NEW, 0, 3, 0, 80, 1, 1, 2, 3, 4]).is_err());
    assert!(parse_meta(&[0, 1, STATUS_NEW, 0, 1, 0, 80, 9, 1, 2, 3, 4]).is_err());
}

#[tokio::test]
async fn oversized_metadata_is_refused() {
    let mut wire: &[u8] = &[0x02, 0x01];
    assert!(read_meta(&mut wire).await.is_err());
    let mut empty: &[u8] = &[];
    assert!(read_meta(&mut empty).await.unwrap().is_none());
}

#[tokio::test]
async fn tcp_sub_connections_relay_and_count_payload_only() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (table, user) = table("mux-tcp");
        let (port, _echo) = tcp_echo().await;
        let (mut client, session) = start(&user, false);

        // Two sub-connections at once, the first with data in its New frame.
        client
            .write_all(&new_frame(
                1,
                NETWORK_TCP,
                &local(port),
                None,
                Some(b"hello"),
            ))
            .await
            .unwrap();
        client
            .write_all(&new_frame(2, NETWORK_TCP, &local(port), None, None))
            .await
            .unwrap();
        client.write_all(&keep_frame(2, b"second!")).await.unwrap();
        let mut got = HashMap::new();
        while got.values().map(|v: &Vec<u8>| v.len()).sum::<usize>() < 12 {
            let (meta, data) = read_frame(&mut client).await;
            assert_eq!(meta.status, STATUS_KEEP);
            got.entry(meta.id).or_insert_with(Vec::new).extend(data);
        }
        assert_eq!(got[&1], b"hello");
        assert_eq!(got[&2], b"second!");

        // The client ends sub-connection 1: the server answers with End.
        client.write_all(&end_frame(1, false)).await.unwrap();
        let (meta, _) = read_frame(&mut client).await;
        assert_eq!((meta.id, meta.status), (1, STATUS_END));

        // Data for an unknown sub-connection is answered with End.
        client.write_all(&keep_frame(77, b"lost")).await.unwrap();
        let (meta, _) = read_frame(&mut client).await;
        assert_eq!((meta.id, meta.status, meta.option), (77, STATUS_END, 0));

        let traffic = table.traffic(0);
        assert_eq!((traffic[0].upload, traffic[0].download), (12, 12));

        // A KeepAlive with data is ignored; closing the connection ends the session.
        client
            .write_all(b"\x00\x04\x00\x00\x04\x01\x00\x02zz")
            .await
            .unwrap();
        drop(client);
        session.await.unwrap();
        limiter::delete("mux-tcp");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn udp_and_xudp_sub_connections_carry_addresses() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (table, user) = table("mux-udp");
        let (port, _echo) = udp_echo().await;
        let (port2, _echo2) = udp_echo().await;
        let (mut client, session) = start(&user, true);

        // XUDP as xray's packet encoding sends it: session 0, with a Global ID.
        let gid = [9, 8, 7, 6, 5, 4, 3, 2];
        client
            .write_all(&new_frame(
                0,
                NETWORK_UDP,
                &local(port),
                Some(gid),
                Some(b"ping"),
            ))
            .await
            .unwrap();
        let (meta, data) = read_frame(&mut client).await;
        assert_eq!((meta.id, meta.status), (0, STATUS_KEEP));
        assert_eq!(meta.target, Some((Network::Udp, local(port))));
        assert_eq!(&data[2..], b"ping");
        let source_port = u16::from_be_bytes([data[0], data[1]]);

        // A Keep frame with another address goes there, and the reply names its source. (The
        // UDP router uses one socket per destination, so this is not xray's full cone.)
        client
            .write_all(&packet_frame(0, b"pong", &local(port2)))
            .await
            .unwrap();
        let (meta, data) = read_frame(&mut client).await;
        assert_eq!(meta.target, Some((Network::Udp, local(port2))));
        assert_eq!(&data[2..], b"pong");

        let traffic = table.traffic(0);
        assert_eq!((traffic[0].upload, traffic[0].download), (8, 12));

        // The Mux connection goes away; a new one with the same Global ID takes the session
        // over: same UDP socket, not admitted again.
        drop(client);
        session.await.unwrap();
        let (mut client, session) = start(&user, true);
        client
            .write_all(&new_frame(
                5,
                NETWORK_UDP,
                &local(port),
                Some(gid),
                Some(b"again"),
            ))
            .await
            .unwrap();
        let (meta, data) = read_frame(&mut client).await;
        assert_eq!(meta.id, 5);
        assert_eq!(&data[2..], b"again");
        assert_eq!(u16::from_be_bytes([data[0], data[1]]), source_port);

        // A TCP sub-connection breaks a UDP-only (Vision) Mux connection.
        client
            .write_all(&new_frame(6, NETWORK_TCP, &local(port), None, None))
            .await
            .unwrap();
        session.await.unwrap();
        limiter::delete("mux-udp");
    })
    .await
    .unwrap();
}

/// A Mux connection whose selector routes with the node's router (rules, sniffing, freedom's
/// private block) for an inbound of `node_type`.
fn start_routed(
    user: &Arc<UserHandle>,
    node_type: &str,
) -> (DuplexStream, tokio::task::JoinHandle<()>) {
    use super::super::routing::{Route, Routing};
    let routing = Arc::new(
        Routing::build(
            &[(
                "n".into(),
                vec![Route {
                    matches: vec!["blocked.com".into()],
                    action: "block".into(),
                    action_value: None,
                }],
            )],
            true,
        )
        .unwrap(),
    );
    let mut context = context(false);
    context.selector = Arc::new(
        selector(&context.resolver).with_external_router(routing.router("n", node_type, true)),
    );
    let (server, client) = tokio::io::duplex(1 << 20);
    let TcpServerSetupResult::Session(session) =
        mux_session(Box::new(server), Vec::new(), user.clone(), context)
    else {
        panic!("a mux connection is a session");
    };
    (client, tokio::spawn(session))
}

/// Reads frames until sub-connection `id` ends; returns its data.
async fn until_end(client: &mut DuplexStream, id: u16) -> Vec<u8> {
    let mut got = Vec::new();
    loop {
        let (meta, data) = read_frame(client).await;
        if meta.id != id {
            continue;
        }
        if meta.status == STATUS_END {
            return got;
        }
        got.extend(data);
    }
}

#[tokio::test]
async fn sub_connections_go_through_the_node_router() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_table, user) = table("mux-routed");
        let (port, _echo) = tcp_echo().await;

        // AnyTLS-like inbound (no private block): HTTP sniffed as blocked.com is routed by the
        // domain rule and blocked, the Mux connection goes on, and data that sniffs as nothing
        // keeps its destination and is relayed.
        let (mut client, session) = start_routed(&user, "anytls");
        let http = b"GET / HTTP/1.1\r\nHost: blocked.com\r\n\r\n";
        client
            .write_all(&new_frame(1, NETWORK_TCP, &local(port), None, Some(http)))
            .await
            .unwrap();
        assert_eq!(until_end(&mut client, 1).await, b"");
        let plain = b"\x16\x00 not a known protocol\r\n";
        client
            .write_all(&new_frame(2, NETWORK_TCP, &local(port), None, Some(plain)))
            .await
            .unwrap();
        let mut got = Vec::new();
        while got.len() < plain.len() {
            let (meta, data) = read_frame(&mut client).await;
            assert_eq!((meta.id, meta.status), (2, STATUS_KEEP));
            got.extend(data);
        }
        assert_eq!(got, plain);
        drop(client);
        session.await.unwrap();

        // VLESS inbound: freedom blocks the private destination.
        let (mut client, session) = start_routed(&user, "vless");
        client
            .write_all(&new_frame(3, NETWORK_TCP, &local(port), None, Some(b"x")))
            .await
            .unwrap();
        assert_eq!(until_end(&mut client, 3).await, b"");
        drop(client);
        session.await.unwrap();
        limiter::delete("mux-routed");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn removing_the_user_closes_the_mux_connection() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (table, user) = table("mux-remove");
        let (port, _echo) = tcp_echo().await;
        let (mut client, session) = start(&user, false);
        client
            .write_all(&new_frame(1, NETWORK_TCP, &local(port), None, Some(b"x")))
            .await
            .unwrap();
        read_frame(&mut client).await;
        table.remove(&users());
        session.await.unwrap();
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.unwrap();
        limiter::delete("mux-remove");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_refused_sub_connection_ends_the_mux_connection() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_table, user) = table("mux-refused");
        limiter::delete("mux-refused");
        let (mut client, session) = start(&user, false);
        client
            .write_all(&new_frame(1, NETWORK_TCP, &local(9), None, Some(b"x")))
            .await
            .unwrap();
        session.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_mux_connection_without_sub_connections_ends_after_one_to_two_minutes() {
    let (_table, user) = table("mux-idle");
    let (_client, session) = start(&user, false);
    let started = tokio::time::Instant::now();
    // Paused clock: the timeout is virtual too, and fails a session that never ends.
    tokio::time::timeout(Duration::from_secs(300), session)
        .await
        .expect("idle mux connection not closed")
        .unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(60) && elapsed <= Duration::from_secs(120),
        "{elapsed:?}"
    );
    limiter::delete("mux-idle");
}

/// End is discovered during the first read. Even a reply already waiting at
/// that point must be bounded, unbilled, and never forwarded as a Keep frame.
#[tokio::test(start_paused = true)]
async fn end_caps_replies_and_refunds_only_undelivered_upload() {
    use crate::v2node::meter::{Meter, MeteredStream};
    for (tag, capacity, delivered) in [("mux-end", 128 * 1024, 5), ("mux-stalled", 2, 2)] {
        let (table, user) = table(tag);
        let conn = user.admit(context(false).peer).unwrap();
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Bytes::from_static(b"hello")).unwrap();
        drop(tx);
        let (frames, mut out) = mpsc::channel(2);
        let stream = MuxStream {
            id: 1,
            generation: 1,
            sessions: Arc::default(),
            rx,
            pending: Bytes::new(),
            writer: PollSender::new(frames.clone()),
            raw_writer: frames,
            ended: false,
            peer_closed: false,
            peer: None,
        };
        let mut source: Box<dyn AsyncStream> =
            Box::new(MeteredStream::new(stream, Meter::new(conn)));
        let (mut relay, mut target) = tokio::io::duplex(capacity);
        // Preload the reply so the first relay poll can read it. In the
        // two-byte pipe the request stalls, leaving three bytes to refund.
        target.write_all(&vec![0; capacity]).await.unwrap();
        crate::copy_bidirectional::copy_bidirectional(&mut source, &mut relay, false, false)
            .await
            .unwrap();
        target.shutdown().await.unwrap();
        let mut remaining = Vec::new();
        relay.read_to_end(&mut remaining).await.unwrap();
        assert_eq!(remaining.len(), capacity.saturating_sub(64 * 1024));
        drop(relay);
        let mut request = Vec::new();
        target.read_to_end(&mut request).await.unwrap();
        assert_eq!(request, &b"hello"[..delivered as usize]);
        assert_eq!(out.try_recv().unwrap(), end_frame(1, true));
        assert!(out.try_recv().is_err());
        let traffic = table.traffic(0);
        assert_eq!((traffic[0].upload, traffic[0].download), (delivered, 0));
        limiter::delete(tag);
    }
}
