//! The audit log and credential reloading, against a real server over HTTP.
//!
//! The unit tests in `wagon-auth` cover the decisions. These cover the wiring:
//! that `--audit-log` reaches the file, that SIGHUP reaches the
//! authenticator, and that a credentials file somebody has broken does not
//! take the node with it.

use serde_json::Value;
use std::path::{Path, PathBuf};
use wagon_server::config::Config;

/// `admin` may do anything; `reader` may read `posts*` and nothing else.
fn write_creds(path: &Path, users: &[(&str, &str)]) {
    let entries: Vec<String> = users
        .iter()
        .map(|(name, pw)| {
            let role = if *name == "admin" { "super" } else { "ro" };
            format!(
                r#""{name}":{{"password_hash":"{}","roles":["{role}"]}}"#,
                hash(pw)
            )
        })
        .collect();
    std::fs::write(
        path,
        format!(
            r#"{{"users":{{{}}},
                 "roles":{{"super":{{"cluster":["all"]}},
                           "ro":{{"indices":[{{"names":["posts*"],"privileges":["read"]}}]}}}}}}"#,
            entries.join(",")
        ),
    )
    .unwrap();
}

/// Hashing is done by the same code the server reads, so a change to the
/// hash format cannot make this file silently unreadable.
fn hash(password: &str) -> String {
    wagon_auth::secret::hash_password(password).unwrap()
}

struct Fixture {
    _dir: tempfile::TempDir,
    creds: PathBuf,
    audit: PathBuf,
    running: wagon_server::Running,
}

impl Fixture {
    async fn start(users: &[(&str, &str)], with_audit: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join("creds.json");
        let audit = dir.path().join("audit.jsonl");
        write_creds(&creds, users);

        let mut cfg = Config::for_test(dir.path().join("data"));
        cfg.auth_file = Some(creds.clone());
        if with_audit {
            cfg.audit_log = Some(audit.clone());
        }
        cfg.check().expect("the configuration is valid");
        let running = wagon_server::start(cfg).await.expect("the server starts");
        Fixture {
            _dir: dir,
            creds,
            audit,
            running,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.running.addr)
    }

    async fn get(&self, path: &str, who: Option<(&str, &str)>) -> u16 {
        let mut req = reqwest::Client::new().get(self.url(path));
        if let Some((u, p)) = who {
            req = req.basic_auth(u, Some(p));
        }
        req.send().await.unwrap().status().as_u16()
    }

    async fn put(&self, path: &str, who: Option<(&str, &str)>, body: Value) -> u16 {
        let mut req = reqwest::Client::new().put(self.url(path)).json(&body);
        if let Some((u, p)) = who {
            req = req.basic_auth(u, Some(p));
        }
        req.send().await.unwrap().status().as_u16()
    }

    fn audit_records(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(&self.audit).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l:?}: {e}")))
            .collect()
    }

    fn audit_text(&self) -> String {
        std::fs::read_to_string(&self.audit).unwrap_or_default()
    }
}

fn schema() -> Value {
    serde_json::json!({
        "fields": [{"name": "id", "type": "keyword", "fast": true},
                   {"name": "title", "type": "text"}]
    })
}

