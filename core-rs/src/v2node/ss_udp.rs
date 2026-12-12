//! Shadowsocks UDP for table users, served on the node's port beside TCP, as xray serves it
//! (`proxy/shadowsocks/server.go` `handleUDPPayload`, `proxy/shadowsocks_2022/inbound_multi.go`
//! `processUDP`).
//!
//! AEAD: a session per client address (xray's cone UDP worker). Its first packet that opens
//! with some user's key fixes the user; later packets from that address are opened with that
//! user's key only and dropped when they do not open.
//!
//! 2022 multi-user: a session per client session ID. The first packet's identity header names
//! the user; replies go to the address the session was last seen from.
//!
//! Each session is one link of xray's dispatcher: admitted once by the limiter with
//! `isTCP = false` (speed limit only), metered by payload bytes, rate limited, closed when its
//! user is removed and after [`SESSION_IDLE`] without packets.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aws_lc_rs::aead::{AES_128_GCM, AES_256_GCM, Aad, Algorithm, LessSafeKey, Nonce, UnboundKey};
use lru::LruCache;
use parking_lot::Mutex;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use super::user::{Conn, UserHandle, UserTable, psk_hash};
use crate::address::{Address, NetLocation};
use crate::client_proxy_selector::ClientProxySelector;
use crate::resolver::Resolver;
use crate::routing::udp_relay::UdpRelay;
use crate::uot::{parse_socks_packet_address, write_socks_packet_address};

/// Per listener, shared by all users. Each active link owns a routing task and sockets.
const MAX_SESSIONS: usize = 16_384;
const PER_SOURCE: usize = 256;
const EVICT_IDLE: Duration = Duration::from_secs(5);
/// xray's UDP dispatcher drops a link after a minute without traffic.
const SESSION_IDLE: Duration = Duration::from_secs(60);
/// Packets queued towards the targets of one session; more are dropped, as xray's pipe
/// (`DiscardOverflow`) drops them.
const UPLINK_QUEUE: usize = 256;
const TAG_LEN: usize = 16;
const MAX_PACKET: usize = 65535;

const SESSION_SUBKEY: &str = "shadowsocks 2022 session subkey";

/// How packets are protected.
#[derive(Clone)]
pub(super) enum Mode {
    Aead {
        algorithm: &'static Algorithm,
        salt_len: usize,
    },
    /// 2022 multi-user: `ipsk` is the server key, `key_len` 16 or 32 (AES-128/256-GCM).
    Aead2022 { ipsk: Arc<[u8]> },
}

/// One packet from a client, opened.
struct Request {
    target: NetLocation,
    payload: Vec<u8>,
}

fn aead(algorithm: &'static Algorithm, key: &[u8]) -> Option<LessSafeKey> {
    UnboundKey::new(algorithm, key).ok().map(LessSafeKey::new)
}

fn gcm_for(key_len: usize) -> &'static Algorithm {
    if key_len == 16 {
        &AES_128_GCM
    } else {
        &AES_256_GCM
    }
}

fn aes_encrypt_block(key: &[u8], block: &mut [u8; 16]) -> std::io::Result<()> {
    use aws_lc_rs::cipher::{AES_128, AES_256, EncryptingKey, EncryptionContext, UnboundCipherKey};
    let algorithm = if key.len() == 16 { &AES_128 } else { &AES_256 };
    UnboundCipherKey::new(algorithm, key)
        .and_then(EncryptingKey::ecb)
        .and_then(|key| key.less_safe_encrypt(block, EncryptionContext::None))
        .map(|_| ())
        .map_err(|_| std::io::Error::other("AES block encryption failed"))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_target(data: &[u8]) -> Option<(NetLocation, usize)> {
    parse_socks_packet_address(data).ok().flatten()
}

/// AEAD: opens `packet` (salt, sealed address and payload) with a user's master key.
fn open_aead(
    algorithm: &'static Algorithm,
    salt_len: usize,
    key: &[u8],
    packet: &[u8],
) -> Option<Request> {
    if key.len() != algorithm.key_len() || packet.len() < salt_len + TAG_LEN {
        return None;
    }
    let (salt, sealed) = packet.split_at(salt_len);
    let session_key = crate::shadowsocks::aead_session_key(key, salt);
    let mut data = sealed.to_vec();
    let plain_len = aead(algorithm, &session_key)?
        .open_in_place(
            Nonce::assume_unique_for_key([0; 12]),
            Aad::empty(),
            &mut data,
        )
        .ok()?
        .len();
    data.truncate(plain_len);
    let (target, used) = parse_target(&data)?;
    data.drain(..used);
    Some(Request {
        target,
        payload: data,
    })
}

/// AEAD: a reply from `source` sealed with the user's master key.
fn seal_aead(
    algorithm: &'static Algorithm,
    salt_len: usize,
    key: &[u8],
    source: &NetLocation,
    payload: &[u8],
) -> std::io::Result<Vec<u8>> {
    let mut packet = vec![0u8; salt_len + 259 + payload.len() + TAG_LEN];
    rand::Rng::fill_bytes(&mut rand::rng(), &mut packet[..salt_len]);
    let session_key = crate::shadowsocks::aead_session_key(key, &packet[..salt_len]);
    let used = write_socks_packet_address(&mut packet[salt_len..], source)?;
    let plain_end = salt_len + used + payload.len();
    packet[salt_len + used..plain_end].copy_from_slice(payload);
    let key = aead(algorithm, &session_key).ok_or_else(|| std::io::Error::other("bad key"))?;
    let tag = key
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key([0; 12]),
            Aad::empty(),
            &mut packet[salt_len..plain_end],
        )
        .map_err(|_| std::io::Error::other("seal failed"))?;
    packet[plain_end..plain_end + TAG_LEN].copy_from_slice(tag.as_ref());
    packet.truncate(plain_end + TAG_LEN);
    Ok(packet)
}

