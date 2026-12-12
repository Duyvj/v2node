//! xray's gRPC transport ("gun", `transport/internet/grpc`): HTTP/2, a bidirectional stream
//! `/<service>/<Tun>` carrying `Hunk{bytes data = 1}` messages, or `/<service>/<TunMulti>`
//! carrying `MultiHunk{repeated bytes data = 1}`. Each such call is one proxied stream for
//! the protocol handler.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::transport::{
    GrpcConfig, STREAM_CONNECT_TIMEOUT, STREAM_HANDSHAKE_TIMEOUT, apply_trusted_xff,
};
use crate::async_stream::{AsyncPing, AsyncStream};
use crate::resolver::Resolver;
use crate::tcp::tcp_handler::{TcpServerHandler, TcpServerSetupResult};

/// grpc-go's default `MaxRecvMsgSize`.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// Payload per message written.
const MAX_WRITE: usize = 32 * 1024;
const STREAM_WINDOW: u32 = 4 * 1024 * 1024;
const CONNECTION_WINDOW: u32 = 8 * 1024 * 1024;
const MAX_STREAMS: u32 = 1000;

// gRPC status codes.
const INVALID_ARGUMENT: u32 = 3;
const UNIMPLEMENTED: u32 = 12;
const INTERNAL: u32 = 13;

pub(super) struct GrpcServer {
    state: Arc<State>,
}

struct State {
    /// `/<service>/<tun>` and `/<service>/<tunMulti>`, as received in `:path`.
    service: String,
    tun: String,
    tun_multi: String,
    inner: Arc<dyn TcpServerHandler>,
    resolver: Arc<dyn Resolver>,
    trusted: Arc<[String]>,
    /// grpc-go `keepalive.ServerParameters{Time, Timeout}`.
    keepalive: (Duration, Duration),
}

impl std::fmt::Debug for GrpcServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrpcServer")
            .field("service", &self.state.service)
            .finish_non_exhaustive()
    }
}

impl GrpcServer {
    pub(super) fn new(
        config: &GrpcConfig,
        inner: Arc<dyn TcpServerHandler>,
        resolver: Arc<dyn Resolver>,
        trusted: Arc<[String]>,
    ) -> Self {
        // grpc-go always keeps the connection alive: Time defaults to 2 h, Timeout to 20 s;
        // xray sets them from idle_timeout and health_check_timeout.
        let time = if config.idle_timeout > 0 {
            u64::from(config.idle_timeout)
        } else {
            7200
        };
        let timeout = if config.health_check_timeout > 0 {
            u64::from(config.health_check_timeout)
        } else {
            20
        };
        let keepalive = (Duration::from_secs(time), Duration::from_secs(timeout));
        Self {
            state: Arc::new(State {
                service: config.service.clone(),
                tun: config.tun.clone(),
                tun_multi: config.tun_multi.clone(),
                inner,
                resolver,
                trusted,
                keepalive,
            }),
        }
    }
}

#[async_trait]
impl TcpServerHandler for GrpcServer {
    async fn setup_server_stream(
        &self,
        stream: Box<dyn AsyncStream>,
    ) -> io::Result<TcpServerSetupResult> {
        let peer = stream.peer_addr();
        let watch = Arc::new(Watch::new());
        let connection = crate::http2::server_builder()
            .initial_window_size(STREAM_WINDOW)
            .initial_connection_window_size(CONNECTION_WINDOW)
            .max_concurrent_streams(MAX_STREAMS)
            .handshake::<_, Bytes>(FrameIo::new(stream, watch.clone()))
            .await
            .map_err(io::Error::other)?;
        let state = self.state.clone();
        Ok(TcpServerSetupResult::Session(Box::pin(async move {
            state.serve(connection, peer, watch).await;
        })))
    }
}

/// grpc-go's `defaultKeepalivePolicyMinTime`: client pings closer together than this, while
/// streams are open, are strikes.
const PING_POLICY_MIN_TIME: Duration = Duration::from_secs(5 * 60);
/// grpc-go's `defaultPingTimeout`: the same without open streams.
const PING_IDLE_MIN_TIME: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_PING_STRIKES: u32 = 2;

