//! Hot-swappable users of one node, their traffic counters and their admission to the limiter.
//!
//! Protocol handlers hold an `Arc<UserTable>` and look every new connection up in it, so
//! adding or removing a user never touches a listener or another user's connections.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering};

use aws_lc_rs::digest::{SHA224, SHA256, digest};
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use super::limiter;
use super::panel::UserInfo;
use super::rate::DynamicBucket;

/// How a node's protocol identifies a user on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserKey {
    /// VLESS: the 16 bytes of the UUID.
    Uuid,
    /// AnyTLS: SHA-256 of the password, which is the UUID string.
    Sha256,
    /// Trojan: hex SHA-224 of the password, which is the UUID string (56 ASCII bytes).
    TrojanSha224,
    /// VMess AEAD: the auth ID is tried with every user's key (`buildVmessUser`, id = UUID).
    Vmess,
    /// Shadowsocks AEAD (`buildSSUser` without `server_key`): the password is the UUID string,
    /// the key `EVP_BytesToKey(password, key_len)`; a request is tried with every user's key.
    Shadowsocks { key_len: usize },
    /// Shadowsocks 2022 multi-user: the user PSK is the first `key_len` bytes of the UUID
    /// string (`base64(uuid[:keyLength])` in `buildSSUser`), found by the first 16 bytes of
    /// its BLAKE3 hash, which the client sends in its identity header.
    Shadowsocks2022 { key_len: usize },
}

/// VMess keys of one user.
pub struct VmessSecret {
    /// `cmdKey`: MD5 of the id and the VMess magic.
    pub cmd_key: [u8; 16],
    /// Decrypts the user's AEAD auth IDs.
    pub auth: aws_lc_rs::cipher::DecryptingKey,
}

/// What a protocol needs from a user besides its identity.
enum Secret {
    None,
    Vmess(Box<VmessSecret>),
    /// Shadowsocks: the AEAD master key or the 2022 user PSK.
    Key(Box<[u8]>),
}

pub struct UserHandle {
    uid: AtomicI64,
    /// `format.UserTag(tag, uuid)`: the limiter key and xray's user email.
    email: String,
    tag: Arc<str>,
    up: AtomicI64,
    down: AtomicI64,
    /// Number of times the counters were reported and reset: a connection's refund only
    /// covers upload counted since the last report (see [`Conn::sub_up`]).
    reports: AtomicU64,
    /// Held while `up` changes together with the report count: counting upload, refunding
    /// it and reporting it. Without it a report between adding to `up` and reading `reports`
    /// would make reported bytes refundable, and the refund would come out of the user's
    /// other connections' unreported upload.
    upload: Mutex<()>,
    /// Cancelled when the user is removed: closes the user's connections.
    cancel: CancellationToken,
    secret: Secret,
}

impl std::fmt::Debug for UserHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserHandle")
            .field("email", &self.email)
            .finish()
    }
}

impl UserHandle {
    pub fn email(&self) -> &str {
        &self.email
    }

