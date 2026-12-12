//! The control channel: gRPC unary `/v2node.Core/Call` with JSON messages on a Unix socket,
//! as the Go core serves it and the Rust control plane (`rust/app/src/core.rs`) calls it.

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};

use super::core::Core;

type Body = StreamBody<futures::stream::Iter<std::vec::IntoIter<Result<Frame<Bytes>, Infallible>>>>;

/// TLS output a connection holds beyond what its socket took: one full record.
const TLS_BUFFER_LIMIT: usize = 16 * 1024;

const GRPC_OK: &str = "0";
const GRPC_UNIMPLEMENTED: &str = "12";
const GRPC_INTERNAL: &str = "13";

fn respond(message: Option<Vec<u8>>, status: &'static str) -> Response<Body> {
    let mut frames = Vec::with_capacity(2);
    if let Some(message) = message {
        let mut data = Vec::with_capacity(message.len() + 5);
        data.push(0);
        data.extend_from_slice(&(message.len() as u32).to_be_bytes());
        data.extend_from_slice(&message);
        frames.push(Ok(Frame::data(Bytes::from(data))));
    }
    let mut trailers = hyper::HeaderMap::new();
    trailers.insert(
        "grpc-status",
        hyper::header::HeaderValue::from_static(status),
    );
    frames.push(Ok(Frame::trailers(trailers)));
    let mut response = Response::new(StreamBody::new(futures::stream::iter(frames)));
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/grpc"),
    );
    response
}

async fn handle(
    core: Arc<tokio::sync::Mutex<Core>>,
    request: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    if request.uri().path() != "/v2node.Core/Call" {
        return Ok(respond(None, GRPC_UNIMPLEMENTED));
    }
    let Ok(body) = request.into_body().collect().await else {
        return Ok(respond(None, GRPC_INTERNAL));
    };
    let body = body.to_bytes();
    // One length-prefixed message, uncompressed.
    let Some(message) = body.get(5..).filter(|message| {
        body[0] == 0
            && u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize == message.len()
    }) else {
        return Ok(respond(None, GRPC_INTERNAL));
    };
    let Ok(parsed) = super::core::Request::parse(message) else {
        return Ok(respond(None, GRPC_INTERNAL));
    };
    // Operations are applied one at a time, in arrival order.
    let reply = match super::core::call_concurrent(&parsed).await {
        Some(reply) => reply,
        None => core.lock().await.call(&parsed),
    };
    Ok(respond(
        Some(serde_json::to_vec(&reply).unwrap_or_else(|_| b"{}".to_vec())),
        GRPC_OK,
    ))
}

async fn serve(listener: tokio::net::UnixListener) {
    let core = Arc::new(tokio::sync::Mutex::new(Core::new()));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let core = core.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| handle(core.clone(), request));
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

fn socket_argument() -> Option<PathBuf> {
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        // Go's flag package takes one or two dashes, and `=` or a separate value.
        let name = argument.trim_start_matches('-');
        if name == "socket" {
            return arguments.next().map(PathBuf::from);
        }
        if let Some(path) = name.strip_prefix("socket=") {
            return Some(PathBuf::from(path));
        }
    }
    None
}

/// Entry point of `v2node-core-rs --socket <path>`.
///
/// Exits when stdin closes (the control plane is gone). SIGINT and SIGTERM are ignored: the
/// control plane handles them and closes stdin.
pub fn main() -> ! {
    let Some(socket) = socket_argument() else {
        eprintln!("usage: v2node-core-rs --socket <path>");
        std::process::exit(2);
    };
    // SAFETY: SIG_IGN installs no handler code; called before any thread exists.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().max(2));
    crate::thread_util::set_num_threads(threads);
    // A slow client's downlink waits in the kernel's socket buffer, as with xray, not in up
    // to 64 KiB of TLS output per connection.
    crate::crypto::set_server_buffer_limit(TLS_BUFFER_LIMIT);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_io()
        .enable_time()
        .build()
        .expect("could not build the tokio runtime");

    let _ = std::fs::remove_file(&socket);
    let listener = {
        let _guard = runtime.enter();
        match tokio::net::UnixListener::bind(&socket) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("v2node-core: {error}");
                std::process::exit(1);
            }
        }
    };
    let watched = socket.clone();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = std::fs::remove_file(&watched);
        std::process::exit(0);
    });
    runtime.block_on(serve(listener));
    std::process::exit(0)
}
