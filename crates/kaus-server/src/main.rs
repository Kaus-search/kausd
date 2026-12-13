//! `kausd` — the Kaus server.

/// jemalloc, so freed memory goes back to the operating system.
///
/// The default allocator keeps freed small allocations on per-size-class free
/// lists forever. Indexing frees a great deal: every document is parsed into a
/// tree, converted, and dropped. Under the system allocator a 2M-document load
/// left 5.5 GB of such pages dirty-then-swapped, so the process looked several
/// times larger than the data it held. `dirty_decay_ms`/`muzzy_decay_ms` make
/// jemalloc hand pages back a second after they fall idle.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(not(target_env = "msvc"))]
#[allow(non_upper_case_globals)]
#[export_name = "malloc_conf"]
pub static malloc_conf: &[u8] = b"dirty_decay_ms:1000,muzzy_decay_ms:1000\0";

use anyhow::Result;
use clap::Parser;
use kaus_server::{config::Config, credtool, logging, run};

#[tokio::main]
async fn main() -> Result<()> {
    // Two subcommands, checked before the flags are parsed because they take
    // none of them and exist only to help write a credentials file.
    let argv: Vec<String> = std::env::args().collect();
    match argv.get(1).map(String::as_str) {
        Some("hash-password") => {
            let code = credtool::hash_password(&argv[2..]);
            std::process::exit(if code == std::process::ExitCode::SUCCESS {
                0
            } else {
                1
            });
        }
        Some("generate-api-key") => {
            let code = credtool::generate_api_key(&argv[2..]);
            std::process::exit(if code == std::process::ExitCode::SUCCESS {
                0
            } else {
                1
            });
        }
        _ => {}
    }

    let cfg = Config::parse();
    if let Err(why) = cfg.check() {
        eprintln!("kausd: {why}");
        std::process::exit(2);
    }
    logging::init(&cfg);

    if let Err(e) = run(cfg).await {
        tracing::error!(error = %e, "kausd failed");
        return Err(e);
    }
    // Kubernetes reads the exit code: a clean SIGTERM must be a 0.
    std::process::exit(0);
}
