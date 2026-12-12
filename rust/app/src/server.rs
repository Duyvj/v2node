//! The `server` command after the config loads: cmd/server.go (`serverHandle`, `reload`),
//! node/node.go, node/controller.go, node/task.go, node/user.go and common/task. The data plane
//! (inbounds, routing, limiter, certificates) is `v2node-core-rs`, reached through [`Core`].

use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::conf::{self, Conf, NodeConfig};
use crate::core::{self, Core};
use crate::logrus::{self, Level};
use crate::panel::{self, Client, NodeInfo, UserInfo, UserTraffic};

type Reload = mpsc::Sender<()>;
const CERT_INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// Go `panic(v)` that nobody recovers: the runtime prints it and exits 2.
pub fn go_panic(value: &str) -> ! {
    let _ = std::io::Write::write_all(
        &mut std::io::stderr(),
        format!("panic: {value}\n\ngoroutine 1 [running]:\n").as_bytes(),
    );
    std::process::exit(2)
}

/// `log.WithFields(...).Panic(msg)`: the entry is logged, then the *Entry is the panic value.
fn log_panic(msg: &str, fields: &[(&str, &[u8])]) -> ! {
    logrus::log(Level::Panic, msg.as_bytes(), fields);
    go_panic("(*logrus.Entry) 0xc000010000")
}

fn log(level: Level, msg: &str, fields: &[(&str, &str)]) {
    let f: Vec<(&str, &[u8])> = fields.iter().map(|(k, v)| (*k, v.as_bytes())).collect();
    logrus::log(level, msg.as_bytes(), &f);
}

/// A panel error: a panic in the original ends the process here.
fn checked(e: panel::Error) -> panel::Error {
    if let panel::Error::Panic(p) = &e {
        go_panic(p);
    }
    e
}

fn set_level(level: &str) {
    match level {
        "debug" => logrus::set_level(Level::Debug),
        "info" => logrus::set_level(Level::Info),
        "warn" | "warning" => logrus::set_level(Level::Warn),
        "error" => logrus::set_level(Level::Error),
        _ => {}
    }
}

fn open_log(path: &str) -> Result<std::fs::File, String> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o644);
    o.open(path)
        .map_err(|e| format!("open {path}: {}", conf::errno_text(&e)))
}

// ---------------------------------------------------------------- common/task

struct Task {
    name: &'static str,
    worker: tokio::task::JoinHandle<()>,
}

type Exec =
    Arc<dyn Fn(panel::http::Ctx) -> BoxFuture<'static, Result<(), panel::Error>> + Send + Sync>;

impl Task {
    /// `Task.Start(first)`.
    fn start(
        name: &'static str,
        interval: Duration,
        first: bool,
        exec: Exec,
        reload: Reload,
    ) -> Task {
        let worker = tokio::spawn(async move {
            if first
                && execute_with_timeout(name, interval, &exec, &reload)
                    .await
                    .is_err()
            {
                return;
            }
            loop {
                tokio::time::sleep(interval).await;
                if let Err(e) = execute_with_timeout(name, interval, &exec, &reload).await {
                    log(
                        Level::Error,
                        &format!("Task {name} execution error: {e}"),
                        &[],
                    );
                    return;
                }
            }
        });
        Task { name, worker }
    }

    /// `Task.Close`.
    fn close(&self) {
        // Stop in-flight work as well as the sleep between two runs.
        self.worker.abort();
        log(Level::Warn, &format!("Task {} stopped", self.name), &[]);
    }
}

/// The task owns its deadline. Cancel pending work before signalling reload.
async fn execute_with_timeout(
    name: &str,
    interval: Duration,
    exec: &Exec,
    reload: &Reload,
) -> Result<(), panel::Error> {
    let budget = (interval * 5).min(core::MAX_CALL_TIME);
    let deadline = Instant::now() + budget;
    let run = core::CALL_TIME.scope(budget, exec(Some(deadline)));
    tokio::select! {
        biased;
        _ = tokio::time::sleep_until(deadline) => {}
        result = run => {
            if Instant::now() < deadline {
                return match result {
                    Err(e) if e.is_deadline() => Ok(()),
                    other => other,
                };
            }
        }
    }
    log(
        Level::Error,
        &format!("Task {name} execution timed out, reloading"),
        &[],
    );
    let _ = reload.try_send(());
    Ok(())
}

// ---------------------------------------------------------------- node.Controller

