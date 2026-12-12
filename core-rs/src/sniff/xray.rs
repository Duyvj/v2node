//! xray's content sniffers (`common/protocol/{http,tls,bittorrent,quic}`) and the first-payload
//! loop of its dispatcher (`app/dispatcher`: `sniffer`, `cachedReader.Cache`), for inbounds
//! routed like xray (v2node). Results carry xray's protocol names: `http1`, `tls`,
//! `bittorrent`, `quic`.

use std::io;
use std::net::IpAddr;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::Instant;

/// The dispatcher's `cacheDeadline`: the whole sniff, every read included.
pub(crate) const DEADLINE: Duration = Duration::from_millis(200);
/// The sniffed payload buffer (`buf.NewWithSize(32767)`).
const PAYLOAD_LIMIT: usize = 32767;

/// A successful sniff: xray's `SniffResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sniffed {
    pub protocol: &'static str,
    /// Empty when the protocol carries no name (bittorrent).
    pub domain: String,
}

impl Sniffed {
    fn new(protocol: &'static str, domain: impl Into<String>) -> Self {
        Self {
            protocol,
            domain: domain.into(),
        }
    }

    /// `shouldOverride` with xray's `destOverride` `["http", "tls", "quic"]`: whether the
    /// destination is replaced by the sniffed domain.
    pub fn overrides_destination(&self) -> bool {
        !self.domain.is_empty()
            && ["http", "tls", "quic"]
                .iter()
                .any(|p| self.protocol.starts_with(p) || p.starts_with(self.protocol))
    }

    /// The new destination address, as `net.ParseAddress(domain)`: an IP literal (also in
    /// brackets) stays an IP.
    pub fn address(&self) -> crate::address::Address {
        parse_address(&self.domain)
    }
}

/// xray `net.ParseAddress`.
pub(crate) fn parse_address(text: &str) -> crate::address::Address {
    let mut text = text;
    if text.len() >= 2 && text.starts_with('[') && text.ends_with(']') {
        text = &text[1..text.len() - 1];
    }
    let trimmed = text.trim();
    match trimmed.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => crate::address::Address::Ipv4(ip),
        Ok(IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
            Some(ip) => crate::address::Address::Ipv4(ip),
            None => crate::address::Address::Ipv6(ip),
        },
        Err(_) => crate::address::Address::Hostname(text.to_string()),
    }
}

/// How a sniffer judged a payload.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Miss {
    /// `common.ErrNoClue`: the protocol may still match with more data.
    NoClue,
    /// `protocol.ErrProtoNeedMoreData`. The dispatcher drops such a sniffer like a mismatch.
    NeedMore,
    /// Any other error: not this protocol.
    Not,
}

type Outcome = Result<Sniffed, Miss>;

const METHODS: [&str; 7] = ["get", "post", "head", "put", "delete", "options", "connect"];

/// `http.SniffHTTP`.
pub(crate) fn sniff_http(b: &[u8]) -> Outcome {
    let mut method = false;
    for m in METHODS {
        if b.len() >= m.len() && b[..m.len()].eq_ignore_ascii_case(m.as_bytes()) {
            method = true;
            break;
        }
        if b.len() < m.len() {
            return Err(Miss::NoClue);
        }
    }
    if !method {
        return Err(Miss::Not);
    }
    let mut host = String::new();
    for header in b.split(|&c| c == b'\n').skip(1) {
        if header.is_empty() {
            break;
        }
        let Some(colon) = header.iter().position(|&c| c == b':') else {
            continue;
        };
        let key = String::from_utf8_lossy(&header[..colon]).to_lowercase();
        if key == "host" {
            let value = String::from_utf8_lossy(header[colon + 1..].trim_ascii());
            host = parse_host(&value.to_lowercase()).ok_or(Miss::Not)?;
        }
    }
    if host.is_empty() {
        return Err(Miss::NoClue);
    }
    Ok(Sniffed::new("http1", host))
}

/// `http.ParseHost(rawHost, 80).Address.String()`, `None` where it fails.
fn parse_host(raw: &str) -> Option<String> {
    let host = match split_host_port(raw) {
        Ok((host, port)) => {
            if !port.is_empty() {
                go_atoi(port)?;
            }
            host
        }
        Err(SplitError::MissingPort) => raw,
        Err(SplitError::Other) => return None,
    };
    Some(match parse_address(host) {
        crate::address::Address::Ipv6(ip) => format!("[{ip}]"),
        crate::address::Address::Ipv4(ip) => ip.to_string(),
        crate::address::Address::Hostname(name) => name,
    })
}

