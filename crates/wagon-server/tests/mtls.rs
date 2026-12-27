//! Client certificates, end to end: a real listener, a real handshake, a
//! real client.
//!
//! The thing worth testing here is not that rustls was handed a verifier --
//! it is that a client with no certificate cannot get a response when mTLS
//! is on, and still can when it is off. Both of those are properties of the
//! handshake, so these tests do the handshake.
//!
//! Every certificate is generated while the test runs. None is committed:
//! a private key in a repository is a private key on the internet, however
//! loudly the file is named `test`.

use std::path::{Path, PathBuf};
use std::process::Command;
use wagon_server::config::{ClientAuth, Config};

/// A certificate authority, a server certificate it issued, and a client
/// certificate it issued.
struct Pki {
    dir: tempfile::TempDir,
}

impl Pki {
    fn new() -> Self {
        let pki = Pki {
            dir: tempfile::tempdir().unwrap(),
        };
        pki.ca("ca");
        pki.leaf(
            "ca",
            "server",
            "localhost",
            "1",
            "subjectAltName=DNS:localhost,IP:127.0.0.1\n\
             basicConstraints=critical,CA:FALSE\n\
             extendedKeyUsage=serverAuth\n",
        );
        pki.leaf(
            "ca",
            "client",
            "shipper",
            "2",
            "basicConstraints=critical,CA:FALSE\n\
             extendedKeyUsage=clientAuth\n",
        );
        pki
    }

    fn path(&self, name: &str, ext: &str) -> PathBuf {
        self.dir.path().join(format!("{name}.{ext}"))
    }

    fn read(&self, name: &str, ext: &str) -> Vec<u8> {
        std::fs::read(self.path(name, ext)).unwrap()
    }

    /// A self-signed CA. `-sha256` is not optional: LibreSSL, which is what
    /// `openssl` is on macOS, signs with SHA-1 by default and rustls refuses
    /// a SHA-1 signature -- so without it these tests would fail for a
    /// reason that has nothing to do with what they are testing.
    fn ca(&self, name: &str) {
        run(&[
            "req",
            "-x509",
            "-sha256",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            // Without this LibreSSL writes the curve out as explicit
            // parameters rather than as its name, and rustls reads the key
            // as one it cannot use -- which surfaces as `KeyMismatch`
            // against a key that matches perfectly.
            "-pkeyopt",
            "ec_param_enc:named_curve",
            "-nodes",
            "-days",
            "2",
            "-subj",
            &format!("/CN=wagon-test-{name}"),
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout",
            self.path(name, "key").to_str().unwrap(),
            "-out",
            self.path(name, "pem").to_str().unwrap(),
        ]);
    }

    fn leaf(&self, ca: &str, name: &str, cn: &str, serial: &str, extensions: &str) {
        let ext_file = self.path(name, "ext");
        std::fs::write(&ext_file, extensions).unwrap();
        run(&[
            "req",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            // Without this LibreSSL writes the curve out as explicit
            // parameters rather than as its name, and rustls reads the key
            // as one it cannot use -- which surfaces as `KeyMismatch`
            // against a key that matches perfectly.
            "-pkeyopt",
            "ec_param_enc:named_curve",
            "-nodes",
            "-subj",
            &format!("/CN={cn}"),
            "-keyout",
            self.path(name, "key").to_str().unwrap(),
            "-out",
            self.path(name, "csr").to_str().unwrap(),
        ]);
        run(&[
            "x509",
            "-req",
            "-sha256",
            "-in",
            self.path(name, "csr").to_str().unwrap(),
            "-CA",
            self.path(ca, "pem").to_str().unwrap(),
            "-CAkey",
            self.path(ca, "key").to_str().unwrap(),
            // Not `-CAcreateserial`: LibreSSL derives the serial file's name
            // from the first dot in the CA's *whole path*, and a temporary
            // directory's name begins with one -- so every test in this file
            // would share one serial file and race for it.
            "-set_serial",
            serial,
            "-days",
            "2",
            "-extfile",
            ext_file.to_str().unwrap(),
            "-out",
            self.path(name, "pem").to_str().unwrap(),
        ]);
    }

    /// Certificate and key in one PEM, which is what a client wants.
    fn bundle(&self, name: &str) -> Vec<u8> {
        let mut out = self.read(name, "pem");
        out.extend_from_slice(&self.read(name, "key"));
        out
    }
}