/// What grpc-go's transport tracks from the frames themselves: read activity (keepalive) and
/// client pings (`handlePing`'s enforcement policy).
pub(super) struct Watch {
    start: std::time::Instant,
    /// Nanoseconds since `start` of the last frame read.
    last_read: std::sync::atomic::AtomicU64,
    /// Set when the server sends DATA or HEADERS (`resetPingStrikes`).
    reset_strikes: std::sync::atomic::AtomicBool,
    active_streams: std::sync::atomic::AtomicUsize,
    pings: parking_lot::Mutex<(u32, Option<std::time::Instant>)>,
    pub(super) too_many_pings: tokio_util::sync::CancellationToken,
}

impl Watch {
    pub(super) fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            last_read: Default::default(),
            reset_strikes: Default::default(),
            active_streams: Default::default(),
            pings: Default::default(),
            too_many_pings: Default::default(),
        }
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn last_read(&self) -> u64 {
        self.last_read.load(std::sync::atomic::Ordering::Acquire)
    }

    /// `handlePing` for a ping the client sent.
    pub(super) fn client_ping(&self, now: std::time::Instant) {
        use std::sync::atomic::Ordering;
        let mut pings = self.pings.lock();
        let last = pings.1.replace(now);
        if self.reset_strikes.swap(false, Ordering::AcqRel) {
            pings.0 = 0;
            return;
        }
        let window = if self.active_streams.load(Ordering::Acquire) < 1 {
            PING_IDLE_MIN_TIME
        } else {
            PING_POLICY_MIN_TIME
        };
        if last.is_some_and(|last| last + window > now) {
            pings.0 += 1;
        }
        if pings.0 > MAX_PING_STRIKES {
            self.too_many_pings.cancel();
        }
    }
}

/// HTTP/2 frame headers in a byte stream.
#[derive(Default)]
struct FrameParser {
    /// Bytes of the client connection preface still to skip.
    preface: usize,
    header: [u8; 9],
    have: usize,
    skip: usize,
}

impl FrameParser {
    /// Calls `frame(type, flags)` for each frame header in `data`.
    fn feed(&mut self, mut data: &[u8], mut frame: impl FnMut(u8, u8)) {
        while !data.is_empty() {
            if self.preface > 0 {
                let count = self.preface.min(data.len());
                self.preface -= count;
                data = &data[count..];
            } else if self.skip > 0 {
                let count = self.skip.min(data.len());
                self.skip -= count;
                data = &data[count..];
            } else {
                let count = (9 - self.have).min(data.len());
                self.header[self.have..self.have + count].copy_from_slice(&data[..count]);
                self.have += count;
                data = &data[count..];
                if self.have == 9 {
                    let header = self.header;
                    self.skip = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
                    self.have = 0;
                    frame(header[3], header[4]);
                }
            }
        }
    }
}

const FRAME_DATA: u8 = 0;
const FRAME_HEADERS: u8 = 1;
const FRAME_PING: u8 = 6;
const FLAG_ACK: u8 = 1;

/// The connection under h2, watched for grpc-go's keepalive and ping policy.
pub(super) struct FrameIo {
    inner: Box<dyn AsyncStream>,
    watch: Arc<Watch>,
    read: FrameParser,
    write: FrameParser,
}

impl FrameIo {
    pub(super) fn new(inner: Box<dyn AsyncStream>, watch: Arc<Watch>) -> Self {
        Self {
            inner,
            watch,
            read: FrameParser {
                preface: 24,
                ..Default::default()
            },
            write: FrameParser::default(),
        }
    }
}