fn panel_interval(nanos: i64) -> Duration {
    Duration::from_nanos(nanos.max(1_000_000_000) as u64)
}

struct Shared {
    core: Arc<Core>,
    api: Arc<Client>,
    tag: String,
    info: Arc<NodeInfo>,
    changed: mpsc::Sender<NodeInfo>,
    raw: Value,
    users: Mutex<Vec<UserInfo>>,
    reload: Reload,
}

struct Controller {
    api: Arc<Client>,
    conf: NodeConfig,
    info: Option<Arc<NodeInfo>>,
    tasks: Vec<Task>,
    cert_retry: Option<Instant>,
}

/// `compareUserList`.
fn compare_user_list(
    old: &[UserInfo],
    new: &[UserInfo],
) -> (Vec<UserInfo>, Vec<UserInfo>, Vec<UserInfo>) {
    let mut old_map: HashMap<&str, &UserInfo> = HashMap::new();
    for u in old {
        old_map.insert(&u.uuid, u);
    }
    let (mut added, mut modified) = (Vec::new(), Vec::new());
    for u in new {
        match old_map.remove(u.uuid.as_str()) {
            None => added.push(u.clone()),
            Some(o) => {
                if o.speed_limit != u.speed_limit || o.device_limit != u.device_limit {
                    modified.push(u.clone());
                }
            }
        }
    }
    let deleted = old_map.into_values().cloned().collect();
    (deleted, added, modified)
}

impl Shared {
    /// `nodeInfoMonitor`.
    async fn node_info_monitor(self: Arc<Self>, ctx: panel::http::Ctx) -> Result<(), panel::Error> {
        let tag = self.tag.as_str();
        match self.api.get_node_info(ctx).await {
            Err(e) if e.is_deadline() => return Err(e),
            Err(e) => {
                log(
                    Level::Error,
                    "Get node info failed",
                    &[("tag", tag), ("err", &e.to_string())],
                );
                return Ok(());
            }
            Ok(Some(info)) => {
                log(Level::Error, "Got new node info, reload", &[("tag", tag)]);
                let _ = self.changed.try_send(info);
                return Ok(());
            }
            Ok(None) => {}
        }
        log(Level::Debug, "Node info no change", &[("tag", tag)]);
        let new_users = match self.api.get_user_list(ctx).await.map_err(checked) {
            Err(e) if e.is_deadline() => return Err(e),
            Err(e) => {
                log(
                    Level::Error,
                    "Get user list failed",
                    &[("tag", tag), ("err", &e.to_string())],
                );
                return Ok(());
            }
            Ok(u) => u.unwrap_or_default(),
        };
        let alive = match self.api.get_user_alive(ctx).await.map_err(checked) {
            Err(e) if e.is_deadline() => return Err(e),
            Err(e) => {
                log(
                    Level::Error,
                    "Get alive list failed",
                    &[("tag", tag), ("err", &e.to_string())],
                );
                return Ok(());
            }
            Ok(a) => a,
        };
        if let Some(a) = alive {
            self.core.limiter_alive(tag, &a).await;
        }
        if new_users.is_empty() {
            log(Level::Debug, "User list no change", &[("tag", tag)]);
            return Ok(());
        }
        let old = self.users.lock().map(|u| u.clone()).unwrap_or_default();
        let (deleted, added, modified) = compare_user_list(&old, &new_users);
        if !deleted.is_empty()
            && let Err(e) = self.core.del_users(tag, &self.raw, &deleted).await
        {
            log(
                Level::Error,
                "Delete users failed",
                &[("tag", tag), ("err", &e)],
            );
            return Ok(());
        }
        if !added.is_empty()
            && let Err(e) = self.core.add_users(tag, &self.raw, &added).await
        {
            log(
                Level::Error,
                "Add users failed",
                &[("tag", tag), ("err", &e)],
            );
            return Ok(());
        }
        if !added.is_empty() || !deleted.is_empty() || !modified.is_empty() {
            self.core
                .limiter_update(tag, &added, &deleted, &modified)
                .await;
        }
        if let Ok(mut u) = self.users.lock() {
            *u = new_users;
        }
        log(
            Level::Info,
            &format!(
                "{} user deleted, {} user added, {} user modified",
                deleted.len(),
                added.len(),
                modified.len()
            ),
            &[("tag", tag)],
        );
        Ok(())
    }

