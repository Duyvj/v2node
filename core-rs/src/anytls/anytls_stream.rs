//! AnyTLS Stream implementation
//!
//! A Stream represents a single multiplexed connection within an AnyTLS Session.
//! It implements AsyncRead and AsyncWrite for transparent integration.
//!
//! ## Shutdown Behavior
//!
//! Unlike many async stream implementations, `poll_shutdown` properly blocks until
//! the FIN frame is queued for transmission. This matches the Go reference
//! implementation which blocks on `streamClosed()` until the FIN is written.
//!
//! This is important because:
//! 1. The peer needs to receive the FIN to know the stream is done
//! 2. `copy_bidirectional` expects shutdown to complete before marking direction as done
//! 3. Best-effort FIN could be silently dropped if the channel is full

use super::anytls_client_session::{AnyTlsClientSession, OutgoingMessage};
use crate::async_stream::{AsyncPing, AsyncStream};
use bytes::Bytes;
use futures::task::AtomicWaker;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::PollSender;

use super::anytls_client_pool::SessionPool;
use crate::tcp::carrier_dialer::CarrierDialer;

struct PoolReturn {
    pool: std::sync::Weak<SessionPool>,
    session: std::sync::Weak<AnyTlsClientSession>,
    route: Arc<dyn CarrierDialer>,
}

impl PoolReturn {
    fn prepare(self) -> Option<(Self, Arc<AnyTlsClientSession>)> {
        self.session.upgrade().map(|session| (self, session))
    }

    fn release(self, session: Arc<AnyTlsClientSession>) {
        if let Some(pool) = self.pool.upgrade() {
            pool.release(session, self.route);
        } else {
            session.close();
        }
    }
}

struct Completion {
    // Peer completion must cancel queue reservations before publishing idle.
    write: WriteChannel,
    finished: bool,
    writer_disposed: bool,
    error: Option<String>,
    pool_return: Option<PoolReturn>,
    handoff: Option<(PoolReturn, Arc<AnyTlsClientSession>)>,
}

pub(super) struct StreamLifecycle {
    completion: parking_lot::Mutex<Completion>,
    write_waker: AtomicWaker,
    /// Server side: the client sent FIN. As in the reference implementation this closes the
    /// stream both ways: what the client sent before stays readable, writes fail.
    peer_closed: AtomicBool,
}

impl StreamLifecycle {
    fn new(write: WriteChannel) -> Self {
        Self {
            completion: parking_lot::Mutex::new(Completion {
                write,
                finished: false,
                writer_disposed: false,
                error: None,
                pool_return: None,
                handoff: None,
            }),
            write_waker: AtomicWaker::new(),
            peer_closed: AtomicBool::new(false),
        }
    }

    /// The client closed the stream (FIN): wake a writer so the relay ends instead of pulling
    /// more from the destination for a stream the client no longer reads.
    pub(super) fn close_by_peer(&self) {
        self.peer_closed.store(true, Ordering::Release);
        self.write_waker.wake();
    }

    pub(super) fn client(sender: mpsc::Sender<OutgoingMessage>) -> Self {
        Self::new(WriteChannel::Client {
            sender: PollSender::new(sender),
            flush: None,
        })
    }

    pub(super) fn finish(&self, error: Option<String>) {
        let write = {
            let mut state = self.completion.lock();
            if state.finished {
                return;
            }
            state.finished = true;
            state.error = error;
            // A woken caller may immediately drop the last stream keepalive.
            state.handoff = state.pool_return.take().and_then(PoolReturn::prepare);
            std::mem::replace(&mut state.write, WriteChannel::Closed)
        };
        // Dropping stored wakers can synchronously dispose of their stream.
        // Keep both those destructors and explicit wakeups outside the lock.
        drop(write);
        let return_to_pool = {
            let mut state = self.completion.lock();
            state.writer_disposed = true;
            state.handoff.take()
        };
        self.write_waker.wake();
        if let Some((return_to_pool, session)) = return_to_pool {
            return_to_pool.release(session);
        }
    }

    fn error(&self) -> Option<io::Error> {
        self.completion
            .lock()
            .error
            .as_ref()
            .map(|message| io::Error::new(io::ErrorKind::ConnectionRefused, message.clone()))
    }

