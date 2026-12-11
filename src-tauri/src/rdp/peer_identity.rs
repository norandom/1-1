//! Same-connection TLS proof for the desktop, credential tests and folder grants.

pub(crate) mod pins;

use std::{io, net::Ipv6Addr, sync::Arc, time::Duration};

use ironrdp_pdu::nego::{ConnectionConfirm, ConnectionRequest, RequestFlags, SecurityProtocol};
use ironrdp_pdu::x224::X224;
use ironrdp_tokio::TokioFramed;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    WebPkiSupportedAlgorithms, ring, verify_tls12_signature, verify_tls13_signature,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_rustls::{TlsConnector, client::TlsStream};
use x509_cert::der::{Decode, Encode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub(crate) name: ServerName<'static>,
    pub(crate) port: u16,
}

/// The resolver needs the configured DNS name, including its optional root dot.
/// TLS and endpoint pins use the canonical name independently of that spelling.
pub(crate) struct ConnectionTarget<'a> {
    resolver_host: &'a str,
    pub(crate) endpoint: Endpoint,
}

impl<'a> ConnectionTarget<'a> {
    pub(crate) fn new(host: &'a str, port: u16) -> io::Result<Self> {
        let (resolver_host, name) =
            if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                (ip, ip.parse::<Ipv6Addr>().map_err(io::Error::other)?.into())
            } else {
                let canonical = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
                if canonical.ends_with('.') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid DNS name",
                    ));
                }
                (
                    host,
                    ServerName::try_from(canonical).map_err(io::Error::other)?,
                )
            };
        Ok(Self {
            resolver_host,
            endpoint: Endpoint { name, port },
        })
    }

    pub(crate) fn socket_target(&self) -> (&str, u16) {
        (self.resolver_host, self.endpoint.port)
    }
}

/// The endpoint-pin and folder-grant key: `host:port`, IPv6 in brackets.
pub(crate) fn endpoint_key(endpoint: &Endpoint) -> String {
    let host = endpoint.name.to_str();
    if host.contains(':') {
        format!("[{host}]:{}", endpoint.port)
    } else {
        format!("{host}:{}", endpoint.port)
    }
}

/// The displayed form of a server key: `SHA256:` and unpadded base64.
pub(crate) fn fingerprint(hash: &[u8; 32]) -> String {
    use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
    format!("SHA256:{}", STANDARD_NO_PAD.encode(hash))
}

/// The key of a saved host's address, or `None` when it is not a valid target.
pub(crate) fn host_endpoint_key(host: &str, port: u16) -> Option<String> {
    ConnectionTarget::new(host, port)
        .ok()
        .map(|target| endpoint_key(&target.endpoint))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum KeyKind {
    TlsSpki,
    LegacyRsa,
}

/// SHA-256 over the legacy RSA key as presented: modulus, little-endian
/// without padding, then the exponent as four little-endian bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LegacyKeyId(pub(crate) [u8; 32]);

/// What is confirmed for one address, read once per connection attempt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SavedIdentity {
    None,
    Tls(ConfirmedPin),
    Legacy(LegacyKeyId),
    /// A record this build cannot interpret. Matches nothing.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedIdentity {
    pub(crate) endpoint: Endpoint,
    pub(crate) kind: KeyKind,
    pub(crate) sha256: [u8; 32],
    /// The RSA modulus size for a legacy key.
    pub(crate) key_bits: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedPeer {
    pub(crate) endpoint: Endpoint,
    pub(crate) spki_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmedPin(ObservedPeer);

impl ConfirmedPin {
    /// Used by the native confirmation/pin store, after operator authorization.
    pub(crate) fn from_operator_confirmation(peer: ObservedPeer) -> Self {
        Self(peer)
    }

    /// The confirmed key, to show its fingerprint.
    pub(crate) fn spki_sha256(&self) -> [u8; 32] {
        self.0.spki_sha256
    }
}

/// Why a connection refused the server's identity before any credential or share was released.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "cause",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum IdentityRefusal {
    /// No identity is confirmed and the certificate is not valid for the address.
    Unconfirmed {
        endpoint: String,
        kind: KeyKind,
        observed_fingerprint: String,
    },
    /// An identity is confirmed and the server presented another key, or a key of the other kind.
    Changed {
        endpoint: String,
        kind: KeyKind,
        observed_fingerprint: Option<String>,
        confirmed_fingerprint: Option<String>,
    },
    /// The saved identities could not be read.
    StoreUnreadable { endpoint: String },
}

impl std::fmt::Display for IdentityRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unconfirmed {
                endpoint,
                observed_fingerprint,
                ..
            } => write!(
                f,
                "Server identity for {endpoint} is not confirmed yet (presented {observed_fingerprint})."
            ),
            Self::Changed {
                endpoint,
                observed_fingerprint,
                confirmed_fingerprint,
                ..
            } => match (observed_fingerprint, confirmed_fingerprint) {
                (Some(observed), Some(confirmed)) => write!(
                    f,
                    "Server identity for {endpoint} changed (presented {observed}, confirmed {confirmed})."
                ),
                (Some(observed), None) => write!(
                    f,
                    "Server identity for {endpoint} does not match the saved identity (presented {observed})."
                ),
                (None, Some(confirmed)) => write!(
                    f,
                    "Server identity for {endpoint} uses a different key kind than the confirmed identity ({confirmed})."
                ),
                (None, None) => write!(
                    f,
                    "Server identity for {endpoint} does not match the saved identity."
                ),
            },
            Self::StoreUnreadable { endpoint } => write!(
                f,
                "Could not read saved server identities for {endpoint}; refusing connection."
            ),
        }
    }
}