impl AsyncRead for FrameIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        let watch = &this.watch;
        this.read.feed(&buf.filled()[before..], |kind, flags| {
            watch
                .last_read
                .store(watch.now(), std::sync::atomic::Ordering::Release);
            if kind == FRAME_PING && flags & FLAG_ACK == 0 {
                watch.client_ping(std::time::Instant::now());
            }
        });
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for FrameIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let count = std::task::ready!(Pin::new(&mut this.inner).poll_write(cx, buf))?;
        let watch = &this.watch;
        this.write.feed(&buf[..count], |kind, _| {
            if kind == FRAME_DATA || kind == FRAME_HEADERS {
                watch
                    .reset_strikes
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        });
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// What a call's `:path` names.
#[derive(Debug, PartialEq)]
pub(super) enum Route {
    Tun,
    TunMulti,
    /// grpc-go's `Unimplemented` message.
    Unknown(String),
}

/// grpc-go `handleStream`: the service is everything before the last `/`.
pub(super) fn route(path: &str, service: &str, tun: &str, tun_multi: &str) -> Route {
    let Some(rest) = path.strip_prefix('/') else {
        return Route::Unknown(format!("malformed method name: {path:?}"));
    };
    let Some(slash) = rest.rfind('/') else {
        return Route::Unknown(format!("malformed method name: {path:?}"));
    };
    let (name, method) = (&rest[..slash], &rest[slash + 1..]);
    if name != service {
        return Route::Unknown(format!("unknown service {name}"));
    }
    if method == tun {
        Route::Tun
    } else if method == tun_multi {
        Route::TunMulti
    } else {
        Route::Unknown(format!("unknown method {method} for service {name}"))
    }
}

/// grpcutil.ContentSubtype validity.
fn is_grpc_content_type(value: &str) -> bool {
    match value.strip_prefix("application/grpc") {
        Some("") => true,
        Some(rest) => rest.starts_with('+') || rest.starts_with(';'),
        None => false,
    }
}

/// `grpc-message` percent-encoding.
fn encode_message(message: &str) -> String {
    let mut out = String::new();
    for byte in message.bytes() {
        if (0x20..0x7f).contains(&byte) && byte != b'%' {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn status_response(http_status: u16, code: u32, message: &str) -> http::Response<()> {
    let mut response = http::Response::builder()
        .status(http_status)
        .header("content-type", "application/grpc")
        .header("grpc-status", code.to_string());
    if !message.is_empty() {
        response = response.header("grpc-message", encode_message(message));
    }
    response.body(()).unwrap()
}

impl State {
    async fn serve(
        self: Arc<Self>,
        mut connection: h2::server::Connection<FrameIo, Bytes>,
        peer: Option<SocketAddr>,
        watch: Arc<Watch>,
    ) {
        let mut tasks = tokio::task::JoinSet::new();
        let mut ping_pong = connection.ping_pong();
        let (time, timeout) = self.keepalive;
        // grpc-go `http2Server.keepalive`: after `time` without reading a frame, ping; close
        // when nothing is read within `timeout` of it.
        let keepalive = async {
            let Some(ping_pong) = ping_pong.as_mut() else {
                return std::future::pending::<()>().await;
            };
            let mut previous = watch.now();
            let mut outstanding = false;
            let mut left = Duration::ZERO;
            let mut sleep = time;
            loop {
                tokio::time::sleep(sleep).await;
                let last = watch.last_read();
                if last > previous {
                    outstanding = false;
                    let idle = Duration::from_nanos(watch.now().saturating_sub(last));
                    sleep = time.saturating_sub(idle);
                    previous = last;
                    continue;
                }
                if outstanding && left.is_zero() {
                    return;
                }
                if !outstanding {
                    // A pong already received is taken so that a new ping can be sent.
                    let _ = futures::poll!(std::future::poll_fn(|cx| ping_pong.poll_pong(cx)));
                    let _ = ping_pong.send_ping(h2::Ping::opaque());
                    left = timeout;
                    outstanding = true;
                }
                sleep = time.min(left);
                left -= sleep;
            }
        };
        tokio::pin!(keepalive);
        loop {
            watch
                .active_streams
                .store(tasks.len(), std::sync::atomic::Ordering::Release);
            tokio::select! {
                request = connection.accept() => match request {
                    Some(Ok((request, respond))) => self.call(request, respond, peer, &mut tasks),
                    Some(Err(error)) => {
                        log::debug!("gRPC connection ended: {error}");
                        break;
                    }
                    None => break,
                },
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                () = &mut keepalive => {
                    log::debug!("gRPC keepalive ping not acked within timeout {timeout:?}");
                    break;
                }
                () = watch.too_many_pings.cancelled() => {
                    // grpc-go: GOAWAY ENHANCE_YOUR_CALM "too_many_pings", then close.
                    log::debug!("gRPC: got too many pings from the client");
                    connection.abrupt_shutdown(h2::Reason::ENHANCE_YOUR_CALM);
                    let _ = tokio::time::timeout(Duration::from_secs(1), async {
                        while connection.accept().await.is_some() {}
                    })
                    .await;
                    break;
                }
            }
        }
    }

    fn call(
        &self,
        request: http::Request<h2::RecvStream>,
        mut respond: h2::server::SendResponse<Bytes>,
        peer: Option<SocketAddr>,
        tasks: &mut tokio::task::JoinSet<()>,
    ) {
        let content_type = request
            .headers()
            .get(http::header::CONTENT_TYPE)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .unwrap_or_default();
        if !is_grpc_content_type(&content_type) {
            let _ = respond.send_response(
                status_response(
                    415,
                    INVALID_ARGUMENT,
                    &format!("invalid gRPC request content-type {content_type:?}"),
                ),
                true,
            );
            return;
        }
        if request.method() != http::Method::POST {
            let _ = respond.send_response(
                status_response(
                    405,
                    INTERNAL,
                    &format!(
                        "Received a HEADERS frame with :method {:?} which should be POST",
                        request.method().as_str()
                    ),
                ),
                true,
            );
            return;
        }
        let multi = match route(
            request.uri().path(),
            &self.service,
            &self.tun,
            &self.tun_multi,
        ) {
            Route::Tun => false,
            Route::TunMulti => true,
            Route::Unknown(message) => {
                log::debug!("gRPC call refused: {message}");
                let _ = respond.send_response(status_response(200, UNIMPLEMENTED, &message), true);
                return;
            }
        };
        let Some(permit) = crate::resources::try_stream() else {
            respond.send_reset(h2::Reason::REFUSED_STREAM);
            return;
        };
        let source = apply_trusted_xff(request.headers(), &self.trusted, peer);
        let response = http::Response::builder()
            .status(200)
            .header("content-type", "application/grpc")
            .body(())
            .unwrap();
        let Ok(send) = respond.send_response(response, false) else {
            return;
        };
        let stream = GunStream::new(send, request.into_body(), multi, source);
        let inner = self.inner.clone();
        let resolver = self.resolver.clone();
        tasks.spawn(async move {
            if let Err(error) = crate::tcp::tcp_server::process_stream_with_timeouts(
                stream,
                inner,
                resolver,
                permit,
                STREAM_HANDSHAKE_TIMEOUT,
                STREAM_CONNECT_TIMEOUT,
            )
            .await
            {
                log::info!("gRPC stream from {source:?} ended: {error}");
            }
        });
    }
}

fn read_varint(data: &mut Bytes) -> io::Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        if !data.has_remaining() {
            break;
        }
        let byte = data.get_u8();
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "bad protobuf varint",
    ))
}

/// The data of one `Hunk` (the last `data` field, as protobuf does) or `MultiHunk` (every
/// `data` field). Unknown fields are skipped.
pub(super) fn decode_hunk(mut message: Bytes, multi: bool, out: &mut Vec<Bytes>) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "bad protobuf message");
    let first = out.len();
    while message.has_remaining() {
        let key = read_varint(&mut message)?;
        let field = key >> 3;
        match key & 7 {
            0 => {
                read_varint(&mut message)?;
            }
            1 | 5 => {
                let size = if key & 7 == 1 { 8 } else { 4 };
                if message.remaining() < size {
                    return Err(invalid());
                }
                message.advance(size);
            }
            2 => {
                let length = usize::try_from(read_varint(&mut message)?).map_err(|_| invalid())?;
                if message.remaining() < length {
                    return Err(invalid());
                }
                let data = message.split_to(length);
                if field == 1 {
                    if !multi {
                        out.truncate(first);
                    }
                    if !data.is_empty() {
                        out.push(data);
                    }
                }
            }
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

/// One gRPC message carrying `data` as field 1 (`Hunk`, or a `MultiHunk` of one element).
pub(super) fn encode_hunk(data: &[u8]) -> Bytes {
    let mut field = BytesMut::with_capacity(data.len() + 16);
    if !data.is_empty() {
        field.put_u8(0x0a);
        let mut length = data.len() as u64;
        while length >= 0x80 {
            field.put_u8((length as u8) | 0x80);
            length >>= 7;
        }
        field.put_u8(length as u8);
        field.put_slice(data);
    }
    let mut message = BytesMut::with_capacity(field.len() + 5);
    message.put_u8(0);
    message.put_u32(field.len() as u32);
    message.put_slice(&field);
    message.freeze()
}

/// A Tun/TunMulti call as a byte stream.
pub(super) struct GunStream {
    send: h2::SendStream<Bytes>,
    recv: h2::RecvStream,
    multi: bool,
    peer: Option<SocketAddr>,
    /// Received gRPC bytes not yet decoded.
    framed: BytesMut,
    /// Decoded payload not yet read.
    payload: std::collections::VecDeque<Bytes>,
    /// Encoded messages not yet given to h2.
    pending: Bytes,
    eof: bool,
    finished: bool,
}

impl GunStream {
    pub(super) fn new(
        send: h2::SendStream<Bytes>,
        recv: h2::RecvStream,
        multi: bool,
        peer: Option<SocketAddr>,
    ) -> Self {
        Self {
            send,
            recv,
            multi,
            peer,
            framed: BytesMut::new(),
            payload: Default::default(),
            pending: Bytes::new(),
            eof: false,
            finished: false,
        }
    }

    /// Decodes the next complete message from `framed`.
    fn decode_next(&mut self) -> io::Result<bool> {
        if self.framed.len() < 5 {
            return Ok(false);
        }
        let compressed = self.framed[0] & 1 != 0;
        let length = u32::from_be_bytes(self.framed[1..5].try_into().unwrap()) as usize;
        if compressed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "grpc: compressed flag set with identity or empty encoding",
            ));
        }
        if length > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("grpc: received message larger than max ({length} vs. {MAX_MESSAGE})"),
            ));
        }
        if self.framed.len() < 5 + length {
            return Ok(false);
        }
        self.framed.advance(5);
        let message = self.framed.split_to(length).freeze();
        let mut chunks = Vec::new();
        decode_hunk(message, self.multi, &mut chunks)?;
        self.payload.extend(chunks);
        Ok(true)
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.pending.is_empty() {
            self.send.reserve_capacity(self.pending.len());
            let capacity = self.send.capacity();
            if capacity == 0 {
                match std::task::ready!(self.send.poll_capacity(cx)) {
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Poll::Ready(Err(io::Error::other(e))),
                    None => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
                }
            }
            let chunk = self.pending.split_to(capacity.min(self.pending.len()));
            self.send
                .send_data(chunk, false)
                .map_err(io::Error::other)?;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for GunStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if let Some(front) = this.payload.front_mut() {
                let count = front.len().min(buf.remaining());
                buf.put_slice(&front.split_to(count));
                if front.is_empty() {
                    this.payload.pop_front();
                }
                return Poll::Ready(Ok(()));
            }
            if this.decode_next()? {
                continue;
            }
            if this.eof {
                if this.framed.is_empty() {
                    return Poll::Ready(Ok(()));
                }
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            match std::task::ready!(this.recv.poll_data(cx)) {
                Some(Ok(data)) => {
                    let _ = this.recv.flow_control().release_capacity(data.len());
                    this.framed.extend_from_slice(&data);
                }
                Some(Err(error)) => return Poll::Ready(Err(io::Error::other(error))),
                None => this.eof = true,
            }
        }
    }
}

