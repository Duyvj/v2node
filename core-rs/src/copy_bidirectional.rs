// Forked from tokio's copy.rs and copy_bidirectional.rs.
//
// Changes:
// - Customizable buffer size
// - Read and write whenever there's a space
// - Circular buffer
// - Cooperative yielding via tokio's coop budget to prevent task starvation

use futures::ready;
use tokio::io::ReadBuf;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use crate::async_stream::AsyncStream;
use std::mem::MaybeUninit;

const DEFAULT_BUF_SIZE: usize = 16384;
pub(crate) const MAX_COPY_BYTES_PER_POLL: usize = 1024 * 1024;

#[derive(Debug)]
struct CopyBuffer {
    read_done: bool,
    need_flush: bool,
    need_write_ping: bool,
    start_index: usize,
    cache_length: usize,
    size: usize,
    /// Held only while data passes: an idle relay (most of a server's connections at any
    /// moment) keeps no copy buffers. Re-acquiring one is a thread-cache hit in the allocator,
    /// and it is not zeroed: only bytes a read filled (the cached range) are ever looked at.
    buf: Option<Box<[MaybeUninit<u8>]>>,
    /// Bytes written so far.
    total: u64,
    /// How much more may be read, when limited (what a relay discards after a client FIN).
    read_limit: Option<u64>,
}

impl CopyBuffer {
    #[cfg(target_os = "linux")]
    fn can_handoff(&self) -> bool {
        !self.read_done && self.cache_length == 0 && !self.need_flush && !self.need_write_ping
    }

    pub fn new(size: usize, need_initial_flush: bool) -> Self {
        Self {
            read_done: false,
            need_flush: need_initial_flush,
            need_write_ping: false,
            start_index: 0,
            cache_length: 0,
            size,
            buf: None,
            total: 0,
            read_limit: None,
        }
    }

    fn data(&mut self) -> &mut [MaybeUninit<u8>] {
        let size = self.size;
        self.buf.get_or_insert_with(|| Box::new_uninit_slice(size))
    }

    /// The cached bytes in `start..end`.
    fn cached(&mut self, start: usize, end: usize) -> &[u8] {
        let range = &self.data()[start..end];
        // SAFETY: `start..end` lies within the cached range, and every cached byte was written
        // by a read into this buffer (`ReadBuf::filled`) before `cache_length` covered it.
        unsafe { &*(range as *const [MaybeUninit<u8>] as *const [u8]) }
    }

    /// Gives the buffer back when it holds nothing.
    fn release_if_empty(&mut self) {
        if self.cache_length == 0 {
            self.start_index = 0;
            self.buf = None;
        }
    }

