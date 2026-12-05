//! The licence and notices shipped with every bundle: the Windows installer's
//! licence page, an RTF document in the macOS disk image and a text file in
//! the app's resources.
//!
//! Cisco's OpenH264 binary licence, condition 4: software that uses the
//! Cisco-provided binary "must reproduce all of the above text, as well as
//! this last condition, in the EULA and/or in another location where
//! licensing information is to be presented to the end user". So Cisco's
//! file is kept byte for byte and included whole.
//!
//! `licenses/notices.txt` and `licenses/notices.rtf` are generated here from
//! `LICENSE` and `licenses/openh264-binary-license.txt`. After changing one
//! of them, run `UPDATE_NOTICES=1 cargo test --test third_party_notices`.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Cisco's `https://www.openh264.org/BINARY_LICENSE.txt` (v1.0), fetched on
/// 5 December 2026.
const CISCO_LICENSE_SHA256: &str =
    "bd9f363c5ea11ef723d0304cddacb5273c43c0e1194097c7a045d05273635418";

const PREFACE: &str = "\
1-1 licence and notices
=======================

1-1 is released under the MIT licence below.

1-1 does not include an H.264 decoder. Only when you ask for it in
Settings, 1-1 downloads the Cisco-provided binary of OpenH264 from Cisco
(ciscobinary.openh264.org) and loads it while connected to hosts set to
H.264. You can remove it in Settings at any time. Cisco's notice for that
binary follows the MIT licence.

OpenH264 Video Codec provided by Cisco Systems, Inc.
";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// Text with LF line ends: a Windows checkout may give `LICENSE` CRLF.
/// `licenses/*` is kept byte for byte by `.gitattributes`.
fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn notices_text() -> String {
    let license = read(&root().join("../LICENSE"));
    let cisco = read(&root().join("licenses/openh264-binary-license.txt"));
    let rule = "-".repeat(72);
    format!(
        "{PREFACE}\n{rule}\n\n{}\n\n{rule}\n\n{}\n",
        license.trim_end(),
        cisco.trim_end()
    )
}

/// Plain RTF that WordPad, TextEdit and the NSIS licence page (a RichEdit
/// control) all read: every character outside ASCII as `\uN?`.
fn rtf(text: &str) -> String {
    let mut out = String::from(
        "{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1{\\fonttbl{\\f0\\fswiss Arial;}}\\f0\\fs18\n",
    );
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\n' => out.push_str("\\par\n"),
            '\r' => {}
            c if c.is_ascii() => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{}?", *unit as i16));
                }
            }
        }
    }
    out.push_str("}\n");
    out
}

fn check(path: &Path, expected: &str) {
    if std::env::var_os("UPDATE_NOTICES").is_some() {
        std::fs::write(path, expected).unwrap();
        return;
    }
    assert!(
        read(path) == expected,
        "{} is out of date; run UPDATE_NOTICES=1 cargo test --test third_party_notices",
        path.display()
    );
}

#[test]
fn cisco_license_is_kept_byte_for_byte() {
    let bytes = std::fs::read(root().join("licenses/openh264-binary-license.txt")).unwrap();
    assert_eq!(hex(&Sha256::digest(&bytes)), CISCO_LICENSE_SHA256);
}

#[test]
fn notices_carry_the_mit_licence_and_all_of_ciscos_text() {
    let text = notices_text();
    let cisco = read(&root().join("licenses/openh264-binary-license.txt"));
    assert!(text.contains(cisco.trim_end()));
    assert!(text.contains(read(&root().join("../LICENSE")).trim_end()));
    // Condition 3's attribution, also shown in Settings.
    assert!(text.contains("OpenH264 Video Codec provided by Cisco Systems, Inc."));
    check(&root().join("licenses/notices.txt"), &text);
}

#[test]
fn rtf_matches_the_text() {
    check(&root().join("licenses/notices.rtf"), &rtf(&notices_text()));
}

#[test]
fn rtf_escapes_braces_backslashes_and_non_ascii() {
    assert_eq!(
        rtf("a{b}\\c\n’©😀"),
        "{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1{\\fonttbl{\\f0\\fswiss Arial;}}\\f0\\fs18\n\
         a\\{b\\}\\\\c\\par\n\\u8217?\\u169?\\u-10179?\\u-8704?}\n"
    );
}

#[test]
fn bundles_ship_the_notices() {
    let conf: serde_json::Value =
        serde_json::from_str(&read(&root().join("tauri.conf.json"))).unwrap();
    let bundle = &conf["bundle"];
    // The Windows installer shows it as its licence page.
    assert_eq!(bundle["licenseFile"], "licenses/notices.rtf");
    // Installed next to the app on every platform (Linux packages included).
    assert_eq!(
        bundle["resources"]["licenses/notices.txt"],
        "licenses/notices.txt"
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