impl AsyncWrite for GunStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.finished {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        std::task::ready!(this.poll_drain(cx))?;
        let count = buf.len().min(MAX_WRITE);
        this.pending = encode_hunk(&buf[..count]);
        // Accepted; what h2 cannot take now goes out on the next write or flush.
        if let Poll::Ready(Err(error)) = this.poll_drain(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_drain(cx)
    }

    /// The call ends with status OK, as xray's handler returns once the connection closes.
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(Ok(()));
        }
        std::task::ready!(this.poll_drain(cx))?;
        this.finished = true;
        let mut trailers = http::HeaderMap::new();
        trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
        let _ = this.send.send_trailers(trailers);
        Poll::Ready(Ok(()))
    }
}

impl Drop for GunStream {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if self.pending.is_empty() {
            let mut trailers = http::HeaderMap::new();
            trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
            let _ = self.send.send_trailers(trailers);
        } else {
            self.send.send_reset(h2::Reason::CANCEL);
        }
    }
}

impl AsyncPing for GunStream {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for GunStream {
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn routes_follow_grpc_go() {
        let route = |path| route(path, "a/b", "Tun", "TunMulti");
        assert_eq!(route("/a/b/Tun"), Route::Tun);
        assert_eq!(route("/a/b/TunMulti"), Route::TunMulti);
        assert_eq!(route("/a/Tun"), Route::Unknown("unknown service a".into()));
        assert_eq!(
            route("/a/b/Other"),
            Route::Unknown("unknown method Other for service a/b".into())
        );
        assert!(matches!(route("Tun"), Route::Unknown(m) if m.starts_with("malformed")));
        assert_eq!(
            super::route("/svc%20x/Tun", "svc%20x", "Tun", "TunMulti"),
            Route::Tun
        );
        assert!(is_grpc_content_type("application/grpc"));
        assert!(is_grpc_content_type("application/grpc+proto"));
        assert!(!is_grpc_content_type("application/grpcx"));
        assert!(!is_grpc_content_type("text/plain"));
        assert_eq!(encode_message("a%b\u{e9}"), "a%25b%C3%A9");
    }