#[tokio::test]
async fn the_audit_log_records_what_was_allowed_and_what_was_refused() {
    let f = Fixture::start(&[("admin", "admin-pw"), ("reader", "reader-pw")], true).await;

    // Allowed, and administrative: creating an index.
    assert_eq!(
        f.put("/v1/indices/posts", Some(("admin", "admin-pw")), schema())
            .await,
        201
    );
    // Allowed, and a read by somebody who may only read.
    assert_eq!(
        f.get("/posts/_search", Some(("reader", "reader-pw"))).await,
        200
    );
    // Refused: the reader may not write.
    assert_eq!(
        f.put(
            "/posts/_doc/1",
            Some(("reader", "reader-pw")),
            serde_json::json!({"id": "1", "title": "x"})
        )
        .await,
        403
    );
    // Refused: the reader may not read another index.
    assert_eq!(
        f.get("/secrets/_search", Some(("reader", "reader-pw")))
            .await,
        403
    );
    // Refused before any of that: a wrong password.
    assert_eq!(f.get("/posts/_search", Some(("reader", "nope"))).await, 401);
    // And no credentials at all.
    assert_eq!(f.get("/posts/_search", None).await, 401);

    let recs = f.audit_records();

    let find = |principal: &str, action: &str, index: &str| -> Vec<&Value> {
        recs.iter()
            .filter(|r| r["principal"] == principal && r["action"] == action && r["index"] == index)
            .collect()
    };

    let created = find("admin", "manage", "posts");
    assert_eq!(created.len(), 1, "{recs:#?}");
    assert_eq!(created[0]["decision"], "allow");
    assert_eq!(created[0]["principal_kind"], "user");
    assert!(created[0]["ts"].as_str().unwrap().ends_with('Z'));

    let read = find("reader", "read", "posts");
    assert_eq!(read.len(), 1, "{recs:#?}");
    assert_eq!(read[0]["decision"], "allow");

    // A refused request appears in the audit log. This is the one the
    // README promised and did not deliver.
    let refused_write = find("reader", "write", "posts");
    assert_eq!(refused_write.len(), 1, "{recs:#?}");
    assert_eq!(refused_write[0]["decision"], "deny");
    assert_eq!(refused_write[0]["reason"], "forbidden");

    let refused_read = find("reader", "read", "secrets");
    assert_eq!(refused_read.len(), 1, "{recs:#?}");
    assert_eq!(refused_read[0]["decision"], "deny");

    let failures: Vec<&Value> = recs
        .iter()
        .filter(|r| r["event"] == "authenticate")
        .collect();
    assert_eq!(failures.len(), 2, "{recs:#?}");
    assert!(failures.iter().all(|r| r["decision"] == "deny"));
    assert_eq!(failures[0]["principal"], "reader");
    assert_eq!(failures[1]["principal"], "<none>");

    // Nothing in the file is a credential.
    let text = f.audit_text();
    for secret in ["reader-pw", "admin-pw", "nope"] {
        assert!(
            !text.contains(secret),
            "{secret} reached the audit log:\n{text}"
        );
    }
    // Not even base64 of one: the whole header is never written.
    assert!(!text.to_lowercase().contains("basic "), "{text}");

    f.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn nothing_is_written_when_the_audit_log_is_off() {
    // Opt-in. A deployment that does not ask for an audit log pays nothing
    // and gets no file.
    let f = Fixture::start(&[("admin", "admin-pw")], false).await;
    assert_eq!(
        f.get("/_cluster/health", Some(("admin", "admin-pw"))).await,
        200
    );
    assert!(!f.audit.exists(), "an audit file appeared without the flag");
    f.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_audit_log_without_a_credentials_file_is_refused_at_startup() {
    // It would record a stream of decisions naming nobody.
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::for_test(dir.path().to_path_buf());
    cfg.audit_log = Some(dir.path().join("audit.jsonl"));
    let e = cfg.check().expect_err("this configuration means nothing");
    assert!(e.contains("--audit-log needs --auth-file"), "{e}");
}

#[tokio::test]
async fn a_credential_removed_from_the_file_stops_working_after_a_reload() {
    // Through the running server, not the authenticator in isolation: the
    // point is that the HTTP path sees the new credential set.
    let f = Fixture::start(&[("admin", "admin-pw"), ("reader", "reader-pw")], false).await;
    assert_eq!(
        f.get("/posts/_search", Some(("reader", "reader-pw"))).await,
        404,
        "the reader should get as far as a missing index"
    );

    write_creds(&f.creds, &[("admin", "admin-pw")]);
    f.running.auth.reload(&f.creds).expect("the file is valid");

    assert_eq!(
        f.get("/posts/_search", Some(("reader", "reader-pw"))).await,
        401,
        "a credential deleted from the file is still being accepted"
    );
    assert_eq!(
        f.get("/_cluster/health", Some(("admin", "admin-pw"))).await,
        200,
        "the reload took out a credential that is still in the file"
    );

    f.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_malformed_credentials_file_does_not_disarm_a_running_server() {
    // The failure that matters: the node must keep serving the credentials
    // it had, rather than ending up with none or refusing everybody.
    let f = Fixture::start(&[("admin", "admin-pw"), ("reader", "reader-pw")], false).await;

    std::fs::write(&f.creds, "{\"users\": {").unwrap();
    assert!(
        f.running.auth.reload(&f.creds).is_err(),
        "a truncated file was accepted"
    );

    assert_eq!(
        f.get("/_cluster/health", Some(("admin", "admin-pw"))).await,
        200,
        "the server stopped honouring a credential it had"
    );
    assert_eq!(
        f.get("/posts/_search", Some(("reader", "reader-pw"))).await,
        404
    );
    assert_eq!(
        f.get("/_cluster/health", Some(("reader", "reader-pw")))
            .await,
        403,
        "the server stopped enforcing the roles it had"
    );
    // And it has not become an open server either.
    assert_eq!(f.get("/_cluster/health", None).await, 401);

    f.running.shutdown().await.unwrap();
}

/// SIGHUP, for real, against a running server.
///
/// One test rather than three, because a signal goes to the whole process:
/// two of these running at once would each reload the other's server. The
/// three cases run in sequence inside it.
#[tokio::test]
async fn sighup_reloads_the_credentials_file() {
    let f = Fixture::start(&[("admin", "admin-pw"), ("reader", "reader-pw")], false).await;
    assert_eq!(
        f.get("/posts/_search", Some(("reader", "reader-pw"))).await,
        404
    );

    // 1. A credential taken out of the file stops working.
    write_creds(&f.creds, &[("admin", "admin-pw")]);
    hup();
    wait_until(|| async { f.get("/posts/_search", Some(("reader", "reader-pw"))).await == 401 })
        .await
        .expect("SIGHUP did not take the removed credential out of service");

    // 2. A credential put back into the file starts working.
    write_creds(&f.creds, &[("admin", "admin-pw"), ("reader", "reader-pw")]);
    hup();
    wait_until(|| async { f.get("/posts/_search", Some(("reader", "reader-pw"))).await == 404 })
        .await
        .expect("SIGHUP did not pick up a credential that was added");

    // 3. A file that cannot be read leaves the node exactly as it was.
    std::fs::write(&f.creds, "not json at all").unwrap();
    hup();
    // Give the reload every chance to do damage before looking.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        f.get("/posts/_search", Some(("reader", "reader-pw"))).await,
        404,
        "a broken file on SIGHUP disarmed the server"
    );
    assert_eq!(
        f.get("/_cluster/health", Some(("admin", "admin-pw"))).await,
        200
    );
    assert_eq!(f.get("/_cluster/health", None).await, 401);

    f.running.shutdown().await.unwrap();
}

/// What `--audit-log` costs a whole request, measured against a real
/// listener rather than reasoned about.
///
/// Ignored: it is a measurement, and its number depends on the machine.
/// `cargo test --release -p wagon-server --test audit_and_reload -- --ignored
/// --nocapture`. The figure in the README came from here.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement, not a test"]
async fn measure_what_the_audit_log_costs_a_request() {
    async fn throughput(with_audit: bool) -> f64 {
        let f = Fixture::start(&[("admin", "admin-pw")], with_audit).await;
        let url = f.url("/_cluster/health");
        let client = reqwest::Client::new();
        let hammer = |n: usize| {
            let client = client.clone();
            let url = url.clone();
            async move {
                for _ in 0..n {
                    let r = client
                        .get(&url)
                        .basic_auth("admin", Some("admin-pw"))
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(r.status(), 200);
                }
            }
        };
        // Warm the connection pool and the verification cache.
        hammer(50).await;

        let per_task = 500;
        let tasks = 8;
        let start = std::time::Instant::now();
        let handles: Vec<_> = (0..tasks).map(|_| tokio::spawn(hammer(per_task))).collect();
        for h in handles {
            h.await.unwrap();
        }
        let elapsed = start.elapsed();
        f.running.shutdown().await.unwrap();
        (tasks * per_task) as f64 / elapsed.as_secs_f64()
    }

    let off = throughput(false).await;
    let on = throughput(true).await;
    println!("requests/s without an audit log: {off:.0}");
    println!("requests/s with    an audit log: {on:.0}");
    println!("cost: {:.1}%", (off - on) / off * 100.0);
}

fn hup() {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("kill")
        .args(["-HUP", &pid])
        .output()
        .expect("kill(1) is needed for this test");
    assert!(
        out.status.success(),
        "kill -HUP failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Poll until the condition holds, for up to five seconds. A reload happens
/// on another task, so there is nothing to await on directly.
async fn wait_until<F, Fut>(mut f: F) -> Result<(), ()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..100 {
        if f().await {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err(())
}
