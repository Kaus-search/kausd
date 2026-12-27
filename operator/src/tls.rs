//! The operator's own TLS client: what it trusts, and under which name.
//!
//! wagond serves HTTPS when it is given `--tls-cert` and `--tls-key`. Until
//! this module existed the operator could not talk to a pod in that state at
//! all — [`crate::wagond`] opened a `TcpStream` and handed it straight to
//! hyper's HTTP/1 client — so index reconciliation, pre-rollout snapshots and
//! failover promotion all failed on exactly the deployment the project
//! recommends. This is the client half of that story.
//!
//! # 1. Which TLS stack, and does it duplicate one already here
//!
//! rustls 0.23 with the **ring** provider, via `tokio-rustls`. Nothing new:
//! `kube`'s client already links all of it (`cargo tree -i rustls`), so this
//! module uses the stack the binary was already carrying rather than adding a
//! second one. The `Cargo.toml` entries are `default-features = false`
//! precisely so that rustls' and tokio-rustls' default `aws_lc_rs` provider
//! does not sneak a second crypto library — and a C toolchain — into the
//! build. We also pass the provider explicitly to
//! [`rustls::ClientConfig::builder_with_provider`] rather than relying on the
//! process-wide default, so that whatever `kube` does or does not install at
//! startup cannot change what the operator's own client is built from.
//!
//! Not `hyper-rustls`, which is also already in the graph: it is shaped around
//! `hyper-util`'s pooling client, and [`crate::wagond`] deliberately makes one
//! connection per request to pods that may be mid-rollout. `tokio-rustls`
//! gives us the single piece we need — a stream to hand to the same
//! `hyper::client::conn::http1::handshake` call as before.
//!
//! # 2. What it trusts
//!
//! The certificate wagond serves is the user's: usually cert-manager with a
//! private issuer, sometimes a bundle mounted by hand. `config.extraEnv` is a
//! `map<string,string>` and cannot reference a Secret, so where the CA comes
//! from is a CRD field of its own — `spec.tls.caSecret` or
//! `spec.tls.caConfigMap`, see [`crate::crd::TlsSpec`].
//!
//! With neither set, the trust anchors are the operator image's own store
//! (`/etc/ssl/certs` in the distroless runtime), read through
//! `rustls-native-certs`. That covers a publicly-issued certificate and the
//! clusters that inject a trust bundle into every container, and it fails
//! loudly rather than quietly for a private CA: the handshake reports
//! `UnknownIssuer`, which the `IndicesReconciled` condition quotes verbatim.
//! There is no path through this module that ends in "trust it anyway"
//! without [`TlsSpec::insecure_skip_verify`](crate::crd::TlsSpec) being set by
//! hand.
//!
//! # 3. Server-name verification
//!
//! The operator addresses pods by per-pod DNS,
//! `{sts}-{ordinal}.{headless}.{ns}.svc`, and by default that is the name the
//! certificate must cover — same string in the SNI extension and in the SAN
//! check. A cert-manager Certificate with
//! `dnsNames: ["*.demo-headless.search.svc"]` satisfies it.
//!
//! When a certificate does not cover those names the handshake fails with
//! `NotValidForName`, and there are two ways out, in this order:
//!
//! - `spec.tls.serverName` — verify every pod's certificate against one name
//!   you choose instead of the pod's own. This is still full verification:
//!   the chain must still reach a trusted CA, and the certificate must still
//!   carry that name. It is the right answer for a single certificate shared
//!   by every pod and issued for the Service name.
//! - `spec.tls.insecureSkipVerify` — verify nothing at all. Named for what it
//!   gives up, never a default, and documented on the field as accepting any
//!   certificate from anybody who can answer on the address.
//!
//! # 4. Mixed and plain-HTTP clusters
//!
//! Nothing here runs unless the pods actually serve TLS, which is decided by
//! [`crate::resources::serves_tls`] reading the same `config.extraEnv` that
//! configures wagond. A cluster without those keys gets `None` for its TLS
//! client and the byte-for-byte code path it had before this module existed.

use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_rustls::TlsConnector;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "{origin} holds no PEM certificate; a CA bundle must contain at least one \
             -----BEGIN CERTIFICATE----- block"
    )]
    NoCertificates { origin: String },
    #[error("{origin} is not a readable PEM CA bundle: {source}")]
    Pem {
        origin: String,
        #[source]
        source: rustls::pki_types::pem::Error,
    },
    #[error("{origin} holds {bad} certificate(s) rustls will not parse; first error: {source}")]
    Certificate {
        origin: String,
        bad: usize,
        #[source]
        source: rustls::Error,
    },
    #[error("reading this container's own trust store (/etc/ssl/certs): {source}")]
    NativeRoots {
        #[source]
        source: std::io::Error,
    },
    #[error(
        "this container's own trust store holds no usable CA certificates, so every \
             wagond certificate would be rejected. Name the CA with spec.tls.caSecret or \
             spec.tls.caConfigMap"
    )]
    NoNativeRoots,
    #[error("building the TLS client: {source}")]
    Build {
        #[source]
        source: rustls::Error,
    },
    #[error("{name:?} cannot be verified against a certificate: {source}")]
    ServerName {
        name: String,
        #[source]
        source: rustls::pki_types::InvalidDnsNameError,
    },
}

