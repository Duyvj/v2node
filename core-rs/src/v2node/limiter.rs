//! Port of v2node's `limiter/limiter.go`, quirks included.
//!
//! One limiter per node tag, kept in a process-wide registry as the original keeps them in a
//! package variable. Users are keyed by `tag|uuid` (`format.UserTag`).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use parking_lot::{Mutex, RwLock};

use super::panel::UserInfo;
use super::rate::DynamicBucket;

static LIMITERS: LazyLock<RwLock<HashMap<String, Arc<Limiter>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// `format.UserTag`.
pub fn user_tag(tag: &str, uuid: &str) -> String {
    format!("{tag}|{uuid}")
}

/// `limiter.Init`.
pub fn init() {
    LIMITERS.write().clear();
}

/// `limiter.AddLimiter`.
pub fn add(nodetype: &str, tag: &str, users: &[UserInfo], alive: HashMap<i64, i64>) {
    let limiter = Arc::new(Limiter::new(nodetype, tag, users, alive));
    LIMITERS.write().insert(tag.to_string(), limiter);
}

/// `limiter.GetLimiter`.
pub fn get(tag: &str) -> Option<Arc<Limiter>> {
    LIMITERS.read().get(tag).cloned()
}

/// `limiter.DeleteLimiter`.
pub fn delete(tag: &str) {
    LIMITERS.write().remove(tag);
}

#[derive(Debug, Clone, Default)]
struct UserLimitInfo {
    uid: i64,
    speed_limit: i64,
    device_limit: i64,
    dynamic_speed_limit: i64,
    expire_time: i64,
}

#[derive(Default)]
struct State {
    /// Key: tag|uuid, value: {ip: uid}.
    user_online_ip: HashMap<String, HashMap<String, i64>>,
    /// Key: ip, value: uid. The devices of the last report.
    old_user_online: HashMap<String, i64>,
    uuid_to_uid: HashMap<String, i64>,
    user_limit_info: HashMap<String, UserLimitInfo>,
    speed_limiter: HashMap<String, Arc<DynamicBucket>>,
    /// Key: uid, value: devices online across all nodes, as the panel last reported.
    alive_list: HashMap<i64, i64>,
}