    fn attach(&self, return_to_pool: PoolReturn) {
        let mut state = self.completion.lock();
        if state.writer_disposed {
            let handoff = return_to_pool.prepare();
            drop(state);
            if let Some((return_to_pool, session)) = handoff {
                return_to_pool.release(session);
            }
        } else if state.finished {
            // Completion may be disposing the detached writer on another
            // thread. Retain the handoff but do not publish idle before it ends.
            state.handoff = return_to_pool.prepare();
        } else {
            state.pool_return = Some(return_to_pool);
        }
    }
}

/// Buffer size for bounded channels (number of messages, not bytes)
/// Each message is typically a frame's worth of data (up to 64KB)
/// 16 messages = up to ~1MB buffered per direction per stream
pub const STREAM_CHANNEL_BUFFER: usize = 16;

/// Maximum data payload per frame (u16::MAX = 65535)
/// Writes larger than this must be chunked into multiple frames
const MAX_FRAME_DATA_SIZE: usize = 65535;

enum WriteChannel {
    Closed,
    Server(PollSender<(u32, Bytes)>),
    Client {
        sender: PollSender<OutgoingMessage>,
        flush: Option<oneshot::Receiver<()>>,
    },
}

impl WriteChannel {
    fn poll_pending_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if matches!(self, Self::Client { flush: Some(_), .. }) {
            self.poll_flush(cx)
        } else {
            Poll::Ready(Ok(()))
        }
    }
    fn poll_reserve(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        match self {
            Self::Closed => Poll::Ready(Err(())),
            Self::Server(sender) => sender.poll_reserve(cx).map_err(|_| ()),
            Self::Client { sender, .. } => sender.poll_reserve(cx).map_err(|_| ()),
        }
    }

    fn send_item(&mut self, (stream_id, data): (u32, Bytes)) -> Result<(), ()> {
        match self {
            Self::Closed => Err(()),
            Self::Server(sender) => sender.send_item((stream_id, data)).map_err(|_| ()),
            Self::Client { sender, .. } => {
                let message = if data.is_empty() {
                    OutgoingMessage::Fin { stream_id }
                } else {
                    OutgoingMessage::Data { stream_id, data }
                };
                sender.send_item(message).map_err(|_| ())
            }
        }
    }

    fn try_send_fin(&mut self, stream_id: u32) -> Result<(), ()> {
        match self {
            Self::Closed => Err(()),
            Self::Server(sender) => sender
                .get_ref()
                .ok_or(())?
                .try_send((stream_id, Bytes::new()))
                .map_err(|_| ()),
            Self::Client { sender, .. } => sender
                .get_ref()
                .ok_or(())?
                .try_send(OutgoingMessage::Fin { stream_id })
                .map_err(|_| ()),
        }
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Self::Client { sender, flush } = self else {
            return Poll::Ready(Ok(()));
        };
        if flush.is_none() {
            std::task::ready!(sender.poll_reserve(cx)).map_err(|_| io::ErrorKind::BrokenPipe)?;
            let (done, rx) = oneshot::channel();
            sender
                .send_item(OutgoingMessage::Flush { done })
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            *flush = Some(rx);
        }
        let result = std::task::ready!(Pin::new(flush.as_mut().unwrap()).poll(cx));
        *flush = None;
        Poll::Ready(result.map_err(|_| io::ErrorKind::BrokenPipe.into()))
    }
}

/// AnyTlsStream represents a multiplexed stream within an AnyTLS session
///
/// Reads come from data pushed by the session's recv loop.
/// Writes are sent to the session for framing and transmission.
///
/// Uses bounded channels with backpressure to prevent OOM during
/// speed-mismatched transfers.
pub struct AnyTlsStream {
    pub(super) peer: Option<std::net::SocketAddr>,
    /// Stream ID (unique within session)
    id: u32,

    /// Receiver for incoming data from session (bounded for backpressure)
    /// The session's recv loop pushes PSH frame data here
    data_rx: mpsc::Receiver<Bytes>,

    /// Buffer for partial reads - uses Bytes for O(1) advance without memmove
    read_buffer: Bytes,

    /// Offset into read_buffer for partial consumption
    read_offset: usize,

    /// Shared flag indicating session closure
    session_closed: Arc<AtomicBool>,

    /// Local stream closed flag (set once shutdown completes or stream is dropped)
    stream_closed: bool,

    /// Flag indicating shutdown is in progress (FIN being sent)
    /// This tracks the multi-poll cycle of poll_reserve -> send_item
    shutdown_in_progress: bool,
    fin_sent: bool,