enum SplitError {
    MissingPort,
    Other,
}

/// Go `net.SplitHostPort`.
fn split_host_port(s: &str) -> Result<(&str, &str), SplitError> {
    let Some(i) = s.rfind(':') else {
        return Err(SplitError::MissingPort);
    };
    let (host, j, k);
    if s.starts_with('[') {
        let Some(end) = s.find(']') else {
            return Err(SplitError::Other);
        };
        match end + 1 {
            n if n == s.len() => return Err(SplitError::MissingPort),
            n if n == i => {}
            _ => {
                return Err(if s.as_bytes()[end + 1] == b':' {
                    SplitError::Other
                } else {
                    SplitError::MissingPort
                });
            }
        }
        host = &s[1..end];
        j = 1;
        k = end + 1;
    } else {
        host = &s[..i];
        if host.contains(':') {
            return Err(SplitError::Other);
        }
        j = 0;
        k = 0;
    }
    if s[j..].contains('[') || s[k..].contains(']') {
        return Err(SplitError::Other);
    }
    Ok((host, &s[i + 1..]))
}

/// Go `strconv.Atoi`: optional sign, decimal digits.
fn go_atoi(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `tls.SniffTLS`.
pub(crate) fn sniff_tls(b: &[u8]) -> Outcome {
    if b.len() < 5 {
        return Err(Miss::NoClue);
    }
    if b[0] != 0x16 || b[1] != 3 {
        return Err(Miss::Not);
    }
    let header_len = usize::from(u16::from_be_bytes([b[3], b[4]]));
    if 5 + header_len > b.len() {
        return Err(Miss::NoClue);
    }
    read_client_hello(&b[5..5 + header_len]).map(|domain| Sniffed::new("tls", domain))
}

/// `tls.ReadClientHello`: the server name of a ClientHello handshake message.
pub(crate) fn read_client_hello(data: &[u8]) -> Result<String, Miss> {
    if data.len() < 42 {
        return Err(Miss::NoClue);
    }
    let session_id_len = usize::from(data[38]);
    if session_id_len > 32 || data.len() < 39 + session_id_len {
        return Err(Miss::NoClue);
    }
    let data = &data[39 + session_id_len..];
    if data.len() < 2 {
        return Err(Miss::NoClue);
    }
    let cipher_suite_len = usize::from(u16::from_be_bytes([data[0], data[1]]));
    if cipher_suite_len % 2 == 1 || data.len() < 2 + cipher_suite_len {
        return Err(Miss::Not);
    }
    let data = &data[2 + cipher_suite_len..];
    if data.is_empty() {
        return Err(Miss::NoClue);
    }
    let compression_len = usize::from(data[0]);
    if data.len() < 1 + compression_len {
        return Err(Miss::NoClue);
    }
    let data = &data[1 + compression_len..];
    if data.len() < 2 {
        return Err(Miss::Not);
    }
    let extensions_len = usize::from(u16::from_be_bytes([data[0], data[1]]));
    let mut data = &data[2..];
    if extensions_len != data.len() {
        return Err(Miss::Not);
    }
    while !data.is_empty() {
        if data.len() < 4 {
            return Err(Miss::Not);
        }
        let extension = u16::from_be_bytes([data[0], data[1]]);
        let length = usize::from(u16::from_be_bytes([data[2], data[3]]));
        data = &data[4..];
        if data.len() < length {
            return Err(Miss::Not);
        }
        if extension == 0 {
            let mut d = &data[..length];
            if d.len() < 2 {
                return Err(Miss::Not);
            }
            let names_len = usize::from(u16::from_be_bytes([d[0], d[1]]));
            d = &d[2..];
            if d.len() != names_len {
                return Err(Miss::Not);
            }
            while !d.is_empty() {
                if d.len() < 3 {
                    return Err(Miss::Not);
                }
                let name_type = d[0];
                let name_len = usize::from(u16::from_be_bytes([d[1], d[2]]));
                d = &d[3..];
                if d.len() < name_len {
                    return Err(Miss::Not);
                }
                if name_type == 0 {
                    if name_len == 0 {
                        return Err(Miss::Not);
                    }
                    let name = &d[..name_len];
                    if name.iter().any(|&b| b <= b' ') {
                        return Err(Miss::NeedMore);
                    }
                    if name[name_len - 1] == b'.' {
                        return Err(Miss::Not);
                    }
                    return Ok(String::from_utf8_lossy(name).into_owned());
                }
                d = &d[name_len..];
            }
        }
        data = &data[length..];
    }
    Err(Miss::Not)
}

/// `bittorrent.SniffBittorrent`.
pub(crate) fn sniff_bittorrent(b: &[u8]) -> Outcome {
    if b.len() < 20 {
        return Err(Miss::NoClue);
    }
    if b[0] == 19 && &b[1..20] == b"BitTorrent protocol" {
        return Ok(Sniffed::new("bittorrent", ""));
    }
    Err(Miss::Not)
}

/// `bittorrent.SniffUTP`.
pub(crate) fn sniff_utp(b: &[u8]) -> Outcome {
    if b.len() < 20 {
        return Err(Miss::NoClue);
    }
    if b[0] != 0x41 {
        return Err(Miss::Not);
    }
    if b[8..12] != [0, 0, 0, 0] {
        return Err(Miss::Not);
    }
    let (mut extension, mut offset) = (b[1], 20);
    while extension != 0 {
        if b.len() < offset + 2 {
            return Err(Miss::Not);
        }
        let length = usize::from(b[offset + 1]);
        match extension {
            1 if length >= 4 && length % 4 == 0 => {}
            2 if length == 8 => {}
            _ => return Err(Miss::Not),
        }
        if b.len() < offset + 2 + length {
            return Err(Miss::Not);
        }
        extension = b[offset];
        offset += 2 + length;
    }
    if b.len() != offset {
        return Err(Miss::Not);
    }
    Ok(Sniffed::new("bittorrent", ""))
}

struct QuicVersion {
    initial_type: u8,
    salt: [u8; 20],
    label: &'static str,
}

fn quic_version(version: u32) -> Option<QuicVersion> {
    Some(match version {
        0xff00001d => QuicVersion {
            initial_type: 0,
            salt: [
                0xaf, 0xbf, 0xec, 0x28, 0x99, 0x93, 0xd2, 0x4c, 0x9e, 0x97, 0x86, 0xf1, 0x9c, 0x61,
                0x11, 0xe0, 0x43, 0x90, 0xa8, 0x99,
            ],
            label: "quic",
        },
        0x1 => QuicVersion {
            initial_type: 0,
            salt: [
                0x38, 0x76, 0x2c, 0xf7, 0xf5, 0x59, 0x34, 0xb3, 0x4d, 0x17, 0x9a, 0xe6, 0xa4, 0xc8,
                0x0c, 0xad, 0xcc, 0xbb, 0x7f, 0x0a,
            ],
            label: "quic",
        },
        0x6b3343cf => QuicVersion {
            initial_type: 1,
            salt: [
                0x0d, 0xed, 0xe3, 0xde, 0xf7, 0x00, 0xa6, 0xdb, 0x81, 0x93, 0x81, 0xbe, 0x6e, 0x26,
                0x9d, 0xcb, 0xf9, 0xbd, 0x2e, 0xd9,
            ],
            label: "quicv2",
        },
        _ => return None,
    })
}

/// A byte cursor with quic-go's `quicvarint` reads.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let b = self.data.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(b)
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// `readShortQUICVarint`: a varint of at most 65535.
    fn short_varint(&mut self) -> Result<usize, Miss> {
        let first = self.byte().ok_or(Miss::Not)?;
        let len = 1usize << (first >> 6);
        let mut value = u64::from(first & 0x3f);
        for _ in 1..len {
            value = (value << 8) | u64::from(self.byte().ok_or(Miss::Not)?);
        }
        if value > 65535 {
            return Err(Miss::Not);
        }
        Ok(value as usize)
    }
}

