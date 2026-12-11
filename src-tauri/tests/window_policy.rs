//! Window Content Security Policy checks (spec `security-hardening`, task 5.2,
//! Requirements 3.1, 3.2, 3.4).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

fn read_tauri_conf() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()))
}

fn parse_directive_map(value: &Value, field: &str) -> BTreeMap<String, Vec<String>> {
    let map = value
        .as_object()
        .unwrap_or_else(|| panic!("app.security.{field} must be a JSON object, got: {value}"));
    let mut out = BTreeMap::new();
    for (directive, sources) in map {
        let tokens = match sources {
            Value::String(s) => s.split_whitespace().map(str::to_owned).collect(),
            Value::Array(items) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .unwrap_or_else(|| {
                            panic!(
                                "app.security.{field}.{directive} entries must be strings, got: {item}"
                            )
                        })
                        .to_owned()
                })
                .collect(),
            other => panic!(
                "app.security.{field}.{directive} must be a string or array of strings, got: {other}"
            ),
        };
        out.insert(directive.clone(), tokens);
    }
    out
}

fn expected_release_csp() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([
        ("base-uri".into(), vec!["'none'".into()]),
        (
            "connect-src".into(),
            vec!["ipc:".into(), "http://ipc.localhost".into()],
        ),
        ("default-src".into(), vec!["'self'".into()]),
        ("font-src".into(), vec!["'self'".into()]),
        ("form-action".into(), vec!["'none'".into()]),
        ("frame-ancestors".into(), vec!["'none'".into()]),
        ("img-src".into(), vec!["'self'".into(), "data:".into()]),
        ("object-src".into(), vec!["'none'".into()]),
        ("script-src".into(), vec!["'self'".into()]),
        (
            "style-src".into(),
            vec!["'self'".into(), "'unsafe-inline'".into()],
        ),
    ])
}

#[test]
fn release_csp_matches_window_policy_design() {
    let conf = read_tauri_conf();
    let csp = conf
        .pointer("/app/security/csp")
        .expect("app.security.csp must exist");
    let actual = parse_directive_map(csp, "csp");

    assert_eq!(actual, expected_release_csp());
}

#[test]
fn dev_csp_adds_only_what_the_vite_dev_server_needs() {
    let conf = read_tauri_conf();
    assert_eq!(
        conf.pointer("/build/devUrl").and_then(Value::as_str),
        Some("http://localhost:5173"),
        "devCsp expectations assume build.devUrl is http://localhost:5173"
    );

    let release = parse_directive_map(
        conf.pointer("/app/security/csp")
            .expect("app.security.csp must exist"),
        "csp",
    );
    let dev = parse_directive_map(
        conf.pointer("/app/security/devCsp")
            .expect("app.security.devCsp must exist"),
        "devCsp",
    );

    let mut expected_dev = release.clone();
    expected_dev
        .get_mut("script-src")
        .expect("script-src present")
        .push("'unsafe-inline'".into());
    expected_dev
        .get_mut("connect-src")
        .expect("connect-src present")
        .extend(["ws://localhost:5173".into(), "http://localhost:5173".into()]);

    assert_eq!(dev, expected_dev);
}