    pub fn poll_copy<R, W>(
        &mut self,
        cx: &mut Context<'_>,
        mut reader: Pin<&mut R>,
        mut writer: Pin<&mut W>,
    ) -> Poll<io::Result<()>>
    where
        R: AsyncStream + ?Sized,
        W: AsyncStream + ?Sized,
    {
        let coop = ready!(tokio::task::coop::poll_proceed(cx));
        // Initial output and an unfinished flush remain barriers across polls.
        if self.need_flush {
            ready!(writer.as_mut().poll_flush(cx))?;
            self.need_flush = false;
            coop.made_progress();
        }
        let mut copied = 0;

        loop {
            let mut read_pending = false;
            let mut write_pending = false;
            // The read limit is used up: nothing more is read (the caller ends the relay), so
            // this direction waits like a pending read.
            let mut read_limited = false;

            // Read as much as possible before writing. Some AsyncStream implementations
            // packetize each poll_write call individually, so this reduces the overhead.
            while !self.read_done && self.cache_length < self.size {
                let unused_start_index = (self.start_index + self.cache_length) % self.size;
                let mut unused_end_index_exclusive = if unused_start_index < self.start_index {
                    self.start_index
                } else {
                    self.size
                };
                if let Some(limit) = self.read_limit {
                    if limit == 0 {
                        read_limited = true;
                        break;
                    }
                    unused_end_index_exclusive = unused_end_index_exclusive
                        .min(unused_start_index.saturating_add(limit as usize));
                }

                let mut buf = ReadBuf::uninit(
                    &mut self.data()[unused_start_index..unused_end_index_exclusive],
                );
                match reader.as_mut().poll_read(cx, &mut buf) {
                    Poll::Ready(val) => {
                        val?;
                        let n = buf.filled().len();
                        if n == 0 {
                            self.read_done = true;
                        } else {
                            self.cache_length += n;
                            if let Some(limit) = &mut self.read_limit {
                                *limit -= n as u64;
                            }
                            coop.made_progress();
                        }
                    }
                    Poll::Pending => {
                        read_pending = true;
                        break;
                    }
                }
            }

            if self.need_write_ping {
                // if we just read data and we are going to write anyway, no need for a ping
                if self.cache_length == 0 {
                    match writer.as_mut().poll_write_ping(cx) {
                        Poll::Ready(val) => {
                            let written = val?;
                            self.need_write_ping = false;
                            if written {
                                self.need_flush = true;
                                coop.made_progress();
                            }
                        }
                        Poll::Pending => {
                            write_pending = true;
                        }
                    }
                } else {
                    self.need_write_ping = false;
                }
            }

            // If our buffer has some data, let's write it out!
            // Loop and try to write out as much as possible to minimize forwarding
            // latency, and so that we increase the chance we have an optimal read
            // with start_index at zero.
            while self.cache_length > 0 {
                let used_start_index = self.start_index;
                let used_end_index_exclusive =
                    (self.start_index + self.cache_length).min(self.size);

                match writer
                    .as_mut()
                    .poll_write(cx, self.cached(used_start_index, used_end_index_exclusive))
                {
                    Poll::Ready(val) => {
                        let written = val?;
                        if written == 0 {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "write zero byte into writer",
                            )));
                        } else {
                            copied += written;
                            self.total += written as u64;
                            self.cache_length -= written;
                            if self.cache_length == 0 {
                                self.start_index = 0;
                            } else {
                                self.start_index = (self.start_index + written) % self.size;
                            }
                            self.need_flush = true;
                            coop.made_progress();
                        }
                    }
                    Poll::Pending => {
                        write_pending = true;
                        break;
                    }
                }
            }

            // Complete the current chunk rather than splitting a protocol-sized record.
            let quota_reached = copied >= MAX_COPY_BYTES_PER_POLL;
            if self.need_flush
                && (read_pending
                    || write_pending
                    || read_limited
                    || self.read_done
                    || quota_reached)
            {
                ready!(writer.as_mut().poll_flush(cx))?;
                self.need_flush = false;
                coop.made_progress();
            }

            // If we've written all the data and we've seen EOF, finish the transfer.
            if self.read_done && self.cache_length == 0 {
                self.release_if_empty();
                return Poll::Ready(Ok(()));
            }

            // Return Pending to prevent task starvation
            if read_pending || write_pending || read_limited {
                self.release_if_empty();
                return Poll::Pending;
            }
            if quota_reached {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        }
    }
}

enum TransferState {
    Running,
    ShuttingDown(Pin<Box<tokio::time::Sleep>>),
    Done,
}

enum CopyOutcome {
    Complete,
    /// One side was closed by its peer and the relay ended for that reason; what is left to
    /// do is in [`PeerClosedEnd`].
    PeerClosed(PeerClosedEnd),
    #[cfg(target_os = "linux")]
    Splice,
}

/// A relay that ended because one side (an AnyTLS stream whose client sent FIN) was closed by
/// its peer: that side still needs its FIN, and the other side may still hold part of the
/// upload in its socket.
struct PeerClosedEnd {
    /// `a` is the side closed by its peer (else `b`).
    closed_is_a: bool,
    /// Bytes read from the closed side that never reached the other one.
    undelivered: u64,
    /// The other side's write side was shut down (its FIN is in its socket's queue).
    other_shut_down: bool,
    /// End of the whole post-FIN phase.
    deadline: tokio::time::Instant,
    /// What may still be read from the other side and discarded (see [`discard_allowance`]).
    discard_left: u64,
    /// Any upload at all was written to the other side during the relay.
    uploaded: bool,
}

/// State of a relay one of whose sides was closed by its peer (see [`PEER_CLOSED_LIMIT`]).
struct PostFin {
    closed_is_a: bool,
    /// [`PEER_CLOSED_LIMIT`] from the first time the side was seen closed.
    limit: Pin<Box<tokio::time::Sleep>>,
    /// [`PEER_CLOSED_GRACE`], started (with the discard cap) once the upload is delivered.
    grace: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Discarding allowed so far: what was read is this minus the discard buffer's
    /// remaining `read_limit`.
    granted: u64,
}

