//! Table authentication of the Trojan, VMess and Shadowsocks server handlers, driven by
//! shoes' own client handlers over in-memory streams.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::limiter;
use super::panel::UserInfo;
use super::user::{UserKey, UserTable};
use crate::address::NetLocation;
use crate::async_stream::AsyncStream;
use crate::client_proxy_selector::ClientProxySelector;
use crate::resolver::{NativeResolver, Resolver};
use crate::shadowsocks::{ShadowsocksCipher, ShadowsocksTcpHandler, SsTable};
use crate::tcp::tcp_handler::{TcpClientHandler, TcpServerHandler, TcpServerSetupResult};
use crate::trojan_handler::TrojanTcpHandler;
use crate::vmess::{VmessTcpClientHandler, VmessTcpServerHandler};

const USERS: i64 = 300;

fn uuid(i: i64) -> String {
    format!("{i:08x}-1111-4111-8111-{i:012x}")
}

fn users(ids: impl IntoIterator<Item = i64>) -> Vec<UserInfo> {
    ids.into_iter()
        .map(|id| UserInfo {
            id,
            uuid: uuid(id),
            ..UserInfo::default()
        })
        .collect()
}

fn selector() -> Arc<ClientProxySelector> {
    Arc::new(ClientProxySelector::new(vec![]))
}

fn resolver() -> Arc<dyn Resolver> {
    Arc::new(NativeResolver::new())
}

fn table(tag: &str, node_type: &str, key: UserKey) -> Arc<UserTable> {
    let all = users(1..=USERS);
    limiter::add(node_type, tag, &all, Default::default());
    let table = UserTable::new(tag, key);
    assert_eq!(table.add(&all), USERS as usize);
    table
}

fn target() -> NetLocation {
    NetLocation::from_str("example.com:443", None).unwrap()
}

/// Runs a client handshake against the server handler.
async fn connect(
    server: &dyn TcpServerHandler,
    client: &dyn TcpClientHandler,
) -> (
    std::io::Result<TcpServerSetupResult>,
    Option<Box<dyn AsyncStream>>,
) {
    let (near, far) = tokio::io::duplex(1 << 16);
    let (server_result, client_result) = tokio::join!(
        server.setup_server_stream(Box::new(far)),
        client.setup_client_tcp_stream(Box::new(near), target().into()),
    );
    (server_result, client_result.ok().map(|r| r.client_stream))
}

/// Relays a little payload through an accepted connection and checks it was counted.
async fn exchange_and_count(
    table: &UserTable,
    result: TcpServerSetupResult,
    mut client: Box<dyn AsyncStream>,
) -> i64 {
    let TcpServerSetupResult::TcpForward {
        remote_location,
        mut stream,
        initial_remote_data,
        connection_success_response,
        ..
    } = result
    else {
        panic!("TCP forwarding expected");
    };
    assert_eq!(remote_location, target());
    if let Some(response) = connection_success_response {
        stream.write_all(&response).await.unwrap();
        stream.flush().await.unwrap();
    }
    client.write_all(b"hello").await.unwrap();
    client.flush().await.unwrap();
    let mut up = initial_remote_data.map(|d| d.to_vec()).unwrap_or_default();
    while up.len() < 5 {
        let mut buf = [0u8; 16];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0);
        up.extend_from_slice(&buf[..n]);
    }
    assert_eq!(up, b"hello");
    stream.write_all(b"world!").await.unwrap();
    stream.flush().await.unwrap();
    let mut down = [0u8; 6];
    client.read_exact(&mut down).await.unwrap();
    assert_eq!(&down, b"world!");
    let traffic = table.traffic(0);
    assert_eq!(traffic.len(), 1);
    assert_eq!((traffic[0].upload, traffic[0].download), (5, 6));
    traffic[0].uid
}

/// After the user is removed its connection fails and it can no longer connect.
async fn removal_closes(table: &UserTable, id: i64, result: TcpServerSetupResult) {
    let TcpServerSetupResult::TcpForward { mut stream, .. } = result else {
        panic!("TCP forwarding expected");
    };
    let read = tokio::spawn(async move { stream.read(&mut [0; 8]).await });
    tokio::task::yield_now().await;
    table.remove(&users([id]));
    let error = read.await.unwrap().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
}

