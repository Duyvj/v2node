use super::*;

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// A TLS 1.3 ClientHello handshake message (no record header) naming `sni`.
fn client_hello(sni: &str) -> Vec<u8> {
    let mut sni_ext = Vec::new();
    let name = sni.as_bytes();
    sni_ext.extend_from_slice(&((name.len() + 3) as u16).to_be_bytes());
    sni_ext.push(0);
    sni_ext.extend_from_slice(&(name.len() as u16).to_be_bytes());
    sni_ext.extend_from_slice(name);
    let mut extensions = Vec::new();
    // An unrelated extension first (supported_versions: TLS 1.3).
    extensions.extend_from_slice(&[0x00, 0x2b, 0x00, 0x03, 0x02, 0x03, 0x04]);
    extensions.extend_from_slice(&[0x00, 0x00]);
    extensions.extend_from_slice(&(sni_ext.len() as u16).to_be_bytes());
    extensions.extend_from_slice(&sni_ext);
    let mut body = vec![0x03, 0x03];
    body.extend_from_slice(&[0x11; 32]);
    body.push(32);
    body.extend_from_slice(&[0x22; 32]);
    body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
    body.extend_from_slice(&[0x01, 0x00]);
    body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
    body.extend_from_slice(&extensions);
    let mut message = vec![0x01];
    message.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    message.extend_from_slice(&body);
    message
}

fn tls_record(sni: &str) -> Vec<u8> {
    let hello = client_hello(sni);
    let mut record = vec![0x16, 0x03, 0x01];
    record.extend_from_slice(&(hello.len() as u16).to_be_bytes());
    record.extend_from_slice(&hello);
    record
}

/// The client Initial secrets of RFC 9001 Appendix A.1.
fn client_initial(dcid: &[u8]) -> [u8; 32] {
    let salt = hex("38762cf7f55934b34d179ae6a4c80cadccbb7f0a");
    let prk = aws_lc_rs::hkdf::Salt::new(aws_lc_rs::hkdf::HKDF_SHA256, &salt).extract(dcid);
    let mut info = Vec::new();
    info.extend_from_slice(&32u16.to_be_bytes());
    info.push(15);
    info.extend_from_slice(b"tls13 client in");
    info.push(0);
    let mut secret = [0u8; 32];
    prk.expand(&[&info], HkdfLen(32))
        .unwrap()
        .fill(&mut secret)
        .unwrap();
    secret
}

#[test]
fn quic_initial_keys_match_rfc9001() {
    let secret = client_initial(&hex("8394c8f03e515708"));
    assert_eq!(
        secret.to_vec(),
        hex("c00cf151ca5be075ed0ebfb5c80323c42d6b7db67881289af4008f1f6c357aea")
    );
    assert_eq!(
        hkdf_expand_label(&secret, "quic key", 16),
        hex("1f369613dd76d5467730efcbe3b1a22d")
    );
    assert_eq!(
        hkdf_expand_label(&secret, "quic iv", 12),
        hex("fa044b2f42a3fd3b46fb255c")
    );
    assert_eq!(
        hkdf_expand_label(&secret, "quic hp", 16),
        hex("9f50449e04a0e810283a1e9933adedd2")
    );
}

