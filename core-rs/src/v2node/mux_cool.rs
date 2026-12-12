//! Mux.Cool server for table users: the server worker of xray's `common/mux`, as xray's
//! inbounds dispatch the `v1.mux.cool` destination (VLESS command 3 or a TCP request to that
//! host), including XUDP (UDP sub-connections with a Global ID that survive a reconnect of the
//! Mux connection for a minute).
//!
//! As in xray, every sub-connection is a dispatched link of its own: admitted by the limiter
//! when it opens (`UserHandle::admit`, the dispatcher's `getLink`) and metered on its payload
//! (the Mux.Cool frames around it are not counted, nor is the Mux connection itself). A
//! sub-connection the limiter refuses ends the whole Mux connection, as it does in xray.
//!
//! Frame: `[meta length:u16][session id:u16][status][option][network, port, address,
//! global id (New, or Keep with network UDP)]` then, with option Data, `[length:u16][data]`.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Buf, Bytes};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::mpsc;
use tokio_util::sync::PollSender;

use super::meter::meter_setup_result;
use super::user::{Conn, UserHandle};
use crate::address::{Address, NetLocation};
use crate::async_stream::{
    AsyncFlushMessage, AsyncPing, AsyncReadTargetedMessage, AsyncShutdownMessage, AsyncStream,
    AsyncTargetedMessageStream, AsyncWriteSourcedMessage,
};
use crate::client_proxy_selector::ClientProxySelector;
use crate::resolver::Resolver;
use crate::tcp::tcp_handler::TcpServerSetupResult;

/// The destination that carries a Mux.Cool connection (`mux.muxCoolAddress`).
pub const MUX_COOL_HOST: &str = "v1.mux.cool";

const STATUS_NEW: u8 = 0x01;
const STATUS_KEEP: u8 = 0x02;
const STATUS_END: u8 = 0x03;
const STATUS_KEEP_ALIVE: u8 = 0x04;
const OPTION_DATA: u8 = 0x01;
const OPTION_ERROR: u8 = 0x02;
const NETWORK_TCP: u8 = 0x01;
const NETWORK_UDP: u8 = 0x02;

/// `FrameMetadata.Unmarshal` refuses longer metadata.
const MAX_META: usize = 512;
/// `buf.Size`: `PacketReader` refuses longer packets, so none longer is sent either.
const MAX_PACKET: usize = 8192;
/// The response writer splits stream data into chunks of 8 KiB.
const STREAM_CHUNK: usize = 8 * 1024;
/// `ServerWorker.monitor`: a connection without sub-connections for a full tick is closed.
const IDLE_CHECK: Duration = Duration::from_secs(60);
/// Routing and outbound connection of a sub-connection, each (as for a connection).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// An XUDP session whose Mux connection went away waits this long for a new one.
const XUDP_EXPIRE: Duration = Duration::from_secs(60);

/// Chunks queued from the client per TCP sub-connection (xray's pipe blocks the Mux reader
/// in the same way once its buffer is full).
const STREAM_QUEUE: usize = 8;
/// Packets queued from the client per UDP sub-connection; more are dropped.
const PACKET_QUEUE: usize = 64;
/// Frames queued for the client, all sub-connections together.
const FRAME_QUEUE: usize = 64;
/// Frames are written to the client in batches of at most this size.
const WRITE_BATCH: usize = 32 * 1024;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "mux sub-connection closed")
}

/// Whether a request's destination is the Mux.Cool address (xray compares the address only).
pub fn is_mux_cool(location: &NetLocation) -> bool {
    matches!(location.address(), Address::Hostname(host) if host == MUX_COOL_HOST)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Network {
    Tcp,
    Udp,
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        })
    }
}

/// `FrameMetadata` as the server reads it (`readSourceAndLocal` false).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Meta {
    id: u16,
    status: u8,
    option: u8,
    target: Option<(Network, NetLocation)>,
    /// Only for New UDP frames with data; an all-zero id is no id.
    global_id: Option<[u8; 8]>,
}

impl Meta {
    fn has_data(&self) -> bool {
        self.option & OPTION_DATA != 0
    }
}