    #[test]
    fn client_pings_follow_grpc_go_enforcement() {
        use std::time::Instant;
        let second = Duration::from_secs(1);
        let watch = Watch::new();
        let t0 = Instant::now();
        // Without streams, pings within 2 h of each other are strikes; the third ends it.
        watch.client_ping(t0);
        watch.client_ping(t0 + second);
        watch.client_ping(t0 + 2 * second);
        assert!(!watch.too_many_pings.is_cancelled());
        // Sending DATA or HEADERS forgives them.
        watch
            .reset_strikes
            .store(true, std::sync::atomic::Ordering::Release);
        watch.client_ping(t0 + 3 * second);
        watch.client_ping(t0 + 4 * second);
        watch.client_ping(t0 + 5 * second);
        assert!(!watch.too_many_pings.is_cancelled());
        watch.client_ping(t0 + 6 * second);
        assert!(watch.too_many_pings.is_cancelled());
        // With a stream open, pings 5 minutes apart are fine.
        let watch = Watch::new();
        watch
            .active_streams
            .store(1, std::sync::atomic::Ordering::Release);
        for i in 0..10 {
            watch.client_ping(t0 + i * PING_POLICY_MIN_TIME);
        }
        assert!(!watch.too_many_pings.is_cancelled());
    }

    #[test]
    fn frame_headers_are_found_across_reads() {
        let mut parser = FrameParser {
            preface: 24,
            ..Default::default()
        };
        let mut bytes = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        bytes.extend_from_slice(&[0, 0, 6, 4, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6]); // SETTINGS
        bytes.extend_from_slice(&[0, 0, 8, 6, 0, 0, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9]); // PING
        bytes.extend_from_slice(&[0, 0, 8, 6, 1, 0, 0, 0, 0, 9, 9, 9, 9, 9, 9, 9, 9]); // ACK
        let mut frames = Vec::new();
        for chunk in bytes.chunks(5) {
            parser.feed(chunk, |kind, flags| frames.push((kind, flags)));
        }
        assert_eq!(frames, vec![(4, 0), (6, 0), (6, 1)]);
    }