    pub fn cancelled(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn vmess_secret(&self) -> Option<&VmessSecret> {
        match &self.secret {
            Secret::Vmess(secret) => Some(secret),
            _ => None,
        }
    }

    /// The Shadowsocks AEAD master key or 2022 user PSK (empty for other protocols).
    pub fn key(&self) -> &[u8] {
        match &self.secret {
            Secret::Key(key) => key,
            _ => &[],
        }
    }

    /// The panel's UUID string: the Hysteria2 auth and the TUIC password.
    pub fn uuid(&self) -> &str {
        // user_tag builds "tag|uuid". Either part may itself contain '|'.
        &self.email[self.tag.len() + 1..]
    }

    /// The dispatcher's `getLink` checks: the node's limiter must exist and accept the source.
    /// Called once per proxied connection, after authentication and before dialling.
    pub fn admit(self: &Arc<Self>, source: Option<SocketAddr>) -> std::io::Result<Arc<Conn>> {
        self.admit_link(source, true)
    }

    /// `getLink` for a link whose inbound source is UDP (a Shadowsocks UDP session): the
    /// limiter's `isTCP` is false, so only the speed limit applies (no device limit, and the
    /// IP is not recorded as online), as in the original.
    pub fn admit_udp(self: &Arc<Self>, source: Option<SocketAddr>) -> std::io::Result<Arc<Conn>> {
        self.admit_link(source, false)
    }

    fn admit_link(
        self: &Arc<Self>,
        source: Option<SocketAddr>,
        tcp_source: bool,
    ) -> std::io::Result<Arc<Conn>> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("user {} was removed", self.email),
            ));
        }
        let Some(limiter) = limiter::get(&self.tag) else {
            return Err(std::io::Error::other(format!(
                "get limiter {} error: not found",
                self.tag
            )));
        };
        let ip = match source {
            Some(address) => address.ip().to_canonical().to_string(),
            None => String::new(),
        };
        let Ok(bucket) = limiter.check_limit(&self.email, &ip, tcp_source) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("Limited {} by conn or ip", self.email),
            ));
        };
        if super::access_log::enabled() {
            // xray's AccessMessage From/Email of the link, logged when it is routed.
            let from = source.map_or_else(String::new, |address| {
                let address = SocketAddr::new(address.ip().to_canonical(), address.port());
                if tcp_source {
                    address.to_string()
                } else {
                    format!("udp:{address}")
                }
            });
            crate::client_proxy_selector::set_access(crate::client_proxy_selector::AccessInfo {
                from,
                email: Arc::from(self.email.as_str()),
            });
        }
        Ok(Arc::new(Conn {
            user: self.clone(),
            bucket,
            last_active_ms: AtomicU64::new(super::meter::now_ms()),
            phase: AtomicU8::new(0),
            phase_changed: tokio::sync::Notify::new(),
            up_report: AtomicU64::new(self.reports.load(Ordering::Relaxed)),
            up_unreported: AtomicU64::new(0),
        }))
    }
}

/// One admitted proxied connection of a user.
pub struct Conn {
    pub(super) user: Arc<UserHandle>,
    pub(super) bucket: Option<Arc<DynamicBucket>>,
    pub(super) last_active_ms: AtomicU64,
    pub(super) phase: AtomicU8,
    pub(super) phase_changed: tokio::sync::Notify,
    /// The user's report count when `up_unreported` was last reset.
    pub(super) up_report: AtomicU64,
    /// Upload of this connection counted since the user's last report.
    pub(super) up_unreported: AtomicU64,
}

impl Conn {
    /// The connection's upload counted since the user's last report (zero after a report).
    /// Called with the user's `upload` lock held.
    fn unreported_up(&self) -> &AtomicU64 {
        let reports = self.user.reports.load(Ordering::Relaxed);
        if self.up_report.swap(reports, Ordering::Relaxed) != reports {
            self.up_unreported.store(0, Ordering::Relaxed);
        }
        &self.up_unreported
    }

    pub(super) fn add_up(&self, bytes: usize) {
        let _upload = self.user.upload.lock();
        self.user.up.fetch_add(bytes as i64, Ordering::Relaxed);
        self.unreported_up()
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// Takes back upload of this connection that the relay could not deliver, but only what
    /// has not been reported yet: reported bytes are billed, and subtracting them from the
    /// next report would under-bill the user's other connections. The refund is at most
    /// this connection's part of the user's current `up`.
    pub(super) fn sub_up(&self, bytes: u64) {
        let _upload = self.user.upload.lock();
        let unreported = self.unreported_up();
        let refund = bytes.min(unreported.load(Ordering::Relaxed));
        if refund == 0 {
            return;
        }
        unreported.fetch_sub(refund, Ordering::Relaxed);
        let refund = i64::try_from(refund).unwrap_or(i64::MAX);
        self.user.up.fetch_sub(refund, Ordering::Relaxed);
    }

    pub(super) fn add_down(&self, bytes: usize) {
        self.user.down.fetch_add(bytes as i64, Ordering::Relaxed);
    }

    pub fn user(&self) -> &Arc<UserHandle> {
        &self.user
    }
}

/// `panel.UserTraffic`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserTraffic {
    pub uid: i64,
    pub upload: i64,
    pub download: i64,
}

