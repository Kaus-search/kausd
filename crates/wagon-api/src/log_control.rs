//! Changing the log level on a running server.
//!
//! A level set at boot is the wrong level by definition: you choose it before
//! you know what you will need to see. Raising it the usual way means a
//! restart, and a restart here is not cheap -- the replica reopens its index,
//! replays whatever the log holds since the last snapshot, and warms its
//! readers again. That happens precisely when something is wrong, which is
//! precisely when you least want to disturb it. Worse, a restart often
//! destroys the thing you were trying to observe.
//!
//! So the filter is held behind a reload handle and can be swapped in place.
//!
//! The handle itself lives in the binary, which owns the subscriber. This
//! module is only the seam: the server installs a closure, the route calls it.
//! That keeps `tracing-subscriber` out of this crate and leaves the API
//! testable without a global subscriber, which no test can install twice.

use std::sync::{Mutex, OnceLock};

/// Applies a filter directive, or explains why it is not one.
pub type Applier = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

static APPLIER: OnceLock<Applier> = OnceLock::new();
static CURRENT: Mutex<Option<String>> = Mutex::new(None);

/// What went wrong changing the level.
#[derive(Debug, PartialEq, Eq)]
pub enum LogControlError {
    /// No subscriber installed one. Tests, mostly; in the binary this cannot
    /// happen, because logging is set up before the router exists.
    Unavailable,
    /// The directive is not a filter. Carries the parser's own words, which
    /// say which part it choked on.
    Invalid(String),
}

/// Hand the API a way to change the filter. The first call wins, so a second
/// server booting in the same process -- which tests do -- cannot steal it.
pub fn install(current: String, apply: Applier) {
    if APPLIER.set(apply).is_ok() {
        *CURRENT.lock().unwrap() = Some(current);
    }
}

/// The filter in force, if the server installed one.
pub fn current() -> Option<String> {
    CURRENT.lock().unwrap().clone()
}

/// Swap the filter. The directive is validated by the thing that will use it,
/// not by a guess here, so `info,wagon_api::routes=trace` works exactly as it
/// does on the command line.
///
/// `CURRENT` is only updated once the swap succeeded, so a rejected directive
/// cannot leave the reported level disagreeing with the real one.
pub fn set(directive: &str) -> Result<(), LogControlError> {
    let apply = APPLIER.get().ok_or(LogControlError::Unavailable)?;
    apply(directive).map_err(LogControlError::Invalid)?;
    *CURRENT.lock().unwrap() = Some(directive.to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // These share one process-global, so they run as one test. Splitting them
    // would make the order decide the result.
    #[test]
    fn install_then_read_and_swap() {
        assert_eq!(set("info"), Err(LogControlError::Unavailable));
        assert_eq!(current(), None);

        install(
            "info".to_string(),
            Box::new(|d: &str| {
                if d.contains('!') {
                    Err(format!("invalid filter directive: {d}"))
                } else {
                    Ok(())
                }
            }),
        );

        assert_eq!(current().as_deref(), Some("info"));
        assert_eq!(set("debug"), Ok(()));
        assert_eq!(current().as_deref(), Some("debug"));

        // A rejected directive leaves the reported level alone, so what the
        // endpoint reports is always what is actually in force.
        assert!(matches!(
            set("not!a!filter"),
            Err(LogControlError::Invalid(_))
        ));
        assert_eq!(current().as_deref(), Some("debug"));

        // A second install does not take over.
        install("trace".to_string(), Box::new(|_| Ok(())));
        assert_eq!(current().as_deref(), Some("debug"));
    }
}
