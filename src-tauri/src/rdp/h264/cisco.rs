//! Cisco's prebuilt OpenH264, pinned per target and downloaded only when
//! the user asks (spec rdp-terminal-graphics, requirement 5).
//!
//! Cisco's patent licence covers only Cisco's own binaries fetched from
//! Cisco by the user's machine, so 1-1 never ships or compiles OpenH264.
//! `openh264-sys2` calls loading a library of another version than its
//! bindings undefined behaviour, so exactly one release is accepted,
//! checked by the SHA-256 of the decompressed library.
//!
//! Why 2.7.0 (checked 5 December 2026):
//! - `ironrdp-egfx` 0.5.0 depends on `openh264 = "0.9"`; with its
//!   `openh264-libloading` feature Cargo resolves `openh264` and
//!   `openh264-sys2` 0.9.10, the newest 0.9 releases.
//! - `openh264-sys2` 0.9.10 `upstream/VERSION` names cisco/openh264 commit
//!   1bca62311e447fd9c39fc93de2c4b96cd5ce971c, which is the v2.7.0 tag
//!   itself (GitHub compare v2.7.0...1bca6231: identical). Its
//!   `codec/api/wels/codec_ver.h` says 2.7.0 and its
//!   `tests/reference/reference.txt` names `libopenh264-2.7.0-linux64.8.so`.
//! - Cisco's v2.7.0 release (22 October 2026) lists these files on
//!   ciscobinary.openh264.org with a `<file>.signed.sha256.txt` each; the
//!   Linux libraries carry soname `libopenh264.so.8` (ABI 8).
//! - Each SHA-256 below was computed from the file served over HTTPS and
//!   decompressed. It equals Cisco's `.signed.sha256.txt` and the entry in
//!   0.9.10's `src/blobs/hashes-2.7.0.txt`, so its checked `from_blob_path`
//!   (which also accepts 2.6.0 files; 1-1 does not) loads every one.

use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::store::atomic_write::write_atomic;

/// The release `openh264-sys2` 0.9.10's bindings are generated from.
pub const RELEASE: &str = "2.7.0";
/// Cisco's download host; the confirmation names it.
pub const HOST: &str = "ciscobinary.openh264.org";

/// Cisco's libraries are 1-2 MB; anything far larger is not the release.
const MAX_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LIBRARY_BYTES: u64 = 16 * 1024 * 1024;

/// One library of Cisco's release for one OS and architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CiscoBinary {
    /// Cisco's release; also the install directory's name.
    pub release: &'static str,
    /// The library as Cisco names it, without `.bz2`.
    pub file_name: &'static str,
    /// Where Cisco serves the `.bz2`.
    pub url: &'static str,
    /// Size of the `.bz2`, for the confirmation before downloading.
    pub download_bytes: u64,
    /// SHA-256 of the decompressed library, lowercase hex.
    pub sha256: &'static str,
}

// SHA-256 of the .bz2 files as served on 5 December 2026, for anyone
// re-checking; not enforced, since Cisco may recompress on re-upload and
// only the library matters:
// linux64     44ad0dd2c5af2bac84d26f89f2eb4e268708b8739323d15d33837f7221ce4980
// linux-arm64 74c7a1d02003d80daf2b4bc7bbb02f73e5548debd4c158b495e1f83d80ebd136
// win64       7073fda55e904ac515f787d9728c4bcf9965ec7c91c9f84eae3f260ef9b9b37c
// win-arm64   ec1b54b99089654cc58e0065ca6c65fc2f422f7956e2aec802c271704fa10e36
// mac-arm64   c9f2338359093a3e0628e01717be373c6948994a6070a706d303f052013e2b5f
// mac-x64     ad0da308841f532c14eaf6aee7c2284761862c834561ad2b7af1bfaae13b9130

pub const LINUX_X86_64: CiscoBinary = CiscoBinary {
    release: RELEASE,
    file_name: "libopenh264-2.7.0-linux64.8.so",
    url: "https://ciscobinary.openh264.org/libopenh264-2.7.0-linux64.8.so.bz2",
    download_bytes: 628_667,
    sha256: "1522f873a482923c5ec018a4415e1866898197528828c50f90fd300c94620df3",
};

