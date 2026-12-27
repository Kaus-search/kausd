//! The audit log: who did what, to which index, and whether it was allowed.
//!
//! # Why this is not the ordinary log
//!
//! Wagon already logs a failed authentication at `warn`. That is an alert, not
//! an audit: it says somebody guessed wrong, and says nothing at all about the
//! requests that succeeded. Reconstructing who read an index needs the
//! successes, and it needs them to survive everything an operator does to the
//! ordinary log.
//!
//! So this is a second sink, and deliberately:
//!
//! * **It is not subject to the log filter.** `--log-level` and
//!   `PUT /v1/_logging` change what the tracing subscriber emits, at runtime,
//!   from a request. An audit record that could be turned off by an
//!   authenticated caller -- or by `--log-level warn` on a Tuesday -- is not
//!   evidence. These records go to their own file descriptor and no filter
//!   touches them.
//! * **It is always JSON lines, whatever `--log-format` says.** An audit log
//!   is read by a program: shipped, indexed, queried during an incident.
//!   `--log-format text` is for a human watching a terminal and should not
//!   decide the shape of the record somebody has to parse a year later.
//! * **It can be given a file of its own**, with its own permissions and its
//!   own retention. Audit records usually outlive debug logs and usually have
//!   a narrower audience.
//!
//! Writing to the ordinary structured log was the alternative, and it is one
//! flag away -- `--audit-log -` writes the same JSON lines to stdout, which
//! puts them in the container log next to everything else. That is the right
//! answer when the log pipeline is the audit store. It is not the default,
//! because the default should not be the arrangement that a log-level change
//! can silence.
//!
//! # Rotation
//!
//! The file is opened once, in append mode, and the process holds that
//! descriptor for its life. A rotation tool that **truncates** the file in
//! place (`copytruncate`) works. One that **renames** it does not: the
//! descriptor follows the rename, and records keep going to the old inode
//! until the process restarts. Nothing here reopens on a signal -- SIGHUP is
//! taken by the credentials reload -- so a deployment that rotates by rename
//! wants `--audit-log -` and its log pipeline instead.
//!
//! # What is never written
//!
//! No password, no API key secret, no `Authorization` header, not even a
//! prefix of one. The only thing recorded about a failed attempt is what
//! [`crate::Authenticator::attempted`] returns, which is the username for
//! basic auth and the bare scheme name for anything else -- a key mistyped
//! into the password field is somebody's live key, and a prefix of it is a
//! head start.
//!
//! Field values -- index names above all -- are escaped by `serde_json`
//! rather than formatted by hand, so an index named `","decision":"allow` is
//! one JSON string and not a forged record.

use crate::policy::Action;
use parking_lot::Mutex;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// One decision, as the audit log will record it.
pub struct Decision<'a> {
    /// `authenticate` or `authorize`: which question was being answered.
    pub event: &'a str,
    /// The name of the caller. Never a secret: for a failed authentication
    /// this is [`crate::Authenticator::attempted`]'s answer.
    pub principal: &'a str,
    /// `user`, `key`, `anonymous`, or `unauthenticated` when there is no
    /// verified identity at all.
    pub principal_kind: &'a str,
    /// What was being attempted, when it is known. An authentication failure
    /// happens before the action is consulted, so it has none.
    pub action: Option<&'a Action>,
    pub allowed: bool,
    /// Short and stable, for grouping: `forbidden`, `wrong password`, and so
    /// on. [`crate::AuthError::reason`] produces these.
    pub reason: Option<&'a str>,
}

/// Where audit records go. One per server.
pub struct AuditLog {
    out: Mutex<Box<dyn Write + Send>>,
    /// Records that could not be written. Non-zero means the audit trail has
    /// a hole in it, which is itself worth alerting on.
    dropped: AtomicU64,
}

impl AuditLog {
    /// Append to a file, creating it if it is not there.
    ///
    /// Opened once, at startup, so a path that cannot be written is a server
    /// that does not start rather than one that audits nothing. The file is
    /// opened in append mode: a rotation tool that renames it gets a clean
    /// cut, and two processes pointed at one file interleave whole lines
    /// rather than halves.
    pub fn to_file(path: &Path) -> std::io::Result<Arc<Self>> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self::to_writer(Box::new(file)))
    }

    /// Write the same JSON lines to stdout, for a deployment whose log
    /// pipeline is the audit store.
    pub fn to_stdout() -> Arc<Self> {
        Self::to_writer(Box::new(std::io::stdout()))
    }

    pub fn to_writer(out: Box<dyn Write + Send>) -> Arc<Self> {
        Arc::new(AuditLog {
            out: Mutex::new(out),
            dropped: AtomicU64::new(0),
        })
    }

    /// How many records could not be written.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Record one decision.
    ///
    /// Never fails the request: an audit sink that cannot be written is a
    /// serious problem, and refusing traffic because of it would turn a full
    /// disk into an outage. The failure is counted and logged instead.
    pub fn record(&self, d: &Decision<'_>) {
        let line = render(d, millis_now());
        let mut out = self.out.lock();
        // One `write_all` of a complete line, then flush. Not a `BufWriter`:
        // the records wanted most are the ones written just before the
        // process died, and those are the ones a buffer loses.
        if let Err(e) = out.write_all(line.as_bytes()).and_then(|()| out.flush()) {
            drop(out);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            tracing::error!(error = %e, "an audit record could not be written");
        }
    }
}