/// `addrParser.ReadAddressPort`: port, then address type 1 (IPv4), 2 (domain), 3 (IPv6).
fn parse_address_port(b: &[u8]) -> io::Result<(NetLocation, usize)> {
    let short = || invalid("failed to parse address and port");
    if b.len() < 3 {
        return Err(short());
    }
    let port = u16::from_be_bytes([b[0], b[1]]);
    let (address, used) = match b[2] {
        0x01 => {
            let octets: [u8; 4] = b.get(3..7).ok_or_else(short)?.try_into().unwrap();
            (Address::Ipv4(Ipv4Addr::from(octets)), 7)
        }
        0x02 => {
            let len = *b.get(3).ok_or_else(short)? as usize;
            let name = b.get(4..4 + len).ok_or_else(short)?;
            let name = std::str::from_utf8(name).map_err(|_| invalid("invalid domain name"))?;
            (Address::from(name)?, 4 + len)
        }
        0x03 => {
            let octets: [u8; 16] = b.get(3..19).ok_or_else(short)?.try_into().unwrap();
            (Address::Ipv6(Ipv6Addr::from(octets)), 19)
        }
        other => return Err(invalid(format!("unknown address type {other}"))),
    };
    Ok((NetLocation::new(address, port), used))
}

fn put_address_port(out: &mut Vec<u8>, location: &NetLocation) {
    out.extend_from_slice(&location.port().to_be_bytes());
    match location.address() {
        Address::Ipv4(ip) => {
            out.push(0x01);
            out.extend_from_slice(&ip.octets());
        }
        Address::Ipv6(ip) => {
            out.push(0x03);
            out.extend_from_slice(&ip.octets());
        }
        Address::Hostname(name) => {
            let name = &name.as_bytes()[..name.len().min(255)];
            out.push(0x02);
            out.push(name.len() as u8);
            out.extend_from_slice(name);
        }
    }
}

/// `FrameMetadata.UnmarshalFromBuffer`.
fn parse_meta(b: &[u8]) -> io::Result<Meta> {
    if b.len() < 4 {
        return Err(invalid(format!("insufficient buffer: {}", b.len())));
    }
    let id = u16::from_be_bytes([b[0], b[1]]);
    let status = b[2];
    let option = b[3];
    let mut target = None;
    let mut global_id = None;
    if status == STATUS_NEW || (status == STATUS_KEEP && b.len() > 4 && b[4] == NETWORK_UDP) {
        if b.len() < 8 {
            return Err(invalid(format!("insufficient buffer: {}", b.len())));
        }
        let (location, used) = parse_address_port(&b[5..])?;
        let network = match b[4] {
            NETWORK_TCP => Network::Tcp,
            NETWORK_UDP => Network::Udp,
            other => return Err(invalid(format!("unknown network type: {other}"))),
        };
        let rest = &b[5 + used..];
        if status == STATUS_NEW
            && option & OPTION_DATA != 0
            && network == Network::Udp
            && rest.len() >= 8
        {
            let id: [u8; 8] = rest[..8].try_into().unwrap();
            if id != [0; 8] {
                global_id = Some(id);
            }
        }
        target = Some((network, location));
    }
    Ok(Meta {
        id,
        status,
        option,
        target,
        global_id,
    })
}

/// A Keep frame with stream data (the server's response writer never sends New).
fn stream_frame(id: u16, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(8 + data.len());
    frame.extend_from_slice(&4u16.to_be_bytes());
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&[STATUS_KEEP, OPTION_DATA]);
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    frame
}

/// A Keep frame with one packet and the address it came from.
fn packet_frame(id: u16, data: &[u8], source: &NetLocation) -> Vec<u8> {
    let mut frame = Vec::with_capacity(32 + data.len());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&[STATUS_KEEP, OPTION_DATA, NETWORK_UDP]);
    put_address_port(&mut frame, source);
    let meta_len = (frame.len() - 2) as u16;
    frame[..2].copy_from_slice(&meta_len.to_be_bytes());
    frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
    frame.extend_from_slice(data);
    frame
}

fn end_frame(id: u16, error: bool) -> Vec<u8> {
    let option = if error { OPTION_ERROR } else { 0 };
    let mut frame = Vec::with_capacity(6);
    frame.extend_from_slice(&4u16.to_be_bytes());
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&[STATUS_END, option]);
    frame
}

/// Sends a frame from a context that cannot wait (a drop).
fn send_detached(writer: &mpsc::Sender<Vec<u8>>, frame: Vec<u8>) {
    match writer.try_send(frame) {
        Err(mpsc::error::TrySendError::Full(frame)) => {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let writer = writer.clone();
                runtime.spawn(async move {
                    let _ = writer.send(frame).await;
                });
            }
        }
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
    }
}