struct CopyBidirectional<'a, A: ?Sized, B: ?Sized> {
    a: &'a mut A,
    b: &'a mut B,
    a_buf: CopyBuffer,
    b_buf: CopyBuffer,
    a_to_b: TransferState,
    b_to_a: TransferState,
    sleep_future: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Set once a side is seen closed by its peer.
    post_fin: Option<Box<PostFin>>,
    /// Told when `post_fin` is set (the caller stops applying the idle policy).
    post_fin_seen: Option<&'a AtomicBool>,
    #[cfg(target_os = "linux")]
    allow_splice: bool,
}

/// After a side is closed by its peer (an AnyTLS client FIN), what it sent before is still
/// delivered to the other side, and what the other side sends is read and discarded (neither
/// billed nor rate limited). Until upload completes only the absolute ceiling applies:
/// a target that answers while it reads the request blocks on
/// its own writes when its answer is not read, and stops taking the upload. Once the upload
/// is delivered, at most [`PEER_CLOSED_DRAIN`] more is read (enforced on every read; reading
/// lets the other side's connection close without a reset, which would drop upload still
/// queued for it), and the relay ends after at most [`PEER_CLOSED_GRACE`] (like xray's
/// `uplinkOnly`, 2 s as v2node sets it) or when the cap is used up. If upload is still queued
/// in the other side's socket, the connection is then kept until it is taken (see
/// `linger_until_taken`, which reads within what is left of the allowance). The whole phase
/// ends at most [`PEER_CLOSED_LIMIT`] after the FIN (xray's `connIdle`), or as soon as the
/// allowance reaches its ceiling and is used up.
const PEER_CLOSED_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
const PEER_CLOSED_DRAIN: u64 = 64 * 1024;
const PEER_CLOSED_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

/// Once upload completes, subtract everything discarded so far from this allowance:
/// a base, plus a multiple of the upload delivered to the other side (a target answering as
/// it reads needs room for its answer), up to a ceiling. Discarded bytes are neither billed
/// nor rate limited, so a target that streams and never reads must not get an unbounded
/// amount of it per stream.
const PEER_CLOSED_DISCARD_BASE: u64 = 256 * 1024;
const PEER_CLOSED_DISCARD_PER_UPLOAD: u64 = 4;
const PEER_CLOSED_DISCARD_MAX: u64 = 8 * 1024 * 1024;

fn discard_allowance(upload: u64) -> u64 {
    PEER_CLOSED_DISCARD_BASE
        .saturating_add(upload.saturating_mul(PEER_CLOSED_DISCARD_PER_UPLOAD))
        .min(PEER_CLOSED_DISCARD_MAX)
}

/// While the upload is still in the other side's socket after the relay: how often the queue
/// is checked, and how long it may go without shrinking.
#[cfg(target_os = "linux")]
const LINGER_POLL: std::time::Duration = std::time::Duration::from_millis(50);
#[cfg(target_os = "linux")]
const LINGER_STALL: std::time::Duration = std::time::Duration::from_secs(10);

impl PostFin {
    fn new(closed_is_a: bool) -> Box<Self> {
        Box::new(Self {
            closed_is_a,
            limit: Box::pin(tokio::time::sleep(PEER_CLOSED_LIMIT)),
            grace: None,
            granted: 0,
        })
    }

    /// Bytes read from the other side and discarded so far.
    fn discarded(&self, discard: &CopyBuffer) -> u64 {
        self.granted - discard.read_limit.unwrap_or(0)
    }

    /// Count early replies against the ceiling. Once upload finishes, allow at most [`PEER_CLOSED_DRAIN`] more,
    /// and starts the grace.
    fn limit_discard(&mut self, upload: &CopyBuffer, upload_done: bool, discard: &mut CopyBuffer) {
        if self.grace.is_some() {
            return;
        }
        let discarded = self.discarded(discard);
        let left = if upload_done {
            self.grace = Some(Box::pin(tokio::time::sleep(PEER_CLOSED_GRACE)));
            discard_allowance(upload.total)
                .saturating_sub(discarded)
                .min(PEER_CLOSED_DRAIN)
        } else {
            PEER_CLOSED_DISCARD_MAX.saturating_sub(discarded)
        };
        discard.read_limit = Some(left);
        self.granted = discarded + left;
    }

