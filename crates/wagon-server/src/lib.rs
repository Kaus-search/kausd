//! `wagond`: configuration, recovery, serving and graceful shutdown.
//!
//! Boot order is deliberate and load-bearing:
//!
//! 1. open the data directory and read the declared index schemas;
//! 2. restore the newest snapshot (all three stores plus log offsets);
//! 3. replay the WAL tail from the snapshot's offset;
//! 4. only then bind the listener and flip `/readyz` to 200.
//!
//! Under `--engine tantivy` steps 1–3 happen per index inside
//! [`wagon_api::TantivyEngine::open`], which owns a `wagon_snapshot::LocalSnapshotter`
//! and a `wagon_ingest::Wal` + `Writer` for each. Under `--engine mem` they happen
//! in [`recover::recover`] against `MemEngine`'s own dump format. Either way the
//! socket is not bound until the engine is caught up, so `/readyz` is never 200
//! on a half-recovered process.
//!
//! Shutdown is the mirror image: readiness goes red, the listener stops
//! accepting, in-flight requests finish, then a final commit, a final snapshot
//! and exit 0.

pub mod config;
pub mod credtool;
pub mod logging;
pub mod recover;
pub mod seed;
pub mod tls;
pub mod wal;

use anyhow::{Context, Result};
use config::{Config, EngineKind, WalSync};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use wagon_api::{router, AppState, Engine, EngineOptions, MemEngine, NamedQueries, TantivyEngine};
use wal::ServerWal;

/// The engine this process is running, and the pieces only that engine has.
#[derive(Clone)]
pub enum Engines {
    Tantivy(Arc<TantivyEngine>),
    Mem {
        engine: Arc<MemEngine>,
        wal: Arc<ServerWal>,
    },
}

impl Engines {
    pub fn as_engine(&self) -> Arc<dyn Engine> {
        match self {
            Engines::Tantivy(e) => e.clone() as Arc<dyn Engine>,
            Engines::Mem { engine, .. } => engine.clone() as Arc<dyn Engine>,
        }
    }

    pub fn set_ready(&self, ready: bool) {
        match self {
            Engines::Tantivy(e) => e.set_ready(ready),
            Engines::Mem { engine, .. } => engine.set_ready(ready),
        }
    }

    /// One tick of the commit cadence: make writes searchable, and release the
    /// log a published snapshot has made disposable.
    fn commit_tick(&self, sync: bool) {
        match self {
            Engines::Tantivy(e) => {
                e.commit_tick();
                if sync {
                    e.sync_logs();
                }
            }
            Engines::Mem { engine, wal } => {
                engine.commit_all();
                if sync {
                    if let Err(e) = wagon_api::WriteLog::sync(wal.as_ref()) {
                        tracing::warn!(error = %e, "WAL sync failed");
                    }
                }
            }
        }
    }

    /// Commit, sync and take a final snapshot.
    fn finish(&self) {
        match self {
            Engines::Tantivy(e) => e.shutdown(),
            Engines::Mem { engine, wal } => {
                engine.commit_all();
                if let Err(e) = wagon_api::WriteLog::sync(wal.as_ref()) {
                    tracing::error!(error = %e, "final WAL sync failed");
                }
                match engine.snapshot() {
                    Ok(id) => tracing::info!(snapshot = %id, "final snapshot"),
                    Err(e) => tracing::error!(error = %e, "final snapshot failed"),
                }
            }
        }
    }
}

/// Open the audit sink, if one was asked for.
///
/// Opened before anything binds: a path that cannot be written is a server
/// that does not start, rather than one that serves traffic and audits none
/// of it. `-` means stdout, for a deployment whose log pipeline is the audit
/// store.
fn build_audit_log(cfg: &config::Config) -> Result<Option<Arc<wagon_auth::AuditLog>>> {
    let Some(path) = &cfg.audit_log else {
        return Ok(None);
    };
    if path.as_os_str() == "-" {
        tracing::info!("audit log: stdout");
        return Ok(Some(wagon_auth::AuditLog::to_stdout()));
    }
    let log = wagon_auth::AuditLog::to_file(path)
        .with_context(|| format!("opening --audit-log {}", path.display()))?;
    tracing::info!(path = %path.display(), "audit log is on");
    Ok(Some(log))
}

