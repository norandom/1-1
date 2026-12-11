use std::sync::Arc;

use super::*;
use rustls::crypto::ring;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{ServerConfig, SupportedProtocolVersion, version};
use tokio::io::duplex;
use tokio::io::{AsyncReadExt as _, DuplexStream};
use tokio_rustls::TlsAcceptor;

pub(crate) const SERVER: &[u8] = include_bytes!("fixtures/server.der");
pub(crate) const SERVER_KEY: &[u8] = include_bytes!("fixtures/server-key.der");
pub(crate) const OTHER_KEY: &[u8] = include_bytes!("fixtures/self-signed-key.der");
pub(crate) const SELF_SIGNED: &[u8] = include_bytes!("fixtures/self-signed.der");
const CA: &[u8] = include_bytes!("fixtures/ca.der");

pub(crate) fn endpoint(host: &str, port: u16) -> Endpoint {
    ConnectionTarget::new(host, port).unwrap().endpoint
}

#[test]
fn transport_target_preserves_absolute_and_relative_dns_names() {
    for (configured_host, dial_host) in [
        ("build.", "build."),
        ("build", "build"),
        ("[2001:db8::10]", "2001:db8::10"),
        ("2001:db8::10", "2001:db8::10"),
    ] {
        let target = ConnectionTarget::new(configured_host, 3391).unwrap();
        assert_eq!(target.socket_target(), (dial_host, 3391));
    }
    assert_eq!(endpoint("build.", 3391), endpoint("build", 3391));
}

fn fixture_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(CA)).unwrap();
    roots
}

/// A real TLS handshake with a fixture server over an in-memory pipe.
pub(crate) async fn fixture(
    endpoint: &Endpoint,
    cert: &'static [u8],
    key: &'static [u8],
    version: &'static SupportedProtocolVersion,
) -> io::Result<SignedTls<DuplexStream>> {
    let (client_io, server_io) = duplex(65536);
    let acceptor = server(version, cert, key);
    let (client, _) = tokio::join!(handshake(client_io, endpoint), acceptor.accept(server_io));
    client
}

fn server(
    version: &'static SupportedProtocolVersion,
    cert: &'static [u8],
    key: &'static [u8],
) -> TlsAcceptor {
    let provider = Arc::new(ring::default_provider());
    let key = provider
        .key_provider
        .load_private_key(PrivatePkcs8KeyDer::from(key).into())
        .unwrap();
    // Choosing the signing key independently lets the fixture exercise a real
    // handshake whose CertificateVerify signature disagrees with the leaf.
    let resolver = SingleCertAndKey::from(CertifiedKey::new(vec![CertificateDer::from(cert)], key));
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    config.send_tls13_tickets = 0;
    TlsAcceptor::from(Arc::new(config))
}

#[tokio::test]
async fn rejects_bad_server_signature_on_tls12_and_tls13() {
    for version in [&version::TLS12, &version::TLS13] {
        let client = fixture(
            &endpoint("desktop.example.test", 3389),
            SERVER,
            OTHER_KEY,
            version,
        )
        .await;
        assert!(
            client.is_err(),
            "accepted an invalid {:?} server signature",
            version.version
        );
    }
}

