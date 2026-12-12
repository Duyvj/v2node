//! Per-connection accounting for an admitted user: traffic counters, the shared speed-limit
//! bucket, removal of the user, and xray's idle policy (`core/core.go`).
//!
//! A [`Meter`] sits at the payload side of the client-facing stream, where xray's dispatcher
//! has its `SizeStatWriter` and rate-limit writers: bytes read from the client are uplink,
//! bytes written to it are downlink.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::WaitForCancellationFutureOwned;

use super::user::Conn;
use crate::address::NetLocation;
use crate::async_stream::{
    AsyncFlushMessage, AsyncMessageStream, AsyncPing, AsyncReadMessage, AsyncReadSessionMessage,
    AsyncReadTargetedMessage, AsyncSessionMessageStream, AsyncShutdownMessage, AsyncStream,
    AsyncTargetedMessageStream, AsyncWriteMessage, AsyncWriteSessionMessage,
    AsyncWriteSourcedMessage, MessageSessionId,
};
use crate::tcp::tcp_handler::TcpServerSetupResult;

/// xray policy level 0 as v2node sets it: `ConnectionIdle`, `DownlinkOnly`, `UplinkOnly`.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const DOWNLINK_ONLY_TIMEOUT: Duration = Duration::from_secs(4);
const UPLINK_ONLY_TIMEOUT: Duration = Duration::from_secs(2);

const UPLINK_DONE: u8 = 1;
const DOWNLINK_DONE: u8 = 2;

/// Origin of the millisecond activity marks. Set a day back so that it also precedes the
/// clock of every runtime in the unit tests, where paused clocks advance independently.
static CLOCK_BASE: LazyLock<tokio::time::Instant> = LazyLock::new(|| {
    let now = tokio::time::Instant::now();
    now.checked_sub(Duration::from_secs(86_400)).unwrap_or(now)
});

pub(super) fn now_ms() -> u64 {
    CLOCK_BASE.elapsed().as_millis() as u64
}

fn removed() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "user removed")
}

impl Conn {
    fn touch(&self) {
        // A throttle sleep may have pushed the mark into the future; keep the later one.
        self.last_active_ms.fetch_max(now_ms(), Ordering::Relaxed);
    }

    fn throttled(&self, wait: Duration) {
        self.last_active_ms
            .fetch_max(now_ms() + wait.as_millis() as u64, Ordering::Relaxed);
    }

    fn mark(&self, phase: u8) {
        if self.phase.fetch_or(phase, Ordering::Relaxed) & phase == 0 {
            // The shorter timeout runs from the half-close, not from the last payload
            // (xray's `timer.SetTimeout`).
            self.touch();
            self.phase_changed.notify_one();
        }
    }

    /// Resolves when the relay must stop: the user was removed, or the connection was idle
    /// for longer than the policy allows.
    async fn stopped(self: Arc<Self>) -> std::io::Error {
        loop {
            let timeout = match self.phase.load(Ordering::Relaxed) {
                0 => IDLE_TIMEOUT,
                UPLINK_DONE => DOWNLINK_ONLY_TIMEOUT,
                _ => UPLINK_ONLY_TIMEOUT,
            };
            let deadline = *CLOCK_BASE
                + Duration::from_millis(self.last_active_ms.load(Ordering::Relaxed))
                + timeout;
            tokio::select! {
                () = self.user.cancelled().cancelled() => return removed(),
                () = self.phase_changed.notified() => {}
                () = tokio::time::sleep_until(deadline) => {
                    let idle_since = self.last_active_ms.load(Ordering::Relaxed);
                    if now_ms() >= idle_since + timeout.as_millis() as u64 {
                        return std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "connection idle",
                        );
                    }
                }
            }
        }
    }
}

/// Handed to the relay loop, which races it against the copy: a half-closed relay polls
/// neither side of a metered stream, so the stream cannot enforce these itself.
#[derive(Clone)]
pub struct RelayGuard(Arc<Conn>);