    /// The discarding is used up for good: after the upload was delivered, or at the ceiling.
    fn discard_used_up(&self, discard: &CopyBuffer) -> bool {
        discard.read_limit == Some(0)
            && (self.grace.is_some() || self.granted >= PEER_CLOSED_DISCARD_MAX)
    }
}

impl<'a, A: AsyncStream + ?Sized, B: AsyncStream + ?Sized> CopyBidirectional<'a, A, B> {
    fn new(
        a: &'a mut A,
        b: &'a mut B,
        a_need_initial_flush: bool,
        b_need_initial_flush: bool,
        a_to_b_buf_size: usize,
        b_to_a_buf_size: usize,
    ) -> Self {
        let sleep_future = if a.supports_ping() || b.supports_ping() {
            Some(Box::pin(tokio::time::sleep(
                std::time::Duration::from_secs(60),
            )))
        } else {
            None
        };

        let a_to_b_buf_size = copy_buffer_size(a_to_b_buf_size, b);
        let b_to_a_buf_size = copy_buffer_size(b_to_a_buf_size, a);
        Self {
            a,
            b,
            // Each buffer's flush obligation belongs to its writer, not its reader.
            a_buf: CopyBuffer::new(a_to_b_buf_size, b_need_initial_flush),
            b_buf: CopyBuffer::new(b_to_a_buf_size, a_need_initial_flush),
            a_to_b: TransferState::Running,
            b_to_a: TransferState::Running,
            sleep_future,
            post_fin: None,
            post_fin_seen: None,
            #[cfg(target_os = "linux")]
            allow_splice: false,
        }
    }
}

fn transfer_one_direction<A, B>(
    cx: &mut Context<'_>,
    state: &mut TransferState,
    buf: &mut CopyBuffer,
    r: &mut A,
    w: &mut B,
) -> Poll<io::Result<()>>
where
    A: AsyncStream + ?Sized,
    B: AsyncStream + ?Sized,
{
    let mut r = Pin::new(r);
    let mut w = Pin::new(w);

    loop {
        match state {
            TransferState::Running => {
                ready!(buf.poll_copy(cx, r.as_mut(), w.as_mut()))?;
                *state = TransferState::ShuttingDown(Box::pin(tokio::time::sleep(
                    crate::util::SHUTDOWN_TIMEOUT,
                )));
            }
            TransferState::ShuttingDown(deadline) => match w.as_mut().poll_shutdown(cx) {
                Poll::Ready(result) => {
                    result?;
                    *state = TransferState::Done;
                }
                Poll::Pending => {
                    ready!(deadline.as_mut().poll(cx));
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "stream shutdown timed out",
                    )));
                }
            },
            TransferState::Done => return Poll::Ready(Ok(())),
        }
    }
}