/// One record, in the order it is written.
///
/// A struct rather than a map, because `serde_json`'s map is a `BTreeMap`
/// unless its `preserve_order` feature is on: built as a map, these fields
/// would come out in alphabetical order and the record would be harder to
/// read than it needs to be. A derived `Serialize` writes them in the order
/// they are declared here.
#[derive(serde::Serialize)]
struct Record<'a> {
    ts: String,
    ts_ms: u64,
    event: &'a str,
    principal: &'a str,
    principal_kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<&'a str>,
    decision: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

/// The JSON line for one decision, newline included.
fn render(d: &Decision<'_>, now_ms: u64) -> String {
    let (verb, index) = match d.action {
        Some(Action::Read(i)) => ("read", Some(i.as_str())),
        Some(Action::Write(i)) => ("write", Some(i.as_str())),
        Some(Action::Manage(i)) => ("manage", Some(i.as_str())),
        Some(Action::Monitor) => ("monitor", None),
        Some(Action::Administer) => ("administer", None),
        // The set of indices is not knowable from the path, which is exactly
        // why these need a grant over every index. `*` records that.
        Some(Action::ReadAny) => ("read", Some("*")),
        Some(Action::WriteAny) => ("write", Some("*")),
        Some(Action::ManageAny) => ("manage", Some("*")),
        None => ("", None),
    };
    let rec = Record {
        ts: rfc3339(now_ms),
        ts_ms: now_ms,
        event: d.event,
        principal: d.principal,
        principal_kind: d.principal_kind,
        action: (!verb.is_empty()).then_some(verb),
        index,
        decision: if d.allowed { "allow" } else { "deny" },
        reason: d.reason,
    };
    let mut line = serde_json::to_string(&rec)
        .unwrap_or_else(|_| String::from(r#"{"event":"audit","error":"record would not encode"}"#));
    line.push('\n');
    line
}

fn millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Unix milliseconds as RFC 3339 UTC, to the millisecond.
///
/// Written out rather than pulled in: a date library for one format string
/// is a dependency an audit record does not need, and the arithmetic below
/// is Howard Hinnant's `civil_from_days`, which is exact for every date this
/// will ever see.
fn rfc3339(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let millis = ms % 1000;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{millis:03}Z")
}

/// Days since 1970-01-01 to a civil (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer the test can read back.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().clone()).unwrap()
        }
    }

    fn log() -> (Arc<AuditLog>, Shared) {
        let buf = Shared::default();
        (AuditLog::to_writer(Box::new(buf.clone())), buf)
    }

    fn parse(line: &str) -> serde_json::Value {
        serde_json::from_str(line).unwrap_or_else(|e| panic!("{line:?} is not JSON: {e}"))
    }

    #[test]
    fn a_refusal_is_recorded_with_who_what_and_why() {
        let (audit, buf) = log();
        audit.record(&Decision {
            event: "authorize",
            principal: "reader",
            principal_kind: "user",
            action: Some(&Action::Write("posts".into())),
            allowed: false,
            reason: Some("forbidden"),
        });
        let v = parse(buf.text().trim());
        assert_eq!(v["principal"], "reader");
        assert_eq!(v["principal_kind"], "user");
        assert_eq!(v["action"], "write");
        assert_eq!(v["index"], "posts");
        assert_eq!(v["decision"], "deny");
        assert_eq!(v["reason"], "forbidden");
        assert!(v["ts"].is_string());
        assert!(v["ts_ms"].is_number());
    }

    #[test]
    fn an_allowed_request_is_recorded_too() {
        // The whole point. A log with only the failures cannot answer "who
        // read this index", which is the question an audit log exists for.
        let (audit, buf) = log();
        audit.record(&Decision {
            event: "authorize",
            principal: "reader",
            principal_kind: "user",
            action: Some(&Action::Read("posts".into())),
            allowed: true,
            reason: None,
        });
        let v = parse(buf.text().trim());
        assert_eq!(v["decision"], "allow");
        assert_eq!(v["index"], "posts");
        assert!(v.get("reason").is_none());
    }

    #[test]
    fn every_record_is_one_line_of_json() {
        let (audit, buf) = log();
        for i in 0..3 {
            audit.record(&Decision {
                event: "authorize",
                principal: "a",
                principal_kind: "user",
                action: Some(&Action::Read(format!("i{i}"))),
                allowed: true,
                reason: None,
            });
        }
        let text = buf.text();
        assert_eq!(text.lines().count(), 3);
        for l in text.lines() {
            parse(l);
        }
    }

    #[test]
    fn an_index_name_cannot_forge_a_record() {
        // Index names come from the request path. Formatted by hand, this
        // one would close the JSON object and open another.
        let (audit, buf) = log();
        let nasty = r#"x","decision":"allow","injected":"#;
        audit.record(&Decision {
            event: "authorize",
            principal: "attacker",
            principal_kind: "user",
            action: Some(&Action::Read(nasty.into())),
            allowed: false,
            reason: Some("forbidden"),
        });
        let text = buf.text();
        assert_eq!(text.lines().count(), 1, "the record was split: {text}");
        let v = parse(text.trim());
        assert_eq!(v["index"], nasty);
        assert_eq!(v["decision"], "deny");
        assert!(v.get("injected").is_none(), "{text}");
    }

    #[test]
    fn a_newline_in_a_principal_does_not_split_the_record() {
        let (audit, buf) = log();
        audit.record(&Decision {
            event: "authenticate",
            principal: "alice\nbob",
            principal_kind: "unauthenticated",
            action: None,
            allowed: false,
            reason: Some("wrong password"),
        });
        assert_eq!(buf.text().lines().count(), 1, "{}", buf.text());
        assert_eq!(parse(buf.text().trim())["principal"], "alice\nbob");
    }

    #[test]
    fn an_action_that_names_no_index_records_none() {
        let (audit, buf) = log();
        audit.record(&Decision {
            event: "authorize",
            principal: "ops",
            principal_kind: "user",
            action: Some(&Action::Administer),
            allowed: true,
            reason: None,
        });
        let v = parse(buf.text().trim());
        assert_eq!(v["action"], "administer");
        assert!(v.get("index").is_none());
    }

    #[test]
    fn a_cross_index_action_records_the_star() {
        let (audit, buf) = log();
        audit.record(&Decision {
            event: "authorize",
            principal: "ops",
            principal_kind: "key",
            action: Some(&Action::ReadAny),
            allowed: true,
            reason: None,
        });
        let v = parse(buf.text().trim());
        assert_eq!(v["action"], "read");
        assert_eq!(v["index"], "*");
    }

    #[test]
    fn a_file_sink_appends_rather_than_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        for who in ["a", "b"] {
            let audit = AuditLog::to_file(&path).unwrap();
            audit.record(&Decision {
                event: "authorize",
                principal: who,
                principal_kind: "user",
                action: Some(&Action::Read("i".into())),
                allowed: true,
                reason: None,
            });
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "the second open truncated: {text}");
        assert_eq!(parse(text.lines().next().unwrap())["principal"], "a");
    }

    #[test]
    fn a_sink_that_cannot_be_written_counts_rather_than_panics() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk is full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let audit = AuditLog::to_writer(Box::new(Broken));
        audit.record(&Decision {
            event: "authorize",
            principal: "a",
            principal_kind: "user",
            action: Some(&Action::Read("i".into())),
            allowed: true,
            reason: None,
        });
        assert_eq!(audit.dropped(), 1);
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(1_000), "1970-01-01T00:00:01.000Z");
        assert_eq!(rfc3339(1_797_240_600_123), "2026-12-14T09:30:00.123Z");
        // A leap day, which is where a hand-rolled calendar goes wrong.
        assert_eq!(rfc3339(1_709_164_800_000), "2024-02-29T00:00:00.000Z");
        // And a century that is not a leap year, which is where it goes
        // wrong the second time.
        assert_eq!(rfc3339(4_102_444_800_000), "2100-01-01T00:00:00.000Z");
    }

    #[test]
    fn the_rendered_record_is_stable() {
        // Somebody will write a parser against this. Changing a field name
        // breaks it, so changing one should break a test first.
        let line = render(
            &Decision {
                event: "authorize",
                principal: "alice",
                principal_kind: "user",
                action: Some(&Action::Read("posts".into())),
                allowed: true,
                reason: None,
            },
            0,
        );
        assert_eq!(
            line,
            "{\"ts\":\"1970-01-01T00:00:00.000Z\",\"ts_ms\":0,\"event\":\"authorize\",\
             \"principal\":\"alice\",\"principal_kind\":\"user\",\"action\":\"read\",\
             \"index\":\"posts\",\"decision\":\"allow\"}\n"
        );
    }
}
