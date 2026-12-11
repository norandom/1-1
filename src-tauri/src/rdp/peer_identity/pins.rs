use super::{
    ConfirmedPin, Endpoint, KeyKind, LegacyKeyId, ObservedIdentity, ObservedPeer, SavedIdentity,
    endpoint_key, fingerprint,
};
use crate::store::{
    atomic_write::write_atomic, connections::ConnectionConfig, library::LibraryStore,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const REVIEW_LIFETIME: Duration = Duration::from_secs(120);
const STALE: &str = "This review has expired or closed. Review the server identity again.";

#[cfg(test)]
mod tests;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IdentityReview {
    pub(crate) selection: Uuid,
    pub(crate) endpoint: String,
    pub(crate) kind: KeyKind,
    pub(crate) key_bits: Option<u32>,
    pub(crate) previous_fingerprint: Option<String>,
    pub(crate) observed_fingerprint: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StoredKind {
    #[default]
    TlsSpki,
    LegacyRsa,
    #[serde(other)]
    Unknown,
}

impl From<KeyKind> for StoredKind {
    fn from(kind: KeyKind) -> Self {
        match kind {
            KeyKind::TlsSpki => Self::TlsSpki,
            KeyKind::LegacyRsa => Self::LegacyRsa,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PinRecord {
    revision: Uuid,
    spki_sha256: [u8; 32],
    #[serde(default)]
    kind: StoredKind,
}

struct Draft {
    host: Arc<ConnectionConfig>,
    observed: ObservedIdentity,
    previous: Option<PinRecord>,
    expires: Instant,
}

pub(crate) struct PinStore {
    path: PathBuf,
    drafts: Mutex<HashMap<Uuid, Draft>>,
}

impl PinStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            drafts: Mutex::default(),
        }
    }

    fn read(&self) -> io::Result<BTreeMap<String, PinRecord>> {
        match fs::read(&self.path) {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|_| io::Error::other("The server identity file is invalid.")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(_) => Err(io::Error::other(
                "Could not read the saved server identities.",
            )),
        }
    }

    pub(crate) fn saved(&self, endpoint: &Endpoint) -> io::Result<SavedIdentity> {
        let pins = self.read()?;
        let Some(pin) = pins.get(&endpoint_key(endpoint)) else {
            return Ok(SavedIdentity::None);
        };
        Ok(match pin.kind {
            StoredKind::TlsSpki => {
                SavedIdentity::Tls(ConfirmedPin::from_operator_confirmation(ObservedPeer {
                    endpoint: endpoint.clone(),
                    spki_sha256: pin.spki_sha256,
                }))
            }
            StoredKind::LegacyRsa => SavedIdentity::Legacy(LegacyKeyId(pin.spki_sha256)),
            StoredKind::Unknown => SavedIdentity::Unknown,
        })
    }

    /// Used by credential and share checks before verifying their own TLS sockets.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "consumed by the credential probe and share attachment tasks"
        )
    )]
    pub(crate) fn lookup(&self, endpoint: &Endpoint) -> io::Result<Option<ConfirmedPin>> {
        match self.saved(endpoint)? {
            SavedIdentity::Tls(pin) => Ok(Some(pin)),
            SavedIdentity::None | SavedIdentity::Legacy(_) | SavedIdentity::Unknown => Ok(None),
        }
    }

    /// The host as selected for a review; the caller observes its key next.
    pub(crate) fn select(
        &self,
        library: &LibraryStore,
        id: &str,
    ) -> io::Result<Arc<ConnectionConfig>> {
        library.select_host_for_review(id)
    }

    pub(crate) fn offer(
        &self,
        library: &LibraryStore,
        host: &Arc<ConnectionConfig>,
        observed: ObservedIdentity,
    ) -> io::Result<IdentityReview> {
        library.with_reviewed_host(host, || {
            let endpoint = endpoint_key(&observed.endpoint);
            let previous = self.read()?.remove(&endpoint);
            let selection = Uuid::new_v4();
            let review = IdentityReview {
                selection,
                endpoint,
                kind: observed.kind,
                key_bits: observed.key_bits,
                previous_fingerprint: previous.as_ref().map(|p| fingerprint(&p.spki_sha256)),
                observed_fingerprint: fingerprint(&observed.sha256),
            };
            let now = Instant::now();
            let mut drafts = self.drafts.lock().expect("identity review lock poisoned");
            drafts.retain(|_, draft| draft.expires > now);
            drafts.insert(
                selection,
                Draft {
                    host: host.clone(),
                    observed,
                    previous,
                    expires: now + REVIEW_LIFETIME,
                },
            );
            Ok(review)
        })
    }

    pub(crate) fn cancel(&self, selection: Uuid) {
        self.drafts
            .lock()
            .expect("identity review lock poisoned")
            .remove(&selection);
    }

    pub(crate) fn confirm(&self, library: &LibraryStore, selection: Uuid) -> io::Result<()> {
        let draft = self
            .drafts
            .lock()
            .expect("identity review lock poisoned")
            .remove(&selection)
            .ok_or_else(|| io::Error::other(STALE))?;
        library.with_reviewed_host(&draft.host, || {
            // Use a separate, stable lock file: the atomic rename replaces the pin file itself.
            let lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(self.path.with_extension("lock"))
                .map_err(|_| io::Error::other("Could not save the server identity."))?;
            lock.try_lock().map_err(|_| {
                io::Error::other("The server identity store is busy. Review again.")
            })?;
            if Instant::now() >= draft.expires {
                return Err(io::Error::other(STALE));
            }
            let mut pins = self.read()?;
            let key = endpoint_key(&draft.observed.endpoint);
            if pins.get(&key) != draft.previous.as_ref() {
                return Err(io::Error::other(
                    "The saved fingerprint changed. Review the server identity again.",
                ));
            }
            pins.insert(
                key,
                PinRecord {
                    revision: Uuid::new_v4(),
                    spki_sha256: draft.observed.sha256,
                    kind: StoredKind::from(draft.observed.kind),
                },
            );
            let data = serde_json::to_vec_pretty(&pins)?;
            write_atomic(&self.path, &data)
                .map_err(|_| io::Error::other("Could not save the server identity."))
        })
    }
}