    /// Flag to track if we've received EOF
    eof: bool,

    /// Keepalive reference to the session (client-side only)
    /// This ensures the session stays alive as long as any stream exists
    _session_keepalive: Option<Arc<AnyTlsClientSession>>,
    lifecycle: Arc<StreamLifecycle>,
    /// Accounting for a v2node user's stream (server side, set once the destination is read).
    meter: Option<crate::v2node::Meter>,
    /// Server side: the session's byte budget for queued outgoing data, and the permit held
    /// for the chunk being queued.
    budget: Option<tokio_util::sync::PollSemaphore>,
    budget_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// Server side: closes the session when this stream's FIN cannot be queued in time.
    session_cancel: Option<tokio_util::sync::CancellationToken>,
    /// Server side, UDP over the stream: after the client's FIN, reads fail once what it sent
    /// before is consumed and writes fail, so the UDP relay ends at once. Otherwise (TCP
    /// relays) writes are discarded so that the relay can still deliver the client's data.
    end_on_peer_close: bool,
}

/// How long a dropped server stream may wait to queue its FIN before the whole session is
/// closed (a client that reads nothing for this long is gone).
pub(super) const FIN_QUEUE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

impl AnyTlsStream {
    /// Create a new AnyTlsStream
    ///
    /// # Arguments
    /// * `id` - Stream ID
    /// * `data_rx` - Receiver for incoming data from session (bounded)
    /// * `data_tx` - Sender for outgoing data to session (bounded, wrapped in PollSender)
    /// * `session_closed` - Shared flag for session closure
    pub fn new(
        id: u32,
        data_rx: mpsc::Receiver<Bytes>,
        data_tx: mpsc::Sender<(u32, Bytes)>,
        session_closed: Arc<AtomicBool>,
    ) -> Self {
        Self {
            id,
            data_rx,
            read_buffer: Bytes::new(),
            read_offset: 0,
            session_closed,
            stream_closed: false,
            shutdown_in_progress: false,
            fin_sent: false,
            eof: false,
            _session_keepalive: None,
            lifecycle: Arc::new(StreamLifecycle::new(WriteChannel::Server(PollSender::new(
                data_tx,
            )))),
            peer: None,
            meter: None,
            budget: None,
            budget_permit: None,
            session_cancel: None,
            end_on_peer_close: false,
        }
    }

    /// UDP over this stream: the client's FIN ends it in both directions (see
    /// `end_on_peer_close`), and nothing is written, or billed, after it.
    pub(super) fn end_on_peer_close(&mut self) {
        self.end_on_peer_close = true;
    }

    fn closed_by_client() -> io::Error {
        io::Error::new(io::ErrorKind::BrokenPipe, "stream closed by the client")
    }

