//! `wagond` — the Wagon server.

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
use std::path::Path;
use wagon_core::former_name;
use wagon_server::{config::Config, credtool, logging, run};

/// Where the container image keeps its data, and where it did up to 1.7.
const IMAGE_DATA_DIR: &str = "/var/lib/wagon";
const OLD_IMAGE_DATA_DIR: &str = "/var/lib/kaus";

/// Why this must not start, if a volume is still mounted at the old path.
///
/// The image's data directory moved with the project's name. A volume mounted
/// where it used to be would be ignored, and the server would come up healthy
/// and empty, which looks exactly like having lost everything.
fn data_left_behind(data_dir: &Path, current: &str, old: &str) -> Option<String> {
    let has_files = |p: &Path| std::fs::read_dir(p).is_ok_and(|mut d| d.next().is_some());
    (data_dir == Path::new(current) && !has_files(data_dir) && has_files(Path::new(old))).then(
        || {
            format!(
                "{old} holds data and {current} is empty. The data directory moved when \
                 Kaus became Wagon: mount the same volume at {current}, or start with \
                 --data-dir {old}"
            )
        },
    )
}

fn main() -> Result<()> {
    // Before the runtime exists, because it starts threads.
    let old_env = former_name::adopt_old_env();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(start(&old_env))
}

async fn start(old_env: &[String]) -> Result<()> {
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
        eprintln!("wagond: {why}");
        std::process::exit(2);
    }
    if let Some(why) = data_left_behind(&cfg.data_dir, IMAGE_DATA_DIR, OLD_IMAGE_DATA_DIR) {
        eprintln!("wagond: {why}");
        std::process::exit(2);
    }
    logging::init(&cfg);
    if let Some(warning) = former_name::old_env_warning(old_env) {
        tracing::warn!("{warning}");
    }

    if let Err(e) = run(cfg).await {
        tracing::error!(error = %e, "wagond failed");
        return Err(e);
    }
    // Kubernetes reads the exit code: a clean SIGTERM must be a 0.
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::data_left_behind;

    #[test]
    fn a_volume_at_the_old_path_stops_the_server_and_nothing_else_does() {
        let root = tempfile::tempdir().expect("tempdir");
        let (old, new) = (root.path().join("old"), root.path().join("new"));
        let check = || {
            data_left_behind(
                &new,
                new.to_str().expect("utf-8"),
                old.to_str().expect("utf-8"),
            )
        };
        assert!(check().is_none(), "a fresh install");

        std::fs::create_dir_all(&old).expect("mkdir");
        std::fs::write(old.join("schemas"), "x").expect("write");
        assert!(check().is_some(), "data only at the old path");
        assert!(
            data_left_behind(&old, new.to_str().expect("utf-8"), "unused").is_none(),
            "--data-dir names the old path"
        );

        std::fs::create_dir_all(&new).expect("mkdir");
        std::fs::write(new.join("schemas"), "x").expect("write");
        assert!(check().is_none(), "the new path is in use");
    }
}