/// SIP022 sliding window of packet IDs (xray `SlidingWindow`), 1024 packets wide.
#[derive(Default)]
struct PacketWindow {
    last: u64,
    seen: [u64; 16],
    any: bool,
}

const WINDOW: u64 = 1024;

impl PacketWindow {
    fn check(&self, id: u64) -> bool {
        if !self.any || id > self.last {
            return true;
        }
        if self.last - id >= WINDOW {
            return false;
        }
        let bit = id % WINDOW;
        self.seen[(bit / 64) as usize] & (1 << (bit % 64)) == 0
    }

    fn add(&mut self, id: u64) {
        if !self.any || id > self.last {
            let advance = if self.any { id - self.last } else { WINDOW };
            if advance >= WINDOW {
                self.seen = [0; 16];
            } else {
                for skipped in self.last + 1..=id {
                    let bit = skipped % WINDOW;
                    self.seen[(bit / 64) as usize] &= !(1 << (bit % 64));
                }
            }
            self.last = id;
            self.any = true;
        }
        let bit = id % WINDOW;
        self.seen[(bit / 64) as usize] |= 1 << (bit % 64);
    }
}

/// 2022: the state a client session needs to open its packets and seal the replies.
struct Session2022 {
    client_body: LessSafeKey,
    window: PacketWindow,
    server_session_id: u64,
    server_packet_id: AtomicU64,
    server_header_key: Box<[u8]>,
    server_body: LessSafeKey,
}

impl Session2022 {
    fn new(user: &UserHandle, client_session: [u8; 8]) -> Option<Self> {
        let psk = user.key();
        let algorithm = gcm_for(psk.len());
        let client_body = aead(
            algorithm,
            &crate::shadowsocks::blake3_subkey(SESSION_SUBKEY, psk, &client_session, psk.len()),
        )?;
        let mut server_session_id = 0u64;
        while server_session_id == 0 {
            server_session_id = rand::random();
        }
        let server_body = aead(
            algorithm,
            &crate::shadowsocks::blake3_subkey(
                SESSION_SUBKEY,
                psk,
                &server_session_id.to_be_bytes(),
                psk.len(),
            ),
        )?;
        Some(Self {
            server_header_key: psk.into(),
            client_body,
            window: PacketWindow::default(),
            server_session_id,
            server_packet_id: AtomicU64::new(0),
            server_body,
        })
    }

    /// Opens a packet body (after the separate and identity headers).
    fn open(&self, raw_header: &[u8; 16], body: &[u8]) -> Option<Request> {
        let mut data = body.to_vec();
        let nonce = Nonce::try_assume_unique_for_key(&raw_header[4..16]).ok()?;
        let plain_len = self
            .client_body
            .open_in_place(nonce, Aad::empty(), &mut data)
            .ok()?
            .len();
        data.truncate(plain_len);
        // type, timestamp, padding length
        if data.len() < 11 || data[0] != 0 {
            return None;
        }
        let timestamp = u64::from_be_bytes(data[1..9].try_into().unwrap());
        if timestamp.abs_diff(unix_now()) > 30 {
            return None;
        }
        let padding = u16::from_be_bytes([data[9], data[10]]) as usize;
        let start = 11 + padding;
        let (target, used) = parse_target(data.get(start..)?)?;
        data.drain(..start + used);
        Some(Request {
            target,
            payload: data,
        })
    }

    fn seal(
        &self,
        client_session: u64,
        source: &NetLocation,
        payload: &[u8],
    ) -> std::io::Result<Vec<u8>> {
        let packet_id = self.server_packet_id.fetch_add(1, Ordering::Relaxed);
        let mut raw = [0u8; 16];
        raw[..8].copy_from_slice(&self.server_session_id.to_be_bytes());
        raw[8..].copy_from_slice(&packet_id.to_be_bytes());
        let mut packet = vec![0u8; 16 + 19 + 259 + payload.len() + TAG_LEN];
        let mut header = raw;
        aes_encrypt_block(&self.server_header_key, &mut header)?;
        packet[..16].copy_from_slice(&header);
        packet[16] = 1;
        packet[17..25].copy_from_slice(&unix_now().to_be_bytes());
        packet[25..33].copy_from_slice(&client_session.to_be_bytes());
        packet[33..35].copy_from_slice(&0u16.to_be_bytes());
        let used = write_socks_packet_address(&mut packet[35..], source)?;
        let plain_end = 35 + used + payload.len();
        packet[35 + used..plain_end].copy_from_slice(payload);
        let nonce = Nonce::try_assume_unique_for_key(&raw[4..16])
            .map_err(|_| std::io::Error::other("bad nonce"))?;
        let tag = self
            .server_body
            .seal_in_place_separate_tag(nonce, Aad::empty(), &mut packet[16..plain_end])
            .map_err(|_| std::io::Error::other("seal failed"))?;
        packet[plain_end..plain_end + TAG_LEN].copy_from_slice(tag.as_ref());
        packet.truncate(plain_end + TAG_LEN);
        Ok(packet)
    }
}

/// How replies to a session are sealed.
enum Sealer {
    Aead {
        algorithm: &'static Algorithm,
        salt_len: usize,
        user: Arc<UserHandle>,
    },
    Aead2022 {
        session: Arc<Mutex<Session2022>>,
        client_session: u64,
    },
}

impl Sealer {
    fn seal(&self, source: &NetLocation, payload: &[u8]) -> std::io::Result<Vec<u8>> {
        match self {
            Sealer::Aead {
                algorithm,
                salt_len,
                user,
            } => seal_aead(algorithm, *salt_len, user.key(), source, payload),
            Sealer::Aead2022 {
                session,
                client_session,
            } => session.lock().seal(*client_session, source, payload),
        }
    }
}