/// A PEM CA bundle and where it came from, for the error message.
pub struct CaBundle<'a> {
    /// Something a human can act on, e.g. `Secret search/wagond-ca key ca.crt`.
    pub origin: String,
    pub pem: &'a [u8],
}

/// The operator's client-side TLS settings for one cluster.
///
/// Built once per reconcile pass and shared by every [`crate::wagond::Node`]
/// in it: the handshake re-reads nothing, and the session cache that comes
/// with the `ClientConfig` is then shared across the pass's requests.
#[derive(Clone)]
pub struct Tls {
    config: Arc<ClientConfig>,
    /// Verify against this name instead of the pod's own address. `None` is
    /// the default and means the pod's per-pod DNS name.
    server_name: Option<String>,
    /// Where the trust anchors came from. Only ever used in log lines.
    trust: Arc<str>,
}

impl Tls {
    /// Build a client.
    ///
    /// `ca` is the user's bundle, or `None` to use the container's own trust
    /// store. `insecure_skip_verify` is the explicit opt-out.
    pub fn new(
        ca: Option<CaBundle<'_>>,
        insecure_skip_verify: bool,
        server_name: Option<String>,
    ) -> Result<Tls, Error> {
        let (roots, trust) = match (&ca, insecure_skip_verify) {
            // A bundle the user named is parsed whether or not it will be
            // used: one that is wrong *and* currently ignored is worth
            // knowing about before somebody turns verification back on.
            (Some(bundle), _) => (roots_from_pem(bundle)?, bundle.origin.clone()),
            // Nothing named and nothing to verify. Deliberately does not go
            // looking for a trust store, because a minimal image may not
            // have one and failing to find it would be a confusing way to
            // refuse a request that was never going to check a certificate.
            (None, true) => (RootCertStore::empty(), String::new()),
            (None, false) => (native_roots()?, "this container's trust store".to_string()),
        };

        let provider = provider();
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|source| Error::Build { source })?;

        let mut config = if insecure_skip_verify {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(TrustAnything(provider)))
                .with_no_client_auth()
        } else {
            builder.with_root_certificates(roots).with_no_client_auth()
        };

        // wagond offers `h2` first and `http/1.1` second, and the protocol is
        // chosen from what the client offers. This client speaks HTTP/1 only
        // (see `wagond::Node::send_inner`), so it must offer only HTTP/1 —
        // offer h2 as well and the handshake can settle on it, after which
        // the two ends are speaking different protocols down one socket.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];

        Ok(Tls {
            config: Arc::new(config),
            server_name,
            trust: if insecure_skip_verify {
                Arc::from("nothing (spec.tls.insecureSkipVerify is set)")
            } else {
                Arc::from(trust.as_str())
            },
        })
    }

    pub fn connector(&self) -> TlsConnector {
        TlsConnector::from(self.config.clone())
    }

    /// The name this connection's certificate is checked against: the
    /// `spec.tls.serverName` override if there is one, otherwise the pod's
    /// own address — which is what we dialled, and the only name whose match
    /// proves we are talking to the pod we meant to.
    pub fn name_for(&self, host: &str) -> Result<ServerName<'static>, Error> {
        let name = self.name_str(host).to_string();
        ServerName::try_from(name.clone()).map_err(|source| Error::ServerName { name, source })
    }

    /// The same name, unparsed, for the error message.
    ///
    /// `ServerName`'s own `Debug` renders an IP as
    /// `IpAddress(V4(Ipv4Addr([127, 0, 0, 1])))`, which is not what anybody
    /// reading a condition at 3am needs to see.
    pub fn name_str<'a>(&'a self, host: &'a str) -> &'a str {
        self.server_name.as_deref().unwrap_or(host)
    }

    /// For the log line that says what this pass is trusting.
    pub fn trust(&self) -> &str {
        &self.trust
    }
}

/// Two `Tls` values are the same client, not two clients with equal settings.
///
/// Hand-written because `rustls::ClientConfig` is not `PartialEq` and has no
/// business being: it owns a session cache and a key log. `Node` derives
/// equality and tests compare nodes, so what is wanted here is identity, and
/// identity is what the `Arc` already gives us.
impl PartialEq for Tls {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.config, &other.config) && self.server_name == other.server_name
    }
}

impl Eq for Tls {}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls")
            .field("trust", &self.trust)
            .field("server_name", &self.server_name)
            .finish()
    }
}

/// The crypto provider, built once.
///
/// Explicit rather than `install_default()`: the process-wide default is a
/// single global that `kube` may also want to set, and a client whose cipher
/// suites depend on who called `install_default()` first is a client nobody
/// can reason about.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| {
            // Deprecated since rustls 0.23.48 for one stated reason: ring has
            // no post-quantum key exchange. There is no undeprecated way to
            // build the ring provider — `secure_random` and `key_provider`
            // are private to that module — so the choice is this `allow` or
            // aws-lc-rs, which is the second crypto stack the whole dependency
            // section exists to avoid. The traffic is the operator talking to
            // pods on the cluster network inside one reconcile pass; "harvest
            // now, decrypt later" is not the threat model, and the day kube
            // moves off ring this follows it rather than leading it.
            #[allow(deprecated)]
            Arc::new(rustls::crypto::ring::default_provider())
        })
        .clone()
}