/// A protected QUIC v1 client Initial carrying `crypto` in CRYPTO frames split at `split`,
/// padded to 1200 bytes, with a 4-byte packet number.
fn quic_initial(crypto: &[u8], split: usize) -> Vec<u8> {
    let dcid = hex("8394c8f03e515708");
    let secret = client_initial(&dcid);
    let key = hkdf_expand_label(&secret, "quic key", 16);
    let iv = hkdf_expand_label(&secret, "quic iv", 12);
    let hp = hkdf_expand_label(&secret, "quic hp", 16);

    let mut payload = Vec::new();
    // The second half first: xray reassembles by offset.
    for (offset, data) in [(split, &crypto[split..]), (0, &crypto[..split])] {
        payload.push(0x06);
        payload.extend_from_slice(&(0x4000u16 | offset as u16).to_be_bytes());
        payload.extend_from_slice(&(0x4000u16 | data.len() as u16).to_be_bytes());
        payload.extend_from_slice(data);
    }
    let pn: u32 = 2;
    let pn_len = 4;
    let mut header = vec![0xc0 | (pn_len as u8 - 1), 0, 0, 0, 1, dcid.len() as u8];
    header.extend_from_slice(&dcid);
    header.push(0); // scid
    header.push(0); // token
    let total = 1200;
    let length = total - header.len() - 2;
    let payload_len = length - pn_len - 16;
    payload.resize(payload_len, 0);
    header.extend_from_slice(&(0x4000u16 | length as u16).to_be_bytes());
    let pn_offset = header.len();
    header.extend_from_slice(&pn.to_be_bytes());

    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&iv);
    for (i, b) in pn.to_be_bytes().iter().enumerate() {
        nonce[8 + i] ^= b;
    }
    let key = aws_lc_rs::aead::LessSafeKey::new(
        aws_lc_rs::aead::UnboundKey::new(&aws_lc_rs::aead::AES_128_GCM, &key).unwrap(),
    );
    key.seal_in_place_append_tag(
        aws_lc_rs::aead::Nonce::assume_unique_for_key(nonce),
        aws_lc_rs::aead::Aad::from(&header[..]),
        &mut payload,
    )
    .unwrap();
    let mut packet = header;
    packet.extend_from_slice(&payload);
    let hp = aws_lc_rs::aead::quic::HeaderProtectionKey::new(&aws_lc_rs::aead::quic::AES_128, &hp)
        .unwrap();
    let mask = hp.new_mask(&packet[pn_offset + 4..pn_offset + 20]).unwrap();
    packet[0] ^= mask[0] & 0x0f;
    for i in 0..pn_len {
        packet[pn_offset + i] ^= mask[1 + i];
    }
    assert_eq!(packet.len(), total);
    packet
}

#[test]
fn quic_initial_server_name_is_sniffed() {
    let hello = client_hello("www.example.com");
    let packet = quic_initial(&hello, 50);
    let sniffed = sniff_quic(&packet).unwrap();
    assert_eq!(sniffed, Sniffed::new("quic", "www.example.com"));
    assert!(sniffed.overrides_destination());
    assert_eq!(sniff_datagram(&packet), Some(sniffed));

    // Tampered ciphertext does not authenticate; a short-header packet is not QUIC Initial.
    let mut tampered = packet.clone();
    tampered[100] ^= 1;
    assert_eq!(sniff_quic(&tampered), Err(Miss::Not));
    assert_eq!(sniff_quic(&[0x40, 1, 2, 3]), Err(Miss::Not));
    // Truncated: more data could complete it.
    assert_eq!(sniff_quic(&packet[..600]), Err(Miss::NoClue));
    // A ClientHello split over two datagrams: the first alone is not enough.
    let only_start = quic_initial(&hello[..40], 20);
    assert_eq!(sniff_quic(&only_start), Err(Miss::NeedMore));
}

#[test]
fn tls_client_hello_server_name() {
    let record = tls_record("Example.COM");
    assert_eq!(sniff_tls(&record), Ok(Sniffed::new("tls", "Example.COM")));
    assert_eq!(sniff_tls(&record[..4]), Err(Miss::NoClue));
    assert_eq!(sniff_tls(&record[..60]), Err(Miss::NoClue));
    assert_eq!(sniff_tls(b"\x17\x03\x03\x00\x01x"), Err(Miss::Not));
    let trailing_dot = tls_record("example.com.");
    assert_eq!(sniff_tls(&trailing_dot), Err(Miss::Not));
}

#[test]
fn http_host_header() {
    for (request, host) in [
        ("GET / HTTP/1.1\r\nHost: Example.com\r\n\r\n", "example.com"),
        ("post /x HTTP/1.1\r\nhost: a.b:8080\r\n\r\n", "a.b"),
        ("GET / HTTP/1.1\r\nHost: [::1]:80\r\n\r\n", "[::1]"),
        ("CONNECT x:443 HTTP/1.1\r\nHost: 1.2.3.4\r\n\r\n", "1.2.3.4"),
    ] {
        assert_eq!(
            sniff_http(request.as_bytes()),
            Ok(Sniffed::new("http1", host)),
            "{request}"
        );
    }
    assert_eq!(sniff_http(b"GE"), Err(Miss::NoClue));
    assert_eq!(sniff_http(b"GET / HTTP/1.1\r\n"), Err(Miss::NoClue));
    assert_eq!(sniff_http(b"SSH-2.0-OpenSSH\r\n"), Err(Miss::Not));
    assert_eq!(
        sniff_http(b"GET / HTTP/1.1\r\nHost: a:b:c\r\n\r\n"),
        Err(Miss::Not)
    );
    let sniffed = sniff_http(b"GET / HTTP/1.1\r\nHost: a.example\r\n\r\n").unwrap();
    assert!(sniffed.overrides_destination());
}