async fn read_meta<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Meta>> {
    let mut len = [0u8; 2];
    if reader.read(&mut len[..1]).await? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut len[1..]).await?;
    let len = u16::from_be_bytes(len) as usize;
    if len > MAX_META {
        return Err(invalid(format!("invalid metalen {len}")));
    }
    let mut meta = [0u8; MAX_META];
    reader.read_exact(&mut meta[..len]).await?;
    parse_meta(&meta[..len]).map(Some)
}

/// One data chunk; `max` is the packet limit of UDP sub-connections.
async fn read_chunk<R: AsyncRead + Unpin>(reader: &mut R, max: Option<usize>) -> io::Result<Bytes> {
    let len = reader.read_u16().await? as usize;
    if max.is_some_and(|max| len > max) {
        return Err(invalid(format!("packet size too large: {len}")));
    }
    let mut data = vec![0; len];
    reader.read_exact(&mut data).await?;
    Ok(data.into())
}

async fn discard_chunk<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<()> {
    let len = reader.read_u16().await? as u64;
    let copied = tokio::io::copy(&mut reader.take(len), &mut tokio::io::sink()).await?;
    if copied < len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

static GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// A sub-connection as the reader of its Mux connection sees it.
enum Slot {
    Stream {
        generation: u64,
        tx: mpsc::Sender<Bytes>,
    },
    Packet {
        generation: u64,
        tx: mpsc::Sender<(Bytes, NetLocation)>,
        /// Where packets without an address of their own go.
        target: NetLocation,
        link: Arc<PacketLink>,
        global_id: Option<[u8; 8]>,
    },
}

impl Slot {
    fn generation(&self) -> u64 {
        match self {
            Self::Stream { generation, .. } | Self::Packet { generation, .. } => *generation,
        }
    }
}

/// The `SessionManager` of one Mux connection.
#[derive(Default)]
struct Sessions {
    slots: parking_lot::Mutex<HashMap<u16, Slot>>,
    /// Sub-connections ever added (`SessionManager.count`, for the idle check).
    added: AtomicU64,
}

impl Sessions {
    fn insert(&self, id: u16, slot: Slot) {
        self.slots.lock().insert(id, slot);
        self.added.fetch_add(1, Ordering::Relaxed);
    }

    fn remove_if(&self, id: u16, generation: u64) {
        let mut slots = self.slots.lock();
        if slots
            .get(&id)
            .is_some_and(|slot| slot.generation() == generation)
        {
            slots.remove(&id);
        }
    }

    fn len(&self) -> usize {
        self.slots.lock().len()
    }
}

/// Where a UDP sub-connection's packets to the client go. An XUDP session is moved to a new
/// Mux connection when the client reconnects, and has none in between.
struct PacketLink {
    state: parking_lot::Mutex<Attachment>,
}

struct Attachment {
    /// Changes with every move, so a writer knows its sender is stale.
    epoch: u64,
    id: u16,
    writer: Option<mpsc::Sender<Vec<u8>>>,
    sessions: Weak<Sessions>,
    generation: u64,
}

impl PacketLink {
    fn new(
        id: u16,
        writer: mpsc::Sender<Vec<u8>>,
        sessions: &Arc<Sessions>,
        generation: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(Attachment {
                epoch: next_generation(),
                id,
                writer: Some(writer),
                sessions: Arc::downgrade(sessions),
                generation,
            }),
        })
    }

    fn attach(
        &self,
        id: u16,
        writer: mpsc::Sender<Vec<u8>>,
        sessions: &Arc<Sessions>,
        generation: u64,
    ) {
        let mut state = self.state.lock();
        state.epoch = next_generation();
        state.id = id;
        state.writer = Some(writer);
        state.sessions = Arc::downgrade(sessions);
        state.generation = generation;
    }

    /// Leaves the current Mux connection (`Session.Close`): the slot there is removed and
    /// packets for the client are dropped until the next attach.
    fn detach(&self) {
        let (sessions, id, generation) = {
            let mut state = self.state.lock();
            state.epoch = next_generation();
            state.writer = None;
            (
                std::mem::take(&mut state.sessions),
                state.id,
                state.generation,
            )
        };
        if let Some(sessions) = sessions.upgrade() {
            sessions.remove_if(id, generation);
        }
    }

    fn current(&self) -> (u64, u16, Option<mpsc::Sender<Vec<u8>>>) {
        let state = self.state.lock();
        (state.epoch, state.id, state.writer.clone())
    }
}