#[derive(Default)]
struct Index {
    by_uuid_text: HashMap<String, Arc<UserHandle>>,
    by_uuid: HashMap<[u8; 16], Arc<UserHandle>>,
    by_sha256: HashMap<[u8; 32], Arc<UserHandle>>,
    /// Number of users per 8-byte hash prefix, for AnyTLS's early mismatch.
    sha256_prefixes: HashMap<[u8; 8], u32>,
    by_trojan: HashMap<[u8; 56], Arc<UserHandle>>,
    /// Shadowsocks 2022: BLAKE3(user PSK)[..16].
    by_psk_hash: HashMap<[u8; 16], Arc<UserHandle>>,
}

/// How many source addresses remember the user they last authenticated as. Protocols that
/// find a user by trying every user's key (VMess, Shadowsocks AEAD) try that user first,
/// as xray's Shadowsocks validator does with its per-source cache.
const RECENT_SOURCES: usize = 4096;

pub struct UserTable {
    tag: Arc<str>,
    key: UserKey,
    index: RwLock<Index>,
    recent: Mutex<HashMap<IpAddr, Arc<UserHandle>>>,
    pub(crate) vmess_replay: Arc<crate::vmess::ReplayHistory>,
}

impl std::fmt::Debug for UserTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserTable")
            .field("tag", &self.tag)
            .field("users", &self.index.read().by_uuid_text.len())
            .finish()
    }
}

fn sha256(text: &str) -> [u8; 32] {
    let mut hash = [0u8; 32];
    hash.copy_from_slice(digest(&SHA256, text.as_bytes()).as_ref());
    hash
}

/// Trojan's password hash as it is sent: lowercase hex of SHA-224.
pub fn trojan_hash(password: &str) -> [u8; 56] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = [0u8; 56];
    for (i, byte) in digest(&SHA224, password.as_bytes())
        .as_ref()
        .iter()
        .enumerate()
    {
        hex[2 * i] = HEX[(byte >> 4) as usize];
        hex[2 * i + 1] = HEX[(byte & 15) as usize];
    }
    hex
}

/// `DeriveUserPSKHash`: the first 16 bytes of BLAKE3 of a Shadowsocks 2022 user PSK.
pub fn psk_hash(psk: &[u8]) -> [u8; 16] {
    blake3::hash(psk).as_bytes()[..16].try_into().unwrap()
}

// Panel updates replace the whole UserTable. Keep recent VMess histories alive
// across that gap, without retaining users, listeners or non-VMess node tags.
fn node_history(tag: &str, key: UserKey) -> Arc<crate::vmess::ReplayHistory> {
    use lru::LruCache;
    use std::num::NonZeroUsize;
    use std::sync::LazyLock;
    type Histories = LruCache<String, Arc<crate::vmess::ReplayHistory>>;
    static RECENT: LazyLock<Mutex<Histories>> =
        LazyLock::new(|| Mutex::new(LruCache::sparse(NonZeroUsize::new(128).unwrap())));
    if key != UserKey::Vmess {
        return Arc::default();
    }
    let mut histories = RECENT.lock();
    histories
        .get_or_insert(tag.to_owned(), Arc::default)
        .clone()
}

