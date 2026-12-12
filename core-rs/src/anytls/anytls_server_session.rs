//! AnyTLS Session implementation
//!
//! A Session manages multiple Streams over a single TLS connection,
//! handling framing, multiplexing, padding, and stream routing.

use crate::address::{Address, NetLocation};
use crate::anytls::anytls_padding::{CHECK_MARK, PaddingFactory, append_padding};
use crate::anytls::anytls_stream::{AnyTlsStream, STREAM_CHANNEL_BUFFER};
use crate::anytls::anytls_types::{Command, Frame, FrameCodec, StringMap};
use crate::async_stream::AsyncTargetedMessageStream;
use crate::client_proxy_selector::ClientProxySelector;
use crate::copy_bidirectional::copy_bidirectional;
use crate::copy_bidirectional_message::copy_bidirectional_message;
use crate::resolver::Resolver;
use crate::routing::{ServerStream, run_udp_routing};
use crate::socks_handler::read_location_direct;
use crate::uot::{UOT_V1_MAGIC_ADDRESS, UOT_V2_MAGIC_ADDRESS, UotV1ServerStream};
use crate::vless::VlessMessageStream;
use bytes::{Bytes, BytesMut};
use parking_lot::{Mutex as SyncMutex, RwLock};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Timeout for control frame writes (matches reference implementation)
const CONTROL_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

const STREAM_SETUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Frame buffer capacity a session keeps between writes; larger ones go back to the allocator.
const WRITE_BUF_KEEP: usize = 1024;

/// Messages (data chunks, FINs) the session's streams may queue for the client connection.
/// What they hold is bounded by [`OUTGOING_BUDGET_BYTES`]; the count only matters for small
/// chunks such as UoT datagrams.
const OUTGOING_CHANNEL_BUFFER: usize = STREAM_CHANNEL_BUFFER * 16;

/// Bytes of data the session's streams may queue for the client connection, all streams
/// together: what a session holds when its client stops reading.
const OUTGOING_BUDGET_BYTES: usize = 256 * 1024;

/// A session whose writes to the client make no progress for this long is closed (xray's
/// connection idle policy: the client is gone or reads nothing).
const OUTGOING_STALL_TIMEOUT: Duration = Duration::from_secs(120);

/// After this long in which the client sent nothing and took nothing (see
/// [`AnyTlsSession::note_written`]), a protocol v2 client gets a heartbeat request and the
/// session is closed if the client still sends nothing and takes nothing within
/// [`HEARTBEAT_TIMEOUT`]. A session without heartbeat (protocol v1, or no Settings) is closed
/// after `SESSION_IDLE + HEARTBEAT_TIMEOUT` without data either way (xray's `ConnectionIdle`:
/// the client sent nothing and no data was written toward it; a frozen client fed a trickle
/// is left to the write stall once the buffers are full). xray's watchdog only counts what the
/// client sends, which kills slow readers whose answer sits behind the download.
const SESSION_IDLE: Duration = Duration::from_secs(120);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

/// Data written to the client without the socket ever making a write wait: this much of it
/// shows that the client takes what it is sent (a client that stopped reading only absorbs
/// its receive buffer). Smaller amounts, such as a trickle into a frozen client, do not count.
const TAKEN_VOLUME: u64 = 1024 * 1024;

/// The client connection with a note of every write that had to wait for the socket: a
/// write that waited and then completed means the client acknowledged data, which a client
/// that stopped reading does not do once its receive buffer is full.
struct WriteWatch<IO> {
    io: IO,
    blocked: Arc<AtomicBool>,
}

impl<IO: AsyncRead + Unpin> AsyncRead for WriteWatch<IO> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for WriteWatch<IO> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let result = std::pin::Pin::new(&mut self.io).poll_write(cx, buf);
        if result.is_pending() {
            self.blocked.store(true, Ordering::Relaxed);
        }
        result
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let result = std::pin::Pin::new(&mut self.io).poll_flush(cx);
        if result.is_pending() {
            self.blocked.store(true, Ordering::Relaxed);
        }
        result
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// A stream in the session's table: where the client's data goes, and its lifecycle (to close
/// it when the client sends FIN).
struct StreamEntry {
    tx: mpsc::Sender<Bytes>,
    lifecycle: Arc<crate::anytls::anytls_stream::StreamLifecycle>,
}

async fn cancelled_fin(stream: &mut AnyTlsStream) {
    let _ = tokio::time::timeout(Duration::from_millis(250), stream.shutdown()).await;
}

async fn setup_timeout<T>(
    future: impl std::future::Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::time::timeout(STREAM_SETUP_TIMEOUT, future)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "AnyTLS stream setup timed out"))?
}

struct SessionRunGuard<'a>(&'a AnyTlsSession);

impl Drop for SessionRunGuard<'_> {
    fn drop(&mut self) {
        self.0.close_state();
    }
}

/// AnyTLS Session manages multiplexed streams over a connection
pub struct AnyTlsSession {
    /// Underlying connection (split into reader/writer)
    reader: Mutex<Box<dyn AsyncRead + Send + Unpin>>,
    writer: Mutex<Box<dyn AsyncWrite + Send + Unpin>>,

    /// Stream management (bounded channels for backpressure)
    streams: RwLock<HashMap<u32, StreamEntry>>,

    /// Streams the client closed (FIN) whose own FIN has not been sent yet: their queued data
    /// is discarded instead of written.
    closed_by_peer: SyncMutex<std::collections::HashSet<u32>>,

    /// Byte budget of queued outgoing data ([`OUTGOING_BUDGET_BYTES`]).
    outgoing_budget: Arc<tokio::sync::Semaphore>,

    /// When the client last sent anything (ms since `started`), for the idle watchdog.
    last_read_ms: std::sync::atomic::AtomicU64,
    /// When the client last showed that it takes what it is sent ([`Self::note_written`]).
    last_taken_ms: std::sync::atomic::AtomicU64,
    /// When stream data was last written toward the client (accepted by the socket), for
    /// sessions without heartbeat.
    last_data_written_ms: std::sync::atomic::AtomicU64,
    /// Set by [`WriteWatch`] when a write to the client had to wait for the socket.
    write_blocked: Arc<AtomicBool>,
    /// Bytes written without waiting since `last_taken_ms` ([`TAKEN_VOLUME`]).
    written_untaken: std::sync::atomic::AtomicU64,
    started: tokio::time::Instant,