/// `XUDPManager`: XUDP sessions by Global ID, across Mux connections.
struct XudpEntry {
    user: Arc<UserHandle>,
    link: Arc<PacketLink>,
    tx: mpsc::Sender<(Bytes, NetLocation)>,
    target: NetLocation,
    /// Set while the session has no Mux connection (`Expiring`).
    expires: Option<tokio::time::Instant>,
    task: tokio::task::AbortHandle,
}

static XUDP: LazyLock<parking_lot::Mutex<HashMap<[u8; 8], XudpEntry>>> =
    LazyLock::new(Default::default);

/// The session lost its Mux connection: it is ended unless a new one takes it within
/// [`XUDP_EXPIRE`].
fn xudp_expire(global_id: [u8; 8], link: &Arc<PacketLink>) {
    link.detach();
    let deadline = tokio::time::Instant::now() + XUDP_EXPIRE;
    {
        let mut map = XUDP.lock();
        let Some(entry) = map.get_mut(&global_id) else {
            return;
        };
        if !Arc::ptr_eq(&entry.link, link) {
            return;
        }
        entry.expires = Some(deadline);
    }
    let link = link.clone();
    tokio::spawn(async move {
        tokio::time::sleep_until(deadline).await;
        let mut map = XUDP.lock();
        if let Some(entry) = map.get(&global_id)
            && Arc::ptr_eq(&entry.link, &link)
            && entry
                .expires
                .is_some_and(|expires| expires <= tokio::time::Instant::now())
        {
            entry.task.abort();
            map.remove(&global_id);
            log::debug!("XUDP del {global_id:02x?}");
        }
    });
}

/// Context of the inbound connection that carries the Mux connection.
pub struct MuxContext {
    /// The client's address, for the limiter (and as the source of routed connections).
    pub peer: Option<SocketAddr>,
    pub selector: Arc<ClientProxySelector>,
    pub resolver: Arc<dyn Resolver>,
    /// xray's `AllowedNetwork` UDP: a VLESS Vision account may only carry XUDP in Mux.
    pub udp_only: bool,
}

/// Serves a Mux.Cool connection of an authenticated table user. `stream` is positioned after
/// the inbound protocol's request (its response, if any, already written) and `initial` is
/// what was read past the request. The user is not admitted here: each sub-connection is.
pub fn mux_session(
    stream: Box<dyn AsyncStream>,
    initial: Vec<u8>,
    user: Arc<UserHandle>,
    context: MuxContext,
) -> TcpServerSetupResult {
    TcpServerSetupResult::Session(Box::pin(run(stream, initial, user, context)))
}

type Task = Pin<Box<dyn Future<Output = ()> + Send>>;

async fn run(
    stream: Box<dyn AsyncStream>,
    initial: Vec<u8>,
    user: Arc<UserHandle>,
    context: MuxContext,
) {
    let (read_half, write_half) = tokio::io::split(stream);
    let mut reader = tokio::io::BufReader::with_capacity(
        16 * 1024,
        AsyncReadExt::chain(std::io::Cursor::new(initial), read_half),
    );
    let (frames, frames_rx) = mpsc::channel(FRAME_QUEUE);
    let (spawn, spawn_rx) = mpsc::unbounded_channel();
    let worker = Worker {
        sessions: Arc::new(Sessions::default()),
        frames,
        spawn,
        user: user.clone(),
        context,
    };
    let result = tokio::select! {
        result = worker.read_loop(&mut reader) => result,
        result = write_loop(frames_rx, write_half) => result,
        () = supervise(spawn_rx) => Ok(()),
        () = idle(&worker.sessions) => Ok(()),
        () = user.cancelled().cancelled() => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "user removed",
        )),
    };
    worker.close();
    match result {
        Ok(()) => log::debug!("{}: mux connection ended", user.email()),
        Err(error) if crate::util::is_disconnect(&error) => {
            log::debug!("{}: mux connection ended: {error}", user.email())
        }
        Err(error) => log::info!("{}: mux connection ended: {error}", user.email()),
    }
}

async fn write_loop(
    mut frames: mpsc::Receiver<Vec<u8>>,
    mut writer: tokio::io::WriteHalf<Box<dyn AsyncStream>>,
) -> io::Result<()> {
    while let Some(mut batch) = frames.recv().await {
        while batch.len() < WRITE_BATCH {
            match frames.try_recv() {
                Ok(frame) => batch.extend_from_slice(&frame),
                Err(_) => break,
            }
        }
        writer.write_all(&batch).await?;
        if frames.is_empty() {
            writer.flush().await?;
        }
    }
    Ok(())
}

