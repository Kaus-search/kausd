//! `kaus-operator` — a Kubernetes operator for Kaus.
//!
//! Run it in-cluster to reconcile `KausCluster` resources, or run it with
//! `--emit-crd` to print the CustomResourceDefinition to stdout (which is how
//! `operator/crds/` is generated — see `make-crd` in the README).

mod controller;
mod crd;
mod resources;

use anyhow::Result;
use clap::Parser;
use tracing_subscriber::{prelude::*, EnvFilter};

#[derive(Parser, Debug)]
#[command(
    name = "kaus-operator",
    version,
    about = "Kubernetes operator for Kaus: reconciles KausCluster into a StatefulSet, Services and a ConfigMap."
)]
struct Args {
    /// Print the KausCluster CRD as YAML to stdout and exit. Does not talk to a
    /// cluster.
    #[arg(long)]
    emit_crd: bool,

    /// Watch a single namespace. Omit to watch the whole cluster, which needs
    /// the ClusterRole in operator/deploy/rbac.yaml.
    #[arg(long, env = "KAUS_OPERATOR_NAMESPACE")]
    namespace: Option<String>,

    /// `text` or `json`.
    #[arg(long, env = "KAUS_OPERATOR_LOG_FORMAT", default_value = "json")]
    log_format: String,

    /// Tracing filter, e.g. `info` or `kaus_operator=debug,kube=info`.
    #[arg(long, env = "KAUS_OPERATOR_LOG_LEVEL", default_value = "info")]
    log_level: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    if args.emit_crd {
        // No tracing, no client: this must be usable in a build step and its
        // stdout must be valid YAML and nothing else.
        print!("{}", crd::crd_yaml()?);
        return Ok(());
    }

    init_tracing(&args)?;
    controller::run(args.namespace).await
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