impl RelayGuard {
    pub async fn stopped(self) -> std::io::Error {
        self.0.stopped().await
    }

    /// Resolves when the user is removed (the idle policy aside: used once the relay has its
    /// own limits, after a client FIN).
    pub async fn removed(self) -> std::io::Error {
        self.0.user.cancelled().cancelled().await;
        removed()
    }
}

/// Accounting state embedded in a client-facing stream.
pub struct Meter {
    conn: Arc<Conn>,
    removed: Pin<Box<WaitForCancellationFutureOwned>>,
    read_delay: Option<Pin<Box<tokio::time::Sleep>>>,
    write_delay: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Protocol bytes about to be written that are not payload.
    uncounted_down: usize,
}

impl Meter {
    pub fn new(conn: Arc<Conn>) -> Self {
        let removed = Box::pin(conn.user.cancelled().clone().cancelled_owned());
        Self {
            conn,
            removed,
            read_delay: None,
            write_delay: None,
            uncounted_down: 0,
        }
    }

    pub fn with_uncounted_down(mut self, bytes: usize) -> Self {
        self.uncounted_down = bytes;
        self
    }

    pub fn guard(&self) -> RelayGuard {
        RelayGuard(self.conn.clone())
    }

    /// A second meter of the same admitted connection, for a relay whose directions run in
    /// separate tasks (QUIC UDP sessions): same counters, bucket and removal.
    pub fn fork(&self) -> Self {
        Self::new(self.conn.clone())
    }

    fn poll_removed(&mut self, cx: &mut Context<'_>) -> std::io::Result<()> {
        if self.conn.user.cancelled().is_cancelled() {
            return Err(removed());
        }
        match self.removed.as_mut().poll(cx) {
            Poll::Ready(()) => Err(removed()),
            Poll::Pending => Ok(()),
        }
    }

    fn poll_delay(
        delay: &mut Option<Pin<Box<tokio::time::Sleep>>>,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        if let Some(sleep) = delay {
            std::task::ready!(sleep.as_mut().poll(cx));
            *delay = None;
        }
        Poll::Ready(())
    }

    fn take(&self, bytes: usize) -> Option<Pin<Box<tokio::time::Sleep>>> {
        let wait = self.conn.bucket.as_ref()?.take(bytes as i64);
        if wait.is_zero() {
            return None;
        }
        self.conn.throttled(wait);
        Some(Box::pin(tokio::time::sleep(wait)))
    }

    /// Call before reading from the client.
    pub fn poll_read_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_removed(cx)?;
        std::task::ready!(Self::poll_delay(&mut self.read_delay, cx));
        Poll::Ready(Ok(()))
    }

    /// Call with the payload bytes just read from the client; zero is end of stream.
    pub fn on_read(&mut self, bytes: usize) {
        if bytes == 0 {
            self.conn.mark(UPLINK_DONE);
            return;
        }
        self.on_uplink(bytes);
    }

    /// Uplink payload that is never empty-means-EOF (datagrams).
    pub fn on_uplink(&mut self, bytes: usize) {
        self.conn.add_up(bytes);
        self.conn.touch();
        self.read_delay = self.take(bytes);
    }

    /// Uplink already counted that the relay could not deliver: taken off the counter (never
    /// below zero, the counter may have been reported meanwhile). The rate bucket keeps it.
    pub fn refund_up(&mut self, bytes: u64) {
        self.conn.sub_up(bytes);
    }

    /// Call before writing to the client.
    pub fn poll_write_ready(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_removed(cx)?;
        std::task::ready!(Self::poll_delay(&mut self.write_delay, cx));
        Poll::Ready(Ok(()))
    }

    /// Call with the bytes just written to the client.
    pub fn on_write(&mut self, mut bytes: usize) {
        if self.uncounted_down > 0 {
            let skipped = self.uncounted_down.min(bytes);
            self.uncounted_down -= skipped;
            bytes -= skipped;
        }
        if bytes == 0 {
            return;
        }
        self.conn.add_down(bytes);
        self.conn.touch();
        self.write_delay = self.take(bytes);
    }

    /// Call when the relay shuts the client-facing write side down.
    pub fn on_shutdown(&mut self) {
        self.conn.mark(DOWNLINK_DONE);
    }
}