/// Owns the sub-connection tasks: they end with the Mux connection.
async fn supervise(mut spawn: mpsc::UnboundedReceiver<Task>) {
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            task = spawn.recv() => match task {
                Some(task) => {
                    tasks.spawn(task);
                }
                None => std::future::pending().await,
            },
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
}

/// `ServerWorker.monitor`: ends when a whole tick passed without any sub-connection.
async fn idle(sessions: &Sessions) {
    let start = tokio::time::Instant::now() + IDLE_CHECK;
    let mut ticks = tokio::time::interval_at(start, IDLE_CHECK);
    loop {
        let size = sessions.len();
        let count = sessions.added.load(Ordering::Relaxed);
        ticks.tick().await;
        if size == 0 && sessions.len() == 0 && count == sessions.added.load(Ordering::Relaxed) {
            return;
        }
    }
}

struct Worker {
    sessions: Arc<Sessions>,
    frames: mpsc::Sender<Vec<u8>>,
    spawn: mpsc::UnboundedSender<Task>,
    user: Arc<UserHandle>,
    context: MuxContext,
}

impl Worker {
    async fn read_loop<R: AsyncRead + Unpin>(&self, reader: &mut R) -> io::Result<()> {
        loop {
            let Some(meta) = read_meta(reader).await? else {
                return Ok(());
            };
            match meta.status {
                STATUS_KEEP_ALIVE => {
                    if meta.has_data() {
                        discard_chunk(reader).await?;
                    }
                }
                STATUS_END => {
                    self.end(meta.id);
                    if meta.has_data() {
                        discard_chunk(reader).await?;
                    }
                }
                STATUS_NEW => self.new_session(&meta, reader).await?,
                STATUS_KEEP => self.keep(&meta, reader).await?,
                other => return Err(invalid(format!("unknown status: {other}"))),
            }
        }
    }

    /// The client ended a sub-connection (`Session.Close`).
    fn end(&self, id: u16) {
        let slot = self.sessions.slots.lock().remove(&id);
        if let Some(Slot::Packet {
            link,
            global_id: Some(global_id),
            ..
        }) = slot
        {
            xudp_expire(global_id, &link);
        }
    }

    async fn keep<R: AsyncRead + Unpin>(&self, meta: &Meta, reader: &mut R) -> io::Result<()> {
        if !meta.has_data() {
            return Ok(());
        }
        enum Target {
            Stream(mpsc::Sender<Bytes>, u64),
            Packet(mpsc::Sender<(Bytes, NetLocation)>, NetLocation),
        }
        let target = match self.sessions.slots.lock().get(&meta.id) {
            Some(Slot::Stream { tx, generation }) => Some(Target::Stream(tx.clone(), *generation)),
            Some(Slot::Packet { tx, target, .. }) => {
                Some(Target::Packet(tx.clone(), target.clone()))
            }
            None => None,
        };
        match target {
            None => {
                // Tell the client to close this sub-connection.
                let _ = self.frames.send(end_frame(meta.id, false)).await;
                discard_chunk(reader).await
            }
            Some(Target::Stream(tx, generation)) => {
                let data = read_chunk(reader, None).await?;
                if tx.send(data).await.is_err() {
                    self.sessions.remove_if(meta.id, generation);
                }
                Ok(())
            }
            Some(Target::Packet(tx, default)) => {
                let data = read_chunk(reader, Some(MAX_PACKET)).await?;
                let destination = match &meta.target {
                    Some((_, destination)) => destination.clone(),
                    None => default,
                };
                // A full queue drops the packet, as a congested UDP path would.
                let _ = tx.try_send((data, destination));
                Ok(())
            }
        }
    }

    fn admit(&self) -> io::Result<Arc<Conn>> {
        self.user.admit(self.context.peer).map_err(|error| {
            io::Error::new(error.kind(), format!("failed to dispatch request: {error}"))
        })
    }