impl std::error::Error for IdentityRefusal {}

/// A TLS stream whose server identity has been verified against `SavedIdentity`.
pub(crate) struct VerifiedTls<S> {
    stream: TlsStream<S>,
    server_public_key: Vec<u8>,
    observed: ObservedPeer,
}

impl<S> VerifiedTls<S> {
    /// Whether this connection presents the key a folder was granted for.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "consumed by folder_share::attach in task 2.2")
    )]
    pub(crate) fn presents(&self, pin: &ConfirmedPin) -> bool {
        self.observed == pin.0
    }

    pub(crate) fn identity(&self) -> &ObservedPeer {
        &self.observed
    }

    pub(crate) fn into_parts(self) -> (TlsStream<S>, Vec<u8>) {
        (self.stream, self.server_public_key)
    }
}

/// This proof borrows the observed identity from a completed TLS connection.
pub(crate) struct VerifiedPeer<'a>(&'a ObservedPeer);

impl VerifiedPeer<'_> {
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "used when a share or credential test requires trust"
        )
    )]
    pub(crate) fn identity(&self) -> &ObservedPeer {
        self.0
    }
}

pub(crate) struct SignedTls<S> {
    stream: TlsStream<S>,
    server_public_key: Vec<u8>,
    observed: ObservedPeer,
}

impl<S: AsyncRead + AsyncWrite + Unpin> SignedTls<S> {
    pub(crate) async fn into_verified(
        self,
        saved: &SavedIdentity,
    ) -> Result<VerifiedTls<S>, IdentityRefusal> {
        self.into_verified_with_roots(saved, None).await
    }