/// A TCP-like client-facing stream with a [`Meter`].
pub struct MeteredStream<S> {
    inner: S,
    meter: Meter,
}

impl<S> MeteredStream<S> {
    pub fn new(inner: S, meter: Meter) -> Self {
        Self { inner, meter }
    }
}

impl<S: AsyncStream> AsyncRead for MeteredStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.meter.poll_read_ready(cx))?;
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        this.meter.on_read(buf.filled().len() - before);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncStream> AsyncWrite for MeteredStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        // A Mux.Cool End closes both directions. The relay drains a bounded
        // amount of target data without sending, charging or throttling it.
        if this.inner.closed_by_peer() {
            return Poll::Ready(Ok(buf.len()));
        }
        std::task::ready!(this.meter.poll_write_ready(cx))?;
        let written = std::task::ready!(Pin::new(&mut this.inner).poll_write(cx, buf))?;
        this.meter.on_write(written);
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        this.meter.on_shutdown();
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

impl<S: AsyncStream> AsyncPing for MeteredStream<S> {
    fn supports_ping(&self) -> bool {
        self.inner.supports_ping()
    }

    fn poll_write_ping(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<bool>> {
        Pin::new(&mut self.get_mut().inner).poll_write_ping(cx)
    }
}

impl<S: AsyncStream> AsyncStream for MeteredStream<S> {
    fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner.local_addr()
    }

    fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner.peer_addr()
    }

    // No `plain_tcp`: a spliced relay would bypass the counters and the bucket, which is why
    // xray sets `CanSpliceCopy = 3` for limited users.

    fn preferred_write_size(&self) -> Option<std::num::NonZeroUsize> {
        self.inner.preferred_write_size()
    }

    fn relay_guard(&self) -> Option<RelayGuard> {
        Some(self.meter.guard())
    }

    fn closed_by_peer(&self) -> bool {
        self.inner.closed_by_peer()
    }

    fn refund_read(&mut self, bytes: u64) {
        self.meter.refund_up(bytes);
    }
}

fn poll_read_ready(meter: &mut Option<Meter>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    meter
        .as_mut()
        .map_or(Poll::Ready(Ok(())), |m| m.poll_read_ready(cx))
}

fn poll_write_ready(meter: &mut Option<Meter>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
    meter
        .as_mut()
        .map_or(Poll::Ready(Ok(())), |m| m.poll_write_ready(cx))
}

/// A datagram stream to one destination (VLESS UDP, AnyTLS UoT connect mode) with a [`Meter`]
/// (none: not a table user). Only datagram payload is counted, not the framing around it.
pub struct MeteredMessageStream<S> {
    inner: S,
    meter: Option<Meter>,
}

impl<S> MeteredMessageStream<S> {
    pub fn new(inner: S, meter: Option<Meter>) -> Self {
        Self { inner, meter }
    }
}

impl<S: AsyncMessageStream> AsyncReadMessage for MeteredMessageStream<S> {
    fn read_message_eof_on_empty(&self) -> bool {
        self.inner.read_message_eof_on_empty()
    }

    fn poll_read_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(poll_read_ready(&mut this.meter, cx))?;
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut this.inner).poll_read_message(cx, buf))?;
        let read = buf.filled().len() - before;
        if let Some(meter) = &mut this.meter
            && read > 0
        {
            meter.on_uplink(read);
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncMessageStream> AsyncWriteMessage for MeteredMessageStream<S> {
    fn poll_write_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(poll_write_ready(&mut this.meter, cx))?;
        std::task::ready!(Pin::new(&mut this.inner).poll_write_message(cx, buf))?;
        if let Some(meter) = &mut this.meter {
            meter.on_write(buf.len());
        }
        Poll::Ready(Ok(()))
    }
}

