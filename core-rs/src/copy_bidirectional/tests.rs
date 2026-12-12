use super::*;
use crate::async_stream::AsyncPing;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[cfg(target_os = "linux")]
#[test]
fn handoff_requires_empty_open_buffers_without_flush_or_ping_debt() {
    let mut buffer = CopyBuffer::new(16, true);
    assert!(!buffer.can_handoff());
    buffer.need_flush = false;
    assert!(buffer.can_handoff());
    buffer.cache_length = 1;
    assert!(!buffer.can_handoff());
    buffer.cache_length = 0;
    buffer.need_write_ping = true;
    assert!(!buffer.can_handoff());
    buffer.need_write_ping = false;
    buffer.read_done = true;
    assert!(!buffer.can_handoff());
}

#[derive(Default)]
pub(crate) struct Capture {
    pub(crate) data: Vec<u8>,
    pub(crate) first_write_offer: Vec<u8>,
    pub(crate) bytes_before_shutdown: usize,
    writes: Vec<usize>,
    flushes: usize,
    write_release: Option<tokio::sync::oneshot::Receiver<()>>,
    flush_release: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[derive(Default)]
struct MemoryStream {
    input: std::io::Cursor<Vec<u8>>,
    output: Arc<Mutex<Capture>>,
    block_flush: bool,
    pending_at_eof: bool,
    write_limit: Option<usize>,
    write_flush_release: Option<tokio::sync::oneshot::Receiver<()>>,
}

impl AsyncRead for MemoryStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pending_at_eof && self.input.position() as usize == self.input.get_ref().len() {
            return Poll::Pending;
        }
        Pin::new(&mut self.input).poll_read(cx, buf)
    }
}

impl AsyncWrite for MemoryStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let already_written = !self.output.lock().unwrap().data.is_empty();
        if already_written && let Some(release) = &mut self.write_flush_release {
            ready!(Pin::new(release).poll(cx)).unwrap();
            self.write_flush_release = None;
        }
        let mut output = self.output.lock().unwrap();
        if already_written && let Some(release) = &mut output.write_release {
            ready!(Pin::new(release).poll(cx)).unwrap();
            output.write_release = None;
        }
        if output.first_write_offer.is_empty() {
            output.first_write_offer.extend_from_slice(data);
        }
        let data = &data[..data.len().min(self.write_limit.unwrap_or(usize::MAX))];
        output.data.extend_from_slice(data);
        output.writes.push(data.len());
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(release) = &mut self.write_flush_release {
            ready!(Pin::new(release).poll(cx)).unwrap();
            self.write_flush_release = None;
        }
        if self.block_flush {
            return Poll::Pending;
        }
        let mut output = self.output.lock().unwrap();
        if let Some(release) = &mut output.flush_release {
            ready!(Pin::new(release).poll(cx)).unwrap();
            output.flush_release = None;
        }
        output.flushes += 1;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncPing for MemoryStream {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for MemoryStream {}

struct WakeCount(AtomicUsize);

impl std::task::Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn quota_test_payload() -> Vec<u8> {
    let quota = MAX_COPY_BYTES_PER_POLL;
    let payload: Vec<u8> = (0..2 * quota + 37)
        .map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8)
        .collect();
    assert!(payload[..quota] != payload[quota..2 * quota]);
    payload
}

