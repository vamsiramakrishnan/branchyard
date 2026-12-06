//! Binding, TLS, the accept loop and graceful shutdown.

use branchyard_support::best_effort;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::time::Duration;

use branchyard::Yard;
use branchyard_client::api::{Problem, ProblemKind};
use branchyard_support::time::now_ms;
use branchyard_support::LockExt as _;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::{GracefulShutdown, Watcher};
use hyper_util::service::TowerToHyperService;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify};
use tokio_rustls::TlsAcceptor;

use crate::api::{self, App, RepoState};
use crate::auth::Credentials;
use crate::config::{Config, TlsFiles};
use crate::feed::Feed;
use crate::ops::{Options, Registry};
use crate::store::{OperationStore, SqliteStore};
use crate::webhook;

/// How long open connections get to finish after shutdown begins, at
/// most; [`Running::wait`] also bounds it by the grace period.
const DRAIN: Duration = Duration::from_secs(10);
/// The least time connections get to drain, even with no grace period.
const MIN_DRAIN: Duration = Duration::from_secs(1);
/// The least of the grace period kept for stopping turns cleanly: an
/// interrupted turn still snapshots and checkpoints, which under load takes
/// more than a moment.
const MIN_STOP: Duration = Duration::from_secs(2);
/// The most of the grace period kept for stopping turns cleanly.
const MAX_STOP: Duration = Duration::from_secs(10);

/// How much of `grace` is kept at its end for stopping the turns still
/// running: a quarter, at least [`MIN_STOP`] and at most [`MAX_STOP`], and
/// never more than the grace period itself (a short one stops them at
/// once). Operations get the rest to finish on their own.
fn stop_margin(grace: Duration) -> Duration {
    (grace / 4).clamp(MIN_STOP, MAX_STOP).min(grace)
}
const TLS_HANDSHAKE: Duration = Duration::from_secs(10);

/// A server that is accepting connections.
pub struct Running {
    addr: SocketAddr,
    /// `--listen-unix`'s socket, removed when the server stops.
    unix: Option<PathBuf>,
    tls: bool,
    shutdown: watch::Sender<bool>,
    force: Arc<Notify>,
    registry: Arc<Registry>,
    grace: Duration,
    accept: tokio::task::JoinHandle<()>,
    pollers: Vec<tokio::task::JoinHandle<()>>,
    webhooks: Vec<tokio::task::JoinHandle<()>>,
    /// Held until the server has stopped: one server per data directory,
    /// unless its operations are in PostgreSQL, which several servers may
    /// share.
    _lock: Option<branchyard::DirLock>,
    worker: bool,
    /// The connector gateway run beside the server, stopped with it.
    _gateway: Option<branchyard::connectors::gateway::Supervisor>,
    /// `--metrics-addr`'s listener: its address and its accept loop.
    metrics: Option<(SocketAddr, tokio::task::JoinHandle<()>)>,
    /// `--admin-listen`'s listener: its address and its accept loop.
    admin: Option<(SocketAddr, tokio::task::JoinHandle<()>)>,
    /// One keeper per repository whose workspace has a warm pool this
    /// process's labels keep; stopped when shutdown begins.
    pools: Vec<branchyard::PoolKeeper>,
    /// This server's records in the fleet's registry and in each served
    /// repository's own (docs/registry.md); deregistered when shutdown
    /// begins.
    services: Vec<branchyard::services::Registration>,
    /// The replicators, stopped and drained once more after the last
    /// operation (docs/sync.md).
    sync: Option<Arc<crate::sync::ServerSync>>,
}

/// How a shutdown went.
#[derive(Debug, PartialEq, Eq)]
pub struct Stopped {
    /// Operations recorded as interrupted because they outlasted the grace
    /// period, even once their turns were asked to stop.
    pub interrupted: usize,
    /// Operations whose turns were stopped for the shutdown near the end of
    /// the grace period, and which then finished, their branches
    /// `interrupted` with a known outcome.
    pub stopped: usize,
    /// Operations that were running when the shutdown began and finished
    /// within the grace period on their own.
    pub finished: usize,
    /// Operations left in the queue for the next start, or for another
    /// server or worker on the same store: the queued ones, and those
    /// another worker runs. `None` when the store could not say.
    pub queued: Option<usize>,
}

impl Stopped {
    /// The one line a server logs once it has stopped: what happened to
    /// the operations it was running, and what waits for the next start.
    pub fn summary(&self) -> String {
        let mut parts = match (self.finished, self.stopped, self.interrupted) {
            (0, 0, 0) => vec!["nothing was running".to_owned()],
            (finished, stopped, interrupted) => {
                let mut parts = vec![format!("{finished} finished within the grace period")];
                if stopped > 0 {
                    parts.push(format!("{stopped} stopped cleanly for the shutdown"));
                }
                if interrupted > 0 {
                    parts.push(format!("{interrupted} recorded interrupted"));
                }
                parts
            }
        };
        match self.queued {
            Some(0) => {}
            Some(n) => parts.push(format!(
                "{n} left in the queue for the next start, or another server on the database"
            )),
            None => parts.push("the queue could not be read".to_owned()),
        }
        format!("stopped: {}", parts.join("; "))
    }
}

/// The line a server logs when a shutdown begins: what runs and gets the
/// grace period, and what stays queued. `queued` as [`Handle::queued`]
/// reads it.
pub fn stopping_line(running: usize, queued: Option<usize>, grace: Duration) -> String {
    let running = match running {
        0 => "nothing is running".to_owned(),
        1 => format!(
            "1 running operation may finish within {}s (signal again to stop waiting)",
            grace.as_secs()
        ),
        n => format!(
            "{n} running operations may finish within {}s (signal again to stop waiting)",
            grace.as_secs()
        ),
    };
    match queued {
        Some(n) if n > 0 => {
            format!("shutting down: {running}; {n} queued stay queued for the next start")
        }
        _ => format!("shutting down: {running}"),
    }
}