    #[test]
    fn hunk_framing() {
        let data = vec![7u8; 300];
        let message = encode_hunk(&data);
        assert_eq!(&message[..5], &[0, 0, 0, 1, 47]);
        assert_eq!(&message[5..8], &[0x0a, 0xac, 0x02]);
        let mut out = Vec::new();
        decode_hunk(message.slice(5..), false, &mut out).unwrap();
        assert_eq!(out, vec![Bytes::from(data)]);
        // An empty Hunk is an empty message.
        assert_eq!(&encode_hunk(&[])[..], &[0, 0, 0, 0, 0]);
        // MultiHunk: every data element, skipping empty ones and unknown fields.
        let multi = Bytes::from_static(&[
            0x0a, 2, b'a', b'b', 0x10, 0x96, 0x01, 0x0a, 0, 0x0a, 1, b'c', 0x1a, 1, b'z',
        ]);
        let mut out = Vec::new();
        decode_hunk(multi.clone(), true, &mut out).unwrap();
        assert_eq!(
            out,
            vec![Bytes::from_static(b"ab"), Bytes::from_static(b"c")]
        );
        // Hunk: the last data field wins.
        let mut out = Vec::new();
        decode_hunk(multi, false, &mut out).unwrap();
        assert_eq!(out, vec![Bytes::from_static(b"c")]);
        let mut out = Vec::new();
        assert!(decode_hunk(Bytes::from_static(&[0x0a, 5, 1]), false, &mut out).is_err());
    }

