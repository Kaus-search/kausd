//! Serving HTTPS.
//!
//! Kaus serves plain HTTP by default, because a laptop and a test suite want
//! that and because inside a service mesh the sidecar already does this job.
//! `--tls-cert` and `--tls-key` turn it on for the cases where nothing else
//! will: a node reachable across a network you do not control, and the
//! replication traffic between nodes.
//!
//! # The crypto provider is installed on purpose
//!
//! Two rustls crypto providers are in this binary's dependency tree -- `ring`
//! arrives through one path and `aws-lc-rs` through another -- and with more
//! than one compiled in, rustls refuses to pick. It does not refuse at
//! startup: `ServerConfig::builder()` panics on the first use, which in a
//! server means the first HTTPS connection, long after the deployment looked
//! successful. So one is chosen here, explicitly, before any config is built.
//!
//! The one chosen is `aws-lc-rs`. rustls has deprecated `ring` for having no
//! post-quantum algorithms, and `aws-lc-rs` offers the X25519MLKEM768 hybrid
//! key exchange -- which matters for traffic recorded today and decrypted
//! later, the threat a search cluster's contents are actually exposed to.

use anyhow::{Context, Result};
use std::path::Path;
use std::sync::Arc;

/// Pick the crypto provider. Safe to call more than once: a second call
/// returns `Err` because one is already installed, which is the outcome we
/// want and not a failure.
fn install_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Build a TLS config from a PEM certificate chain and private key.
///
/// Both are read and validated here rather than on the first connection, so
/// a wrong path, an unreadable file, a key that does not parse or a key that
/// does not match the certificate all stop the server from starting. A
/// server that boots and then fails every request is harder to diagnose than
/// one that refuses to boot and says why.
pub fn load(cert_path: &Path, key_path: &Path) -> Result<Arc<rustls::ServerConfig>> {
    install_provider();

    let cert_pem = std::fs::read(cert_path)
        .with_context(|| format!("reading --tls-cert {}", cert_path.display()))?;
    let key_pem = std::fs::read(key_path)
        .with_context(|| format!("reading --tls-key {}", key_path.display()))?;

    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_pem.as_slice())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("parsing certificates in {}", cert_path.display()))?;
    if certs.is_empty() {
        anyhow::bail!(
            "{} holds no CERTIFICATE block. --tls-cert wants the certificate chain, \
             leaf first, not the key.",
            cert_path.display()
        );
    }

    // PKCS#8, PKCS#1 and SEC1 are all in use depending on what produced the
    // key, and telling someone their perfectly good key is the wrong shape is
    // a bad reason to fail.
    let key = rustls_pemfile::private_key(&mut key_pem.as_slice())
        .with_context(|| format!("parsing the private key in {}", key_path.display()))?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} holds no private key. Expected a PRIVATE KEY, RSA PRIVATE KEY or \
                 EC PRIVATE KEY block.",
                key_path.display()
            )
        })?;

    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context(
            "rustls would not accept this certificate and key. The usual causes are a \
             key that belongs to a different certificate, or a certificate that is \
             X.509 v1 -- rustls requires v3, which means the certificate needs at \
             least one extension. Either way this is caught at startup rather than \
             on every handshake.",
        )?;

    // Offer HTTP/2. Without this the negotiation settles on HTTP/1.1 and a
    // client that would have multiplexed opens a connection per request
    // instead -- which costs a handshake each time, and handshakes are the
    // expensive part of TLS.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A self-signed certificate and its key, generated once for these tests.
    fn self_signed() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        let out = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                // Without an extension OpenSSL emits an X.509 v1 certificate,
                // which rustls refuses. Real certificates always have some.
                "-addext",
                "subjectAltName=DNS:localhost",
                "-keyout",
                key_path.to_str().unwrap(),
                "-out",
                cert_path.to_str().unwrap(),
            ])
            .output()
            .expect("openssl is needed for these tests");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (dir, cert_path, key_path)
    }

    #[test]
    fn a_matching_pair_loads_and_offers_http2() {
        let (_d, cert, key) = self_signed();
        let cfg = load(&cert, &key).unwrap();
        assert_eq!(
            cfg.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            "without h2 in ALPN a client opens a connection per request"
        );
    }

    #[test]
    fn a_key_that_does_not_match_the_certificate_fails_at_load() {
        let (_d1, cert, _k1) = self_signed();
        let (_d2, _c2, other_key) = self_signed();
        let e = load(&cert, &other_key).unwrap_err();
        let text = format!("{e:#}");
        // Assert on the cause rustls gives, not only on our own wrapper: the
        // wrapper is attached to every error from this call, so matching it
        // alone would pass for a certificate that failed to parse too.
        assert!(
            text.contains("keys") || text.contains("key"),
            "expected rustls to name the key as the problem, got: {text}"
        );
        assert!(
            !text.contains("UnsupportedCertVersion"),
            "the certificates in this test are being rejected for their version, \
             so the test is not exercising a key mismatch at all: {text}"
        );
    }

    #[test]
    fn a_missing_file_says_which_flag() {
        let (_d, cert, _key) = self_signed();
        let e = load(&cert, Path::new("/nonexistent/key.pem")).unwrap_err();
        assert!(format!("{e:#}").contains("--tls-key"), "{e:#}");
        let e = load(Path::new("/nonexistent/cert.pem"), &cert).unwrap_err();
        assert!(format!("{e:#}").contains("--tls-cert"), "{e:#}");
    }

    #[test]
    fn the_cert_and_key_given_the_wrong_way_round_says_so() {
        let (_d, cert, key) = self_signed();
        let e = load(&key, &cert).unwrap_err();
        assert!(
            format!("{e:#}").contains("no CERTIFICATE block"),
            "expected a message naming the mistake, got: {e:#}"
        );
    }

    #[test]
    fn an_empty_key_file_is_refused() {
        let (_d, cert, _key) = self_signed();
        let empty = _d.path().join("empty.pem");
        std::fs::File::create(&empty)
            .unwrap()
            .write_all(b"")
            .unwrap();
        let e = load(&cert, &empty).unwrap_err();
        assert!(format!("{e:#}").contains("no private key"), "{e:#}");
    }

    #[test]
    fn loading_twice_works() {
        // The provider can only be installed once; a second load must not
        // panic or fail because of it.
        let (_d, cert, key) = self_signed();
        assert!(load(&cert, &key).is_ok());
        assert!(load(&cert, &key).is_ok());
    }
}