impl Running {
    /// The bound address; for a worker, which binds none, the configured
    /// one.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Whether this only runs operations, with no HTTP listener.
    pub fn is_worker(&self) -> bool {
        self.worker
    }

    /// `http://` and the metrics listener's bound address, when
    /// `--metrics-addr` gave it one.
    pub fn metrics_url(&self) -> Option<String> {
        self.metrics
            .as_ref()
            .map(|(addr, _)| format!("http://{addr}/metrics"))
    }

    /// `http://` or `https://` and the admin listener's bound address,
    /// when `--admin-listen` gave it one.
    pub fn admin_url(&self) -> Option<String> {
        let scheme = if self.tls { "https" } else { "http" };
        self.admin
            .as_ref()
            .map(|(addr, _)| format!("{scheme}://{addr}"))
    }

    /// `http://` or `https://` and the bound address, or `unix:` and the
    /// socket's path.
    pub fn url(&self) -> String {
        if let Some(path) = &self.unix {
            return format!("unix:{}", path.display());
        }
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}", self.addr)
    }

    /// Begin shutting down: stop accepting connections and operations,
    /// end event streams, let requests in flight finish.
    pub fn shutdown(&self) {
        self.registry.stop_accepting();
        self.shutdown.send_replace(true);
    }

    /// A handle that can call [`Running::shutdown`] and `Running::force`
    /// from another task.
    pub fn handle(&self) -> Handle {
        Handle {
            shutdown: self.shutdown.clone(),
            force: self.force.clone(),
            registry: self.registry.clone(),
        }
    }

    /// Wait for shutdown to begin and finish. From the moment it begins,
    /// open connections drain and running operations get the grace period
    /// at the same time, so the whole takes at most the grace period (and
    /// at least `MIN_DRAIN` for requests in flight), which is what a
    /// supervisor's stop timeout, such as `docker stop`'s, must exceed.
    /// Operations still running after it are recorded as interrupted;
    /// their threads end with the process.
    pub async fn wait(self) -> Stopped {
        let mut begun = self.shutdown.subscribe();
        best_effort(
            "wait for the shutdown signal",
            begun.wait_for(|stop| *stop).await,
        );
        // Nothing is claimed from here on, so what runs now is what the
        // grace period is for.
        let running = self.registry.running_here();
        drop(self.pools);
        let services = self.services;
        best_effort(
            "close the databases",
            tokio::task::spawn_blocking(move || drop(services)).await,
        );
        for poller in self.pollers {
            poller.abort();
        }
        for webhook in self.webhooks {
            webhook.abort();
        }
        if let Some((_, metrics)) = self.metrics {
            metrics.abort();
        }
        if let Some((_, admin)) = self.admin {
            admin.abort();
        }
        let registry = self.registry.clone();
        let grace = self.grace;
        // Operations get the grace period less a margin to finish on their
        // own; then the turns still running are stopped through the
        // durable cancel, and get the margin to conclude with a known
        // outcome rather than die with the process.
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let idle = {
            let asked = asked.clone();
            tokio::task::spawn_blocking(move || {
                let margin = stop_margin(grace);
                if registry.wait_running(grace.saturating_sub(margin)) {
                    return true;
                }
                // No grace period: nothing is waited for, nothing stopped.
                if margin.is_zero() {
                    return false;
                }
                let ids = registry.stop_running_turns();
                tracing::info!(
                    operations = ids.len(),
                    "the grace period is ending: stopping running turns cleanly"
                );
                *asked.lock_recovering("asked") = ids;
                registry.wait_running(margin)
            })
        };
        // A connection that has not finished its request by then (a
        // client that sent half its headers) is dropped with the process.
        let drained = tokio::time::timeout(grace.max(MIN_DRAIN), self.accept);
        tokio::select! {
            _ = async { tokio::join!(idle, drained) } => {}
            _ = self.force.notified() => {}
        }
        let asked = asked.lock_recovering("asked").clone();
        let stopped = asked
            .iter()
            .filter(|id| !self.registry.runs_here(id))
            .count();
        let registry = self.registry.clone();
        let interrupted = tokio::task::spawn_blocking(move || registry.close())
            .await
            .unwrap_or(0);
        let registry = self.registry.clone();
        let queued = tokio::task::spawn_blocking(move || registry.in_queue())
            .await
            .unwrap_or(None);
        if let Some(sync) = self.sync {
            best_effort(
                "finish the sync engine",
                tokio::task::spawn_blocking(move || sync.finish()).await,
            );
        }
        if let Some(path) = &self.unix {
            branchyard_support::cleanup_file(path);
        }
        Stopped {
            interrupted,
            stopped,
            finished: running.saturating_sub(interrupted + stopped),
            queued,
        }
    }
}

/// Controls a [`Running`] server from elsewhere, such as a signal handler.
#[derive(Clone)]
pub struct Handle {
    shutdown: watch::Sender<bool>,
    force: Arc<Notify>,
    registry: Arc<Registry>,
}

impl Handle {
    pub fn shutdown(&self) {
        self.registry.stop_accepting();
        self.shutdown.send_replace(true);
    }

    /// Stop waiting for running operations; they are recorded as
    /// interrupted.
    pub fn force(&self) {
        self.shutdown();
        self.force.notify_one();
    }

    /// How many operations this server runs now.
    pub fn running(&self) -> usize {
        self.registry.running_here()
    }

    /// How many operations of its repositories wait in the queue without
    /// running here; `None` when the store cannot say. Reads the store.
    pub fn queued(&self) -> Option<usize> {
        self.registry.in_queue()
    }
}

fn tls_acceptor(files: &TlsFiles) -> Result<TlsAcceptor, String> {
    let certs = CertificateDer::pem_file_iter(&files.cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("TLS certificate {}: {e}", files.cert.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "TLS certificate {} has no certificates",
            files.cert.display()
        ));
    }
    let key = PrivateKeyDer::from_pem_file(&files.key)
        .map_err(|e| format!("TLS key {}: {e}", files.key.display()))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS: {e}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// How this process connects to the database, before any store opens:
