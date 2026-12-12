//! PROXY protocol v1 and v2 on accepted TCP connections (`acceptProxyProtocol`).
//!
//! As in xray (go-proxyproto with the `REQUIRE` policy), a connection that does not start
//! with a PROXY header is closed.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::async_stream::{AsyncPing, AsyncStream};

const V2_SIGNATURE: &[u8; 12] = b"\r\n\r\n\0\r\nQUIT\n";
/// Addresses plus TLVs; real headers are far smaller.
const V2_MAX_LENGTH: usize = 2048;
/// The longest v1 line, including CRLF.
const V1_MAX_LINE: usize = 107;

fn invalid(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.to_string())
}

/// Parses a v1 line without its CRLF. `None` is `PROXY UNKNOWN`: keep the socket's peer.
fn parse_v1(line: &[u8]) -> std::io::Result<Option<(SocketAddr, SocketAddr)>> {
    let line = std::str::from_utf8(line).map_err(|_| invalid("PROXY v1 line is not ASCII"))?;
    let mut parts = line.split(' ');
    if parts.next() != Some("PROXY") {
        return Err(invalid("PROXY v1 line does not start with PROXY"));
    }
    let family = parts.next().ok_or_else(|| invalid("PROXY v1 family"))?;
    if family == "UNKNOWN" {
        return Ok(None);
    }
    let source = parts.next().ok_or_else(|| invalid("PROXY v1 source"))?;
    let destination = parts
        .next()
        .ok_or_else(|| invalid("PROXY v1 destination"))?;
    let source_port = parts
        .next()
        .ok_or_else(|| invalid("PROXY v1 source port"))?;
    let destination_port = parts
        .next()
        .ok_or_else(|| invalid("PROXY v1 destination port"))?;
    if parts.next().is_some() {
        return Err(invalid("PROXY v1 line has trailing fields"));
    }
    let ip = |text: &str, what: &str| -> std::io::Result<IpAddr> {
        match family {
            "TCP4" => Ok(IpAddr::V4(text.parse().map_err(|_| invalid(what))?)),
            "TCP6" => Ok(IpAddr::V6(text.parse().map_err(|_| invalid(what))?)),
            _ => Err(invalid("PROXY v1 family")),
        }
    };
    let source_ip = ip(source, "PROXY v1 source")?;
    let port: u16 = source_port
        .parse()
        .map_err(|_| invalid("PROXY v1 source port"))?;
    // The destination is only reported onwards (REALITY `xver`); a bad one is not fatal.
    let destination = match (
        ip(destination, "PROXY v1 destination"),
        destination_port.parse::<u16>(),
    ) {
        (Ok(ip), Ok(port)) => SocketAddr::new(ip, port),
        _ => SocketAddr::new(source_ip, 0),
    };
    Ok(Some((SocketAddr::new(source_ip, port), destination)))
}

/// Parses the v2 address block. `None` is the LOCAL command or an address family without
/// an IP source: keep the socket's peer.
fn parse_v2(
    version_command: u8,
    family: u8,
    addresses: &[u8],
) -> std::io::Result<Option<(SocketAddr, SocketAddr)>> {
    if version_command >> 4 != 2 {
        return Err(invalid("PROXY v2 version"));
    }
    match version_command & 0x0f {
        0 => return Ok(None),
        1 => {}
        _ => return Err(invalid("PROXY v2 command")),
    }
    match family >> 4 {
        1 => {
            if addresses.len() < 12 {
                return Err(invalid("PROXY v2 IPv4 addresses are truncated"));
            }
            let ip = Ipv4Addr::new(addresses[0], addresses[1], addresses[2], addresses[3]);
            let destination = Ipv4Addr::new(addresses[4], addresses[5], addresses[6], addresses[7]);
            let port = u16::from_be_bytes([addresses[8], addresses[9]]);
            let destination_port = u16::from_be_bytes([addresses[10], addresses[11]]);
            Ok(Some((
                SocketAddr::new(IpAddr::V4(ip), port),
                SocketAddr::new(IpAddr::V4(destination), destination_port),
            )))
        }
        2 => {
            if addresses.len() < 36 {
                return Err(invalid("PROXY v2 IPv6 addresses are truncated"));
            }
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&addresses[..16]);
            let mut destination = [0u8; 16];
            destination.copy_from_slice(&addresses[16..32]);
            let port = u16::from_be_bytes([addresses[32], addresses[33]]);
            let destination_port = u16::from_be_bytes([addresses[34], addresses[35]]);
            Ok(Some((
                SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), port),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::from(destination)), destination_port),
            )))
        }
        _ => Ok(None),
    }
}

