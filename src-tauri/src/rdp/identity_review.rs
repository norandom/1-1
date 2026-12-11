//! The identity a review observes: TLS discovery for a host that speaks
//! TLS, the legacy exchange up to the server's key for a Legacy host.
//! Neither sends a credential.

use std::io;

use crate::rdp::client;
use crate::rdp::peer_identity::{ConnectionTarget, KeyKind, ObservedIdentity, discover};
use crate::store::connections::{ConnectionConfig, SecurityLayer};

/// The key a host presents on a review connection: TLS discovery as today
/// for a host whose Security setting is Automatic, the legacy exchange up
/// to the server's key for a Legacy host. No credential is sent in either
/// case, and the legacy exchange stops before the Security Exchange.
pub(crate) async fn observe(host: &ConnectionConfig) -> io::Result<ObservedIdentity> {
    let target = ConnectionTarget::new(&host.host, host.port)?;
    match host.host_profile.security {
        SecurityLayer::Legacy => {
            let seen = client::discover_legacy_key(&target, host).await?;
            Ok(ObservedIdentity {
                endpoint: target.endpoint,
                kind: KeyKind::LegacyRsa,
                sha256: seen.key.0,
                key_bits: Some(seen.key_bits),
            })
        }
        SecurityLayer::Automatic => {
            let peer = discover(&target).await?;
            Ok(ObservedIdentity {
                endpoint: peer.endpoint,
                kind: KeyKind::TlsSpki,
                sha256: peer.spki_sha256,
                key_bits: None,
            })
        }
    }
}