/// the CA file, and with `database_auth: gcp_iam` a Google access token
/// from the metadata server as the password at every new connection.
#[cfg(feature = "postgres")]
fn install_database_policy(config: &Config) {
    if config.database.is_none() {
        return;
    }
    let password: Option<branchyard::PasswordSource> = match config.database_auth {
        crate::config::DatabaseAuth::Password => None,
        crate::config::DatabaseAuth::GcpIam => {
            let source = crate::gcp::MetadataToken::new(&[]);
            Some(Arc::new(move || source.token()))
        }
    };
    branchyard::set_connection_policy(branchyard::ConnectionPolicy {
        ca_file: config.database_ca_file.clone(),
        password,
    });
}

/// Open every repository (recovering branches whose engine stopped), the
/// registry and the feeds, bind, and start
/// serving. Needs a multi-threaded Tokio runtime.
pub async fn start(config: Config) -> Result<Running, String> {
    config.validate()?;
    crate::connectors::check_signer(&config)?;
    // Installed once per process, idempotently: our own TLS acceptor
    // already picks `ring` explicitly, but the webhook client's `reqwest`
    // (built with `rustls-no-provider`, so as never to also pull in
    // `aws-lc-rs` and leave two providers linked) needs a default
    // installed before it is built.
    best_effort(
        "install the default TLS crypto provider",
        rustls::crypto::ring::default_provider()
            .install_default()
            .map_err(|_| "a default crypto provider is already installed"),
    );
    std::fs::create_dir_all(&config.data_dir)
        .map_err(|e| format!("data directory {}: {e}", config.data_dir.display()))?;
    #[cfg(feature = "postgres")]
    install_database_policy(&config);
    // With PostgreSQL, operations, their queue and branch locks are in the
    // database, which several servers may share; otherwise they are in the
    // data directory's SQLite, which one server owns.
    let lock = match config.database {
        Some(_) => None,
        None => Some(
            branchyard::DirLock::acquire(&config.data_dir, "a Branchyard server")
                .map_err(|e| format!("data directory {}: {e}", config.data_dir.display()))?,
        ),
    };
    let tls = match &config.tls {
        Some(files) => Some(tls_acceptor(files)?),
        None => None,
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let setup = {
        let config = config.clone();
        tokio::task::spawn_blocking(move || open_state(&config))
    };
    let (repos, registry) = setup.await.map_err(|e| e.to_string())??;
    let gateway = match worker_or_not(&config) {
        true => None,
        false => crate::connectors::start(&config)?,
    };
    let worker = config.worker_only;
    let listener = match (worker, &config.listen_unix) {
        (true, _) => None,
        (false, Some(path)) => Some(Listener::Unix(bind_unix(path)?)),
        (false, None) => Some(Listener::Tcp(
            TcpListener::bind(config.listen)
                .await
                .map_err(|e| format!("cannot listen on {}: {e}", config.listen))?,
        )),
    };
    let addr = match &listener {
        Some(Listener::Tcp(listener)) => listener.local_addr().map_err(|e| e.to_string())?,
        _ => config.listen,
    };
    let unix = match listener {
        Some(Listener::Unix(_)) => config.listen_unix.clone(),
        _ => None,
    };
    // A worker may serve metrics too: it has no other listener.
    let metrics_listener = match config.metrics.as_ref().and_then(|m| m.listen) {
        Some(at) => Some(
            TcpListener::bind(at)
                .await
                .map_err(|e| format!("cannot listen for metrics on {at}: {e}"))?,
        ),
        None => None,
    };
    let admin_listener = match config.admin_listen {
        Some(at) => Some(
            TcpListener::bind(at)
                .await
                .map_err(|e| format!("cannot listen for the admin console on {at}: {e}"))?,
        ),
        None => None,
    };
    let mut seen = crate::problems::Seen::default();
    let mut pollers: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    for repo in repos.values() {
        let unknown = Arc::default();
        seen.effects.insert(repo.name.clone(), Arc::clone(&unknown));
        pollers.push(tokio::spawn(poll(
            repo.clone(),
            config.poll_interval,
            config.recover_interval,
            unknown,
            shutdown_rx.clone(),
        )));
    }
    let webhooks = match worker {
        true => Vec::new(),
        false => start_webhooks(
            &config,
            &repos,
            registry.observability(),
            &mut seen.webhooks,
            shutdown_rx.clone(),
        )?,
    };
    let grace = config.shutdown_grace;
    let triggers = {
        let config = config.clone();
        tokio::task::spawn_blocking(move || {
            let store = crate::triggers::store::open(&config)?;
            // A data directory's store is this server's alone: any claim on
            // a pending run was its predecessor's.
            if config.database.is_none() {
                store
                    .release_claims()
                    .map_err(|e| format!("triggers: {e}"))?;
            }
            Ok::<_, String>(store)
        })
        .await
        .map_err(|e| e.to_string())??
    };
    let base_url = format!("{}://{addr}", if tls.is_some() { "https" } else { "http" });
    let hub = Arc::new(crate::triggers::dispatch::Hub::new(
        triggers,
        config.triggers.clone(),
        base_url,
    ));
    let companion = match config.app.enabled && !config.worker_only {
        true => {
            let config = config.clone();
            Some(Arc::new(
                tokio::task::spawn_blocking(move || crate::companion::Companion::open(&config))
                    .await
                    .map_err(|e| e.to_string())??,
            ))
        }
        false => None,
    };
    let sync = {
        let (config, repos) = (config.clone(), repos.clone());
        tokio::task::spawn_blocking(move || crate::sync::ServerSync::open(&config, &repos))
            .await
            .map_err(|e| e.to_string())??
    };
    if let Some(sync) = &sync {
        sync.start()?;
    }
    let credentials = Credentials::new(config.all_credentials())
        .with_google(config.google_identity.clone())
        .with_federation(
            config.iap.clone(),
            config.oidc_issuers.clone(),
            std::sync::Arc::new(crate::federated::MetadataAccessToken::new(None)),
        );
    #[cfg(test)]
    let credentials = credentials.with_google_jwks(config.google_jwks_url.as_deref());
    let credentials = match &config.connectors {
        Some(c) => credentials.with_sandbox_identities(
            crate::connectors::sandbox_audience(&config, c),
            c.sandbox_identities.clone(),
            c.sandbox_jwks_url.as_deref(),
        ),
        None => credentials,
    };
    let app = Arc::new(App {
        preview: Arc::new(
            crate::preview::PreviewService::new(config.data_dir.join("previews"))
                .map_err(|error| error.body.message)?,
        ),
        sync: sync.clone(),
        companion,
        repos,
        registry: registry.clone(),
        credentials,
        config,
        shutdown: shutdown_rx.clone(),
        storage_idem: crate::storage_routes::StorageIdem::default(),
        triggers: hub,
        seen,
        runtime: Default::default(),
        pull_requests: Default::default(),
    });
    crate::console::services::install(&app).map_err(|error| {
        format!(
            "could not initialize workspace services: {}",
            error.body.message
        )
    })?;
    // An OTLP push collects the gauges without a scrape to fill them: they
    // are read from this app's store and registry when found stale. A weak
    // reference, so the metrics do not keep the app alive.
    let gauges_of = Arc::downgrade(&app);
    registry
        .observability()
        .metrics
        .set_source(Arc::new(move |board| match gauges_of.upgrade() {
            Some(app) => crate::api::fill_gauges(&app, board).map_err(|e| e.to_string()),
            None => Ok(()),
        }));
    registry
        .start(Arc::new(crate::work::AppExecutor(app.clone())))
        .map_err(|e| format!("could not start the operation dispatcher: {e}"))?;
    let metrics = match metrics_listener {
        Some(listener) => {
            let at = listener.local_addr().map_err(|e| e.to_string())?;
            let router = api::metrics_router(app.clone());
            Some((
                at,
                tokio::spawn(accept_loop(
                    Listener::Tcp(listener),
                    None,
                    router,
                    shutdown_rx.clone(),
                )),
            ))
        }
        None => None,
    };
    let admin = match admin_listener {
        Some(listener) => {
            let at = listener.local_addr().map_err(|e| e.to_string())?;
            let router = api::admin_router(app.clone());
            Some((
                at,
                tokio::spawn(accept_loop(
                    Listener::Tcp(listener),
                    tls.clone(),
                    router,
                    shutdown_rx.clone(),
                )),
            ))
        }
        None => None,
    };
    // The companion's push notifications follow every repository's feed.
    if app.companion.as_ref().is_some_and(|c| c.vapid.is_some()) {
        let (store, _) = operation_store(&app.config)?;
        pollers.extend(crate::companion::push::spawn(
            app.clone(),
            Arc::from(store),
            shutdown_rx.clone(),
        ));
    }
    // Triggers fire wherever a dispatcher runs: this server or worker.
    if app.config.triggers.dispatch {
        pollers.push(crate::triggers::dispatch::spawn(
            app.clone(),
            shutdown_rx.clone(),
        ));
    }
    let pools = keep_pools(&app);
    let services = match worker {
        true => Vec::new(),
        false => {
            let app = app.clone();
            let url = match &unix {
                Some(path) => format!("unix:{}", path.display()),
                None => format!("{}://{addr}", if tls.is_some() { "https" } else { "http" }),
            };
            tokio::task::spawn_blocking(move || announce(&app, &url))
                .await
                .map_err(|e| e.to_string())?
        }
    };
    pollers.push(tokio::spawn(reap_services(
        app.clone(),
        app.config.recover_interval,
        shutdown_rx.clone(),
    )));
    let accept = match listener {
        Some(listener) => {
            let router = api::router(app);
            tokio::spawn(accept_loop(listener, tls.clone(), router, shutdown_rx))
        }
        None => {
            let mut shutdown = shutdown_rx;
            tokio::spawn(async move {
                let _app = app;
                best_effort(
                    "wait for the shutdown signal",
                    shutdown.wait_for(|stop| *stop).await,
                );
            })
        }
    };
    Ok(Running {
        addr,
        unix,
        tls: tls.is_some(),
        shutdown: shutdown_tx,
        force: Arc::new(Notify::new()),
        registry,
        grace,
        accept,
        pollers,
        webhooks,
        _lock: lock,
        worker,
        _gateway: gateway,
        metrics,
        admin,
        pools,
        services,
        sync,
    })
}

/// A store that is the fleet registry of `Registry`'s operation store, for
/// a [`branchyard::services::Registration`] to renew in.
struct Fleet(Arc<Registry>);

impl branchyard::services::ServiceStore for Fleet {
    fn transact(
        &self,
        f: &mut (dyn FnMut(&mut dyn branchyard::services::Rows) -> std::io::Result<()> + Send),
    ) -> std::io::Result<()> {
        self.0.services().transact(f)
    }
}

/// Register this server in the fleet's registry and in each served
/// repository's own, so that a `by` on this machine finds it there
/// (`by services --kind server`). A record that cannot be written is
/// logged, never fatal.
fn announce(app: &Arc<App>, url: &str) -> Vec<branchyard::services::Registration> {
    use branchyard::services::{
        Clock, Endpoint, Registration, Service, ServiceOwner, DEFAULT_TTL, KIND_SERVER,
    };
    let endpoint = match url.strip_prefix("unix:") {
        Some(path) => Endpoint::Unix { path: path.into() },
        None => Endpoint::url(url),
    };
    let service = |owner: ServiceOwner| {
        Service::new(KIND_SERVER, owner)
            .with("version", env!("CARGO_PKG_VERSION"))
            .with("repos", app.repos.keys().cloned().collect::<Vec<_>>())
            .with("labels", app.config.labels.clone())
            .with("connectors", app.config.connectors.is_some())
            .with("well_known", "/.well-known/branchyard")
            .with_endpoint(endpoint.clone())
    };
    let mut held = Vec::new();
    match Registration::start(
        Arc::new(Fleet(app.registry.clone())),
        service(ServiceOwner::this_process()),
        DEFAULT_TTL,
        Clock::system(),
    ) {
        Ok(registration) => held.push(registration),
        Err(e) => tracing::warn!(error = %e, "registering this server in the fleet's registry"),
    }
    for repo in app.repos.values() {
        match repo.yard.register_service(
            service(ServiceOwner::this_process()).with("repo", repo.name.clone()),
            DEFAULT_TTL,
        ) {
            Ok(registration) => held.push(registration),
            Err(e) => tracing::warn!(
                repo = %repo.name,
                error = %e,
                "registering this server in the repository's registry"
            ),
        }
    }
    held
}

/// Every `every`, expire and reclaim the fleet registry's records whose
/// lease ran out (each served repository's own are reaped by its
/// recovery, in [`poll`]).
async fn reap_services(app: Arc<App>, every: Duration, mut shutdown: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(every) => {}
            _ = shutdown.changed() => return,
        }
        let shared = app.clone();
        match tokio::task::spawn_blocking(move || crate::services_routes::reap(&shared)).await {
            Ok(Ok(reaped)) => {
                for r in reaped {
                    tracing::info!(service = %r.service.id, kind = %r.service.kind, outcome = ?r.outcome, "reaped a service");
                }
            }
            Ok(Err(e)) => tracing::warn!(error = %e, "reaping the fleet's services"),
            Err(e) => tracing::warn!(error = %e, "reaping the fleet's services"),
        }
    }
}

