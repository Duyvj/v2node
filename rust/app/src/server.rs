//! The `server` command after the config loads: cmd/server.go (`serverHandle`, `reload`),
//! node/node.go, node/controller.go, node/task.go, node/user.go and common/task. The data plane
//! (xray, limiter, inbounds, certificates) is `v2node-core`, reached through [`Core`].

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
    stop: watch::Sender<bool>,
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
        let (stop, mut stopped) = watch::channel(false);
        tokio::spawn(async move {
            if first
                && execute_with_timeout(name, interval, &exec, &reload)
                    .await
                    .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = stopped.changed() => return,
                }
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
        Task { name, stop }
    }

    /// `Task.Close`.
    fn close(&self) {
        let _ = self.stop.send(true);
        log(Level::Warn, &format!("Task {} stopped", self.name), &[]);
    }
}

/// `Task.ExecuteWithTimeout`: the execution runs on past its deadline, as the goroutine does.
async fn execute_with_timeout(
    name: &str,
    interval: Duration,
    exec: &Exec,
    reload: &Reload,
) -> Result<(), panel::Error> {
    let deadline = Instant::now() + (interval * 5).min(Duration::from_secs(300));
    let run = tokio::spawn(exec(Some(deadline)));
    tokio::select! {
        _ = tokio::time::sleep_until(deadline) => {
            log(Level::Error, &format!("Task {name} execution timed out, reloading"), &[]);
            let _ = reload.try_send(());
            Ok(())
        }
        r = run => match r {
            Ok(Err(e)) if e.is_deadline() => Ok(()),
            Ok(r) => r,
            Err(_) => Ok(()),
        },
    }
}

// ---------------------------------------------------------------- node.Controller

struct Shared {
    core: Arc<Core>,
    api: Arc<Client>,
    tag: String,
    info: NodeInfo,
    raw: Value,
    users: Mutex<Vec<UserInfo>>,
    reload: Reload,
}

struct Controller {
    api: Arc<Client>,
    conf: NodeConfig,
    info: Option<NodeInfo>,
    shared: Option<Arc<Shared>>,
    tasks: Vec<Task>,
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
        match self.api.get_node_info(ctx).await.map_err(checked) {
            Err(e) if e.is_deadline() => return Err(e),
            Err(e) => {
                log(
                    Level::Error,
                    "Get node info failed",
                    &[("tag", tag), ("err", &e.to_string())],
                );
                return Ok(());
            }
            Ok(Some(_)) => {
                log(Level::Error, "Got new node info, reload", &[("tag", tag)]);
                let _ = self.reload.try_send(());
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
        let traffic: Vec<UserTraffic> = self.core.traffic(tag, report_min).await;
        if !traffic.is_empty() {
            match self
                .api
                .report_user_traffic(&traffic, ctx)
                .await
                .map_err(checked)
            {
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
    /// `Controller.Start`.
    async fn start(&mut self, core: &Arc<Core>, reload: &Reload) -> Result<(), String> {
        let node = match self.info.take() {
            Some(n) => n,
            None => match self.api.get_node_info(None).await.map_err(checked) {
                Err(e) => return Err(format!("get node info error: {e}")),
                Ok(Some(n)) => n,
                Ok(None) => {
                    go_panic("runtime error: invalid memory address or nil pointer dereference")
                }
            },
        };
        let users = match self.api.get_user_list(None).await.map_err(checked) {
            Err(e) => return Err(format!("get user list error: {e}")),
            Ok(u) => u.unwrap_or_default(),
        };
        if users.is_empty() {
            return Err("add users error: not have any user".into());
        }
        let alive = match self.api.get_user_alive(None).await.map_err(checked) {
            Err(e) => return Err(format!("failed to get user alive list: {e}")),
            Ok(a) => a.unwrap_or_default(),
        };
        let tag = node.tag.clone();
        let raw = core::node_raw(&node, &self.conf.api_host);
        core.limiter_add(&node.typ, &tag, &users, &alive).await;
        let shared = Arc::new(Shared {
            core: core.clone(),
            api: self.api.clone(),
            tag: tag.clone(),
            info: node,
            raw,
            users: Mutex::new(users),
            reload: reload.clone(),
        });
        // From here Close deletes this tag, as it does for the original's half-started controller.
        self.shared = Some(shared.clone());
        if shared.info.security == 1 {
            core.request_cert(&shared.raw)
                .await
                .map_err(|e| format!("request cert error: {e}"))?;
        }
        core.add_node(&tag, &shared.raw)
            .await
            .map_err(|e| format!("add new node error: {e}"))?;
        let users = shared.users.lock().map(|u| u.clone()).unwrap_or_default();
        let added = core
            .add_users(&tag, &shared.raw, &users)
            .await
            .map_err(|e| format!("add users error: {e}"))?;
        log(
            Level::Info,
            &format!("Added {added} new users"),
            &[("tag", &tag)],
        );
        self.start_tasks(&shared);
        Ok(())
    }

    /// `startTasks`.
    fn start_tasks(&mut self, s: &Arc<Shared>) {
        let tag = s.tag.as_str();
        let pull = Duration::from_nanos(s.info.pull_interval.max(0) as u64);
        let push = Duration::from_nanos(s.info.push_interval.max(0) as u64);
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
                Duration::from_secs(24 * 3600),
                true,
                renew,
                s.reload.clone(),
            ));
        }
    }

    /// `Controller.Close`.
    async fn close(&mut self, core: &Core) -> Result<(), String> {
        let tag = self
            .shared
            .as_ref()
            .map_or(String::new(), |s| s.tag.clone());
        core.limiter_del(&tag).await;
        for t in self.tasks.drain(..) {
            t.close();
        }
        core.del_node(&tag)
            .await
            .map_err(|e| format!("del node error: {e}"))
    }
}

// ---------------------------------------------------------------- node.Node

struct Nodes {
    controllers: Vec<Controller>,
}

impl Nodes {
    /// `node.New`.
    async fn new(configs: &[NodeConfig]) -> Result<Nodes, String> {
        let mut controllers = Vec::new();
        for nc in configs {
            let api = Arc::new(Client::new(nc));
            let info = api
                .get_node_info(None)
                .await
                .map_err(checked)
                .map_err(|e| e.to_string())?;
            controllers.push(Controller {
                api,
                conf: nc.clone(),
                info,
                shared: None,
                tasks: Vec::new(),
            });
        }
        Ok(Nodes { controllers })
    }