struct HkdfLen(usize);

impl aws_lc_rs::hkdf::KeyType for HkdfLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// `hkdfExpandLabel` (TLS 1.3, empty context).
fn hkdf_expand_label(secret: &[u8], label: &str, length: usize) -> Vec<u8> {
    let prk = aws_lc_rs::hkdf::Prk::new_less_safe(aws_lc_rs::hkdf::HKDF_SHA256, secret);
    let mut info = Vec::with_capacity(10 + label.len());
    info.extend_from_slice(&(length as u16).to_be_bytes());
    info.push((6 + label.len()) as u8);
    info.extend_from_slice(b"tls13 ");
    info.extend_from_slice(label.as_bytes());
    info.push(0);
    let mut out = vec![0; length];
    prk.expand(&[&info], HkdfLen(length))
        .and_then(|okm| okm.fill(&mut out))
        .expect("HKDF-Expand-Label of a fixed small length");
    out
}

/// `quic.SniffQUIC`: the server name of a QUIC Initial packet's ClientHello. Works on a
/// copy, as the original unmasks the header in place.
pub(crate) fn sniff_quic(datagram: &[u8]) -> Outcome {
    if datagram.is_empty() {
        return Err(Miss::NoClue);
    }
    let mut owned = datagram.to_vec();
    let mut b: &mut [u8] = &mut owned;
    let mut crypto = vec![0u8; 0];
    while !b.is_empty() {
        let mut c = Cursor { data: b, pos: 0 };
        let type_byte = c.byte().ok_or(Miss::Not)?;
        if type_byte & 0x80 == 0 || type_byte & 0x40 == 0 {
            return Err(Miss::Not);
        }
        let version = c.bytes(4).ok_or(Miss::Not)?;
        let spec =
            quic_version(u32::from_be_bytes(version.try_into().unwrap())).ok_or(Miss::Not)?;
        let dcid_len = usize::from(c.byte().ok_or(Miss::Not)?);
        let dcid = c.bytes(dcid_len).ok_or(Miss::Not)?.to_vec();
        let scid_len = usize::from(c.byte().ok_or(Miss::Not)?);
        c.bytes(scid_len).ok_or(Miss::Not)?;
        let initial = (type_byte & 0x30) >> 4 == spec.initial_type;
        if initial {
            let token_len = c.short_varint()?;
            if token_len > b.len() {
                return Err(Miss::Not);
            }
            c.bytes(token_len).ok_or(Miss::Not)?;
        }
        let packet_len = c.short_varint()?;
        if packet_len < 4 {
            return Err(Miss::Not);
        }
        let header_len = c.pos;
        if b.len() < header_len + packet_len {
            return Err(Miss::NoClue);
        }
        let (packet, rest) = std::mem::take(&mut b).split_at_mut(header_len + packet_len);
        let mut rest = rest;
        while rest.first() == Some(&0) {
            rest = &mut rest[1..];
        }
        if !initial {
            b = rest;
            continue;
        }
        let initial_secret =
            aws_lc_rs::hkdf::Salt::new(aws_lc_rs::hkdf::HKDF_SHA256, &spec.salt).extract(&dcid);
        let mut secret = [0u8; 32];
        {
            let mut info = Vec::new();
            info.extend_from_slice(&32u16.to_be_bytes());
            info.push((6 + "client in".len()) as u8);
            info.extend_from_slice(b"tls13 client in");
            info.push(0);
            initial_secret
                .expand(&[&info], HkdfLen(32))
                .and_then(|okm| okm.fill(&mut secret))
                .map_err(|_| Miss::Not)?;
        }
        let hp_key = hkdf_expand_label(&secret, &format!("{} hp", spec.label), 16);
        if packet.len() < header_len + 4 + 16 {
            return Err(Miss::Not);
        }
        let hp = aws_lc_rs::aead::quic::HeaderProtectionKey::new(
            &aws_lc_rs::aead::quic::AES_128,
            &hp_key,
        )
        .map_err(|_| Miss::Not)?;
        let mask = hp
            .new_mask(&packet[header_len + 4..header_len + 4 + 16])
            .map_err(|_| Miss::Not)?;
        packet[0] ^= mask[0] & 0xf;
        let pn_len = usize::from(packet[0] & 0x3) + 1;
        for i in 0..pn_len {
            packet[header_len + i] ^= mask[i + 1];
        }
        let key = hkdf_expand_label(&secret, &format!("{} key", spec.label), 16);
        let iv = hkdf_expand_label(&secret, &format!("{} iv", spec.label), 12);
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&iv);
        for i in 0..pn_len {
            nonce[12 - pn_len + i] ^= packet[header_len + i];
        }
        let ext_header_len = header_len + pn_len;
        let (header, payload) = packet.split_at_mut(ext_header_len);
        let key = aws_lc_rs::aead::LessSafeKey::new(
            aws_lc_rs::aead::UnboundKey::new(&aws_lc_rs::aead::AES_128_GCM, &key)
                .map_err(|_| Miss::Not)?,
        );
        let decrypted = key
            .open_in_place(
                aws_lc_rs::aead::Nonce::assume_unique_for_key(nonce),
                aws_lc_rs::aead::Aad::from(&*header),
                payload,
            )
            .map_err(|_| Miss::Not)?;
        let mut frames = Cursor {
            data: decrypted,
            pos: 0,
        };
        while frames.remaining() > 0 {
            let mut frame_type = frames.byte().unwrap_or(0);
            while frame_type == 0 && frames.remaining() > 0 {
                frame_type = frames.byte().unwrap_or(0);
            }
            match frame_type {
                0x00 | 0x01 => {}
                0x02 | 0x03 => {
                    frames.short_varint()?;
                    frames.short_varint()?;
                    let ranges = frames.short_varint()?;
                    frames.short_varint()?;
                    for _ in 0..ranges {
                        frames.short_varint()?;
                        frames.short_varint()?;
                    }
                    if frame_type == 0x03 {
                        for _ in 0..3 {
                            frames.short_varint()?;
                        }
                    }
                }
                0x06 => {
                    let offset = frames.short_varint()?;
                    let length = frames.short_varint()?;
                    if length > frames.remaining() {
                        return Err(Miss::Not);
                    }
                    let end = offset + length;
                    if end > PAYLOAD_LIMIT {
                        return Err(Miss::Not);
                    }
                    if crypto.len() < end {
                        crypto.resize(end, 0);
                    }
                    crypto[offset..end].copy_from_slice(frames.bytes(length).ok_or(Miss::Not)?);
                }
                0x1c => {
                    frames.short_varint()?;
                    frames.short_varint()?;
                    let length = frames.short_varint()?;
                    frames.bytes(length).ok_or(Miss::Not)?;
                }
                _ => return Err(Miss::Not),
            }
        }
        if let Ok(domain) = read_client_hello(&crypto) {
            return Ok(Sniffed::new("quic", domain));
        }
        b = rest;
    }
    Err(Miss::NeedMore)
}