pub const LINUX_AARCH64: CiscoBinary = CiscoBinary {
    release: RELEASE,
    file_name: "libopenh264-2.7.0-linux-arm64.8.so",
    url: "https://ciscobinary.openh264.org/libopenh264-2.7.0-linux-arm64.8.so.bz2",
    download_bytes: 629_040,
    sha256: "9ac664b0154fd0868491c2a904397b8a05779874c0603b8b1f16ad15de1ffd82",
};

pub const WINDOWS_X86_64: CiscoBinary = CiscoBinary {
    release: RELEASE,
    file_name: "openh264-2.7.0-win64.dll",
    url: "https://ciscobinary.openh264.org/openh264-2.7.0-win64.dll.bz2",
    download_bytes: 456_237,
    sha256: "0ef5e7f3b38753b15c13afa0418d4d7805fa228e6adfd3e425bbf758cff1c288",
};

pub const WINDOWS_AARCH64: CiscoBinary = CiscoBinary {
    release: RELEASE,
    file_name: "openh264-2.7.0-win-arm64.dll",
    url: "https://ciscobinary.openh264.org/openh264-2.7.0-win-arm64.dll.bz2",
    download_bytes: 366_313,
    sha256: "2f8f11a40d1450fd5c7afc1c5e38b9f6ba6c95c47582845b16c0bfe154ed75a4",
};

pub const MACOS_AARCH64: CiscoBinary = CiscoBinary {
    release: RELEASE,
    file_name: "libopenh264-2.7.0-mac-arm64.dylib",
    url: "https://ciscobinary.openh264.org/libopenh264-2.7.0-mac-arm64.dylib.bz2",
    download_bytes: 467_536,
    sha256: "2e1ae3cd10c08328ca03a1f304fd2a1a2a7e5658c6d5a8582101a963f7995ef0",
};

pub const MACOS_X86_64: CiscoBinary = CiscoBinary {
    release: RELEASE,
    file_name: "libopenh264-2.7.0-mac-x64.dylib",
    url: "https://ciscobinary.openh264.org/libopenh264-2.7.0-mac-x64.dylib.bz2",
    download_bytes: 545_598,
    sha256: "31d38bcbe9348e9b44ca38dd08fa1e2af79ffce6521276449ef05e3cd39136f4",
};

/// The pinned library for an OS and architecture as Rust names them
/// (`target_os`, `target_arch`).
pub fn for_target(os: &str, arch: &str) -> Option<&'static CiscoBinary> {
    match (os, arch) {
        ("linux", "x86_64") => Some(&LINUX_X86_64),
        ("linux", "aarch64") => Some(&LINUX_AARCH64),
        ("windows", "x86_64") => Some(&WINDOWS_X86_64),
        ("windows", "aarch64") => Some(&WINDOWS_AARCH64),
        ("macos", "aarch64") => Some(&MACOS_AARCH64),
        ("macos", "x86_64") => Some(&MACOS_X86_64),
        _ => None,
    }
}

/// This build's library; `None` where 1-1 pins no Cisco binary.
pub fn current() -> Option<&'static CiscoBinary> {
    for_target(std::env::consts::OS, std::env::consts::ARCH)
}

/// What the settings show, and what task 8 loads from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Status {
    /// 1-1 pins no Cisco library for this OS and architecture.
    Unavailable,
    /// Nothing at the install path; the fields feed the confirmation.
    NotInstalled {
        release: &'static str,
        host: &'static str,
        url: &'static str,
        download_bytes: u64,
    },
    /// The pinned library, checksum verified: the only state to load from.
    Installed {
        release: &'static str,
        path: PathBuf,
    },
    /// A file at the install path whose checksum is not the pinned one;
    /// never loaded.
    Mismatch {
        release: &'static str,
        path: PathBuf,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum OpenH264Error {
    #[error("The H.264 decoder (Cisco OpenH264) is not available on this platform.")]
    Unavailable,
    #[error("Download from {HOST} failed: {0}")]
    Download(String),
    #[error("The download is not the expected bzip2 file: {0}")]
    Decompress(String),
    #[error(
        "The downloaded library does not match the pinned SHA-256 of OpenH264 {RELEASE}; nothing was installed."
    )]
    ChecksumMismatch,
    #[error("Could not store the library: {0}")]
    Io(#[from] io::Error),
}