    async fn into_verified_with_roots(
        mut self,
        saved: &SavedIdentity,
        test_roots: Option<&RootCertStore>,
    ) -> Result<VerifiedTls<S>, IdentityRefusal> {
        let endpoint = endpoint_key(&self.observed.endpoint);
        let observed_fp = fingerprint(&self.observed.spki_sha256);
        let accepted = match saved {
            SavedIdentity::Tls(pin) => {
                if self.observed == pin.0 {
                    Ok(())
                } else {
                    Err(IdentityRefusal::Changed {
                        endpoint,
                        kind: KeyKind::TlsSpki,
                        observed_fingerprint: Some(observed_fp),
                        confirmed_fingerprint: Some(fingerprint(&pin.spki_sha256())),
                    })
                }
            }
            SavedIdentity::Legacy(legacy_key) => Err(IdentityRefusal::Changed {
                endpoint,
                kind: KeyKind::TlsSpki,
                observed_fingerprint: Some(observed_fp),
                confirmed_fingerprint: Some(fingerprint(&legacy_key.0)),
            }),
            SavedIdentity::Unknown => Err(IdentityRefusal::Changed {
                endpoint,
                kind: KeyKind::TlsSpki,
                observed_fingerprint: Some(observed_fp),
                confirmed_fingerprint: None,
            }),
            SavedIdentity::None => {
                let chain_ok = match test_roots {
                    Some(roots) => self.verify_chain(roots).is_ok(),
                    None => match load_native_roots().await {
                        Ok(roots) => self.verify_chain(&roots).is_ok(),
                        Err(_) => false,
                    },
                };
                if chain_ok {
                    Ok(())
                } else {
                    Err(IdentityRefusal::Unconfirmed {
                        endpoint,
                        kind: KeyKind::TlsSpki,
                        observed_fingerprint: observed_fp,
                    })
                }
            }
        };
        match accepted {
            Ok(()) => Ok(VerifiedTls {
                stream: self.stream,
                server_public_key: self.server_public_key,
                observed: self.observed,
            }),
            Err(refusal) => {
                let _ = self.stream.shutdown().await;
                Err(refusal)
            }
        }
    }
}

async fn load_native_roots() -> io::Result<RootCertStore> {
    tokio::task::spawn_blocking(|| {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        roots
    })
    .await
    .map_err(io::Error::other)
}

impl<S> SignedTls<S> {
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "temporarily retained for session/share callers until task 2.2"
        )
    )]
    pub(crate) async fn verify(&self, pin: Option<&ConfirmedPin>) -> io::Result<VerifiedPeer<'_>> {
        if let Some(pin) = pin {
            if self.observed != pin.0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "server identity changed",
                ));
            }
            return Ok(VerifiedPeer(&self.observed));
        }
        let roots = load_native_roots().await?;
        self.verify_chain(&roots)
    }

    fn verify_chain(&self, roots: &RootCertStore) -> io::Result<VerifiedPeer<'_>> {
        let (leaf, intermediates) = self
            .stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.split_first())
            .ok_or_else(|| io::Error::other("missing server certificate"))?;
        let certificate =
            rustls::server::ParsedCertificate::try_from(leaf).map_err(io::Error::other)?;
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &certificate,
            roots,
            intermediates,
            UnixTime::now(),
            ring::default_provider()
                .signature_verification_algorithms
                .all,
        )
        .map_err(io::Error::other)?;
        rustls::client::verify_server_name(&certificate, &self.observed.endpoint.name)
            .map_err(io::Error::other)?;
        Ok(VerifiedPeer(&self.observed))
    }

    /// For tests elsewhere: the identity this connection presented.
    #[cfg(test)]
    pub(crate) fn observed(&self) -> &ObservedPeer {
        &self.observed
    }

    pub(crate) fn into_parts(self) -> (TlsStream<S>, Vec<u8>) {
        (self.stream, self.server_public_key)
    }
}

/// Establish possession of the leaf key before deciding whether the endpoint is
/// trusted. This permits an ordinary desktop on a self-signed host and a
/// credential-free review of that host. Only `SignedTls::verify` issues proof.
#[derive(Debug)]
struct SignatureVerifier(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for SignatureVerifier {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, sig, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, sig, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

pub(crate) async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    endpoint: &Endpoint,
) -> io::Result<SignedTls<S>> {
    handshake_with_key_log(stream, endpoint, Some(rustls::KeyLogFile::new())).await
}

/// Credential checks always pass None, even when SSLKEYLOGFILE is configured.
pub(super) async fn handshake_with_key_log<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    endpoint: &Endpoint,
    key_log: Option<rustls::KeyLogFile>,
) -> io::Result<SignedTls<S>> {
    let provider = Arc::new(ring::default_provider());
    let verifier = SignatureVerifier(provider.signature_verification_algorithms);
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    if let Some(key_log) = key_log {
        config.key_log = Arc::new(key_log);
    }
    config.resumption = rustls::client::Resumption::disabled();
    let mut stream = TlsConnector::from(Arc::new(config))
        .connect(endpoint.name.clone(), stream)
        .await?;
    stream.flush().await?;
    let leaf = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .ok_or_else(|| io::Error::other("missing server certificate"))?;
    let certificate = x509_cert::Certificate::from_der(leaf).map_err(io::Error::other)?;
    let spki = certificate
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(io::Error::other)?;
    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&certificate)
        .ok_or_else(|| io::Error::other("missing CredSSP public key"))?
        .to_vec();
    Ok(SignedTls {
        stream,
        server_public_key,
        observed: ObservedPeer {
            endpoint: endpoint.clone(),
            spki_sha256: Sha256::digest(spki).into(),
        },
    })
}

