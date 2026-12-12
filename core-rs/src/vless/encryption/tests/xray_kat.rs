//! Known answers from xray's own `proxy/vless/encryption` (client and server talking to each
//! other, recorded on the server's socket): the Rust server must accept the recorded client
//! flights, and given the keys xray derived it must write byte-identical server records.

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::super::{
    EncryptionStream,
    config::Mode,
    crypto::{Aead, Cipher, MAX_NONCE},
    mask::HeaderMask,
    stream::{InitialRead, StreamKeys},
    xray::{V2NODE_LIMITS, server_from_xray},
};
use super::bytes;

fn transcripts() -> Value {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/vless_encryption/xray_transcripts.json"
    ))
    .unwrap()
}

fn pattern(n: u64, seed: u64) -> Vec<u8> {
    (0..n).map(|i| (i * 31 + seed) as u8).collect()
}

#[track_caller]
fn open(aead: &mut Aead, wire: &[u8]) -> Vec<u8> {
    let mut wire = wire.to_vec();
    aead.open(&mut wire, &[]).unwrap().to_vec()
}

/// Runs a server stream over `client_bytes`: returns the client data it decrypts and the
/// bytes it writes for `server_data`.
async fn serve(
    stream: impl FnOnce(tokio::io::DuplexStream) -> EncryptionStream<tokio::io::DuplexStream>,
    client_bytes: &[u8],
    client_len: usize,
    server_data: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let (mut peer, local) = tokio::io::duplex(1 << 20);
    peer.write_all(client_bytes).await.unwrap();
    let mut stream = stream(local);
    let mut received = vec![0; client_len];
    stream.read_exact(&mut received).await.unwrap();
    stream.write_all(server_data).await.unwrap();
    stream.flush().await.unwrap();
    drop(stream);
    let mut written = Vec::new();
    peer.read_to_end(&mut written).await.unwrap();
    (received, written)
}