impl<A, B> Future for CopyBidirectional<'_, A, B>
where
    A: AsyncStream + ?Sized,
    B: AsyncStream + ?Sized,
{
    type Output = io::Result<CopyOutcome>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let CopyBidirectional {
            a,
            b,
            a_buf,
            b_buf,
            a_to_b,
            b_to_a,
            sleep_future,
            post_fin,
            post_fin_seen,
            #[cfg(target_os = "linux")]
            allow_splice,
        } = &mut *self;

        if let Some(sleep) = sleep_future {
            let ping_fired = sleep.as_mut().poll(cx).is_ready();
            if ping_fired {
                // a_buf writes to b - so we need to check if b supports ping, and similarly
                // for b_buf.
                a_buf.need_write_ping = b.supports_ping();
                b_buf.need_write_ping = a.supports_ping();
                sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + std::time::Duration::from_secs(60));
            }
        }

        let start_post_fin = |state: &mut Option<Box<PostFin>>, closed_is_a| {
            *state = Some(PostFin::new(closed_is_a));
            if let Some(seen) = post_fin_seen.as_ref() {
                seen.store(true, Ordering::Relaxed);
            }
        };
        if post_fin.is_none() {
            if a.closed_by_peer() {
                start_post_fin(post_fin, true);
            } else if b.closed_by_peer() {
                start_post_fin(post_fin, false);
            }
        }

        // The upload direction goes first, so that the discard limit follows the upload
        // delivered in the same poll.
        let (a_result, b_result) = match post_fin {
            Some(state) if !state.closed_is_a => {
                let b_result = transfer_one_direction(cx, b_to_a, &mut *b_buf, &mut *b, &mut *a);
                let upload_done = matches!(b_to_a, TransferState::Done);
                state.limit_discard(b_buf, upload_done, &mut *a_buf);
                let a_result = transfer_one_direction(cx, a_to_b, &mut *a_buf, &mut *a, &mut *b);
                (a_result, b_result)
            }
            _ => {
                let a_result = transfer_one_direction(cx, a_to_b, &mut *a_buf, &mut *a, &mut *b);
                // A Mux.Cool End becomes visible when the stream reads EOF.
                // Apply the cap before polling the reply, even in this poll.
                if post_fin.is_none() && a_buf.read_done && a.closed_by_peer() {
                    start_post_fin(post_fin, true);
                }
                if let Some(state) = post_fin {
                    let upload_done = matches!(a_to_b, TransferState::Done);
                    state.limit_discard(a_buf, upload_done, &mut *b_buf);
                }
                let b_result = transfer_one_direction(cx, b_to_a, &mut *b_buf, &mut *b, &mut *a);
                if post_fin.is_none() && b_buf.read_done && b.closed_by_peer() {
                    // The reverse order needs another poll to arm the grace timer.
                    start_post_fin(post_fin, false);
                    cx.waker().wake_by_ref();
                }
                (a_result, b_result)
            }
        };

        match (a_result, b_result) {
            (Poll::Ready(Err(e)), _) | (_, Poll::Ready(Err(e))) => return Poll::Ready(Err(e)),
            (Poll::Ready(Ok(())), Poll::Ready(Ok(()))) => {
                return Poll::Ready(Ok(CopyOutcome::Complete));
            }
            _ => {}
        }

        if let Some(state) = post_fin {
            let (upload_buf, discard_buf) = if state.closed_is_a {
                (&*a_buf, &*b_buf)
            } else {
                (&*b_buf, &*a_buf)
            };
            // Once all the closed side sent has been delivered (its direction is done),
            // nothing more can go back to it: the relay ends after the grace, or at once when
            // the discard cap is used up; and in any case at the limit, or when the discarding
            // reached its ceiling.
            let over = state.limit.as_mut().poll(cx).is_ready()
                || state.discard_used_up(discard_buf)
                || state
                    .grace
                    .as_mut()
                    .is_some_and(|grace| grace.as_mut().poll(cx).is_ready());
            if over {
                let discard_left = discard_allowance(upload_buf.total)
                    .saturating_sub(state.discarded(discard_buf));
                let undelivered = if state.closed_is_a {
                    a_buf.cache_length
                } else {
                    b_buf.cache_length
                } as u64;
                let other_shut_down = matches!(
                    if state.closed_is_a {
                        &*a_to_b
                    } else {
                        &*b_to_a
                    },
                    TransferState::Done
                );
                return Poll::Ready(Ok(CopyOutcome::PeerClosed(PeerClosedEnd {
                    closed_is_a: state.closed_is_a,
                    undelivered,
                    other_shut_down,
                    deadline: state.limit.deadline(),
                    discard_left,
                    uploaded: upload_buf.total > 0,
                })));
            }
        }

        // A final transition read/flush can return Pending without another
        // packet to wake us. Recheck after both directions have been polled.
        #[cfg(target_os = "linux")]
        if *allow_splice
            && matches!(a_to_b, TransferState::Running)
            && matches!(b_to_a, TransferState::Running)
            && a_buf.can_handoff()
            && b_buf.can_handoff()
            && !a.supports_ping()
            && !b.supports_ping()
            && a.plain_tcp().is_some()
            && b.plain_tcp().is_some()
        {
            return Poll::Ready(Ok(CopyOutcome::Splice));
        }
        Poll::Pending
    }
}

