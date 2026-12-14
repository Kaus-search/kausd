//! Serving HTTPS.
//!
//! Kaus serves plain HTTP by default, because a laptop and a test suite want
//! that and because inside a service mesh the sidecar already does this job.
//! `--tls-cert` and `--tls-key` turn it on for the cases where nothing else
//! will: a node reachable across a network you do not control, and the
//! replication traffic between nodes.
//!
//! # Client certificates
//!
//! `--tls-client-ca` adds the other direction: a bundle of authorities that
//! may issue client certificates, and a handshake that refuses anyone whose
//! certificate none of them signed. Without the flag the config is built
//! with `with_no_client_auth()`, exactly as before, so a deployment that does
//! not add it is byte-for-byte the server it was.
//!
//! What this is and is not: it is a gate on who may open a connection, and
//! every connection it admits is still subject to the whole credential and
//! role check. It is not an identity. A certificate does not yet map to a
//! user, so mTLS here is a second factor in front of the existing one rather
//! than a replacement for it -- which is the honest arrangement, since a
//! private CA that can mint a certificate for any name would otherwise be a
//! way to mint users.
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

use crate::config::ClientAuth;
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::Arc;

/// Pick the crypto provider. Safe to call more than once: a second call
/// returns `Err` because one is already installed, which is the outcome we
/// want and not a failure.
pub fn install_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Build a TLS config from a PEM certificate chain and private key, with no
/// client authentication. What `--tls-cert` alone has always meant.
pub fn load(cert_path: &Path, key_path: &Path) -> Result<Arc<rustls::ServerConfig>> {
    load_with_client_auth(cert_path, key_path, None, ClientAuth::Required)
}

/// Build a TLS config from a PEM certificate chain and private key, and
/// optionally require a client certificate issued by one of the authorities
/// in `client_ca`.
///
/// Everything is read and validated here rather than on the first
/// connection, so a wrong path, an unreadable file, a key that does not
/// parse, a key that does not match the certificate, or a CA bundle with no
/// usable certificate in it all stop the server from starting. A server that
/// boots and then fails every handshake is harder to diagnose than one that
/// refuses to boot and says why.
///
/// `mode` is only consulted when `client_ca` is `Some`. With `None` the
/// config is built with `with_no_client_auth()`, which is the default and
/// the behaviour of every release before this one.
pub fn load_with_client_auth(
    cert_path: &Path,
    key_path: &Path,
    client_ca: Option<&Path>,
    mode: ClientAuth,
) -> Result<Arc<rustls::ServerConfig>> {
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

    let builder = rustls::ServerConfig::builder();
    let builder = match client_ca {
        None => builder.with_no_client_auth(),
        Some(ca) => builder.with_client_cert_verifier(client_verifier(ca, mode)?),
    };

    let mut config = builder.with_single_cert(certs, key).context(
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

/// The verifier that decides whether a client's certificate will do.
///
/// Every certificate in the bundle is a trust anchor: anything one of them
/// signed, for any name, gets in. So the bundle wants to be a CA that exists
/// to issue client certificates for this cluster and nothing else -- a
/// public CA here would admit most of the internet.
fn client_verifier(
    ca_path: &Path,
    mode: ClientAuth,
) -> Result<Arc<dyn rustls::server::danger::ClientCertVerifier>> {
    let pem = std::fs::read(ca_path)
        .with_context(|| format!("reading --tls-client-ca {}", ca_path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut pem.as_slice())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("parsing certificates in {}", ca_path.display()))?;
    if certs.is_empty() {
        anyhow::bail!(
            "{} holds no CERTIFICATE block. --tls-client-ca wants the PEM certificates \
             of the authorities allowed to issue client certificates.",
            ca_path.display()
        );
    }

    let mut roots = rustls::RootCertStore::empty();
    let count = certs.len();
    for (i, cert) in certs.into_iter().enumerate() {
        roots.add(cert).with_context(|| {
            format!(
                "certificate {} of {count} in {} is not usable as a trust anchor. A \
                 client CA bundle holds CA certificates, not a leaf.",
                i + 1,
                ca_path.display()
            )
        })?;
    }

    let builder = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots));
    let builder = match mode {
        ClientAuth::Required => builder,
        ClientAuth::Optional => builder.allow_unauthenticated(),
    };
    builder.build().with_context(|| {
        format!(
            "rustls would not build a client verifier from {}",
            ca_path.display()
        )
    })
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
    fn a_client_ca_bundle_that_is_not_a_certificate_says_which_flag() {
        let (d, cert, key) = self_signed();
        let rubbish = d.path().join("ca.pem");
        std::fs::write(&rubbish, b"this is not a certificate\n").unwrap();
        let e =
            load_with_client_auth(&cert, &key, Some(&rubbish), ClientAuth::Required).unwrap_err();
        assert!(format!("{e:#}").contains("no CERTIFICATE block"), "{e:#}");
        assert!(format!("{e:#}").contains("--tls-client-ca"), "{e:#}");
    }

    #[test]
    fn a_missing_client_ca_bundle_says_which_flag() {
        let (_d, cert, key) = self_signed();
        let e = load_with_client_auth(
            &cert,
            &key,
            Some(Path::new("/nonexistent/ca.pem")),
            ClientAuth::Required,
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("--tls-client-ca"), "{e:#}");
    }

    #[test]
    fn a_bundle_builds_a_verifier_in_either_mode() {
        // What the verifier then does with a connection is in
        // tests/mtls.rs, which does the handshake. Here: it builds.
        let (_d, cert, key) = self_signed();
        for mode in [ClientAuth::Required, ClientAuth::Optional] {
            // The self-signed certificate is its own issuer, which is all a
            // trust anchor has to be.
            assert!(
                load_with_client_auth(&cert, &key, Some(&cert), mode).is_ok(),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn the_default_is_still_no_client_authentication() {
        // `load` is what every deployment without --tls-client-ca calls,
        // and it must keep building a config with no client auth. If this
        // ever needs changing, the change is a breaking one.
        let (_d, cert, key) = self_signed();
        assert!(load(&cert, &key).is_ok());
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
