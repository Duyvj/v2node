//! A router outside the rule engine (v2node's xray-compatible routing). When a selector has
//! one, every forwarded connection is sniffed (if the router asks for it) and routed by it;
//! the selector's own rules are not used.

use std::io;
use std::sync::Arc;

use futures::future::BoxFuture;

use super::{ClientProxySelector, PreparedDestination};
use crate::address::{NetLocation, ResolvedLocation};
use crate::client_proxy_chain::ClientChainGroup;
use crate::dns::DnsContext;
use crate::rules::Network;
use crate::sniff::xray::Sniffed;

/// Who a connection is for, for the router's access log (xray's `AccessMessage` From and
/// Email): set when the inbound admits the user, read when the connection is routed.
#[derive(Debug, Clone)]
pub(crate) struct AccessInfo {
    pub from: String,
    pub email: Arc<str>,
}

tokio::task_local! {
    static ACCESS: std::cell::RefCell<Option<AccessInfo>>;
}

/// The access info of the current task, if an inbound set it.
pub(crate) fn current_access() -> Option<AccessInfo> {
    ACCESS.try_with(|slot| slot.borrow().clone()).ok().flatten()
}

/// Records the access info of the current task (no-op outside [`access_scope`]).
pub(crate) fn set_access(info: AccessInfo) {
    let _ = ACCESS.try_with(|slot| *slot.borrow_mut() = Some(info));
}

/// Runs `future` with its own access slot, starting with the current task's info: tasks
/// spawned for a connection keep logging for its user.
pub(crate) fn inherit_access<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    let current = current_access();
    ACCESS.scope(std::cell::RefCell::new(current), future)
}

/// Runs `f` with `info` as the access info (for links created outside a connection task).
pub(crate) fn with_access_sync<R>(info: AccessInfo, f: impl FnOnce() -> R) -> R {
    ACCESS.sync_scope(std::cell::RefCell::new(Some(info)), f)
}

/// Where a connection goes.
pub(crate) enum ExternalDecision<'a> {
    Forward {
        chain_group: &'a ClientChainGroup,
        target: ResolvedLocation,
    },
    Block,
    /// Answered by the local DNS (xray's `dns` outbound).
    LocalDns(Arc<DnsContext>),
}

pub(crate) trait ExternalRouter: Send + Sync + std::fmt::Debug {
    /// Whether the first payload is sniffed (xray `sniffing.enabled`).
    fn sniffing(&self) -> bool;

    /// Routes a destination (after any sniffed override). `protocol` is the sniffed protocol.
    fn route<'a>(
        &'a self,
        request: RouteRequest,
    ) -> BoxFuture<'a, io::Result<ExternalDecision<'a>>>;
}

/// One connection to route.
#[derive(Debug, Clone)]
pub(crate) struct RouteRequest {
    /// Where the connection goes, after a sniffed domain replaced the requested one.
    pub destination: NetLocation,
    /// What the client asked for (the access log's `To`).
    pub requested: NetLocation,
    pub network: Network,
    /// The sniffed protocol.
    pub protocol: Option<&'static str>,
}

impl RouteRequest {
    #[cfg(test)]
    pub(crate) fn new(destination: NetLocation, network: Network) -> Self {
        Self {
            requested: destination.clone(),
            destination,
            network,
            protocol: None,
        }
    }
}

impl ClientProxySelector {
    pub(crate) fn with_external_router(mut self, router: Arc<dyn ExternalRouter>) -> Self {
        self.external = Some(router);
        self
    }

    pub(crate) fn has_external_router(&self) -> bool {
        self.external.is_some()
    }

    pub(crate) fn external_sniffing(&self) -> bool {
        self.external
            .as_ref()
            .is_some_and(|router| router.sniffing())
    }

    /// Routes a prepared destination through the external router: the sniffed domain replaces
    /// the destination as xray's `destOverride` does. Returns the wire destination too.
    pub(crate) async fn route_external(
        &self,
        target: PreparedDestination,
        network: Network,
    ) -> io::Result<(NetLocation, ExternalDecision<'_>)> {
        let router = self
            .external
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no external router"))?;
        let mut destination = target.connection_target.into_location();
        let requested = destination.clone();
        let protocol = target.sniffed.as_ref().map(|s| s.protocol);
        if let Some(sniffed) = target
            .sniffed
            .as_ref()
            .filter(|s| s.overrides_destination())
        {
            log::debug!("sniffed domain: {}", sniffed.domain);
            destination = NetLocation::new(sniffed.address(), destination.port());
        }
        let decision = router
            .route(RouteRequest {
                destination,
                requested,
                network,
                protocol,
            })
            .await?;
        Ok((target.wire_destination, decision))
    }
}

impl PreparedDestination {
    pub(crate) fn set_sniffed(&mut self, sniffed: Option<Sniffed>) {
        self.sniffed = sniffed;
    }
}