/// The sending side of a running session, kept by the receive loop.
struct SessionEntry {
    // Interrupt even a throttled relay with a full uplink queue on eviction.
    _cancel: DropGuard,
    last_packet: Instant,
    generation: u64,
    user: Arc<UserHandle>,
    uplink: mpsc::Sender<Request>,
    /// Where replies go: the address the session was last seen from.
    client: Arc<Mutex<SocketAddr>>,
    /// 2022 only.
    state: Option<Arc<Mutex<Session2022>>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SessionKey {
    Address(SocketAddr),
    ClientSession(u64),
}

// Keep two recency lists so an over-quota source can never displace another
// source, and a refusal never requires scanning the whole listener.
struct Sessions {
    links: LruCache<SessionKey, SessionEntry>,
    by_ip: HashMap<IpAddr, LruCache<SessionKey, ()>>,
}

impl Sessions {
    fn new(capacity: usize) -> Self {
        Self {
            links: LruCache::sparse(NonZeroUsize::new(capacity).unwrap()),
            by_ip: HashMap::new(),
        }
    }

    fn peek(&self, key: &SessionKey) -> Option<&SessionEntry> {
        self.links.peek(key)
    }

    fn unindex(&mut self, ip: IpAddr, key: &SessionKey) {
        let keys = self.by_ip.get_mut(&ip).unwrap();
        keys.pop(key);
        if keys.is_empty() {
            self.by_ip.remove(&ip);
        }
    }

    fn pop(&mut self, key: &SessionKey) {
        if let Some(entry) = self.links.pop(key) {
            self.unindex(entry.client.lock().ip().to_canonical(), key);
        }
    }

    fn make_room(&mut self, ip: IpAddr, moving: bool) -> bool {
        let victim = if let Some(keys) = self.by_ip.get(&ip)
            && keys.len() >= PER_SOURCE
        {
            keys.peek_lru().map(|(k, _)| *k)
        } else if !moving && self.links.len() == self.links.cap().get() {
            self.links.peek_lru().map(|(k, _)| *k)
        } else {
            None
        };
        if let Some(key) = victim {
            if self.links.peek(&key).unwrap().last_packet.elapsed() < EVICT_IDLE {
                return false;
            }
            self.pop(&key);
        }
        true
    }

    fn index(&mut self, ip: IpAddr, key: SessionKey) {
        self.by_ip
            .entry(ip)
            .or_insert_with(LruCache::unbounded)
            .put(key, ());
    }

    fn put(&mut self, key: SessionKey, entry: SessionEntry) {
        self.index(entry.client.lock().ip().to_canonical(), key);
        debug_assert!(self.links.len() < self.links.cap().get());
        self.links.put(key, entry);
    }

    fn touch(&mut self, key: SessionKey, client: Option<SocketAddr>) -> Option<&SessionEntry> {
        let old = self.peek(&key)?.client.lock().ip().to_canonical();
        let ip = client.map_or(old, |addr| addr.ip().to_canonical());
        // SIP022 permits a client session to migrate to a different IP.
        if old != ip {
            if !self.make_room(ip, true) {
                return None;
            }
            self.unindex(old, &key);
            self.index(ip, key);
        } else {
            self.by_ip.get_mut(&ip).unwrap().promote(&key);
        }
        let entry = self.links.get_mut(&key)?;
        if let Some(addr) = client {
            *entry.client.lock() = addr;
        }
        entry.last_packet = Instant::now();
        Some(entry)
    }
}

fn retire(sessions: &Mutex<Sessions>, ended: Result<(SessionKey, u64), tokio::task::JoinError>) {
    if let Ok((key, generation)) = ended {
        let mut sessions = sessions.lock();
        if sessions
            .peek(&key)
            .is_some_and(|s| s.generation == generation)
        {
            sessions.pop(&key);
        }
    }
}

pub(super) struct Server {
    pub tag: Arc<str>,
    pub mode: Mode,
    pub table: Arc<UserTable>,
    pub resolver: Arc<dyn Resolver>,
    /// The node's selector: its router decides every target (and blocks private ones).
    pub selector: Arc<ClientProxySelector>,
}

impl Server {
    /// Receives until the node stops (the future is dropped, which ends every session).
    pub(super) async fn serve(self, socket: UdpSocket) {
        self.serve_with_capacity(socket, MAX_SESSIONS).await;
    }