    /// Server side: queued data counts against the session's byte `budget` (the session gives
    /// the permits back as it writes or discards each chunk), and a FIN that cannot be queued
    /// closes the session through `cancel`.
    pub(super) fn with_session(
        mut self,
        budget: Arc<tokio::sync::Semaphore>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Self {
        self.budget = Some(tokio_util::sync::PollSemaphore::new(budget));
        self.session_cancel = Some(cancel);
        self
    }

    pub(super) fn lifecycle(&self) -> Arc<StreamLifecycle> {
        self.lifecycle.clone()
    }

    /// Create a new AnyTlsStream with a session keepalive reference
    ///
    /// This variant holds an Arc reference to the session, ensuring it stays
    /// alive as long as the stream exists. Used by client-side streams.
    pub(super) fn with_keepalive(
        id: u32,
        data_rx: mpsc::Receiver<Bytes>,
        session_closed: Arc<AtomicBool>,
        session: Arc<AnyTlsClientSession>,
        lifecycle: Arc<StreamLifecycle>,
    ) -> Self {
        Self {
            id,
            data_rx,
            read_buffer: Bytes::new(),
            read_offset: 0,
            session_closed,
            stream_closed: false,
            shutdown_in_progress: false,
            fin_sent: false,
            eof: false,
            _session_keepalive: Some(session),
            lifecycle,
            peer: None,
            meter: None,
            budget: None,
            budget_permit: None,
            session_cancel: None,
            end_on_peer_close: false,
        }
    }

    /// Get the stream ID
    pub fn id(&self) -> u32 {
        self.id
    }

    pub(super) fn close_read(&mut self) {
        self.data_rx.close();
    }

    /// From here on the stream's payload is counted and limited for the meter's user.
    pub(super) fn set_meter(&mut self, meter: crate::v2node::Meter) {
        self.meter = Some(meter);
    }

    pub(super) fn attach_pool(&self, pool: &Arc<SessionPool>, route: Arc<dyn CarrierDialer>) {
        self.lifecycle.attach(PoolReturn {
            pool: Arc::downgrade(pool),
            session: Arc::downgrade(self._session_keepalive.as_ref().unwrap()),
            route,
        });
    }

    fn finish(&self) {
        if let Some(session) = &self._session_keepalive {
            session.remove_stream(self.id);
        }
        self.lifecycle.finish(None);
    }

    /// Best-effort FIN send for Drop (cannot block in Drop)
    ///
    /// This is only used when the stream is dropped without being properly shutdown.
    /// It uses try_send which may fail if the channel is full, but that's acceptable
    /// for the Drop path since we can't block there.
    ///
    /// For proper shutdown semantics, use `poll_shutdown` which blocks until FIN is sent.
    fn send_fin_best_effort(&self, write: &mut WriteChannel) {
        // Don't abort pending data - just try to send FIN if there's room
        if write.try_send_fin(self.id).is_ok() {
            return;
        }
        if let Some(session) = &self._session_keepalive {
            session.close();
            return;
        }
        // Server: a lost FIN would leave the client's stream open forever. Wait for room in
        // the background; a session whose client reads nothing for that long is closed.
        let Some(cancel) = self.session_cancel.clone() else {
            return;
        };
        let sender = match write {
            WriteChannel::Server(sender) => sender.get_ref().cloned(),
            _ => None,
        };
        let (Some(sender), Ok(runtime)) = (sender, tokio::runtime::Handle::try_current()) else {
            cancel.cancel();
            return;
        };
        let id = self.id;
        runtime.spawn(async move {
            let queued = tokio::select! {
                result = tokio::time::timeout(FIN_QUEUE_TIMEOUT, sender.send((id, Bytes::new()))) => {
                    matches!(result, Ok(Ok(())))
                }
                _ = cancel.cancelled() => true,
            };
            if !queued {
                log::info!(
                    target: super::CLOSE_LOG_TARGET,
                    "AnyTLS session closed: the FIN of stream {id} could not be queued for {}s (the client takes nothing)",
                    FIN_QUEUE_TIMEOUT.as_secs()
                );
                cancel.cancel();
            }
        });
    }
}

impl AsyncRead for AnyTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.meter.is_none() || buf.remaining() == 0 {
            return this.poll_read_payload(cx, buf);
        }
        if let Some(meter) = &mut this.meter {
            std::task::ready!(meter.poll_read_ready(cx))?;
        }
        let before = buf.filled().len();
        std::task::ready!(this.poll_read_payload(cx, buf))?;
        if let Some(meter) = &mut this.meter {
            meter.on_read(buf.filled().len() - before);
        }
        Poll::Ready(Ok(()))
    }
}