    /// `reportUserTrafficTask`.
    async fn report_user_traffic(
        self: Arc<Self>,
        ctx: panel::http::Ctx,
    ) -> Result<(), panel::Error> {
        let tag = self.tag.as_str();
        let (report_min, device_min) =
            self.info.common.base_config.as_deref().map_or((0, 0), |b| {
                (b.node_report_min_traffic, b.device_online_min_traffic)
            });
        let mut traffic: Vec<UserTraffic> = self.core.traffic(tag, report_min).await;
        if !traffic.is_empty() {
            // The core has already drained these counters. Let this panel POST
            // finish under its original deadline even if the node is replaced.
            // It owns no core handle, node state or reload sender.
            let api = self.api.clone();
            let (batch, result) = tokio::spawn(async move {
                let result = api.report_user_traffic(&traffic, ctx).await;
                (traffic, result)
            })
            .await
            .map_err(|e| panel::Error::Text(e.to_string()))?;
            traffic = batch;
            match result.map_err(checked) {
                Err(e) => {
                    log(
                        Level::Info,
                        "Report user traffic failed",
                        &[("tag", tag), ("err", &e.to_string())],
                    );
                    if e.is_deadline() {
                        return Err(e);
                    }
                }
                Ok(()) => log(
                    Level::Info,
                    &format!("Report {} users traffic", traffic.len()),
                    &[("tag", tag)],
                ),
            }
        }
        match self.core.online(tag).await {
            Err(e) => log(
                Level::Info,
                "Get online device failed",
                &[("tag", tag), ("err", &e)],
            ),
            Ok(online) if !online.is_empty() => {
                let nocount: Vec<i64> = traffic
                    .iter()
                    .filter(|t| t.upload.wrapping_add(t.download) < device_min.wrapping_mul(1000))
                    .map(|t| t.uid)
                    .collect();
                let result: Vec<&(i64, String)> = online
                    .iter()
                    .filter(|(uid, _)| !nocount.contains(uid))
                    .collect();
                let mut data: Vec<(i64, Vec<String>)> = Vec::new();
                for (uid, ip) in &result {
                    match data.iter_mut().find(|(u, _)| u == uid) {
                        Some((_, ips)) => ips.push(ip.clone()),
                        None => data.push((*uid, vec![ip.clone()])),
                    }
                }
                if !data.is_empty()
                    && let Err(e) = self
                        .api
                        .report_node_online_users(&data, ctx)
                        .await
                        .map_err(checked)
                {
                    log(
                        Level::Info,
                        "Report online users failed",
                        &[("tag", tag), ("err", &e.to_string())],
                    );
                    if e.is_deadline() {
                        return Err(e);
                    }
                }
                log(
                    Level::Info,
                    &format!(
                        "Total {} online users, {} Reported",
                        online.len(),
                        result.len()
                    ),
                    &[("tag", tag)],
                );
            }
            Ok(_) => {}
        }
        Ok(())
    }
}

impl Controller {
    /// Only a change to the shared routing inputs requires a full core restart.
    fn routes_changed(&self, next: &NodeInfo) -> bool {
        fn routes(
            node: &NodeInfo,
        ) -> impl Iterator<Item = (&Option<Vec<String>>, &String, &Option<String>)> {
            node.common
                .routes
                .iter()
                .flatten()
                .map(|r| (&r.matches, &r.action, &r.action_value))
        }
        match &self.info {
            Some(old) => {
                (old.tag != next.tag && old.common.routes.as_ref().is_some_and(|r| !r.is_empty()))
                    || !routes(old).eq(routes(next))
            }
            None => routes(next).next().is_some(),
        }
    }

    /// A refused controller keeps polling its own panel without running traffic or
    /// user tasks. A 304 still permits another attempt with the last configuration.
    async fn retry(&mut self) -> Option<NodeInfo> {
        let Some(due) = self.cert_retry.take() else {
            return self.poll_change().await;
        };
        // ACME failures must not turn a short pull interval into an order loop.
        // A panel correction can still be applied before the next daily attempt.
        tokio::time::timeout_at(due, async {
            loop {
                if let Some(info) = self.poll_change().await {
                    break info;
                }
            }
        })
        .await
        .ok()
    }

    async fn poll_change(&self) -> Option<NodeInfo> {
        let pull = self.info.as_ref().map_or(Duration::from_secs(60), |node| {
            panel_interval(node.pull_interval)
        });
        tokio::time::sleep(pull).await;
        match self.api.get_node_info(None).await {
            Ok(info) => info,
            Err(e) => {
                self.log_failure(&format!("get node info error: {e}"));
                None
            }
        }
    }