macro_rules! forward_message_plumbing {
    ($name:ident, $bound:path) => {
        impl<S: $bound> AsyncFlushMessage for $name<S> {
            fn poll_flush_message(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.get_mut().inner).poll_flush_message(cx)
            }
        }

        impl<S: $bound> AsyncShutdownMessage for $name<S> {
            fn poll_shutdown_message(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.get_mut().inner).poll_shutdown_message(cx)
            }
        }

        impl<S: $bound> AsyncPing for $name<S> {
            fn supports_ping(&self) -> bool {
                self.inner.supports_ping()
            }

            fn poll_write_ping(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<bool>> {
                Pin::new(&mut self.get_mut().inner).poll_write_ping(cx)
            }
        }
    };
}

forward_message_plumbing!(MeteredMessageStream, AsyncMessageStream);
forward_message_plumbing!(MeteredTargetedStream, AsyncTargetedMessageStream);
forward_message_plumbing!(MeteredSessionStream, AsyncSessionMessageStream);

impl<S: AsyncMessageStream> AsyncMessageStream for MeteredMessageStream<S> {
    fn flow(&self) -> Option<&Arc<crate::control::flows::FlowEntry>> {
        self.inner.flow()
    }
}

/// A datagram stream with a destination per packet (AnyTLS UoT multi-destination) with a
/// [`Meter`] (none: not a table user). Only datagram payload is counted.
pub struct MeteredTargetedStream<S> {
    inner: S,
    meter: Option<Meter>,
}

impl<S> MeteredTargetedStream<S> {
    pub fn new(inner: S, meter: Option<Meter>) -> Self {
        Self { inner, meter }
    }
}

impl<S: AsyncTargetedMessageStream> AsyncReadTargetedMessage for MeteredTargetedStream<S> {
    fn targeted_eof_on_empty(&self) -> bool {
        self.inner.targeted_eof_on_empty()
    }

    fn poll_read_targeted_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<NetLocation>> {
        let this = self.get_mut();
        std::task::ready!(poll_read_ready(&mut this.meter, cx))?;
        let before = buf.filled().len();
        let target =
            std::task::ready!(Pin::new(&mut this.inner).poll_read_targeted_message(cx, buf))?;
        let read = buf.filled().len() - before;
        if let Some(meter) = &mut this.meter
            && read > 0
        {
            meter.on_uplink(read);
        }
        Poll::Ready(Ok(target))
    }
}

impl<S: AsyncTargetedMessageStream> AsyncWriteSourcedMessage for MeteredTargetedStream<S> {
    fn supports_hostname_source(&self) -> bool {
        self.inner.supports_hostname_source()
    }

    fn poll_write_sourced_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
        source: &NetLocation,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(poll_write_ready(&mut this.meter, cx))?;
        std::task::ready!(Pin::new(&mut this.inner).poll_write_sourced_message(cx, buf, source))?;
        if let Some(meter) = &mut this.meter {
            meter.on_write(buf.len());
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncTargetedMessageStream> AsyncTargetedMessageStream for MeteredTargetedStream<S> {
    fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner.peer_addr()
    }
}

/// A multiplexed datagram stream (XUDP) with a [`Meter`].
pub struct MeteredSessionStream<S> {
    inner: S,
    meter: Meter,
}

impl<S: AsyncSessionMessageStream> AsyncReadSessionMessage for MeteredSessionStream<S> {
    fn poll_read_session_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<(MessageSessionId, NetLocation)>> {
        let this = self.get_mut();
        std::task::ready!(this.meter.poll_read_ready(cx))?;
        let before = buf.filled().len();
        let message =
            std::task::ready!(Pin::new(&mut this.inner).poll_read_session_message(cx, buf))?;
        let read = buf.filled().len() - before;
        if read > 0 {
            this.meter.on_uplink(read);
        }
        Poll::Ready(Ok(message))
    }