#[tokio::test]
async fn trojan_users_are_found_by_password_hash() {
    let tag = "proto-trojan";
    let table = table(tag, "trojan", UserKey::TrojanSha224);
    let server = TrojanTcpHandler::with_table(table.clone(), selector(), resolver());

    let client = TrojanTcpHandler::new_client(&uuid(250), &None);
    let (result, stream) = connect(&server, &client).await;
    exchange_and_count(&table, result.unwrap(), stream.unwrap()).await;

    let stranger = TrojanTcpHandler::new_client(&uuid(USERS + 1), &None);
    assert!(connect(&server, &stranger).await.0.is_err());

    let (result, _stream) = connect(&server, &client).await;
    removal_closes(&table, 250, result.unwrap()).await;
    assert!(connect(&server, &client).await.0.is_err());
    // Other users are untouched.
    let other = TrojanTcpHandler::new_client(&uuid(1), &None);
    assert!(connect(&server, &other).await.0.is_ok());
    limiter::delete(tag);
}

#[tokio::test]
async fn trojan_udp_associate_relays_metered_packets() {
    let tag = "proto-trojan-udp";
    let table = table(tag, "trojan", UserKey::TrojanSha224);
    let server = TrojanTcpHandler::with_table(table.clone(), selector(), resolver());
    let (mut client, far) = tokio::io::duplex(1 << 16);
    // hash CRLF, UDP associate, an (ignored) address, CRLF, then one packet.
    let mut request = super::user::trojan_hash(&uuid(7)).to_vec();
    request.extend_from_slice(b"\r\n\x03\x01\x00\x00\x00\x00\x00\x00\r\n");
    request.extend_from_slice(b"\x01\x2d\x2d\x2d\x2d\x14\xe9\x00\x04\r\nping");
    client.write_all(&request).await.unwrap();
    let result = server.setup_server_stream(Box::new(far)).await.unwrap();
    let TcpServerSetupResult::MultiDirectionalUdp { mut stream, .. } = result else {
        panic!("UDP expected");
    };
    let mut data = [0u8; 64];
    let mut buf = tokio::io::ReadBuf::new(&mut data);
    let target = std::future::poll_fn(|cx| {
        std::pin::Pin::new(&mut *stream).poll_read_targeted_message(cx, &mut buf)
    })
    .await
    .unwrap();
    assert_eq!(
        target,
        NetLocation::from_str("45.45.45.45:5353", None).unwrap()
    );
    assert_eq!(buf.filled(), b"ping");
    std::future::poll_fn(|cx| {
        std::pin::Pin::new(&mut *stream).poll_write_sourced_message(cx, b"pong!", &target)
    })
    .await
    .unwrap();
    std::future::poll_fn(|cx| {
        crate::async_stream::AsyncFlushMessage::poll_flush_message(
            std::pin::Pin::new(&mut *stream),
            cx,
        )
    })
    .await
    .unwrap();
    let mut reply = [0u8; 16];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"\x01\x2d\x2d\x2d\x2d\x14\xe9\x00\x05\r\npong!");
    let traffic = table.traffic(0);
    assert_eq!((traffic[0].upload, traffic[0].download), (4, 5));
    limiter::delete(tag);
}