impl UserTable {
    pub fn new(tag: &str, key: UserKey) -> Arc<Self> {
        Arc::new(Self {
            tag: Arc::from(tag),
            key,
            index: RwLock::new(Index::default()),
            recent: Mutex::new(HashMap::new()),
            vmess_replay: node_history(tag, key),
        })
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// The protocol secret of a new user, `None` when the UUID cannot be one (the original
    /// fails to add such a user).
    fn secret(&self, uuid: &str) -> Option<Secret> {
        Some(match self.key {
            UserKey::Uuid | UserKey::Sha256 | UserKey::TrojanSha224 => Secret::None,
            UserKey::Vmess => {
                // xray accepts any UUID version (and short texts) for VMess ids.
                let id = crate::uuid_util::parse_uuid_xray(uuid).ok()?;
                let (cmd_key, auth) = crate::vmess::vmess_user_keys(&id);
                Secret::Vmess(Box::new(VmessSecret { cmd_key, auth }))
            }
            UserKey::Shadowsocks { key_len } => {
                Secret::Key(crate::shadowsocks::password_key(uuid, key_len))
            }
            UserKey::Shadowsocks2022 { key_len } => {
                Secret::Key(uuid.as_bytes().get(..key_len)?.into())
            }
        })
    }

    pub fn len(&self) -> usize {
        self.index.read().by_uuid_text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `V2Core.AddUsers`. A user that is already present keeps its connections and counters
    /// and takes the new panel id. Returns how many users are now known from `users`.
    pub fn add(&self, users: &[UserInfo]) -> usize {
        let mut index = self.index.write();
        let mut added = 0;
        for user in users {
            if let Some(existing) = index.by_uuid_text.get(&user.uuid) {
                existing.uid.store(user.id, Ordering::Relaxed);
                added += 1;
                continue;
            }
            let Some(secret) = self.secret(&user.uuid) else {
                log::warn!("{}: user {} has an invalid uuid", self.tag, user.id);
                continue;
            };
            let handle = Arc::new(UserHandle {
                uid: AtomicI64::new(user.id),
                email: limiter::user_tag(&self.tag, &user.uuid),
                tag: self.tag.clone(),
                up: AtomicI64::new(0),
                down: AtomicI64::new(0),
                reports: AtomicU64::new(0),
                upload: Mutex::new(()),
                cancel: CancellationToken::new(),
                secret,
            });
            match self.key {
                UserKey::Vmess | UserKey::Shadowsocks { .. } => {}
                UserKey::TrojanSha224 => {
                    index
                        .by_trojan
                        .insert(trojan_hash(&user.uuid), handle.clone());
                }
                UserKey::Shadowsocks2022 { .. } => {
                    index
                        .by_psk_hash
                        .insert(psk_hash(handle.key()), handle.clone());
                }
                UserKey::Uuid => {
                    // VLESS and TUIC ids: any UUID version, as xray's `uuid.ParseString`.
                    let Ok(id) = crate::uuid_util::parse_uuid_xray(&user.uuid) else {
                        log::warn!("{}: user {} has an invalid uuid", self.tag, user.id);
                        continue;
                    };
                    index.by_uuid.insert(id, handle.clone());
                }
                UserKey::Sha256 => {
                    let hash = sha256(&user.uuid);
                    let prefix: [u8; 8] = hash[..8].try_into().unwrap();
                    if index.by_sha256.insert(hash, handle.clone()).is_none() {
                        *index.sha256_prefixes.entry(prefix).or_insert(0) += 1;
                    }
                }
            }
            index.by_uuid_text.insert(user.uuid.clone(), handle);
            added += 1;
        }
        added
    }

    /// `V2Core.DelUsers`: the user can no longer authenticate, its counters are dropped and
    /// its connections are closed.
    pub fn remove(&self, users: &[UserInfo]) {
        let mut removed = Vec::new();
        {
            let mut index = self.index.write();
            for user in users {
                let Some(handle) = index.by_uuid_text.remove(&user.uuid) else {
                    continue;
                };
                match self.key {
                    UserKey::Vmess | UserKey::Shadowsocks { .. } => {}
                    UserKey::TrojanSha224 => {
                        let hash = trojan_hash(&user.uuid);
                        if index
                            .by_trojan
                            .get(&hash)
                            .is_some_and(|h| Arc::ptr_eq(h, &handle))
                        {
                            index.by_trojan.remove(&hash);
                        }
                    }
                    UserKey::Shadowsocks2022 { .. } => {
                        let hash = psk_hash(handle.key());
                        if index
                            .by_psk_hash
                            .get(&hash)
                            .is_some_and(|h| Arc::ptr_eq(h, &handle))
                        {
                            index.by_psk_hash.remove(&hash);
                        }
                    }
                    UserKey::Uuid => {
                        if let Ok(id) = crate::uuid_util::parse_uuid_xray(&user.uuid) {
                            index.by_uuid.remove(&id);
                        }
                    }
                    UserKey::Sha256 => {
                        let hash = sha256(&user.uuid);
                        if index.by_sha256.remove(&hash).is_some() {
                            let prefix: [u8; 8] = hash[..8].try_into().unwrap();
                            if let Some(count) = index.sha256_prefixes.get_mut(&prefix) {
                                *count -= 1;
                                if *count == 0 {
                                    index.sha256_prefixes.remove(&prefix);
                                }
                            }
                        }
                    }
                }
                removed.push(handle);
            }
        }
        for handle in removed {
            handle.cancel.cancel();
        }
    }

    /// Closes every connection of every user: the node is going away.
    pub fn close(&self) {
        let handles: Vec<_> = {
            let mut index = self.index.write();
            index.by_uuid.clear();
            index.by_sha256.clear();
            index.sha256_prefixes.clear();
            index.by_trojan.clear();
            index.by_psk_hash.clear();
            self.recent.lock().clear();
            index
                .by_uuid_text
                .drain()
                .map(|(_, handle)| handle)
                .collect()
        };
        for handle in handles {
            handle.cancel.cancel();
        }
    }

    pub fn find_uuid(&self, id: &[u8]) -> Option<Arc<UserHandle>> {
        let id: &[u8; 16] = id.try_into().ok()?;
        self.index.read().by_uuid.get(id).cloned()
    }

    /// By the panel's UUID string, as Hysteria2 sends it.
    pub fn find_text(&self, uuid: &str) -> Option<Arc<UserHandle>> {
        self.index.read().by_uuid_text.get(uuid).cloned()
    }

    pub fn has_sha256_prefix(&self, prefix: &[u8]) -> bool {
        let Ok(prefix) = <&[u8; 8]>::try_from(prefix) else {
            return false;
        };
        self.index.read().sha256_prefixes.contains_key(prefix)
    }

    pub fn find_sha256(&self, hash: &[u8]) -> Option<Arc<UserHandle>> {
        let hash: &[u8; 32] = hash.try_into().ok()?;
        self.index.read().by_sha256.get(hash).cloned()
    }

    /// Trojan: the user whose password hashes to these 56 hex bytes.
    pub fn find_trojan(&self, hash: &[u8]) -> Option<Arc<UserHandle>> {
        let hash: &[u8; 56] = hash.try_into().ok()?;
        self.index.read().by_trojan.get(hash).cloned()
    }

    /// Shadowsocks 2022: the user whose PSK hash the identity header carried.
    pub fn find_psk_hash(&self, hash: &[u8; 16]) -> Option<Arc<UserHandle>> {
        self.index.read().by_psk_hash.get(hash).cloned()
    }

    /// The first user for which `matches` holds, trying the user this source last
    /// authenticated as first and then every user (xray's validators scan all users too).
    pub fn find_scan(
        &self,
        source: Option<IpAddr>,
        mut matches: impl FnMut(&UserHandle) -> bool,
    ) -> Option<Arc<UserHandle>> {
        let source = source.map(|ip| ip.to_canonical());
        if let Some(ip) = source {
            let cached = self.recent.lock().get(&ip).cloned();
            if let Some(user) = cached
                && !user.cancel.is_cancelled()
                && matches(&user)
            {
                return Some(user);
            }
        }
        let found = {
            let index = self.index.read();
            index
                .by_uuid_text
                .values()
                .find(|user| matches(user))
                .cloned()
        }?;
        if let Some(ip) = source {
            let mut recent = self.recent.lock();
            if recent.len() >= RECENT_SOURCES {
                recent.clear();
            }
            recent.insert(ip, found.clone());
        }
        Some(found)
    }

    /// `V2Core.GetUserTrafficSlice`: users whose `up + down` exceeds `min` kB are reported
    /// and reset; the rest keep accumulating.
    pub fn traffic(&self, min: i64) -> Vec<UserTraffic> {
        let index = self.index.read();
        let mut result = Vec::new();
        for handle in index.by_uuid_text.values() {
            let up = handle.up.load(Ordering::Relaxed);
            let down = handle.down.load(Ordering::Relaxed);
            if up + down > min.saturating_mul(1000) {
                // Bytes counted since the load above are part of this report, not lost.
                let upload = {
                    // Together with the report count, so no refund takes back reported bytes.
                    let _upload = handle.upload.lock();
                    handle.reports.fetch_add(1, Ordering::Relaxed);
                    handle.up.swap(0, Ordering::Relaxed)
                };
                let download = handle.down.swap(0, Ordering::Relaxed);
                let uid = handle.uid.load(Ordering::Relaxed);
                if uid == 0 {
                    continue;
                }
                result.push(UserTraffic {
                    uid,
                    upload,
                    download,
                });
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: i64, uuid: &str) -> UserInfo {
        UserInfo {
            id,
            uuid: uuid.to_string(),
            speed_limit: 0,
            device_limit: 0,
        }
    }

    const A: &str = "b0e80a62-8a51-47f0-91f1-f0f7faf8d9d4";
    const B: &str = "c1e80a62-8a51-47f0-91f1-f0f7faf8d9d5";

    #[test]
    fn vless_users_are_found_by_uuid_bytes_until_removed() {
        let table = UserTable::new("t", UserKey::Uuid);
        // xray `uuid.ParseString`: 32 characters that are not hex is no id (a short text is).
        assert_eq!(
            table.add(&[
                user(1, A),
                user(2, B),
                user(3, "not-a-uuid-not-a-uuid-not-a-uuid")
            ]),
            2
        );
        let id = crate::uuid_util::parse_uuid(A).unwrap();
        let handle = table.find_uuid(&id).unwrap();
        assert_eq!(handle.email(), format!("t|{A}"));
        table.remove(&[user(1, A)]);
        assert!(table.find_uuid(&id).is_none());
        assert!(handle.cancelled().is_cancelled());
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn anytls_users_are_found_by_password_hash_and_prefix() {
        let table = UserTable::new("t", UserKey::Sha256);
        table.add(&[user(1, A), user(2, B)]);
        let hash = sha256(A);
        assert!(table.has_sha256_prefix(&hash[..8]));
        assert!(table.find_sha256(&hash).is_some());
        table.remove(&[user(1, A)]);
        assert!(!table.has_sha256_prefix(&hash[..8]));
        assert!(table.find_sha256(&hash).is_none());
        assert!(table.find_sha256(&sha256(B)).is_some());
    }

    #[test]
    fn traffic_reports_and_resets_above_the_threshold_only() {
        let table = UserTable::new("t", UserKey::Uuid);
        table.add(&[user(1, A), user(2, B)]);
        let a = table
            .find_uuid(&crate::uuid_util::parse_uuid(A).unwrap())
            .unwrap();
        let b = table
            .find_uuid(&crate::uuid_util::parse_uuid(B).unwrap())
            .unwrap();
        a.up.store(600, Ordering::Relaxed);
        a.down.store(401, Ordering::Relaxed);
        b.up.store(1000, Ordering::Relaxed);
        // min is in kB: exactly 1000 bytes is not above 1 kB.
        assert_eq!(
            table.traffic(1),
            vec![UserTraffic {
                uid: 1,
                upload: 600,
                download: 401
            }]
        );
        assert!(table.traffic(1).is_empty());
        assert_eq!(table.traffic(0).len(), 1);
        assert!(table.traffic(0).is_empty());
    }

    fn conn(user: &Arc<UserHandle>) -> Conn {
        Conn {
            user: user.clone(),
            bucket: None,
            last_active_ms: AtomicU64::new(0),
            phase: AtomicU8::new(0),
            phase_changed: tokio::sync::Notify::new(),
            up_report: AtomicU64::new(user.reports.load(Ordering::Relaxed)),
            up_unreported: AtomicU64::new(0),
        }
    }

    /// A report in the middle of a relay: upload already reported is billed and is not taken
    /// off the next report (that would under-bill the user's other connections).
    #[test]
    fn a_refund_covers_only_upload_not_yet_reported() {
        let table = UserTable::new("t", UserKey::Uuid);
        table.add(&[user(1, A)]);
        let handle = table
            .find_uuid(&crate::uuid_util::parse_uuid(A).unwrap())
            .unwrap();
        let (lingering, other) = (conn(&handle), conn(&handle));
        lingering.add_up(100);
        assert_eq!(table.traffic(0)[0].upload, 100);
        lingering.add_up(50);
        other.add_up(30);
        lingering.sub_up(120);
        assert_eq!(table.traffic(0)[0].upload, 30);
        // Nothing of it is unreported any more.
        other.add_up(10);
        lingering.sub_up(10);
        assert_eq!(table.traffic(0)[0].upload, 10);
    }

    /// Reports racing with counting and refunding: no report is ever below what the user's
    /// other connection sent in it (a refund only takes back the refunding connection's own
    /// unreported upload), and over all reports nothing is lost or billed twice.
    #[test]
    fn refunds_racing_with_reports_never_take_other_connections_upload() {
        use std::sync::atomic::AtomicBool;
        const OTHER: usize = 1000;
        let table = UserTable::new("t", UserKey::Uuid);
        table.add(&[user(1, A)]);
        let handle = table
            .find_uuid(&crate::uuid_util::parse_uuid(A).unwrap())
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let lingering: Vec<_> = (0..4)
            .map(|_| {
                let conn = conn(&handle);
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut added = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        for size in [700usize, 1300, 2900] {
                            conn.add_up(size);
                            conn.sub_up(size as u64);
                            added += size as u64;
                        }
                    }
                    added
                })
            })
            .collect();
        let other = conn(&handle);
        let (mut billed, mut sent, mut reports) = (0i64, 0i64, 0u32);
        let started = std::time::Instant::now();
        while started.elapsed() < std::time::Duration::from_millis(1500) {
            other.add_up(OTHER);
            sent += OTHER as i64;
            let report = table.traffic(0);
            let upload = report.first().map_or(0, |traffic| traffic.upload);
            assert!(
                upload >= OTHER as i64,
                "report {reports} billed {upload} B, below the other connection's {OTHER} B"
            );
            billed += upload;
            reports += 1;
        }
        stop.store(true, Ordering::Relaxed);
        let added: u64 = lingering.into_iter().map(|t| t.join().unwrap()).sum();
        billed += table
            .traffic(-1)
            .first()
            .map_or(0, |traffic| traffic.upload);
        assert!(
            billed >= sent,
            "billed {billed} B, the other connection sent {sent} B"
        );
        assert!(billed <= sent + added as i64);
    }

    #[test]
    fn re_adding_a_user_keeps_its_handle_and_updates_the_id() {
        let table = UserTable::new("t", UserKey::Uuid);
        table.add(&[user(1, A)]);
        let id = crate::uuid_util::parse_uuid(A).unwrap();
        let before = table.find_uuid(&id).unwrap();
        before.up.store(5000, Ordering::Relaxed);
        assert_eq!(table.add(&[user(9, A)]), 1);
        assert!(Arc::ptr_eq(&before, &table.find_uuid(&id).unwrap()));
        assert_eq!(table.traffic(0)[0].uid, 9);
    }
}