/// Keep the warm pool of every served repository whose workspace has one
/// and whose scripts may run here, when this process carries the pool's
/// labels: refilled after each claim here, and every
/// [`branchyard::POOL_KEEP_EVERY`]. The workspace is read again each time,
/// so a changed `[workspace.pool]` takes effect without a restart. See
/// docs/pools.md.
fn keep_pools(app: &Arc<App>) -> Vec<branchyard::PoolKeeper> {
    app.repos
        .values()
        .filter(|repo| app.config.allow_workspace_scripts.allows(&repo.name))
        .map(|repo| {
            let spec = {
                let app = app.clone();
                let name = repo.name.clone();
                move || {
                    let repo = app.repos.get(&name)?;
                    app.workspace(repo).ok().flatten().filter(|spec| {
                        spec.pool
                            .as_ref()
                            .is_some_and(|pool| pool.kept_by(&app.config.labels))
                    })
                }
            };
            let on_fill = {
                let metrics = app.registry.observability().metrics.clone();
                let name = repo.name.clone();
                move |filled: &branchyard::PoolFill| {
                    crate::metrics::record_fill(&metrics, &name, filled);
                    if let Some(error) = &filled.error {
                        tracing::warn!(repo = %name, error = %error, "filling the warm pool");
                    }
                }
            };
            repo.yard
                .keep_pool(spec, branchyard::POOL_KEEP_EVERY, on_fill)
        })
        .collect()
}