#[tokio::test]
async fn vmess_replay_history_is_shared_only_within_one_node() {
    let a = table("replay-a", "vmess", UserKey::Vmess);
    let b = table("replay-b", "vmess", UserKey::Vmess);
    let client = VmessTcpClientHandler::new("aes-128-gcm", &uuid(1), false).unwrap();
    let (near, mut far) = tokio::io::duplex(4096);
    drop(
        client
            .setup_client_tcp_stream(Box::new(near), target().into())
            .await
            .unwrap(),
    );
    let mut request = Vec::new();
    far.read_to_end(&mut request).await.unwrap();

    // Each TLS target constructs its own handler over the same node table.
    for (node, first) in [(&a, true), (&a, false), (&b, true), (&b, false)] {
        let handler = VmessTcpServerHandler::with_table(node.clone(), selector(), resolver());
        let (mut near, far) = tokio::io::duplex(4096);
        near.write_all(&request).await.unwrap();
        let result = handler.setup_server_stream(Box::new(far)).await;
        if first {
            result.unwrap();
        } else {
            assert_eq!(
                result.err().unwrap().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }
    limiter::delete(a.tag());
    limiter::delete(b.tag());
}

#[tokio::test]
async fn review_vmess_restart_keeps_history_by_tag() {
    let tag = "review-vmess-restart";
    let client = VmessTcpClientHandler::new("aes-128-gcm", &uuid(1), false).unwrap();
    let (near, mut far) = tokio::io::duplex(4096);
    drop(
        client
            .setup_client_tcp_stream(Box::new(near), target().into())
            .await
            .unwrap(),
    );
    let mut request = Vec::new();
    far.read_to_end(&mut request).await.unwrap();
    for first in [true, false] {
        let node = table(tag, "vmess", UserKey::Vmess);
        let handler = VmessTcpServerHandler::with_table(node, selector(), resolver());
        let (mut near, far) = tokio::io::duplex(4096);
        near.write_all(&request).await.unwrap();
        let result = handler.setup_server_stream(Box::new(far)).await;
        limiter::delete(tag);
        if first {
            result.unwrap();
        } else {
            assert_eq!(
                result.err().unwrap().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
    }
}

#[tokio::test]
async fn vmess_auth_ids_are_matched_against_every_user() {
    let tag = "proto-vmess";
    let table = table(tag, "vmess", UserKey::Vmess);
    let server = VmessTcpServerHandler::with_table(table.clone(), selector(), resolver());

    for cipher in ["aes-128-gcm", "chacha20-poly1305"] {
        let client = VmessTcpClientHandler::new(cipher, &uuid(299), false).unwrap();
        let (result, stream) = connect(&server, &client).await;
        exchange_and_count(&table, result.unwrap(), stream.unwrap()).await;
    }
    // xray's inbound knows only the two AEAD securities: `none` is an unknown security type.
    let plain = VmessTcpClientHandler::new("none", &uuid(299), false).unwrap();
    let error = connect(&server, &plain).await.0.err().unwrap();
    assert!(
        error.to_string().contains("unknown security type"),
        "{error}"
    );

    let stranger = VmessTcpClientHandler::new("aes-128-gcm", &uuid(USERS + 1), false).unwrap();
    assert!(connect(&server, &stranger).await.0.is_err());

    let client = VmessTcpClientHandler::new("aes-128-gcm", &uuid(3), false).unwrap();
    let (result, _stream) = connect(&server, &client).await;
    removal_closes(&table, 3, result.unwrap()).await;
    assert!(connect(&server, &client).await.0.is_err());
    limiter::delete(tag);
}

#[tokio::test]
async fn shadowsocks_aead_requests_are_tried_with_every_user_key() {
    for name in ["aes-128-gcm", "aes-256-gcm", "chacha20-ietf-poly1305"] {
        let tag = format!("proto-ss-{name}");
        let cipher = ShadowsocksCipher::try_from(name).unwrap();
        let table = table(
            &tag,
            "shadowsocks",
            UserKey::Shadowsocks {
                key_len: cipher.key_len(),
            },
        );
        let server = ShadowsocksTcpHandler::with_table(
            cipher,
            SsTable::Aead(table.clone()),
            selector(),
            resolver(),
        );
        let client = ShadowsocksTcpHandler::new_client(cipher, &uuid(123), false);
        let (result, stream) = connect(&server, &client).await;
        exchange_and_count(&table, result.unwrap(), stream.unwrap()).await;

        let stranger = ShadowsocksTcpHandler::new_client(cipher, &uuid(USERS + 1), false);
        assert!(connect(&server, &stranger).await.0.is_err());

        let (result, _stream) = connect(&server, &client).await;
        removal_closes(&table, 123, result.unwrap()).await;
        assert!(connect(&server, &client).await.0.is_err());
        limiter::delete(&tag);
    }
}

#[tokio::test]
async fn shadowsocks_2022_users_are_named_by_their_identity_header() {
    for (name, key_len, ipsk) in [
        ("aes-128-gcm", 16, &b"1234567890123456"[..]),
        ("aes-256-gcm", 32, &b"12345678901234567890123456789012"[..]),
    ] {
        let tag = format!("proto-ss2022-{name}");
        let cipher = ShadowsocksCipher::try_from(name).unwrap();
        let table = table(&tag, "shadowsocks", UserKey::Shadowsocks2022 { key_len });
        let server = ShadowsocksTcpHandler::with_table(
            cipher,
            SsTable::Aead2022 {
                table: table.clone(),
                ipsk: ipsk.into(),
            },
            selector(),
            resolver(),
        );
        // `buildSSUser`: the user PSK is the start of the UUID string.
        let client_for = |id: i64, server_key: &[u8]| {
            ShadowsocksTcpHandler::new_aead2022_client(
                cipher,
                &uuid(id).as_bytes()[..key_len],
                vec![server_key.into()],
                false,
            )
        };
        let (result, stream) = connect(&server, &client_for(42, ipsk)).await;
        exchange_and_count(&table, result.unwrap(), stream.unwrap()).await;

        assert!(
            connect(&server, &client_for(USERS + 1, ipsk))
                .await
                .0
                .is_err()
        );
        let wrong_ipsk = vec![b'x'; key_len];
        assert!(
            connect(&server, &client_for(42, &wrong_ipsk))
                .await
                .0
                .is_err()
        );

        let (result, _stream) = connect(&server, &client_for(42, ipsk)).await;
        removal_closes(&table, 42, result.unwrap()).await;
        assert!(connect(&server, &client_for(42, ipsk)).await.0.is_err());
        limiter::delete(&tag);
    }
}

/// Connects to "v1.mux.cool" and runs one Mux.Cool sub-connection to a local echo server:
/// the request is a mux session, and only the sub-connection's payload is counted.
async fn mux_sub_connection_is_counted(
    table: &UserTable,
    server: &dyn TcpServerHandler,
    client: &dyn TcpClientHandler,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let echo = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (mut r, mut w) = socket.split();
        let _ = tokio::io::copy(&mut r, &mut w).await;
    });
    let mux = NetLocation::new(
        crate::address::Address::Hostname(super::MUX_COOL_HOST.into()),
        0,
    );
    let (near, far) = tokio::io::duplex(1 << 16);
    let (result, client_result) = tokio::join!(
        server.setup_server_stream(Box::new(far)),
        client.setup_client_tcp_stream(Box::new(near), mux.into()),
    );
    let TcpServerSetupResult::Session(session) = result.unwrap() else {
        panic!("a mux session expected");
    };
    let session = tokio::spawn(session);
    let mut stream = client_result.unwrap().client_stream;
    // New, with data: id 1, TCP to 127.0.0.1:port, "hello".
    let mut frame = vec![0, 12, 0, 1, 1, 1, 1];
    frame.extend_from_slice(&port.to_be_bytes());
    frame.extend_from_slice(&[1, 127, 0, 0, 1, 0, 5]);
    frame.extend_from_slice(b"hello");
    stream.write_all(&frame).await.unwrap();
    stream.flush().await.unwrap();
    let mut reply = [0u8; 13];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"\x00\x04\x00\x01\x02\x01\x00\x05hello");
    let traffic = table.traffic(0);
    assert_eq!(traffic.len(), 1);
    assert_eq!((traffic[0].upload, traffic[0].download), (5, 5));
    drop(stream);
    session.await.unwrap();
    echo.abort();
}

fn direct_selector() -> Arc<ClientProxySelector> {
    let mut rules = vec![crate::config::ResolvedRuleConfig::default()];
    let mut compiler = crate::rules::Compiler::default();
    for rule in &mut rules {
        rule.compile(&mut compiler).unwrap();
    }
    Arc::new(
        crate::tcp::tcp_client_handler_factory::create_tcp_client_proxy_selector(rules, resolver())
            .unwrap(),
    )
}

#[tokio::test]
async fn trojan_and_vmess_serve_mux_cool() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let tag = "proto-trojan-mux";
        let trojan = table(tag, "trojan", UserKey::TrojanSha224);
        let server = TrojanTcpHandler::with_table(trojan.clone(), direct_selector(), resolver());
        let client = TrojanTcpHandler::new_client(&uuid(11), &None);
        mux_sub_connection_is_counted(&trojan, &server, &client).await;
        limiter::delete(tag);

        let tag = "proto-vmess-mux";
        let vmess = table(tag, "vmess", UserKey::Vmess);
        let server =
            VmessTcpServerHandler::with_table(vmess.clone(), direct_selector(), resolver());
        let client = VmessTcpClientHandler::new("aes-128-gcm", &uuid(12), false).unwrap();
        mux_sub_connection_is_counted(&vmess, &server, &client).await;
        limiter::delete(tag);
    })
    .await
    .unwrap();
}

