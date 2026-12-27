//! tracing-subscriber setup: a readable format for a terminal, line-delimited
//! JSON for a container log pipeline.
//!
//! The filter sits behind a reload layer so it can be changed on a running
//! server through `PUT /v1/_logging`. The level you pick at boot is chosen
//! before you know what you will need to see, and raising it by restarting
//! costs an index reopen, a log replay and a cold set of readers -- at the
//! moment something is already wrong, and usually destroying the evidence.

use crate::config::{Config, LogFormat};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{reload, EnvFilter};

/// Install the global subscriber. Safe to call more than once: a second call
/// is a no-op, which keeps tests that boot several servers honest.
pub fn init(cfg: &Config) {
    // `--log-level` takes a full filter directive, so
    // `--log-level info,wagon_api=debug` works. RUST_LOG still wins when set.
    let chosen = std::env::var("RUST_LOG").unwrap_or_else(|_| cfg.log_level.clone());
    let filter = EnvFilter::try_new(&chosen).unwrap_or_else(|_| EnvFilter::new("info"));
    let in_force = filter.to_string();

    // `with_env_filter` takes a filter, not a layer, so the subscriber is
    // composed by hand instead. That is what makes the filter swappable.
    let (layer, handle) = reload::Layer::new(filter);
    let registry = tracing_subscriber::registry().with(layer);

    let installed = match cfg.log_format {
        LogFormat::Json => registry
            .with(tracing_subscriber::fmt::layer().json().flatten_event(true))
            .try_init(),
        LogFormat::Text => registry.with(tracing_subscriber::fmt::layer()).try_init(),
    };

    match installed {
        Ok(()) => {
            // Only the subscriber that actually got installed hands its handle
            // over. Otherwise a second server in the same process would offer
            // a reload handle for a subscriber nothing is logging through, and
            // the endpoint would report changes that did nothing.
            wagon_api::log_control::install(
                in_force,
                Box::new(move |directive: &str| {
                    // Checked, then parsed, then swapped, so neither a typo
                    // nor a parse failure can leave the subscriber silent.
                    validate(directive)?;
                    let next = EnvFilter::try_new(directive).map_err(|e| e.to_string())?;
                    handle.reload(next).map_err(|e| e.to_string())
                }),
            );
        }
        Err(_) => tracing::debug!("tracing subscriber already installed"),
    }
}

/// Levels `EnvFilter` understands.
const LEVELS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "off"];

/// Check a directive before handing it to `EnvFilter`, which is too forgiving
/// to be safe here.
///
/// `EnvFilter` reads an unrecognised bare word as a *target name*, not as a
/// mistake. So `PUT {"level": "ifno"}` is accepted and quietly means "enable
/// the target `ifno` at trace, and nothing else" -- the server goes almost
/// silent. That is a bad outcome anywhere and a terrible one here, because
/// this endpoint exists to be used mid-incident, under time pressure, by
/// someone who will read the 200 as "done" and then wonder where the logs
/// went.
///
/// So a bare directive must be a level. Enabling one target wholesale is still
/// available, spelled explicitly: `wagon_api=trace`.
///
/// Only the runtime endpoint is strict. `--log-level` and `RUST_LOG` keep
/// plain `EnvFilter` semantics, because tightening those would reject
/// filters that existing deployments are already running with.
fn validate(directive: &str) -> Result<(), String> {
    if directive.trim().is_empty() {
        return Err("empty log filter".to_string());
    }

    for part in directive.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty directive in {directive:?}"));
        }
        if part.chars().any(char::is_whitespace) {
            return Err(format!(
                "{part:?} contains a space; directives are comma-separated, as in \"info,wagon_api=debug\""
            ));
        }

        match part.rsplit_once('=') {
            // `target=level`: the level must be one.
            Some((target, level)) => {
                if target.is_empty() {
                    return Err(format!("{part:?} has no target before the ="));
                }
                if !LEVELS.contains(&level.to_ascii_lowercase().as_str()) {
                    return Err(format!(
                        "{level:?} is not a level; expected one of {}",
                        LEVELS.join(", ")
                    ));
                }
            }
            // A bare word. `EnvFilter` would take it as a target; we do not,
            // because that is how a typo turns into silence.
            None => {
                if !LEVELS.contains(&part.to_ascii_lowercase().as_str()) {
                    return Err(format!(
                        "{part:?} is not a level; expected one of {}, or a target such as \"wagon_api=debug\"",
                        LEVELS.join(", ")
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate;

    #[test]
    fn plain_levels_and_targeted_filters_are_accepted() {
        for ok in [
            "info",
            "DEBUG",
            "off",
            "info,wagon_api=debug",
            "warn,wagon_api::routes=trace,wagon_docstore=info",
        ] {
            assert!(validate(ok).is_ok(), "{ok:?} should be accepted");
        }
    }

    #[test]
    fn a_typo_is_rejected_rather_than_read_as_a_target() {
        // The whole point: EnvFilter accepts every one of these and goes
        // quiet. Each must come back as an error instead.
        for bad in ["ifno", "not a level!!", "infoo", "debug,waarn", ""] {
            assert!(validate(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn the_error_says_what_to_write_instead() {
        let e = validate("ifno").unwrap_err();
        assert!(e.contains("is not a level"), "{e}");
        assert!(e.contains("wagon_api=debug"), "{e}");
    }

    #[test]
    fn an_empty_or_targetless_directive_is_rejected() {
        assert!(validate("info,").is_err());
        assert!(validate("=debug").is_err());
    }
}