    fn infos(&self) -> Vec<(Option<&NodeInfo>, &str)> {
        self.controllers
            .iter()
            .map(|c| (c.info.as_ref(), c.conf.api_host.as_str()))
            .collect()
    }

    /// `Node.Start`.
    async fn start(&mut self, core: &Arc<Core>, reload: &Reload) -> Result<(), String> {
        for c in &mut self.controllers {
            if let Err(e) = c.start(core, reload).await {
                return Err(format!(
                    "start node controller [{}-{}] error: {e}",
                    c.conf.api_host, c.conf.node_id
                ));
            }
        }
        Ok(())
    }

    /// `Node.Close`.
    async fn close(&mut self, core: &Core) -> Result<(), String> {
        for c in &mut self.controllers {
            if let Err(e) = c.close(core).await {
                log(Level::Error, &format!("close controller failed: {e}"), &[]);
                return Err(e);
            }
        }
        self.controllers.clear();
        Ok(())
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
    nodes.close(core).await?;
    core.close().await?;
    let mut c = Conf::new();
    conf::load_from_path(&mut c, config)?;
    set_level(&c.log.level);
    apply_log_output(&c, false);
    core.log(&c, false).await;
    let mut new_nodes = Nodes::new(c.nodes.as_deref().unwrap_or_default()).await?;
    core.start(&c, &new_nodes.infos()).await?;
    new_nodes.start(core, reload_tx).await?;
    *nodes = new_nodes;
    Ok(())
}

async fn serve(config: Vec<u8>, watch: bool, c: Conf) {
    set_level(&c.log.level);
    apply_log_output(&c, true);
    let core = match Core::spawn().await {
        Ok(core) => Arc::new(core),
        Err(e) => {
            log(Level::Error, "Start core failed", &[("err", &e)]);
            return;
        }
    };
    core.log(&c, true).await;
    let configs = c.nodes.clone().unwrap_or_default();
    let mut nodes = match Nodes::new(&configs).await {
        Ok(n) => n,
        Err(e) => {
            log(Level::Error, "Get node info failed", &[("err", &e)]);
            return;
        }
    };
    log(Level::Info, "Got nodes info from server", &[]);
    let (reload_tx, mut reload_rx) = mpsc::channel::<()>(1);
    if let Err(e) = core.start(&c, &nodes.infos()).await {
        log(Level::Error, "Start core failed", &[("err", &e)]);
        return;
    }
    // `defer v2core.Close()` on the early returns below.
    if let Err(e) = nodes.start(&core, &reload_tx).await {
        log(Level::Error, "Run nodes failed", &[("err", &e)]);
        core.close_and_exit().await;
    }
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
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    loop {
        tokio::select! {
            _ = async { match sigint.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending().await } } => {}
            _ = async { match sigterm.as_mut() { Some(s) => { s.recv().await; } None => std::future::pending().await } } => {}
            _ = reload_rx.recv() => {
                log(Level::Info, "收到重启信号，正在重新加载配置...", &[]);
                if let Err(e) = reload(&config, &mut nodes, &core, &reload_tx).await {
                    log_panic("重启失败", &[("err", e.as_bytes())]);
                }
                log(Level::Info, "重启成功", &[]);
                continue;
            }
        }
        log(Level::Info, "收到退出信号，正在关闭程序...", &[]);
        std::process::exit(0);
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