fn run(args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .output()
        .expect("openssl is needed for these tests");
    assert!(
        out.status.success(),
        "openssl {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A server with TLS on, and client certificates checked however the
/// arguments say.
async fn serve(
    dir: &Path,
    pki: &Pki,
    client_ca: Option<PathBuf>,
    mode: Option<ClientAuth>,
) -> wagon_server::Running {
    let mut cfg = Config::for_test(dir.to_path_buf());
    cfg.tls_cert = Some(pki.path("server", "pem"));
    cfg.tls_key = Some(pki.path("server", "key"));
    cfg.tls_client_ca = client_ca;
    cfg.tls_client_auth = mode;
    cfg.check().expect("the configuration is valid");
    wagon_server::start(cfg).await.expect("the server starts")
}

fn client(pki: &Pki, identity: Option<Vec<u8>>) -> reqwest::Client {
    let mut b = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(&pki.read("ca", "pem")).unwrap())
        // A connection per request, so a refused handshake is observed on
        // every request rather than once.
        .pool_max_idle_per_host(0)
        .timeout(std::time::Duration::from_secs(10));
    if let Some(pem) = identity {
        b = b.identity(reqwest::Identity::from_pem(&pem).unwrap());
    }
    b.build().unwrap()
}

/// `/healthz` over TLS. `Ok` means the handshake completed and the server
/// answered.
async fn probe(client: &reqwest::Client, running: &wagon_server::Running) -> reqwest::Result<u16> {
    client
        .get(format!("https://127.0.0.1:{}/healthz", running.addr.port()))
        .send()
        .await
        .map(|r| r.status().as_u16())
}

#[tokio::test]
async fn a_client_with_no_certificate_is_refused_when_mtls_is_on() {
    let pki = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let running = serve(dir.path(), &pki, Some(pki.path("ca", "pem")), None).await;

    let e = probe(&client(&pki, None), &running)
        .await
        .expect_err("a client with no certificate reached the server through mTLS");
    // The failure is in the connection, not in the response: there is no
    // response. Asserting that distinguishes a refused handshake from a 401.
    assert!(
        e.is_connect() || e.is_request(),
        "expected the handshake to fail, got {e:?}"
    );

    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_client_with_a_certificate_from_the_bundle_is_let_through() {
    let pki = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let running = serve(dir.path(), &pki, Some(pki.path("ca", "pem")), None).await;

    let status = probe(&client(&pki, Some(pki.bundle("client"))), &running)
        .await
        .expect("a client holding a certificate the bundle issued was refused");
    assert_eq!(status, 200);

    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_client_with_no_certificate_is_let_through_when_mtls_is_off() {
    // The default, and the one that must not change. Every deployment that
    // does not set --tls-client-ca is this test.
    let pki = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let running = serve(dir.path(), &pki, None, None).await;

    let status = probe(&client(&pki, None), &running)
        .await
        .expect("TLS without --tls-client-ca stopped accepting ordinary clients");
    assert_eq!(status, 200);

    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_certificate_from_another_authority_is_refused() {
    // The bundle is the whole of the trust decision, so a certificate that
    // is perfectly valid and signed by somebody else has to be refused.
    let ours = Pki::new();
    let theirs = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let running = serve(dir.path(), &ours, Some(ours.path("ca", "pem")), None).await;

    let mut b = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(&ours.read("ca", "pem")).unwrap())
        .pool_max_idle_per_host(0)
        .timeout(std::time::Duration::from_secs(10));
    b = b.identity(reqwest::Identity::from_pem(&theirs.bundle("client")).unwrap());
    let outsider = b.build().unwrap();

    assert!(
        probe(&outsider, &running).await.is_err(),
        "a certificate from an authority that is not in the bundle got in"
    );

    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn optional_lets_a_client_with_no_certificate_through() {
    // For rolling mTLS out across a fleet that cannot be changed at once.
    let pki = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let running = serve(
        dir.path(),
        &pki,
        Some(pki.path("ca", "pem")),
        Some(ClientAuth::Optional),
    )
    .await;

    assert_eq!(probe(&client(&pki, None), &running).await.unwrap(), 200);
    assert_eq!(
        probe(&client(&pki, Some(pki.bundle("client"))), &running)
            .await
            .unwrap(),
        200
    );

    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_client_ca_bundle_that_is_not_a_certificate_stops_the_server_starting() {
    // Caught at boot rather than on the first handshake, like every other
    // TLS mistake here.
    let pki = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let rubbish = dir.path().join("not-a-ca.pem");
    std::fs::write(&rubbish, b"this is not a certificate\n").unwrap();

    let mut cfg = Config::for_test(dir.path().to_path_buf());
    cfg.tls_cert = Some(pki.path("server", "pem"));
    cfg.tls_key = Some(pki.path("server", "key"));
    cfg.tls_client_ca = Some(rubbish);
    let Err(e) = wagon_server::start(cfg).await else {
        panic!("a server with a client CA bundle that is not a certificate started");
    };
    assert!(format!("{e:#}").contains("no CERTIFICATE block"), "{e:#}");
}

/// With TLS the grace that had already passed was the limit as well, so what
/// was running when the listener closed was cut off without an answer.
#[tokio::test]
async fn a_shutdown_lets_a_request_over_tls_finish() {
    let pki = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let running = serve(dir.path(), &pki, None, None).await;
    let client = client(&pki, None);
    let url = format!("https://127.0.0.1:{}/v1/indices/t", running.addr.port());
    let schema = serde_json::json!({"commit_interval_ms": 1500, "fields": [
        {"name": "id", "type": "keyword"}, {"name": "title", "type": "text"}]});
    let made = client.put(&url).json(&schema).send().await.unwrap();
    assert_eq!(made.status(), 201);

    // Answered when the next commit comes.
    let doc = serde_json::json!({"id": "1", "title": "red"});
    let write = client
        .post(format!("{url}/_doc?refresh=wait_for"))
        .json(&doc);
    let write = tokio::spawn(write.send());
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(!write.is_finished(), "nothing was left to be cut off");
    running.shutdown().await.unwrap();
    let answer = write.await.unwrap().expect("the request was cut off");
    assert_eq!(answer.status(), 201);
}