/// The one network request, behind a trait so tests never reach the
/// network.
pub trait Fetch {
    /// GET `url` over HTTPS; refuse a body larger than `max_bytes`.
    fn fetch(
        &self,
        url: &str,
        max_bytes: u64,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send;
}

/// reqwest with rustls on the ring provider; no User-Agent is set.
#[derive(Debug, Default, Clone, Copy)]
pub struct HttpsFetch;

impl Fetch for HttpsFetch {
    async fn fetch(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
        // The app installs ring as the process provider at start; without
        // one, reqwest's `rustls-no-provider` would panic.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .https_only(true)
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|e| e.to_string())?;
        let mut response = client
            .get(url)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|e| e.to_string())?;
        let too_large = || format!("the file is larger than {max_bytes} bytes");
        if response.content_length().is_some_and(|len| len > max_bytes) {
            return Err(too_large());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            if (body.len() + chunk.len()) as u64 > max_bytes {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

/// Cisco's library under `<app data>/openh264/<release>/<file>`.
pub struct CiscoOpenH264<F = HttpsFetch> {
    dir: PathBuf,
    binary: Option<&'static CiscoBinary>,
    fetch: F,
    /// Downloads and removals run one at a time.
    busy: tokio::sync::Mutex<()>,
}

impl CiscoOpenH264<HttpsFetch> {
    /// The app's instance: this target's library, fetched over HTTPS.
    /// Touches neither the disk nor the network.
    pub fn for_app(data_dir: &Path) -> Self {
        Self::new(data_dir, current(), HttpsFetch)
    }
}

impl<F: Fetch> CiscoOpenH264<F> {
    pub fn new(data_dir: &Path, binary: Option<&'static CiscoBinary>, fetch: F) -> Self {
        Self {
            dir: data_dir.join("openh264"),
            binary,
            fetch,
            busy: tokio::sync::Mutex::new(()),
        }
    }

    /// Where the library is kept, installed or not.
    pub fn library_path(&self) -> Option<PathBuf> {
        self.binary
            .map(|binary| self.dir.join(binary.release).join(binary.file_name))
    }

    /// Reads and hashes the file; makes no request.
    pub fn status(&self) -> Status {
        let Some(binary) = self.binary else {
            return Status::Unavailable;
        };
        let path = self.dir.join(binary.release).join(binary.file_name);
        match std::fs::read(&path) {
            Ok(bytes) if sha256_hex(&bytes) == binary.sha256 => Status::Installed {
                release: binary.release,
                path,
            },
            Ok(_) => Status::Mismatch {
                release: binary.release,
                path,
            },
            // Missing or unreadable: offer the download, which replaces it.
            Err(_) => Status::NotInstalled {
                release: binary.release,
                host: HOST,
                url: binary.url,
                download_bytes: binary.download_bytes,
            },
        }
    }

    /// Fetch the pinned file, verify it and install it. The only network
    /// request for the library (requirement 5.2); nothing calls it but the
    /// user's click.
    pub async fn download(&self) -> Result<Status, OpenH264Error> {
        let binary = self.binary.ok_or(OpenH264Error::Unavailable)?;
        let _busy = self.busy.lock().await;
        if let installed @ Status::Installed { .. } = self.status() {
            return Ok(installed);
        }
        let compressed = self
            .fetch
            .fetch(binary.url, MAX_DOWNLOAD_BYTES)
            .await
            .map_err(OpenH264Error::Download)?;
        self.install(&compressed)
    }

    /// Decompress, verify and atomically write a downloaded `.bz2`. A
    /// payload that fails the checksum is never written. Callers serialize
    /// (`download` holds the lock).
    pub fn install(&self, compressed: &[u8]) -> Result<Status, OpenH264Error> {
        let binary = self.binary.ok_or(OpenH264Error::Unavailable)?;
        let library = decompress(compressed, MAX_LIBRARY_BYTES)?;
        if sha256_hex(&library) != binary.sha256 {
            return Err(OpenH264Error::ChecksumMismatch);
        }
        let release_dir = self.dir.join(binary.release);
        std::fs::create_dir_all(&release_dir)?;
        write_atomic(&release_dir.join(binary.file_name), &library)?;
        Ok(self.status())
    }

    /// Delete the library; makes no request.
    pub async fn remove(&self) -> Result<Status, OpenH264Error> {
        let Some(path) = self.library_path() else {
            return Ok(Status::Unavailable);
        };
        let _busy = self.busy.lock().await;
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            // Windows keeps a loaded DLL locked until the process ends.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(OpenH264Error::Io(io::Error::new(
                    e.kind(),
                    format!("{e} (if a session uses it, quit 1-1 and remove it again)"),
                )));
            }
            Err(e) => return Err(e.into()),
        }
        // Leave no empty directories behind; anything else in them stays.
        if let Some(release_dir) = path.parent() {
            let _ = std::fs::remove_dir(release_dir);
        }
        let _ = std::fs::remove_dir(&self.dir);
        Ok(self.status())
    }
}