    fn relay(&self, setup: TcpServerSetupResult, conn: Arc<Conn>, target: String) -> Task {
        let resolver = self.context.resolver.clone();
        let peer = self.context.peer;
        let email = self.user.email().to_string();
        let permit = crate::resources::try_stream();
        // The access log names a sub-connection's source as xray's mux server does
        // (`inbound.Source`: tcp:ip:port).
        if super::access_log::enabled() {
            crate::client_proxy_selector::set_access(crate::client_proxy_selector::AccessInfo {
                from: peer.map_or_else(String::new, |p| {
                    format!(
                        "tcp:{}",
                        std::net::SocketAddr::new(p.ip().to_canonical(), p.port())
                    )
                }),
                email: Arc::from(email.as_str()),
            });
        }
        Box::pin(crate::client_proxy_selector::inherit_access(async move {
            let Some(_permit) = permit else {
                log::info!(
                    "{email}: mux sub-connection to {target} refused: {}",
                    crate::resources::exhausted()
                );
                return;
            };
            let setup = meter_setup_result(setup, conn);
            let result =
                crate::tcp::tcp_server::run_setup_result(setup, peer, resolver, CONNECT_TIMEOUT)
                    .await;
            match result {
                Ok(()) => {}
                Err(error) if crate::util::is_disconnect(&error) => {
                    log::debug!("{email}: mux sub-connection to {target} ended: {error}")
                }
                Err(error) => log::info!("{email}: mux sub-connection to {target} ended: {error}"),
            }
        }))
    }

    async fn new_session<R: AsyncRead + Unpin>(
        &self,
        meta: &Meta,
        reader: &mut R,
    ) -> io::Result<()> {
        let Some((network, target)) = meta.target.clone() else {
            return Err(invalid("new sub-connection without a destination"));
        };
        log::debug!("{}: mux request for {network}:{target}", self.user.email());
        if self.context.udp_only && network != Network::Udp {
            // It breaks the whole Mux connection, as in xray.
            return Err(invalid(format!("unexpected network {network}")));
        }
        if let Some(global_id) = meta.global_id {
            let data = read_chunk(reader, Some(MAX_PACKET)).await?;
            return self.new_xudp(meta.id, global_id, target, data);
        }
        let conn = match self.admit() {
            Ok(conn) => conn,
            Err(error) => {
                if meta.has_data() {
                    discard_chunk(reader).await?;
                }
                return Err(error);
            }
        };
        let generation = next_generation();
        match network {
            Network::Tcp => {
                let (tx, rx) = mpsc::channel(STREAM_QUEUE);
                self.sessions.insert(
                    meta.id,
                    Slot::Stream {
                        generation,
                        tx: tx.clone(),
                    },
                );
                let stream = MuxStream {
                    id: meta.id,
                    generation,
                    sessions: self.sessions.clone(),
                    rx,
                    pending: Bytes::new(),
                    writer: PollSender::new(self.frames.clone()),
                    raw_writer: self.frames.clone(),
                    ended: false,
                    peer_closed: false,
                    peer: self.context.peer,
                };
                let setup = TcpServerSetupResult::TcpForward {
                    remote_location: target.clone(),
                    stream: Box::new(stream),
                    need_initial_flush: false,
                    connection_success_response: None,
                    connection_failure_response: None,
                    initial_remote_data: None,
                    proxy_selector: self.context.selector.clone(),
                };
                let _ = self
                    .spawn
                    .send(self.relay(setup, conn, format!("tcp:{target}")));
                if meta.has_data() {
                    let data = read_chunk(reader, None).await?;
                    if tx.send(data).await.is_err() {
                        self.sessions.remove_if(meta.id, generation);
                    }
                }
            }
            Network::Udp => {
                let (tx, rx) = mpsc::channel(PACKET_QUEUE);
                let link =
                    PacketLink::new(meta.id, self.frames.clone(), &self.sessions, generation);
                self.sessions.insert(
                    meta.id,
                    Slot::Packet {
                        generation,
                        tx: tx.clone(),
                        target: target.clone(),
                        link: link.clone(),
                        global_id: None,
                    },
                );
                let task = self.packet_task(rx, target.clone(), link, conn, false);
                let _ = self.spawn.send(task);
                if meta.has_data() {
                    let data = read_chunk(reader, Some(MAX_PACKET)).await?;
                    let _ = tx.try_send((data, target));
                }
            }
        }
        Ok(())
    }

    fn packet_task(
        &self,
        rx: mpsc::Receiver<(Bytes, NetLocation)>,
        target: NetLocation,
        link: Arc<PacketLink>,
        conn: Arc<Conn>,
        xudp: bool,
    ) -> Task {
        let stream = MuxPacketStream {
            rx,
            target: target.clone(),
            link,
            writer: None,
            ended: false,
            xudp,
            peer: self.context.peer,
        };
        let setup = TcpServerSetupResult::MultiDirectionalUdp {
            need_initial_flush: false,
            stream: Box::new(stream),
            proxy_selector: self.context.selector.clone(),
        };
        self.relay(setup, conn, format!("udp:{target}"))
    }