/// Copies data in both directions between `a` and `b`.
///
/// This function returns a future that will read from both streams,
/// writing any data read to the opposing stream.
/// This happens in both directions concurrently.
///
/// If an EOF is observed on one stream, [`shutdown()`] will be invoked on
/// the other, and reading from that stream will stop. Copying of data in
/// the other direction will continue.
///
/// The future will complete successfully once both directions of communication has been shut down.
/// A direction is shut down when the reader reports EOF,
/// at which point [`shutdown()`] is called on the corresponding writer.
/// Each shutdown has a five-second deadline; an active read direction has no lifetime limit.
///
/// [`shutdown()`]: tokio::io::AsyncWriteExt::shutdown
///
/// # Errors
///
/// The future will immediately return an error if any IO operation on `a`
/// or `b` returns an error. Some data read from either stream may be lost (not
/// written to the other stream) in this case.
///
pub async fn copy_bidirectional<A, B>(
    a: &mut A,
    b: &mut B,
    a_need_initial_flush: bool,
    b_need_initial_flush: bool,
) -> io::Result<()>
where
    A: AsyncStream + ?Sized,
    B: AsyncStream + ?Sized,
{
    let a_flow = a.flow().cloned();
    let b_flow = b.flow().cloned();
    let guard = a.relay_guard().or_else(|| b.relay_guard());
    // Set once a side is seen closed by its peer: from then on the post-FIN phase has its own
    // limits (`PEER_CLOSED_LIMIT`), and the guard's idle policy (a few seconds after the
    // client's EOF) must not cut short the delivery of the upload; user removal still does.
    let post_fin_seen = AtomicBool::new(false);
    let result = {
        let inner = copy_bidirectional_inner(
            a,
            b,
            a_need_initial_flush,
            b_need_initial_flush,
            &post_fin_seen,
        );
        // This future lives as long as the relay, in every relayed connection's task: the
        // rarer flow-tracking wrapper is boxed instead of sizing all of them, and the future
        // is pinned in place because moving it into `select!` would store it twice.
        let copy = if a_flow.is_some() || b_flow.is_some() {
            futures::future::Either::Left(Box::pin(crate::control::tracked_stream::during_flows(
                a_flow.as_deref(),
                b_flow.as_deref(),
                inner,
            )))
        } else {
            futures::future::Either::Right(inner)
        };
        tokio::pin!(copy);
        match guard {
            Some(guard) => {
                let stopped = guard.clone().stopped();
                let removed = guard.removed();
                tokio::pin!(stopped);
                tokio::pin!(removed);
                let mut idle_policy = true;
                loop {
                    tokio::select! {
                        result = &mut copy => break result,
                        error = &mut stopped, if idle_policy => {
                            if !post_fin_seen.load(Ordering::Relaxed) {
                                break Err(error);
                            }
                            idle_policy = false;
                        }
                        error = &mut removed => break Err(error),
                    }
                    idle_policy &= !post_fin_seen.load(Ordering::Relaxed);
                }
            }
            None => copy.await,
        }
    };
    match result? {
        None => Ok(()),
        // Outside the relay guard: its idle policy (a few seconds after the client's EOF)
        // must not cut short the delivery of the upload; this phase has its own limits.
        Some(end) if end.closed_is_a => {
            Box::pin(finish_peer_closed(a, b, end)).await;
            Ok(())
        }
        Some(end) => {
            Box::pin(finish_peer_closed(b, a, end)).await;
            Ok(())
        }
    }
}