pub(crate) async fn copy_response_with_flush_pressure<W, F>(
    make_writer: impl FnOnce(Box<dyn AsyncStream>) -> F,
    payload: &[u8],
) -> Capture
where
    W: AsyncStream,
    F: Future<Output = W>,
{
    let (write_release, blocked_write) = tokio::sync::oneshot::channel();
    let sink = MemoryStream {
        write_limit: Some(7),
        ..Default::default()
    };
    let capture = sink.output.clone();
    capture.lock().unwrap().write_release = Some(blocked_write);
    let mut writer = make_writer(Box::new(sink)).await;
    let mut reader = MemoryStream {
        pending_at_eof: true,
        ..Default::default()
    };
    let mut buffer = CopyBuffer::new(copy_buffer_size(DEFAULT_BUF_SIZE, &writer), true);
    let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waker = std::task::Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);

    // Models an outer TLS handshake flush before any response body is available.
    let (initial_release, blocked_initial_flush) = tokio::sync::oneshot::channel();
    capture.lock().unwrap().flush_release = Some(blocked_initial_flush);
    for _ in 0..2 {
        assert!(
            buffer
                .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
                .is_pending()
        );
        assert!(capture.lock().unwrap().data.is_empty());
    }
    assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    initial_release.send(()).unwrap();
    assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
    assert!(
        buffer
            .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
            .is_pending()
    );
    assert!(!buffer.need_flush);
    for _ in 0..2 {
        writer.flush().await.unwrap();
        assert!(capture.lock().unwrap().data.is_empty());
    }

    reader.input = std::io::Cursor::new(payload.to_vec());
    if !payload.is_empty() {
        assert!(
            buffer
                .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
                .is_pending()
        );
        assert_eq!(capture.lock().unwrap().data.len(), 7);
        assert!(buffer.need_flush);
        let position = reader.input.position();

        let (flush_release, blocked_flush) = tokio::sync::oneshot::channel();
        capture.lock().unwrap().flush_release = Some(blocked_flush);
        write_release.send(()).unwrap();
        for _ in 0..2 {
            assert!(
                buffer
                    .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
                    .is_pending()
            );
            assert_eq!(reader.input.position(), position);
            assert!(buffer.need_flush);
        }
        // Only poll_flush can register this wake; the write gate is already open.
        wakes.0.store(0, Ordering::Relaxed);
        flush_release.send(()).unwrap();
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
    } else {
        write_release.send(()).unwrap();
    }
    let mut quota_yields = 0;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        std::future::poll_fn(|cx| {
            let result = buffer.poll_copy(cx, Pin::new(&mut reader), Pin::new(&mut writer));
            assert!(result.is_pending(), "copy did not suspend: {result:?}");
            if buffer.cache_length > 0 || buffer.need_flush {
                return Poll::Pending;
            }
            if reader.input.position() as usize == payload.len() {
                return Poll::Ready(());
            }
            quota_yields += 1;
            Poll::Pending
        }),
    )
    .await
    .expect("copier did not resume after quota or flush pressure");
    if payload.len() > 2 * MAX_COPY_BYTES_PER_POLL {
        assert!(quota_yields > 0);
    }

    {
        let mut output = capture.lock().unwrap();
        output.bytes_before_shutdown = output.data.len();
    }
    reader.pending_at_eof = false;
    let mut state = TransferState::Running;
    std::future::poll_fn(|cx| {
        transfer_one_direction(cx, &mut state, &mut buffer, &mut reader, &mut writer)
    })
    .await
    .unwrap();
    let wire_len = capture.lock().unwrap().data.len();
    writer.flush().await.unwrap();
    assert_eq!(capture.lock().unwrap().data.len(), wire_len);
    std::mem::take(&mut *capture.lock().unwrap())
}

#[tokio::test]
async fn ready_copy_batches_flushes_and_yields_at_a_byte_quota() {
    let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waker = std::task::Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    let payload = vec![42; MAX_COPY_BYTES_PER_POLL * 4];
    let mut reader = MemoryStream {
        input: std::io::Cursor::new(payload.clone()),
        ..Default::default()
    };
    let mut writer = MemoryStream {
        write_limit: Some(1023),
        ..Default::default()
    };
    let mut buffer = CopyBuffer::new(DEFAULT_BUF_SIZE, false);
    assert!(
        buffer
            .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
            .is_pending()
    );
    assert_eq!(
        writer.output.lock().unwrap().data.len(),
        MAX_COPY_BYTES_PER_POLL
    );
    assert_eq!(writer.output.lock().unwrap().flushes, 1);
    assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
    std::future::poll_fn(|cx| buffer.poll_copy(cx, Pin::new(&mut reader), Pin::new(&mut writer)))
        .await
        .unwrap();
    let output = writer.output.lock().unwrap();
    assert_eq!(output.data, payload);
    assert_eq!(output.flushes, 4);
}