    /// `handleStatusNew` with a Global ID: a known session of this user moves to this Mux
    /// connection (`XUDP hit`), otherwise a new one is dispatched (`XUDP new`).
    fn new_xudp(
        &self,
        id: u16,
        global_id: [u8; 8],
        target: NetLocation,
        data: Bytes,
    ) -> io::Result<()> {
        let generation = next_generation();
        let mut map = XUDP.lock();
        if let Some(entry) = map.get_mut(&global_id)
            && Arc::ptr_eq(&entry.user, &self.user)
            && !entry.tx.is_closed()
        {
            entry.link.detach();
            entry
                .link
                .attach(id, self.frames.clone(), &self.sessions, generation);
            entry.expires = None;
            let _ = entry.tx.try_send((data, target));
            self.sessions.insert(
                id,
                Slot::Packet {
                    generation,
                    tx: entry.tx.clone(),
                    target: entry.target.clone(),
                    link: entry.link.clone(),
                    global_id: Some(global_id),
                },
            );
            log::debug!("XUDP hit {global_id:02x?}");
            return Ok(());
        }
        let conn = self.admit()?;
        let (tx, rx) = mpsc::channel(PACKET_QUEUE);
        let link = PacketLink::new(id, self.frames.clone(), &self.sessions, generation);
        let task = self.packet_task(rx, target.clone(), link.clone(), conn, true);
        let owned_link = link.clone();
        // Not a task of this Mux connection: it outlives it while it waits for the next one.
        let handle = tokio::spawn(async move {
            task.await;
            let mut map = XUDP.lock();
            if map
                .get(&global_id)
                .is_some_and(|entry| Arc::ptr_eq(&entry.link, &owned_link))
            {
                map.remove(&global_id);
            }
        });
        if let Some(previous) = map.insert(
            global_id,
            XudpEntry {
                user: self.user.clone(),
                link: link.clone(),
                tx: tx.clone(),
                target: target.clone(),
                expires: None,
                task: handle.abort_handle(),
            },
        ) {
            // Another user's session, or one that has ended: it stays as it is.
            drop(previous);
        }
        drop(map);
        let _ = tx.try_send((data, target.clone()));
        self.sessions.insert(
            id,
            Slot::Packet {
                generation,
                tx,
                target,
                link,
                global_id: Some(global_id),
            },
        );
        log::debug!("XUDP new {global_id:02x?}");
        Ok(())
    }

    /// The Mux connection ended (`SessionManager.Close`): XUDP sessions wait for the next one.
    fn close(&self) {
        let slots: Vec<Slot> = self
            .sessions
            .slots
            .lock()
            .drain()
            .map(|(_, slot)| slot)
            .collect();
        for slot in slots {
            if let Slot::Packet {
                link,
                global_id: Some(global_id),
                ..
            } = slot
            {
                xudp_expire(global_id, &link);
            }
        }
    }
}

/// A TCP sub-connection, seen from its relay.
struct MuxStream {
    id: u16,
    generation: u64,
    sessions: Arc<Sessions>,
    rx: mpsc::Receiver<Bytes>,
    pending: Bytes,
    writer: PollSender<Vec<u8>>,
    raw_writer: mpsc::Sender<Vec<u8>>,
    /// The End frame was sent.
    ended: bool,
    /// The client ended the sub-connection (or the Mux connection is gone): nothing more can
    /// be sent to it.
    peer_closed: bool,
    peer: Option<SocketAddr>,
}

impl AsyncRead for MuxStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pending.is_empty() {
            match ready!(this.rx.poll_recv(cx)) {
                Some(data) => this.pending = data,
                None => {
                    if !this.ended {
                        this.peer_closed = true;
                    }
                    return Poll::Ready(Ok(()));
                }
            }
        }
        let n = this.pending.len().min(buf.remaining());
        buf.put_slice(&this.pending[..n]);
        this.pending.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.ended || this.peer_closed {
            return Poll::Ready(Err(closed()));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        ready!(this.writer.poll_reserve(cx)).map_err(|_| closed())?;
        let n = buf.len().min(STREAM_CHUNK);
        this.writer
            .send_item(stream_frame(this.id, &buf[..n]))
            .map_err(|_| closed())?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // The connection's writer flushes whenever it has nothing more queued.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.ended {
            // The target is done: End, and the sub-connection is closed both ways (`handle`
            // closes the session after its writer).
            if ready!(this.writer.poll_reserve(cx)).is_ok() {
                let _ = this.writer.send_item(end_frame(this.id, this.peer_closed));
            }
            this.ended = true;
            this.sessions.remove_if(this.id, this.generation);
        }
        Poll::Ready(Ok(()))
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        if !self.ended {
            // The relay failed (`handle` with an error): End with the error option.
            send_detached(&self.raw_writer, end_frame(self.id, true));
        }
        self.sessions.remove_if(self.id, self.generation);
    }
}

