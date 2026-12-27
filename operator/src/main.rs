//! `wagon-operator` — a Kubernetes operator for Wagon.
//!
//! Run it in-cluster to reconcile `WagonCluster` resources, or run it with
//! `--emit-crd` to print the CustomResourceDefinition to stdout (which is how
//! `operator/crds/` is generated — see `make-crd` in the README).

mod controller;
mod crd;
mod failover;
mod leader;
mod observe;
mod resources;
mod tls;
mod wagond;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::{prelude::*, EnvFilter};

#[derive(Parser, Debug)]
#[command(
    name = "wagon-operator",
    version,
    about = "Kubernetes operator for Wagon: reconciles WagonCluster into a StatefulSet, Services and a ConfigMap."
)]
struct Args {
    /// Print the WagonCluster CRD as YAML to stdout and exit. Does not talk to a
    /// cluster.
    #[arg(long)]
    emit_crd: bool,

    /// Watch a single namespace. Omit to watch the whole cluster, which needs
    /// the ClusterRole in operator/deploy/rbac.yaml.
    #[arg(long, env = "WAGON_OPERATOR_NAMESPACE")]
    namespace: Option<String>,

    /// `text` or `json`.
    #[arg(long, env = "WAGON_OPERATOR_LOG_FORMAT", default_value = "json")]
    log_format: String,

    /// Tracing filter, e.g. `info` or `wagon_operator=debug,kube=info`.
    #[arg(long, env = "WAGON_OPERATOR_LOG_LEVEL", default_value = "info")]
    log_level: String,

    /// Address for the operator's own `/healthz`, `/readyz` and `/metrics`.
    #[arg(
        long,
        env = "WAGON_OPERATOR_PROBE_ADDR",
        default_value = "0.0.0.0:9090"
    )]
    probe_addr: SocketAddr,

    /// Skip leader election. Only for running against a cluster from a laptop,
    /// where taking the production lease would stop the real operator working.
    #[arg(long, env = "WAGON_OPERATOR_NO_LEADER_ELECTION")]
    no_leader_election: bool,

    /// Name of the Lease used for leader election.
    #[arg(
        long,
        env = "WAGON_OPERATOR_LEASE_NAME",
        default_value = "wagon-operator"
    )]
    lease_name: String,

    /// Namespace holding that Lease. Defaults to the operator's own namespace,
    /// which in-cluster comes from the ServiceAccount token.
    #[arg(long, env = "WAGON_OPERATOR_LEASE_NAMESPACE")]
    lease_namespace: Option<String>,

    /// This replica's name in the Lease. In-cluster, set it from the downward
    /// API; the pod's hostname is the fallback and is the same thing.
    #[arg(long, env = "POD_NAME")]
    pod_name: Option<String>,
}

/// Read `KAUS_OPERATOR_*`, from a manifest written before the rename, under
/// the current names. Returns the ones used.
fn adopt_old_env() -> Vec<String> {
    let old: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| k.starts_with("KAUS_OPERATOR_"))
        .collect();
    let mut used = Vec::new();
    for (name, value) in old {
        let current = name.replacen("KAUS_", "WAGON_", 1);
        if std::env::var_os(&current).is_none() {
            std::env::set_var(current, value);
            used.push(name);
        }
    }
    used
}

fn main() -> Result<()> {
    // Before the runtime exists, because it starts threads, and changing the
    // environment is only sound while there is one.
    let old_env = adopt_old_env();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(start(&old_env))
}

