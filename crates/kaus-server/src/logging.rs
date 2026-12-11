//! tracing-subscriber setup: a readable format for a terminal, line-delimited
//! JSON for a container log pipeline.

use crate::config::{Config, LogFormat};
use tracing_subscriber::EnvFilter;

/// Install the global subscriber. Safe to call more than once: a second call is
/// a no-op, which keeps tests that boot several servers honest.
pub fn init(cfg: &Config) {
    // `--log-level` takes a full filter directive, so
    // `--log-level info,kaus_api=debug` works. RUST_LOG still wins when set.
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(&cfg.log_level))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    let installed = match cfg.log_format {
        LogFormat::Json => builder.json().flatten_event(true).try_init(),
        LogFormat::Text => builder.try_init(),
    };
    if installed.is_err() {
        tracing::debug!("tracing subscriber already installed");
    }
}
