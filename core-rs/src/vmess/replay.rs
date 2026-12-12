use std::io;
use std::num::NonZeroUsize;
use std::sync::OnceLock;
use std::time::Duration;
#[cfg(test)]
use std::time::SystemTime;
use tokio::time::Instant;

use lru::LruCache;
use parking_lot::Mutex;

use super::vmess_handler::{AUTH_ID_TIME_WINDOW_SECS, unix_time_secs};

const MAX_AUTH_IDS: usize = 65_536;

/// Shared by every handler on one node. Only VMess nodes allocate the cache.
#[derive(Default)]
pub(crate) struct ReplayHistory(OnceLock<Mutex<ReplayCache>>);

impl ReplayHistory {
    pub(super) fn admit(
        &self,
        identity: [u8; 16],
        auth_id: [u8; 16],
        timestamp: u64,
    ) -> io::Result<()> {
        let mut cache = self
            .0
            .get_or_init(|| Mutex::new(ReplayCache::new(MAX_AUTH_IDS)))
            .lock();
        cache.admit(
            identity,
            auth_id,
            timestamp,
            unix_time_secs(crate::clock::now()?)?,
        )
    }
}

// Standalone shoes handlers have no node table. Preserve their history across recreation.
pub(super) fn admit(identity: [u8; 16], auth_id: [u8; 16], timestamp: u64) -> io::Result<()> {
    static STANDALONE: ReplayHistory = ReplayHistory(OnceLock::new());
    STANDALONE.admit(identity, auth_id, timestamp)
}

struct ReplayCache {
    expires: LruCache<([u8; 16], [u8; 16]), Instant>,
}

impl ReplayCache {
    fn new(capacity: usize) -> Self {
        Self {
            expires: LruCache::sparse(NonZeroUsize::new(capacity).unwrap()),
        }
    }

    fn admit(
        &mut self,
        identity: [u8; 16],
        auth_id: [u8; 16],
        timestamp: u64,
        now: u64,
    ) -> io::Result<()> {
        // Wall time validates the wire timestamp only. Keep even a future-dated
        // ID through the whole inclusive window, independently of clock steps.
        // Fixed lifetimes let us expire in admission order without a full scan.
        let tick = Instant::now();
        while self.expires.peek_lru().is_some_and(|(_, end)| *end <= tick) {
            self.expires.pop_lru();
        }
        if timestamp.abs_diff(now) > AUTH_ID_TIME_WINDOW_SECS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "VMess authentication timestamp outside allowed window",
            ));
        }
        let key = (identity, auth_id);
        // contains never promotes a duplicate, so put evicts in admission order.
        if self.expires.contains(&key) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VMess replay",
            ));
        }
        self.expires.put(
            key,
            tick + Duration::from_secs(2 * AUTH_ID_TIME_WINDOW_SECS + 1),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_one_second_clock_step_keeps_serving_and_rejects_duplicates() {
        let mut cache = ReplayCache::new(16);
        cache.admit([1; 16], [2; 16], 1000, 1000).unwrap();
        cache.admit([1; 16], [3; 16], 999, 999).unwrap();
        assert_eq!(
            cache.admit([1; 16], [2; 16], 1000, 999).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            cache.admit([1; 16], [4; 16], 1120, 999).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn busy_user_cannot_exhaust_admission_for_other_users() {
        let mut cache = ReplayCache::new(MAX_AUTH_IDS);
        let mut accepted = 0;
        for i in 0..70_000u128 {
            let now = 1000 + (i * 49 / 70_000) as u64;
            if cache.admit([1; 16], i.to_be_bytes(), now, now).is_ok() {
                accepted += 1;
            }
        }
        cache.admit([2; 16], [3; 16], 1049, 1049).unwrap();
        assert_eq!(accepted, 70_000);
        assert_eq!(cache.expires.len(), MAX_AUTH_IDS);
        assert!(cache.admit([2; 16], [3; 16], 1049, 1049).is_err());
        assert!(
            cache
                .admit([1; 16], 69_999u128.to_be_bytes(), 1048, 1049)
                .is_err()
        );
    }

    #[test]
    fn full_cache_evicts_oldest_admission_even_after_a_duplicate() {
        let mut cache = ReplayCache::new(2);
        cache.admit([1; 16], [2; 16], 1120, 1000).unwrap();
        cache.admit([3; 16], [2; 16], 1000, 1000).unwrap();
        assert!(cache.admit([1; 16], [2; 16], 1120, 1000).is_err());
        cache.admit([4; 16], [2; 16], 1000, 1000).unwrap();
        assert_eq!(cache.expires.len(), 2);
        assert!(!cache.expires.contains(&([1; 16], [2; 16])));
        assert!(cache.admit([3; 16], [2; 16], 1000, 1000).is_err());
        assert!(cache.admit([4; 16], [2; 16], 1000, 1000).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn future_id_remains_protected_through_inclusive_expiry() {
        let mut cache = ReplayCache::new(2);
        assert!(cache.admit([1; 16], [2; 16], 1120, 1000).is_ok());
        for now in [1120, 1239, 1240] {
            assert!(cache.admit([1; 16], [2; 16], 1120, now).is_err());
        }
        assert!(cache.admit([1; 16], [2; 16], 1120, 1241).is_err());
        assert_eq!(cache.expires.len(), 1);
        tokio::time::advance(Duration::from_secs(240)).await;
        assert_eq!(
            cache
                .admit([1; 16], [2; 16], 1120, 1240)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(
            cache
                .admit([1; 16], [2; 16], 1120, 1241)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(cache.expires.is_empty());
        assert!(cache.admit([1; 16], [3; 16], 1241, 1241).is_ok());
    }

    #[test]
    fn timestamp_edges_capacity_and_identities() {
        let mut cache = ReplayCache::new(2);
        for timestamp in [879, 1121] {
            assert!(cache.admit([1; 16], [2; 16], timestamp, 1000).is_err());
        }
        assert!(cache.expires.is_empty());
        assert!(cache.admit([1; 16], [2; 16], 880, 1000).is_ok());
        assert!(cache.admit([3; 16], [2; 16], 1120, 1000).is_ok());
        // At capacity, both entries are still protected, including the expiry boundary.
        assert!(cache.admit([3; 16], [2; 16], 1120, 1000).is_err());
        assert!(cache.admit([1; 16], [2; 16], 880, 1000).is_err());
        assert!(cache.admit([4; 16], [2; 16], 1001, 1001).is_ok());
        assert!(cache.admit([3; 16], [2; 16], 1120, 1001).is_err());
    }

    #[test]
    fn process_cache_admits_a_concurrent_identity_only_once() {
        let identity = rand::random();
        let auth_id = rand::random();
        let timestamp = unix_time_secs(SystemTime::now()).unwrap();
        let admitted = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| admit(identity, auth_id, timestamp).is_ok()))
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .filter(|admitted| *admitted)
                .count()
        });
        assert_eq!(admitted, 1);
        assert!(admit(identity, auth_id, timestamp).is_err());
    }
}