/// Consumes the PROXY header from a freshly accepted connection and returns the source it
/// names, if any. Nothing after the header is consumed.
#[cfg(test)]
pub async fn read_header(stream: &mut TcpStream) -> std::io::Result<Option<SocketAddr>> {
    Ok(read_header_addresses(stream)
        .await?
        .map(|(source, _)| source))
}

/// [`read_header`] with the destination the header names as well.
pub async fn read_header_addresses(
    stream: &mut TcpStream,
) -> std::io::Result<Option<(SocketAddr, SocketAddr)>> {
    let mut start = [0u8; 12];
    stream.read_exact(&mut start).await?;
    if &start == V2_SIGNATURE {
        let mut fixed = [0u8; 4];
        stream.read_exact(&mut fixed).await?;
        let length = u16::from_be_bytes([fixed[2], fixed[3]]) as usize;
        if length > V2_MAX_LENGTH {
            return Err(invalid("PROXY v2 header is too long"));
        }
        let mut addresses = vec![0u8; length];
        stream.read_exact(&mut addresses).await?;
        return parse_v2(fixed[0], fixed[1], &addresses);
    }
    if !start.starts_with(b"PROXY ") {
        return Err(invalid("connection does not start with a PROXY header"));
    }
    // v1 has no length: find the line end without consuming what follows it.
    let mut line = start.to_vec();
    let mut window = [0u8; V1_MAX_LINE];
    loop {
        let wanted = V1_MAX_LINE - line.len();
        let peeked = stream.peek(&mut window[..wanted]).await?;
        if peeked == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if let Some(end) = window[..peeked].iter().position(|&byte| byte == b'\n') {
            let previous = line.len();
            line.resize(previous + end + 1, 0);
            stream.read_exact(&mut line[previous..]).await?;
            break;
        }
        if peeked == wanted {
            return Err(invalid("PROXY v1 line is too long"));
        }
        // The rest of the line is still in flight; peek again once more has arrived.
        let previous = line.len();
        line.resize(previous + peeked, 0);
        stream.read_exact(&mut line[previous..]).await?;
    }
    let Some(line) = line.strip_suffix(b"\r\n") else {
        return Err(invalid("PROXY v1 line does not end with CRLF"));
    };
    parse_v1(line)
}

/// The PROXY header xray's REALITY sends to `dest` with `xver` 1 or 2
/// (`proxyproto.HeaderProxyFromAddrs(xver, client, local)` of go-proxyproto 0.16): TCP4 when
/// both addresses are IPv4 (v4-mapped ones included), else TCP6 with v4-mapped addresses;
/// without addresses `PROXY UNKNOWN` (v1) or the LOCAL command (v2). Any `version` other
/// than 1 is v2, as in go-proxyproto.
pub fn header(version: u8, addresses: Option<(SocketAddr, SocketAddr)>) -> Vec<u8> {
    fn v6(ip: IpAddr) -> Ipv6Addr {
        match ip {
            IpAddr::V4(ip) => ip.to_ipv6_mapped(),
            IpAddr::V6(ip) => ip,
        }
    }
    let addresses = addresses.map(|(source, destination)| {
        let source = SocketAddr::new(source.ip().to_canonical(), source.port());
        let destination = SocketAddr::new(destination.ip().to_canonical(), destination.port());
        (source, destination)
    });
    if version == 1 {
        let Some((source, destination)) = addresses else {
            return b"PROXY UNKNOWN\r\n".to_vec();
        };
        let line = if source.is_ipv4() && destination.is_ipv4() {
            format!(
                "PROXY TCP4 {} {} {} {}\r\n",
                source.ip(),
                destination.ip(),
                source.port(),
                destination.port()
            )
        } else {
            format!(
                "PROXY TCP6 {} {} {} {}\r\n",
                v6(source.ip()),
                v6(destination.ip()),
                source.port(),
                destination.port()
            )
        };
        return line.into_bytes();
    }
    let mut out = V2_SIGNATURE.to_vec();
    let Some((source, destination)) = addresses else {
        out.extend_from_slice(&[0x20, 0x00, 0, 0]);
        return out;
    };
    match (source.ip(), destination.ip()) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            out.extend_from_slice(&[0x21, 0x11, 0, 12]);
            out.extend_from_slice(&s.octets());
            out.extend_from_slice(&d.octets());
        }
        (s, d) => {
            out.extend_from_slice(&[0x21, 0x21, 0, 36]);
            out.extend_from_slice(&v6(s).octets());
            out.extend_from_slice(&v6(d).octets());
        }
    }
    out.extend_from_slice(&source.port().to_be_bytes());
    out.extend_from_slice(&destination.port().to_be_bytes());
    out
}