/// bz2 to bytes, refusing output beyond `limit`.
fn decompress(compressed: &[u8], limit: u64) -> Result<Vec<u8>, OpenH264Error> {
    let mut library = Vec::new();
    bzip2::read::BzDecoder::new(compressed)
        .take(limit + 1)
        .read_to_end(&mut library)
        .map_err(|e| OpenH264Error::Decompress(e.to_string()))?;
    if library.len() as u64 > limit {
        return Err(OpenH264Error::Decompress(format!(
            "larger than {limit} bytes"
        )));
    }
    Ok(library)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::sync::Mutex;

    const ALL: [&CiscoBinary; 6] = [
        &LINUX_X86_64,
        &LINUX_AARCH64,
        &WINDOWS_X86_64,
        &WINDOWS_AARCH64,
        &MACOS_AARCH64,
        &MACOS_X86_64,
    ];

    /// Records every request; answers with a fixed body or error.
    struct FakeFetch {
        answer: Result<Vec<u8>, String>,
        requests: Mutex<Vec<String>>,
    }

    impl FakeFetch {
        fn answering(answer: Result<Vec<u8>, String>) -> Self {
            Self {
                answer,
                requests: Mutex::new(Vec::new()),
            }
        }
        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Fetch for &FakeFetch {
        fn fetch(
            &self,
            url: &str,
            _max_bytes: u64,
        ) -> impl Future<Output = Result<Vec<u8>, String>> + Send {
            self.requests.lock().unwrap().push(url.to_owned());
            let answer = self.answer.clone();
            async move { answer }
        }
    }

    const LIBRARY: &[u8] = b"\x7fELF stand-in for a Cisco library, not code";

    fn bz2(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// A table entry pinning `library`, so tests never need Cisco's files.
    fn pinning(library: &[u8]) -> &'static CiscoBinary {
        Box::leak(Box::new(CiscoBinary {
            release: "0.0.0-test",
            file_name: "libopenh264-test.so",
            url: "https://ciscobinary.openh264.org/libopenh264-test.so.bz2",
            download_bytes: 1234,
            sha256: Box::leak(sha256_hex(library).into_boxed_str()),
        }))
    }

    fn store<'a>(dir: &Path, fetch: &'a FakeFetch) -> CiscoOpenH264<&'a FakeFetch> {
        CiscoOpenH264::new(dir, Some(pinning(LIBRARY)), fetch)
    }

    fn tree(dir: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                // `/` on every OS, so the expected trees read the same on Windows.
                let relative = path.strip_prefix(root).unwrap();
                let parts: Vec<_> = relative.iter().map(|part| part.to_string_lossy()).collect();
                out.push(parts.join("/"));
                if path.is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    #[test]
    fn pins_six_targets_to_cisco_https_urls_and_sha256() {
        let targets = [
            ("linux", "x86_64"),
            ("linux", "aarch64"),
            ("windows", "x86_64"),
            ("windows", "aarch64"),
            ("macos", "aarch64"),
            ("macos", "x86_64"),
        ];
        for ((os, arch), pinned) in targets.into_iter().zip(ALL) {
            assert_eq!(for_target(os, arch), Some(pinned), "{os} {arch}");
            assert_eq!(pinned.release, RELEASE);
            assert!(pinned.file_name.contains(RELEASE), "{}", pinned.file_name);
            assert_eq!(
                pinned.url,
                format!("https://{HOST}/{}.bz2", pinned.file_name)
            );
            assert_eq!(pinned.sha256.len(), 64);
            assert!(
                pinned
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
            assert!((100_000..MAX_DOWNLOAD_BYTES).contains(&pinned.download_bytes));
        }
        // Cisco's Linux libraries of this release are ABI 8.
        assert!(LINUX_X86_64.file_name.ends_with(".8.so"));
        assert!(LINUX_AARCH64.file_name.ends_with(".8.so"));
    }

    #[test]
    fn other_targets_have_no_cisco_binary() {
        for (os, arch) in [
            ("windows", "x86"),
            ("linux", "arm"),
            ("freebsd", "x86_64"),
            ("android", "aarch64"),
        ] {
            assert_eq!(for_target(os, arch), None, "{os} {arch}");
        }
    }

    #[tokio::test]
    async fn without_a_pinned_binary_it_is_unavailable_and_never_fetches() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Ok(bz2(LIBRARY)));
        let store = CiscoOpenH264::new(dir.path(), None, &fetch);

        assert_eq!(store.status(), Status::Unavailable);
        assert_eq!(store.library_path(), None);
        let err = store.download().await.unwrap_err();
        assert!(matches!(err, OpenH264Error::Unavailable));
        assert_eq!(
            err.to_string(),
            "The H.264 decoder (Cisco OpenH264) is not available on this platform."
        );
        assert_eq!(store.remove().await.unwrap(), Status::Unavailable);
        assert!(fetch.requests().is_empty());
        assert!(tree(dir.path()).is_empty());
    }

    #[test]
    fn installs_under_app_data_openh264_release() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = CiscoOpenH264::new(dir.path(), Some(&WINDOWS_X86_64), &fetch);
        assert_eq!(
            store.library_path(),
            Some(
                dir.path()
                    .join("openh264")
                    .join("2.7.0")
                    .join("openh264-2.7.0-win64.dll")
            )
        );
    }

    #[test]
    fn not_installed_names_the_source_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = CiscoOpenH264::new(dir.path(), Some(&LINUX_X86_64), &fetch);
        let status = store.status();
        assert_eq!(
            status,
            Status::NotInstalled {
                release: "2.7.0",
                host: "ciscobinary.openh264.org",
                url: LINUX_X86_64.url,
                download_bytes: 628_667,
            }
        );
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({
                "state": "notInstalled",
                "release": "2.7.0",
                "host": "ciscobinary.openh264.org",
                "url": "https://ciscobinary.openh264.org/libopenh264-2.7.0-linux64.8.so.bz2",
                "downloadBytes": 628667,
            })
        );
        assert_eq!(
            serde_json::to_value(Status::Unavailable).unwrap(),
            serde_json::json!({ "state": "unavailable" })
        );
    }

    #[test]
    fn a_correct_payload_installs_and_status_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = store(dir.path(), &fetch);
        let path = store.library_path().unwrap();

        let status = store.install(&bz2(LIBRARY)).unwrap();

        assert_eq!(
            status,
            Status::Installed {
                release: "0.0.0-test",
                path: path.clone()
            }
        );
        assert_eq!(store.status(), status);
        assert_eq!(fs::read(&path).unwrap(), LIBRARY);
        assert_eq!(
            tree(dir.path()),
            vec![
                "openh264",
                "openh264/0.0.0-test",
                "openh264/0.0.0-test/libopenh264-test.so",
            ],
            "no staging residue"
        );
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["state"], "installed");
        assert_eq!(json["release"], "0.0.0-test");
        assert_eq!(json["path"], path.display().to_string());
    }

    #[test]
    fn a_checksum_mismatch_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = store(dir.path(), &fetch);

        let err = store
            .install(&bz2(b"some other library of the same size?"))
            .unwrap_err();

        assert!(matches!(err, OpenH264Error::ChecksumMismatch), "{err}");
        assert!(tree(dir.path()).is_empty(), "{:?}", tree(dir.path()));
        assert!(matches!(store.status(), Status::NotInstalled { .. }));
    }

    #[test]
    fn a_mismatch_keeps_the_installed_library() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = store(dir.path(), &fetch);
        let installed = store.install(&bz2(LIBRARY)).unwrap();

        assert!(matches!(
            store.install(&bz2(b"tampered")),
            Err(OpenH264Error::ChecksumMismatch)
        ));

        assert_eq!(store.status(), installed);
        assert_eq!(tree(dir.path()).len(), 3, "{:?}", tree(dir.path()));
    }

    #[test]
    fn a_payload_that_is_not_bzip2_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = store(dir.path(), &fetch);

        let err = store.install(b"<html>404</html>").unwrap_err();

        assert!(matches!(err, OpenH264Error::Decompress(_)), "{err}");
        assert!(tree(dir.path()).is_empty());
    }

    #[test]
    fn decompression_stops_at_the_size_limit() {
        let big = vec![0u8; 4096];
        assert!(matches!(
            decompress(&bz2(&big), 4095),
            Err(OpenH264Error::Decompress(_))
        ));
        assert_eq!(decompress(&bz2(&big), 4096).unwrap(), big);
    }

    #[test]
    fn a_file_changed_after_install_is_reported_and_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = store(dir.path(), &fetch);
        store.install(&bz2(LIBRARY)).unwrap();
        let path = store.library_path().unwrap();
        fs::write(&path, b"replaced by someone else").unwrap();

        assert_eq!(
            store.status(),
            Status::Mismatch {
                release: "0.0.0-test",
                path
            }
        );
    }

    #[tokio::test]
    async fn a_correct_download_replaces_a_mismatched_file() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Ok(bz2(LIBRARY)));
        let store = store(dir.path(), &fetch);
        let path = store.library_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"stale").unwrap();

        let status = store.download().await.unwrap();

        assert_eq!(
            status,
            Status::Installed {
                release: "0.0.0-test",
                path: path.clone()
            }
        );
        assert_eq!(fs::read(&path).unwrap(), LIBRARY);
    }

    #[tokio::test]
    async fn remove_deletes_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("unused".into()));
        let store = store(dir.path(), &fetch);
        store.install(&bz2(LIBRARY)).unwrap();

        let status = store.remove().await.unwrap();

        assert!(matches!(status, Status::NotInstalled { .. }), "{status:?}");
        assert!(tree(dir.path()).is_empty(), "{:?}", tree(dir.path()));
        // Removing again is not an error.
        assert!(matches!(
            store.remove().await.unwrap(),
            Status::NotInstalled { .. }
        ));
    }

    #[tokio::test]
    async fn status_and_remove_make_no_request_and_download_makes_one() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Ok(bz2(LIBRARY)));
        let store = store(dir.path(), &fetch);

        store.status();
        store.remove().await.unwrap();
        store.install(&bz2(LIBRARY)).unwrap();
        store.status();
        store.remove().await.unwrap();
        store.status();
        assert!(fetch.requests().is_empty(), "{:?}", fetch.requests());

        let status = store.download().await.unwrap();
        assert!(matches!(status, Status::Installed { .. }), "{status:?}");
        assert_eq!(
            fetch.requests(),
            vec!["https://ciscobinary.openh264.org/libopenh264-test.so.bz2".to_string()]
        );

        // Already installed: nothing to fetch.
        store.download().await.unwrap();
        assert_eq!(fetch.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_download_that_fails_the_checksum_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Ok(bz2(b"not the pinned library")));
        let store = store(dir.path(), &fetch);

        let err = store.download().await.unwrap_err();

        assert!(matches!(err, OpenH264Error::ChecksumMismatch), "{err}");
        assert!(tree(dir.path()).is_empty(), "{:?}", tree(dir.path()));
        assert_eq!(fetch.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_request_is_reported_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fetch = FakeFetch::answering(Err("HTTP status client error (404 Not Found)".into()));
        let store = store(dir.path(), &fetch);

        let err = store.download().await.unwrap_err();

        assert_eq!(
            err.to_string(),
            "Download from ciscobinary.openh264.org failed: HTTP status client error (404 Not Found)"
        );
        assert!(tree(dir.path()).is_empty());
    }
}