/// The relay ended because `closed` was closed by its peer: `closed` gets its FIN at once,
/// then, if `other` is a plain TCP socket still holding upload that its peer has not taken,
/// the connection is kept (reading and discarding what it sends) until the upload is taken,
/// so that closing it does not reset the connection over unread data and drop that upload.
/// Upload that is lost anyway is not billed.
async fn finish_peer_closed<C: AsyncStream + ?Sized, O: AsyncStream + ?Sized>(
    closed: &mut C,
    other: &mut O,
    end: PeerClosedEnd,
) {
    let _ = tokio::time::timeout(
        crate::util::SHUTDOWN_TIMEOUT,
        tokio::io::AsyncWriteExt::shutdown(closed),
    )
    .await;
    let mut lost = end.undelivered;
    #[cfg(target_os = "linux")]
    if let Some(tcp) = other.plain_tcp() {
        lost += linger_until_taken(tcp, &end).await;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = other;
    if lost > 0 {
        closed.refund_read(lost);
    }
}

/// Waits until the peer of `tcp` has acknowledged everything queued on it, then gives its
/// application [`PEER_CLOSED_GRACE`] to read it, reading and discarding what the peer sends
/// meanwhile, up to `end.discard_left` bytes: a peer that answers while it reads blocks on
/// its own writes, and stops taking the upload, when its answer is not read; and a close over
/// unread data resets the connection, which a peer that sees it while writing may answer by
/// dropping what it has not read. Gives up when the queue stops shrinking for
/// [`LINGER_STALL`] or at `end.deadline` (reading stops once `end.discard_left` is used up),
/// and returns at once when closing cannot lose upload: nothing was ever uploaded; nothing
/// is queued and nothing is unread (the close is then a FIN); nothing is queued and nothing
/// was sent for [`PEER_CLOSED_GRACE`]; the peer ended its side; or it sent nothing for
/// [`PEER_CLOSED_GRACE`] and nothing is unread. Returns the queued bytes that closing now
/// will drop.
#[cfg(target_os = "linux")]
async fn linger_until_taken(tcp: &tokio::net::TcpStream, end: &PeerClosedEnd) -> u64 {
    if !end.uploaded {
        return 0;
    }
    let (shut_down, deadline, mut discard_left) =
        (end.other_shut_down, end.deadline, end.discard_left);
    use std::os::fd::AsRawFd;
    let fd = tcp.as_raw_fd();
    let queued = |request| -> Option<u64> {
        let mut bytes: libc::c_int = 0;
        // SAFETY: `fd` is the open socket borrowed through `tcp`; both requests write one
        // `c_int`.
        let result = unsafe { libc::ioctl(fd, request, &mut bytes) };
        (result == 0).then_some(bytes.max(0) as u64)
    };
    let started = tokio::time::Instant::now();
    let (mut smallest, mut progress_at, mut data_at) = (u64::MAX, started, started);
    let mut acked_at = None;
    let mut scratch = Vec::new();
    loop {
        let Some(outgoing) = queued(libc::TIOCOUTQ) else {
            return 0;
        };
        // Our own FIN takes one unit of sequence space until it is acknowledged: it is not
        // upload, and counting it would make a relay with nothing queued wait for nothing.
        let outgoing = if shut_down {
            outgoing.saturating_sub(1)
        } else {
            outgoing
        };
        let unread = queued(libc::FIONREAD).unwrap_or(1);
        let now = tokio::time::Instant::now();
        if outgoing == 0 {
            // The peer's kernel has all the upload, but its application may not have read it.
            if smallest == u64::MAX {
                // Nothing was queued when the relay ended. Closing over nothing unread sends
                // a FIN; else the close resets the connection, which may drop upload sent
                // just now: the grace then runs from when it was last sent.
                let since = last_data_sent(fd).unwrap_or(PEER_CLOSED_GRACE);
                if unread == 0 || since >= PEER_CLOSED_GRACE {
                    return 0;
                }
                acked_at = Some(now.checked_sub(since).unwrap_or(now));
            }
            if now >= deadline || now - *acked_at.get_or_insert(now) >= PEER_CLOSED_GRACE {
                return 0;
            }
        }
        if outgoing < smallest {
            smallest = outgoing;
            progress_at = now;
        }
        if unread == 0 && now - data_at >= PEER_CLOSED_GRACE {
            return 0;
        }
        if outgoing > 0 && (now >= deadline || now - progress_at >= LINGER_STALL) {
            return if unread > 0 { outgoing } else { 0 };
        }
        tokio::select! {
            // Once `discard_left` is used up nothing more is read: the peer can still take
            // the queue unless it waits for its own writes.
            ready = tcp.readable(), if discard_left > 0 => {
                if ready.is_err() {
                    return 0;
                }
                scratch.resize(DEFAULT_BUF_SIZE.min(discard_left as usize), 0);
                match tcp.try_read(&mut scratch) {
                    // The peer ended its side: nothing unread is left, closing sends a FIN.
                    Ok(0) => return 0,
                    Ok(n) => {
                        discard_left -= n as u64;
                        data_at = tokio::time::Instant::now();
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return 0,
                }
            }
            _ = tokio::time::sleep(LINGER_POLL) => {}
        }
    }
}

/// How long ago the socket last sent data (not counting a bare FIN or acknowledgement), from
/// the kernel's `tcp_info`.
#[cfg(target_os = "linux")]
fn last_data_sent(fd: std::os::fd::RawFd) -> Option<std::time::Duration> {
    // SAFETY: `tcp_info` is plain data, valid when zeroed.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
    // SAFETY: `fd` is an open socket, and the kernel writes at most `length` bytes to `info`.
    let result = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&raw mut info).cast(),
            &mut length,
        )
    };
    let needed = std::mem::offset_of!(libc::tcp_info, tcpi_last_data_sent)
        + std::mem::size_of_val(&info.tcpi_last_data_sent);
    (result == 0 && length as usize >= needed)
        .then(|| std::time::Duration::from_millis(info.tcpi_last_data_sent.into()))
}