#[tokio::test]
async fn write_pressure_resumes_after_a_pending_flush_wakes() {
    let payload: Vec<u8> = (0..128).collect();
    let mut reader = MemoryStream {
        input: std::io::Cursor::new(payload.clone()),
        ..Default::default()
    };
    let (release, blocked) = tokio::sync::oneshot::channel();
    let mut writer = MemoryStream {
        write_limit: Some(7),
        write_flush_release: Some(blocked),
        ..Default::default()
    };
    let mut buffer = CopyBuffer::new(32, false);
    let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waker = std::task::Waker::from(wakes.clone());
    let mut cx = Context::from_waker(&waker);
    for _ in 0..2 {
        assert!(
            buffer
                .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
                .is_pending()
        );
        assert_eq!(reader.input.position(), 32);
        assert_eq!(writer.output.lock().unwrap().data, payload[..7]);
        assert!(buffer.need_flush);
    }
    assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    release.send(()).unwrap();
    assert_eq!(wakes.0.load(Ordering::Relaxed), 1);

    std::future::poll_fn(|cx| buffer.poll_copy(cx, Pin::new(&mut reader), Pin::new(&mut writer)))
        .await
        .unwrap();
    let output = writer.output.lock().unwrap();
    assert_eq!(output.data, payload);
    assert_eq!(output.flushes, 2);
    assert!(!buffer.need_flush);
}

#[test]
fn initial_and_pending_flushes_are_write_barriers() {
    let mut reader = MemoryStream {
        input: std::io::Cursor::new(vec![1; MAX_COPY_BYTES_PER_POLL * 2]),
        ..Default::default()
    };
    let mut writer = MemoryStream {
        block_flush: true,
        ..Default::default()
    };
    let mut buffer = CopyBuffer::new(DEFAULT_BUF_SIZE, true);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(
        buffer
            .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
            .is_pending()
    );
    assert_eq!(reader.input.position(), 0);
    writer.block_flush = false;
    assert!(
        buffer
            .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
            .is_pending()
    );
    assert_eq!(reader.input.position() as usize, MAX_COPY_BYTES_PER_POLL);
    writer.block_flush = true;
    assert!(
        buffer
            .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
            .is_pending()
    );
    let position = reader.input.position();
    assert!(
        buffer
            .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
            .is_pending()
    );
    assert_eq!(reader.input.position(), position);
    writer.block_flush = false;
    assert!(matches!(
        buffer.poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer)),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(
        writer.output.lock().unwrap().data.len(),
        MAX_COPY_BYTES_PER_POLL * 2
    );
}

#[test]
fn sparse_input_is_flushed_without_waiting_for_a_full_batch() {
    let mut reader = MemoryStream {
        input: std::io::Cursor::new(b"interactive".to_vec()),
        pending_at_eof: true,
        ..Default::default()
    };
    let mut writer = MemoryStream::default();
    let mut buffer = CopyBuffer::new(DEFAULT_BUF_SIZE, false);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    assert!(
        buffer
            .poll_copy(&mut cx, Pin::new(&mut reader), Pin::new(&mut writer))
            .is_pending()
    );
    let output = writer.output.lock().unwrap();
    assert_eq!(output.data, b"interactive");
    assert_eq!(output.flushes, 1);
}