#[test]
fn bittorrent_handshake_and_utp() {
    let mut handshake = vec![19];
    handshake.extend_from_slice(b"BitTorrent protocol");
    handshake.extend_from_slice(&[0; 8]);
    let sniffed = sniff_bittorrent(&handshake).unwrap();
    assert_eq!(sniffed, Sniffed::new("bittorrent", ""));
    assert!(!sniffed.overrides_destination());
    assert_eq!(sniff_bittorrent(&handshake[..10]), Err(Miss::NoClue));
    assert_eq!(sniff_bittorrent(&[0u8; 20]), Err(Miss::Not));

    // uTP ST_SYN, version 1, no extension.
    let mut syn = vec![0x41, 0x00, 0x12, 0x34];
    syn.extend_from_slice(&[0, 0, 0, 1]); // timestamp
    syn.extend_from_slice(&[0, 0, 0, 0]); // timestamp difference
    syn.extend_from_slice(&[0, 0x10, 0, 0, 0, 1, 0, 0]);
    assert_eq!(sniff_utp(&syn), Ok(Sniffed::new("bittorrent", "")));
    assert_eq!(sniff_datagram(&syn), Some(Sniffed::new("bittorrent", "")));
    let mut extended = syn.clone();
    extended[1] = 2;
    extended.extend_from_slice(&[0, 8, 1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(sniff_utp(&extended).is_ok());
    extended.push(0);
    assert_eq!(sniff_utp(&extended), Err(Miss::Not));
    assert_eq!(sniff_utp(&syn[..10]), Err(Miss::NoClue));
}

#[tokio::test]
async fn stream_sniff_reads_until_found_or_deadline() {
    // Found from data already read.
    let mut prefix = tls_record("a.example");
    let mut empty: &[u8] = &[];
    let found = sniff_stream(&mut empty, &mut prefix).await.unwrap();
    assert_eq!(found, Some(Sniffed::new("tls", "a.example")));

    // Read in two parts: the first gives no clue, the second completes it.
    let record = tls_record("b.example");
    let (mut client, mut server) = tokio::io::duplex(4096);
    let first = record[..30].to_vec();
    let second = record[30..].to_vec();
    let writer = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client.write_all(&first).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        client.write_all(&second).await.unwrap();
        client
    });
    let mut prefix = Vec::new();
    let found = sniff_stream(&mut server, &mut prefix).await.unwrap();
    assert_eq!(found, Some(Sniffed::new("tls", "b.example")));
    assert_eq!(prefix, record);
    let _client = writer.await.unwrap();

    // Nothing arrives: gives up after the deadline.
    let (_client, mut server) = tokio::io::duplex(64);
    let started = Instant::now();
    let mut prefix = Vec::new();
    assert_eq!(sniff_stream(&mut server, &mut prefix).await.unwrap(), None);
    assert!(started.elapsed() >= DEADLINE);
    assert!(started.elapsed() < DEADLINE * 3);

    // Unknown content: no sniffer has a clue.
    let mut prefix = b"SSH-2.0-OpenSSH_9.6\r\n".to_vec();
    assert_eq!(sniff_stream(&mut empty, &mut prefix).await.unwrap(), None);
}

#[test]
fn sniffed_address_parses_ip_literals() {
    use crate::address::Address;
    assert_eq!(
        Sniffed::new("tls", "1.2.3.4").address(),
        Address::Ipv4("1.2.3.4".parse().unwrap())
    );
    assert_eq!(
        Sniffed::new("http1", "[::1]").address(),
        Address::Ipv6("::1".parse().unwrap())
    );
    assert_eq!(
        Sniffed::new("tls", "x.example").address(),
        Address::Hostname("x.example".into())
    );
}