impl AsyncPing for MuxStream {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncStream for MuxStream {
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }

    /// Mux.Cool has no half-close: once the client ended the sub-connection, nothing goes
    /// back to it.
    fn closed_by_peer(&self) -> bool {
        self.peer_closed
    }
}

/// A UDP sub-connection, seen from the UDP router: packets carry their own destination,
/// replies carry their source.
struct MuxPacketStream {
    rx: mpsc::Receiver<(Bytes, NetLocation)>,
    target: NetLocation,
    link: Arc<PacketLink>,
    writer: Option<(u64, PollSender<Vec<u8>>)>,
    ended: bool,
    /// An XUDP session drops replies while it has no Mux connection instead of failing.
    xudp: bool,
    peer: Option<SocketAddr>,
}

impl MuxPacketStream {
    /// The current link's sender, `None` while detached.
    fn writer(&mut self) -> Option<(u16, &mut PollSender<Vec<u8>>)> {
        let (epoch, id, sender) = self.link.current();
        let sender = sender?;
        if self
            .writer
            .as_ref()
            .is_none_or(|(current, _)| *current != epoch)
        {
            self.writer = Some((epoch, PollSender::new(sender)));
        }
        self.writer.as_mut().map(|(_, writer)| (id, writer))
    }
}

impl AsyncReadTargetedMessage for MuxPacketStream {
    fn poll_read_targeted_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<NetLocation>> {
        let this = self.get_mut();
        loop {
            match ready!(this.rx.poll_recv(cx)) {
                // An empty read is the end of the stream.
                Some((data, _)) if data.is_empty() => continue,
                Some((data, destination)) => {
                    let n = data.len().min(buf.remaining());
                    buf.put_slice(&data[..n]);
                    return Poll::Ready(Ok(destination));
                }
                None => return Poll::Ready(Ok(this.target.clone())),
            }
        }
    }
}

impl AsyncWriteSourcedMessage for MuxPacketStream {
    fn poll_write_sourced_message(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
        source: &NetLocation,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.ended {
            return Poll::Ready(Err(closed()));
        }
        if buf.len() > MAX_PACKET {
            log::debug!("mux: dropped a {} byte packet from {source}", buf.len());
            return Poll::Ready(Ok(()));
        }
        let xudp = this.xudp;
        let Some((id, writer)) = this.writer() else {
            return Poll::Ready(if xudp { Ok(()) } else { Err(closed()) });
        };
        match ready!(writer.poll_reserve(cx)) {
            Ok(()) => {
                let _ = writer.send_item(packet_frame(id, buf, source));
                Poll::Ready(Ok(()))
            }
            Err(_) if xudp => Poll::Ready(Ok(())),
            Err(_) => Poll::Ready(Err(closed())),
        }
    }
}

impl AsyncFlushMessage for MuxPacketStream {
    fn poll_flush_message(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncShutdownMessage for MuxPacketStream {
    fn poll_shutdown_message(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.ended {
            if let Some((id, writer)) = this.writer()
                && ready!(writer.poll_reserve(cx)).is_ok()
            {
                let _ = writer.send_item(end_frame(id, false));
            }
            this.ended = true;
            this.link.detach();
        }
        Poll::Ready(Ok(()))
    }
}

impl Drop for MuxPacketStream {
    fn drop(&mut self) {
        if !self.ended {
            let (_, id, sender) = self.link.current();
            if let Some(sender) = sender {
                send_detached(&sender, end_frame(id, true));
            }
            self.link.detach();
        }
    }
}

impl AsyncPing for MuxPacketStream {
    fn supports_ping(&self) -> bool {
        false
    }

    fn poll_write_ping(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        Poll::Ready(Ok(false))
    }
}

impl AsyncTargetedMessageStream for MuxPacketStream {
    fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }
}

#[cfg(test)]
mod tests;