    fn log_failure(&self, error: &str) {
        log(
            Level::Error,
            "Start node controller failed",
            &[
                ("err", error),
                ("host", &self.conf.api_host),
                ("node_id", &self.conf.node_id.to_string()),
            ],
        );
    }

    async fn run(mut self, core: Arc<Core>, reload: Reload, mut stop: watch::Receiver<bool>) {
        while !*stop.borrow() {
            let (tx, mut changed) = mpsc::channel(1);
            let mut installed = false;
            let started = tokio::select! {
                biased;
                _ = stop.changed() => None,
                result = self.start(&core, &reload, tx, &mut installed) => Some(result),
            };
            // Only remove a tag we acquired. The enclosing core_close also
            // tears down an add_node whose reply was still in flight at stop.
            if installed && !matches!(started, Some(Ok(()))) {
                self.close(&core).await;
            }
            let Some(started) = started else { break };
            let next = match started {
                Ok(()) => {
                    let next = tokio::select! {
                        _ = stop.changed() => None,
                        info = changed.recv() => info,
                    };
                    self.close(&core).await;
                    let Some(next) = next else { break };
                    next
                }
                Err(e) => {
                    self.log_failure(&e);
                    tokio::select! {
                        _ = stop.changed() => break,
                        info = self.retry() => match info {
                            Some(info) => info,
                            None => continue,
                        }
                    }
                }
            };
            if self.routes_changed(&next) {
                let _ = reload.try_send(());
                break;
            }
            self.info = Some(Arc::new(next));
        }
    }

    /// Acquire ownership of the tag before installing the limiter. On a duplicate
    /// tag, neither the running node nor its limiter belongs to this controller.
    async fn start(
        &mut self,
        core: &Arc<Core>,
        reload: &Reload,
        changed: mpsc::Sender<NodeInfo>,
        installed: &mut bool,
    ) -> Result<(), String> {
        let node = self.info.clone().ok_or("no node information")?;
        self.api.reset_user_etag();
        let users = self
            .api
            .get_user_list(None)
            .await
            .map_err(|e| format!("get user list error: {e}"))?
            .unwrap_or_default();
        if users.is_empty() {
            return Err("add users error: not have any user".into());
        }
        let alive = self
            .api
            .get_user_alive(None)
            .await
            .map_err(|e| format!("failed to get user alive list: {e}"))?
            .unwrap_or_default();
        let tag = node.tag.clone();
        let raw = core::node_raw(&node, &self.conf);
        if node.security == 1 {
            // The Go startup loop serializes issuance. HTTP-01 uses one port
            // and initial orders can share the same ACME account file.
            static ISSUANCE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
            let order = match node.common.tls_settings.cert_mode.as_str() {
                "http" | "dns" => Some(ISSUANCE.lock().await),
                _ => None,
            };
            if let Err(e) = core.request_cert(&raw).await {
                self.cert_retry = order.as_ref().map(|_| Instant::now() + CERT_INTERVAL);
                return Err(format!("request cert error: {e}"));
            }
        }
        core.add_node(&tag, &raw)
            .await
            .map_err(|e| format!("add new node error: {e}"))?;
        *installed = true;
        core.limiter_add(&node.typ, &tag, &users, &alive).await;
        let added = core
            .add_users(&tag, &raw, &users)
            .await
            .map_err(|e| format!("add users error: {e}"))?;
        log(
            Level::Info,
            &format!("Added {added} new users"),
            &[("tag", &tag)],
        );
        self.start_tasks(&Arc::new(Shared {
            core: core.clone(),
            api: self.api.clone(),
            tag,
            info: node,
            raw,
            users: Mutex::new(users),
            reload: reload.clone(),
            changed,
        }));
        Ok(())
    }