/// A worker runs operations only; the gateway runs beside a server.
fn worker_or_not(config: &Config) -> bool {
    config.worker_only
}

/// One delivery task per (repository, configured webhook), sharing a store
/// for their durable cursors and an HTTP client. Each task's [`Watch`]
/// goes into `watches`, keyed `<repo>:<webhook id>`.
///
/// [`Watch`]: webhook::Watch
fn start_webhooks(
    config: &Config,
    repos: &BTreeMap<String, RepoState>,
    observability: &crate::observe::Observability,
    watches: &mut BTreeMap<String, webhook::Watch>,
    shutdown: watch::Receiver<bool>,
) -> Result<Vec<tokio::task::JoinHandle<()>>, String> {
    if config.webhooks.is_empty() {
        return Ok(Vec::new());
    }
    let (store, place) = operation_store(config)?;
    let store: Arc<dyn OperationStore> = Arc::from(store);
    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| format!("webhook client: {e}"))?;
    let mut tasks = Vec::new();
    for repo in repos.values() {
        for webhook in &config.webhooks {
            tracing::info!(
                webhook = %webhook.url,
                repo = %repo.name,
                cursor = %place,
                "notifying webhook of repo activity"
            );
            let watch = webhook::Watch::new(&repo.name, webhook);
            tasks.push(webhook::spawn(
                repo.clone(),
                webhook.clone(),
                store.clone(),
                client.clone(),
                observability.clone(),
                watch.streak(),
                shutdown.clone(),
            ));
            watches.insert(format!("{}:{}", repo.name, webhook.id), watch);
        }
    }
    Ok(tasks)
}

type Opened = (BTreeMap<String, RepoState>, Arc<Registry>);

fn open_state(config: &Config) -> Result<Opened, String> {
    let mut repos = BTreeMap::new();
    for (name, path) in &config.repos {
        let yard = open_yard(config, name, path)
            .map_err(|e| format!("repository {name} at {}: {e}", path.display()))?;
        configure_yard(config, name, &yard)?;
        let feed = Feed::open(yard.clone())
            .map_err(|e| format!("reading the event feed of {name}: {e}"))?;
        repos.insert(
            name.clone(),
            RepoState {
                name: name.clone(),
                yard,
                feed: Arc::new(feed),
                wake: Arc::new(Notify::new()),
            },
        );
    }
    let (store, place) = operation_store(config)?;
    let options = Options {
        max_running: config.max_running,
        lease: config.operation_lease,
        poll: config.poll_interval,
        repos: config
            .repos
            .iter()
            .map(|(name, _)| name.clone())
            .chain(
                config
                    .managed_knowledge
                    .enabled
                    .then(|| crate::console::MANAGED_REPO.to_owned()),
            )
            .collect(),
        exclusive: config.database.is_none(),
        labels: config.labels.clone(),
        inventory: config.inventory.then(|| {
            config
                .inventory_source
                .clone()
                .unwrap_or_else(crate::ops::inventory_source)
        }),
        unclaimable_after: config.unclaimable_after,
        scheduling: config.scheduling(),
        observability: config
            .observability
            .clone()
            .unwrap_or_else(crate::observe::Observability::from_env),
    };
    let registry =
        Registry::open(store, options).map_err(|e| format!("operation registry {place}: {e}"))?;
    Ok((repos, registry))
}