    async fn serve_with_capacity(self, socket: UdpSocket, capacity: usize) {
        let socket = Arc::new(socket);
        let sessions = Arc::new(Mutex::new(Sessions::new(capacity)));
        let mut tasks: JoinSet<(SessionKey, u64)> = JoinSet::new();
        let mut generation = 0u64;
        let mut buf = vec![0u8; MAX_PACKET];
        loop {
            let (len, client) = tokio::select! {
                received = socket.recv_from(&mut buf) => match received {
                    Ok(received) => received,
                    Err(error) => {
                        log::debug!("{}: UDP receive failed: {error}", self.tag);
                        continue;
                    }
                },
                Some(ended) = tasks.join_next(), if !tasks.is_empty() => {
                    retire(&sessions, ended);
                    continue;
                }
            };
            let packet = &buf[..len];
            let opened = match &self.mode {
                Mode::Aead {
                    algorithm,
                    salt_len,
                } => self.open_aead_packet(
                    &mut sessions.lock(),
                    client,
                    algorithm,
                    *salt_len,
                    packet,
                ),
                Mode::Aead2022 { ipsk } => {
                    self.open_2022_packet(&mut sessions.lock(), client, ipsk, packet)
                }
            };
            let Some((key, request, new_session)) = opened else {
                log::debug!("{}: dropping invalid UDP packet from {client}", self.tag);
                super::access_log::rejected(
                    &format!("udp:{client}"),
                    "failed to decrypt UDP payload",
                );
                continue;
            };
            {
                // Only an authenticated, non-replayed packet may promote a session.
                let mut active = sessions.lock();
                if let Some(entry) = active.touch(key, Some(client)) {
                    if entry.user.cancelled().is_cancelled() {
                        active.pop(&key);
                        continue;
                    }
                    if entry.uplink.try_send(request).is_err() {
                        log::debug!("{}: UDP queue of {client} full, packet dropped", self.tag);
                    }
                    continue;
                }
            }
            // A new session: the dispatcher's link, admitted by the limiter.
            let Some((user, sealer, state)) = new_session else {
                continue;
            };
            let conn = match user.admit_udp(Some(client)) {
                Ok(conn) => conn,
                Err(error) => {
                    log::info!("{}: {client}: {error}", self.tag);
                    continue;
                }
            };
            // Make room before creating another relay. Wait for cancellation at capacity
            // so churn cannot leave an unbounded tail of draining tasks and sockets.
            if !sessions.lock().make_room(client.ip().to_canonical(), false) {
                continue;
            }
            if tasks.len() >= capacity
                && let Some(ended) = tasks.join_next().await
            {
                retire(&sessions, ended);
            }
            // The link goes through the node's router: rules, dns_out and freedom's private
            // block, as xray's dispatcher sends every UDP target.
            let access = crate::client_proxy_selector::AccessInfo {
                from: format!("udp:{client}"),
                email: Arc::from(user.email()),
            };
            let outbound = match crate::client_proxy_selector::with_access_sync(access, || {
                UdpRelay::new(self.selector.clone(), self.resolver.clone(), Some(client))
            }) {
                Ok(relay) => relay,
                Err(error) => {
                    log::error!("{}: UDP outbound: {error}", self.tag);
                    continue;
                }
            };
            generation += 1;
            let (uplink, queue) = mpsc::channel(UPLINK_QUEUE);
            let _ = uplink.try_send(request);
            let client_address = Arc::new(Mutex::new(client));
            let cancelled = CancellationToken::new();
            sessions.lock().put(
                key,
                SessionEntry {
                    _cancel: cancelled.clone().drop_guard(),
                    last_packet: Instant::now(),
                    generation,
                    user,
                    uplink,
                    client: client_address.clone(),
                    state,
                },
            );
            let session = Session {
                tag: self.tag.clone(),
                conn,
                outbound: Arc::new(outbound),
                inbound: socket.clone(),
                client: client_address,
                sealer,
                last_active: Mutex::new(Instant::now()),
            };
            let this_generation = generation;
            let active = sessions.clone();
            tasks.spawn(async move {
                tokio::select! {
                    () = cancelled.cancelled() => {}
                    () = session.run(queue, &active, key, this_generation) => {}
                }
                (key, this_generation)
            });
        }
    }

    #[allow(clippy::type_complexity)]
    fn open_aead_packet(
        &self,
        sessions: &mut Sessions,
        client: SocketAddr,
        algorithm: &'static Algorithm,
        salt_len: usize,
        packet: &[u8],
    ) -> Option<(
        SessionKey,
        Request,
        Option<(Arc<UserHandle>, Sealer, Option<Arc<Mutex<Session2022>>>)>,
    )> {
        let key = SessionKey::Address(client);
        if let Some(entry) = sessions.peek(&key)
            && !entry.user.cancelled().is_cancelled()
        {
            // xray `DecodeUDPPacketWithUser`: the session's user only.
            let request = open_aead(algorithm, salt_len, entry.user.key(), packet)?;
            return Some((key, request, None));
        }
        sessions.pop(&key);
        let mut opened = None;
        let user = self.table.find_scan(Some(client.ip()), |user| {
            opened = open_aead(algorithm, salt_len, user.key(), packet);
            opened.is_some()
        })?;
        let sealer = Sealer::Aead {
            algorithm,
            salt_len,
            user: user.clone(),
        };
        Some((key, opened?, Some((user, sealer, None))))
    }

    #[allow(clippy::type_complexity)]
    fn open_2022_packet(
        &self,
        sessions: &mut Sessions,
        _client: SocketAddr,
        ipsk: &[u8],
        packet: &[u8],
    ) -> Option<(
        SessionKey,
        Request,
        Option<(Arc<UserHandle>, Sealer, Option<Arc<Mutex<Session2022>>>)>,
    )> {
        // separate header, identity header, sealed body (type, timestamp, padding length)
        if packet.len() < 16 + 16 + 11 + TAG_LEN {
            return None;
        }
        let raw = crate::shadowsocks::aes_decrypt_block(ipsk, &packet[..16]).ok()?;
        let client_session = u64::from_be_bytes(raw[..8].try_into().unwrap());
        let packet_id = u64::from_be_bytes(raw[8..].try_into().unwrap());
        let key = SessionKey::ClientSession(client_session);
        let body = &packet[32..];
        if let Some(entry) = sessions.peek(&key)
            && let Some(state) = &entry.state
            && !entry.user.cancelled().is_cancelled()
        {
            let mut state = state.lock();
            if !state.window.check(packet_id) {
                return None;
            }
            let request = state.open(&raw, body)?;
            state.window.add(packet_id);
            return Some((key, request, None));
        }
        sessions.pop(&key);
        let mut hash = crate::shadowsocks::aes_decrypt_block(ipsk, &packet[16..32]).ok()?;
        for (byte, mask) in hash.iter_mut().zip(raw.iter()) {
            *byte ^= mask;
        }
        let user = self.table.find_psk_hash(&hash)?;
        debug_assert_eq!(psk_hash(user.key()), hash);
        let mut state = Session2022::new(&user, raw[..8].try_into().unwrap())?;
        let request = state.open(&raw, body)?;
        state.window.add(packet_id);
        let state = Arc::new(Mutex::new(state));
        let sealer = Sealer::Aead2022 {
            session: state.clone(),
            client_session,
        };
        Some((key, request, Some((user, sealer, Some(state)))))
    }
}

/// One running session: the targets' side of the link.
struct Session {
    tag: Arc<str>,
    conn: Arc<Conn>,
    /// The routed link: one routing decision and outbound per target.
    outbound: Arc<UdpRelay>,
    inbound: Arc<UdpSocket>,
    client: Arc<Mutex<SocketAddr>>,
    sealer: Sealer,
    last_active: Mutex<Instant>,
}

impl Session {
    fn touch(&self) {
        *self.last_active.lock() = Instant::now();
    }