fn roots_from_pem(bundle: &CaBundle<'_>) -> Result<RootCertStore, Error> {
    let mut certs: Vec<CertificateDer<'static>> = Vec::new();
    for item in CertificateDer::pem_slice_iter(bundle.pem) {
        certs.push(item.map_err(|source| Error::Pem {
            origin: bundle.origin.clone(),
            source,
        })?);
    }
    if certs.is_empty() {
        return Err(Error::NoCertificates {
            origin: bundle.origin.clone(),
        });
    }

    let mut roots = RootCertStore::empty();
    let total = certs.len();
    let (added, _ignored) = roots.add_parsable_certificates(certs);
    if added == 0 {
        // Every certificate in the bundle was PEM but not an X.509 rustls
        // will use. Trusting none of them silently would mean every pod
        // rejected with `UnknownIssuer` and no hint as to why.
        return Err(Error::Certificate {
            origin: bundle.origin.clone(),
            bad: total,
            source: rustls::Error::General(
                "no certificate in the bundle could be used as a trust anchor".to_string(),
            ),
        });
    }
    Ok(roots)
}

fn native_roots() -> Result<RootCertStore, Error> {
    let found = rustls_native_certs::load_native_certs();
    // `load_native_certs` reports partial failure: it can return usable certs
    // *and* errors. Usable certs win; the errors only matter when there are
    // none, which is the case this has to be loud about.
    if found.certs.is_empty() {
        return match found.errors.into_iter().next() {
            Some(e) => Err(Error::NativeRoots {
                source: std::io::Error::other(e.to_string()),
            }),
            None => Err(Error::NoNativeRoots),
        };
    }
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(found.certs);
    if roots.is_empty() {
        return Err(Error::NoNativeRoots);
    }
    Ok(roots)
}

/// The `spec.tls.insecureSkipVerify` verifier: accepts every certificate.
///
/// Deliberately not clever. It does not check the name, the chain, the dates
/// or the issuer, which is exactly what the field's documentation says it
/// does, and it is unreachable unless that field is set to `true` by hand.
///
/// The two signature callbacks below are *not* a softening of that: they
/// verify that the peer actually holds the private key for the certificate it
/// sent, using the same provider as a real handshake. Returning a blanket
/// "valid" there as well would break the handshake's own integrity rather
/// than just its authentication, and would let an attacker replay someone
/// else's certificate without holding the key.
#[derive(Debug)]
struct TrustAnything(Arc<CryptoProvider>);

impl ServerCertVerifier for TrustAnything {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOT_A_CERT: &[u8] =
        b"-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydA==\n-----END CERTIFICATE-----\n";

    #[test]
    fn an_empty_bundle_is_refused_rather_than_trusted() {
        let err = Tls::new(
            Some(CaBundle {
                origin: "Secret search/ca key ca.crt".to_string(),
                pem: b"# nothing here\n",
            }),
            false,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::NoCertificates { .. }),
            "{err}: an empty bundle must not build a client that trusts nothing silently"
        );
        assert!(err.to_string().contains("Secret search/ca key ca.crt"));
    }

    #[test]
    fn a_bundle_of_unusable_certificates_is_refused() {
        let err = Tls::new(
            Some(CaBundle {
                origin: "ConfigMap search/ca key ca.crt".to_string(),
                pem: NOT_A_CERT,
            }),
            false,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, Error::Certificate { bad: 1, .. }), "{err}");
    }

    /// The name on the wire is the pod's own unless the spec overrides it.
    #[test]
    fn the_verified_name_is_the_pods_own_by_default() {
        let tls = Tls::new(None, true, None).unwrap();
        let name = tls.name_for("demo-0.demo-headless.search.svc").unwrap();
        assert_eq!(
            name,
            ServerName::try_from("demo-0.demo-headless.search.svc").unwrap()
        );
    }

    #[test]
    fn server_name_overrides_the_pods_own() {
        let tls = Tls::new(None, true, Some("wagond.search.svc".to_string())).unwrap();
        let name = tls.name_for("demo-0.demo-headless.search.svc").unwrap();
        assert_eq!(name, ServerName::try_from("wagond.search.svc").unwrap());
    }

    /// An IP literal is a valid server name, verified against an IP SAN.
    #[test]
    fn an_ip_address_is_a_server_name_too() {
        let tls = Tls::new(None, true, None).unwrap();
        assert!(matches!(
            tls.name_for("127.0.0.1").unwrap(),
            ServerName::IpAddress(_)
        ));
    }

    /// Offering h2 would let wagond pick it, and this client cannot speak it.
    #[test]
    fn the_client_offers_http1_only() {
        let tls = Tls::new(None, true, None).unwrap();
        assert_eq!(tls.config.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }
}