/// Apply operator policy identically to registered and managed task yards.
pub(crate) fn configure_yard(config: &Config, name: &str, yard: &Yard) -> Result<(), String> {
    let allowed = config.allow_providers.clone();
    yard.use_provider_admission(Arc::new(move |actual, options| {
        let Some(provider) = actual else { return Ok(()); };
        match provider.harness_location() {
            branchyard::HarnessLocation::Local => Ok(()),
            branchyard::HarnessLocation::Image => {
                if options.provider.as_ref() == Some(provider) && allowed.contains(provider.name()) {
                    Ok(())
                } else {
                    Err(branchyard::Error::Denied("native execution requires the exact operator-resolved preset on this worker".into()))
                }
            }
            branchyard::HarnessLocation::Microsandbox | branchyard::HarnessLocation::Substrate(_) => {
                if allowed.contains(provider.name()) {
                    Ok(())
                } else {
                    Err(branchyard::Error::Denied("this worker does not allow the branch's provider".into()))
                }
            }
            branchyard::HarnessLocation::Recipe(_) => Err(branchyard::Error::Denied("a server never runs environment recipes".into())),
        }
    }));
    // Only an operator's configuration lets a repository's scripts run;
    // see docs/workspace.md.
    if !config.allow_workspace_scripts.allows(name) {
        yard.deny_workspace_scripts();
    }
    if let Some(gateway) = crate::connectors::gateway_for(config, name) {
        yard.use_connectors(gateway);
    }
    if let Some(tools) = &config.tools {
        yard.use_tool_store(branchyard::toolstore::ToolStore {
            root: tools.store.clone(),
            bucket: tools.store_bucket.clone(),
        });
    }
    // Memory observations at each turn's end, consolidation and its
    // approvers (docs/memory.md); the server's principals are members.
    yard.use_memory(config.memory.settings(&config.principals));
    // The model gateway its branches' turns may use, and each
    // principal's ceiling (docs/model-gateway.md).
    if let Some(gateway) =
        crate::models::gateway_for(config, name).map_err(|e| format!("repository {name}: {e}"))?
    {
        yard.use_models(gateway);
    }
    if let Some(skills_policy) = crate::models::skills_policy_for(config, name)
        .map_err(|e| format!("repository {name}: {e}"))?
    {
        yard.use_skills_policy(skills_policy);
    }
    yard.use_ceilings(config.actor_policy(&config.ceilings));
    // The administrator's locked approvals and the people's
    // (docs/effects.md#approvals).
    let mut approvals = config.approvals.clone();
    approvals.people = config.actor_policy(&approvals.people);
    yard.use_approvals(approvals);
    Ok(())
}

/// A served repository, with its state in the configured database or in
/// its own `.branchyard/state.db`.
pub(crate) fn open_yard(
    config: &Config,
    name: &str,
    path: &std::path::Path,
) -> Result<Yard, String> {
    match &config.database {
        None => Yard::open(path).map_err(|e| e.to_string()),
        #[cfg(feature = "postgres")]
        Some(url) => Yard::open_postgres(path, url, name).map_err(|e| e.to_string()),
        #[cfg(not(feature = "postgres"))]
        Some(_) => {
            let _ = name;
            Err(NO_POSTGRES.into())
        }
    }
}

#[cfg(not(feature = "postgres"))]
use crate::config::NO_POSTGRES;

type Store = Box<dyn crate::store::OperationStore>;

/// The operation registry's store, and where it is for messages.
fn operation_store(config: &Config) -> Result<(Store, String), String> {
    #[cfg(feature = "postgres")]
    if let Some(url) = &config.database {
        let place = "in the database".to_owned();
        let store = crate::store::PostgresStore::open(url)
            .map_err(|e| format!("operation registry {place}: {e}"))?;
        return Ok((Box::new(store), place));
    }
    #[cfg(not(feature = "postgres"))]
    if config.database.is_some() {
        return Err(NO_POSTGRES.into());
    }
    let store_path = config.data_dir.join("state.db");
    let place = store_path.display().to_string();
    let legacy = config.data_dir.join("operations.jsonl");
    let store = SqliteStore::open(&store_path, Some(&legacy))
        .map_err(|e| format!("operation registry {place}: {e}"))?;
    Ok((Box::new(store), place))
}

/// How often, by default, the server looks for branches whose engine
/// stopped, such as a local `by run` that was killed, and for waiting
/// dependents whose prerequisites settled; [`Config::recover_interval`].
pub const RECOVER_EVERY: Duration = Duration::from_secs(30);