impl AnyTlsStream {
    fn poll_read_payload(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        // Check EOF with empty buffer
        let remaining_in_buffer = self.read_buffer.len() - self.read_offset;
        if self.eof && remaining_in_buffer == 0 {
            return Poll::Ready(Ok(()));
        }

        // First, drain any buffered data (O(1) advance, no memmove)
        if remaining_in_buffer > 0 {
            let n = std::cmp::min(remaining_in_buffer, buf.remaining());
            buf.put_slice(&self.read_buffer[self.read_offset..self.read_offset + n]);
            self.read_offset += n;

            // Release buffer when fully consumed (allows memory to be freed)
            if self.read_offset >= self.read_buffer.len() {
                self.read_buffer = Bytes::new();
                self.read_offset = 0;
            }

            return Poll::Ready(Ok(()));
        }

        // Try to receive more data from the session
        match Pin::new(&mut self.data_rx).poll_recv(cx) {
            Poll::Ready(Some(data)) => {
                if data.is_empty() {
                    // Empty data signals EOF
                    self.eof = true;
                    return Poll::Ready(Ok(()));
                }

                let n = std::cmp::min(data.len(), buf.remaining());
                buf.put_slice(&data[..n]);

                // Buffer remaining data (O(1) - just keep the Bytes reference)
                if n < data.len() {
                    self.read_buffer = data;
                    self.read_offset = n;
                }

                Poll::Ready(Ok(()))
            }
            Poll::Ready(None) => {
                // Channel closed - EOF
                self.eof = true;
                if self.end_on_peer_close && self.lifecycle.peer_closed.load(Ordering::Acquire) {
                    // Not an orderly end of input that replies may follow: nothing can go
                    // back to the client, so the UDP relay must end now (the router drains
                    // replies for a while after a plain EOF).
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "stream closed by the client",
                    )));
                }
                Poll::Ready(self.lifecycle.error().map_or(Ok(()), Err))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AnyTlsStream {
    fn poll_write_payload(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let lifecycle = self.lifecycle.clone();
        lifecycle.write_waker.register(cx.waker());
        let mut completion = lifecycle.completion.lock();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if lifecycle.peer_closed.load(Ordering::Acquire) {
            if self.end_on_peer_close {
                return Poll::Ready(Err(Self::closed_by_client()));
            }
            // Nothing can reach the client any more. Discarded (not an error) so that the
            // relay keeps delivering what the client sent before its FIN; the relay ends as
            // soon as that is done (`closed_by_peer`).
            return Poll::Ready(Ok(buf.len()));
        }
        if completion.finished
            && completion.error.is_none()
            && !self.stream_closed
            && !self.shutdown_in_progress
        {
            // Discarding late uploads lets the relay drain its response after peer FIN
            // without aborting on a write error or touching a reused carrier.
            return Poll::Ready(Ok(buf.len()));
        }
        if self.stream_closed || completion.finished {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream closed",
            )));
        }

        if self.shutdown_in_progress {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream is shutting down",
            )));
        }

        if self.session_closed.load(Ordering::Relaxed) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "session closed",
            )));
        }

        std::task::ready!(completion.write.poll_pending_flush(cx))?;
        // Limit write size to max frame payload (u16::MAX = 65535)
        // This prevents protocol corruption from length field truncation
        let mut write_len = buf.len().min(MAX_FRAME_DATA_SIZE);
        // Server: the session's byte budget bounds what all its streams have queued.
        if let Some(budget) = &mut self.budget {
            if self.budget_permit.is_none() {
                match budget.poll_acquire_many(cx, write_len as u32) {
                    Poll::Ready(Some(permit)) => self.budget_permit = Some(permit),
                    Poll::Ready(None) => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "session closed",
                        )));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }
            if let Some(permit) = &self.budget_permit {
                write_len = write_len.min(permit.num_permits());
            }
        }
        // Use poll_reserve for backpressure - this will return Pending if channel is full
        match completion.write.poll_reserve(cx) {
            Poll::Ready(Ok(())) => {
                let data = Bytes::copy_from_slice(&buf[..write_len]);
                let id = self.id;
                match completion.write.send_item((id, data)) {
                    Ok(()) => {
                        // The session returns these permits once the chunk is written.
                        if let Some(mut permit) = self.budget_permit.take()
                            && let Some(used) = permit.split(write_len)
                        {
                            used.forget();
                        }
                        Poll::Ready(Ok(write_len))
                    }
                    Err(_) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "session channel closed",
                    ))),
                }
            }
            Poll::Ready(Err(_)) => {
                // Channel closed
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "session channel closed",
                )))
            }
            Poll::Pending => {
                // Channel full - backpressure! Return Pending to slow down the writer
                Poll::Pending
            }
        }
    }
}