    /// Active stream handler tasks (for cancellation on session close)
    stream_tasks: SyncMutex<HashMap<u32, JoinHandle<()>>>,

    /// Channel for receiving outgoing data from streams (bounded for backpressure)
    outgoing_rx: Mutex<mpsc::Receiver<(u32, Bytes)>>,
    outgoing_tx: mpsc::Sender<(u32, Bytes)>,

    /// Session state
    is_closed: Arc<AtomicBool>,
    cancel: CancellationToken,

    /// Padding configuration
    padding: Arc<PaddingFactory>,

    /// Client/Server mode
    is_client: bool,

    /// Padding state (client only)
    send_padding: AtomicBool,
    pkt_counter: AtomicU32,

    /// Buffering state (for initial settings+SYN coalescing)
    buffering: AtomicBool,
    buffer: Mutex<Vec<u8>>,

    /// Reusable write buffer to avoid allocations in hot path
    write_buf: Mutex<BytesMut>,

    /// Protocol version negotiation
    peer_version: AtomicU8,

    /// Server settings received
    received_client_settings: AtomicBool,

    // === Stream handling dependencies (server mode) ===
    /// Resolver for destination addresses (always required)
    resolver: Arc<dyn Resolver>,

    /// Proxy provider for routing decisions (always required - direct connect is dangerous)
    proxy_provider: Arc<ClientProxySelector>,

    /// UDP enabled for UoT support
    udp_enabled: bool,

    /// Authenticated user name for logging
    user_name: String,
    /// The v2node user that owns the session: each stream is admitted and metered for it.
    user: Option<Arc<crate::v2node::UserHandle>>,
    peer: Option<std::net::SocketAddr>,

    /// Initial data buffered during auth (to be prepended to first read)
    /// Uses std::sync::Mutex since it's only accessed once with no await points
    initial_data: std::sync::Mutex<Option<Box<[u8]>>>,
}

impl AnyTlsSession {
    /// Create a new server session with optional initial data that was buffered during auth.
    ///
    /// If `initial_data` is provided, it will be prepended to the first read in recv_loop.
    #[cfg(test)]
    pub fn new_server_with_initial_data<IO>(
        conn: IO,
        padding: Arc<PaddingFactory>,
        resolver: Arc<dyn Resolver>,
        proxy_provider: Arc<ClientProxySelector>,
        udp_enabled: bool,
        user_name: String,
        initial_data: Option<Box<[u8]>>,
    ) -> Arc<Self>
    where
        IO: crate::async_stream::AsyncStream + 'static,
    {
        Self::new_server_for_user(
            conn,
            padding,
            resolver,
            proxy_provider,
            udp_enabled,
            user_name,
            None,
            initial_data,
        )
    }

    /// As [`Self::new_server_with_initial_data`], for a session owned by a v2node user.
    #[allow(clippy::too_many_arguments)]
    pub fn new_server_for_user<IO>(
        conn: IO,
        padding: Arc<PaddingFactory>,
        resolver: Arc<dyn Resolver>,
        proxy_provider: Arc<ClientProxySelector>,
        udp_enabled: bool,
        user_name: String,
        user: Option<Arc<crate::v2node::UserHandle>>,
        initial_data: Option<Box<[u8]>>,
    ) -> Arc<Self>
    where
        IO: crate::async_stream::AsyncStream + 'static,
    {
        let peer = conn.peer_addr();
        let write_blocked = Arc::new(AtomicBool::new(false));
        let (reader, writer) = tokio::io::split(WriteWatch {
            io: conn,
            blocked: write_blocked.clone(),
        });
        // Use bounded channel for outgoing data to provide backpressure
        // Buffer size is per-session, shared across all streams
        let (outgoing_tx, outgoing_rx) = mpsc::channel(OUTGOING_CHANNEL_BUFFER);

        Arc::new(Self {
            peer,
            reader: Mutex::new(Box::new(reader)),
            writer: Mutex::new(Box::new(writer)),
            streams: RwLock::new(HashMap::new()),
            closed_by_peer: SyncMutex::new(std::collections::HashSet::new()),
            outgoing_budget: Arc::new(tokio::sync::Semaphore::new(OUTGOING_BUDGET_BYTES)),
            last_read_ms: std::sync::atomic::AtomicU64::new(0),
            last_taken_ms: std::sync::atomic::AtomicU64::new(0),
            last_data_written_ms: std::sync::atomic::AtomicU64::new(0),
            write_blocked,
            written_untaken: std::sync::atomic::AtomicU64::new(0),
            started: tokio::time::Instant::now(),
            stream_tasks: SyncMutex::new(HashMap::new()),
            outgoing_rx: Mutex::new(outgoing_rx),
            outgoing_tx,
            is_closed: Arc::new(AtomicBool::new(false)),
            cancel: CancellationToken::new(),
            padding,
            is_client: false,
            send_padding: AtomicBool::new(false), // Server doesn't pad by default
            pkt_counter: AtomicU32::new(0),
            buffering: AtomicBool::new(false),
            buffer: Mutex::new(Vec::new()),
            // Grown per frame and given back after it (`write_frame`): an idle session holds none.
            write_buf: Mutex::new(BytesMut::new()),
            peer_version: AtomicU8::new(0),
            received_client_settings: AtomicBool::new(false),
            // Stream handling dependencies (always required)
            resolver,
            proxy_provider,
            udp_enabled,
            user_name,
            user,
            initial_data: std::sync::Mutex::new(initial_data),
        })
    }

