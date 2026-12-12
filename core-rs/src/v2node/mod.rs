//! `v2node-core-rs`: a data plane for the v2node control plane, in place of the Go core
//! (xray) for the node types it supports. See `V2NODE.md`.
//!
//! The control plane drives it over the Go core's control channel ([`server`]): nodes are
//! added and removed one at a time ([`node`]), their users are hot-swapped ([`user`]), and
//! each proxied connection is admitted by the ported limiter ([`limiter`]) and metered
//! ([`meter`]).

pub(crate) mod access_log;
mod acme;
mod acme_dns;
mod acme_env;
mod brutal;
mod cert;
mod core;
mod grpc;
mod http_header;
mod https;
mod limiter;
mod logger;
mod meter;
mod mux_cool;
mod node;
mod panel;
#[cfg(test)]
mod proto_tests;
mod proxy_protocol;
mod quic_node;
mod rate;
mod routing;
#[cfg(unix)]
mod server;
mod ss_udp;
mod transport;
mod user;
mod xhttp;

pub use meter::{
    Meter, MeteredMessageStream, MeteredStream, MeteredTargetedStream, RelayGuard,
    meter_setup_result,
};
pub use mux_cool::{MUX_COOL_HOST, MuxContext, is_mux_cool, mux_session};
pub use proxy_protocol::header as proxy_protocol_header;
#[cfg(unix)]
pub use server::main;
pub use user::{UserHandle, UserTable};

/// Panel strings with independently calculated wire UUIDs (UUIDv5, nil namespace for text).
#[cfg(test)]
pub(crate) const XRAY_TEST_IDS: [(&str, &str); 4] = [
    (
        "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
        "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
    ),
    (
        "01890a5d-ac96-7b4c-8ab2-4f6f2e1d3c4b",
        "01890a5d-ac96-7b4c-8ab2-4f6f2e1d3c4b",
    ),
    ("short-id", "bcd643ce-d9c8-50bb-b026-89d256010162"),
    ("café|east", "d15c4389-1f06-5148-a0d9-1196d57f5cd0"),
];

/// A node user table holding these UUIDs, for protocol tests outside this module.
#[cfg(test)]
pub(crate) fn test_user_table(uuids: &[&str]) -> std::sync::Arc<UserTable> {
    let table = UserTable::new("test", user::UserKey::Uuid);
    let users: Vec<_> = (1..)
        .zip(uuids)
        .map(|(id, uuid)| panel::UserInfo {
            id,
            uuid: uuid.to_string(),
            speed_limit: 0,
            device_limit: 0,
        })
        .collect();
    table.add(&users);
    table
}

/// For protocol tests outside this module: the user `uuid` of a node `tag` of `node_type`
/// (limiter, table), one metered admission of it, and the node's selector with sniffing on.
#[cfg(test)]
pub(crate) fn test_metered_node(
    tag: &str,
    node_type: &str,
    uuid: &str,
    resolver: &std::sync::Arc<dyn crate::resolver::Resolver>,
) -> (
    std::sync::Arc<UserTable>,
    Meter,
    std::sync::Arc<crate::client_proxy_selector::ClientProxySelector>,
) {
    let users = [panel::UserInfo {
        id: 1,
        uuid: uuid.to_string(),
        speed_limit: 0,
        device_limit: 0,
    }];
    limiter::add(node_type, tag, &users, Default::default());
    let table = UserTable::new(tag, user::UserKey::Uuid);
    table.add(&users);
    let meter = Meter::new(table.find_text(uuid).unwrap().admit(None).unwrap());
    let routing = std::sync::Arc::new(routing::Routing::build(&[], true).unwrap());
    let selector = node::selector(resolver, routing.router(tag, node_type, true)).unwrap();
    (table, meter, selector)
}