/// Publish a repository's feed head when the engine reports activity, and
/// otherwise every `interval`, which picks up other processes' activity.
/// Every `recover_every`, recover branches whose engine stopped, start
/// waiting dependents whose prerequisites settled, and reconcile the
/// effect ledger, putting an `effect` problem per entry it left unknown
/// in `unknown`.
async fn poll(
    repo: RepoState,
    interval: Duration,
    recover_every: Duration,
    unknown: Arc<std::sync::Mutex<Vec<Problem>>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut recovered = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = repo.wake.notified() => {}
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.changed() => {}
        }
        let recover = recovered.elapsed() >= recover_every;
        if recover {
            recovered = tokio::time::Instant::now();
        }
        let (feed, yard) = (repo.feed.clone(), repo.yard.clone());
        let (wake, name, unknown) = (repo.wake.clone(), repo.name.clone(), unknown.clone());
        let polled = tokio::task::spawn_blocking(move || {
            let recovered = match recover {
                true => yard.recover().map(|r| r.len()),
                false => Ok(0),
            };
            // A dependent whose prerequisite settled while no engine here
            // could start it: with the options of the proposal that made
            // it, when this server applied that, else the default policy,
            // deny. See docs/graph.md.
            if recover {
                let options = branchyard::TaskOptions {
                    observer: Some(crate::api::observer(&wake)),
                    ..branchyard::TaskOptions::default()
                };
                match yard.resume_graph(&options) {
                    Ok(started) if started.is_empty() => {}
                    Ok(started) => tracing::info!(
                        started = %started.join(", "),
                        "started branch(es) whose prerequisites had settled"
                    ),
                    Err(e) => tracing::error!(error = %e, "resuming graphs"),
                }
            }
            // The gateway's newest calls, as connector_call events.
            if let Err(e) = yard.ingest_connector_audit() {
                tracing::warn!(error = %e, "reading the connector gateway's audit log");
            }
            // Effects whose outcome is unknown, looked up through the
            // gateway on the recovery interval (docs/effects.md).
            if recover {
                match yard.reconcile_effects() {
                    Ok(report) => {
                        if !report.settled.is_empty() {
                            tracing::info!(
                                settled = report.settled.len(),
                                still_unknown = report.unknown.len(),
                                "reconciled the effect ledger"
                            );
                        }
                        let problems = unknown_effects(&name, &yard, &report.unknown);
                        *unknown.lock_recovering("unknown effects") = problems;
                    }
                    Err(e) => tracing::warn!(error = %e, "reconciling the effect ledger"),
                }
            }
            (feed.sync(), recovered)
        })
        .await;
        match polled {
            Ok((synced, recovered)) => {
                if let Err(e) = synced {
                    tracing::error!(repo = %repo.name, error = %e, "syncing the feed");
                }
                match recovered {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        repo = %repo.name,
                        recovered = n,
                        "recovered branch(es) whose engine stopped"
                    ),
                    Err(e) => tracing::error!(repo = %repo.name, error = %e, "recovering"),
                }
            }
            Err(_) => return,
        }
        if *shutdown.borrow() {
            return;
        }
    }
}

/// An `effect` problem for each entry of `repo` a reconcile pass left
/// unknown, with the reason it gave. `since_ms` is the entry's last
/// change, when it became unknown; an entry the ledger no longer reads is
/// named by its ID, as of now.
fn unknown_effects(repo: &str, yard: &Yard, unknown: &[(String, String)]) -> Vec<Problem> {
    unknown
        .iter()
        .map(|(id, why)| {
            let short = branchyard::effects::short_id(id);
            let (what, since_ms) = match yard.effect(id) {
                Ok(entry) => (
                    format!(
                        "effect {short} ({}) of {repo}/{}",
                        entry.title(),
                        entry.branch
                    ),
                    entry.updated_ms,
                ),
                Err(_) => (format!("effect {short} of {repo}"), now_ms()),
            };
            Problem {
                kind: ProblemKind::Effect,
                key: format!("{repo}/{id}"),
                what,
                since_ms,
                failures: None,
                error: why.clone(),
                next: format!(
                    "check upstream whether it happened (`by effects show {short}` names the \
                     call); nothing calls it again, and a later pass settles it when its lookup \
                     or the gateway's audit log answers"
                ),
            }
        })
        .collect()
}

/// What the server accepts connections on.
enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    #[cfg(not(unix))]
    #[allow(dead_code)]
    Unix(std::convert::Infallible),
}

/// Bind `--listen-unix`'s socket: its directory must already exist and be
/// private to its owner (no group or other access), a stale socket left
/// by a server that is gone is replaced, a live one is refused, and the
/// socket itself is made mode 0600.
#[cfg(unix)]
fn bind_unix(path: &Path) -> Result<tokio::net::UnixListener, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let shown = path.display();
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .ok_or_else(|| format!("--listen-unix {shown}: no directory"))?;
    let meta = std::fs::metadata(dir).map_err(|e| format!("--listen-unix {shown}: {e}"))?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "--listen-unix {shown}: {} must be a directory only its owner may enter              (chmod 700)",
            dir.display()
        ));
    }
    match std::fs::symlink_metadata(path) {
        Ok(existing) if existing.file_type().is_socket() => {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(format!(
                    "--listen-unix {shown}: a server already listens there"
                ));
            }
            std::fs::remove_file(path).map_err(|e| format!("--listen-unix {shown}: {e}"))?;
        }
        Ok(_) => return Err(format!("--listen-unix {shown}: exists and is not a socket")),
        Err(_) => {}
    }
    let listener = tokio::net::UnixListener::bind(path)
        .map_err(|e| format!("cannot listen on {shown}: {e}"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("--listen-unix {shown}: {e}"))?;
    Ok(listener)
}

#[cfg(not(unix))]
fn bind_unix(path: &Path) -> Result<std::convert::Infallible, String> {
    Err(format!(
        "--listen-unix {}: this platform has no Unix domain sockets",
        path.display()
    ))
}