    async fn throttle(&self, bytes: usize) {
        if let Some(bucket) = &self.conn.bucket {
            let wait = bucket.take(bytes as i64);
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }

    async fn run(
        self,
        queue: mpsc::Receiver<Request>,
        sessions: &Mutex<Sessions>,
        key: SessionKey,
        generation: u64,
    ) {
        let removed = self.conn.user().cancelled().clone();
        tokio::select! {
            () = removed.cancelled() => {}
            () = self.uplink(queue) => {}
            () = self.downlink(sessions, key, generation) => {}
            () = wait_for_idle(&self.last_active) => {}
        }
    }

    async fn uplink(&self, mut queue: mpsc::Receiver<Request>) {
        while let Some(request) = queue.recv().await {
            self.touch();
            // Counted when handed to the link, as xray's dispatcher counts it.
            self.conn.add_up(request.payload.len());
            self.throttle(request.payload.len()).await;
            let target = request.target;
            if let Err(error) = self.outbound.send(request.payload.into(), target).await {
                log::debug!("{}: UDP link closed: {error}", self.tag);
                return;
            }
        }
    }

    async fn downlink(&self, sessions: &Mutex<Sessions>, key: SessionKey, generation: u64) {
        loop {
            let Ok((buf, source)) = self.outbound.recv().await else {
                return;
            };
            {
                let mut active = sessions.lock();
                if active.peek(&key).is_none_or(|s| s.generation != generation) {
                    return;
                }
                active.touch(key, None);
            }
            let len = buf.len();
            self.touch();
            let source = match source.address() {
                Address::Ipv4(ip) => NetLocation::from_ip_addr(IpAddr::V4(*ip), source.port()),
                Address::Ipv6(ip) => {
                    NetLocation::from_ip_addr(IpAddr::V6(*ip).to_canonical(), source.port())
                }
                Address::Hostname(_) => source,
            };
            let packet = match self.sealer.seal(&source, &buf) {
                Ok(packet) => packet,
                Err(error) => {
                    log::debug!("{}: UDP reply from {source}: {error}", self.tag);
                    continue;
                }
            };
            self.throttle(len).await;
            let client = *self.client.lock();
            match self.inbound.send_to(&packet, client).await {
                Ok(_) => self.conn.add_down(len),
                Err(error) => log::debug!("{}: UDP reply to {client}: {error}", self.tag),
            }
        }
    }
}

async fn wait_for_idle(last_active: &Mutex<Instant>) {
    loop {
        let deadline = *last_active.lock() + SESSION_IDLE;
        if deadline <= Instant::now() {
            return;
        }
        tokio::time::sleep_until(deadline).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2node::limiter;
    use crate::v2node::panel::UserInfo;
    use crate::v2node::user::UserKey;

    const A: &str = "b0e80a62-8a51-47f0-91f1-f0f7faf8d9d4";
    const B: &str = "c1e80a62-8a51-47f0-91f1-f0f7faf8d9d5";

    fn users(ids: &[(i64, &str)]) -> Vec<UserInfo> {
        ids.iter()
            .map(|&(id, uuid)| UserInfo {
                id,
                uuid: uuid.into(),
                ..UserInfo::default()
            })
            .collect()
    }

    /// The selector of a node of `node_type` with these panel routes.
    fn selector(node_type: &str, routes: &str) -> Arc<ClientProxySelector> {
        let body: serde_json::Value = serde_json::from_str(routes).unwrap();
        let routes = crate::v2node::routing::routes(&body);
        let routing = Arc::new(
            crate::v2node::routing::Routing::build(&[("ss-udp".into(), routes)], false).unwrap(),
        );
        let resolver = routing.resolver();
        crate::v2node::node::selector(&resolver, routing.router("ss-udp", node_type, true)).unwrap()
    }

    #[test]
    fn packet_window_rejects_replays_and_old_ids() {
        let mut window = PacketWindow::default();
        for id in [0, 1, 5, 3] {
            assert!(window.check(id));
            window.add(id);
            assert!(!window.check(id));
        }
        assert!(window.check(2));
        window.add(5000);
        assert!(!window.check(3000));
        assert!(window.check(4999));
        assert!(!window.check(5000));
    }

    /// An AEAD client packet as xray encodes it.
    fn client_aead_packet(key: &[u8], target: &NetLocation, payload: &[u8]) -> Vec<u8> {
        seal_aead(&AES_128_GCM, 16, key, target, payload).unwrap()
    }

    #[test]
    fn aead_packets_open_with_the_right_user_only() {
        let table = UserTable::new("ss-udp-aead", UserKey::Shadowsocks { key_len: 16 });
        table.add(&users(&[(1, A), (2, B)]));
        let key_b = crate::shadowsocks::password_key(B, 16);
        let target = NetLocation::from_str("45.45.45.45:5353", None).unwrap();
        let packet = client_aead_packet(&key_b, &target, b"ping");
        let mut opened = None;
        let user = table
            .find_scan(None, |user| {
                opened = open_aead(&AES_128_GCM, 16, user.key(), &packet);
                opened.is_some()
            })
            .unwrap();
        assert_eq!(user.email(), format!("ss-udp-aead|{B}"));
        let request = opened.unwrap();
        assert_eq!(request.target, target);
        assert_eq!(request.payload, b"ping");
        let key_a = crate::shadowsocks::password_key(A, 16);
        assert!(open_aead(&AES_128_GCM, 16, &key_a, &packet).is_none());
        let mut corrupt = packet.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(open_aead(&AES_128_GCM, 16, &key_b, &corrupt).is_none());
    }

    /// A 2022 multi-user client packet as xray's `ClientUDPSession.EncodePacket` builds it.
    fn client_2022_packet(
        ipsk: &[u8],
        upsk: &[u8],
        session: u64,
        packet_id: u64,
        target: &NetLocation,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut raw = [0u8; 16];
        raw[..8].copy_from_slice(&session.to_be_bytes());
        raw[8..].copy_from_slice(&packet_id.to_be_bytes());
        let mut header = raw;
        aes_encrypt_block(ipsk, &mut header).unwrap();
        let mut eih = psk_hash(upsk);
        for (byte, mask) in eih.iter_mut().zip(raw.iter()) {
            *byte ^= mask;
        }
        aes_encrypt_block(ipsk, &mut eih).unwrap();
        let mut body = vec![0u8];
        body.extend_from_slice(&unix_now().to_be_bytes());
        body.extend_from_slice(&3u16.to_be_bytes());
        body.extend_from_slice(&[0, 0, 0]);
        let mut address = [0u8; 300];
        let used = write_socks_packet_address(&mut address, target).unwrap();
        body.extend_from_slice(&address[..used]);
        body.extend_from_slice(payload);
        let key = aead(
            gcm_for(upsk.len()),
            &crate::shadowsocks::blake3_subkey(SESSION_SUBKEY, upsk, &raw[..8], upsk.len()),
        )
        .unwrap();
        key.seal_in_place_append_tag(
            Nonce::try_assume_unique_for_key(&raw[4..16]).unwrap(),
            Aad::empty(),
            &mut body,
        )
        .unwrap();
        [&header[..], &eih[..], &body[..]].concat()
    }

    #[test]
    fn aead_2022_packets_name_their_user_and_replies_open_with_its_key() {
        let ipsk = b"1234567890123456";
        let table = UserTable::new("ss-udp-2022", UserKey::Shadowsocks2022 { key_len: 16 });
        table.add(&users(&[(1, A), (2, B)]));
        let server = Server {
            tag: "t".into(),
            mode: Mode::Aead2022 {
                ipsk: Arc::from(&ipsk[..]),
            },
            table: table.clone(),
            resolver: Arc::new(crate::resolver::NativeResolver::new()),
            selector: selector("shadowsocks", "{}"),
        };
        let target = NetLocation::from_str("45.45.45.45:5353", None).unwrap();
        let upsk = &B.as_bytes()[..16];
        let packet = client_2022_packet(ipsk, upsk, 77, 0, &target, b"ping");
        let mut sessions = Sessions::new(MAX_SESSIONS);
        let client: SocketAddr = "198.51.100.1:4000".parse().unwrap();
        let (key, request, new) = server
            .open_2022_packet(&mut sessions, client, ipsk, &packet)
            .unwrap();
        assert!(key == SessionKey::ClientSession(77));
        assert_eq!(request.payload, b"ping");
        assert_eq!(request.target, target);
        let (user, sealer, state) = new.unwrap();
        assert_eq!(user.email(), format!("ss-udp-2022|{B}"));

        // The reply: header under the user PSK, body under its session subkey.
        let reply = sealer.seal(&target, b"pong").unwrap();
        let raw = crate::shadowsocks::aes_decrypt_block(upsk, &reply[..16]).unwrap();
        let server_key = crate::shadowsocks::blake3_subkey(SESSION_SUBKEY, upsk, &raw[..8], 16);
        let mut body = reply[16..].to_vec();
        let plain = aead(&AES_128_GCM, &server_key)
            .unwrap()
            .open_in_place(
                Nonce::try_assume_unique_for_key(&raw[4..16]).unwrap(),
                Aad::empty(),
                &mut body,
            )
            .unwrap()
            .to_vec();
        assert_eq!(plain[0], 1);
        assert_eq!(u64::from_be_bytes(plain[9..17].try_into().unwrap()), 77);
        assert!(plain.ends_with(b"pong"));

        // Replays of a packet ID within the session are dropped once the session runs.
        let (uplink, _queue) = mpsc::channel(1);
        sessions.put(
            key,
            SessionEntry {
                _cancel: CancellationToken::new().drop_guard(),
                last_packet: Instant::now(),
                generation: 1,
                user,
                uplink,
                client: Arc::new(Mutex::new(client)),
                state,
            },
        );
        assert!(
            server
                .open_2022_packet(&mut sessions, client, ipsk, &packet)
                .is_none()
        );
        let next = client_2022_packet(ipsk, upsk, 77, 1, &target, b"again");
        assert!(
            server
                .open_2022_packet(&mut sessions, client, ipsk, &next)
                .is_some()
        );

        // An unknown user PSK or a wrong server key finds nobody.
        let stranger = client_2022_packet(ipsk, b"abcdefghijklmnop", 78, 0, &target, b"x");
        assert!(
            server
                .open_2022_packet(&mut sessions, client, ipsk, &stranger)
                .is_none()
        );
        let wrong_ipsk = client_2022_packet(b"6543210987654321", upsk, 79, 0, &target, b"x");
        assert!(
            server
                .open_2022_packet(&mut sessions, client, ipsk, &wrong_ipsk)
                .is_none()
        );
        // A removed user can no longer open a new session.
        table.remove(&users(&[(2, B)]));
        let fresh = client_2022_packet(ipsk, upsk, 80, 0, &target, b"x");
        assert!(
            server
                .open_2022_packet(&mut sessions, client, ipsk, &fresh)
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn udp_idle_deadline_moves_with_activity() {
        let last_active = Mutex::new(Instant::now());
        let idle = wait_for_idle(&last_active);
        tokio::pin!(idle);
        assert!(
            tokio::time::timeout(Duration::from_secs(59), &mut idle)
                .await
                .is_err()
        );
        *last_active.lock() = Instant::now();
        assert!(
            tokio::time::timeout(Duration::from_secs(59), &mut idle)
                .await
                .is_err()
        );
        idle.await;
        assert_eq!(last_active.lock().elapsed(), Duration::from_secs(60));
    }

    #[test]
    fn review_busy_listener_has_room_for_multiple_sources() {
        assert_eq!(MAX_SESSIONS, 16_384);
    }

    #[tokio::test(start_paused = true)]
    async fn review_source_cap_protects_other_ips_and_tracks_migration() {
        let table = UserTable::new("udp-source-test", UserKey::Shadowsocks { key_len: 16 });
        table.add(&users(&[(1, A)]));
        let user = table.find_scan(None, |_| true).unwrap();
        let mut sessions = Sessions::new(MAX_SESSIONS);
        let ip = IpAddr::from([192, 0, 2, 1]);
        let other = IpAddr::from([192, 0, 2, 2]);
        for i in 0..=PER_SOURCE {
            let source = if i == 0 { other } else { ip };
            assert!(sessions.make_room(source, false));
            sessions.put(
                SessionKey::ClientSession(i as u64),
                SessionEntry {
                    _cancel: CancellationToken::new().drop_guard(),
                    last_packet: Instant::now(),
                    generation: 1,
                    user: user.clone(),
                    uplink: mpsc::channel(1).0,
                    client: Arc::new(Mutex::new(SocketAddr::new(source, 1234))),
                    state: None,
                },
            );
        }
        let moving = SessionKey::ClientSession(0);
        assert!(!sessions.make_room(ip, false));
        assert!(sessions.make_room(other, false));
        assert!(
            sessions
                .touch(moving, Some(SocketAddr::new(ip, 42)))
                .is_none()
        );
        tokio::time::advance(EVICT_IDLE).await;
        sessions.touch(SessionKey::ClientSession(1), None).unwrap();
        sessions
            .touch(moving, Some(SocketAddr::new(ip, 42)))
            .unwrap();
        assert!(sessions.peek(&SessionKey::ClientSession(2)).is_none());
        assert!(sessions.peek(&SessionKey::ClientSession(1)).is_some());
        assert!(!sessions.by_ip.contains_key(&other));
        assert_eq!(sessions.by_ip[&ip].len(), PER_SOURCE);
    }

    #[tokio::test]
    async fn udp_source_port_churn_evicts_the_least_recently_used_link() {
        let tag = "ss-udp-churn";
        let infos = users(&[(1, A), (2, B)]);
        limiter::add("shadowsocks", tag, &infos, Default::default());
        let table = UserTable::new(tag, UserKey::Shadowsocks { key_len: 16 });
        table.add(&infos);
        let server = Server {
            tag: tag.into(),
            mode: Mode::Aead {
                algorithm: &AES_128_GCM,
                salt_len: 16,
            },
            table,
            resolver: Arc::new(crate::resolver::NativeResolver::new()),
            selector: selector("anytls", "{}"),
        };
        let inbound = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = inbound.local_addr().unwrap();
        let serving = tokio::spawn(server.serve_with_capacity(inbound, 4));
        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        let target = NetLocation::from_ip_addr(echo_addr.ip(), echo_addr.port());
        let mut clients = Vec::new();
        for _ in 0..24 {
            clients.push(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        }
        let round_trip = async |i: usize, password: &str| {
            let key = crate::shadowsocks::password_key(password, 16);
            let packet = client_aead_packet(&key, &target, b"ping");
            clients[i].send_to(&packet, address).await.unwrap();
            let mut buf = [0u8; 128];
            let (len, peer) =
                tokio::time::timeout(Duration::from_secs(2), echo.recv_from(&mut buf))
                    .await
                    .expect("the source should have a usable session")
                    .unwrap();
            assert_eq!(&buf[..len], b"ping");
            echo.send_to(b"pong", peer).await.unwrap();
            let len = tokio::time::timeout(Duration::from_secs(2), clients[i].recv(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                open_aead(&AES_128_GCM, 16, &key, &buf[..len])
                    .unwrap()
                    .payload,
                b"pong"
            );
            peer
        };
        let hot = round_trip(0, A).await;
        for (i, client) in clients.iter().enumerate().skip(1) {
            if i == 4 {
                // No active flow may be evicted, even if this packet is valid.
                let key = crate::shadowsocks::password_key(A, 16);
                client
                    .send_to(&client_aead_packet(&key, &target, b"early"), address)
                    .await
                    .unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(100), echo.recv_from(&mut [0; 128]))
                        .await
                        .is_err()
                );
                assert_eq!(round_trip(0, A).await, hot);
            }
            if i >= 4 {
                tokio::time::pause();
                tokio::time::advance(EVICT_IDLE + Duration::from_millis(1)).await;
                tokio::time::resume();
                assert_eq!(round_trip(0, A).await, hot);
            }
            round_trip(i, A).await;
            assert_eq!(round_trip(0, A).await, hot);
            if i == 4 {
                round_trip(1, B).await;
            }
        }
        // A live source is pinned to A. Only an evicted source can switch to B.
        round_trip(2, B).await;
        assert_eq!(round_trip(0, A).await, hot);
        serving.abort();
        limiter::delete(tag);
    }

    #[tokio::test]
    async fn udp_sessions_relay_count_payload_and_end_on_removal() {
        let tag = "ss-udp-relay";
        let infos = users(&[(1, A), (2, B)]);
        limiter::add("shadowsocks", tag, &infos, Default::default());
        let table = UserTable::new(tag, UserKey::Shadowsocks { key_len: 16 });
        table.add(&infos);

        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let echo_address = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            while let Ok((len, from)) = echo.recv_from(&mut buf).await {
                let mut reply = b"echo:".to_vec();
                reply.extend_from_slice(&buf[..len]);
                let _ = echo.send_to(&reply, from).await;
            }
        });
        let inbound = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_address = inbound.local_addr().unwrap();
        let server = Server {
            tag: tag.into(),
            mode: Mode::Aead {
                algorithm: &AES_128_GCM,
                salt_len: 16,
            },
            table: table.clone(),
            resolver: Arc::new(crate::resolver::NativeResolver::new()),
            // A node type without freedom's private block, so the loopback echo is reachable.
            selector: selector("anytls", "{}"),
        };
        let serving = tokio::spawn(server.serve(inbound));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let key = crate::shadowsocks::password_key(A, 16);
        let target = NetLocation::from_ip_addr(echo_address.ip(), echo_address.port());
        let mut buf = [0u8; 2048];
        for payload in [&b"one"[..], b"three"] {
            let packet = client_aead_packet(&key, &target, payload);
            client.send_to(&packet, server_address).await.unwrap();
            let len = tokio::time::timeout(Duration::from_secs(5), client.recv(&mut buf))
                .await
                .unwrap()
                .unwrap();
            let reply = open_aead(&AES_128_GCM, 16, &key, &buf[..len]).unwrap();
            assert_eq!(reply.target, target);
            assert_eq!(reply.payload, [b"echo:", payload].concat());
        }
        // A wrong key gets nothing back.
        let stranger = client_aead_packet(&[7; 16], &target, b"x");
        let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        other.send_to(&stranger, server_address).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), other.recv(&mut buf))
                .await
                .is_err()
        );
        // Payload only: 3 + 5 up, 8 + 10 down.
        let traffic = table.traffic(0);
        assert_eq!((traffic[0].upload, traffic[0].download), (8, 18));
        // isTCP = false: the source is not recorded as online.
        assert!(limiter::get(tag).unwrap().get_online_device().is_empty());