/// Load the credentials file, or run open and say so.
///
/// The warning is deliberately loud and repeated in the readiness log,
/// because the failure it guards against -- a port reachable from somewhere
/// nobody meant it to be -- produces no symptom at all until it does.
fn build_authenticator(
    cfg: &config::Config,
    audit: Option<Arc<wagon_auth::AuditLog>>,
) -> Result<std::sync::Arc<wagon_auth::Authenticator>> {
    let Some(path) = &cfg.auth_file else {
        tracing::warn!(
            "no --auth-file: this server authenticates nobody and permits everything, \
             including deleting every index. Do not expose this port."
        );
        return Ok(wagon_auth::Authenticator::open());
    };
    let creds = wagon_auth::Credentials::load(path).map_err(anyhow::Error::msg)?;
    let auth = wagon_auth::Authenticator::secured_with(creds, cfg.anonymous_roles.clone(), audit)
        .map_err(anyhow::Error::msg)?;
    tracing::info!(
        path = %path.display(),
        anonymous_roles = ?cfg.anonymous_roles,
        "authentication is on"
    );
    Ok(auth)
}

/// Re-read the credentials file on SIGHUP.
///
/// # Why a signal rather than watching the file
///
/// A watcher reacts to writes, and a credentials file is rarely written
/// once: an editor writes a temporary file and renames it, a shell
/// redirection truncates and then fills, a Kubernetes projected secret
/// swaps a symlinked directory. Each produces a different sequence of
/// events on each platform, and several of them include a moment when the
/// path holds a file that is empty or half-written. A watcher must
/// therefore debounce, and a debounce is a guess about how long a write
/// takes. A signal has none of that: it arrives after the file is complete,
/// because the operator or the sidecar sends it then. It needs no new
/// dependency, it is what `nginx`, `haproxy` and `sshd` have always used,
/// and it is already how this process is asked to do anything else.
///
/// The cost is that a Kubernetes secret update does not send one. That is a
/// `kubectl exec -- kill -HUP 1`, or a sidecar that watches the mount and
/// signals -- both of which put the debouncing in the place that knows how
/// the file is written.
///
/// A reload that fails changes nothing and says so at `error`. It does not
/// stop the server: a node still serving with last week's credentials is
/// better than a node that has stopped, and much better than one with none.
#[cfg(unix)]
fn spawn_reload_listener(
    cfg: &Config,
    auth: Arc<wagon_auth::Authenticator>,
) -> Option<JoinHandle<()>> {
    let path = cfg.auth_file.clone()?;
    use tokio::signal::unix::{signal, SignalKind};
    let mut hup = match signal(SignalKind::hangup()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "cannot listen for SIGHUP; credentials will not reload");
            return None;
        }
    };
    tracing::info!(
        path = %path.display(),
        "SIGHUP re-reads the credentials file"
    );
    Some(tokio::spawn(async move {
        while hup.recv().await.is_some() {
            let auth = auth.clone();
            let path = path.clone();
            // Reading and hashing nothing, but the file read is blocking and
            // this task also owns the signal stream.
            let done = tokio::task::spawn_blocking(move || auth.reload(&path)).await;
            match done {
                Ok(Ok(r)) => tracing::info!(
                    users = r.users,
                    api_keys = r.api_keys,
                    roles = r.roles,
                    "credentials reloaded on SIGHUP"
                ),
                Ok(Err(e)) => tracing::error!(
                    error = %e,
                    "SIGHUP: the credentials file was NOT reloaded. The credentials \
                     that were in force before this signal are still in force; fix \
                     the file and send SIGHUP again"
                ),
                Err(e) => tracing::error!(error = %e, "the credentials reload task failed"),
            }
        }
    }))
}