/// A connection, over TCP or a Unix domain socket.
enum Accepted {
    Tcp(tokio::net::TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl Listener {
    async fn accept(&self) -> std::io::Result<Accepted> {
        match self {
            Listener::Tcp(listener) => listener.accept().await.map(|(tcp, _)| {
                best_effort(
                    "set TCP_NODELAY on an accepted connection",
                    tcp.set_nodelay(true),
                );
                Accepted::Tcp(tcp)
            }),
            #[cfg(unix)]
            Listener::Unix(listener) => listener
                .accept()
                .await
                .map(|(unix, _)| Accepted::Unix(unix)),
            #[cfg(not(unix))]
            Listener::Unix(never) => match *never {},
        }
    }
}

async fn accept_loop(
    listener: Listener,
    tls: Option<TlsAcceptor>,
    router: axum::Router,
    mut shutdown: watch::Receiver<bool>,
) {
    let graceful = GracefulShutdown::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                #[cfg(unix)]
                Ok(Accepted::Unix(unix)) => {
                    // Configuration refuses TLS with --listen-unix.
                    let service = TowerToHyperService::new(router.clone());
                    tokio::spawn(serve_connection(unix, service, graceful.watcher()));
                }
                Ok(Accepted::Tcp(tcp)) => {
                    let service = TowerToHyperService::new(router.clone());
                    let watcher = graceful.watcher();
                    match tls.clone() {
                        None => {
                            tokio::spawn(serve_connection(tcp, service, watcher));
                        }
                        Some(acceptor) => {
                            tokio::spawn(async move {
                                let handshake =
                                    tokio::time::timeout(TLS_HANDSHAKE, acceptor.accept(tcp)).await;
                                if let Ok(Ok(stream)) = handshake {
                                    serve_connection(stream, service, watcher).await;
                                }
                            });
                        }
                    }
                }
                Err(e) => {
                    // Such as too many open files: back off rather than spin.
                    tracing::error!(error = %e, "accept");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            _ = shutdown.changed() => break,
        }
    }
    drop(listener);
    tokio::select! {
        _ = graceful.shutdown() => {}
        _ = tokio::time::sleep(DRAIN) => {}
    }
}

async fn serve_connection<I>(io: I, service: TowerToHyperService<axum::Router>, watcher: Watcher)
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30));
    let connection = builder.serve_connection(TokioIo::new(io), service);
    match watcher.watch(connection).await {
        Ok(()) => {}
        // A client that stops reading an event stream or exits mid-answer
        // (every `by --remote run` does, once its operation is done), or one
        // that never finished its request: nothing went wrong here.
        Err(error) if ended_by_client(&error) => {
            tracing::debug!(%error, "a client closed its connection");
        }
        Err(error) => {
            best_effort("serve a connection", Err::<(), _>(error));
        }
    }
}

/// Whether a connection's error is its client going away or never sending
/// a whole request, rather than something the server got wrong.
fn ended_by_client(error: &hyper::Error) -> bool {
    if error.is_incomplete_message() || error.is_canceled() || error.is_timeout() {
        return true;
    }
    let mut cause = std::error::Error::source(error);
    while let Some(inner) = cause {
        if let Some(io) = inner.downcast_ref::<std::io::Error>() {
            return client_io_end(io.kind());
        }
        cause = inner.source();
    }
    false
}

/// The I/O errors a client's going away shows up as.
fn client_io_end(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind;
    matches!(
        kind,
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::UnexpectedEof
    )
}

#[cfg(test)]
mod shutdown_lines {
    use super::{stopping_line, Stopped};
    use std::time::Duration;

    /// A shutdown says what runs and gets the grace period and what stays
    /// queued, and its end says what became of them: on 27 October 2026 a
    /// server stopped in the middle of ten runs said only `shutting down;
    /// running operations may finish`.
    #[test]
    fn a_shutdown_says_what_runs_and_what_stays_queued() {
        let grace = Duration::from_secs(60);
        assert_eq!(
            stopping_line(8, Some(2), grace),
            "shutting down: 8 running operations may finish within 60s (signal again to stop \
             waiting); 2 queued stay queued for the next start"
        );
        assert_eq!(
            stopping_line(1, Some(0), grace),
            "shutting down: 1 running operation may finish within 60s (signal again to stop \
             waiting)"
        );
        assert_eq!(
            stopping_line(0, None, grace),
            "shutting down: nothing is running"
        );
        let stopped = Stopped {
            interrupted: 1,
            stopped: 0,
            finished: 7,
            queued: Some(2),
        };
        assert_eq!(
            stopped.summary(),
            "stopped: 7 finished within the grace period; 1 recorded interrupted; 2 left in the \
             queue for the next start, or another server on the database"
        );
        let idle = Stopped {
            interrupted: 0,
            stopped: 0,
            finished: 0,
            queued: Some(0),
        };
        assert_eq!(idle.summary(), "stopped: nothing was running");
        let drained = Stopped {
            interrupted: 0,
            stopped: 1,
            finished: 0,
            queued: Some(1),
        };
        assert_eq!(
            drained.summary(),
            "stopped: 0 finished within the grace period; 1 stopped cleanly for the shutdown; 1 \
             left in the queue for the next start, or another server on the database"
        );
        let unread = Stopped {
            interrupted: 0,
            stopped: 0,
            finished: 2,
            queued: None,
        };
        assert_eq!(
            unread.summary(),
            "stopped: 2 finished within the grace period; the queue could not be read"
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_quarter_of_the_grace_period_from_two_to_ten_seconds_is_kept_for_stopping_turns() {
        let secs = Duration::from_secs;
        assert_eq!(stop_margin(secs(20)), secs(5));
        assert_eq!(stop_margin(secs(60)), secs(10));
        assert_eq!(stop_margin(secs(6)), secs(2));
        // A short grace period stops turns at once.
        assert_eq!(stop_margin(secs(1)), secs(1));
        assert_eq!(stop_margin(Duration::ZERO), Duration::ZERO);
    }
    use std::os::fd::AsFd;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn unix_sockets_need_a_private_directory_and_replace_only_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let open = dir.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = bind_unix(&open.join("by.sock")).err().unwrap();
        assert!(refused.contains("chmod 700"), "{refused}");

        let private = dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = private.join("by.sock");
        let listener = bind_unix(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let live = bind_unix(&path).err().unwrap();
        assert!(live.contains("already listens"), "{live}");
        // Forked helpers can retain a CLOEXEC duplicate until exec. Dropping
        // this process's listener does not make that inherited listener stale.
        let inherited = listener.as_fd().try_clone_to_owned().unwrap();
        drop(listener);
        let live = bind_unix(&path).err().unwrap();
        assert!(live.contains("already listens"), "{live}");
        drop(inherited);
        // Other tests may be between fork and exec when we close our handles.
        // Wait for their inherited descriptors before replacing the stale file.
        let replacement =
            branchyard_testkit::wait::until("stale Unix socket rebind", || bind_unix(&path));
        drop(replacement);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "not a socket").unwrap();
        assert!(bind_unix(&path).err().unwrap().contains("not a socket"));
    }
}