        // Removing the user ends its session; its packets are no longer answered.
        table.remove(&users(&[(1, A)]));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let packet = client_aead_packet(&key, &target, b"late");
        client.send_to(&packet, server_address).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), client.recv(&mut buf))
                .await
                .is_err()
        );
        serving.abort();
        limiter::delete(tag);
    }

    /// Every target goes through the node's router: its rules and, for Shadowsocks, freedom's
    /// private-address block.
    #[tokio::test]
    async fn udp_targets_go_through_the_router() {
        let tag = "ss-udp-routed";
        let infos = users(&[(1, A)]);
        limiter::add("shadowsocks", tag, &infos, Default::default());
        let table = UserTable::new(tag, UserKey::Shadowsocks { key_len: 16 });
        table.add(&infos);
        let mut echoes = Vec::new();
        for _ in 0..2 {
            let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            echoes.push(echo.local_addr().unwrap());
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while let Ok((len, from)) = echo.recv_from(&mut buf).await {
                    let _ = echo.send_to(&buf[..len], from).await;
                }
            });
        }
        let key = crate::shadowsocks::password_key(A, 16);
        // Whether a packet to `echo` is answered by a node of this type and these routes.
        async fn answered(
            table: &Arc<UserTable>,
            selector: Arc<ClientProxySelector>,
            key: &[u8],
            echo: SocketAddr,
        ) -> bool {
            let inbound = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let server_address = inbound.local_addr().unwrap();
            let server = Server {
                tag: "ss-udp-routed".into(),
                mode: Mode::Aead {
                    algorithm: &AES_128_GCM,
                    salt_len: 16,
                },
                table: table.clone(),
                resolver: Arc::new(crate::resolver::NativeResolver::new()),
                selector,
            };
            let serving = tokio::spawn(server.serve(inbound));
            let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let target = NetLocation::from_ip_addr(echo.ip(), echo.port());
            let packet = client_aead_packet(key, &target, b"ping");
            client.send_to(&packet, server_address).await.unwrap();
            let mut buf = [0u8; 2048];
            let answered = tokio::time::timeout(Duration::from_millis(500), client.recv(&mut buf))
                .await
                .is_ok();
            serving.abort();
            answered
        }
        let block_port = format!(
            r#"{{"routes":[{{"id":1,"match":["{}"],"action":"block_port"}}]}}"#,
            echoes[0].port()
        );
        assert!(answered(&table, selector("anytls", "{}"), &key, echoes[0]).await);
        // Shadowsocks inbounds: freedom blocks the loopback target.
        assert!(!answered(&table, selector("shadowsocks", "{}"), &key, echoes[0]).await);
        // A block_port route blocks its port only.
        assert!(!answered(&table, selector("anytls", &block_port), &key, echoes[0]).await);
        assert!(answered(&table, selector("anytls", &block_port), &key, echoes[1]).await);
        limiter::delete(tag);
    }
}