    /// Create a minimal server session for testing protocol framing.
    ///
    /// Uses stub resolver/proxy_provider that panic if stream forwarding is attempted.
    /// Use this only for testing protocol framing, not end-to-end stream handling.
    #[cfg(test)]
    pub fn new_server_test<IO>(conn: IO, padding: Arc<PaddingFactory>) -> Arc<Self>
    where
        IO: crate::async_stream::AsyncStream + 'static,
    {
        use crate::client_proxy_selector::ConnectRule;
        use crate::resolver::NativeResolver;

        let write_blocked = Arc::new(AtomicBool::new(false));
        let (reader, writer) = tokio::io::split(WriteWatch {
            io: conn,
            blocked: write_blocked.clone(),
        });
        // Use bounded channel for outgoing data to provide backpressure
        let (outgoing_tx, outgoing_rx) = mpsc::channel(OUTGOING_CHANNEL_BUFFER);

        // Create a "block all" proxy selector - tests that need real routing should
        // use the full constructor with proper dependencies
        let proxy_provider = Arc::new(ClientProxySelector::new(vec![ConnectRule::new(
            vec![],
            crate::client_proxy_selector::ConnectAction::Block,
        )]));

        Arc::new(Self {
            reader: Mutex::new(Box::new(reader)),
            writer: Mutex::new(Box::new(writer)),
            streams: RwLock::new(HashMap::new()),
            closed_by_peer: SyncMutex::new(std::collections::HashSet::new()),
            outgoing_budget: Arc::new(tokio::sync::Semaphore::new(OUTGOING_BUDGET_BYTES)),
            last_read_ms: std::sync::atomic::AtomicU64::new(0),
            last_taken_ms: std::sync::atomic::AtomicU64::new(0),
            last_data_written_ms: std::sync::atomic::AtomicU64::new(0),
            write_blocked,
            written_untaken: std::sync::atomic::AtomicU64::new(0),
            started: tokio::time::Instant::now(),
            stream_tasks: SyncMutex::new(HashMap::new()),
            outgoing_rx: Mutex::new(outgoing_rx),
            outgoing_tx,
            is_closed: Arc::new(AtomicBool::new(false)),
            cancel: CancellationToken::new(),
            padding,
            is_client: false,
            send_padding: AtomicBool::new(false),
            pkt_counter: AtomicU32::new(0),
            buffering: AtomicBool::new(false),
            buffer: Mutex::new(Vec::new()),
            write_buf: Mutex::new(BytesMut::new()),
            peer_version: AtomicU8::new(0),
            received_client_settings: AtomicBool::new(false),
            resolver: Arc::new(NativeResolver),
            proxy_provider,
            udp_enabled: false,
            user_name: String::new(),
            user: None,
            peer: None,
            initial_data: std::sync::Mutex::new(None),
        })
    }

    /// Check if the session is closed
    pub fn is_closed(&self) -> bool {
        self.is_closed.load(Ordering::Relaxed)
    }