#[tokio::test]
async fn legacy_shadowsocks_copy_avoids_one_byte_records() {
    use crate::shadowsocks::{
        DefaultKey, ShadowsocksKey, ShadowsocksStream, ShadowsocksStreamType,
    };

    let key: Arc<Box<dyn ShadowsocksKey>> = Arc::new(Box::new(DefaultKey::new("test", 32)));
    let encrypted = |stream: MemoryStream| {
        ShadowsocksStream::new(
            Box::new(stream),
            ShadowsocksStreamType::Aead,
            &aws_lc_rs::aead::AES_256_GCM,
            32,
            key.clone(),
            None,
        )
    };
    let payload: Vec<u8> = (0..1024 * 1024).map(|i| (i ^ (i >> 8)) as u8).collect();
    let sink = MemoryStream::default();
    let capture = sink.output.clone();
    let mut writer: Box<dyn AsyncStream> = Box::new(encrypted(sink));
    writer.write_all(b"warm").await.unwrap();
    writer.flush().await.unwrap();
    capture.lock().unwrap().writes.clear();
    let mut writer = crate::prepend_stream::PrependStream::new(&mut writer, None);
    assert_eq!(copy_buffer_size(16384, &writer), 16383);
    assert_eq!(copy_buffer_size(1024, &writer), 1024);
    assert_eq!(copy_buffer_size(16384, &MemoryStream::default()), 16384);

    let mut source = MemoryStream {
        input: std::io::Cursor::new(payload.clone()),
        ..Default::default()
    };
    copy_bidirectional(&mut source, &mut writer, false, false)
        .await
        .unwrap();
    let wire = {
        let captured = capture.lock().unwrap();
        assert_eq!(captured.writes.len(), 65);
        assert!(!captured.writes.contains(&35));
        captured.data.clone()
    };
    let mut reader = encrypted(MemoryStream {
        input: std::io::Cursor::new(wire),
        ..Default::default()
    });
    let mut decoded = Vec::new();
    reader.read_to_end(&mut decoded).await.unwrap();
    assert_eq!(&decoded[..4], b"warm");
    assert_eq!(&decoded[4..], payload);
}

struct StalledShutdown;