/// An xray client with `"experiments": "AuthenticatedLength"` seals every chunk size, Mux.Cool
/// connections included (v1.2.1: the mux branch did not install the length keys).
#[tokio::test]
async fn vmess_authenticated_length_serves_mux_cool_and_plain_requests() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for cipher in ["aes-128-gcm", "chacha20-poly1305"] {
            let tag = format!("proto-vmess-authlen-mux-{cipher}");
            let vmess = table(&tag, "vmess", UserKey::Vmess);
            let server =
                VmessTcpServerHandler::with_table(vmess.clone(), direct_selector(), resolver());
            let client = VmessTcpClientHandler::new(cipher, &uuid(13), false)
                .unwrap()
                .with_authenticated_length();
            mux_sub_connection_is_counted(&vmess, &server, &client).await;
            let (result, stream) = connect(&server, &client).await;
            exchange_and_count(&vmess, result.unwrap(), stream.unwrap()).await;
            limiter::delete(&tag);
        }
    })
    .await
    .unwrap();
}

fn xray_users() -> Vec<UserInfo> {
    (1..)
        .zip(super::XRAY_TEST_IDS)
        .map(|(id, (text, _))| UserInfo {
            id,
            uuid: text.into(),
            ..UserInfo::default()
        })
        .collect()
}