#[cfg(not(unix))]
fn spawn_reload_listener(
    _cfg: &Config,
    _auth: Arc<wagon_auth::Authenticator>,
) -> Option<JoinHandle<()>> {
    None
}

/// A running server, with the pieces shutdown needs.
pub struct Running {
    pub addr: SocketAddr,
    /// The socket transport, when `--socket-addr` asked for one. `addr` on
    /// it is what it actually bound, which is what a test asking for port 0
    /// needs.
    pub socket: Option<wagon_api::SocketServer>,
    pub engines: Engines,
    /// Who may do what, and the credential set a SIGHUP replaces. Exposed so
    /// an embedder -- and the tests -- can reload without a signal.
    pub auth: Arc<wagon_auth::Authenticator>,
    pub recovered: recover::Recovered,
    shutdown: tokio::sync::oneshot::Sender<()>,
    server: JoinHandle<std::io::Result<()>>,
    timers: Vec<JoinHandle<()>>,
    replicas: Arc<wagon_api::replicate::Replicas>,
    grace: Duration,
    /// How long requests have to finish once the listeners have closed.
    pub close_within: Duration,
}

impl Running {
    /// The engine behind the router, for tests and embedders.
    pub fn engine(&self) -> Arc<dyn Engine> {
        self.engines.as_engine()
    }
}