impl AsyncRead for StalledShutdown {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for StalledShutdown {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncPing for StalledShutdown {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for StalledShutdown {}

#[tokio::test(start_paused = true)]
async fn stalled_shutdown_and_error_cleanup_have_deadlines() {
    let start = tokio::time::Instant::now();
    let error = copy_bidirectional(&mut StalledShutdown, &mut StalledShutdown, false, false)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(start.elapsed(), crate::util::SHUTDOWN_TIMEOUT);
    let start = tokio::time::Instant::now();
    crate::util::shutdown_stream(&mut StalledShutdown).await;
    assert_eq!(start.elapsed(), crate::util::SHUTDOWN_TIMEOUT);
}

/// A side closed by its peer (an AnyTLS stream after the client's FIN): it still has upload to
/// read, and everything written to it is discarded.
struct ClosedByPeer {
    upload: std::io::Cursor<Vec<u8>>,
    discarded: Arc<AtomicUsize>,
}

impl AsyncRead for ClosedByPeer {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.upload).poll_read(cx, buf)
    }
}

impl AsyncWrite for ClosedByPeer {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.discarded.fetch_add(data.len(), Ordering::Relaxed);
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncPing for ClosedByPeer {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for ClosedByPeer {
    fn closed_by_peer(&self) -> bool {
        true
    }
}

#[tokio::test(start_paused = true)]
async fn review_fin_early_large_answer_preserves_whole_request() {
    const SIZE: usize = 20 * 1024 * 1024;
    let discarded = Arc::new(AtomicUsize::new(0));
    let mut closed = ClosedByPeer {
        upload: std::io::Cursor::new(vec![3; SIZE]),
        discarded: discarded.clone(),
    };
    let (mut relay, mut target) = tokio::io::duplex(16 * 1024);
    let peer = async move {
        let mut data = vec![0; 100 * 1024];
        target.read_exact(&mut data).await.unwrap();
        target.write_all(&vec![9; 1024 * 1024]).await.unwrap();
        target.read_to_end(&mut data).await.unwrap();
        assert_eq!(data.len(), SIZE);
        assert!(data.iter().all(|&b| b == 3));
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            copy_bidirectional(&mut closed, &mut relay, false, false),
            peer
        )
    })
    .await
    .expect("upload blocked behind early response");
    result.0.unwrap();
    assert_eq!(discarded.load(Ordering::Relaxed), 1024 * 1024);
}

/// A side whose peer sends FIN (without upload) when told to; written data is discarded.
#[derive(Clone, Default)]
struct ClosesLater {
    closed: Arc<std::sync::atomic::AtomicBool>,
    waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
}

impl ClosesLater {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

impl AsyncRead for ClosesLater {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        *self.waker.lock().unwrap() = Some(cx.waker().clone());
        if self.closed.load(Ordering::SeqCst) {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

impl AsyncWrite for ClosesLater {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncPing for ClosesLater {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for ClosesLater {
    fn closed_by_peer(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// After a peer close, once the upload is delivered, what the other side sends is read and
/// discarded only up to the cap (also within a single poll); the whole upload reaches the
/// other side.
#[tokio::test]
async fn discarding_after_a_peer_close_is_capped() {
    const UPLOAD: usize = 512 * 1024;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let discarded = Arc::new(AtomicUsize::new(0));
    let discarded_at_eof = Arc::new(AtomicUsize::new(usize::MAX));
    let (seen, at_eof) = (discarded.clone(), discarded_at_eof.clone());
    let target = tokio::spawn(async move {
        let (egress, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = egress.into_split();
        // Streams back as fast as it can, and takes the upload slowly.
        let streamer = tokio::spawn(async move {
            let chunk = vec![9u8; 65536];
            while writer.write_all(&chunk).await.is_ok() {}
        });
        let mut received = 0;
        let mut chunk = vec![0u8; 16384];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => {
                    // The relay shut the upload down: it was delivered.
                    at_eof.store(seen.load(Ordering::Relaxed), Ordering::Relaxed);
                    break;
                }
                Err(_) => break,
                Ok(n) => received += n,
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        streamer.abort();
        received
    });
    let mut other = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut closed = ClosedByPeer {
        upload: std::io::Cursor::new(vec![3u8; UPLOAD]),
        discarded: discarded.clone(),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        copy_bidirectional(&mut closed, &mut other, false, false),
    )
    .await
    .expect("the relay ends")
    .unwrap();
    drop(other);
    assert_eq!(target.await.unwrap(), UPLOAD);
    let (discarded, at_eof) = (
        discarded.load(Ordering::Relaxed),
        discarded_at_eof.load(Ordering::Relaxed),
    );
    assert!(
        discarded - at_eof.min(discarded) <= PEER_CLOSED_DRAIN as usize,
        "{discarded} bytes discarded, {at_eof} of them before the upload was delivered"
    );
}

/// A client FIN in the middle of a download with nothing to upload: the relay ends as soon as
/// the discard cap is used up, without waiting for the target to acknowledge the relay's own
/// FIN (which counts in the socket's queue but is not upload).
#[tokio::test]
async fn a_fin_during_a_download_ends_the_relay_without_a_wait() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let target = tokio::spawn(async move {
        let (mut egress, _) = listener.accept().await.unwrap();
        // Streams, never reads.
        let chunk = vec![9u8; 65536];
        while egress.write_all(&chunk).await.is_ok() {}
    });
    let mut other = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut closed = ClosesLater::default();
    let fin = closed.clone();
    tokio::spawn(async move {
        // The download runs a while first (past TCP's quick acknowledgements).
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        fin.close();
    });
    let elapsed = {
        let copy = copy_bidirectional(&mut closed, &mut other, false, false);
        tokio::pin!(copy);
        let started = tokio::select! {
            result = &mut copy => panic!("ended before the FIN: {result:?}"),
            () = tokio::time::sleep(std::time::Duration::from_millis(500)) => std::time::Instant::now(),
        };
        copy.await.unwrap();
        started.elapsed()
    };
    drop(other);
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "the relay took {elapsed:?}"
    );
    target.await.unwrap();
}

/// A single-threaded target that writes a large answer while it reads the request: it only
/// reads on when its writes complete, so what it sends must be read (and discarded) until the
/// whole upload is delivered, or it stops taking the upload.
#[tokio::test]
async fn a_target_that_answers_while_reading_gets_the_whole_upload() {
    const UPLOAD: usize = 2 * 1024 * 1024;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let target = tokio::spawn(async move {
        let (mut egress, _) = listener.accept().await.unwrap();
        let answer = vec![9u8; 256 * 1024];
        let mut chunk = vec![0u8; 65536];
        let mut received = 0;
        loop {
            if egress.write_all(&answer).await.is_err() {
                break;
            }
            match egress.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => received += n,
            }
        }
        received
    });
    let mut other = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut closed = ClosedByPeer {
        upload: std::io::Cursor::new(vec![3u8; UPLOAD]),
        discarded: Arc::new(AtomicUsize::new(0)),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        copy_bidirectional(&mut closed, &mut other, false, false),
    )
    .await
    .expect("the relay ends")
    .unwrap();
    drop(other);
    assert_eq!(target.await.unwrap(), UPLOAD, "upload lost");
}

/// A target that streams at full speed and never reads, after the client's FIN with upload
/// still pending: what is read and discarded (unbilled) is bounded, and the relay ends once
/// the bound is used up instead of discarding until the post-FIN limit.
#[tokio::test]
async fn a_target_streaming_without_reading_gets_a_bounded_discard() {
    const UPLOAD: usize = 32 * 1024 * 1024;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let target = tokio::spawn(async move {
        let (mut egress, _) = listener.accept().await.unwrap();
        let chunk = vec![9u8; 65536];
        let mut written = 0usize;
        while egress.write_all(&chunk).await.is_ok() {
            written += chunk.len();
        }
        written
    });
    let mut other = tokio::net::TcpStream::connect(address).await.unwrap();
    let discarded = Arc::new(AtomicUsize::new(0));
    let mut closed = ClosedByPeer {
        upload: std::io::Cursor::new(vec![3u8; UPLOAD]),
        discarded: discarded.clone(),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        copy_bidirectional(&mut closed, &mut other, false, false),
    )
    .await
    .expect("the relay ends once the discarding is used up")
    .unwrap();
    drop(other);
    let written = target.await.unwrap();
    let discarded = discarded.load(Ordering::Relaxed);
    assert!(
        discarded as u64 <= PEER_CLOSED_DISCARD_MAX,
        "{discarded} bytes discarded"
    );
    // The rest of what the target wrote sat in the two sockets' buffers when the relay
    // closed its side.
    assert!(
        written as u64 <= PEER_CLOSED_DISCARD_MAX + 16 * 1024 * 1024,
        "the target wrote {written} bytes"
    );
}

/// A short request and the client's FIN to a target that is already sending: the target's
/// kernel acknowledges the request at once, but the target reads it only after its current
/// writes. The relay must not reset the connection (closing over unread data) before then: a
/// target whose write fails on the reset never reads the request.
#[tokio::test]
async fn a_short_request_to_a_sending_target_is_read_before_the_close() {
    const REQUEST: usize = 1024;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let target = tokio::spawn(async move {
        let (mut egress, _) = listener.accept().await.unwrap();
        // Already answering: more than the relay discards once the upload is delivered.
        if egress.write_all(&vec![9u8; 128 * 1024]).await.is_err() {
            return 0;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        if egress.write_all(&[9u8; 16384]).await.is_err() {
            return 0;
        }
        let mut request = vec![0u8; REQUEST];
        match egress.read_exact(&mut request).await {
            Ok(_) => REQUEST,
            Err(_) => 0,
        }
    });
    let mut other = tokio::net::TcpStream::connect(address).await.unwrap();
    let mut closed = ClosedByPeer {
        upload: std::io::Cursor::new(vec![3u8; REQUEST]),
        discarded: Arc::new(AtomicUsize::new(0)),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        copy_bidirectional(&mut closed, &mut other, false, false),
    )
    .await
    .expect("the relay ends")
    .unwrap();
    drop(other);
    assert_eq!(target.await.unwrap(), REQUEST, "the request was not read");
}

#[tokio::test(start_paused = true)]
async fn half_close_does_not_limit_response_lifetime() {
    let (mut client, mut downstream) = tokio::io::duplex(64);
    let (mut upstream, mut server) = tokio::io::duplex(64);
    let copy = tokio::spawn(async move {
        copy_bidirectional(&mut downstream, &mut upstream, false, false).await
    });
    client.write_all(b"request").await.unwrap();
    client.shutdown().await.unwrap();
    let mut request = Vec::new();
    server.read_to_end(&mut request).await.unwrap();
    assert_eq!(request, b"request");
    tokio::time::advance(std::time::Duration::from_secs(300)).await;
    assert!(!copy.is_finished());
    server.write_all(b"response").await.unwrap();
    server.shutdown().await.unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).await.unwrap();
    assert_eq!(response, b"response");
    copy.await.unwrap().unwrap();
}