type Sniffer = fn(&[u8]) -> Outcome;

const TCP_SNIFFERS: [Sniffer; 3] = [sniff_http, sniff_tls, sniff_bittorrent];
const UDP_SNIFFERS: [Sniffer; 2] = [sniff_quic, sniff_utp];

/// The dispatcher's `Sniffer` for one connection: sniffers that answered "no clue" are tried
/// again on a longer payload, the others are dropped.
struct Pending(Vec<Sniffer>);

enum Step {
    Found(Sniffed),
    NoClue,
    Unknown,
}

impl Pending {
    fn sniff(&mut self, payload: &[u8]) -> Step {
        let mut pending = Vec::new();
        for sniffer in &self.0 {
            match sniffer(payload) {
                Ok(result) => return Step::Found(result),
                Err(Miss::NoClue) => pending.push(*sniffer),
                Err(_) => {}
            }
        }
        if pending.is_empty() {
            return Step::Unknown;
        }
        self.0 = pending;
        Step::NoClue
    }
}

/// Sniffs the first payload of a TCP stream as xray's dispatcher does: up to 200 ms in all,
/// at most two "no clue" rounds, each round reading once more. Bytes read are appended to
/// `prefix` (already-read bytes count as the first round). `None` when nothing matched in
/// time, the stream ended, or the content is unknown.
pub(crate) async fn sniff_stream<R: AsyncRead + Unpin + ?Sized>(
    reader: &mut R,
    prefix: &mut Vec<u8>,
) -> io::Result<Option<Sniffed>> {
    let mut sniffer = Pending(TCP_SNIFFERS.to_vec());
    let mut remaining = DEADLINE;
    let mut attempts = 0;
    let mut have = !prefix.is_empty();
    let mut buf = Vec::new();
    loop {
        let started = Instant::now();
        if !have {
            let room = PAYLOAD_LIMIT.saturating_sub(prefix.len()).max(1);
            buf.resize(room.min(16 * 1024), 0);
            match tokio::time::timeout(remaining, reader.read(&mut buf)).await {
                Err(_) | Ok(Ok(0)) => return Ok(None),
                Ok(Err(error)) => return Err(error),
                Ok(Ok(read)) => prefix.extend_from_slice(&buf[..read]),
            }
        }
        have = false;
        remaining = remaining.saturating_sub(started.elapsed());
        let payload = &prefix[..prefix.len().min(PAYLOAD_LIMIT)];
        match sniffer.sniff(payload) {
            Step::Found(result) => return Ok(Some(result)),
            Step::Unknown => return Ok(None),
            Step::NoClue => attempts += 1,
        }
        if attempts >= 2 || remaining.is_zero() {
            return Ok(None);
        }
    }
}

/// Sniffs the first datagram of a UDP flow (QUIC Initial, uTP SYN). xray may merge a second
/// datagram when the first leaves every sniffer without a clue; only the first is used here.
pub(crate) fn sniff_datagram(packet: &[u8]) -> Option<Sniffed> {
    if packet.is_empty() {
        return None;
    }
    match Pending(UDP_SNIFFERS.to_vec()).sniff(packet) {
        Step::Found(result) => Some(result),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
