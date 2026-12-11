use super::super::{ConnectionTarget, KeyKind, LegacyKeyId, ObservedIdentity, SavedIdentity};
use super::*;
use crate::store::connections::ConnectionInput;

fn input(host: &str) -> ConnectionInput {
    serde_json::from_value(serde_json::json!({ "name": "Fixture", "host": host, "port": 3391 }))
        .unwrap()
}

fn offer(
    pins: &PinStore,
    library: &LibraryStore,
    host: &Arc<ConnectionConfig>,
    key: u8,
) -> IdentityReview {
    let endpoint = ConnectionTarget::new(&host.host, host.port)
        .unwrap()
        .endpoint;
    pins.offer(
        library,
        host,
        ObservedIdentity {
            endpoint,
            kind: KeyKind::TlsSpki,
            sha256: [key; 32],
            key_bits: None,
        },
    )
    .unwrap()
}

#[test]
fn rotation_displays_both_keys_and_cancel_expiry_and_write_failure_preserve_the_prior_pin() {
    let dir = tempfile::tempdir().unwrap();
    let lib = LibraryStore::open(dir.path().join("connections.json"));
    let id = lib.create_connection(input("Mixed.Case.Test.")).unwrap().id;
    let host = lib.select_host_for_review(&id).unwrap();
    let pins = PinStore::new(dir.path().join("server-pins.json"));
    let first = offer(&pins, &lib, &host, 0);
    assert_eq!(first.endpoint, "mixed.case.test:3391");
    assert_eq!(first.kind, KeyKind::TlsSpki);
    assert_eq!(first.key_bits, None);
    assert_eq!(
        first.observed_fingerprint,
        "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
    );
    pins.confirm(&lib, first.selection).unwrap();
    let original = fs::read(&pins.path).unwrap();

    let changed = offer(&pins, &lib, &host, 1);
    assert_eq!(
        changed.previous_fingerprint.as_ref(),
        Some(&first.observed_fingerprint)
    );
    assert_ne!(changed.observed_fingerprint, first.observed_fingerprint);
    pins.cancel(changed.selection);
    assert!(pins.confirm(&lib, changed.selection).is_err());
    assert_eq!(fs::read(&pins.path).unwrap(), original);

    let expired = offer(&pins, &lib, &host, 1);
    pins.drafts
        .lock()
        .unwrap()
        .get_mut(&expired.selection)
        .unwrap()
        .expires = Instant::now();
    assert!(pins.confirm(&lib, expired.selection).is_err());
    let failed = offer(&pins, &lib, &host, 1);
    // Lock contention is deterministic on every supported OS, including root-run CI.
    let lock = fs::File::open(pins.path.with_extension("lock")).unwrap();
    lock.lock().unwrap();
    assert!(pins.confirm(&lib, failed.selection).is_err());
    drop(lock);
    assert_eq!(fs::read(&pins.path).unwrap(), original);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let failed = offer(&pins, &lib, &host, 1);
        // Permit readers but prevent the atomic replacement's delete/rename.
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&pins.path)
            .unwrap();
        assert!(pins.confirm(&lib, failed.selection).is_err());
        drop(reader);
        assert_eq!(fs::read(&pins.path).unwrap(), original);
    }
    let confirmed = offer(&pins, &lib, &host, 1);
    pins.confirm(&lib, confirmed.selection).unwrap();
    assert_eq!(
        pins.read().unwrap()[&confirmed.endpoint].spki_sha256,
        [1; 32]
    );
}

#[test]
fn stale_review_is_invalid_after_host_edits_deletion_reload_or_concurrent_repin() {
    let dir = tempfile::tempdir().unwrap();
    let lib = LibraryStore::open(dir.path().join("connections.json"));
    let id = lib.create_connection(input("[2001:0db8::1]")).unwrap().id;
    let pins = PinStore::new(dir.path().join("server-pins.json"));
    let host = lib.select_host_for_review(&id).unwrap();
    let stale = offer(&pins, &lib, &host, 9);
    assert_eq!(stale.endpoint, "[2001:db8::1]:3391");
    lib.update_connection(&id, input("changed.test")).unwrap();
    lib.update_connection(&id, input(&host.host)).unwrap();
    assert!(pins.confirm(&lib, stale.selection).is_err());
    let observed = ObservedIdentity {
        endpoint: ConnectionTarget::new(&host.host, host.port)
            .unwrap()
            .endpoint,
        kind: KeyKind::TlsSpki,
        sha256: [0; 32],
        key_bits: None,
    };
    assert!(pins.offer(&lib, &host, observed).is_err()); // edit during discovery
    assert!(!pins.path.exists());

    let host = lib.select_host_for_review(&id).unwrap();
    let fresh = offer(&pins, &lib, &host, 2);
    let competing = PinStore::new(pins.path.clone());
    let rival = offer(&competing, &lib, &host, 3);
    // A change to a different host preserves the selected host's revision.
    lib.create_connection(input("another.test")).unwrap();
    pins.confirm(&lib, fresh.selection).unwrap();
    assert!(competing.confirm(&lib, rival.selection).is_err());
    assert_eq!(pins.read().unwrap()[&fresh.endpoint].spki_sha256, [2; 32]);
    let stale = offer(&pins, &lib, &host, 4);
    lib.reload().unwrap();
    assert!(pins.confirm(&lib, stale.selection).is_err());
    let host = lib.select_host_for_review(&id).unwrap();
    let removed = offer(&pins, &lib, &host, 5);
    lib.delete_connection(&id).unwrap();
    assert!(pins.confirm(&lib, removed.selection).is_err());
    assert_eq!(pins.read().unwrap()[&fresh.endpoint].spki_sha256, [2; 32]);
}