    fn close_state(&self) {
        if self
            .is_closed
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            // Abort all active stream handler tasks first
            // This prevents memory leaks from hung tasks holding Arc<Self>
            {
                let mut tasks = self.stream_tasks.lock();
                for (stream_id, handle) in tasks.drain() {
                    log::trace!("Aborting stream task {}", stream_id);
                    handle.abort();
                }
            }

            // Clear all streams (drops senders, signals EOF to any remaining receivers)
            self.streams.write().clear();
            // Writers waiting for queue room fail instead of waiting forever.
            self.outgoing_budget.close();
            self.cancel.cancel();
        }
    }

    /// Close the session and allow a bounded transport shutdown.
    pub async fn close(&self) {
        self.close_state();
        if let Ok(mut writer) = self.writer.try_lock() {
            let _ = tokio::time::timeout(CONTROL_FRAME_TIMEOUT, writer.shutdown()).await;
        }
    }

    /// Get the peer protocol version
    pub fn peer_version(&self) -> u8 {
        self.peer_version.load(Ordering::Relaxed)
    }

    /// Run the session (blocking)
    ///
    /// This starts the receive loop and processes frames until the connection closes.
    /// New streams are handled internally using the configured resolver and proxy_provider.
    pub async fn run(self: &Arc<Self>) -> io::Result<()> {
        let _guard = SessionRunGuard(self);
        let result = tokio::select! {
            result = self.recv_loop() => result,
            _ = self.process_outgoing() => Ok(()),
            _ = self.watch_idle(), if !self.is_client => Ok(()),
            _ = self.cancel.cancelled() => Ok(()),
        };
        self.close().await;
        result
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn mark_read(&self) {
        self.last_read_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    fn mark_taken(&self) {
        self.last_taken_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    /// A write to the client completed. It shows that the client takes what it is sent when
    /// the write had to wait for the socket (the client acknowledged data to make room), or
    /// once [`TAKEN_VOLUME`] was written without waiting. A write that merely lands in the
    /// kernel's buffer (a trickle to a client that stopped reading, the server's own FIN)
    /// does not.
    fn note_written(&self, bytes: usize) {
        if self.write_blocked.swap(false, Ordering::Relaxed) {
            self.written_untaken.store(0, Ordering::Relaxed);
            self.mark_taken();
            return;
        }
        let total = self
            .written_untaken
            .fetch_add(bytes as u64, Ordering::Relaxed)
            + bytes as u64;
        if total >= TAKEN_VOLUME {
            self.written_untaken.store(0, Ordering::Relaxed);
            self.mark_taken();
        }
    }

    /// When the client last showed it is alive: sent something, or took what it was sent.
    fn last_alive_ms(&self) -> u64 {
        self.last_read_ms
            .load(Ordering::Relaxed)
            .max(self.last_taken_ms.load(Ordering::Relaxed))
    }

    /// Why the server closed the session, at `info` under v2node (see [`CLOSE_LOG_TARGET`]).
    fn log_close(&self, reason: std::fmt::Arguments<'_>) {
        let peer = self
            .peer
            .map_or_else(|| "unknown".to_string(), |peer| peer.to_string());
        let user = self
            .user
            .as_ref()
            .map_or(self.user_name.as_str(), |user| user.email());
        log::info!(target: crate::anytls::CLOSE_LOG_TARGET, "AnyTLS session from {peer} (user {user}) closed: {reason}");
    }

    /// xray's server session watchdog (`watchServerIdle`): after [`SESSION_IDLE`] without
    /// anything from the client, send a heartbeat; if the client still sends nothing within
    /// [`HEARTBEAT_TIMEOUT`], the session ends. Covers idle sessions without streams and
    /// clients that vanished or froze without closing the connection.
    ///
    /// Differences from xray, on purpose: a client that takes what it is sent also counts as
    /// alive ([`Self::note_written`]: a slow reader's answer to the heartbeat sits behind its
    /// download), and the heartbeat goes only to protocol v2 clients. A session without
    /// heartbeat (v1, or a client that sent no Settings) is closed after
    /// `SESSION_IDLE + HEARTBEAT_TIMEOUT` with no data either way (xray's `ConnectionIdle`).
    async fn watch_idle(&self) {
        let mut probe: Option<u64> = None;
        let mut wait = SESSION_IDLE;
        loop {
            tokio::time::sleep(wait).await;
            let last = self.last_alive_ms();
            if probe == Some(last) {
                self.log_close(format_args!(
                    "no answer to the heartbeat within {}s",
                    HEARTBEAT_TIMEOUT.as_secs()
                ));
                return;
            }
            probe = None;
            let idle = Duration::from_millis(self.now_ms().saturating_sub(last));
            if self.peer_version() < 2 {
                // xray's `ConnectionIdle`: data either way keeps the session, so quiet
                // streams in use (an idle SSH, a slow push read promptly) are not cut.
                let last = last.max(self.last_data_written_ms.load(Ordering::Relaxed));
                let idle = Duration::from_millis(self.now_ms().saturating_sub(last));
                let limit = SESSION_IDLE + HEARTBEAT_TIMEOUT;
                if idle >= limit {
                    self.log_close(format_args!(
                        "client without heartbeat (protocol v1 or no settings): no data either way for {}s",
                        limit.as_secs()
                    ));
                    return;
                }
                wait = limit - idle;
                continue;
            }
            if idle < SESSION_IDLE {
                wait = SESSION_IDLE - idle;
                continue;
            }
            probe = Some(last);
            wait = HEARTBEAT_TIMEOUT;
            let heartbeat = Frame::control(Command::HeartRequest, 0);
            // A write cut off by the timeout may leave part of a frame on the wire, which
            // would corrupt every stream after it: the session ends, as for control frames.
            match tokio::time::timeout(HEARTBEAT_TIMEOUT, self.write_frame(&heartbeat)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return,
                Err(_) => {
                    self.log_close(format_args!(
                        "the heartbeat could not be written within {}s",
                        HEARTBEAT_TIMEOUT.as_secs()
                    ));
                    return;
                }
            }
        }
    }

    fn log_stall(&self) {
        self.log_close(format_args!(
            "a write to the client made no progress for {}s (the client takes nothing)",
            OUTGOING_STALL_TIMEOUT.as_secs()
        ));
    }

    /// Process outgoing data from streams
    async fn process_outgoing(&self) {
        let mut rx = self.outgoing_rx.lock().await;

        while let Some((stream_id, data)) = rx.recv().await {
            if self.is_closed() {
                break;
            }

            // Check if this is a FIN signal (empty data)
            if data.is_empty() {
                // Send FIN frame
                let frame = Frame::control(Command::Fin, stream_id);
                match tokio::time::timeout(OUTGOING_STALL_TIMEOUT, self.write_frame(&frame)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        log::debug!("Failed to send FIN for stream {}: {}", stream_id, e)
                    }
                    Err(_) => {
                        self.log_stall();
                        break;
                    }
                }

                // Remove stream from map
                self.closed_by_peer.lock().remove(&stream_id);
                let mut streams = self.streams.write();
                streams.remove(&stream_id);
            } else {
                let len = data.len();
                // The client closed this stream: what is still queued for it goes nowhere.
                if self.closed_by_peer.lock().contains(&stream_id) {
                    self.outgoing_budget.add_permits(len);
                    continue;
                }
                // Send data frame
                let frame = Frame::data(stream_id, data);
                let result =
                    tokio::time::timeout(OUTGOING_STALL_TIMEOUT, self.write_frame(&frame)).await;
                self.outgoing_budget.add_permits(len);
                match result {
                    Ok(Ok(())) => self
                        .last_data_written_ms
                        .store(self.now_ms(), Ordering::Relaxed),
                    Ok(Err(e)) => {
                        log::debug!("Failed to send data for stream {}: {}", stream_id, e);
                        break;
                    }
                    Err(_) => {
                        self.log_stall();
                        break;
                    }
                }
            }
        }
    }

    /// Main receive loop - reads frames and dispatches them
    async fn recv_loop(self: &Arc<Self>) -> io::Result<()> {
        let mut buffer = BytesMut::with_capacity(8192);

        // Prepend any initial data that was buffered during auth
        if let Some(initial) = self.initial_data.lock().unwrap().take() {
            buffer.extend_from_slice(&initial);
        }

        loop {
            if self.is_closed() {
                return Ok(());
            }

            // Decode and process any frames already in buffer (from initial data)
            while let Some(frame) = FrameCodec::decode(&mut buffer)? {
                if let Err(e) = self.handle_frame(frame).await {
                    if crate::util::is_disconnect(&e) {
                        log::debug!("Error handling frame: {}", e);
                    } else {
                        log::warn!("Error handling frame: {}", e);
                    }
                    return Err(e);
                }
            }

            // Read more data from connection
            let n = {
                let mut reader = self.reader.lock().await;
                match reader.read_buf(&mut buffer).await {
                    Ok(0) => return Ok(()), // Connection closed
                    Ok(n) => {
                        self.mark_read();
                        n
                    }
                    Err(e) => return Err(e),
                }
            };

            log::trace!("Read {} bytes from connection", n);
        }
    }

    /// Handle a received frame
    async fn handle_frame(self: &Arc<Self>, frame: Frame) -> io::Result<()> {
        match frame.cmd {
            Command::Psh => {
                // Skip zero-length PSH frames (matches reference implementation)
                if frame.data.is_empty() {
                    log::trace!("Ignoring zero-length PSH for stream {}", frame.stream_id);
                    return Ok(());
                }

                // Data frame - forward to stream
                // Clone sender and release lock before async send to avoid deadlock
                let tx = {
                    let streams = self.streams.read();
                    streams.get(&frame.stream_id).map(|entry| entry.tx.clone())
                };
                if let Some(tx) = tx {
                    // Async send provides backpressure - blocks if stream channel is full
                    // This matches Go's channel behavior (head-of-line blocking)
                    if tx.send(frame.data).await.is_err() {
                        log::trace!("Stream {} channel closed", frame.stream_id);
                    }
                } else {
                    log::trace!("Data for unknown stream {}", frame.stream_id);
                }
            }

            Command::Syn => {
                // Stream open request (server side)
                if self.is_client {
                    log::warn!("Received SYN on client side");
                    return Ok(());
                }

                // Check if we've received client settings
                if !self.received_client_settings.load(Ordering::Relaxed) {
                    // Send alert - client must send settings first
                    let alert_frame = Frame::with_data(
                        Command::Alert,
                        0,
                        Bytes::from("client did not send its settings"),
                    );
                    self.write_control_frame(&alert_frame).await?;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "client did not send settings",
                    ));
                }

                let stream_id = frame.stream_id;
                if self.streams.read().contains_key(&stream_id) {
                    return Ok(());
                }
                let permit = if crate::resources::limits()
                    .max_streams_per_connection
                    .is_none_or(|limit| self.stream_tasks.lock().len() < limit)
                {
                    crate::resources::try_stream()
                } else {
                    None
                };
                let Some(permit) = permit else {
                    self.write_control_frame(&Frame::control(Command::Fin, stream_id))
                        .await?;
                    return Ok(());
                };
                // Hold task registration until spawn is recorded, so fast completion cannot
                // remove a missing handle and leave a completed task in the map.
                let mut tasks = self.stream_tasks.lock();
                if self.is_closed() || tasks.contains_key(&stream_id) {
                    return Ok(());
                }

                // Check if stream already exists and register atomically
                // This prevents race conditions with duplicate SYNs
                let stream_opt = {
                    let mut streams = self.streams.write();
                    use std::collections::hash_map::Entry;
                    match streams.entry(stream_id) {
                        Entry::Occupied(_) => {
                            log::warn!("Duplicate SYN for stream {}", stream_id);
                            None
                        }
                        Entry::Vacant(entry) => {
                            // Create new stream with bounded channel for backpressure
                            let (data_tx, data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
                            let mut stream = AnyTlsStream::new(
                                stream_id,
                                data_rx,
                                self.outgoing_tx.clone(),
                                Arc::clone(&self.is_closed),
                            )
                            .with_session(self.outgoing_budget.clone(), self.cancel.clone());
                            stream.peer = self.peer;
                            entry.insert(StreamEntry {
                                tx: data_tx,
                                lifecycle: stream.lifecycle(),
                            });
                            // A reused id starts clean (clients do not reuse ids).
                            self.closed_by_peer.lock().remove(&stream_id);
                            Some(stream)
                        }
                    }
                };

                if let Some(stream) = stream_opt {
                    let session = Arc::clone(self);
                    let handle = crate::network_tasks::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = session.handle_new_stream(stream).await {
                            log::debug!("AnyTLS stream {} error: {}", stream_id, e);
                        }
                        let mut tasks = session.stream_tasks.lock();
                        session.streams.write().remove(&stream_id);
                        tasks.remove(&stream_id);
                    });
                    tasks.insert(stream_id, handle);
                }
            }

            Command::SynAck => {
                // Server acknowledges stream (client side)
                if !self.is_client {
                    log::warn!("Received SYNACK on server side");
                    return Ok(());
                }

                // Handle SYNACK - for now just log
                if !frame.data.is_empty() {
                    let error_msg = String::from_utf8_lossy(&frame.data);
                    log::warn!(
                        "Stream {} error from server: {}",
                        frame.stream_id,
                        error_msg
                    );
                } else {
                    log::debug!("Stream {} acknowledged", frame.stream_id);
                }
            }

            Command::Fin => {
                // The client closed the stream, in both directions as in the reference
                // implementations (sing-anytls, xray): what it sent before stays readable,
                // writes fail so the relay ends, and data already queued for it is dropped.
                // Removing it from the map first means later frames for it are ignored.
                let entry = {
                    let mut streams = self.streams.write();
                    streams.remove(&frame.stream_id)
                };
                if let Some(entry) = entry {
                    self.closed_by_peer.lock().insert(frame.stream_id);
                    entry.lifecycle.close_by_peer();
                    // Dropping the only sender ends the stream's input after what is queued;
                    // waiting for room here would stall the whole session.
                    drop(entry.tx);
                }
            }

            Command::Waste => {
                // Padding - just discard
                log::trace!("Received {} bytes of padding", frame.data.len());
            }

            Command::Settings => {
                // Client settings (server side)
                if self.is_client {
                    return Ok(());
                }

                self.received_client_settings.store(true, Ordering::Relaxed);

                let settings = StringMap::from_bytes(&frame.data);

                // Check padding-md5
                if settings
                    .get("padding-md5")
                    .is_none_or(|client_md5| client_md5 != self.padding.md5())
                    && self.padding.raw_scheme().len() <= u16::MAX as usize
                {
                    // Send updated padding scheme
                    let update_frame = Frame::with_data(
                        Command::UpdatePaddingScheme,
                        0,
                        Bytes::copy_from_slice(self.padding.raw_scheme()),
                    );
                    self.write_control_frame(&update_frame).await?;
                }

                // Check client version
                if let Some(v) = settings
                    .get("v")
                    .and_then(|s| s.parse::<u8>().ok())
                    .filter(|&v| v >= 2)
                {
                    self.peer_version.store(v, Ordering::Relaxed);

                    // Send server settings
                    let mut server_settings = StringMap::new();
                    server_settings.insert("v", "2");
                    let settings_frame = Frame::with_data(
                        Command::ServerSettings,
                        0,
                        Bytes::from(server_settings.to_bytes()),
                    );
                    self.write_control_frame(&settings_frame).await?;
                }
            }

            Command::ServerSettings => {
                // Server settings (client side)
                if !self.is_client {
                    return Ok(());
                }

                let settings = StringMap::from_bytes(&frame.data);
                if let Some(v) = settings.get("v").and_then(|s| s.parse::<u8>().ok()) {
                    self.peer_version.store(v, Ordering::Relaxed);
                }
            }

            Command::UpdatePaddingScheme => {
                // Server updates padding scheme (client side)
                if !self.is_client {
                    return Ok(());
                }
                log::info!("Received padding scheme update from server");
                // Note: In a full implementation, we'd update the padding factory here
            }

            Command::Alert => {
                // Alert - fatal error
                let msg = String::from_utf8_lossy(&frame.data);
                // Text chosen by the client. xray ends the session and logs it at info
                // ("connection ends"): shown at v2node's info level, not at warning.
                log::warn!("Received alert: {}", msg);
                return Err(io::Error::other(msg.to_string()));
            }

            Command::HeartRequest => {
                // Send heart response
                let response = Frame::control(Command::HeartResponse, frame.stream_id);
                self.write_control_frame(&response).await?;
            }

            Command::HeartResponse => {
                // Heartbeat response - just acknowledge
                log::trace!("Received heartbeat response");
            }
        }

        Ok(())
    }

    /// Write a frame to the connection with padding applied
    async fn write_frame(&self, frame: &Frame) -> io::Result<()> {
        // Use reusable write buffer to avoid allocation
        let mut write_buf = self.write_buf.lock().await;
        write_buf.clear();
        frame.encode_into(&mut write_buf)?;

        // Handle buffering
        if self.buffering.load(Ordering::Relaxed) {
            let mut buffer = self.buffer.lock().await;
            buffer.extend_from_slice(&write_buf);
            return Ok(());
        }

        // Flush any buffered data
        {
            let mut buffer = self.buffer.lock().await;
            if !buffer.is_empty() {
                // Prepend buffered data
                let mut combined = BytesMut::from(&buffer[..]);
                combined.extend_from_slice(&write_buf);
                write_buf.clear();
                write_buf.extend_from_slice(&combined);
                buffer.clear();
            }
        }

        // Apply padding if enabled
        if self.send_padding.load(Ordering::Relaxed) {
            // Use fetch_add + 1 to match Go's Add() semantics (returns new value)
            // This ensures packets 1-7 get padded (not 0-7), matching reference implementations
            let pkt = self.pkt_counter.fetch_add(1, Ordering::SeqCst) + 1;

            if pkt < self.padding.stop() {
                // Need to take ownership for padding function
                let data = write_buf.split();
                let len = data.len();
                self.write_with_padding(data, pkt).await?;
                self.note_written(len);
                return Ok(());
            } else {
                self.send_padding.store(false, Ordering::Relaxed);
            }
        }

        // Write directly
        let mut writer = self.writer.lock().await;
        writer.write_all(&write_buf).await?;
        let len = write_buf.len();
        // Kept while more frames are queued (a transfer in progress), given back once the
        // queue is empty so that an idle session holds no frame buffer.
        if write_buf.capacity() > WRITE_BUF_KEEP
            && self.outgoing_tx.capacity() == self.outgoing_tx.max_capacity()
        {
            *write_buf = BytesMut::new();
        }
        writer.flush().await?;
        self.note_written(len);
        Ok(())
    }

    /// Write data with padding applied according to scheme
    async fn write_with_padding(&self, mut data: BytesMut, pkt: u32) -> io::Result<()> {
        let pkt_sizes = self.padding.generate_record_payload_sizes(pkt);

        let mut writer = self.writer.lock().await;

        for size in pkt_sizes {
            if size == CHECK_MARK {
                if data.is_empty() {
                    break;
                }
                continue;
            }

            let size = size as usize;

            if data.len() > size {
                writer.write_all(&data[..size]).await?;
                data = data.split_off(size);
            } else {
                let payload_len = data.len();
                if data.is_empty() {
                    append_padding(&mut data, size, false);
                } else {
                    append_padding(&mut data, size - payload_len, true);
                }
                writer.write_all(&data).await?;
                data.clear();
            }
        }

        if !data.is_empty() {
            writer.write_all(&data).await?;
        }

        writer.flush().await
    }

    /// Send SYNACK for a stream (server side, protocol v2)
    pub async fn send_synack(&self, stream_id: u32, error: Option<&str>) -> io::Result<()> {
        if self.peer_version() < 2 {
            return Ok(());
        }

        let frame = if let Some(err) = error {
            Frame::with_data(Command::SynAck, stream_id, Bytes::from(err.to_string()))
        } else {
            Frame::control(Command::SynAck, stream_id)
        };

        self.write_control_frame(&frame).await
    }

    /// Write a control frame with timeout
    ///
    /// Control frames (Settings, Alert, SYNACK, etc.) should complete quickly.
    /// If they timeout, the connection is likely dead and should be closed.
    async fn write_control_frame(&self, frame: &Frame) -> io::Result<()> {
        match tokio::time::timeout(CONTROL_FRAME_TIMEOUT, self.write_frame(frame)).await {
            Ok(result) => result,
            Err(_) => {
                log::warn!(
                    "Control frame write timed out after {:?}, closing session",
                    CONTROL_FRAME_TIMEOUT
                );
                self.close().await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "control frame write timed out",
                ))
            }
        }
    }

    /// Handle a new stream by reading destination and routing appropriately
    async fn handle_new_stream(&self, mut stream: AnyTlsStream) -> io::Result<()> {
        let stream_id = stream.id();

        // Read destination address (SOCKS5 address format)
        let destination = setup_timeout(read_location_direct(&mut stream)).await?;

        log::debug!(
            "AnyTLS stream {} (user: {}) -> {}",
            stream_id,
            self.user_name,
            destination
        );

        // xray admits each stream at dispatch, once its destination is known.
        let mut meter = None;
        if let Some(user) = &self.user {
            match user.admit(self.peer) {
                Ok(conn) => meter = Some(crate::v2node::Meter::new(conn)),
                Err(error) => {
                    let _ = self.send_synack(stream_id, Some(&error.to_string())).await;
                    let _ = tokio::time::timeout(CONTROL_FRAME_TIMEOUT, stream.shutdown()).await;
                    return Err(error);
                }
            }
        }

        // Check for UoT magic addresses. Their meter goes on the datagram stream, so that only
        // datagram payload is counted (as xray does), not the UoT header and packet framing.
        if let Address::Hostname(host) = destination.address() {
            // Boxed: the rarer UDP relays should not size every TCP stream's task.
            if host == UOT_V2_MAGIC_ADDRESS {
                return Box::pin(self.handle_uot_v2(stream, meter)).await;
            } else if host == UOT_V1_MAGIC_ADDRESS {
                return Box::pin(self.handle_uot_v1(stream, meter)).await;
            }
        }
        if let Some(meter) = meter {
            stream.set_meter(meter);
        }

        // Regular TCP forwarding with proper routing
        self.handle_tcp_forward(stream, destination).await
    }

    /// Handle regular TCP forwarding with ClientProxySelector routing
    async fn handle_tcp_forward(
        &self,
        mut stream: AnyTlsStream,
        destination: NetLocation,
    ) -> io::Result<()> {
        let stream_id = stream.id();

        let prepared = match crate::tcp::ingress::PreparedTcp::new(
            &self.proxy_provider,
            destination.clone(),
            Vec::new(),
        ) {
            Ok(prepared) => prepared.with_source(self.peer),
            Err(error) => {
                let message = format!("connect failed: {error}");
                let _ = self.send_synack(stream_id, Some(&message)).await;
                let _ = tokio::time::timeout(CONTROL_FRAME_TIMEOUT, stream.shutdown()).await;
                return Err(error);
            }
        };
        let optimistic = prepared.needs_sniff_read();
        if optimistic {
            self.send_synack(stream_id, None).await?;
        }
        // Boxed so that the stream task is not sized by setup futures for its whole life.
        let setup = Box::pin(async {
            let route =
                setup_timeout(prepared.route(&mut stream, &self.proxy_provider, &self.resolver))
                    .await?;
            setup_timeout(route.connect(&self.resolver)).await
        });
        let routed = match setup.await {
            Ok(result) => result,
            Err(error) => {
                if !optimistic {
                    let message = format!("connect failed: {error}");
                    let _ = self.send_synack(stream_id, Some(&message)).await;
                }
                let _ = tokio::time::timeout(CONTROL_FRAME_TIMEOUT, stream.shutdown()).await;
                return Err(error);
            }
        };

        match routed.setup {
            Some(client_result) => {
                let mut client_stream = client_result.client_stream;
                let flow = client_stream.flow().cloned();

                if !optimistic {
                    let synack = self.send_synack(stream_id, None);
                    tokio::pin!(synack);
                    tokio::select! {
                        result = &mut synack => result?,
                        _ = crate::control::tracked_stream::wait_cancel(flow.as_deref()) => {
                            drop(client_stream);
                            stream.close_read();
                            // Finish the bounded control write; truncating a shared frame corrupts siblings.
                            let _ = synack.await;
                            cancelled_fin(&mut stream).await;
                            return Err(crate::control::tracked_stream::cancelled());
                        }
                    }
                }
                if let Some(data) = client_result.early_data
                    && let Err(error) = crate::control::tracked_stream::during_flow(
                        flow.as_deref(),
                        setup_timeout(async {
                            stream.write_all(&data).await?;
                            stream.flush().await
                        }),
                    )
                    .await
                {
                    drop(client_stream);
                    stream.close_read();
                    if flow.as_ref().is_some_and(|flow| flow.cancel.is_cancelled()) {
                        cancelled_fin(&mut stream).await;
                    }
                    return Err(error);
                }
                if !routed.prefix.is_empty()
                    && let Err(error) = crate::control::tracked_stream::during_flow(
                        flow.as_deref(),
                        setup_timeout(async {
                            client_stream.write_all(&routed.prefix).await?;
                            client_stream.flush().await
                        }),
                    )
                    .await
                {
                    drop(client_stream);
                    stream.close_read();
                    if flow.as_ref().is_some_and(|flow| flow.cancel.is_cancelled()) {
                        cancelled_fin(&mut stream).await;
                    }
                    return Err(error);
                }

                drop(routed.prefix);
                log::debug!("AnyTLS stream {} connected to destination", stream_id);

                // Bidirectional copy
                let result =
                    copy_bidirectional(&mut stream, &mut *client_stream, false, false).await;

                let cancelled = tokio::select! {
                    biased;
                    _ = crate::control::tracked_stream::wait_cancel(flow.as_deref()) => true,
                    _ = tokio::time::timeout(CONTROL_FRAME_TIMEOUT, async {
                        let _ = stream.shutdown().await;
                        let _ = client_stream.shutdown().await;
                    }) => false,
                };
                if cancelled {
                    drop(client_stream);
                    stream.close_read();
                    cancelled_fin(&mut stream).await;
                }

                if let Err(e) = &result {
                    log::debug!("AnyTLS stream {} ended: {}", stream_id, e);
                } else {
                    log::debug!("AnyTLS stream {} completed", stream_id);
                }

                result
            }
            None => {
                if !optimistic {
                    let error_msg = format!("blocked by rules: {}", destination);
                    let _ = self.send_synack(stream_id, Some(&error_msg)).await;
                }

                log::debug!("AnyTLS stream {} blocked by rules", stream_id);
                let _ = tokio::time::timeout(CONTROL_FRAME_TIMEOUT, stream.shutdown()).await;
                Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("Connection to {} blocked by rules", destination),
                ))
            }
        }
    }

    /// Handle UoT V2 stream (sp.v2.udp-over-tcp.arpa)
    async fn handle_uot_v2(
        &self,
        mut stream: AnyTlsStream,
        meter: Option<crate::v2node::Meter>,
    ) -> io::Result<()> {
        let stream_id = stream.id();
        stream.end_on_peer_close();
        if !self.udp_enabled {
            log::debug!(
                "AnyTLS stream {} UoT V2 rejected: UDP not enabled",
                stream_id
            );
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "UDP not enabled for AnyTLS",
            ));
        }

        // Read UoT V2 request header: isConnect(u8) + destination(SOCKS5 format)
        let (is_connect, destination) = setup_timeout(async {
            Ok((
                stream.read_u8().await?,
                read_location_direct(&mut stream).await?,
            ))
        })
        .await?;

        log::debug!(
            "AnyTLS stream {} UoT V2 (user: {}, connect={}) -> {}",
            stream_id,
            self.user_name,
            is_connect,
            destination
        );

        if is_connect == 1 {
            // V2 Connect Mode: Single destination, length-prefixed packets
            self.handle_uot_v2_connect(stream, destination, meter).await
        } else {
            // V2 Non-Connect: Same as V1 (multi-destination)
            self.handle_uot_multi_destination(stream, meter).await
        }
    }

    /// Handle UoT V1 stream (sp.udp-over-tcp.arpa) - multi-destination mode
    async fn handle_uot_v1(
        &self,
        mut stream: AnyTlsStream,
        meter: Option<crate::v2node::Meter>,
    ) -> io::Result<()> {
        let stream_id = stream.id();
        stream.end_on_peer_close();
        if !self.udp_enabled {
            log::debug!(
                "AnyTLS stream {} UoT V1 rejected: UDP not enabled",
                stream_id
            );
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "UDP not enabled for AnyTLS",
            ));
        }

        log::debug!(
            "AnyTLS stream {} UoT V1 (user: {})",
            stream_id,
            self.user_name
        );

        self.handle_uot_multi_destination(stream, meter).await
    }

    /// Handle UoT V2 Connect Mode (single destination)
    async fn handle_uot_v2_connect(
        &self,
        mut stream: AnyTlsStream,
        destination: NetLocation,
        meter: Option<crate::v2node::Meter>,
    ) -> io::Result<()> {
        let stream_id = stream.id();

        let prepared =
            match crate::routing::ingress::PreparedUdp::new(&self.proxy_provider, destination) {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.fail_udp(&mut stream, false, &format!("UDP connect failed: {error}"))
                        .await;
                    return Err(error);
                }
            };
        let optimistic = prepared.needs_sniff(&self.proxy_provider);
        if optimistic {
            self.send_synack(stream_id, None).await?;
        }
        let mut server_stream = crate::routing::ingress::PeekMessageStream::new(
            crate::v2node::MeteredMessageStream::new(VlessMessageStream::new(&mut stream), meter),
        );
        // Only routing permission errors are policy blocks; dial errors retain their kind.
        let setup = match setup_timeout(prepared.route(
            &mut server_stream,
            &self.proxy_provider,
            &self.resolver,
        ))
        .await
        {
            Ok(route) => setup_timeout(route.with_source(self.peer).connect(&self.resolver)).await,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                drop(server_stream);
                self.fail_udp(&mut stream, optimistic, "UDP blocked by rules")
                    .await;
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "UDP blocked by rules",
                ));
            }
            Err(error) => Err(error),
        };
        let setup = match setup {
            Ok(setup) => setup,
            Err(error) => {
                drop(server_stream);
                self.fail_udp(
                    &mut stream,
                    optimistic,
                    &format!("UDP connect failed: {error}"),
                )
                .await;
                return Err(error);
            }
        };
        let flow = setup.stream.flow().cloned();
        let synack = async {
            if !optimistic {
                self.send_synack(stream_id, None).await
            } else {
                Ok(())
            }
        };
        tokio::pin!(synack);
        tokio::select! {
            result = &mut synack => result?,
            _ = crate::control::tracked_stream::wait_cancel(flow.as_deref()) => {
                drop(setup.stream);
                drop(server_stream);
                stream.close_read();
                // A partially written shared control frame must finish before FIN.
                let _ = synack.await;
                cancelled_fin(&mut stream).await;
                return Err(crate::control::tracked_stream::cancelled());
            }
        }
        let mut client_stream = setup.stream;
        let result = crate::control::tracked_stream::during_flow(
            flow.as_deref(),
            copy_bidirectional_message(&mut server_stream, &mut client_stream, false, false),
        )
        .await;
        let cancelled = tokio::select! {
            biased;
            _ = crate::control::tracked_stream::wait_cancel(flow.as_deref()) => true,
            _ = async {
                futures::join!(
                    crate::util::shutdown_message_stream(&mut server_stream),
                    crate::util::shutdown_message_stream(&mut client_stream),
                );
            } => false,
        };
        drop(server_stream);
        if cancelled {
            drop(client_stream);
            stream.close_read();
            cancelled_fin(&mut stream).await;
        }
        result
    }

    async fn fail_udp(&self, stream: &mut AnyTlsStream, optimistic: bool, message: &str) {
        if !optimistic {
            let _ = self.send_synack(stream.id(), Some(message)).await;
            return;
        }
        stream.close_read();
        if !matches!(
            tokio::time::timeout(CONTROL_FRAME_TIMEOUT, stream.shutdown()).await,
            Ok(Ok(()))
        ) {
            // Drop cannot reliably queue FIN on a saturated server channel.
            self.close_state();
        }
    }

    /// Handle UoT multi-destination mode (V1 and V2 non-connect)
    ///
    /// Uses connect_udp for proper proxy chaining support.
    async fn handle_uot_multi_destination(
        &self,
        stream: AnyTlsStream,
        meter: Option<crate::v2node::Meter>,
    ) -> io::Result<()> {
        let stream_id = stream.id();

        log::debug!(
            "AnyTLS stream {} UoT multi-dest: starting per-destination routing",
            stream_id
        );

        // Wrap AnyTlsStream as AsyncTargetedMessageStream (UotV1ServerStream)
        let server_stream: Box<dyn AsyncTargetedMessageStream> = Box::new(
            crate::v2node::MeteredTargetedStream::new(UotV1ServerStream::new_uot(stream), meter),
        );

        // Send successful SYNACK (protocol v2)
        let _ = self.send_synack(stream_id, None).await;

        // Run per-destination routing
        let result = run_udp_routing(
            ServerStream::Targeted(server_stream),
            self.proxy_provider.clone(),
            self.resolver.clone(),
            false, // no initial flush needed
        )
        .await;

        if let Err(e) = &result {
            log::debug!("AnyTLS stream {} UoT multi-dest ended: {}", stream_id, e);
        } else {
            log::debug!("AnyTLS stream {} UoT multi-dest completed", stream_id);
        }

        result
    }
}

#[cfg(test)]
mod tests;