/// An accepted connection whose peer address is the one its PROXY header named.
pub struct ProxiedStream {
    inner: TcpStream,
    peer: SocketAddr,
    /// The destination the header named, which go-proxyproto reports as the local address.
    local: Option<SocketAddr>,
}

impl ProxiedStream {
    pub fn new(inner: TcpStream, peer: SocketAddr) -> Self {
        Self {
            inner,
            peer,
            local: None,
        }
    }

    /// From what [`read_header_addresses`] returned (`None`: the socket's own addresses).
    pub fn from_header(
        inner: TcpStream,
        header: Option<(SocketAddr, SocketAddr)>,
        socket_peer: SocketAddr,
    ) -> Self {
        match header {
            Some((source, destination)) => Self {
                inner,
                peer: source,
                local: Some(destination),
            },
            None => Self::new(inner, socket_peer),
        }
    }
}

impl AsyncRead for ProxiedStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ProxiedStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl AsyncPing for ProxiedStream {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for ProxiedStream {
    fn local_addr(&self) -> Option<SocketAddr> {
        self.local.or_else(|| self.inner.local_addr().ok())
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        Some(self.peer)
    }

    #[cfg(target_os = "linux")]
    fn plain_tcp(&self) -> Option<&TcpStream> {
        Some(&self.inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    async fn header_of(chunks: Vec<Vec<u8>>) -> (std::io::Result<Option<SocketAddr>>, Vec<u8>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut client = TcpStream::connect(address).await.unwrap();
            for chunk in chunks {
                client.write_all(&chunk).await.unwrap();
                client.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            client.shutdown().await.unwrap();
        });
        let (mut stream, _) = listener.accept().await.unwrap();
        let result = read_header(&mut stream).await;
        let mut rest = Vec::new();
        if result.is_ok() {
            stream.read_to_end(&mut rest).await.unwrap();
        }
        client.await.unwrap();
        (result, rest)
    }

    #[tokio::test]
    async fn v1_lines_give_the_source_and_leave_the_payload() {
        let (result, rest) = header_of(vec![
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51234 443\r\nhello".to_vec(),
        ])
        .await;
        assert_eq!(
            parse_v1(b"PROXY TCP4 203.0.113.7 10.0.0.1 51234 443").unwrap(),
            Some((
                "203.0.113.7:51234".parse().unwrap(),
                "10.0.0.1:443".parse().unwrap()
            ))
        );
        assert_eq!(result.unwrap(), Some("203.0.113.7:51234".parse().unwrap()));
        assert_eq!(rest, b"hello");

        let (result, rest) = header_of(vec![
            b"PROXY TCP6 2001:db8".to_vec(),
            b"::7 2001:db8::1 51234 443\r".to_vec(),
            b"\nhello".to_vec(),
        ])
        .await;
        assert_eq!(
            result.unwrap(),
            Some("[2001:db8::7]:51234".parse().unwrap())
        );
        assert_eq!(rest, b"hello");

        let (result, rest) = header_of(vec![b"PROXY UNKNOWN\r\nhello".to_vec()]).await;
        assert_eq!(result.unwrap(), None);
        assert_eq!(rest, b"hello");
    }

    #[tokio::test]
    async fn v2_headers_give_the_source_and_skip_tlvs() {
        let mut header = V2_SIGNATURE.to_vec();
        header.extend_from_slice(&[0x21, 0x11, 0, 12 + 4]);
        header.extend_from_slice(&[203, 0, 113, 7, 10, 0, 0, 1]);
        header.extend_from_slice(&51234u16.to_be_bytes());
        header.extend_from_slice(&443u16.to_be_bytes());
        header.extend_from_slice(&[0x04, 0, 1, 0]);
        header.extend_from_slice(b"hello");
        let (result, rest) = header_of(vec![header]).await;
        assert_eq!(result.unwrap(), Some("203.0.113.7:51234".parse().unwrap()));
        assert_eq!(rest, b"hello");

        let mut header = V2_SIGNATURE.to_vec();
        header.extend_from_slice(&[0x21, 0x21, 0, 36]);
        let source: Ipv6Addr = "2001:db8::7".parse().unwrap();
        header.extend_from_slice(&source.octets());
        header.extend_from_slice(&[0; 16]);
        header.extend_from_slice(&51234u16.to_be_bytes());
        header.extend_from_slice(&443u16.to_be_bytes());
        let (result, rest) = header_of(vec![header]).await;
        assert_eq!(
            result.unwrap(),
            Some("[2001:db8::7]:51234".parse().unwrap())
        );
        assert!(rest.is_empty());

        // LOCAL: a health check of the proxy itself.
        let mut header = V2_SIGNATURE.to_vec();
        header.extend_from_slice(&[0x20, 0x00, 0, 0]);
        let (result, _) = header_of(vec![header]).await;
        assert_eq!(result.unwrap(), None);
    }

    #[tokio::test]
    async fn connections_without_a_header_are_refused() {
        let (result, _) = header_of(vec![
            b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03\x00\x00".to_vec(),
        ])
        .await;
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        let (result, _) = header_of(vec![b"PROXY TCP4 1.2.3.4".to_vec()]).await;
        assert!(result.is_err());
        let (result, _) =
            header_of(vec![vec![b'P'; 1], b"ROXY TCP4 ".to_vec(), vec![b'1'; 200]]).await;
        assert!(result.is_err());
    }

    #[test]
    fn headers_written_for_reality_xver_read_back_and_match_go_proxyproto() {
        let v4 = (
            "203.0.113.7:51234".parse().unwrap(),
            "10.0.0.1:443".parse().unwrap(),
        );
        assert_eq!(
            header(1, Some(v4)),
            b"PROXY TCP4 203.0.113.7 10.0.0.1 51234 443\r\n"
        );
        let line = header(1, Some(v4));
        assert_eq!(
            parse_v1(&line[..line.len() - 2]).unwrap(),
            Some((v4.0, v4.1))
        );
        let v2 = header(2, Some(v4));
        assert_eq!(&v2[..16], b"\r\n\r\n\0\r\nQUIT\n\x21\x11\x00\x0c");
        assert_eq!(parse_v2(v2[12], v2[13], &v2[16..]).unwrap(), Some(v4));

        // A v4-mapped address counts as IPv4; mixed families are TCP6 with mapped addresses.
        let mapped = ("[::ffff:203.0.113.7]:1".parse().unwrap(), v4.1);
        assert!(header(1, Some(mapped)).starts_with(b"PROXY TCP4 203.0.113.7 "));
        let mixed = (v4.0, "[2001:db8::1]:443".parse().unwrap());
        assert_eq!(
            header(1, Some(mixed)),
            b"PROXY TCP6 ::ffff:203.0.113.7 2001:db8::1 51234 443\r\n"
        );
        let v2 = header(2, Some(mixed));
        assert_eq!(&v2[12..16], b"\x21\x21\x00\x24");
        assert_eq!(v2.len(), 16 + 36);

        assert_eq!(header(1, None), b"PROXY UNKNOWN\r\n");
        assert_eq!(&header(2, None)[12..], b"\x20\x00\x00\x00");
    }
}