#[test]
fn second_owner_retarget_or_deletion_rejects_a_stale_confirmation_and_keeps_prior_pin() {
    for delete in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            LibraryStore::open_unified(
                dir.path().join("connections.json"),
                dir.path().join("libraries.json"),
            )
        };
        let reviewing = open();
        let id = reviewing
            .create_connection(input("original.test"))
            .unwrap()
            .id;
        let editing = open();
        let host = reviewing.select_host_for_review(&id).unwrap();
        let pins = PinStore::new(dir.path().join("server-pins.json"));
        let first = offer(&pins, &reviewing, &host, 1);
        editing.create_connection(input("unrelated.test")).unwrap();
        pins.confirm(&reviewing, first.selection).unwrap();
        let prior = fs::read(&pins.path).unwrap();
        let replacement = offer(&pins, &reviewing, &host, 2);
        if delete {
            editing.delete_connection(&id).unwrap();
        } else {
            editing
                .update_connection(&id, input("changed.test"))
                .unwrap();
        }
        assert!(
            pins.confirm(&reviewing, replacement.selection).is_err(),
            "stale native selection replaced a previously confirmed pin"
        );
        assert_eq!(fs::read(&pins.path).unwrap(), prior);
    }
}

#[test]
fn confirmed_revision_is_protected_until_the_pin_action_returns() {
    use std::sync::mpsc;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.json");
    let open = || LibraryStore::open_unified(&path, dir.path().join("libraries.json"));
    let reviewing = open();
    let id = reviewing
        .create_connection(input("original.test"))
        .unwrap()
        .id;
    let editing = open();
    let host = reviewing.select_host_for_review(&id).unwrap();
    std::thread::scope(|scope| {
        let (start, go) = mpsc::channel();
        let (entered, ready) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        scope.spawn(move || {
            go.recv().unwrap();
            entered.send(()).unwrap();
            finished
                .send(editing.update_connection(&id, input("changed.test")))
                .unwrap();
        });
        reviewing
            .with_reviewed_host(&host, || {
                start.send(()).unwrap();
                ready.recv().unwrap();
                assert!(matches!(
                    result.recv_timeout(Duration::from_millis(100)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                #[cfg(windows)]
                assert!(fs::File::options().write(true).open(&path).is_err());
                Ok(())
            })
            .unwrap();
        let updated = result
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(updated.host, "changed.test");
    });
}

#[test]
fn invalid_private_file_cannot_be_treated_as_first_use_or_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let lib = LibraryStore::open(dir.path().join("connections.json"));
    let id = lib.create_connection(input("test.invalid")).unwrap().id;
    let host = lib.select_host_for_review(&id).unwrap();
    let pins = PinStore::new(dir.path().join("server-pins.json"));
    let draft = offer(&pins, &lib, &host, 1);
    fs::write(&pins.path, b"{").unwrap();
    let endpoint = ConnectionTarget::new(&host.host, host.port)
        .unwrap()
        .endpoint;
    assert!(pins.saved(&endpoint).is_err());
    assert!(pins.lookup(&endpoint).is_err());
    assert!(pins.confirm(&lib, draft.selection).is_err());
    assert_eq!(fs::read(&pins.path).unwrap(), b"{");

    let dir_as_file = PinStore::new(dir.path().join("unreadable-dir"));
    fs::create_dir(&dir_as_file.path).unwrap();
    assert!(dir_as_file.saved(&endpoint).is_err());
}

#[test]
fn pre_change_pin_file_without_kind_reads_as_tls_for_saved_and_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let pins = PinStore::new(dir.path().join("server-pins.json"));
    let endpoint = ConnectionTarget::new("legacy-file.test", 3389)
        .unwrap()
        .endpoint;
    let hash = [7u8; 32];
    let payload = serde_json::json!({
        "legacy-file.test:3389": {
            "revision": Uuid::new_v4(),
            "spkiSha256": hash,
        }
    });
    fs::write(&pins.path, serde_json::to_vec_pretty(&payload).unwrap()).unwrap();

    match pins.saved(&endpoint).unwrap() {
        SavedIdentity::Tls(pin) => assert_eq!(pin.spki_sha256(), [7; 32]),
        other => panic!("expected SavedIdentity::Tls, got {other:?}"),
    }
    let looked_up = pins.lookup(&endpoint).unwrap().unwrap();
    assert_eq!(looked_up.spki_sha256(), [7; 32]);
}

#[test]
fn legacy_rsa_entry_persists_kind_reads_as_legacy_and_is_hidden_from_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let lib = LibraryStore::open(dir.path().join("connections.json"));
    let id = lib.create_connection(input("legacy.test")).unwrap().id;
    let host = lib.select_host_for_review(&id).unwrap();
    let endpoint = ConnectionTarget::new(&host.host, host.port)
        .unwrap()
        .endpoint;
    let pins = PinStore::new(dir.path().join("server-pins.json"));

    let review = pins
        .offer(
            &lib,
            &host,
            ObservedIdentity {
                endpoint: endpoint.clone(),
                kind: KeyKind::LegacyRsa,
                sha256: [3; 32],
                key_bits: Some(2048),
            },
        )
        .unwrap();
    assert_eq!(review.kind, KeyKind::LegacyRsa);
    assert_eq!(review.key_bits, Some(2048));
    let review_json = serde_json::to_value(&review).unwrap();
    assert_eq!(review_json["kind"], "legacy-rsa");
    assert_eq!(review_json["keyBits"], 2048);

    pins.confirm(&lib, review.selection).unwrap();

    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&pins.path).unwrap()).unwrap();
    assert_eq!(stored["legacy.test:3391"]["kind"], "legacy-rsa");
    assert_eq!(
        pins.saved(&endpoint).unwrap(),
        SavedIdentity::Legacy(LegacyKeyId([3; 32]))
    );
    assert!(pins.lookup(&endpoint).unwrap().is_none());

    // Switching from legacy to TLS keeps previous_fingerprint regardless of previous kind.
    let next = pins
        .offer(
            &lib,
            &host,
            ObservedIdentity {
                endpoint: endpoint.clone(),
                kind: KeyKind::TlsSpki,
                sha256: [4; 32],
                key_bits: None,
            },
        )
        .unwrap();
    assert_eq!(next.kind, KeyKind::TlsSpki);
    assert_eq!(next.key_bits, None);
    assert_eq!(
        next.previous_fingerprint.as_deref(),
        Some(fingerprint(&[3; 32]).as_str())
    );
}