    fn take_closed_session(&mut self) -> Option<MessageSessionId> {
        self.inner.take_closed_session()
    }
}

impl<S: AsyncSessionMessageStream> AsyncWriteSessionMessage for MeteredSessionStream<S> {
    fn poll_write_session_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        session_id: MessageSessionId,
        buf: &[u8],
        target: &NetLocation,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.meter.poll_write_ready(cx))?;
        std::task::ready!(
            Pin::new(&mut this.inner).poll_write_session_message(cx, session_id, buf, target)
        )?;
        this.meter.on_write(buf.len());
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncSessionMessageStream> AsyncSessionMessageStream for MeteredSessionStream<S> {
    fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        self.inner.peer_addr()
    }
}

/// Puts a handler's result behind the admitted connection's meter. `Session` results relay
/// internally and are only tied to the user's removal.
pub fn meter_setup_result(result: TcpServerSetupResult, conn: Arc<Conn>) -> TcpServerSetupResult {
    match result {
        TcpServerSetupResult::TcpForward {
            remote_location,
            stream,
            need_initial_flush,
            connection_success_response,
            connection_failure_response,
            initial_remote_data,
            proxy_selector,
        } => {
            // Payload that arrived with the request header never passes through the stream.
            if let Some(data) = &initial_remote_data {
                conn.add_up(data.len());
            }
            let meter = Meter::new(conn)
                .with_uncounted_down(connection_success_response.as_ref().map_or(0, |r| r.len()));
            TcpServerSetupResult::TcpForward {
                remote_location,
                stream: Box::new(MeteredStream::new(stream, meter)),
                need_initial_flush,
                connection_success_response,
                connection_failure_response,
                initial_remote_data,
                proxy_selector,
            }
        }
        TcpServerSetupResult::BidirectionalUdp {
            need_initial_flush,
            remote_location,
            stream,
            proxy_selector,
        } => TcpServerSetupResult::BidirectionalUdp {
            need_initial_flush,
            remote_location,
            stream: Box::new(MeteredMessageStream::new(stream, Some(Meter::new(conn)))),
            proxy_selector,
        },
        TcpServerSetupResult::MultiDirectionalUdp {
            need_initial_flush,
            stream,
            proxy_selector,
        } => TcpServerSetupResult::MultiDirectionalUdp {
            need_initial_flush,
            stream: Box::new(MeteredTargetedStream::new(stream, Some(Meter::new(conn)))),
            proxy_selector,
        },
        TcpServerSetupResult::SessionBasedUdp {
            need_initial_flush,
            stream,
            proxy_selector,
        } => TcpServerSetupResult::SessionBasedUdp {
            need_initial_flush,
            stream: Box::new(MeteredSessionStream {
                inner: stream,
                meter: Meter::new(conn),
            }),
            proxy_selector,
        },
        TcpServerSetupResult::Session(session) => {
            TcpServerSetupResult::Session(Box::pin(async move {
                tokio::select! {
                    () = session => {}
                    () = conn.user().cancelled().cancelled() => {}
                }
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2node::limiter;
    use crate::v2node::panel::UserInfo;
    use crate::v2node::user::{UserKey, UserTable};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const A: &str = "b0e80a62-8a51-47f0-91f1-f0f7faf8d9d4";

    fn admitted(tag: &str, speed_limit: i64) -> (Arc<UserTable>, Arc<Conn>) {
        let users = [UserInfo {
            id: 7,
            uuid: A.to_string(),
            speed_limit,
            device_limit: 0,
        }];
        limiter::add("vless", tag, &users, Default::default());
        let table = UserTable::new(tag, UserKey::Uuid);
        table.add(&users);
        let user = table
            .find_uuid(&crate::uuid_util::parse_uuid(A).unwrap())
            .unwrap();
        let conn = user.admit(Some("1.2.3.4:5".parse().unwrap())).unwrap();
        (table, conn)
    }

    #[tokio::test]
    async fn counts_payload_in_both_directions_and_skips_protocol_bytes() {
        let (table, conn) = admitted("meter-count", 0);
        let (io, mut peer) = tokio::io::duplex(1024);
        let mut stream = MeteredStream::new(io, Meter::new(conn).with_uncounted_down(2));
        peer.write_all(b"hello").await.unwrap();
        let mut buf = [0; 5];
        stream.read_exact(&mut buf).await.unwrap();
        stream.write_all(&[0, 0]).await.unwrap();
        stream.write_all(b"response").await.unwrap();
        let traffic = table.traffic(0);
        assert_eq!((traffic[0].upload, traffic[0].download), (5, 8));
        limiter::delete("meter-count");
    }

    #[tokio::test]
    async fn datagram_streams_count_payload_without_the_framing() {
        // AnyTLS UoT connect mode: [length:u16be][payload] on the stream.
        let (table, conn) = admitted("meter-datagram", 0);
        let (io, mut peer) = tokio::io::duplex(1024);
        let mut stream = MeteredMessageStream::new(
            crate::vless::VlessMessageStream::new(io),
            Some(Meter::new(conn)),
        );
        peer.write_all(b"\x00\x05hello").await.unwrap();
        let mut data = [0u8; 64];
        let mut buf = ReadBuf::new(&mut data);
        std::future::poll_fn(|cx| Pin::new(&mut stream).poll_read_message(cx, &mut buf))
            .await
            .unwrap();
        assert_eq!(buf.filled(), b"hello");
        std::future::poll_fn(|cx| Pin::new(&mut stream).poll_write_message(cx, b"response"))
            .await
            .unwrap();
        std::future::poll_fn(|cx| Pin::new(&mut stream).poll_flush_message(cx))
            .await
            .unwrap();
        let mut wire = [0u8; 10];
        peer.read_exact(&mut wire).await.unwrap();
        assert_eq!(&wire, b"\x00\x08response");
        let traffic = table.traffic(0);
        assert_eq!((traffic[0].upload, traffic[0].download), (5, 8));
        limiter::delete("meter-datagram");
    }

    #[tokio::test]
    async fn removing_the_user_fails_pending_reads_and_the_relay_guard() {
        let (table, conn) = admitted("meter-remove", 0);
        let (io, _peer) = tokio::io::duplex(1024);
        let mut stream = MeteredStream::new(io, Meter::new(conn));
        let guard = stream.relay_guard().unwrap();
        let read = tokio::spawn(async move { stream.read(&mut [0; 1]).await });
        tokio::task::yield_now().await;
        table.remove(&[UserInfo {
            id: 7,
            uuid: A.to_string(),
            ..UserInfo::default()
        }]);
        let error = read.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionAborted);
        assert_eq!(
            guard.stopped().await.kind(),
            std::io::ErrorKind::ConnectionAborted
        );
        limiter::delete("meter-remove");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_policy_follows_the_half_close_state() {
        let (_table, conn) = admitted("meter-idle", 0);
        let (io, mut peer) = tokio::io::duplex(1024);
        let mut stream = MeteredStream::new(io, Meter::new(conn));

        let started = tokio::time::Instant::now();
        let error = stream.relay_guard().unwrap().stopped().await;
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        // The activity mark has millisecond resolution.
        let elapsed = started.elapsed();
        assert!(elapsed + Duration::from_millis(1) >= IDLE_TIMEOUT && elapsed <= IDLE_TIMEOUT);

        // Activity restarts the clock; client EOF shortens it to the downlink-only timeout.
        peer.write_all(b"x").await.unwrap();
        stream.read_exact(&mut [0; 1]).await.unwrap();
        // The shorter timeout counts from the half-close, however old the last payload is.
        tokio::time::sleep(Duration::from_secs(30)).await;
        peer.shutdown().await.unwrap();
        assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        let started = tokio::time::Instant::now();
        stream.relay_guard().unwrap().stopped().await;
        let elapsed = started.elapsed();
        assert!(
            elapsed + Duration::from_millis(1) >= DOWNLINK_ONLY_TIMEOUT
                && elapsed <= DOWNLINK_ONLY_TIMEOUT
        );
        limiter::delete("meter-idle");
    }

    /// A metered client stream whose client sent FIN (as an AnyTLS stream after the client's
    /// FIN): its upload is read through the meter, and what is written to it is discarded.
    struct ClosedByClient(MeteredStream<tokio::io::DuplexStream>);

    impl AsyncRead for ClosedByClient {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for ClosedByClient {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl crate::async_stream::AsyncPing for ClosedByClient {
        fn supports_ping(&self) -> bool {
            false
        }

        fn poll_write_ping(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<std::io::Result<bool>> {
            Poll::Ready(Ok(false))
        }
    }

    impl AsyncStream for ClosedByClient {
        fn closed_by_peer(&self) -> bool {
            true
        }

        fn relay_guard(&self) -> Option<RelayGuard> {
            self.0.relay_guard()
        }
    }

    /// After a client FIN, the upload still reaches a target that takes longer than the
    /// downlink-only idle time (4 s after the client's EOF) to read it: the post-FIN phase has
    /// its own limits.
    #[tokio::test(start_paused = true)]
    async fn the_idle_policy_does_not_cut_the_delivery_of_the_upload_after_a_fin() {
        // Within the 120 s post-FIN limit at the target's pace.
        const UPLOAD: usize = 64 * 1024;
        let (_table, conn) = admitted("meter-postfin", 0);
        let (io, mut client) = tokio::io::duplex(1 << 20);
        let mut closed = ClosedByClient(MeteredStream::new(io, Meter::new(conn)));
        client.write_all(&vec![3u8; UPLOAD]).await.unwrap();
        client.shutdown().await.unwrap();
        let (mut target_side, mut target) = tokio::io::duplex(16 * 1024);
        // 2 KiB a second: the last 32 KiB (copy buffer and pipe) take 16 s after the EOF.
        let reader = tokio::spawn(async move {
            let (mut received, mut chunk) = (0, vec![0u8; 2048]);
            loop {
                match target.read(&mut chunk).await {
                    Ok(0) | Err(_) => return received,
                    Ok(n) => received += n,
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        tokio::time::timeout(
            Duration::from_secs(300),
            crate::copy_bidirectional::copy_bidirectional(
                &mut closed,
                &mut target_side,
                false,
                false,
            ),
        )
        .await
        .expect("the relay ends")
        .expect("the relay is not cut by the idle policy");
        drop(target_side);
        assert_eq!(reader.await.unwrap(), UPLOAD);
        limiter::delete("meter-postfin");
    }

    #[tokio::test(start_paused = true)]
    async fn speed_limit_delays_the_next_operation_and_counts_as_activity() {
        // 1 Mbps = 125000 B/s, available at once and then once per second.
        let (_table, conn) = admitted("meter-rate", 1);
        let (io, mut peer) = tokio::io::duplex(1 << 20);
        let mut stream = MeteredStream::new(io, Meter::new(conn));
        let reader = tokio::spawn(async move {
            let mut sink = vec![0; 1 << 16];
            while peer.read(&mut sink).await.unwrap() > 0 {}
        });
        let started = tokio::time::Instant::now();
        let chunk = vec![0u8; 25_000];
        for _ in 0..15 {
            stream.write_all(&chunk).await.unwrap();
        }
        // 375000 bytes: 125000 free, the rest needs two more ticks.
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(1) && elapsed <= Duration::from_secs(2),
            "{elapsed:?}"
        );
        drop(stream);
        reader.await.unwrap();
        limiter::delete("meter-rate");
    }
}