/// Recover, then bind and serve. Returns once the socket is listening; the
/// engine is already caught up, so `/readyz` is green from the first request.
pub async fn start(cfg: Config) -> Result<Running> {
    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("creating data dir {}", cfg.data_dir.display()))?;

    // Recovery is synchronous and can take a while: it restores a snapshot and
    // replays a log. It runs before anything binds.
    let (engines, recovered) = {
        let cfg = cfg.clone();
        tokio::task::spawn_blocking(move || boot(&cfg))
            .await
            .context("recovery task")?
            .context("recovery")?
    };

    if let Some(path) = &cfg.seed {
        let engine = engines.as_engine();
        let path = path.clone();
        let into = cfg.seed_index.clone();
        tokio::task::spawn_blocking(move || seed::load(engine.as_ref(), &path, into.as_deref()))
            .await
            .context("seed task")?
            .context("loading seed corpus")?;
    }

    // Caught up. Serve.
    engines.set_ready(true);

    let queries = Arc::new(
        NamedQueries::with_file(cfg.data_dir.join("named_queries.json"))
            .context("loading named queries")?,
    );
    let audit = build_audit_log(&cfg)?;
    let auth = build_authenticator(&cfg, audit)?;
    let limiter = if cfg.rate_limit_rps == 0 {
        wagon_api::ratelimit::RateLimiter::off()
    } else {
        let burst = cfg.rate_limit_burst.unwrap_or(cfg.rate_limit_rps);
        tracing::info!(rps = cfg.rate_limit_rps, burst, "rate limiting is on");
        wagon_api::ratelimit::RateLimiter::new(cfg.rate_limit_rps, burst)
    };
    let state = AppState::new(engines.as_engine())
        .with_queries(queries)
        .with_auth(auth.clone())
        .with_rate_limit(limiter)
        .with_limits(cfg.limits())
        .with_default_timeout_ms(cfg.search_timeout_ms);
    let replicas = state.replicas.clone();
    wagon_api::replicate::start(&state);
    let app = router(state);
    // Cloned, not rebuilt. The socket transport serves this very router --
    // the same guard, the same rate limiter, the same cost limits. A second
    // router built from the same state would be a second place for a layer
    // to go missing, and the layer that went missing would be the guard.
    let socket_app = app.clone();

    // The TLS config is built before anything binds, so a bad certificate is
    // a server that does not start rather than one that accepts connections
    // and fails every handshake.
    let tls = match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(cert), Some(key)) => {
            let client_auth = cfg.tls_client_auth.unwrap_or(config::ClientAuth::Required);
            if let Some(ca) = &cfg.tls_client_ca {
                tracing::info!(
                    bundle = %ca.display(),
                    mode = ?client_auth,
                    "client certificates are checked at the handshake"
                );
            }
            Some(tls::load_with_client_auth(
                cert,
                key,
                cfg.tls_client_ca.as_deref(),
                client_auth,
            )?)
        }
        _ => None,
    };

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let grace = Duration::from_millis(cfg.shutdown_grace_ms);

    let (addr, server) = match tls {
        None => {
            let listener = tokio::net::TcpListener::bind(&cfg.addr)
                .await
                .with_context(|| format!("binding {}", cfg.addr))?;
            let addr = listener.local_addr()?;
            // Nagle's algorithm off, for the reason set out where the
            // peer client sets the same thing: it delays a small write
            // waiting for a larger one that, for a search response, never
            // comes. Like that one it is unmeasurable from here -- over
            // loopback there is no delayed acknowledgement to wait on --
            // and it is set because the clients that matter are not on
            // this machine.
            //
            // `tap_io` rather than a wrapper type, because the only thing
            // wanted here is one call on each accepted socket.
            let listener = {
                use axum::serve::ListenerExt;
                listener.tap_io(|stream| {
                    if let Err(e) = stream.set_nodelay(true) {
                        tracing::warn!(error = %e, "could not disable Nagle on an accepted connection");
                    }
                })
            };
            // `into_make_service_with_connect_info` rather than the plain
            // service: without it the peer address never reaches a handler,
            // and an unauthenticated caller has nothing to be rate limited
            // by.
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await
            });
            (addr, server)
        }
        Some(config) => {
            // Bound here rather than inside axum-server so that `--addr
            // 127.0.0.1:0` still reports the port it actually got, which is
            // what the tests and anything reading the startup line need.
            let listener = std::net::TcpListener::bind(&cfg.addr)
                .with_context(|| format!("binding {}", cfg.addr))?;
            let addr = listener.local_addr()?;
            listener
                .set_nonblocking(true)
                .context("putting the listener in non-blocking mode")?;

            let handle = axum_server::Handle::new();
            // The handshake happens in each connection's own task, so a
            // client that opens a socket and then says nothing stalls itself
            // and not the accept loop.
            let shutdown = handle.clone();
            tokio::spawn(async move {
                let _ = rx.await;
                // How long to wait is `Running::shutdown`'s to say. With a
                // limit of its own here, and that the grace that has passed
                // by now, requests were cut off in the middle.
                shutdown.graceful_shutdown(None);
            });
            let server = tokio::spawn(async move {
                axum_server::from_tcp(listener)
                    // The same Nagle setting the plain listener gets, and
                    // it matters more here, not less: a TLS handshake is
                    // several small round trips, every one of them a
                    // candidate for the delay.
                    //
                    // `from_tcp_rustls` would build this acceptor itself,
                    // over the default inner acceptor, which does not set
                    // it. Spelling the acceptor out is the only way to put
                    // `NoDelayAcceptor` underneath the TLS one.
                    .acceptor(
                        axum_server::tls_rustls::RustlsAcceptor::new(
                            axum_server::tls_rustls::RustlsConfig::from_config(config),
                        )
                        .acceptor(axum_server::accept::NoDelayAcceptor::new()),
                    )
                    .handle(handle)
                    .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>())
                    .await
            });
            (addr, server)
        }
    };

    // Bound after the HTTP listener and before the timers, so a port
    // already in use is a server that does not start rather than one that
    // serves HTTP and silently has no socket transport.
    let socket = match &cfg.socket_addr {
        Some(addr) => Some(
            wagon_api::spawn_socket_listener(addr, cfg.socket_options(), socket_app)
                .await
                .with_context(|| format!("binding the socket transport on {addr}"))?,
        ),
        None => None,
    };

    let mut timers = Vec::new();
    timers.push(spawn_commit_timer(&cfg, engines.clone()));
    // Not a timer, but it is aborted on shutdown with them.
    if let Some(h) = spawn_reload_listener(&cfg, auth.clone()) {
        timers.push(h);
    }
    if let Engines::Mem { .. } = &engines {
        if cfg.snapshot_interval_s > 0 {
            timers.push(spawn_snapshot_timer(&cfg, engines.clone()));
        }
    }

    tracing::info!(
        %addr,
        engine = ?cfg.engine,
        data_dir = %cfg.data_dir.display(),
        tls = cfg.tls_cert.is_some(),
        "wagond listening"
    );

    Ok(Running {
        addr,
        socket,
        engines,
        auth,
        recovered,
        shutdown: tx,
        server,
        timers,
        replicas,
        grace,
        close_within: wagon_api::socket::CLOSE_WITHIN,
    })
}

