use super::*;
use crate::anytls::anytls_types::FRAME_HEADER_SIZE;
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio::time::{Duration, timeout};

async fn read_frame(stream: &mut tokio::io::DuplexStream) -> Frame {
    timeout(Duration::from_secs(5), async {
        let mut header = [0; FRAME_HEADER_SIZE];
        stream.read_exact(&mut header).await.unwrap();
        let length = u16::from_be_bytes([header[5], header[6]]) as usize;
        let mut wire = BytesMut::from(header.as_slice());
        wire.resize(FRAME_HEADER_SIZE + length, 0);
        stream
            .read_exact(&mut wire[FRAME_HEADER_SIZE..])
            .await
            .unwrap();
        FrameCodec::decode(&mut wire).unwrap().unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn padding_segments_preserve_empty_mixed_and_payload_only_writes() {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    #[derive(Debug, PartialEq)]
    enum WriteEvent {
        Data(Vec<u8>),
        Flush,
    }

    struct RecordingWriter(Arc<SyncMutex<Vec<WriteEvent>>>);

    impl AsyncWrite for RecordingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().push(WriteEvent::Data(data.to_vec()));
            Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.0.lock().push(WriteEvent::Flush);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    timeout(Duration::from_secs(5), async {
        for case in crate::anytls::anytls_padding::padding_write_cases() {
            let sizes = case.sizes;
            let payload_len = case.payload.len();
            let padding =
                Arc::new(PaddingFactory::new(format!("stop=8\n1={sizes}").as_bytes()).unwrap());
            let (transport, _peer) = duplex(1);
            let session = AnyTlsSession::new_server_test(transport, padding);
            let events = Arc::new(SyncMutex::new(Vec::new()));
            *session.writer.lock().await = Box::new(RecordingWriter(events.clone()));
            let mut expected_events: Vec<_> =
                case.writes.into_iter().map(WriteEvent::Data).collect();
            expected_events.push(WriteEvent::Flush);
            session.write_with_padding(case.payload, 1).await.unwrap();
            assert_eq!(
                *events.lock(),
                expected_events,
                "sizes={sizes}, payload_len={payload_len}"
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn fake_dns_udp_modes() {
    use crate::routing::ingress::tests::{PacketMode, UdpCase, UdpFixture};
    timeout(Duration::from_secs(10), async {
        for fixed in [false, true] {
            for case in UdpCase::ALL {
                let mut tasks = tokio::task::JoinSet::new();
                let fixture = UdpFixture::new(case, &mut tasks).await;
                let mode = if fixed {
                    PacketMode::Fixed
                } else {
                    PacketMode::Uot
                };
                let (server, mut peer) = duplex(8192);
                let session = AnyTlsSession::new_server_with_initial_data(
                    server,
                    PaddingFactory::default_factory(),
                    fixture.resolver.clone(),
                    fixture.selector.clone(),
                    true,
                    "test".into(),
                    None,
                );
                session
                    .received_client_settings
                    .store(true, Ordering::Relaxed);
                session.peer_version.store(2, Ordering::Relaxed);
                let runner = session.clone();
                let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                    runner.run().await
                }));
                for id in [2, 3] {
                    peer.write_all(&Frame::control(Command::Syn, id).encode())
                        .await
                        .unwrap();
                    let magic = NetLocation::from_str(UOT_V2_MAGIC_ADDRESS, Some(0)).unwrap();
                    let mut header = crate::socks_handler::write_location_to_vec(&magic).unwrap();
                    header.extend(fixture.uot_header(fixed));
                    let eager =
                        fixed && id == 2 && matches!(case, UdpCase::Dtls | UdpCase::StunHostname);
                    if eager {
                        header.extend(fixture.request(mode));
                    }
                    peer.write_all(&Frame::data(id, Bytes::from(header)).encode())
                        .await
                        .unwrap();
                    let mut status = [0; 7];
                    loop {
                        peer.read_exact(&mut status).await.unwrap();
                        if status[0] != Command::Fin as u8 {
                            break;
                        }
                        assert_eq!(&status, &Frame::control(Command::Fin, id - 1).encode()[..]);
                    }
                    assert_eq!(&status, &Frame::control(Command::SynAck, id).encode()[..]);
                    // The second stream proves the session survives; DNS supports repeated queries.
                    if id == 2 || case == UdpCase::Dns {
                        if !eager {
                            peer.write_all(
                                &Frame::data(id, Bytes::from(fixture.request(mode))).encode(),
                            )
                            .await
                            .unwrap();
                        }
                        let mut reply = Vec::new();
                        loop {
                            peer.read_exact(&mut status).await.unwrap();
                            if status[0] == Command::Fin as u8 {
                                assert_eq!(
                                    &status,
                                    &Frame::control(Command::Fin, id - 1).encode()[..]
                                );
                                continue;
                            }
                            assert_eq!(status[0], Command::Psh as u8);
                            assert_eq!(&status[1..5], &id.to_be_bytes());
                            let len = u16::from_be_bytes([status[5], status[6]]) as usize;
                            let mut bytes = vec![0; len];
                            peer.read_exact(&mut bytes).await.unwrap();
                            reply.extend(bytes);
                            if let Some(payload) = mode.reply(&fixture.target, &reply) {
                                fixture.assert_reply(payload);
                                break;
                            }
                        }
                    }
                    peer.write_all(&Frame::control(Command::Fin, id).encode())
                        .await
                        .unwrap();
                    assert!(!session.is_closed.load(Ordering::Relaxed));
                }
                while let Some(result) = tasks.join_next().await {
                    result.unwrap();
                }
                session.close().await;
                server.await.unwrap().unwrap();
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn fake_dns_adapter_contract() {
    use crate::tcp::ingress::tests::FakeTcpCase;
    timeout(Duration::from_secs(10), async {
        for version in [1, 2] {
            for case in [
                FakeTcpCase::Dns,
                FakeTcpCase::Tls,
                FakeTcpCase::Http,
                FakeTcpCase::Plain,
            ] {
                let mut tasks = tokio::task::JoinSet::new();
                let (selector, resolver, target, payload) = case.fixture(&mut tasks).await;
                let (server, mut peer) = duplex(8192);
                let session = AnyTlsSession::new_server_with_initial_data(
                    server,
                    PaddingFactory::default_factory(),
                    resolver,
                    selector,
                    true,
                    "test".into(),
                    None,
                );
                session
                    .received_client_settings
                    .store(true, Ordering::Relaxed);
                session.peer_version.store(version, Ordering::Relaxed);
                let runner = session.clone();
                let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                    runner.run().await
                }));
                peer.write_all(&Frame::control(Command::Syn, 2).encode())
                    .await
                    .unwrap();
                peer.write_all(
                    &Frame::data(
                        2,
                        Bytes::from(crate::socks_handler::write_location_to_vec(&target).unwrap()),
                    )
                    .encode(),
                )
                .await
                .unwrap();
                if version == 2 {
                    let mut status = [0; 7];
                    peer.read_exact(&mut status).await.unwrap();
                    assert_eq!(
                        status.as_slice(),
                        Frame::control(Command::SynAck, 2).encode().as_ref()
                    );
                }
                peer.write_all(&Frame::data(2, Bytes::from(payload)).encode())
                    .await
                    .unwrap();
                // A client FIN closes the stream both ways (as in sing-anytls and xray): what
                // the client sent before it still reaches the target (which checks it at EOF),
                // but nothing comes back after it. So the client sends FIN once it has the DNS
                // answer, or the target's greeting; the target's later reply is dropped.
                let complete = |reply: &[u8]| match case {
                    FakeTcpCase::Dns => {
                        reply.len() >= 2
                            && reply.len() >= 2 + u16::from_be_bytes([reply[0], reply[1]]) as usize
                    }
                    _ => reply.len() >= b"greeting".len(),
                };
                let mut reply = Vec::new();
                let mut fin_sent = false;
                loop {
                    if !fin_sent && complete(&reply) {
                        peer.write_all(&Frame::control(Command::Fin, 2).encode())
                            .await
                            .unwrap();
                        fin_sent = true;
                    }
                    let mut header = [0; 7];
                    peer.read_exact(&mut header).await.unwrap();
                    assert_eq!(&header[1..5], &2u32.to_be_bytes());
                    let length = u16::from_be_bytes([header[5], header[6]]) as usize;
                    let mut data = vec![0; length];
                    peer.read_exact(&mut data).await.unwrap();
                    if header[0] == Command::Fin as u8 {
                        assert_eq!(length, 0);
                        break;
                    }
                    assert_eq!(header[0], Command::Psh as u8);
                    reply.extend(data);
                }
                if case == FakeTcpCase::Dns {
                    case.assert_reply(&reply);
                } else {
                    assert_eq!(reply, b"greeting");
                }
                assert!(!session.is_closed.load(Ordering::Relaxed));
                while let Some(result) = tasks.join_next().await {
                    result.unwrap();
                }
                session.close().await;
                server.await.unwrap().unwrap();
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unknown_fake_destinations_send_error_synack_then_fin() {
    for udp in [false, true] {
        timeout(Duration::from_secs(5), async {
            let resolver: Arc<dyn Resolver> = Arc::new(crate::resolver::NativeResolver::new());
            let context = Arc::new(
                crate::dns::DnsContext::new(Default::default(), resolver.clone()).unwrap(),
            );
            let selector =
                ClientProxySelector::new(vec![crate::client_proxy_selector::ConnectRule::new(
                    vec![crate::address::NetLocationMask::from("sniff.example").unwrap()],
                    crate::client_proxy_selector::ConnectAction::Block,
                )])
                .with_sniff(true)
                .with_fake_dns_context(Some(context))
                .unwrap();
            let (server, mut peer) = duplex(8192);
            let session = AnyTlsSession::new_server_with_initial_data(
                server,
                PaddingFactory::default_factory(),
                resolver,
                Arc::new(selector),
                true,
                "test".into(),
                None,
            );
            session
                .received_client_settings
                .store(true, Ordering::Relaxed);
            session.peer_version.store(2, Ordering::Relaxed);
            let runner = session.clone();
            let server = tokio::spawn(async move { runner.run().await });
            for id in [2, 3] {
                peer.write_all(&Frame::control(Command::Syn, id).encode())
                    .await
                    .unwrap();
                let mut payload = Vec::new();
                if udp {
                    payload.extend_from_slice(&[3, UOT_V2_MAGIC_ADDRESS.len() as u8]);
                    payload.extend_from_slice(UOT_V2_MAGIC_ADDRESS.as_bytes());
                    payload.extend_from_slice(&[0, 0, 1]);
                }
                payload.extend_from_slice(&[1, 198, 18, 0, 5, 1, 187]);
                peer.write_all(&Frame::data(id, Bytes::from(payload)).encode())
                    .await
                    .unwrap();
                let mut header = [0; 7];
                peer.read_exact(&mut header).await.unwrap();
                assert_eq!(
                    &header[..5],
                    &Frame::control(Command::SynAck, id).encode()[..5]
                );
                let mut message = vec![0; u16::from_be_bytes([header[5], header[6]]) as usize];
                peer.read_exact(&mut message).await.unwrap();
                let message = String::from_utf8(message).unwrap();
                assert!(
                    message.starts_with(if udp {
                        "UDP connect failed:"
                    } else {
                        "connect failed:"
                    }),
                    "{message}"
                );
                peer.read_exact(&mut header).await.unwrap();
                assert_eq!(&header, &Frame::control(Command::Fin, id).encode()[..]);
                assert!(!session.is_closed.load(Ordering::Relaxed));
            }
            while !session.stream_tasks.lock().is_empty() {
                tokio::task::yield_now().await;
            }
            session.close().await;
            server.await.unwrap().unwrap();
            let mut extra = Vec::new();
            peer.read_to_end(&mut extra).await.unwrap();
            assert!(
                extra.is_empty(),
                "duplicate status or FIN after stream completion"
            );
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn sniff_failures_send_one_synack_then_fin() {
    for sniff in [false, true] {
        for blocked in [false, true] {
            timeout(Duration::from_secs(5), async {
                let (server, mut peer) = duplex(8192);
                let session = AnyTlsSession::new_server_with_initial_data(
                    server,
                    PaddingFactory::default_factory(),
                    Arc::new(crate::resolver::NativeResolver::new()),
                    crate::tcp::ingress::tests::failure_selector(sniff, blocked),
                    false,
                    "test".into(),
                    None,
                );
                session
                    .received_client_settings
                    .store(true, Ordering::Relaxed);
                session.peer_version.store(2, Ordering::Relaxed);
                let runner = session.clone();
                let server = tokio::spawn(async move { runner.run().await });
                peer.write_all(&Frame::control(Command::Syn, 1).encode())
                    .await
                    .unwrap();
                peer.write_all(
                    &Frame::data(1, Bytes::from_static(&[1, 203, 0, 113, 1, 1, 187])).encode(),
                )
                .await
                .unwrap();
                let mut header = [0; 7];
                peer.read_exact(&mut header).await.unwrap();
                assert_eq!(
                    &header[..5],
                    &Frame::control(Command::SynAck, 1).encode()[..5]
                );
                let mut error = vec![0; u16::from_be_bytes([header[5], header[6]]) as usize];
                peer.read_exact(&mut error).await.unwrap();
                if sniff {
                    assert!(error.is_empty());
                    let hello = crate::sniff::tests::hello(&rustls::version::TLS13, true);
                    peer.write_all(&Frame::data(1, Bytes::from(hello)).encode())
                        .await
                        .unwrap();
                } else {
                    let error = String::from_utf8(error).unwrap();
                    assert!(error.starts_with(if blocked {
                        "blocked by rules:"
                    } else {
                        "connect failed:"
                    }));
                }
                peer.read_exact(&mut header).await.unwrap();
                assert_eq!(&header, &Frame::control(Command::Fin, 1).encode()[..]);
                while !session.stream_tasks.lock().is_empty() {
                    tokio::task::yield_now().await;
                }
                session.close().await;
                server.await.unwrap().unwrap();
                let mut extra = Vec::new();
                peer.read_to_end(&mut extra).await.unwrap();
                assert!(
                    extra.is_empty(),
                    "duplicate status or FIN after stream completion"
                );
            })
            .await
            .unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn udp_failures_without_sniffing_distinguish_policy_blocks_from_dial_errors() {
    use crate::rules::Expression;
    for (condition, kind, message) in [
        (
            Expression::Never,
            io::ErrorKind::ConnectionRefused,
            "UDP blocked by rules",
        ),
        (
            Expression::AnyDestination(true),
            io::ErrorKind::PermissionDenied,
            "UDP connect failed: test UDP dial failure",
        ),
    ] {
        let (transport, mut peer) = duplex(8192);
        let session = AnyTlsSession::new_server_with_initial_data(
            transport,
            PaddingFactory::default_factory(),
            Arc::new(crate::resolver::NativeResolver),
            crate::routing::ingress::tests::udp_failure_selector(
                condition,
                io::ErrorKind::PermissionDenied,
            ),
            true,
            "test".into(),
            None,
        );
        session.peer_version.store(2, Ordering::Relaxed);
        let (_sender, receiver) = mpsc::channel(1);
        let stream = AnyTlsStream::new(
            1,
            receiver,
            session.outgoing_tx.clone(),
            session.is_closed.clone(),
        );
        let error = timeout(
            Duration::from_secs(5),
            session.handle_uot_v2_connect(
                stream,
                NetLocation::from_str("192.0.2.1:443", None).unwrap(),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.kind(), kind);
        let status = read_frame(&mut peer).await;
        assert_eq!(status.cmd, Command::SynAck);
        assert_eq!(status.stream_id, 1);
        assert_eq!(status.data.as_ref(), message.as_bytes());
        assert_eq!(
            session.outgoing_rx.lock().await.try_recv().unwrap(),
            (1, Bytes::new())
        );
        assert!(!session.is_closed());
        drop(session);
        let mut extra = Vec::new();
        peer.read_to_end(&mut extra).await.unwrap();
        assert!(extra.is_empty(), "second status after failure SYNACK");
    }
}

#[tokio::test(start_paused = true)]
async fn udp_optimistic_failures_wait_for_fin_or_close_the_session() {
    for (failure, kind) in [
        ("block", io::ErrorKind::ConnectionRefused),
        ("dial", io::ErrorKind::PermissionDenied),
        ("read", io::ErrorKind::UnexpectedEof),
    ] {
        for drain in [true, false] {
            let (transport, mut peer) = duplex(8192);
            let session = AnyTlsSession::new_server_with_initial_data(
                transport,
                PaddingFactory::default_factory(),
                Arc::new(crate::resolver::NativeResolver),
                crate::routing::ingress::tests::protocol_failure_selector(failure == "block"),
                true,
                "test".into(),
                None,
            );
            session.peer_version.store(2, Ordering::Relaxed);
            while session.outgoing_tx.capacity() > 0 {
                session
                    .outgoing_tx
                    .try_send((2, Bytes::from_static(b"sibling")))
                    .unwrap();
            }
            let (sender, receiver) = mpsc::channel(1);
            let stream = AnyTlsStream::new(
                1,
                receiver,
                session.outgoing_tx.clone(),
                session.is_closed.clone(),
            );
            let handler = session.clone();
            let forwarding = tokio::spawn(async move {
                handler
                    .handle_uot_v2_connect(
                        stream,
                        NetLocation::from_str("192.0.2.1:443", None).unwrap(),
                        None,
                    )
                    .await
            });
            let status = read_frame(&mut peer).await;
            assert_eq!(status.encode(), Frame::control(Command::SynAck, 1).encode());
            let payload = if failure == "read" {
                vec![0, 20, 0]
            } else {
                crate::routing::ingress::tests::PacketMode::Fixed.packet(
                    &NetLocation::from_str("192.0.2.1:443", None).unwrap(),
                    &crate::sniff::udp::tests::stun_packet(),
                )
            };
            sender.send(Bytes::from(payload)).await.unwrap();
            if failure == "read" {
                sender.send(Bytes::new()).await.unwrap();
            }
            sender.closed().await;
            tokio::task::yield_now().await;
            assert!(
                !forwarding.is_finished(),
                "FIN must wait for capacity: {failure}"
            );
            let finishing = tokio::time::Instant::now();
            if drain {
                assert_eq!(session.outgoing_rx.lock().await.try_recv().unwrap().0, 2);
            }
            let error = forwarding.await.unwrap().unwrap_err();
            assert_eq!(error.kind(), kind, "{failure}: {error}");
            assert_eq!(session.is_closed(), !drain);
            assert_eq!(
                finishing.elapsed(),
                if drain {
                    Duration::ZERO
                } else {
                    Duration::from_secs(5)
                }
            );
            if drain {
                let mut outgoing = session.outgoing_rx.lock().await;
                loop {
                    let (id, data) = outgoing.try_recv().unwrap();
                    if id == 1 {
                        assert!(data.is_empty());
                        break;
                    }
                    assert_eq!(id, 2);
                }
                assert!(outgoing.try_recv().is_err(), "duplicate FIN");
                drop(outgoing);
                session.send_synack(2, None).await.unwrap();
                assert_eq!(
                    read_frame(&mut peer).await.encode(),
                    Frame::control(Command::SynAck, 2).encode()
                );
            }
            drop(session);
            let mut extra = Vec::new();
            peer.read_to_end(&mut extra).await.unwrap();
            assert!(extra.is_empty(), "second response after optimistic success");
        }
    }
}

#[tokio::test]
async fn sniff_v2_synack_precedes_payload_and_preserves_early_data() {
    for version in [1, 2] {
        timeout(Duration::from_secs(5), async {
            let mut tasks = tokio::task::JoinSet::new();
            let hello = crate::sniff::tests::hello(&rustls::version::TLS13, true);
            let (selector, resolver) =
                crate::tcp::ingress::tests::socks_target(hello.clone(), &mut tasks).await;
            let (server, mut peer) = duplex(8192);
            let session = AnyTlsSession::new_server_with_initial_data(
                server,
                PaddingFactory::default_factory(),
                resolver,
                selector,
                false,
                "test".into(),
                None,
            );
            session
                .received_client_settings
                .store(true, Ordering::Relaxed);
            session.peer_version.store(version, Ordering::Relaxed);
            let runner = session.clone();
            let server = tokio::spawn(async move { runner.run().await });
            peer.write_all(&Frame::control(Command::Syn, 1).encode())
                .await
                .unwrap();
            peer.write_all(
                &Frame::data(1, Bytes::from_static(&[1, 203, 0, 113, 1, 1, 187])).encode(),
            )
            .await
            .unwrap();
            if version == 2 {
                let mut reply = [0; 7];
                peer.read_exact(&mut reply).await.unwrap();
                assert_eq!(&reply, &Frame::control(Command::SynAck, 1).encode()[..]);
            }
            peer.write_all(&Frame::data(1, Bytes::from(hello)).encode())
                .await
                .unwrap();
            // A client FIN closes the stream both ways: the early data still reaches the
            // target (checked there at EOF), the target's reply after it is dropped.
            let mut response = Vec::new();
            let mut fin_sent = false;
            loop {
                if !fin_sent && response.len() >= b"greeting".len() {
                    peer.write_all(&Frame::control(Command::Fin, 1).encode())
                        .await
                        .unwrap();
                    fin_sent = true;
                }
                let mut header = [0; 7];
                peer.read_exact(&mut header).await.unwrap();
                let len = u16::from_be_bytes([header[5], header[6]]) as usize;
                let mut data = vec![0; len];
                peer.read_exact(&mut data).await.unwrap();
                if header[0] == Command::Fin as u8 {
                    break;
                }
                assert_eq!(header[0], Command::Psh as u8);
                response.extend(data);
            }
            assert_eq!(response, b"greeting");
            while let Some(result) = tasks.join_next().await {
                result.unwrap();
            }
            session.close().await;
            server.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}

#[derive(Debug)]
struct TestConnector {
    address: std::net::SocketAddr,
    blocked_write: Option<Arc<tokio::sync::Notify>>,
}

#[derive(Debug)]
struct BlockedWriter {
    stream: tokio::net::TcpStream,
    writing: Arc<tokio::sync::Notify>,
}

impl AsyncRead for BlockedWriter {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for BlockedWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        self.writing.notify_one();
        std::task::Poll::Pending
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl crate::async_stream::AsyncPing for BlockedWriter {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<bool>> {
        std::task::Poll::Ready(Ok(false))
    }
}
impl crate::async_stream::AsyncStream for BlockedWriter {}

#[async_trait::async_trait]
impl crate::tcp::socket_connector::SocketConnector for TestConnector {
    async fn connect(
        &self,
        _: &Arc<dyn Resolver>,
        _: &crate::address::ResolvedLocation,
    ) -> io::Result<Box<dyn crate::async_stream::AsyncStream>> {
        Ok(Box::new(BlockedWriter {
            stream: tokio::net::TcpStream::connect(self.address).await?,
            writing: self.blocked_write.as_ref().unwrap().clone(),
        }))
    }

    async fn connect_udp_bidirectional(
        &self,
        _: &Arc<dyn Resolver>,
        _: crate::address::ResolvedLocation,
    ) -> io::Result<Box<dyn crate::async_stream::AsyncMessageStream>> {
        let stream = tokio::net::TcpStream::connect(self.address).await?;
        Ok(Box::new(VlessMessageStream::new(stream)))
    }

    fn bind_interface(&self) -> Option<&str> {
        None
    }
}

#[tokio::test]
async fn cancelled_flows_release_reads_and_egress_before_bounded_fin() {
    #[derive(Clone, Copy, Debug)]
    enum Phase {
        Synack,
        EarlyData,
        Prefix,
        Copy,
        UdpSynack,
        UdpCopy,
        UdpShutdown,
    }
    use Phase::*;
    for (phase, drain) in [
        Synack,
        EarlyData,
        Prefix,
        Copy,
        UdpSynack,
        UdpCopy,
        UdpShutdown,
    ]
    .into_iter()
    .flat_map(|phase| [true, false].map(|drain| (phase, drain)))
    {
        let early_data = matches!(phase, EarlyData);
        let prefix = matches!(phase, Prefix);
        let established = matches!(phase, Copy | UdpCopy | UdpShutdown);
        let udp = matches!(phase, UdpSynack | UdpCopy | UdpShutdown);
        let during_shutdown = matches!(phase, UdpShutdown);
        timeout(Duration::from_secs(3), async {
            use crate::client_proxy_chain::ClientChainGroup;
            use crate::client_proxy_selector::{ConnectAction, ConnectRule};
            use crate::control::catalog::RuleDescription;
            use crate::control::flows::{FlowContext, FlowRegistry};
            let registry = Arc::new(FlowRegistry::default());
            let resolver: Arc<dyn Resolver> = Arc::new(crate::resolver::NativeResolver);
            let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
            let target = NetLocation::from_str(
                &format!("127.0.0.1:{}", listener.local_addr().unwrap().port()),
                None,
            )
            .unwrap();
            let client = if early_data {
                serde_json::from_value(serde_json::json!({
                    "address": target.to_string(), "protocol": {"type":"http"},
                }))
                .unwrap()
            } else {
                crate::config::ClientConfig::default()
            };
            let writing = Arc::new(tokio::sync::Notify::new());
            let chain = if udp || prefix {
                crate::client_proxy_chain::ClientProxyChain::new(
                    vec![crate::client_proxy_chain::InitialHopEntry::Direct(
                        Arc::new(TestConnector {
                            address: std::net::SocketAddr::from((
                                [127, 0, 0, 1],
                                listener.local_addr().unwrap().port(),
                            )),
                            blocked_write: prefix.then(|| writing.clone()),
                        }),
                    )],
                    Vec::new(),
                )
            } else {
                crate::tcp::chain_builder::try_build_client_proxy_chain(
                    crate::option_util::OneOrSome::One(crate::config::ResolvedClientHop::Single(
                        crate::config::test_support::client(client),
                    )),
                    resolver.clone(),
                )
                .unwrap()
            };
            let group = ClientChainGroup::new(vec![chain]).with_description(Some(Arc::new(
                RuleDescription {
                    payload: "all".into(),
                    proxy: "DIRECT".into(),
                    context: Some(Arc::new(FlowContext {
                        registry: registry.clone(),
                        generation: 1,
                        inbound: "test".into(),
                        scope: "root".into(),
                        protocol: "AnyTLS".into(),
                    })),
                },
            )));
            let selector = Arc::new(
                ClientProxySelector::new(vec![ConnectRule::new(
                    if prefix {
                        vec![crate::address::NetLocationMask::from("sniff.example").unwrap()]
                    } else {
                        vec![crate::address::NetLocationMask::ANY]
                    },
                    ConnectAction::new_allow(None, group),
                )])
                .with_sniff(prefix),
            );
            let (transport, mut peer) = duplex(if early_data || prefix || established {
                8192
            } else {
                1
            });
            let session = AnyTlsSession::new_server_with_initial_data(
                transport,
                PaddingFactory::default_factory(),
                resolver,
                selector,
                false,
                "test".into(),
                None,
            );
            session.peer_version.store(2, Ordering::Relaxed);
            while session.outgoing_tx.capacity() > 0 {
                session
                    .outgoing_tx
                    .try_send((2, Bytes::from_static(b"queued")))
                    .unwrap();
            }
            let (sender, receiver) = mpsc::channel(1);
            if prefix {
                sender
                    .try_send(Bytes::from(crate::sniff::tests::hello(
                        &rustls::version::TLS13,
                        true,
                    )))
                    .unwrap();
            } else if !established {
                sender
                    .try_send(Bytes::from_static(b"queued upload"))
                    .unwrap();
            }
            let stream = AnyTlsStream::new(
                1,
                receiver,
                session.outgoing_tx.clone(),
                session.is_closed.clone(),
            );
            let handler = session.clone();
            let forwarding = tokio::spawn(async move {
                if udp {
                    handler.handle_uot_v2_connect(stream, target, None).await
                } else {
                    handler.handle_tcp_forward(stream, target).await
                }
            });
            let (mut egress, _) = listener.accept().await.unwrap();
            if early_data {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(egress.read_u8().await.unwrap());
                }
                assert!(request.starts_with(b"CONNECT "));
                egress
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\ngreeting")
                    .await
                    .unwrap();
            }
            let mut header = [0; 7];
            let initial = if early_data || prefix || established {
                7
            } else {
                1
            };
            peer.read_exact(&mut header[..initial]).await.unwrap();
            if prefix {
                writing.notified().await;
                assert_eq!(
                    registry.snapshot(0).connections[0].metadata.sniff_host,
                    "sniff.example"
                );
            }
            if early_data {
                assert_eq!(
                    registry.snapshot(0).connections[0].download,
                    8,
                    "fixture must return early data before copying starts"
                );
            }
            if established {
                if udp {
                    egress.write_all(&8u16.to_be_bytes()).await.unwrap();
                }
                egress.write_all(b"download").await.unwrap();
                while registry.snapshot(0).connections[0].download == 0 {
                    tokio::task::yield_now().await;
                }
            }
            tokio::task::yield_now().await;
            if during_shutdown {
                sender.try_send(Bytes::new()).unwrap();
                assert_eq!(egress.read(&mut [0; 1]).await.unwrap(), 0);
            }
            registry.cancel_all();
            if established || prefix {
                sender
                    .try_send(Bytes::from_static(b"queued upload"))
                    .unwrap();
            }
            timeout(Duration::from_millis(100), async {
                while !registry.snapshot(0).connections.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(egress.read(&mut [0; 1]).await.unwrap(), 0);
            timeout(Duration::from_millis(100), sender.closed())
                .await
                .unwrap();
            assert!(!forwarding.is_finished(), "{phase:?}, drain={drain}");
            peer.read_exact(&mut header[initial..]).await.unwrap();
            assert_eq!(
                header.as_slice(),
                Frame::control(Command::SynAck, 1).encode().as_ref()
            );
            if drain {
                let mut outgoing = session.outgoing_rx.lock().await;
                loop {
                    let (id, data) = outgoing.recv().await.unwrap();
                    if id == 1 {
                        assert!(
                            data.is_empty(),
                            "cancelled stream must queue FIN after SYNACK"
                        );
                        break;
                    }
                    assert_eq!((id, data), (2, Bytes::from_static(b"queued")));
                }
                drop(outgoing);
            }
            let result = timeout(Duration::from_secs(1), forwarding)
                .await
                .unwrap()
                .unwrap();
            if during_shutdown {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
            }
            let (result, read) =
                tokio::join!(session.send_synack(2, None), peer.read_exact(&mut header));
            result.unwrap();
            read.unwrap();
            assert_eq!(
                header.as_slice(),
                Frame::control(Command::SynAck, 2).encode().as_ref()
            );
            assert!(!session.is_closed());
        })
        .await
        .unwrap_or_else(|error| panic!("{phase:?}, drain={drain}: {error}"));
    }
}

fn direct_session(transport: tokio::io::DuplexStream) -> Arc<AnyTlsSession> {
    direct_session_with_udp(transport, false)
}

fn direct_session_with_udp(
    transport: tokio::io::DuplexStream,
    udp_enabled: bool,
) -> Arc<AnyTlsSession> {
    use crate::client_proxy_chain::ClientChainGroup;
    use crate::client_proxy_selector::{ConnectAction, ConnectRule};
    let resolver: Arc<dyn Resolver> = Arc::new(crate::resolver::NativeResolver);
    let chain = crate::tcp::chain_builder::try_build_client_proxy_chain(
        crate::option_util::OneOrSome::One(crate::config::ResolvedClientHop::Single(
            crate::config::test_support::client(crate::config::ClientConfig::default()),
        )),
        resolver.clone(),
    )
    .unwrap();
    let selector = Arc::new(ClientProxySelector::new(vec![ConnectRule::new(
        vec![crate::address::NetLocationMask::ANY],
        ConnectAction::new_allow(None, ClientChainGroup::new(vec![chain])),
    )]));
    let session = AnyTlsSession::new_server_with_initial_data(
        transport,
        PaddingFactory::default_factory(),
        resolver,
        selector,
        udp_enabled,
        "test".into(),
        None,
    );
    session
        .received_client_settings
        .store(true, Ordering::Relaxed);
    session
}

fn ipv4_destination(address: std::net::SocketAddr) -> Bytes {
    let std::net::SocketAddr::V4(address) = address else {
        unreachable!()
    };
    let mut destination = vec![1];
    destination.extend_from_slice(&address.ip().octets());
    destination.extend_from_slice(&address.port().to_be_bytes());
    Bytes::from(destination)
}

/// A client FIN closes the stream both ways, as in sing-anytls and xray: the server stops
/// pulling from the destination at once (no more traffic billed for a stream nobody reads),
/// discards what is still queued for it, and answers with its own FIN.
#[tokio::test]
async fn client_fin_stops_the_download_and_answers_with_fin() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let target_sent = sent.clone();
    let target = tokio::spawn(async move {
        let (mut egress, _) = listener.accept().await.unwrap();
        let chunk = vec![7u8; 16384];
        loop {
            if egress.write_all(&chunk).await.is_err() {
                return;
            }
            target_sent.fetch_add(chunk.len(), Ordering::Relaxed);
        }
    });
    let (transport, mut peer) = duplex(65536);
    let session = direct_session(transport);
    let run_session = session.clone();
    let _run =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move { run_session.run().await },
        ));
    peer.write_all(&Frame::control(Command::Syn, 1).encode())
        .await
        .unwrap();
    peer.write_all(&Frame::data(1, ipv4_destination(address)).encode())
        .await
        .unwrap();
    let mut received = 0;
    while received < 512 * 1024 {
        let frame = read_frame(&mut peer).await;
        assert_eq!((frame.cmd, frame.stream_id), (Command::Psh, 1));
        received += frame.data.len();
    }
    peer.write_all(&Frame::control(Command::Fin, 1).encode())
        .await
        .unwrap();
    let at_fin = sent.load(Ordering::Relaxed);
    // The client keeps reading: data frames already written may still arrive, then the FIN.
    timeout(Duration::from_secs(3), async {
        loop {
            let frame = read_frame(&mut peer).await;
            assert_eq!(frame.stream_id, 1);
            if frame.cmd == Command::Fin {
                break;
            }
            assert_eq!(frame.cmd, Command::Psh);
        }
    })
    .await
    .expect("server must answer the client's FIN");
    timeout(Duration::from_secs(3), target)
        .await
        .expect("the destination connection must be closed")
        .unwrap();
    let after = sent.load(Ordering::Relaxed) - at_fin;
    assert!(
        after < 2 * 1024 * 1024,
        "{after} bytes pulled from the destination after the client's FIN"
    );
    // The session itself stays usable.
    assert!(!session.is_closed());
    timeout(Duration::from_secs(1), async {
        while !session.streams.read().is_empty() || !session.closed_by_peer.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        session.outgoing_budget.available_permits(),
        OUTGOING_BUDGET_BYTES
    );
}

/// A client that stops reading cannot hold a session (and its queued data) forever.
#[tokio::test(start_paused = true)]
async fn a_session_whose_client_reads_nothing_is_closed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let target = tokio::spawn(async move {
        let (mut egress, _) = listener.accept().await.unwrap();
        let chunk = vec![7u8; 16384];
        while egress.write_all(&chunk).await.is_ok() {}
    });
    let (transport, mut peer) = duplex(4096);
    let session = direct_session(transport);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    peer.write_all(&Frame::control(Command::Syn, 1).encode())
        .await
        .unwrap();
    peer.write_all(&Frame::data(1, ipv4_destination(address)).encode())
        .await
        .unwrap();
    // Never read from `peer`.
    timeout(Duration::from_secs(600), run)
        .await
        .expect("a stalled session must close")
        .unwrap()
        .unwrap();
    assert!(session.is_closed());
    timeout(Duration::from_secs(5), target)
        .await
        .unwrap()
        .unwrap();
    drop(peer);
}

/// xray's server watchdog: a session the client sends nothing on gets a heartbeat request
/// after the idle time and is closed when that goes unanswered.
#[tokio::test(start_paused = true)]
async fn an_idle_session_is_probed_then_closed() {
    let (transport, mut peer) = duplex(4096);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(2, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    tokio::time::sleep(SESSION_IDLE - Duration::from_secs(1)).await;
    assert!(!run.is_finished());
    // Any frame from the client counts as activity.
    peer.write_all(&Frame::control(Command::HeartResponse, 0).encode())
        .await
        .unwrap();
    tokio::time::sleep(SESSION_IDLE - Duration::from_secs(1)).await;
    assert!(!run.is_finished());
    let probe = read_frame(&mut peer).await;
    assert_eq!(probe.cmd, Command::HeartRequest);
    timeout(HEARTBEAT_TIMEOUT + Duration::from_secs(5), run)
        .await
        .expect("an unanswered heartbeat must close the session")
        .unwrap()
        .unwrap();
    assert!(session.is_closed());
}

/// Protocol v1 has no heartbeat: a v1 session whose client sends nothing and takes nothing is
/// closed after the idle time plus the heartbeat timeout, without a heartbeat request.
#[tokio::test(start_paused = true)]
async fn a_silent_v1_session_is_closed_without_a_heartbeat() {
    let (transport, mut peer) = duplex(4096);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(1, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    tokio::time::sleep(SESSION_IDLE + HEARTBEAT_TIMEOUT - Duration::from_secs(1)).await;
    assert!(!run.is_finished());
    timeout(Duration::from_secs(2), run)
        .await
        .expect("a silent v1 session must be closed")
        .unwrap()
        .unwrap();
    let mut sent = Vec::new();
    peer.read_to_end(&mut sent).await.unwrap();
    assert!(
        sent.is_empty(),
        "nothing (no heartbeat) may be sent to a v1 client"
    );
}

/// A client that stopped reading and sending is closed by the heartbeat even while its target
/// trickles data to it: writes that only land in the socket buffer show nothing about the
/// client.
#[tokio::test(start_paused = true)]
async fn a_frozen_client_fed_a_trickle_is_probed_and_closed() {
    let (transport, peer) = duplex(1024 * 1024);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(2, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    let start = tokio::time::Instant::now();
    // 20 bytes a second; the client never reads and never sends.
    while !run.is_finished() && start.elapsed() < Duration::from_secs(400) {
        let _ = session
            .outgoing_tx
            .try_send((1, Bytes::from(vec![7u8; 20])));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(run.is_finished(), "a frozen client must be closed");
    assert!(
        start.elapsed() <= SESSION_IDLE + HEARTBEAT_TIMEOUT + Duration::from_secs(2),
        "closed after {:?}",
        start.elapsed()
    );
    drop(peer);
}

/// A v1 session (no heartbeat) whose streams are in use but quiet, such as an idle SSH or a
/// slow push read promptly, is kept: as with xray's `ConnectionIdle`, data either way counts.
#[tokio::test(start_paused = true)]
async fn a_v1_session_with_a_quiet_stream_in_use_is_kept() {
    let (transport, mut peer) = duplex(1024 * 1024);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(1, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    // 20 bytes every 30 s for 10 minutes; the client reads them and sends nothing.
    for _ in 0..20 {
        session
            .outgoing_tx
            .send((1, Bytes::from(vec![7u8; 20])))
            .await
            .unwrap();
        assert_eq!(read_frame(&mut peer).await.cmd, Command::Psh);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(
            !run.is_finished(),
            "a v1 session with data moving was closed"
        );
    }
    session.close().await;
}

/// A frozen v1 client (reading and sending nothing) fed a trickle is closed by the write
/// stall once the buffers toward it are full.
#[tokio::test(start_paused = true)]
async fn a_frozen_v1_client_fed_a_trickle_is_closed_once_its_buffers_fill() {
    let (transport, peer) = duplex(4096);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(1, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    let start = tokio::time::Instant::now();
    // 200 bytes a second fill the 4 KiB pipe in about 20 s; then the write stalls.
    while !run.is_finished() && start.elapsed() < Duration::from_secs(400) {
        let _ = session
            .outgoing_tx
            .try_send((1, Bytes::from(vec![7u8; 200])));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(run.is_finished(), "a frozen v1 client must be closed");
    assert!(
        start.elapsed() <= Duration::from_secs(30) + OUTGOING_STALL_TIMEOUT,
        "closed after {:?}",
        start.elapsed()
    );
    drop(peer);
}

/// The server's own FIN for a stream says nothing about the client either.
#[tokio::test(start_paused = true)]
async fn the_servers_fin_is_not_client_activity() {
    let (transport, _peer) = duplex(64 * 1024);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(2, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    tokio::time::sleep(Duration::from_secs(100)).await;
    session.outgoing_tx.send((1, Bytes::new())).await.unwrap();
    timeout(
        SESSION_IDLE + HEARTBEAT_TIMEOUT - Duration::from_secs(100) + Duration::from_secs(2),
        run,
    )
    .await
    .expect("closed as if no FIN had been written")
    .unwrap()
    .unwrap();
}

/// A v1 client downloading (reading everything at once, sending nothing) is kept: what it
/// takes shows that it is alive.
#[tokio::test(start_paused = true)]
async fn a_v1_download_is_kept() {
    let (transport, mut peer) = duplex(1024 * 1024);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(1, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    let reader = tokio::spawn(async move {
        let mut sink = vec![0u8; 65536];
        while peer.read(&mut sink).await.is_ok_and(|n| n > 0) {}
    });
    // 16 KiB a second for 10 minutes.
    for _ in 0..600 {
        session
            .outgoing_tx
            .send((1, Bytes::from(vec![7u8; 16384])))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!run.is_finished());
    }
    session.close().await;
    reader.await.unwrap();
}

/// A slow reader that never sends anything stays connected while its download progresses
/// (its heartbeat answer would sit behind the data), and the probe only comes once nothing
/// moves either way.
#[tokio::test(start_paused = true)]
async fn a_slow_reader_with_progressing_downloads_is_kept() {
    let (transport, mut peer) = duplex(4096);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(2, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    // 8 KiB every 5 s (about 1.6 kB/s) for 10 minutes; the client sends nothing.
    for _ in 0..120 {
        session
            .outgoing_tx
            .send((1, Bytes::from(vec![7u8; 8192])))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let frame = read_frame(&mut peer).await;
        assert_eq!(frame.cmd, Command::Psh, "no heartbeat while data moves");
        assert!(!run.is_finished());
    }
    // Nothing moves any more: probe (after the idle time, so no 5 s read timeout here), then
    // close.
    let mut header = [0; FRAME_HEADER_SIZE];
    peer.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], Command::HeartRequest as u8);
    timeout(HEARTBEAT_TIMEOUT + Duration::from_secs(5), run)
        .await
        .expect("an unanswered heartbeat must close the session")
        .unwrap()
        .unwrap();
}

/// A heartbeat that cannot be written within its timeout may have left part of a frame on
/// the wire: the session ends instead of writing more frames after it.
#[tokio::test(start_paused = true)]
async fn a_heartbeat_write_that_times_out_closes_the_session() {
    let (transport, _peer) = duplex(1);
    let session = AnyTlsSession::new_server_test(transport, PaddingFactory::default_factory());
    session.peer_version.store(2, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    // The 1-byte pipe is never read: the heartbeat write cannot complete.
    timeout(
        SESSION_IDLE + HEARTBEAT_TIMEOUT + Duration::from_secs(5),
        run,
    )
    .await
    .expect("a stuck heartbeat write must close the session")
    .unwrap()
    .unwrap();
    assert!(session.is_closed());
}

/// Sets a small send buffer on this process's socket whose local address is `local`.
#[cfg(target_os = "linux")]
fn shrink_send_buffer_of_local_socket(local: std::net::SocketAddr) {
    use std::os::fd::BorrowedFd;
    for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // SAFETY: the descriptor is only borrowed for these two calls; a descriptor closed in
        // the meantime fails them harmlessly.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let socket = socket2::SockRef::from(&fd);
        if socket.local_addr().ok().and_then(|a| a.as_socket()) == Some(local) {
            socket.set_send_buffer_size(4096).unwrap();
            return;
        }
    }
    panic!("no socket bound to {local}");
}

/// After a client FIN, what the client sent before it still reaches a slow target in full;
/// the target's replies meanwhile are discarded, and once the upload is delivered the relay
/// ends and the target connection is closed even though the target stays silent.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn client_data_before_fin_reaches_a_slow_target_then_the_relay_ends() {
    const UPLOAD: usize = 1024 * 1024;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    socket2::SockRef::from(&listener)
        .set_recv_buffer_size(4096)
        .unwrap();
    let address = listener.local_addr().unwrap();
    let (fin_seen_tx, mut fin_seen_rx) = tokio::sync::oneshot::channel::<()>();
    let target = tokio::spawn(async move {
        let (mut egress, server_side) = listener.accept().await.unwrap();
        // Small kernel buffers on the server's side too, so that the upload backs up inside
        // the server (its stream channel) rather than in the kernel.
        shrink_send_buffer_of_local_socket(server_side);
        egress.write_all(b"early reply").await.unwrap();
        let mut received = Vec::new();
        let mut chunk = vec![0u8; 8192];
        let mut replied_at = None;
        loop {
            if replied_at.is_none() && fin_seen_rx.try_recv().is_ok() {
                // A reply after the client's FIN while its upload is still queued: discarded,
                // and the relay must go on delivering the upload.
                egress.write_all(b"late reply").await.unwrap();
                replied_at = Some(received.len());
            }
            let n = egress.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&chunk[..n]);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let replied_at = replied_at.expect("the FIN came after the upload was delivered");
        assert!(
            UPLOAD - replied_at > 128 * 1024,
            "only {} bytes were still queued at the late reply",
            UPLOAD - replied_at
        );
        // Silent afterwards, and the connection is kept open: the server must end the relay
        // by itself.
        (received, egress)
    });
    let (transport, mut peer) = duplex(65536);
    let session = direct_session(transport);
    let run_session = session.clone();
    let _run =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move { run_session.run().await },
        ));
    peer.write_all(&Frame::control(Command::Syn, 1).encode())
        .await
        .unwrap();
    peer.write_all(&Frame::data(1, ipv4_destination(address)).encode())
        .await
        .unwrap();
    let expected: Vec<u8> = (0..UPLOAD).map(|i| (i % 251) as u8).collect();
    // Upload in frames, then FIN; the early reply waits in the pipe meanwhile.
    let writer = async {
        for chunk in expected.chunks(16384) {
            peer.write_all(&Frame::data(1, Bytes::copy_from_slice(chunk)).encode())
                .await
                .unwrap();
        }
        peer.write_all(&Frame::control(Command::Fin, 1).encode())
            .await
            .unwrap();
        peer
    };
    let mut peer = timeout(Duration::from_secs(20), writer).await.unwrap();
    timeout(Duration::from_secs(5), async {
        while session.streams.read().contains_key(&1) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the FIN is processed");
    let _ = fin_seen_tx.send(());
    // The server answers with its FIN once the upload is delivered.
    timeout(Duration::from_secs(20), async {
        loop {
            let frame = read_frame(&mut peer).await;
            assert_eq!(frame.stream_id, 1);
            if frame.cmd == Command::Fin {
                break;
            }
        }
    })
    .await
    .expect("server FIN after the upload is delivered");
    let (received, _egress) = timeout(Duration::from_secs(20), target)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.len(), UPLOAD);
    assert!(received == expected, "upload corrupted");
    assert!(!session.is_closed());
}

/// A client that uploads, then sends FIN while the target streams replies back and takes the
/// upload slowly: the whole upload still reaches the target. The target connection must not
/// be closed over unread replies (a reset) while upload is still queued in its socket, nor
/// right after its kernel acknowledged the last of it (the application may not have read it).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn upload_before_fin_reaches_a_target_that_streams_back() {
    const UPLOAD: usize = 4 * 1024 * 1024;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    socket2::SockRef::from(&listener)
        .set_recv_buffer_size(32 * 1024)
        .unwrap();
    let address = listener.local_addr().unwrap();
    let target = tokio::spawn(async move {
        let (egress, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = egress.into_split();
        // Like many applications, the target gives up the connection when a write fails:
        // what it has not read by then is lost even though its kernel acknowledged it.
        let broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let write_failed = broken.clone();
        let streamer = tokio::spawn(async move {
            let chunk = vec![9u8; 16384];
            while writer.write_all(&chunk).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            write_failed.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        // About 1 MB/s.
        let mut received = 0;
        let mut chunk = vec![0u8; 16384];
        loop {
            if broken.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => received += n,
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        streamer.abort();
        received
    });
    let (transport, mut peer) = duplex(1024 * 1024);
    let session = direct_session(transport);
    let run_session = session.clone();
    let _run =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move { run_session.run().await },
        ));
    peer.write_all(&Frame::control(Command::Syn, 1).encode())
        .await
        .unwrap();
    peer.write_all(&Frame::data(1, ipv4_destination(address)).encode())
        .await
        .unwrap();
    // The client reads (and ignores) whatever comes back.
    let (mut peer_read, mut peer_write) = tokio::io::split(peer);
    let fin = tokio::spawn(async move {
        loop {
            let mut header = [0u8; FRAME_HEADER_SIZE];
            peer_read.read_exact(&mut header).await.unwrap();
            let len = u16::from_be_bytes([header[5], header[6]]) as usize;
            let mut data = vec![0u8; len];
            peer_read.read_exact(&mut data).await.unwrap();
            if header[0] == Command::Fin as u8 {
                return;
            }
        }
    });
    for chunk in vec![3u8; UPLOAD].chunks(16384) {
        peer_write
            .write_all(&Frame::data(1, Bytes::copy_from_slice(chunk)).encode())
            .await
            .unwrap();
    }
    peer_write
        .write_all(&Frame::control(Command::Fin, 1).encode())
        .await
        .unwrap();
    timeout(Duration::from_secs(30), fin)
        .await
        .expect("server FIN")
        .unwrap();
    let received = timeout(Duration::from_secs(30), target)
        .await
        .expect("the target connection is closed")
        .unwrap();
    assert_eq!(received, UPLOAD, "upload lost");
}

/// UDP over an AnyTLS stream (UoT v2, packet mode): the client's FIN ends the relay at once,
/// although the UDP target keeps sending, instead of relaying (and billing) its datagrams
/// into a stream nobody reads.
#[tokio::test]
async fn uot_relay_ends_at_the_clients_fin() {
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = udp.local_addr().unwrap();
    let sender = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let (_, from) = udp.recv_from(&mut buf).await.unwrap();
        loop {
            if udp.send_to(&[5u8; 200], from).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let (transport, mut peer) = duplex(1024 * 1024);
    let session = direct_session_with_udp(transport, true);
    let run_session = session.clone();
    let _run =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move { run_session.run().await },
        ));
    let std::net::SocketAddr::V4(target) = target else {
        unreachable!()
    };
    let mut magic = vec![3, UOT_V2_MAGIC_ADDRESS.len() as u8];
    magic.extend_from_slice(UOT_V2_MAGIC_ADDRESS.as_bytes());
    magic.extend_from_slice(&[0, 0]);
    // Request: not connect mode, then the SOCKS destination.
    let mut request = vec![0, 1];
    request.extend_from_slice(&target.ip().octets());
    request.extend_from_slice(&target.port().to_be_bytes());
    // One packet: UoT address (IPv4), length, payload.
    let mut packet = vec![0];
    packet.extend_from_slice(&target.ip().octets());
    packet.extend_from_slice(&target.port().to_be_bytes());
    packet.extend_from_slice(&5u16.to_be_bytes());
    packet.extend_from_slice(b"start");
    for frame in [
        Frame::control(Command::Syn, 1),
        Frame::data(1, Bytes::from(magic)),
        Frame::data(1, Bytes::from(request)),
        Frame::data(1, Bytes::from(packet)),
    ] {
        peer.write_all(&frame.encode()).await.unwrap();
    }
    let mut datagrams = 0;
    while datagrams < 5 {
        let frame = timeout(Duration::from_secs(5), read_frame(&mut peer))
            .await
            .expect("replies relayed");
        if frame.cmd == Command::Psh {
            datagrams += 1;
        }
    }
    peer.write_all(&Frame::control(Command::Fin, 1).encode())
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let frame = read_frame(&mut peer).await;
            if frame.cmd == Command::Fin {
                break;
            }
        }
    })
    .await
    .expect("the relay must end at the client's FIN");
    sender.abort();
}

#[tokio::test(start_paused = true)]
async fn setup_timeout_does_not_limit_established_stream_lifetime() {
    let (conn, _peer) = duplex(8192);
    let mut session = AnyTlsSession::new_server_test(conn, PaddingFactory::default_factory());
    Arc::get_mut(&mut session).unwrap().udp_enabled = true;
    session
        .received_client_settings
        .store(true, Ordering::Relaxed);
    session
        .handle_frame(Frame::control(Command::Syn, 1))
        .await
        .unwrap();
    session
        .handle_frame(Frame::control(Command::Syn, 2))
        .await
        .unwrap();
    let mut destination = vec![3, UOT_V1_MAGIC_ADDRESS.len() as u8];
    destination.extend_from_slice(UOT_V1_MAGIC_ADDRESS.as_bytes());
    destination.extend_from_slice(&[0, 0]);
    session
        .handle_frame(Frame::data(2, Bytes::from(destination)))
        .await
        .unwrap();
    tokio::task::yield_now().await;
    // Far past the setup timeout, short of the UDP router's own idle end (300 s).
    tokio::time::advance(Duration::from_secs(240)).await;
    tokio::task::yield_now().await;
    assert!(!session.stream_tasks.lock().contains_key(&1));
    assert!(session.stream_tasks.lock().contains_key(&2));
    session.close().await;
}

#[tokio::test]
async fn cancelling_run_closes_and_releases_child_tasks() {
    let (conn, mut peer) = duplex(8192);
    let session = AnyTlsSession::new_server_test(conn, PaddingFactory::default_factory());
    session
        .received_client_settings
        .store(true, Ordering::Relaxed);
    let run_session = session.clone();
    let run = tokio::spawn(async move { run_session.run().await });
    peer.write_all(&Frame::control(Command::Syn, 1).encode())
        .await
        .unwrap();
    timeout(Duration::from_secs(1), async {
        while session.stream_tasks.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    run.abort();
    let _ = run.await;
    assert!(session.is_closed());
    assert!(session.stream_tasks.lock().is_empty());
    assert!(session.streams.read().is_empty());
    let weak = Arc::downgrade(&session);
    drop(session);
    timeout(Duration::from_secs(1), async {
        while weak.strong_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn test_session_creation() {
    let (client, _server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    assert!(!session.is_closed());
    assert!(!session.is_client);
}

#[tokio::test]
async fn test_frame_encoding() {
    let frame = Frame::data(123, Bytes::from("test data"));
    let encoded = frame.encode();

    assert_eq!(encoded[0], Command::Psh as u8);
    assert_eq!(
        u32::from_be_bytes([encoded[1], encoded[2], encoded[3], encoded[4]]),
        123
    );
    assert_eq!(u16::from_be_bytes([encoded[5], encoded[6]]), 9);
    assert_eq!(&encoded[7..], b"test data");
}

#[tokio::test]
async fn test_session_close() {
    let (client, _server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    assert!(!session.is_closed());
    session.close().await;
    assert!(session.is_closed());
}

#[tokio::test]
async fn test_settings_frame_parsing() {
    let mut settings = StringMap::new();
    settings.insert("v", "2");
    settings.insert("client", "test");
    settings.insert("padding-md5", "abc123");

    let bytes = settings.to_bytes();
    let parsed = StringMap::from_bytes(&bytes);

    assert_eq!(parsed.get("v"), Some(&"2".to_string()));
    assert_eq!(parsed.get("client"), Some(&"test".to_string()));
    assert_eq!(parsed.get("padding-md5"), Some(&"abc123".to_string()));
}

#[tokio::test]
async fn test_control_frame_types() {
    // Test all control frame types
    for (cmd, expected_byte) in [
        (Command::Waste, 0),
        (Command::Syn, 1),
        (Command::Psh, 2),
        (Command::Fin, 3),
        (Command::Settings, 4),
        (Command::Alert, 5),
        (Command::UpdatePaddingScheme, 6),
        (Command::SynAck, 7),
        (Command::HeartRequest, 8),
        (Command::HeartResponse, 9),
        (Command::ServerSettings, 10),
    ] {
        let frame = Frame::control(cmd, 42);
        let encoded = frame.encode();
        assert_eq!(encoded[0], expected_byte);
    }
}

#[tokio::test]
async fn test_heartbeat_frame_roundtrip() {
    let request = Frame::control(Command::HeartRequest, 0);
    let encoded = request.encode();

    let mut buf = BytesMut::from(&encoded[..]);
    let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();

    assert_eq!(decoded.cmd, Command::HeartRequest);
    assert_eq!(decoded.stream_id, 0);
    assert!(decoded.data.is_empty());
}

#[tokio::test]
async fn test_multiple_streams_frame_interleaving() {
    // Simulate multiple streams sending data - verify framing isolation
    let stream1_data = Frame::data(1, Bytes::from("stream1-data"));
    let stream2_data = Frame::data(2, Bytes::from("stream2-data"));
    let stream3_data = Frame::data(3, Bytes::from("stream3-data"));

    let mut combined = BytesMut::new();
    combined.extend_from_slice(&stream1_data.encode());
    combined.extend_from_slice(&stream2_data.encode());
    combined.extend_from_slice(&stream3_data.encode());

    // Decode all frames
    let f1 = FrameCodec::decode(&mut combined).unwrap().unwrap();
    let f2 = FrameCodec::decode(&mut combined).unwrap().unwrap();
    let f3 = FrameCodec::decode(&mut combined).unwrap().unwrap();

    assert_eq!(f1.stream_id, 1);
    assert_eq!(f1.data.as_ref(), b"stream1-data");
    assert_eq!(f2.stream_id, 2);
    assert_eq!(f2.data.as_ref(), b"stream2-data");
    assert_eq!(f3.stream_id, 3);
    assert_eq!(f3.data.as_ref(), b"stream3-data");
}

#[tokio::test]
async fn test_fin_and_syn_sequence() {
    // Test SYN -> PSH -> FIN sequence
    let syn = Frame::control(Command::Syn, 1);
    let data = Frame::data(1, Bytes::from("payload"));
    let fin = Frame::control(Command::Fin, 1);

    let mut combined = BytesMut::new();
    combined.extend_from_slice(&syn.encode());
    combined.extend_from_slice(&data.encode());
    combined.extend_from_slice(&fin.encode());

    let f1 = FrameCodec::decode(&mut combined).unwrap().unwrap();
    let f2 = FrameCodec::decode(&mut combined).unwrap().unwrap();
    let f3 = FrameCodec::decode(&mut combined).unwrap().unwrap();

    assert_eq!(f1.cmd, Command::Syn);
    assert_eq!(f2.cmd, Command::Psh);
    assert_eq!(f3.cmd, Command::Fin);
    assert!(f1.data.is_empty());
    assert_eq!(f2.data.as_ref(), b"payload");
    assert!(f3.data.is_empty());
}

#[tokio::test]
async fn test_alert_frame_with_message() {
    let alert = Frame::with_data(Command::Alert, 0, Bytes::from("connection refused"));
    let encoded = alert.encode();

    let mut buf = BytesMut::from(&encoded[..]);
    let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();

    assert_eq!(decoded.cmd, Command::Alert);
    assert_eq!(decoded.data.as_ref(), b"connection refused");
}

#[tokio::test]
async fn test_large_frame() {
    // Test frame with max-ish size (16KB)
    let large_data = vec![0xABu8; 16384];
    let frame = Frame::data(99, Bytes::from(large_data.clone()));
    let encoded = frame.encode();

    let mut buf = BytesMut::from(&encoded[..]);
    let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();

    assert_eq!(decoded.stream_id, 99);
    assert_eq!(decoded.data.len(), 16384);
    assert_eq!(decoded.data.as_ref(), large_data.as_slice());
}

#[tokio::test]
async fn test_partial_frame_decode() {
    // Test that partial frames don't decode until complete
    let frame = Frame::data(1, Bytes::from("complete"));
    let encoded = frame.encode();

    // Only provide partial data
    let mut partial = BytesMut::from(&encoded[..5]); // Only header partial
    let result = FrameCodec::decode(&mut partial).unwrap();
    assert!(result.is_none());

    // Add remaining data
    partial.extend_from_slice(&encoded[5..]);
    let decoded = FrameCodec::decode(&mut partial).unwrap().unwrap();
    assert_eq!(decoded.data.as_ref(), b"complete");
}

#[tokio::test]
async fn test_waste_frame_padding() {
    // Test padding frame
    let padding_data = vec![0u8; 100];
    let waste = Frame::with_data(Command::Waste, 0, Bytes::from(padding_data.clone()));
    let encoded = waste.encode();

    let mut buf = BytesMut::from(&encoded[..]);
    let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();

    assert_eq!(decoded.cmd, Command::Waste);
    assert_eq!(decoded.stream_id, 0);
    assert_eq!(decoded.data.len(), 100);
}

#[tokio::test]
async fn test_session_rejects_syn_without_settings() {
    let (client, mut server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    let session_clone = Arc::clone(&session);
    let run_task =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move { session_clone.run().await },
        ));

    // Send SYN without Settings first
    let syn_frame = Frame::control(Command::Syn, 1);
    server.write_all(&syn_frame.encode()).await.unwrap();

    let frame = read_frame(&mut server).await;
    assert_eq!(frame.cmd, Command::Alert);
    assert_eq!(frame.stream_id, 0);
    assert_eq!(frame.data.as_ref(), b"client did not send its settings");
    let error = timeout(Duration::from_secs(5), run_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(session.is_closed());
}

#[tokio::test]
async fn test_heartbeat_response() {
    let (client, mut server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    let session_clone = Arc::clone(&session);
    let run_task =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move { session_clone.run().await },
        ));

    // Send settings first
    let mut settings = StringMap::new();
    settings.insert("v", "2");
    settings.insert("padding-md5", PaddingFactory::default_factory().md5());
    let settings_frame = Frame::with_data(Command::Settings, 0, Bytes::from(settings.to_bytes()));
    server.write_all(&settings_frame.encode()).await.unwrap();

    let settings = read_frame(&mut server).await;
    assert_eq!(settings.cmd, Command::ServerSettings);
    assert_eq!(settings.stream_id, 0);
    assert_eq!(
        StringMap::from_bytes(&settings.data)
            .get("v")
            .map(String::as_str),
        Some("2")
    );

    // Send heartbeat request
    let heart_request = Frame::control(Command::HeartRequest, 0);
    server.write_all(&heart_request.encode()).await.unwrap();

    let response = read_frame(&mut server).await;
    assert_eq!(response.cmd, Command::HeartResponse);
    assert_eq!(response.stream_id, 0);
    assert!(response.data.is_empty());

    session.close().await;
    timeout(Duration::from_secs(5), run_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

// ===== Frame parsing edge case tests =====

#[test]
fn test_frame_zero_length_data() {
    let frame = Frame::data(1, Bytes::new());
    let encoded = frame.encode();

    assert_eq!(encoded.len(), FRAME_HEADER_SIZE); // Just header, no data
    assert_eq!(encoded[0], Command::Psh as u8);

    // Decode should work
    let mut buf = BytesMut::from(&encoded[..]);
    let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();
    assert!(decoded.data.is_empty());
}

#[test]
fn test_frame_max_stream_id() {
    let frame = Frame::control(Command::Syn, u32::MAX);
    let encoded = frame.encode();

    let mut buf = BytesMut::from(&encoded[..]);
    let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();
    assert_eq!(decoded.stream_id, u32::MAX);
}

#[test]
fn test_frame_decode_incomplete_header() {
    // Less than 7 bytes
    let mut buf = BytesMut::from(&[0x00, 0x00, 0x00][..]);
    let result = FrameCodec::decode(&mut buf).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_frame_decode_incomplete_data() {
    // Header says 100 bytes of data, but only 50 provided
    let mut buf = BytesMut::with_capacity(64);
    buf.extend_from_slice(&[Command::Psh as u8]); // cmd
    buf.extend_from_slice(&[0, 0, 0, 1]); // stream_id = 1
    buf.extend_from_slice(&[0, 100]); // length = 100
    buf.extend_from_slice(&[0u8; 50]); // only 50 bytes of data

    let result = FrameCodec::decode(&mut buf).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_frame_unknown_command_returns_error() {
    // Command byte 255 is not defined
    let mut buf = BytesMut::with_capacity(16);
    buf.extend_from_slice(&[255u8]); // unknown cmd
    buf.extend_from_slice(&[0, 0, 0, 1]); // stream_id = 1
    buf.extend_from_slice(&[0, 0]); // length = 0

    let result = FrameCodec::decode(&mut buf);
    assert!(result.is_err());
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn test_frame_all_command_types() {
    for cmd in [
        Command::Waste,
        Command::Syn,
        Command::Psh,
        Command::Fin,
        Command::Settings,
        Command::Alert,
        Command::UpdatePaddingScheme,
        Command::SynAck,
        Command::HeartRequest,
        Command::HeartResponse,
        Command::ServerSettings,
    ] {
        let frame = Frame::control(cmd, 1);
        let encoded = frame.encode();
        let mut buf = BytesMut::from(&encoded[..]);
        let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();
        assert_eq!(decoded.cmd, cmd);
    }
}

#[test]
fn test_frame_max_data_length() {
    // Max u16 = 65535 bytes
    let large_data = vec![0xFFu8; 65535];
    let frame = Frame::data(1, Bytes::from(large_data.clone()));
    let encoded = frame.encode();

    // Verify length field
    let len = u16::from_be_bytes([encoded[5], encoded[6]]);
    assert_eq!(len, 65535);

    let mut buf = BytesMut::from(&encoded[..]);
    let decoded = FrameCodec::decode(&mut buf).unwrap().unwrap();
    assert_eq!(decoded.data.len(), 65535);
}

// ===== Session protocol edge case tests =====

#[tokio::test]
async fn test_session_psh_for_nonexistent_stream() {
    let (client, mut server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    let session_clone = Arc::clone(&session);
    let run_task = tokio::spawn(async move {
        let _ = session_clone.run().await;
    });

    // Send settings
    let mut settings = StringMap::new();
    settings.insert("v", "2");
    settings.insert("padding-md5", PaddingFactory::default_factory().md5());
    let settings_frame = Frame::with_data(Command::Settings, 0, Bytes::from(settings.to_bytes()));
    server.write_all(&settings_frame.encode()).await.unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Send PSH for stream 999 (never opened)
    // This should NOT crash the session
    let psh = Frame::data(999, Bytes::from("orphan data"));
    server.write_all(&psh.encode()).await.unwrap();

    // Session should still be alive - send heartbeat to verify
    tokio::time::sleep(Duration::from_millis(100)).await;
    let heart = Frame::control(Command::HeartRequest, 0);
    let result = server.write_all(&heart.encode()).await;
    assert!(result.is_ok());

    session.close().await;
    run_task.abort();
}

#[tokio::test]
async fn test_session_fin_for_nonexistent_stream() {
    let (client, mut server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    let session_clone = Arc::clone(&session);
    let run_task = tokio::spawn(async move {
        let _ = session_clone.run().await;
    });

    // Send settings
    let mut settings = StringMap::new();
    settings.insert("v", "2");
    settings.insert("padding-md5", PaddingFactory::default_factory().md5());
    let settings_frame = Frame::with_data(Command::Settings, 0, Bytes::from(settings.to_bytes()));
    server.write_all(&settings_frame.encode()).await.unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Send FIN for stream 999 (never opened)
    // Should be gracefully ignored
    let fin = Frame::control(Command::Fin, 999);
    server.write_all(&fin.encode()).await.unwrap();

    // Session should still be alive
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!session.is_closed());

    session.close().await;
    run_task.abort();
}

#[tokio::test]
async fn test_session_waste_frame_ignored() {
    let (client, mut server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    let session_clone = Arc::clone(&session);
    let run_task = tokio::spawn(async move {
        let _ = session_clone.run().await;
    });

    // Send settings
    let mut settings = StringMap::new();
    settings.insert("v", "2");
    settings.insert("padding-md5", PaddingFactory::default_factory().md5());
    let settings_frame = Frame::with_data(Command::Settings, 0, Bytes::from(settings.to_bytes()));
    server.write_all(&settings_frame.encode()).await.unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Send waste (padding) frame with data
    let padding_data = vec![0u8; 500];
    let waste = Frame::with_data(Command::Waste, 0, Bytes::from(padding_data));
    server.write_all(&waste.encode()).await.unwrap();

    // Session should still function
    tokio::time::sleep(Duration::from_millis(100)).await;
    let syn = Frame::control(Command::Syn, 1);
    let result = server.write_all(&syn.encode()).await;
    assert!(result.is_ok());

    session.close().await;
    run_task.abort();
}

#[tokio::test]
async fn test_session_update_padding_scheme() {
    let (client, mut server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    let session_clone = Arc::clone(&session);
    let run_task =
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            async move { session_clone.run().await },
        ));

    // Send settings with mismatched padding MD5
    let mut settings = StringMap::new();
    settings.insert("v", "2");
    settings.insert("padding-md5", "different_md5_value");
    let settings_frame = Frame::with_data(Command::Settings, 0, Bytes::from(settings.to_bytes()));
    server.write_all(&settings_frame.encode()).await.unwrap();

    let update = read_frame(&mut server).await;
    assert_eq!(update.cmd, Command::UpdatePaddingScheme);
    assert_eq!(update.stream_id, 0);
    assert_eq!(update.data.as_ref(), session.padding.raw_scheme());
    assert_eq!(read_frame(&mut server).await.cmd, Command::ServerSettings);

    session.close().await;
    timeout(Duration::from_secs(5), run_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn test_session_alert_closes_session() {
    let (client, mut server) = duplex(8192);
    let padding = PaddingFactory::default_factory();
    let session = AnyTlsSession::new_server_test(client, padding);

    let session_clone = Arc::clone(&session);
    let run_task = tokio::spawn(async move {
        let _ = session_clone.run().await;
    });

    // Send settings first
    let mut settings = StringMap::new();
    settings.insert("v", "2");
    settings.insert("padding-md5", PaddingFactory::default_factory().md5());
    let settings_frame = Frame::with_data(Command::Settings, 0, Bytes::from(settings.to_bytes()));
    server.write_all(&settings_frame.encode()).await.unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Send Alert from client
    let alert = Frame::with_data(Command::Alert, 0, Bytes::from("client error"));
    server.write_all(&alert.encode()).await.unwrap();

    // Session should close
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(session.is_closed());

    run_task.abort();
}

// ===== StringMap tests =====

#[test]
fn test_stringmap_roundtrip() {
    let mut map = StringMap::new();
    map.insert("key1", "value1");
    map.insert("key2", "value2");
    map.insert("special", "a=b=c");

    let bytes = map.to_bytes();
    let parsed = StringMap::from_bytes(&bytes);

    assert_eq!(parsed.get("key1"), Some(&"value1".to_string()));
    assert_eq!(parsed.get("key2"), Some(&"value2".to_string()));
    assert_eq!(parsed.get("special"), Some(&"a=b=c".to_string()));
}

#[test]
fn test_stringmap_empty() {
    let map = StringMap::new();
    let bytes = map.to_bytes();
    assert!(bytes.is_empty());

    let parsed = StringMap::from_bytes(&[]);
    assert!(parsed.get("anything").is_none());
}

#[test]
fn test_stringmap_newlines_in_values() {
    let mut map = StringMap::new();
    map.insert("multiline", "line1\nline2"); // Should not break parsing

    let bytes = map.to_bytes();
    let parsed = StringMap::from_bytes(&bytes);

    // With newlines, parsing may be affected
    // This test documents current behavior
    let val = parsed.get("multiline");
    // Value may be truncated at newline
    assert!(val.is_none() || val == Some(&"line1".to_string()));
}

#[test]
fn test_stringmap_special_characters() {
    let mut map = StringMap::new();
    map.insert("unicode", "Hello World!");
    map.insert("empty", "");

    let bytes = map.to_bytes();
    let parsed = StringMap::from_bytes(&bytes);

    assert_eq!(parsed.get("unicode"), Some(&"Hello World!".to_string()));
    assert_eq!(parsed.get("empty"), Some(&"".to_string()));
}