/// X.224 precedes the ClientHello. Extra plaintext at that boundary cannot
/// become application data on the authenticated TLS stream.
pub(super) fn take_upgrade_stream<S>(framed: TokioFramed<S>) -> io::Result<S> {
    let (stream, leftover) = framed.into_inner();
    if !leftover.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected data after X.224 negotiation",
        ));
    }
    Ok(stream)
}

/// Review obtains a candidate only. The signature is checked, then this
/// connection closes without credentials, static channels or application data.
pub(crate) async fn discover(target: &ConnectionTarget<'_>) -> io::Result<ObservedPeer> {
    discover_with(target, None).await
}

/// Like [`discover`], but the key must already be trusted: a valid chain
/// for the endpoint's name, or the operator-confirmed pin. A folder grant is
/// offered only for a trusted key; confirming a pin alone grants nothing.
pub(crate) async fn discover_trusted(
    target: &ConnectionTarget<'_>,
    pin: Option<&ConfirmedPin>,
) -> io::Result<ObservedPeer> {
    discover_with(target, Some(pin)).await
}

async fn discover_with(
    target: &ConnectionTarget<'_>,
    trust: Option<Option<&ConfirmedPin>>,
) -> io::Result<ObservedPeer> {
    tokio::time::timeout(Duration::from_secs(15), async {
        let stream = tokio::net::TcpStream::connect(target.socket_target()).await?;
        discover_on_stream(stream, &target.endpoint, trust).await
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "server identity discovery timed out",
        )
    })?
}

async fn discover_on_stream<S: AsyncRead + AsyncWrite + Unpin + Send + Sync>(
    mut stream: S,
    endpoint: &Endpoint,
    trust: Option<Option<&ConfirmedPin>>,
) -> io::Result<ObservedPeer> {
    let request = X224(ConnectionRequest {
        nego_data: None,
        flags: RequestFlags::empty(),
        protocol: SecurityProtocol::SSL | SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX,
        correlation_info: None,
    });
    stream
        .write_all(&ironrdp_core::encode_vec(&request).map_err(io::Error::other)?)
        .await?;
    let mut framed = TokioFramed::new(stream);
    let (_, reply) = framed.read_pdu().await?;
    match ironrdp_core::decode::<X224<ConnectionConfirm>>(&reply)
        .map_err(io::Error::other)?
        .0
    {
        ConnectionConfirm::Response {
            protocol: SecurityProtocol::SSL | SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX,
            ..
        } => (),
        _ => return Err(io::Error::other("server did not select TLS")),
    }
    let tls = handshake(take_upgrade_stream(framed)?, endpoint).await?;
    match trust {
        None => {
            let SignedTls {
                mut stream,
                observed,
                ..
            } = tls;
            stream.shutdown().await?;
            Ok(observed)
        }
        Some(pin) => {
            let saved = match pin {
                Some(pin) => SavedIdentity::Tls(pin.clone()),
                None => SavedIdentity::None,
            };
            let verified = tls
                .into_verified(&saved)
                .await
                .map_err(|refusal| match refusal {
                    IdentityRefusal::Changed { .. } => {
                        io::Error::new(io::ErrorKind::PermissionDenied, refusal.to_string())
                    }
                    other => io::Error::other(other.to_string()),
                })?;
            let observed = verified.identity().clone();
            let (mut stream, _) = verified.into_parts();
            stream.shutdown().await?;
            Ok(observed)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