#[tokio::test]
async fn xray_transcripts() {
    for v in transcripts().as_array().unwrap() {
        let name = v["name"].as_str().unwrap();
        let built = server_from_xray(v["decryption"].as_str().unwrap(), V2NODE_LIMITS).unwrap();
        let server = built.server;
        let random_mode = server.mode == Mode::Random;
        let cipher = if v["aes"].as_bool().unwrap() {
            Cipher::Aes256Gcm
        } else {
            Cipher::ChaCha20Poly1305
        };
        let [fresh, resumed] = [&v["conns"][0], &v["conns"][1]];
        let len = |c: &Value, f: &str| c[f].as_u64().unwrap();
        let data = |c: &Value| {
            (
                pattern(len(c, "client_len"), len(c, "client_seed")),
                pattern(len(c, "server_len"), len(c, "server_seed")),
            )
        };

        // Fresh (1-RTT) connection, following xray's server field by field.
        let c2s = bytes(fresh, "c2s");
        let s2c = bytes(fresh, "s2c");
        let united: [u8; 96] = bytes(fresh, "united").try_into().unwrap();
        let iv: [u8; 16] = c2s[..16].try_into().unwrap();
        let mut at = 16 + server.relay_len;
        let mut nfs_aead = Aead::new(&iv, &united[64..], cipher).unwrap();
        let length = open(&mut nfs_aead, &c2s[at..at + 18]);
        assert_eq!(length, 1232u16.to_be_bytes(), "{name}");
        // The length counts the AEAD tag.
        let offer = open(&mut nfs_aead, &c2s[at + 18..at + 18 + 1232]);
        at += 18 + 1232;
        let padding =
            u16::from_be_bytes(open(&mut nfs_aead, &c2s[at..at + 18]).try_into().unwrap());
        at += 18;
        open(&mut nfs_aead, &c2s[at..at + usize::from(padding)]);
        let hello_end = at + usize::from(padding);

        let mut answer = s2c[..1136].to_vec();
        let answer = nfs_aead
            .open_at(MAX_NONCE, &mut answer, &[])
            .unwrap()
            .to_vec();
        let mut reader = Aead::new(&answer, &united, cipher).unwrap();
        let ticket: [u8; 16] = open(&mut reader, &s2c[1136..1168]).try_into().unwrap();
        assert!((300..=594).contains(&u16::from_be_bytes([ticket[0], ticket[1]])));
        let padding = open(&mut reader, &s2c[1168..1186]);
        let padding = usize::from(u16::from_be_bytes(padding.try_into().unwrap()));
        let server_hello = 1186 + padding;
        // The same server flight, rebuilt: ticket, padding length, zero padding.
        let mut writer = Aead::new(&answer, &united, cipher).unwrap();
        let mut hello = writer.seal(&ticket, &[]).unwrap();
        hello.extend(writer.seal(&(padding as u16).to_be_bytes(), &[]).unwrap());
        hello.extend(writer.seal(&vec![0; padding - 16], &[]).unwrap());
        assert_eq!(hello, s2c[1136..server_hello], "{name}");

        let (client_data, server_data) = data(fresh);
        let keys = StreamKeys {
            united: Zeroizing::new(united),
            write_aead: writer,
            read_aead: Some(Aead::new(&offer[..1216], &united, cipher).unwrap()),
            write_mask: random_mode.then(|| HeaderMask::new(&united, &ticket, 0).unwrap()),
            read_mask: random_mode.then(|| HeaderMask::new(&united, &iv, 0).unwrap()),
            random_mode,
        };
        let (received, written) = serve(
            |io| EncryptionStream::new(io, false, keys, InitialRead::Records),
            &c2s[hello_end..],
            client_data.len(),
            &server_data,
        )
        .await;
        assert_eq!(received, client_data, "{name}");
        assert_eq!(written, s2c[server_hello..], "{name} fresh records");

        // The real handshake accepts xray's client flight.
        let (mut peer, local) = tokio::io::duplex(1 << 20);
        peer.write_all(&c2s[..hello_end]).await.unwrap();
        server.handshake(local).await.unwrap();

        // Resumed (0-RTT) connection with the ticket of the fresh one.
        let c2s = bytes(resumed, "c2s");
        let s2c = bytes(resumed, "s2c");
        let united: [u8; 96] = bytes(resumed, "united").try_into().unwrap();
        assert_eq!(united[..64], bytes(fresh, "united")[..64]);
        let iv: [u8; 16] = c2s[..16].try_into().unwrap();
        let at = 16 + server.relay_len;
        let mut nfs_aead = Aead::new(&iv, &united[64..], cipher).unwrap();
        assert_eq!(open(&mut nfs_aead, &c2s[at..at + 18]), 32u16.to_be_bytes());
        let encrypted_ticket = &c2s[at + 18..at + 50];
        assert_eq!(open(&mut nfs_aead, encrypted_ticket), ticket);
        let random: [u8; 16] = s2c[..16].try_into().unwrap();
        let (client_data, server_data) = data(resumed);
        let keys = StreamKeys {
            united: Zeroizing::new(united),
            write_aead: Aead::new(&random, &united, cipher).unwrap(),
            read_aead: Some(Aead::new(encrypted_ticket, &united, cipher).unwrap()),
            write_mask: random_mode.then(|| HeaderMask::new(&united, &random, 16).unwrap()),
            read_mask: random_mode.then(|| HeaderMask::new(&united, &iv, 0).unwrap()),
            random_mode,
        };
        let (received, written) = serve(
            |io| {
                let mut stream = EncryptionStream::new(io, false, keys, InitialRead::Records);
                stream.set_server_random(random);
                stream
            },
            &c2s[at + 50..],
            client_data.len(),
            &server_data,
        )
        .await;
        assert_eq!(received, client_data, "{name}");
        assert_eq!(written, s2c, "{name} resumed records");

        // The real handshake resumes xray's ticket once, then sees a replay.
        server.sessions.lock().insert(
            ticket,
            Zeroizing::new(united[..64].try_into().unwrap()),
            600,
            Instant::now(),
        );
        let (mut peer, local) = tokio::io::duplex(1 << 20);
        peer.write_all(&c2s).await.unwrap();
        let mut stream = server.handshake(local).await.unwrap();
        let mut received = vec![0; client_data.len()];
        stream.read_exact(&mut received).await.unwrap();
        assert_eq!(received, client_data, "{name} real resumption");
        let (mut peer, local) = tokio::io::duplex(1 << 20);
        peer.write_all(&c2s).await.unwrap();
        assert!(server.handshake(local).await.is_err(), "{name} replay");
    }
}