impl AsyncWrite for AnyTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.lifecycle.peer_closed.load(Ordering::Acquire) {
            if this.end_on_peer_close {
                // UDP: the relay ends on this error; nothing is billed.
                return Poll::Ready(Err(Self::closed_by_client()));
            }
            // Discarded after the client's FIN: neither billed nor rate limited.
            return Poll::Ready(Ok(buf.len()));
        }
        if let Some(meter) = &mut this.meter {
            std::task::ready!(meter.poll_write_ready(cx))?;
        }
        let written = std::task::ready!(this.poll_write_payload(cx, buf))?;
        if let Some(meter) = &mut this.meter {
            meter.on_write(written);
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let lifecycle = self.lifecycle.clone();
        lifecycle.write_waker.register(cx.waker());
        let mut completion = lifecycle.completion.lock();
        if self.stream_closed || completion.finished {
            // The carrier may already belong to another lease. Its writer and
            // any obsolete flush barrier must not delay this terminal stream.
            return Poll::Ready(Ok(()));
        }
        std::task::ready!(completion.write.poll_flush(cx))?;
        // UoT flushes before every shutdown poll. That flush can consume the
        // pending FIN barrier; remember completion rather than enqueueing it again.
        if self.shutdown_in_progress && self.fin_sent {
            self.data_rx.close();
            self.stream_closed = true;
            drop(completion);
            self.finish();
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(meter) = &mut self.meter {
            meter.on_shutdown();
        }
        let lifecycle = self.lifecycle.clone();
        lifecycle.write_waker.register(cx.waker());
        let mut completion = lifecycle.completion.lock();
        if self.stream_closed || completion.finished {
            self.stream_closed = true;
            return Poll::Ready(Ok(()));
        }
        if self.session_closed.load(Ordering::Relaxed) {
            self.data_rx.close();
            self.stream_closed = true;
            let write = std::mem::replace(&mut completion.write, WriteChannel::Closed);
            drop(completion);
            drop(write);
            return Poll::Ready(Ok(()));
        }
        self.shutdown_in_progress = true;
        if !self.fin_sent {
            std::task::ready!(completion.write.poll_pending_flush(cx))?;
            std::task::ready!(completion.write.poll_reserve(cx))
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            let id = self.id;
            completion
                .write
                .send_item((id, Bytes::new()))
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            self.fin_sent = true;
        }
        std::task::ready!(completion.write.poll_flush(cx))?;
        self.data_rx.close();
        self.stream_closed = true;
        drop(completion);
        self.finish();
        Poll::Ready(Ok(()))
    }
}

impl Drop for AnyTlsStream {
    fn drop(&mut self) {
        let lifecycle = self.lifecycle.clone();
        let mut completion = lifecycle.completion.lock();
        // If stream wasn't properly shutdown, try best-effort FIN
        // This handles cases where the stream is dropped without calling shutdown()
        if !self.stream_closed && !self.fin_sent && !completion.finished {
            self.stream_closed = true;
            self.send_fin_best_effort(&mut completion.write);
        }
        drop(completion);
        self.finish();
    }
}

impl AsyncPing for AnyTlsStream {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        // AnyTLS doesn't have a ping mechanism at the stream level
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for AnyTlsStream {
    fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.peer
    }

    fn relay_guard(&self) -> Option<crate::v2node::RelayGuard> {
        self.meter.as_ref().map(crate::v2node::Meter::guard)
    }

    fn closed_by_peer(&self) -> bool {
        self.lifecycle.peer_closed.load(Ordering::Acquire)
    }