    /// `startTasks`.
    fn start_tasks(&mut self, s: &Arc<Shared>) {
        let tag = s.tag.as_str();
        // Panel intervals are whole seconds. A nonpositive value must not
        // produce an immediate RPC timeout and take down the entire service.
        let pull = panel_interval(s.info.pull_interval);
        let push = panel_interval(s.info.push_interval);
        let monitor: Exec = {
            let s = s.clone();
            Arc::new(move |ctx| Box::pin(s.clone().node_info_monitor(ctx)))
        };
        let report: Exec = {
            let s = s.clone();
            Arc::new(move |ctx| Box::pin(s.clone().report_user_traffic(ctx)))
        };
        log(Level::Info, "Start monitor node status", &[("tag", tag)]);
        self.tasks.push(Task::start(
            "nodeInfoMonitor",
            pull,
            false,
            monitor,
            s.reload.clone(),
        ));
        log(Level::Info, "Start report node status", &[("tag", tag)]);
        self.tasks.push(Task::start(
            "reportUserTrafficTask",
            push,
            false,
            report,
            s.reload.clone(),
        ));
        let mode = s
            .info
            .common
            .cert_info
            .as_deref()
            .map_or("", |c| c.cert_mode.as_str());
        if s.info.security == 1 && !matches!(mode, "none" | "" | "file" | "self" | "remote") {
            let renew: Exec = {
                let s = s.clone();
                Arc::new(move |_| {
                    let s = s.clone();
                    Box::pin(async move {
                        s.core.renew_cert(&s.tag, &s.raw).await;
                        Ok(())
                    })
                })
            };
            log(Level::Info, "Start renew cert", &[("tag", tag)]);
            self.tasks.push(Task::start(
                "renewCertTask",
                CERT_INTERVAL,
                true,
                renew,
                s.reload.clone(),
            ));
        }
    }

    /// Only called after add_node succeeded.
    async fn close(&mut self, core: &Core) {
        // Cancel all workers before joining any of them. A previous generation
        // must not issue more core operations or request another reload.
        for t in &self.tasks {
            t.close();
        }
        for t in self.tasks.drain(..) {
            if let Err(e) = t.worker.await
                && !e.is_cancelled()
            {
                log(Level::Error, &format!("Task {} failed: {e}", t.name), &[]);
            }
        }
        if let Some(node) = &self.info {
            core.limiter_del(&node.tag).await;
            if let Err(e) = core.del_node(&node.tag).await {
                log(
                    Level::Error,
                    "close controller failed",
                    &[("tag", &node.tag), ("err", &e)],
                );
            }
        }
    }
}

// ---------------------------------------------------------------- node.Node

struct Nodes {
    controllers: Vec<Controller>,
    stop: watch::Sender<bool>,
    workers: tokio::task::JoinSet<()>,
}

impl Nodes {
    async fn new(configs: &[NodeConfig]) -> Nodes {
        let mut controllers = Vec::new();
        for nc in configs {
            let api = Arc::new(Client::new(nc));
            let mut controller = Controller {
                api,
                conf: nc.clone(),
                info: None,
                tasks: Vec::new(),
                cert_retry: None,
            };
            match controller.api.get_node_info(None).await {
                Ok(info) => controller.info = info.map(Arc::new),
                Err(e) => controller.log_failure(&format!("get node info error: {e}")),
            }
            controllers.push(controller);
        }
        Nodes {
            controllers,
            stop: watch::channel(false).0,
            workers: tokio::task::JoinSet::new(),
        }
    }

    fn infos(&self) -> Vec<(Option<&NodeInfo>, &NodeConfig)> {
        self.controllers
            .iter()
            .map(|c| (c.info.as_deref(), &c.conf))
            .collect()
    }

    fn start(&mut self, core: &Arc<Core>, reload: &Reload) {
        for c in self.controllers.drain(..) {
            self.workers
                .spawn(c.run(core.clone(), reload.clone(), self.stop.subscribe()));
        }
    }

    async fn close(&mut self) {
        self.stop.send_replace(true);
        while let Some(result) = self.workers.join_next().await {
            if let Err(e) = result {
                log(
                    Level::Error,
                    "close controller failed",
                    &[("err", &e.to_string())],
                );
            }
        }
    }
}

// ---------------------------------------------------------------- cmd/server.go

/// The log output after a config (re)load: `first` is serverHandle's, else reload's.
fn apply_log_output(c: &Conf, first: bool) {
    if c.log.output.is_empty() {
        return;
    }
    match open_log(&c.log.output) {
        Err(e) => {
            log(
                Level::Error,
                "Open log file failed, using stdout instead",
                &[("err", &e)],
            );
            if first {
                logrus::set_output(logrus::Out::Nil);
            }
        }
        Ok(f) => logrus::set_output(logrus::Out::File(f)),
    }
}

async fn reload(
    config: &[u8],
    nodes: &mut Nodes,
    core: &Arc<Core>,
    reload_tx: &Reload,
) -> Result<(), String> {
    nodes.close().await;
    core.close().await?;
    let mut c = Conf::new();
    conf::load_from_path(&mut c, config)?;
    set_level(&c.log.level);
    apply_log_output(&c, false);
    core.log(&c, false).await;
    let mut new_nodes = Nodes::new(c.nodes.as_deref().unwrap_or_default()).await;
    core.start(&c, &new_nodes.infos()).await?;
    new_nodes.start(core, reload_tx);
    *nodes = new_nodes;
    Ok(())
}