async fn copy_bidirectional_inner<A: AsyncStream + ?Sized, B: AsyncStream + ?Sized>(
    a: &mut A,
    b: &mut B,
    a_need_initial_flush: bool,
    b_need_initial_flush: bool,
    post_fin_seen: &AtomicBool,
) -> io::Result<Option<PeerClosedEnd>> {
    #[cfg(target_os = "linux")]
    if let (Some(a_tcp), Some(b_tcp)) = (a.plain_tcp(), b.plain_tcp()) {
        // Raw Tokio sockets have no userspace output to flush. Boxed: the splice future is
        // large and would otherwise size every buffered relay too.
        return Box::pin(crate::splice::copy_bidirectional_tracked(
            a_tcp,
            b_tcp,
            a.flow().map(AsRef::as_ref),
            b.flow().map(AsRef::as_ref),
        ))
        .await
        .map(|()| None);
    }

    let copy = CopyBidirectional::new(
        a,
        b,
        a_need_initial_flush,
        b_need_initial_flush,
        DEFAULT_BUF_SIZE,
        DEFAULT_BUF_SIZE,
    );
    let copy = CopyBidirectional {
        post_fin_seen: Some(post_fin_seen),
        #[cfg(target_os = "linux")]
        allow_splice: true,
        ..copy
    };
    match copy.await? {
        CopyOutcome::Complete => Ok(None),
        CopyOutcome::PeerClosed(end) => Ok(Some(end)),
        #[cfg(target_os = "linux")]
        CopyOutcome::Splice => {
            // The buffered stage may have exhausted its byte quota in this poll.
            tokio::task::yield_now().await;
            Box::pin(crate::splice::copy_bidirectional_tracked(
                a.plain_tcp().expect("raw stream after handoff"),
                b.plain_tcp().expect("raw stream after handoff"),
                a.flow().map(AsRef::as_ref),
                b.flow().map(AsRef::as_ref),
            ))
            .await
            .map(|()| None)
        }
    }
}

/// Copies data in both directions between `a` and `b` using buffers of the specified size.
///
/// This method is the same as the [`copy_bidirectional()`], except that it allows you to set the
/// size of the internal buffers used when copying data.
/// This path always uses buffered copying, including after protocol transitions.
pub async fn copy_bidirectional_with_sizes<A, B>(
    a: &mut A,
    b: &mut B,
    a_need_initial_flush: bool,
    b_need_initial_flush: bool,
    a_to_b_buf_size: usize,
    b_to_a_buf_size: usize,
) -> io::Result<()>
where
    A: AsyncStream + ?Sized,
    B: AsyncStream + ?Sized,
{
    let a_flow = a.flow().cloned();
    let b_flow = b.flow().cloned();
    let guard = a.relay_guard().or_else(|| b.relay_guard());
    let copy = CopyBidirectional::new(
        a,
        b,
        a_need_initial_flush,
        b_need_initial_flush,
        a_to_b_buf_size,
        b_to_a_buf_size,
    );
    let copy =
        crate::control::tracked_stream::during_flows(a_flow.as_deref(), b_flow.as_deref(), copy);
    match guard {
        Some(guard) => tokio::select! {
            result = copy => result.map(|_| ()),
            error = guard.stopped() => Err(error),
        },
        None => copy.await.map(|_| ()),
    }
}

fn copy_buffer_size(requested: usize, writer: &(impl AsyncStream + ?Sized)) -> usize {
    match writer.preferred_write_size() {
        Some(preferred) => requested.min(preferred.get()),
        None => requested,
    }
}

#[cfg(test)]
pub(crate) mod tests;
