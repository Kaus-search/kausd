//! `kausd` — the Kaus server.

use anyhow::Result;
use clap::Parser;
use kaus_server::{config::Config, logging, run};

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = Config::parse();
    logging::init(&cfg);

    if let Err(e) = run(cfg).await {
        tracing::error!(error = %e, "kausd failed");
        return Err(e);
    }
    // Kubernetes reads the exit code: a clean SIGTERM must be a 0.
    std::process::exit(0);
}