async fn serve(config: Vec<u8>, watch: bool, c: Conf) {
    // Poll signals throughout startup and reload, including panel fetches.
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        biased;
            _ = async { match sigint.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending().await } } => {}
            _ = async { match sigterm.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending().await } } => {}
        () = serve_until_stopped(config, watch, c) => return,
    }
    log(Level::Info, "收到退出信号，正在关闭程序...", &[]);
    // Closing our stdin pipe also terminates the core and its active requests.
    std::process::exit(0);
}

async fn serve_until_stopped(config: Vec<u8>, watch: bool, c: Conf) {
    set_level(&c.log.level);
    apply_log_output(&c, true);
    let core = match Core::spawn(&c).await {
        Ok(core) => Arc::new(core),
        Err(e) => {
            log(Level::Error, "Start core failed", &[("err", &e)]);
            return;
        }
    };
    core.log(&c, true).await;
    let configs = c.nodes.clone().unwrap_or_default();
    let mut nodes = Nodes::new(&configs).await;
    log(Level::Info, "Got nodes info from server", &[]);
    let (reload_tx, mut reload_rx) = mpsc::channel::<()>(1);
    if let Err(e) = core.start(&c, &nodes.infos()).await {
        log(Level::Error, "Start core failed", &[("err", &e)]);
        return;
    }
    nodes.start(&core, &reload_tx);
    log(Level::Info, "Nodes started", &[]);
    if watch {
        let tx = reload_tx.clone();
        if let Err(e) = crate::watch::watch(&config, move || {
            let _ = tx.try_send(());
        }) {
            log(Level::Error, "start watch failed", &[("err", &e)]);
            core.close_and_exit().await;
        }
    }
    while reload_rx.recv().await.is_some() {
        log(Level::Info, "收到重启信号，正在重新加载配置...", &[]);
        if let Err(e) = reload(&config, &mut nodes, &core, &reload_tx).await {
            log_panic("重启失败", &[("err", e.as_bytes())]);
        }
        log(Level::Info, "重启成功", &[]);
    }
}

/// serverHandle once the config has loaded.
pub fn run(config: Vec<u8>, watch: bool, c: Conf) -> ExitCode {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => go_panic(&e.to_string()),
    };
    rt.block_on(serve(config, watch, c));
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn closed_controller_cannot_reload_its_replacement() {
        let (reload, mut requests) = mpsc::channel(1);
        let (started, mut ready) = mpsc::channel(1);
        let exec: Exec = Arc::new(move |_| {
            let started = started.clone();
            Box::pin(async move {
                started.send(()).await.unwrap();
                std::future::pending().await
            })
        });
        let task = Task::start("old", Duration::from_secs(1), true, exec, reload.clone());
        assert_eq!(ready.recv().await, Some(()));
        task.close();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        assert_eq!(requests.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        assert!(ready.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_deadline_signals_once_and_drops_slow_work() {
        let (tx, mut rx) = mpsc::channel(2);
        let (alive, mut closed) = mpsc::channel::<()>(1);
        let exec: Exec = Arc::new(move |_| {
            let alive = alive.clone();
            Box::pin(async move {
                let _guard = alive;
                std::future::pending().await
            })
        });
        let start = Instant::now();
        execute_with_timeout("test", Duration::from_secs(1), &exec, &tx)
            .await
            .unwrap();
        drop(exec);
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(rx.try_recv().is_err());
        assert!(closed.is_closed());
        assert_eq!(
            closed.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failed_cert_retries_daily_even_with_a_longer_pull_interval() {
        let conf = NodeConfig::default();
        let info = panel::node::build(
            br#"{"protocol":"vless","base_config":{"pull_interval":172800,"push_interval":60}}"#,
            "http://panel",
            1,
        )
        .unwrap();
        let start = Instant::now();
        let mut controller = Controller {
            api: Arc::new(Client::new(&conf)),
            conf,
            info: Some(Arc::new(info)),
            tasks: Vec::new(),
            cert_retry: Some(start + CERT_INTERVAL),
        };
        assert!(controller.retry().await.is_none());
        assert_eq!(start.elapsed(), Duration::from_secs(86_400));
        assert!(controller.cert_retry.is_none());
    }
}