#[tokio::test]
async fn trusted_chain_checks_dns_and_ip_sans_and_returns_der_spki() {
    const HASH: [u8; 32] = [
        0xbc, 0x1b, 0x18, 0xe4, 0xfc, 0xc7, 0xcf, 0xb4, 0xc2, 0xbf, 0xf5, 0x23, 0xb3, 0x8f, 0x33,
        0x2e, 0x4c, 0xeb, 0xcd, 0x31, 0x17, 0x87, 0x63, 0xf8, 0xb9, 0x00, 0xee, 0x35, 0x91, 0xc7,
        0xe8, 0x06,
    ];
    for host in ["Desktop.Example.Test.", "192.0.2.10", "[2001:db8::10]"] {
        let destination = endpoint(host, 3391);
        let tls = fixture(&destination, SERVER, SERVER_KEY, &version::TLS12)
            .await
            .unwrap();
        let verified = tls
            .into_verified_with_roots(&SavedIdentity::None, Some(&fixture_roots()))
            .await
            .unwrap();
        assert_eq!(verified.identity().spki_sha256, HASH);
        assert_eq!(verified.identity().endpoint, destination);
    }
    assert_eq!(
        endpoint("DESKTOP.Example.Test.", 3389),
        endpoint("desktop.example.test", 3389)
    );
    assert_eq!(
        endpoint("[2001:db8:0::10]", 3389),
        endpoint("2001:db8::10", 3389)
    );
    assert!(ConnectionTarget::new("[desktop.example.test]", 3389).is_err());
    assert!(ConnectionTarget::new("desktop.example.test..", 3389).is_err());
    for host in ["wrong.example.test", "192.0.2.11", "2001:db8::11"] {
        let tls = fixture(&endpoint(host, 3389), SERVER, SERVER_KEY, &version::TLS13)
            .await
            .unwrap();
        assert!(
            tls.into_verified_with_roots(&SavedIdentity::None, Some(&fixture_roots()))
                .await
                .is_err()
        );
    }
}