    /// A Tun call over a real h2 connection, client frames split across DATA frames.
    #[tokio::test]
    async fn gun_stream_round_trip() {
        tokio::time::timeout(Duration::from_secs(20), round_trip())
            .await
            .expect("gun round trip timed out");
    }

    async fn round_trip() {
        let (client_io, server_io) = tokio::io::duplex(1 << 16);
        let server = tokio::spawn(async move {
            let mut connection = h2::server::handshake(server_io).await.unwrap();
            let (request, mut respond) = connection.accept().await.unwrap().unwrap();
            assert_eq!(request.uri().path(), "/svc/TunMulti");
            let send = respond
                .send_response(http::Response::new(()), false)
                .unwrap();
            let mut stream = GunStream::new(send, request.into_body(), true, None);
            let driver = tokio::spawn(async move { while connection.accept().await.is_some() {} });
            let mut received = Vec::new();
            stream.read_to_end(&mut received).await.unwrap();
            stream.write_all(&received).await.unwrap();
            stream.write_all(&vec![1u8; 100_000]).await.unwrap();
            stream.shutdown().await.unwrap();
            drop(stream);
            // Still driving the connection: the client reads the rest before it is stopped.
            driver.abort_handle()
        });
        let (h2c, connection) = h2::client::handshake(client_io).await.unwrap();
        tokio::spawn(connection);
        let mut h2c = h2c.ready().await.unwrap();
        let request = http::Request::post("http://x/svc/TunMulti")
            .body(())
            .unwrap();
        let (response, mut send) = h2c.send_request(request, false).unwrap();
        // A MultiHunk {"hel", "lo"} in two DATA frames.
        let message = [
            0u8, 0, 0, 0, 9, 0x0a, 3, b'h', b'e', b'l', 0x0a, 2, b'l', b'o',
        ];
        send.send_data(Bytes::copy_from_slice(&message[..7]), false)
            .unwrap();
        send.send_data(Bytes::copy_from_slice(&message[7..]), true)
            .unwrap();
        let response = response.await.unwrap();
        let mut body = response.into_body();
        let mut raw = BytesMut::new();
        while let Some(data) = body.data().await {
            let data = data.unwrap();
            let _ = body.flow_control().release_capacity(data.len());
            raw.extend_from_slice(&data);
        }
        let trailers = body.trailers().await.unwrap().unwrap();
        assert_eq!(trailers["grpc-status"], "0");
        let mut payload = Vec::new();
        let mut raw = raw.freeze();
        while !raw.is_empty() {
            let length = u32::from_be_bytes(raw[1..5].try_into().unwrap()) as usize;
            raw.advance(5);
            let mut out = Vec::new();
            decode_hunk(raw.split_to(length), true, &mut out).unwrap();
            for chunk in out {
                payload.extend_from_slice(&chunk);
            }
        }
        assert_eq!(&payload[..5], b"hello");
        assert_eq!(payload.len(), 5 + 100_000);
        server.await.unwrap().abort();
    }
}