async fn start(old_env: &[String]) -> Result<()> {
    let args = Args::parse();

    if args.emit_crd {
        // No tracing, no client: this must be usable in a build step and its
        // stdout must be valid YAML and nothing else.
        print!("{}", crd::crd_yaml()?);
        return Ok(());
    }

    init_tracing(&args)?;
    if !old_env.is_empty() {
        tracing::warn!(
            "reading {} under the old name; KAUS_OPERATOR_* is WAGON_OPERATOR_* now",
            old_env.join(", ")
        );
    }

    let metrics = observe::Metrics::new();

    // The probe listener comes up before anything that can block, so a pod
    // that is waiting for a lease — or stuck trying to reach the API server —
    // still answers `/healthz` and still reports `/readyz` as not ready. A
    // listener started after the wait would turn "standing by correctly" into
    // a CrashLoopBackOff on the startup probe.
    let (stop_probes, probes_stopped) = tokio::sync::oneshot::channel::<()>();
    observe::serve(args.probe_addr, metrics.clone(), async {
        let _ = probes_stopped.await;
    })
    .await
    .with_context(|| format!("binding the probe listener on {}", args.probe_addr))?;

    // Two ways this process stops reconciling: someone sent it a signal, or it
    // no longer holds the lease. They are the same event as far as the
    // controller is concerned — stop cleanly — so they share one channel.
    let (stop_controller, controller_stopped) = tokio::sync::oneshot::channel::<()>();

    let election = if args.no_leader_election {
        warn!("leader election is off; a second replica would reconcile the same objects");
        metrics
            .leader
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Without a lease there is nothing to lose, so only a signal stops us.
        tokio::spawn(async move {
            await_signal().await;
            let _ = stop_controller.send(());
        });
        None
    } else {
        Some(acquire_lease(&args, metrics.clone(), stop_controller).await?)
    };

    let result = controller::run(args.namespace.clone(), metrics.clone(), async {
        let _ = controller_stopped.await;
    })
    .await;

    if let Some(election) = election {
        election.release().await;
    }
    let _ = stop_probes.send(());
    result
}

/// Block until this process holds the lease, then keep renewing it in the
/// background. Returns the election so the caller can release it on the way
/// out.
async fn acquire_lease(
    args: &Args,
    metrics: Arc<observe::Metrics>,
    stop: tokio::sync::oneshot::Sender<()>,
) -> Result<leader::Election> {
    let client = kube::Client::try_default()
        .await
        .context("building a Kubernetes client for leader election")?;

    let namespace = args
        .lease_namespace
        .clone()
        .unwrap_or_else(|| client.default_namespace().to_string());

    let pod_name = args
        .pod_name
        .clone()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "wagon-operator".to_string());
    let identity = leader::Election::identity_for(&pod_name, k8s_openapi::jiff::Timestamp::now());

    let election = leader::Election::new(client, &namespace, &args.lease_name, identity);
    info!(
        lease = %args.lease_name,
        namespace = %namespace,
        identity = %election.identity(),
        "contending for leadership"
    );
    election
        .acquire(&metrics)
        .await
        .context("acquiring the leader-election Lease")?;
    metrics
        .leader
        .store(true, std::sync::atomic::Ordering::Relaxed);

    let renewing = election.clone();
    tokio::spawn(async move {
        let reason = tokio::select! {
            lost = renewing.keep(metrics) => lost,
            () = await_signal() => "a shutdown signal".to_string(),
        };
        warn!(reason = %reason, "stopping the controller");
        let _ = stop.send(());
    });

    Ok(election)
}

/// SIGTERM or SIGINT. SIGTERM is what Kubernetes sends; SIGINT is what a
/// developer sends with Ctrl-C.
async fn await_signal() {
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(e) => {
                    warn!(error = %e, "cannot listen for SIGTERM");
                    return std::future::pending().await;
                }
            };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn init_tracing(args: &Args) -> Result<()> {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&args.log_level));
    let registry = tracing_subscriber::registry().with(filter);
    match args.log_format.as_str() {
        "text" => registry.with(tracing_subscriber::fmt::layer()).init(),
        "json" => registry
            .with(tracing_subscriber::fmt::layer().json().flatten_event(true))
            .init(),
        other => anyhow::bail!("unknown --log-format {other:?}, expected text or json"),
    }
    Ok(())
}