#[test]
fn upgrade_rejects_surplus_plaintext_after_x224() {
    let (client_io, _server_io) = duplex(1024);
    let framed = TokioFramed::new_with_leftover(client_io, (&b"extra"[..]).into());
    assert_eq!(
        take_upgrade_stream(framed).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[tokio::test]
async fn confirmed_pin_requires_same_host_port_and_signed_key_on_each_socket() {
    let destination = endpoint("desktop.example.test", 3389);
    let first = fixture(&destination, SELF_SIGNED, OTHER_KEY, &version::TLS13)
        .await
        .unwrap();
    let observed = first.observed().clone();
    assert!(
        first
            .into_verified_with_roots(&SavedIdentity::None, Some(&fixture_roots()))
            .await
            .is_err()
    );
    let pin = ConfirmedPin::from_operator_confirmation(observed);
    let next = fixture(&destination, SELF_SIGNED, OTHER_KEY, &version::TLS12)
        .await
        .unwrap();
    assert!(
        next.into_verified(&SavedIdentity::Tls(pin.clone()))
            .await
            .is_ok()
    );

    for other in [
        endpoint("other.example.test", 3389),
        endpoint("desktop.example.test", 3390),
    ] {
        let tls = fixture(&other, SELF_SIGNED, OTHER_KEY, &version::TLS13)
            .await
            .unwrap();
        assert!(
            tls.into_verified(&SavedIdentity::Tls(pin.clone()))
                .await
                .is_err()
        );
    }
    let rotated = fixture(&destination, SERVER, SERVER_KEY, &version::TLS13)
        .await
        .unwrap();
    assert!(
        rotated
            .into_verified(&SavedIdentity::Tls(pin))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn discovery_negotiates_without_identity_then_closes_without_application_data() {
    let (client_io, server_io) = duplex(65536);
    let destination = endpoint("desktop.example.test", 3389);
    let responder = respond_to_review(server_io);
    let (discovered, ()) =
        tokio::join!(discover_on_stream(client_io, &destination, None), responder);
    let candidate: ObservedPeer = discovered.unwrap();
    assert_eq!(candidate.endpoint, destination);
    let next = fixture(&destination, SELF_SIGNED, OTHER_KEY, &version::TLS13)
        .await
        .unwrap();
    assert!(
        next.into_verified_with_roots(&SavedIdentity::None, Some(&fixture_roots()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn trusted_discovery_needs_a_valid_chain_or_the_confirmed_pin() {
    async fn observe(
        destination: &Endpoint,
        cert: &'static [u8],
        key: &'static [u8],
    ) -> ConfirmedPin {
        let tls = fixture(destination, cert, key, &version::TLS13)
            .await
            .unwrap();
        ConfirmedPin::from_operator_confirmation(tls.observed)
    }
    let destination = endpoint("desktop.example.test", 3389);
    let pinned = observe(&destination, SELF_SIGNED, OTHER_KEY).await;
    let rotated = observe(&destination, SERVER, SERVER_KEY).await;
    for (pin, expected) in [
        (None, Err(io::ErrorKind::Other)),
        (Some(&pinned), Ok(())),
        (Some(&rotated), Err(io::ErrorKind::PermissionDenied)),
    ] {
        let (client_io, server_io) = duplex(65536);
        let (result, ()) = tokio::join!(
            discover_on_stream(client_io, &destination, Some(pin)),
            respond_to_review(server_io)
        );
        // The self-signed responder is trusted only through its own pin.
        assert_eq!(result.map(|_| ()).map_err(|e| e.kind()), expected);
    }
}

async fn respond_to_review<S: AsyncRead + AsyncWrite + Unpin + Send + Sync>(server_io: S) {
    use ironrdp_pdu::nego::ResponseFlags;
    let mut server_framed = TokioFramed::new(server_io);
    let (_, request) = server_framed.read_pdu().await.unwrap();
    let X224(req) = ironrdp_core::decode::<X224<ConnectionRequest>>(&request).unwrap();
    assert_eq!(req.nego_data, None);
    let (mut stream, leftover) = server_framed.into_inner();
    assert!(leftover.is_empty());
    let response = X224(ConnectionConfirm::Response {
        flags: ResponseFlags::empty(),
        protocol: SecurityProtocol::HYBRID,
    });
    stream
        .write_all(&ironrdp_core::encode_vec(&response).unwrap())
        .await
        .unwrap();
    let mut encrypted = server(&version::TLS13, SELF_SIGNED, OTHER_KEY)
        .accept(stream)
        .await
        .unwrap();
    let mut buffer = [0u8; 1];
    assert_eq!(encrypted.read(&mut buffer).await.unwrap(), 0);
}

#[tokio::test]
async fn review_confirms_self_signed_key_for_a_fresh_socket_and_rejects_rotation() {
    use super::pins::PinStore;
    use crate::store::library::LibraryStore;

    let dir = tempfile::tempdir().unwrap();
    let library = LibraryStore::open(dir.path().join("connections.json"));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let connection = library
        .create_connection(
            serde_json::from_value(serde_json::json!({
                "name": "Synthetic host", "host": "127.0.0.1", "port": port,
            }))
            .unwrap(),
        )
        .unwrap();
    let path = dir.path().join("server-pins.json");
    let pins = PinStore::new(path.clone());
    let host = pins.select(&library, &connection.id).unwrap();
    let target = ConnectionTarget::new(&host.host, host.port).unwrap();
    let (peer, ()) = tokio::join!(discover(&target), async {
        respond_to_review(listener.accept().await.unwrap().0).await
    });
    let peer = peer.unwrap();
    let review = pins
        .offer(
            &library,
            &host,
            ObservedIdentity {
                endpoint: peer.endpoint,
                kind: KeyKind::TlsSpki,
                sha256: peer.spki_sha256,
                key_bits: None,
            },
        )
        .unwrap();
    assert_eq!(review.endpoint, format!("127.0.0.1:{port}"));
    assert_eq!(review.kind, KeyKind::TlsSpki);
    assert_eq!(review.key_bits, None);
    assert!(review.previous_fingerprint.is_none());
    let destination = endpoint("127.0.0.1", port);
    assert!(pins.lookup(&destination).unwrap().is_none());
    pins.confirm(&library, review.selection).unwrap();
    assert!(pins.confirm(&library, review.selection).is_err());
    let reopened = PinStore::new(path);
    let pin = reopened.lookup(&destination).unwrap().unwrap();
    let next = fixture(&destination, SELF_SIGNED, OTHER_KEY, &version::TLS13)
        .await
        .unwrap();
    next.into_verified(&SavedIdentity::Tls(pin.clone()))
        .await
        .unwrap();
    let rotated = fixture(&destination, SERVER, SERVER_KEY, &version::TLS13)
        .await
        .unwrap();
    assert!(
        rotated
            .into_verified(&SavedIdentity::Tls(pin))
            .await
            .is_err()
    );
    assert!(
        reopened
            .lookup(&endpoint("another.test", port))
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .lookup(&endpoint("127.0.0.1", port - 1))
            .unwrap()
            .is_none()
    );
    let profile = std::fs::read_to_string(dir.path().join("connections.json")).unwrap();
    assert!(!profile.contains(&review.observed_fingerprint));
    assert!(!profile.contains("spki"));
}

#[tokio::test]
async fn into_verified_enforces_pin_exclusively_or_chain_and_name_and_reports_refusal() {
    let destination = endpoint("desktop.example.test", 3389);
    let roots = fixture_roots();

    // 1. Self-signed without a pin -> Unconfirmed
    let self_signed = fixture(&destination, SELF_SIGNED, OTHER_KEY, &version::TLS13)
        .await
        .unwrap();
    let self_signed_fp = fingerprint(&self_signed.observed().spki_sha256);
    let self_signed_pin = ConfirmedPin::from_operator_confirmation(self_signed.observed().clone());
    assert_eq!(
        self_signed
            .into_verified_with_roots(&SavedIdentity::None, Some(&roots))
            .await
            .err(),
        Some(IdentityRefusal::Unconfirmed {
            endpoint: "desktop.example.test:3389".into(),
            kind: KeyKind::TlsSpki,
            observed_fingerprint: self_signed_fp.clone(),
        })
    );

    // 2. CA-valid for the name without a pin -> accepted
    let ca_valid = fixture(&destination, SERVER, SERVER_KEY, &version::TLS13)
        .await
        .unwrap();
    let ca_hash = ca_valid.observed().spki_sha256;
    let ca_fp = fingerprint(&ca_hash);
    let verified_ca = ca_valid
        .into_verified_with_roots(&SavedIdentity::None, Some(&roots))
        .await
        .unwrap();
    assert_eq!(verified_ca.identity().spki_sha256, ca_hash);
    assert_eq!(verified_ca.identity().endpoint, destination);
    let (_, credssp_key) = verified_ca.into_parts();
    assert!(!credssp_key.is_empty());

    // 3. CA-valid for another name -> Unconfirmed
    let wrong_name = fixture(
        &endpoint("wrong.example.test", 3389),
        SERVER,
        SERVER_KEY,
        &version::TLS13,
    )
    .await
    .unwrap();
    assert_eq!(
        wrong_name
            .into_verified_with_roots(&SavedIdentity::None, Some(&roots))
            .await
            .err(),
        Some(IdentityRefusal::Unconfirmed {
            endpoint: "wrong.example.test:3389".into(),
            kind: KeyKind::TlsSpki,
            observed_fingerprint: ca_fp.clone(),
        })
    );

    // 4. Matching pin (self-signed, without consulting roots) -> accepted
    let pinned_tls = fixture(&destination, SELF_SIGNED, OTHER_KEY, &version::TLS12)
        .await
        .unwrap();
    let verified_pinned = pinned_tls
        .into_verified(&SavedIdentity::Tls(self_signed_pin.clone()))
        .await
        .unwrap();
    assert!(verified_pinned.presents(&self_signed_pin));
    assert_eq!(
        verified_pinned.identity().spki_sha256,
        self_signed_pin.spki_sha256()
    );

    // 5. Pin with a CA-valid other key -> Changed (pin overrides CA)
    let ca_other = fixture(&destination, SERVER, SERVER_KEY, &version::TLS13)
        .await
        .unwrap();
    assert_eq!(
        ca_other
            .into_verified_with_roots(&SavedIdentity::Tls(self_signed_pin.clone()), Some(&roots))
            .await
            .err(),
        Some(IdentityRefusal::Changed {
            endpoint: "desktop.example.test:3389".into(),
            kind: KeyKind::TlsSpki,
            observed_fingerprint: Some(ca_fp.clone()),
            confirmed_fingerprint: Some(self_signed_fp.clone()),
        })
    );

    // 6. Pin mismatch by host or port -> Changed
    for other in [
        endpoint("other.example.test", 3389),
        endpoint("desktop.example.test", 3390),
    ] {
        let tls = fixture(&other, SELF_SIGNED, OTHER_KEY, &version::TLS13)
            .await
            .unwrap();
        assert_eq!(
            tls.into_verified(&SavedIdentity::Tls(self_signed_pin.clone()))
                .await
                .err(),
            Some(IdentityRefusal::Changed {
                endpoint: endpoint_key(&other),
                kind: KeyKind::TlsSpki,
                observed_fingerprint: Some(self_signed_fp.clone()),
                confirmed_fingerprint: Some(self_signed_fp.clone()),
            })
        );
    }

    // 7. Legacy entry on TLS connection -> Changed with both fingerprints
    let legacy_key = LegacyKeyId([0x42; 32]);
    let tls_with_legacy_pin = fixture(&destination, SERVER, SERVER_KEY, &version::TLS13)
        .await
        .unwrap();
    assert_eq!(
        tls_with_legacy_pin
            .into_verified(&SavedIdentity::Legacy(legacy_key))
            .await
            .err(),
        Some(IdentityRefusal::Changed {
            endpoint: "desktop.example.test:3389".into(),
            kind: KeyKind::TlsSpki,
            observed_fingerprint: Some(ca_fp.clone()),
            confirmed_fingerprint: Some(fingerprint(&legacy_key.0)),
        })
    );

    // 8. Unknown entry on TLS connection -> Changed with no confirmed fingerprint
    let tls_with_unknown_pin = fixture(&destination, SERVER, SERVER_KEY, &version::TLS13)
        .await
        .unwrap();
    assert_eq!(
        tls_with_unknown_pin
            .into_verified(&SavedIdentity::Unknown)
            .await
            .err(),
        Some(IdentityRefusal::Changed {
            endpoint: "desktop.example.test:3389".into(),
            kind: KeyKind::TlsSpki,
            observed_fingerprint: Some(ca_fp),
            confirmed_fingerprint: None,
        })
    );
}

#[test]
fn identity_refusal_serializes_camel_case_and_displays_endpoint_and_fingerprints() {
    let unconfirmed = IdentityRefusal::Unconfirmed {
        endpoint: "host.example:3389".into(),
        kind: KeyKind::TlsSpki,
        observed_fingerprint: "SHA256:obs".into(),
    };
    let json = serde_json::to_value(&unconfirmed).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "cause": "unconfirmed",
            "endpoint": "host.example:3389",
            "kind": "tls-spki",
            "observedFingerprint": "SHA256:obs"
        })
    );
    let text = unconfirmed.to_string();
    assert!(text.contains("host.example:3389"));
    assert!(text.contains("SHA256:obs"));

    let changed = IdentityRefusal::Changed {
        endpoint: "host.example:3389".into(),
        kind: KeyKind::LegacyRsa,
        observed_fingerprint: Some("SHA256:new".into()),
        confirmed_fingerprint: Some("SHA256:old".into()),
    };
    let json = serde_json::to_value(&changed).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "cause": "changed",
            "endpoint": "host.example:3389",
            "kind": "legacy-rsa",
            "observedFingerprint": "SHA256:new",
            "confirmedFingerprint": "SHA256:old"
        })
    );
    let text = changed.to_string();
    assert!(text.contains("host.example:3389"));
    assert!(text.contains("SHA256:new"));
    assert!(text.contains("SHA256:old"));

    let unreadable = IdentityRefusal::StoreUnreadable {
        endpoint: "host.example:3389".into(),
    };
    let json = serde_json::to_value(&unreadable).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "cause": "storeUnreadable",
            "endpoint": "host.example:3389"
        })
    );
    assert!(unreadable.to_string().contains("host.example:3389"));
}