/// Build the engine and bring it up to date. Blocking.
fn boot(cfg: &Config) -> Result<(Engines, recover::Recovered)> {
    match cfg.engine {
        EngineKind::Tantivy => {
            let engine = TantivyEngine::open(EngineOptions {
                data_dir: cfg.data_dir.clone(),
                wal_sync: cfg.wal_sync.into(),
                index_durability: cfg.index_sync.into(),
                wal_segment_bytes: cfg.wal_segment_bytes,
                // Not optional in a long-running deployment: `wagon-ingest` only
                // retires WAL segments at the last *published snapshot*, so an
                // index that never snapshots never releases log.
                snapshot_interval: (cfg.snapshot_interval_s > 0)
                    .then(|| Duration::from_secs(cfg.snapshot_interval_s)),
                snapshot_retain: cfg.snapshot_retain,
                object_replication: cfg.replication_repo.clone().map(|repo| {
                    wagon_api::tantivy_engine::ObjectReplication {
                        repo,
                        publish_every: Duration::from_secs(cfg.publish_interval_s.max(1)),
                        poll_every: Duration::from_secs(cfg.poll_interval_s.max(1)),
                    }
                }),
                cursor_secret: cfg.cursor_secret.clone(),
                search_threads: match cfg.search_threads {
                    0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
                    n => n,
                },
                writer_threads: match cfg.writer_threads {
                    0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
                    n => n,
                },
                doc_cache_entries: match cfg.doc_cache_entries {
                    0 => None,
                    n => Some(n),
                },
                doc_cache_bytes: match cfg.doc_cache_bytes {
                    0 => None,
                    n => Some(n),
                },
                writer_heap_bytes: match cfg.writer_heap_mb {
                    // Leave the engine's own default in place.
                    0 => wagon_api::EngineOptions::default().writer_heap_bytes,
                    mb => mb * 1024 * 1024,
                },
                write_streams: match cfg.write_streams {
                    0 => std::thread::available_parallelism().map_or(1, |n| n.get()),
                    n => n,
                },
                kafka_brokers: cfg.kafka_brokers.clone(),
                kafka_topic_prefix: cfg.kafka_topic_prefix.clone(),
                role: if cfg.follower {
                    wagon_api::tantivy_engine::Role::Follower
                } else {
                    wagon_api::tantivy_engine::Role::Leader
                },
                node_id: cfg.node_id(),
                // Checked by `cfg.check()` before the server starts, so this
                // cannot be the first place a malformed --peer is noticed.
                peers: cfg.peer_map().unwrap_or_default(),
                ..EngineOptions::default()
            })
            .context("opening the index directory")?;
            let recovered = engine.recovered().into();
            let engine = Arc::new(engine);
            // Started after the engine is in an `Arc`, because the loops
            // hold a `Weak` to it so that dropping the engine stops them.
            // A no-op unless `--replication-repo` names one.
            engine.start_object_replication();
            Ok((Engines::Tantivy(engine), recovered))
        }
        EngineKind::Mem => {
            let wal = Arc::new(
                ServerWal::open(&cfg.data_dir, cfg.wal_sync, cfg.wal_segment_bytes)
                    .with_context(|| format!("opening WAL in {}", cfg.data_dir.display()))?,
            );
            // Not ready: recovery has not run yet.
            let engine = Arc::new(
                MemEngine::new()
                    .with_log(wal.clone())
                    .with_data_dir(&cfg.data_dir)
                    .with_auto_commit(false)
                    .with_ready(false),
            );
            let recovered = recover::recover(&engine, &wal, &cfg.data_dir).context("recovery")?;
            Ok((Engines::Mem { engine, wal }, recovered))
        }
    }
}