pub struct Limiter {
    nodetype: String,
    /// Node speed limit in Mbps. The original never sets it.
    speed_limit: i64,
    state: Mutex<State>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineUser {
    pub uid: i64,
    pub ip: String,
}

/// `determineSpeedLimit`: the minimum non-zero rate.
fn determine_speed_limit(limit1: i64, limit2: i64) -> i64 {
    if limit1 == 0 || limit2 == 0 {
        limit1.max(limit2)
    } else {
        limit1.min(limit2)
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Limiter {
    fn new(nodetype: &str, tag: &str, users: &[UserInfo], alive: HashMap<i64, i64>) -> Self {
        let mut state = State {
            alive_list: alive,
            ..State::default()
        };
        for user in users {
            state.uuid_to_uid.insert(user.uuid.clone(), user.id);
            state.user_limit_info.insert(
                user_tag(tag, &user.uuid),
                UserLimitInfo {
                    uid: user.id,
                    speed_limit: user.speed_limit,
                    device_limit: user.device_limit,
                    ..UserLimitInfo::default()
                },
            );
        }
        Self {
            nodetype: nodetype.to_string(),
            speed_limit: 0,
            state: Mutex::new(state),
        }
    }

    /// `l.AliveList = alive`.
    pub fn set_alive(&self, alive: HashMap<i64, i64>) {
        self.state.lock().alive_list = alive;
    }

    /// `Limiter.UpdateUser`.
    pub fn update_user(
        &self,
        tag: &str,
        added: &[UserInfo],
        deleted: &[UserInfo],
        modified: &[UserInfo],
    ) {
        let mut state = self.state.lock();
        for user in deleted {
            let key = user_tag(tag, &user.uuid);
            state.user_limit_info.remove(&key);
            state.user_online_ip.remove(&key);
            state.speed_limiter.remove(&key);
            state.uuid_to_uid.remove(&user.uuid);
            state.alive_list.remove(&user.id);
        }
        for user in modified {
            let key = user_tag(tag, &user.uuid);
            if let Some(info) = state.user_limit_info.get_mut(&key) {
                info.speed_limit = user.speed_limit;
                info.device_limit = user.device_limit;
            }
            let limit = determine_speed_limit(self.speed_limit, user.speed_limit) * 1_000_000 / 8;
            if limit > 0 {
                match state.speed_limiter.get(&key) {
                    Some(bucket) => bucket.update(limit),
                    None => {
                        state
                            .speed_limiter
                            .insert(key, Arc::new(DynamicBucket::new(limit)));
                    }
                }
            } else {
                // Connections already holding the bucket keep it, as in the original.
                state.speed_limiter.remove(&key);
            }
        }
        for user in added {
            state.user_limit_info.insert(
                user_tag(tag, &user.uuid),
                UserLimitInfo {
                    uid: user.id,
                    speed_limit: user.speed_limit,
                    device_limit: user.device_limit,
                    ..UserLimitInfo::default()
                },
            );
            state.uuid_to_uid.insert(user.uuid.clone(), user.id);
        }
    }

    /// `Limiter.CheckLimit`: `Err(())` is the original's `Reject`.
    ///
    /// Only an IP that is new since the last report can be rejected, and only against the
    /// panel's alive count: the count of IPs seen locally is never compared with the limit.
    #[allow(clippy::result_unit_err)]
    pub fn check_limit(
        &self,
        taguuid: &str,
        ip: &str,
        no_udp_source: bool,
    ) -> Result<Option<Arc<DynamicBucket>>, ()> {
        let ip = ip.strip_prefix("::ffff:").unwrap_or(ip);
        let node_limit = self.speed_limit;
        let mut user_limit = 0;
        let mut guard = self.state.lock();
        let state = &mut *guard;

        let Some(info) = state.user_limit_info.get_mut(taguuid) else {
            return Err(());
        };
        let device_limit = info.device_limit;
        let uid = info.uid;
        if info.expire_time < unix_now() && info.expire_time != 0 {
            if info.speed_limit != 0 {
                user_limit = info.speed_limit;
                info.dynamic_speed_limit = 0;
                info.expire_time = 0;
            } else {
                state.user_limit_info.remove(taguuid);
            }
        } else {
            user_limit = determine_speed_limit(info.speed_limit, info.dynamic_speed_limit);
        }

        if no_udp_source || self.nodetype == "hysteria2" || self.nodetype == "tuic" {
            let alive_ip = state.alive_list.get(&uid).copied().unwrap_or(0);
            match state.user_online_ip.get_mut(taguuid) {
                // Some device of this user is already online.
                Some(ips) => {
                    if !ips.contains_key(ip) {
                        ips.insert(ip.to_string(), uid);
                        match state.old_user_online.get(ip) {
                            Some(&old_uid) => {
                                if old_uid == uid {
                                    state.old_user_online.remove(ip);
                                }
                            }
                            None => {
                                if device_limit > 0 && device_limit <= alive_ip {
                                    ips.remove(ip);
                                    return Err(());
                                }
                            }
                        }
                    }
                }
                None => {
                    state
                        .user_online_ip
                        .insert(taguuid.to_string(), HashMap::from([(ip.to_string(), uid)]));
                    match state.old_user_online.get(ip) {
                        Some(&old_uid) => {
                            if old_uid == uid {
                                state.old_user_online.remove(ip);
                            }
                        }
                        None => {
                            if device_limit > 0 && device_limit <= alive_ip {
                                state.user_online_ip.remove(taguuid);
                                return Err(());
                            }
                        }
                    }
                }
            }
        }

        let limit = determine_speed_limit(node_limit, user_limit) * 1_000_000 / 8;
        if limit > 0 {
            let bucket = state
                .speed_limiter
                .entry(taguuid.to_string())
                .or_insert_with(|| Arc::new(DynamicBucket::new(limit)));
            Ok(Some(bucket.clone()))
        } else {
            Ok(None)
        }
    }

    /// `Limiter.GetOnlineDevice`: reports and resets the online devices.
    pub fn get_online_device(&self) -> Vec<OnlineUser> {
        let mut state = self.state.lock();
        let online = std::mem::take(&mut state.user_online_ip);
        state.old_user_online = HashMap::new();
        let mut result = Vec::new();
        for ips in online.into_values() {
            for (ip, uid) in ips {
                state.old_user_online.insert(ip.clone(), uid);
                result.push(OnlineUser { uid, ip });
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: i64, uuid: &str, speed: i64, device: i64) -> UserInfo {
        UserInfo {
            id,
            uuid: uuid.to_string(),
            speed_limit: speed,
            device_limit: device,
        }
    }

    fn limiter(users: &[UserInfo], alive: &[(i64, i64)]) -> Limiter {
        Limiter::new("vless", "t", users, alive.iter().copied().collect())
    }

    #[test]
    fn determine_speed_limit_is_the_minimum_non_zero() {
        assert_eq!(determine_speed_limit(0, 0), 0);
        assert_eq!(determine_speed_limit(0, 5), 5);
        assert_eq!(determine_speed_limit(5, 0), 5);
        assert_eq!(determine_speed_limit(3, 5), 3);
        assert_eq!(determine_speed_limit(5, 3), 3);
        assert_eq!(determine_speed_limit(5, 5), 5);
    }

    #[test]
    fn unknown_users_are_rejected() {
        let l = limiter(&[user(1, "a", 0, 0)], &[]);
        assert!(l.check_limit("t|zzz", "1.1.1.1", true).is_err());
        assert!(l.check_limit("t|a", "1.1.1.1", true).unwrap().is_none());
    }

    #[test]
    fn speed_limit_gives_one_shared_bucket_per_user() {
        let l = limiter(&[user(1, "a", 10, 0)], &[]);
        let first = l.check_limit("t|a", "1.1.1.1", true).unwrap().unwrap();
        let second = l.check_limit("t|a", "2.2.2.2", true).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn device_limit_compares_the_panel_alive_count_for_new_ips_only() {
        // Under the limit according to the panel: any number of local IPs is accepted.
        let l = limiter(&[user(1, "a", 0, 1)], &[(1, 0)]);
        assert!(l.check_limit("t|a", "1.1.1.1", true).is_ok());
        assert!(l.check_limit("t|a", "2.2.2.2", true).is_ok());

        // At the limit according to the panel: new IPs are rejected.
        let l = limiter(&[user(1, "a", 0, 1)], &[(1, 1)]);
        assert!(l.check_limit("t|a", "1.1.1.1", true).is_err());
        // A rejected first IP leaves no trace.
        assert!(l.get_online_device().is_empty());

        // IPs of the last report are grandfathered once.
        let l = limiter(&[user(1, "a", 0, 1)], &[(1, 0)]);
        assert!(l.check_limit("t|a", "1.1.1.1", true).is_ok());
        assert_eq!(
            l.get_online_device(),
            vec![OnlineUser {
                uid: 1,
                ip: "1.1.1.1".into()
            }]
        );
        l.set_alive(HashMap::from([(1, 1)]));
        assert!(l.check_limit("t|a", "1.1.1.1", true).is_ok());
        assert!(l.check_limit("t|a", "1.1.1.1", true).is_ok());
        assert!(l.check_limit("t|a", "3.3.3.3", true).is_err());
        // The rejected IP is not reported; the accepted one is.
        assert_eq!(
            l.get_online_device(),
            vec![OnlineUser {
                uid: 1,
                ip: "1.1.1.1".into()
            }]
        );
    }

    #[test]
    fn another_users_old_ip_is_not_checked_against_the_limit() {
        // Quirk kept from the original: an IP that the last report listed for a different
        // user skips the device-limit check without being consumed.
        let l = limiter(&[user(1, "a", 0, 1), user(2, "b", 0, 1)], &[(2, 5)]);
        assert!(l.check_limit("t|a", "1.1.1.1", true).is_ok());
        l.get_online_device();
        assert!(l.check_limit("t|b", "1.1.1.1", true).is_ok());
        assert!(l.check_limit("t|b", "9.9.9.9", true).is_err());
    }

    #[test]
    fn ipv4_mapped_prefix_is_trimmed() {
        let l = limiter(&[user(1, "a", 0, 0)], &[]);
        l.check_limit("t|a", "::ffff:1.2.3.4", true).unwrap();
        assert_eq!(l.get_online_device()[0].ip, "1.2.3.4");
    }

    #[test]
    fn update_user_applies_deleted_modified_added() {
        let l = limiter(&[user(1, "a", 10, 0), user(2, "b", 0, 0)], &[]);
        let bucket = l.check_limit("t|a", "1.1.1.1", true).unwrap().unwrap();
        l.update_user(
            "t",
            &[user(3, "c", 0, 0)],
            &[user(2, "b", 0, 0)],
            &[user(1, "a", 20, 0)],
        );
        // Modified: same handle, new rate.
        let again = l.check_limit("t|a", "1.1.1.1", true).unwrap().unwrap();
        assert!(Arc::ptr_eq(&bucket, &again));
        assert!(l.check_limit("t|b", "1.1.1.1", true).is_err());
        assert!(l.check_limit("t|c", "1.1.1.1", true).unwrap().is_none());
        // Modified to unlimited: new connections get no bucket.
        l.update_user("t", &[], &[], &[user(1, "a", 0, 0)]);
        assert!(l.check_limit("t|a", "1.1.1.1", true).unwrap().is_none());
    }
}