    fn refund_read(&mut self, bytes: u64) {
        if let Some(meter) = &mut self.meter {
            meter.refund_up(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn shutdown_keeps_buffered_and_queued_response_bytes_readable() {
        let (outgoing, _outgoing_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (incoming, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let mut stream =
            AnyTlsStream::new(1, incoming_rx, outgoing, Arc::new(AtomicBool::new(false)));
        incoming.send(Bytes::from_static(b"first")).await.unwrap();
        incoming.send(Bytes::from_static(b"second")).await.unwrap();
        let mut first = [0; 1];
        stream.read_exact(&mut first).await.unwrap();
        stream.shutdown().await.unwrap();
        assert!(stream.write_all(b"closed").await.is_err());
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await.unwrap();
        assert_eq!(first, *b"f");
        assert_eq!(rest, b"irstsecond");
    }

    #[tokio::test]
    async fn test_stream_write() {
        let (data_tx, mut data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (_incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Write data
        stream.write_all(b"hello").await.unwrap();

        // Verify data was sent to channel
        let (stream_id, data) = data_rx.recv().await.unwrap();
        assert_eq!(stream_id, 1);
        assert_eq!(data.as_ref(), b"hello");
    }

    #[tokio::test]
    async fn test_stream_read() {
        let (data_tx, _data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Send data to stream
        incoming_tx.send(Bytes::from("world")).await.unwrap();

        // Read data
        let mut buf = vec![0u8; 10];
        let n = stream.read(&mut buf).await.unwrap();

        assert_eq!(n, 5);
        assert_eq!(&buf[..n], b"world");
    }

    #[tokio::test]
    async fn test_stream_read_buffering() {
        let (data_tx, _data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Send larger data
        incoming_tx.send(Bytes::from("hello world")).await.unwrap();

        // Read in small chunks
        let mut buf = vec![0u8; 5];

        let n1 = stream.read(&mut buf).await.unwrap();
        assert_eq!(n1, 5);
        assert_eq!(&buf[..n1], b"hello");

        let n2 = stream.read(&mut buf).await.unwrap();
        assert_eq!(n2, 5);
        assert_eq!(&buf[..n2], b" worl");

        let n3 = stream.read(&mut buf).await.unwrap();
        assert_eq!(n3, 1);
        assert_eq!(&buf[..n3], b"d");
    }

    #[tokio::test]
    async fn test_stream_eof() {
        let (data_tx, _data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Close the channel
        drop(incoming_tx);

        // Read should return 0 (EOF)
        let mut buf = vec![0u8; 10];
        let n = stream.read(&mut buf).await.unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn test_stream_shutdown_sends_fin() {
        let (data_tx, mut data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (_incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(42, incoming_rx, data_tx, session_closed);

        // Shutdown the stream
        stream.shutdown().await.unwrap();

        // Should receive empty bytes (FIN signal)
        let (stream_id, data) = data_rx.recv().await.unwrap();
        assert_eq!(stream_id, 42);
        assert!(data.is_empty());
    }

    #[tokio::test]
    async fn test_stream_backpressure() {
        // Create a channel with very small buffer
        let (data_tx, mut data_rx) = mpsc::channel(2);
        let (_incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Fill the channel
        stream.write_all(b"msg1").await.unwrap();
        stream.write_all(b"msg2").await.unwrap();

        // Third write should succeed after we drain one
        let write_future = stream.write_all(b"msg3");

        // Drain one message to make room
        let _ = data_rx.recv().await.unwrap();

        // Now the write should complete
        write_future.await.unwrap();

        // Verify remaining messages
        let (_, data) = data_rx.recv().await.unwrap();
        assert_eq!(data.as_ref(), b"msg2");
        let (_, data) = data_rx.recv().await.unwrap();
        assert_eq!(data.as_ref(), b"msg3");
    }

    #[tokio::test]
    async fn test_shutdown_blocks_when_channel_full() {
        // Create a channel with very small buffer (2 slots)
        let (data_tx, mut data_rx) = mpsc::channel(2);
        let (_incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Fill the channel with data
        stream.write_all(b"msg1").await.unwrap();
        stream.write_all(b"msg2").await.unwrap();

        // Channel is now full - shutdown should block
        let shutdown_future = stream.shutdown();

        // Drain one message to make room for FIN
        let (_, data1) = data_rx.recv().await.unwrap();
        assert_eq!(data1.as_ref(), b"msg1");

        // Now shutdown should complete
        shutdown_future.await.unwrap();

        // Verify data was received before FIN
        let (_, data2) = data_rx.recv().await.unwrap();
        assert_eq!(data2.as_ref(), b"msg2");

        // FIN should be last (empty bytes)
        let (stream_id, fin) = data_rx.recv().await.unwrap();
        assert_eq!(stream_id, 1);
        assert!(fin.is_empty(), "FIN should be empty bytes");
    }

    #[tokio::test]
    async fn test_shutdown_preserves_data_order() {
        // Verify that data written before shutdown is sent before FIN
        let (data_tx, mut data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (_incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Write some data
        stream.write_all(b"data1").await.unwrap();
        stream.write_all(b"data2").await.unwrap();
        stream.write_all(b"data3").await.unwrap();

        // Then shutdown
        stream.shutdown().await.unwrap();

        // Verify order: data1, data2, data3, FIN
        let (_, d1) = data_rx.recv().await.unwrap();
        assert_eq!(d1.as_ref(), b"data1");

        let (_, d2) = data_rx.recv().await.unwrap();
        assert_eq!(d2.as_ref(), b"data2");

        let (_, d3) = data_rx.recv().await.unwrap();
        assert_eq!(d3.as_ref(), b"data3");

        let (_, fin) = data_rx.recv().await.unwrap();
        assert!(fin.is_empty(), "FIN should be last and empty");
    }

    #[tokio::test]
    async fn test_write_after_shutdown_fails() {
        let (data_tx, _data_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let (_incoming_tx, incoming_rx) = mpsc::channel(STREAM_CHANNEL_BUFFER);
        let session_closed = Arc::new(AtomicBool::new(false));

        let mut stream = AnyTlsStream::new(1, incoming_rx, data_tx, session_closed);

        // Shutdown the stream
        stream.shutdown().await.unwrap();

        // Write after shutdown should fail
        let result = stream.write_all(b"should fail").await;
        assert!(result.is_err());
    }
}