/// Commit on a cadence, so writes become searchable without every caller asking
/// for `?refresh=true`. Also where `--wal-sync interval` does its fsync.
fn spawn_commit_timer(cfg: &Config, engines: Engines) -> JoinHandle<()> {
    let every = Duration::from_millis(cfg.commit_interval_ms.max(1));
    let sync = cfg.wal_sync == WalSync::Interval;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let engines = engines.clone();
            let _ = tokio::task::spawn_blocking(move || engines.commit_tick(sync)).await;
        }
    })
}

/// Periodic snapshots for `--engine mem`. The Tantivy engine runs
/// `wagon_snapshot::SnapshotScheduler` per index instead, because a snapshot has
/// to be taken under that index's apply gate.
fn spawn_snapshot_timer(cfg: &Config, engines: Engines) -> JoinHandle<()> {
    let every = Duration::from_secs(cfg.snapshot_interval_s);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let engine = engines.as_engine();
            let _ = tokio::task::spawn_blocking(move || match engine.snapshot() {
                Ok(id) => tracing::info!(snapshot = %id, "snapshot taken"),
                Err(e) => tracing::error!(error = %e, "snapshot failed"),
            })
            .await;
        }
    })
}

impl Running {
    /// Stop accepting, let in-flight requests finish, commit, snapshot.
    pub async fn shutdown(self) -> Result<()> {
        tracing::info!("shutting down");

        // Readiness goes red first: a load balancer should stop sending here
        // before the socket closes.
        self.engines.set_ready(false);
        if !self.grace.is_zero() {
            tokio::time::sleep(self.grace).await;
        }

        // Both listeners stop accepting at the same moment, and both let
        // what they already took finish.
        let _ = self.shutdown.send(());
        let mut server = self.server;
        let served = async {
            // A client that sends half a request, or does not read its answer,
            // never finishes. Waiting for it is waiting to be killed, without
            // the commit and the snapshot below.
            match tokio::time::timeout(self.close_within, &mut server).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(e))) => tracing::error!(error = %e, "server exited with an error"),
                Ok(Err(e)) => tracing::error!(error = %e, "server task failed"),
                Err(_) => {
                    tracing::warn!("connections did not finish in time; leaving them");
                    server.abort();
                }
            }
        };
        let framed = async {
            if let Some(socket) = self.socket {
                socket.shutdown().await;
            }
        };
        tokio::join!(served, framed);
        for t in self.timers {
            t.abort();
        }
        self.replicas.stop();

        let engines = self.engines.clone();
        tokio::task::spawn_blocking(move || engines.finish())
            .await
            .context("shutdown task")?;

        tracing::info!("stopped");
        Ok(())
    }
}

/// Serve until SIGTERM or Ctrl-C, then shut down cleanly.
pub async fn run(cfg: Config) -> Result<()> {
    let running = start(cfg).await?;
    wait_for_signal().await;
    running.shutdown().await
}

/// SIGTERM is what Kubernetes sends; Ctrl-C is what a developer sends.
pub async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "cannot listen for SIGTERM");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = term.recv() => tracing::info!("SIGTERM"),
            _ = tokio::signal::ctrl_c() => tracing::info!("interrupt"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