#[test]
fn unknown_kind_matches_nothing_while_other_entries_still_read() {
    let dir = tempfile::tempdir().unwrap();
    let pins = PinStore::new(dir.path().join("server-pins.json"));
    let unknown_ep = ConnectionTarget::new("unknown.test", 3389)
        .unwrap()
        .endpoint;
    let tls_ep = ConnectionTarget::new("tls.test", 3389).unwrap().endpoint;
    let legacy_ep = ConnectionTarget::new("legacy.test", 3389).unwrap().endpoint;

    let hash = |b: u8| vec![b; 32];
    let payload = serde_json::json!({
        "unknown.test:3389": {
            "revision": Uuid::new_v4(),
            "spkiSha256": hash(9),
            "kind": "future-algo",
        },
        "tls.test:3389": {
            "revision": Uuid::new_v4(),
            "spkiSha256": hash(5),
            "kind": "tls-spki",
        },
        "legacy.test:3389": {
            "revision": Uuid::new_v4(),
            "spkiSha256": hash(6),
            "kind": "legacy-rsa",
        },
    });
    fs::write(&pins.path, serde_json::to_vec_pretty(&payload).unwrap()).unwrap();

    assert_eq!(pins.saved(&unknown_ep).unwrap(), SavedIdentity::Unknown);
    assert!(pins.lookup(&unknown_ep).unwrap().is_none());

    match pins.saved(&tls_ep).unwrap() {
        SavedIdentity::Tls(pin) => assert_eq!(pin.spki_sha256(), [5; 32]),
        other => panic!("expected SavedIdentity::Tls, got {other:?}"),
    }
    assert_eq!(
        pins.lookup(&tls_ep).unwrap().unwrap().spki_sha256(),
        [5; 32]
    );

    assert_eq!(
        pins.saved(&legacy_ep).unwrap(),
        SavedIdentity::Legacy(LegacyKeyId([6; 32]))
    );
    assert!(pins.lookup(&legacy_ep).unwrap().is_none());
}