#[tokio::test]
async fn vmess_table_authenticates_xray_ids() {
    let infos = xray_users();
    let tag = "proto-vmess-any-uuid";
    limiter::add("vmess", tag, &infos, Default::default());
    let table = UserTable::new(tag, UserKey::Vmess);
    assert_eq!(table.add(&infos), infos.len());
    let server = VmessTcpServerHandler::with_table(table.clone(), selector(), resolver());
    for (info, (_, id)) in infos.iter().zip(super::XRAY_TEST_IDS) {
        let client = VmessTcpClientHandler::new("aes-128-gcm", id, false).unwrap();
        let (result, stream) = connect(&server, &client).await;
        let uid = exchange_and_count(&table, result.unwrap(), stream.unwrap()).await;
        assert_eq!(uid, info.id);
    }
    table.remove(&infos[..1]);
    let client = VmessTcpClientHandler::new("aes-128-gcm", &infos[0].uuid, false).unwrap();
    assert!(connect(&server, &client).await.0.is_err());
    limiter::delete(tag);
}

#[tokio::test]
async fn vless_table_authenticates_xray_ids() {
    use crate::vless::vless_client_handler::VlessTcpClientHandler;
    use crate::vless::vless_server_handler::{VlessAuth, VlessTcpServerHandler};

    let infos = xray_users();
    let tag = "proto-uuid-any";
    limiter::add("vless", tag, &infos, Default::default());
    let table = UserTable::new(tag, UserKey::Uuid);
    assert_eq!(table.add(&infos), infos.len());
    let server = VlessTcpServerHandler::with_auth(
        VlessAuth::Table(table.clone()),
        true,
        selector(),
        resolver(),
        None,
        None,
        false,
    )
    .unwrap();
    for (info, (_, id)) in infos.iter().zip(super::XRAY_TEST_IDS) {
        let client = VlessTcpClientHandler::new(id, false, None, false).unwrap();
        let (result, stream) = connect(&server, &client).await;
        let uid = exchange_and_count(&table, result.unwrap(), stream.unwrap()).await;
        assert_eq!(uid, info.id);
    }
    let parse = |text: &str| crate::uuid_util::parse_uuid_xray(text).unwrap();
    for info in &infos {
        let user = table.find_uuid(&parse(&info.uuid)).expect(&info.uuid);
        assert_eq!(user.uuid(), info.uuid);
    }
    // xray: a short text is the v5 UUID of SHA-1(16 zero bytes || text).
    assert!(crate::uuid_util::parse_uuid_any("short-id").is_err());
    table.remove(&infos[1..2]);
    assert!(table.find_uuid(&parse(&infos[1].uuid)).is_none());
    assert!(table.find_uuid(&parse(&infos[0].uuid)).is_some());
    limiter::delete(tag);
}

#[tokio::test]
async fn a_rejected_device_gets_no_connection() {
    // device limit 1 with one device alive at the panel: a new IP is refused (limiter port),
    // here through the Trojan table path.
    let tag = "proto-device";
    let infos = vec![UserInfo {
        id: 1,
        uuid: uuid(1),
        speed_limit: 0,
        device_limit: 1,
    }];
    limiter::add("trojan", tag, &infos, [(1, 1)].into_iter().collect());
    let table = UserTable::new(tag, UserKey::TrojanSha224);
    table.add(&infos);
    let user = table
        .find_trojan(&super::user::trojan_hash(&uuid(1)))
        .unwrap();
    assert!(user.admit(Some("198.51.100.1:1".parse().unwrap())).is_err());
    // UDP-sourced links (Shadowsocks UDP) skip the device check, as `isTCP` is false.
    assert!(
        user.admit_udp(Some("198.51.100.1:1".parse().unwrap()))
            .is_ok()
    );
    limiter::delete(tag);
}
