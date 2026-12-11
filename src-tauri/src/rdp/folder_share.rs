//! Binding a granted folder for redirection (rdp-folder-sharing task 4.1).
//!
//! The native IronRDP drive backend reopens its root by NT path on every
//! request. A path alone is therefore not a scope: another directory could
//! take its place, or a parent could be renamed or replaced by a junction.
//! [`BoundRoot`] holds a guard handle on the root and on every ancestor
//! directory for as long as the drive is attached. Each guard requests read
//! and traverse access and denies delete sharing, so no local process can
//! rename, move, delete or replace any component of the path meanwhile. The
//! root's volume and file identity is verified under those guards. Any
//! mismatch, link or unavailable folder fails closed and the drive is not
//! offered.

/// Folder sharing runs where the native drive backend exists.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) mod attach;
pub(crate) mod channel;
pub(crate) mod status;
// Sessions start a worker only where folders can be shared; its tests run
// everywhere.
#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
pub(crate) mod worker;
// Linux and macOS: binding by descriptor, link counts and per-folder routing
// (rdp-folder-sharing tasks 7.2 to 7.4).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod unix;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) use policy::{ShareBackend, ShareRoot};
#[cfg(all(windows, test))]
pub(crate) use windows_root::BindError;
#[cfg(windows)]
pub(crate) use windows_root::{BoundRoot, resolves_to};

/// Files with more than one hard link can have a name outside the granted
/// folder (pnpm and uv stores create them). The remote may read them, which
/// only shows the file's own content, but every request that would change
/// the file or its metadata is refused, so the share can never modify a copy
/// that lives outside it (user decision 2026-11-18). An already-open handle
/// that a local program moves out stays usable until closed; every new open
/// still resolves from the bound root.
///
/// A stream (`file:stream`) belongs to its file, so it counts that file's
/// links. When the count cannot be read, a change is refused. Renaming over a
/// multiply linked file is refused too. Remote hard-link creation
/// (FileLinkInformation) never reaches the backend: ironrdp-rdpdr 0.9 does not
/// decode that class, so such a request fails before it.
///
/// On Linux and macOS the native backend has no read-only mode, so
/// [`ShareBackend`] enforces it (task 7.3) with the status the Windows native
/// backend returns. Unix names cannot carry a stream, and a directory always
/// counts as one link.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod policy {
    use ironrdp_pdu::PduResult;
    use ironrdp_rdpdr::Rdpdr;
    use ironrdp_rdpdr::backend::RdpdrBackend;
    use ironrdp_rdpdr::pdu::RdpdrPdu;
    use ironrdp_rdpdr::pdu::efs::{
        AnyIoCtlCode, Boolean, ClientDriveQuerySecurityResponse, ClientDriveSetInformationResponse,
        ClientDriveSetSecurityResponse, CreateDisposition, CreateOptions,
        DecodedDeviceControlRequest, DesiredAccess, DeviceControlRequest, DeviceCreateRequest,
        DeviceCreateResponse, DeviceIoRequest, DeviceIoResponse, DeviceWriteResponse,
        FileInformationClass, Information, NtStatus, PrinterIoRequest, SecurityInformation,
        ServerDeviceAnnounceResponse, ServerDriveIoRequest,
    };
    use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
    use ironrdp_rdpdr::pdu::esp::PortIoRequest;
    use ironrdp_svc::SvcMessage;
    use std::collections::{HashMap, HashSet};
    use std::io;
    #[cfg(windows)]
    use std::{
        mem,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        path::{Path, PathBuf},
    };
    #[cfg(windows)]
    use windows::Win32::Foundation::HANDLE;
    #[cfg(windows)]
    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
    };

    /// What the hard-link rule resolves a remote path from: the bound folder's
    /// path on Windows (its guards keep the path in place), the held directory
    /// descriptor on Linux and macOS.
    #[cfg(windows)]
    pub(crate) type ShareRoot = PathBuf;
    #[cfg(not(windows))]
    pub(crate) type ShareRoot = std::sync::Arc<std::os::fd::OwnedFd>;

    /// The access the native backend's read-only mode also refuses, plus
    /// ACCESS_SYSTEM_SECURITY.
    const MUTATING_ACCESS: DesiredAccess = DesiredAccess::from_bits_retain(
        DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE.bits()
            | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY.bits()
            | DesiredAccess::FILE_WRITE_EA.bits()
            | DesiredAccess::FILE_WRITE_ATTRIBUTES.bits()
            | DesiredAccess::DELETE.bits()
            | DesiredAccess::WRITE_DAC.bits()
            | DesiredAccess::WRITE_OWNER.bits()
            | DesiredAccess::ACCESS_SYSTEM_SECURITY.bits()
            | DesiredAccess::MAXIMUM_ALLOWED.bits()
            | DesiredAccess::GENERIC_ALL.bits()
            | DesiredAccess::GENERIC_WRITE.bits(),
    );

    /// Whether the create request could change an existing file.
    pub(super) fn mutates(request: &DeviceCreateRequest) -> bool {
        request.desired_access.intersects(MUTATING_ACCESS)
            || request
                .create_options
                .contains(CreateOptions::FILE_DELETE_ON_CLOSE)
            || [
                CreateDisposition::FILE_SUPERSEDE,
                CreateDisposition::FILE_OVERWRITE,
                CreateDisposition::FILE_OVERWRITE_IF,
            ]
            .contains(&request.create_disposition)
    }

    /// The link count of the entry a remote path names below `root`.
    /// `Ok(None)` means nothing exists there yet; any other failure is an
    /// error, so callers fail closed.
    #[cfg(not(windows))]
    pub(super) fn link_count(root: &ShareRoot, remote_path: &str) -> io::Result<Option<u32>> {
        super::unix::link_count(root, remote_path)
    }

    /// The link count of the entry a remote path names below `root`. A stream
    /// name counts the file it belongs to. `Ok(None)` means nothing exists
    /// there yet; any other failure is an error, so callers fail closed.
    ///
    /// Walks each component from `root` with `FILE_FLAG_OPEN_REPARSE_POINT` so
    /// intermediate junctions and symlinks are never followed (Req 4.3, 4.4),
    /// and verifies the opened handle's final DOS path stays strictly below
    /// `root`'s final DOS path.
    #[cfg(windows)]
    pub(super) fn link_count(root: &Path, remote_path: &str) -> io::Result<Option<u32>> {
        if !lexically_inside(remote_path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "share path outside root",
            ));
        }
        let relative = remote_path.trim_start_matches(['\\', '/']);
        // NTFS names cannot contain ':', so the first one starts a stream name.
        let relative = relative.split(':').next().unwrap_or_default();
        if relative.is_empty() {
            return Ok(None);
        }
        let root_final = super::windows_root::final_path_of(root)?;
        let mut current = root.to_path_buf();
        let mut target_file = None;
        for component in relative.split(['\\', '/']) {
            if component.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "empty component in share path",
                ));
            }
            current.push(component);
            let opened = std::fs::File::options()
                .access_mode(FILE_READ_ATTRIBUTES.0)
                .share_mode(0x7)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(&current);
            let file = match opened {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            if super::windows_root::is_reparse_point(&file)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "share path traverses a reparse point",
                ));
            }
            if !super::windows_root::handle_resolves_below(
                HANDLE(file.as_raw_handle()),
                &root_final,
            )? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "share path resolves outside root",
                ));
            }
            target_file = Some(file);
        }
        let Some(file) = target_file else {
            return Ok(None);
        };
        let mut info = FILE_STANDARD_INFO::default();
        // SAFETY: The buffer is an owned struct of the size passed; the
        // handle stays open for the call.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileStandardInfo,
                (&raw mut info).cast(),
                mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
        }
        .map_err(io::Error::other)?;
        Ok(Some(info.NumberOfLinks))
    }

    /// The shared folder itself is never renamed or deleted from the remote.
    /// Both need an open with DELETE access; asked for explicitly, it is
    /// refused here. Broader requests (GENERIC_ALL, MAXIMUM_ALLOWED) that would
    /// grant DELETE fail on the root guard, which denies delete sharing.
    pub(super) fn removes_root(request: &DeviceCreateRequest) -> bool {
        request.path.trim_matches(['\\', '/']).is_empty()
            && (request.desired_access.contains(DesiredAccess::DELETE)
                || request
                    .create_options
                    .contains(CreateOptions::FILE_DELETE_ON_CLOSE))
    }

    /// RDPDR paths use backslashes, but xrdp sends some requests (its reads,
    /// for one) with forward slashes, such as `/report.pdf`. The native backend
    /// would refuse those as rooted paths. A Windows file name cannot contain
    /// `/`, so it can only be a separator; `..` is still refused afterwards.
    pub(super) fn normalize_separators(req: &mut ServerDriveIoRequest) {
        let fix = |path: &mut String| {
            if path.contains('/') {
                *path = path.replace('/', "\\");
            }
        };
        match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(create) => fix(&mut create.path),
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(query) => fix(&mut query.path),
            ServerDriveIoRequest::ServerDriveSetInformationRequest(set) => {
                if let FileInformationClass::Rename(rename) = &mut set.set_buffer {
                    fix(&mut rename.file_name);
                }
            }
            _ => {}
        }
    }

    /// Whether a server path stays inside a shared folder as written: no `.` or
    /// `..` part, not rooted beyond one leading separator, no drive or device prefix.
    ///
    /// Expects `/` already normalized to `\`, and also treats `/` as a separator
    /// if called directly.
    pub(super) fn lexically_inside(remote_path: &str) -> bool {
        if remote_path.contains('\0') {
            return false;
        }
        // At most one leading separator is the RDPDR share-root prefix.
        let rest = remote_path.strip_prefix(['\\', '/']).unwrap_or(remote_path);
        if rest.starts_with(['\\', '/']) {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        let mut parts = rest.split(['\\', '/']).peekable();
        let mut index = 0usize;
        while let Some(part) = parts.next() {
            let is_last = parts.peek().is_none();
            // Reject empty components (`a\\b`, trailing separator), `.`, `..`,
            // and dot/space-only forms that Win32 strips down to `.` or `..`.
            if part.trim_end_matches(['.', ' ']).is_empty() {
                return false;
            }
            if index == 0 && has_drive_prefix(part) {
                return false;
            }
            // NT object-manager prefix (`\??\...`, `??\...`) when followed by more path;
            // a lone final `??` remains a valid two-character directory query pattern.
            if index == 0 && !is_last && part == "??" {
                return false;
            }
            // NTFS stream names (`file:stream`) are only valid on the final component,
            // and their base name must itself be non-empty and not a dot component.
            if let Some((base, _stream)) = part.split_once(':')
                && (!is_last || base.trim_end_matches(['.', ' ']).is_empty())
            {
                return false;
            }
            index += 1;
        }
        true
    }

    fn has_drive_prefix(part: &str) -> bool {
        let bytes = part.as_bytes();
        bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
    }

    fn request_path(req: &ServerDriveIoRequest) -> Option<&str> {
        match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(create) => Some(&create.path),
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(query) => Some(&query.path),
            ServerDriveIoRequest::ServerDriveSetInformationRequest(set) => {
                if let FileInformationClass::Rename(rename) = &set.set_buffer {
                    Some(&rename.file_name)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Refuse paths that leave the shared folder from text alone, before any
    /// link-count lookup or drive backend call (Req 4.2, 4.4, 4.5).
    fn path_refusal(req: &ServerDriveIoRequest) -> PduResult<Option<SvcMessage>> {
        let Some(path) = request_path(req) else {
            return Ok(None);
        };
        if lexically_inside(path) {
            return Ok(None);
        }
        Ok(Some(super::worker::error_reply(
            req,
            NtStatus::ACCESS_DENIED,
        )?))
    }

    /// A change is safe only for a new entry or one with a single name.
    fn may_change(root: &ShareRoot, remote_path: &str) -> bool {
        matches!(link_count(root, remote_path), Ok(None | Some(0 | 1)))
    }

    /// Security information the native backend can only read or write after
    /// enabling SeSecurityPrivilege (SACL, label and related parts) or the backup
    /// and restore privileges (`BACKUP`).
    const PRIVILEGED_SECURITY_INFORMATION: SecurityInformation = SecurityInformation::SACL
        .union(SecurityInformation::LABEL)
        .union(SecurityInformation::ATTRIBUTE)
        .union(SecurityInformation::SCOPE)
        .union(SecurityInformation::PROCESS_TRUST_LABEL)
        .union(SecurityInformation::BACKUP)
        .union(SecurityInformation::PROTECTED_SACL)
        .union(SecurityInformation::UNPROTECTED_SACL);

    /// The share acts with the workstation user's ordinary rights in either
    /// mode. The native backend would enable a privilege for these requests, so
    /// they are answered with STATUS_PRIVILEGE_NOT_HELD before it sees them.
    fn privilege_refusal(req: &ServerDriveIoRequest) -> PduResult<Option<SvcMessage>> {
        let denied = NtStatus::PRIVILEGE_NOT_HELD;
        let reply = match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(create)
                if create
                    .desired_access
                    .contains(DesiredAccess::ACCESS_SYSTEM_SECURITY) =>
            {
                RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(
                        create.device_io_request.clone(),
                        denied,
                    ),
                    file_id: 0,
                    information: Information::empty(),
                })
            }
            ServerDriveIoRequest::ServerDriveQuerySecurityRequest(query)
                if query
                    .security_information
                    .intersects(PRIVILEGED_SECURITY_INFORMATION) =>
            {
                RdpdrPdu::ClientDriveQuerySecurityResponse(ClientDriveQuerySecurityResponse {
                    device_io_response: DeviceIoResponse::new(
                        query.device_io_request.clone(),
                        denied,
                    ),
                    security_descriptor: None,
                })
            }
            ServerDriveIoRequest::ServerDriveSetSecurityRequest(set)
                if set
                    .security_information
                    .intersects(PRIVILEGED_SECURITY_INFORMATION) =>
            {
                RdpdrPdu::ClientDriveSetSecurityResponse(
                    ClientDriveSetSecurityResponse::new(set, denied)
                        .map_err(|e| ironrdp_pdu::encode_err!(e))?,
                )
            }
            _ => return Ok(None),
        };
        Ok(Some(SvcMessage::from(reply)))
    }

    /// The share's policy in front of the native backend: no privileges, and no
    /// change to a multiply linked file. On Windows, read-only mode is the
    /// native backend's own (`RedirectedDrive::new(.., read_only)`); on Linux
    /// and macOS this policy enforces it. Everything else is forwarded.
    #[derive(Debug)]
    pub(crate) struct ShareBackend {
        inner: Box<dyn RdpdrBackend>,
        /// Each drive device's bound folder.
        roots: HashMap<u32, ShareRoot>,
        /// The folder of every device, for a single-drive backend.
        root: Option<ShareRoot>,
        /// Devices this policy keeps read-only. Empty on Windows, where the
        /// native backend's own read-only mode applies.
        read_only: HashSet<u32>,
    }

    ironrdp_core::impl_as_any!(ShareBackend);

    impl ShareBackend {
        /// One drive: `root` must be the path of a [`super::BoundRoot`] held
        /// for the backend's lifetime.
        #[cfg_attr(
            not(all(test, windows)),
            allow(dead_code, reason = "sessions use with_roots")
        )]
        pub(crate) fn new(inner: Box<dyn RdpdrBackend>, root: ShareRoot) -> Self {
            Self {
                inner,
                roots: Default::default(),
                root: Some(root),
                read_only: Default::default(),
            }
        }

        /// Several drives, each device ID with its bound folder.
        pub(crate) fn with_roots(
            inner: Box<dyn RdpdrBackend>,
            roots: HashMap<u32, ShareRoot>,
        ) -> Self {
            Self {
                inner,
                roots,
                root: None,
                read_only: Default::default(),
            }
        }

        /// Refuse every change on these devices before the backend sees it
        /// (Linux and macOS; the native backend there has no read-only mode).
        #[cfg_attr(
            windows,
            allow(dead_code, reason = "Windows uses the native read-only mode")
        )]
        pub(crate) fn with_read_only(mut self, devices: impl IntoIterator<Item = u32>) -> Self {
            self.read_only.extend(devices);
            self
        }

        /// The reply refusing `req` on a read-only device, if it could change
        /// anything: an open that could write, create, replace or delete, and
        /// every write, set-information and set-security request. The status is
        /// the one the Windows native backend's read-only mode returns.
        fn read_only_refusal(&self, req: &ServerDriveIoRequest) -> PduResult<Option<SvcMessage>> {
            let protected = |io: &DeviceIoRequest| self.read_only.contains(&io.device_id);
            let status = NtStatus::MEDIA_WRITE_PROTECTED;
            let reply = match req {
                ServerDriveIoRequest::ServerCreateDriveRequest(create)
                    if protected(&create.device_io_request)
                        && (mutates(create)
                            || create.create_disposition != CreateDisposition::FILE_OPEN) =>
                {
                    RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                        device_io_reply: DeviceIoResponse::new(
                            create.device_io_request.clone(),
                            status,
                        ),
                        file_id: 0,
                        information: Information::empty(),
                    })
                }
                ServerDriveIoRequest::DeviceWriteRequest(write)
                    if protected(&write.device_io_request) =>
                {
                    RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                        device_io_reply: DeviceIoResponse::new(
                            write.device_io_request.clone(),
                            status,
                        ),
                        length: 0,
                    })
                }
                ServerDriveIoRequest::ServerDriveSetInformationRequest(set)
                    if protected(&set.device_io_request) =>
                {
                    RdpdrPdu::ClientDriveSetInformationResponse(
                        ClientDriveSetInformationResponse::new(set, status)
                            .map_err(|e| ironrdp_pdu::encode_err!(e))?,
                    )
                }
                ServerDriveIoRequest::ServerDriveSetSecurityRequest(set)
                    if protected(&set.device_io_request) =>
                {
                    RdpdrPdu::ClientDriveSetSecurityResponse(
                        ClientDriveSetSecurityResponse::new(set, status)
                            .map_err(|e| ironrdp_pdu::encode_err!(e))?,
                    )
                }
                _ => return Ok(None),
            };
            Ok(Some(SvcMessage::from(reply)))
        }

        /// A device without a known folder is refused any change.
        fn may_change_on(&self, device_id: u32, remote_path: &str) -> bool {
            self.roots
                .get(&device_id)
                .or(self.root.as_ref())
                .is_some_and(|root| may_change(root, remote_path))
        }

        fn refuses(&self, request: &DeviceCreateRequest) -> bool {
            removes_root(request)
                || (mutates(request)
                    && !self.may_change_on(request.device_io_request.device_id, &request.path))
        }
    }

    impl RdpdrBackend for ShareBackend {
        fn supports_drive_security(&self) -> bool {
            self.inner.supports_drive_security()
        }

        fn reset(&mut self) -> PduResult<()> {
            self.inner.reset()
        }

        fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
            self.inner.restore_drive(device_id)
        }

        fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
            self.inner.add_drive(device_id)
        }

        fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
            self.inner.remove_drive(device_id)
        }

        fn handle_server_device_announce_response(
            &mut self,
            pdu: ServerDeviceAnnounceResponse,
        ) -> PduResult<()> {
            self.inner.handle_server_device_announce_response(pdu)
        }

        fn handle_scard_call(
            &mut self,
            req: DeviceControlRequest<ScardIoCtlCode>,
            call: ScardCall,
        ) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_scard_call(req, call)
        }

        fn handle_drive_io_request(
            &mut self,
            mut req: ServerDriveIoRequest,
        ) -> PduResult<Vec<SvcMessage>> {
            normalize_separators(&mut req);
            if let Some(refusal) = path_refusal(&req)? {
                return Ok(vec![refusal]);
            }
            if let Some(refusal) = privilege_refusal(&req)? {
                return Ok(vec![refusal]);
            }
            if let Some(refusal) = self.read_only_refusal(&req)? {
                return Ok(vec![refusal]);
            }
            if let ServerDriveIoRequest::ServerCreateDriveRequest(create) = &req
                && self.refuses(create)
            {
                return Ok(vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
                    DeviceCreateResponse {
                        device_io_reply: DeviceIoResponse::new(
                            create.device_io_request.clone(),
                            NtStatus::ACCESS_DENIED,
                        ),
                        file_id: 0,
                        information: Information::empty(),
                    },
                ))]);
            }
            // Replacing a multiply linked file would unlink one of its names.
            if let ServerDriveIoRequest::ServerDriveSetInformationRequest(set) = &req
                && let FileInformationClass::Rename(rename) = &set.set_buffer
                && rename.replace_if_exists == Boolean::True
                && !self.may_change_on(set.device_io_request.device_id, &rename.file_name)
            {
                let refusal = ClientDriveSetInformationResponse::new(set, NtStatus::ACCESS_DENIED)
                    .map_err(|e| ironrdp_pdu::encode_err!(e))?;
                return Ok(vec![SvcMessage::from(
                    RdpdrPdu::ClientDriveSetInformationResponse(refusal),
                )]);
            }
            self.inner.handle_drive_io_request(req)
        }

        fn handle_drive_device_control(
            &mut self,
            req: DecodedDeviceControlRequest<AnyIoCtlCode>,
        ) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_drive_device_control(req)
        }

        fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
            self.inner.poll_deferred_messages()
        }

        fn handle_user_logged_on(&mut self, rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_user_logged_on(rdpdr)
        }

        fn handle_printer_io_request(
            &mut self,
            req: PrinterIoRequest,
        ) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_printer_io_request(req)
        }

        fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
            self.inner.handle_port_io_request(req)
        }

        fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
            self.inner.reject_printer_write(req)
        }
    }
}

/// Whether normalized Windows DOS path `candidate` lies strictly below `root`.
#[cfg(any(windows, test))]
fn dos_path_below(candidate: &str, root: &str) -> bool {
    let candidate = candidate
        .strip_prefix(r"\\?\")
        .unwrap_or(candidate)
        .to_lowercase();
    let root = root
        .strip_prefix(r"\\?\")
        .unwrap_or(root)
        .trim_end_matches('\\')
        .to_lowercase();
    if root.is_empty() {
        return false;
    }
    candidate
        .strip_prefix(&root)
        .is_some_and(|rest| rest.starts_with('\\') && !rest[1..].trim_matches('\\').is_empty())
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
mod path_gate_tests {
    use super::policy::{ShareBackend, ShareRoot, lexically_inside};
    use super::worker::error_reply;
    use ironrdp_pdu::PduResult;
    use ironrdp_rdpdr::backend::RdpdrBackend;
    use ironrdp_rdpdr::pdu::efs::{
        Boolean, CreateDisposition, CreateOptions, DesiredAccess, DeviceControlRequest,
        DeviceCreateRequest, DeviceIoRequest, FileAttributes, FileInformationClass,
        FileInformationClassLevel, FileRenameInformation, MajorFunction, MinorFunction, NtStatus,
        ServerDeviceAnnounceResponse, ServerDriveIoRequest, ServerDriveQueryDirectoryRequest,
        ServerDriveSetInformationRequest, SharedAccess,
    };
    use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
    use ironrdp_svc::SvcMessage;
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    const ACCESS_DENIED: u32 = 0xC000_0022;

    #[derive(Debug, Default)]
    struct Recording {
        calls: Arc<AtomicUsize>,
        paths: Arc<Mutex<Vec<String>>>,
    }
    ironrdp_core::impl_as_any!(Recording);

    impl RdpdrBackend for Recording {
        fn handle_server_device_announce_response(
            &mut self,
            _pdu: ServerDeviceAnnounceResponse,
        ) -> PduResult<()> {
            Ok(())
        }

        fn handle_scard_call(
            &mut self,
            _req: DeviceControlRequest<ScardIoCtlCode>,
            _call: ScardCall,
        ) -> PduResult<Vec<SvcMessage>> {
            unreachable!("no smart cards on a drive")
        }

        fn handle_drive_io_request(
            &mut self,
            req: ServerDriveIoRequest,
        ) -> PduResult<Vec<SvcMessage>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let path = match &req {
                ServerDriveIoRequest::ServerCreateDriveRequest(c) => Some(c.path.clone()),
                ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(q) => Some(q.path.clone()),
                ServerDriveIoRequest::ServerDriveSetInformationRequest(s) => {
                    if let FileInformationClass::Rename(r) = &s.set_buffer {
                        Some(r.file_name.clone())
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(p) = path {
                self.paths.lock().unwrap().push(p);
            }
            Ok(Vec::new())
        }
    }

    #[cfg(windows)]
    fn test_root(path: &Path) -> ShareRoot {
        path.to_path_buf()
    }

    #[cfg(not(windows))]
    fn test_root(path: &Path) -> ShareRoot {
        let real = fs::canonicalize(path).expect("canonicalize temp share root");
        Arc::new(super::unix::open_folder(&real).expect("open temp share root"))
    }

    fn encode_reply(message: &SvcMessage) -> (u32, u32, Vec<u8>) {
        let bytes = message.encode_unframed_pdu().expect("encode reply");
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        (word(8), word(12), bytes)
    }

    fn create_req(
        path: &str,
        completion_id: u32,
        access: DesiredAccess,
        disposition: CreateDisposition,
    ) -> ServerDriveIoRequest {
        ServerDriveIoRequest::ServerCreateDriveRequest(DeviceCreateRequest {
            device_io_request: DeviceIoRequest {
                device_id: 1,
                file_id: 0,
                completion_id,
                major_function: MajorFunction::Create,
                minor_function: MinorFunction::from(0),
            },
            desired_access: access,
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            shared_access: SharedAccess::empty(),
            create_disposition: disposition,
            create_options: CreateOptions::empty(),
            path: path.into(),
        })
    }

    fn query_dir_req(path: &str, completion_id: u32) -> ServerDriveIoRequest {
        ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(ServerDriveQueryDirectoryRequest {
            device_io_request: DeviceIoRequest {
                device_id: 1,
                file_id: 2,
                completion_id,
                major_function: MajorFunction::DirectoryControl,
                minor_function: MinorFunction::IRP_MN_QUERY_DIRECTORY,
            },
            file_info_class_lvl: FileInformationClassLevel::FILE_DIRECTORY_INFORMATION,
            initial_query: 1,
            path: path.into(),
        })
    }

    fn rename_req(path: &str, completion_id: u32, replace: bool) -> ServerDriveIoRequest {
        ServerDriveIoRequest::ServerDriveSetInformationRequest(ServerDriveSetInformationRequest {
            device_io_request: DeviceIoRequest {
                device_id: 1,
                file_id: 3,
                completion_id,
                major_function: MajorFunction::SetInformation,
                minor_function: MinorFunction::from(0),
            },
            set_buffer: FileInformationClass::Rename(FileRenameInformation {
                replace_if_exists: if replace {
                    Boolean::True
                } else {
                    Boolean::False
                },
                file_name: path.into(),
            }),
        })
    }

    #[test]
    fn lexically_inside_refuses_escape_rooted_and_device_spellings() {
        // Single leading `/` is xrdp's share-root prefix (normalized to `\`,
        // e.g. `/docs/report.pdf` -> `\docs\report.pdf`); rooted forms beyond
        // one leading separator (`\/etc/passwd`, `//etc/passwd`, `\\server\share\x`),
        // dot/dot-dot components, drive prefixes, and NT device prefixes are refused.
        let refused = [
            r"..",
            r"\..",
            "/..",
            r"..\x",
            "../x",
            r"\..\x",
            "/../x",
            r"a\..\..\x",
            "a/../../x",
            r".\x",
            "./x",
            r"\.\x",
            "/./x",
            ".",
            r"\.",
            "/.",
            r"a\.\b",
            "a/./b",
            r"\.. \x",
            r"\..:stream",
            r"\.:stream",
            r"\:stream",
            r"\\server\share\x",
            "//server/share/x",
            r"\\?\C:\x",
            "//?/C:/x",
            r"\\.\C:\x",
            "//./C:/x",
            r"\\.\NUL",
            "//./NUL",
            r"\/etc/passwd",
            "//etc/passwd",
            r"\\etc\passwd",
            r"/\etc\passwd",
            r"\\",
            "//",
            r"C:\x",
            "C:/x",
            r"\C:\x",
            "/C:/x",
            r"c:\x",
            "C:x",
            r"\C:x",
            r"\??\C:\x",
            "/??/C:/x",
            r"??\etc\passwd",
            "??/etc/passwd",
            r"\a\\b",
            r"\a\",
            "\\a\0b",
        ];
        for path in refused {
            assert!(!lexically_inside(path), "expected refusal for {path:?}");
        }

        let allowed = [
            "",
            r"\",
            "/",
            r"\file.txt",
            "/data.bin",
            "/docs/report.pdf",
            r"Documents\report.txt",
            r"\.hidden",
            r"\..hidden",
            r"\%2e%2e\x",
            r"%2e%2e\x",
            "/%2e%2e/x",
            r"\*",
            "*",
            r"\sub\*.txt",
            r"\??",
            r"\linked.txt:notes",
            r"\linked.txt::$DATA",
            r"\sub\a:notes",
            r"\bad<name>.txt",
            r"\CON",
        ];
        for path in allowed {
            assert!(lexically_inside(path), "expected acceptance for {path:?}");
        }
    }

    #[test]
    fn share_backend_refuses_escape_paths_for_open_create_query_and_rename_without_calling_inner() {
        let base = tempfile::tempdir().unwrap();
        let share_dir = base.path().join("share");
        fs::create_dir(&share_dir).unwrap();
        // Outside file with two hard links: must not leak existence or link count (Req 4.4).
        let outside_existing = base.path().join("secret.txt");
        fs::write(&outside_existing, b"secret").unwrap();
        fs::hard_link(&outside_existing, base.path().join("secret-alias.txt")).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let mut backend = ShareBackend::with_roots(
            Box::new(Recording {
                calls: Arc::clone(&calls),
                paths: Arc::clone(&paths),
            }),
            HashMap::from([(1, test_root(&share_dir))]),
        );

        let refused = [
            r"..\secret.txt",
            "../secret.txt",
            r"\..\secret.txt",
            "/../secret.txt",
            r"..\missing.txt",
            "../missing.txt",
            r"a\..\..\x",
            "a/../../x",
            r".\x",
            "./x",
            r"\.\x",
            "/./x",
            r"\\server\share\x",
            "//server/share/x",
            r"\\?\C:\x",
            "//?/C:/x",
            r"\\.\NUL",
            "//./NUL",
            r"\/etc/passwd",
            "//etc/passwd",
            r"C:\x",
            "C:/x",
            r"\C:\x",
            "/C:/x",
            "C:x",
            r"\??\C:\x",
            "/??/C:/x",
        ];

        for (i, path) in refused.iter().enumerate() {
            let cid = (i as u32 + 1) * 10;
            let requests = [
                create_req(
                    path,
                    cid,
                    DesiredAccess::GENERIC_READ,
                    CreateDisposition::FILE_OPEN,
                ),
                create_req(
                    path,
                    cid + 1,
                    DesiredAccess::GENERIC_WRITE,
                    CreateDisposition::FILE_CREATE,
                ),
                query_dir_req(path, cid + 2),
                rename_req(path, cid + 3, false),
                rename_req(path, cid + 4, true),
            ];
            for req in requests {
                let expected = encode_reply(&error_reply(&req, NtStatus::ACCESS_DENIED).unwrap());
                let replies = backend.handle_drive_io_request(req).unwrap();
                assert_eq!(replies.len(), 1, "one refusal reply for {path:?}");
                let actual = encode_reply(&replies[0]);
                assert_eq!(actual.1, ACCESS_DENIED, "ACCESS_DENIED for {path:?}");
                assert_eq!(
                    actual, expected,
                    "reply must match request shape for {path:?}"
                );
            }
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "inner backend must see nothing for refused paths"
        );

        // Req 4.4: identical reply bytes for the same refused path whether nothing,
        // a single file, or a multiply-linked file exists at that outside target.
        let outside_probe = base.path().join("probe.txt");
        let probe_replies = |backend: &mut ShareBackend| {
            [
                encode_reply(
                    &backend
                        .handle_drive_io_request(create_req(
                            r"..\probe.txt",
                            901,
                            DesiredAccess::GENERIC_WRITE,
                            CreateDisposition::FILE_OPEN,
                        ))
                        .unwrap()[0],
                ),
                encode_reply(
                    &backend
                        .handle_drive_io_request(query_dir_req(r"..\probe.txt", 902))
                        .unwrap()[0],
                ),
                encode_reply(
                    &backend
                        .handle_drive_io_request(rename_req(r"..\probe.txt", 903, true))
                        .unwrap()[0],
                ),
            ]
        };
        let when_missing = probe_replies(&mut backend);
        fs::write(&outside_probe, b"outside").unwrap();
        let when_single = probe_replies(&mut backend);
        fs::hard_link(&outside_probe, base.path().join("probe-alias.txt")).unwrap();
        let when_linked = probe_replies(&mut backend);
        assert_eq!(when_missing, when_single);
        assert_eq!(when_missing, when_linked);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn share_backend_forwards_percent_encoded_dotdot_and_valid_paths() {
        let base = tempfile::tempdir().unwrap();
        let share_dir = base.path().join("share");
        fs::create_dir(&share_dir).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let mut backend = ShareBackend::with_roots(
            Box::new(Recording {
                calls: Arc::clone(&calls),
                paths: Arc::clone(&paths),
            }),
            HashMap::from([(1, test_root(&share_dir))]),
        );

        let valid = [
            (r"\%2e%2e\x", r"\%2e%2e\x"),
            (r"%2e%2e\x", r"%2e%2e\x"),
            ("/%2e%2e/x", r"\%2e%2e\x"),
            ("/docs/report.pdf", r"\docs\report.pdf"),
            (r"\sub\*", r"\sub\*"),
        ];
        for (i, (input, expected_normalized)) in valid.iter().enumerate() {
            let cid = (i as u32 + 1) * 10;
            assert!(
                backend
                    .handle_drive_io_request(create_req(
                        input,
                        cid,
                        DesiredAccess::GENERIC_READ,
                        CreateDisposition::FILE_OPEN,
                    ))
                    .unwrap()
                    .is_empty()
            );
            assert!(
                backend
                    .handle_drive_io_request(create_req(
                        input,
                        cid + 1,
                        DesiredAccess::GENERIC_WRITE,
                        CreateDisposition::FILE_CREATE,
                    ))
                    .unwrap()
                    .is_empty()
            );
            assert!(
                backend
                    .handle_drive_io_request(query_dir_req(input, cid + 2))
                    .unwrap()
                    .is_empty()
            );
            assert!(
                backend
                    .handle_drive_io_request(rename_req(input, cid + 3, true))
                    .unwrap()
                    .is_empty()
            );
            let seen = paths.lock().unwrap();
            assert!(seen.iter().rev().take(4).all(|p| p == expected_normalized));
        }
        assert_eq!(calls.load(Ordering::SeqCst), valid.len() * 4);
    }

    #[test]
    fn dos_path_below_requires_strict_descendant_on_component_boundary() {
        use super::dos_path_below;

        assert!(dos_path_below(r"C:\share\file.txt", r"C:\share"));
        assert!(dos_path_below(r"C:\share\sub\file.txt", r"C:\share\"));
        assert!(dos_path_below(r"c:\SHARE\Sub\File.txt", r"C:\share"));
        assert!(dos_path_below(r"\\?\C:\share\file.txt", r"\\?\C:\share"));
        assert!(dos_path_below(r"C:\file.txt", r"C:\"));

        assert!(!dos_path_below(r"C:\share", r"C:\share"));
        assert!(!dos_path_below(r"C:\share\", r"C:\share"));
        assert!(!dos_path_below(r"C:\share\\", r"C:\share"));
        assert!(!dos_path_below(r"C:\share-other\file.txt", r"C:\share"));
        assert!(!dos_path_below(r"C:\outside\file.txt", r"C:\share"));
        assert!(!dos_path_below(r"D:\share\file.txt", r"C:\share"));
        assert!(!dos_path_below(r"\file.txt", ""));
    }
}

#[cfg(all(test, windows))]
mod tests;

#[cfg(windows)]
mod windows_root {
    use std::{
        fs::File,
        io, mem,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        path::{Component, Path, PathBuf, Prefix},
    };
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES,
        FILE_TRAVERSE, FileAttributeTagInfo, FileIdInfo, GETFINALPATHNAMEBYHANDLE_FLAGS,
        GetFileInformationByHandleEx, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };

    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    /// FILE_SHARE_READ | FILE_SHARE_WRITE: other opens may read and write,
    /// but none may request DELETE, which rename, move and delete require.
    const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum BindError {
        /// The path is not a subfolder of a local drive letter.
        NotADriveFolder,
        /// A component is missing or cannot be opened.
        Unavailable(String),
        /// A component is a junction, symbolic link or other reparse point.
        Link(PathBuf),
        /// A component is not a directory.
        NotADirectory(PathBuf),
        /// Another program holds a component open for rename or delete.
        Busy(PathBuf),
        /// The folder at this path is not the granted folder.
        Replaced,
    }

    impl std::fmt::Display for BindError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::NotADriveFolder => {
                    f.write_str("The shared folder is not a folder on a local drive letter.")
                }
                Self::Unavailable(cause) => {
                    write!(f, "The shared folder is not available: {cause}")
                }
                Self::Link(path) => write!(
                    f,
                    "{} is a link or junction, so the folder is not shared.",
                    path.display()
                ),
                Self::NotADirectory(path) => write!(f, "{} is not a folder.", path.display()),
                Self::Busy(path) => write!(
                    f,
                    "{} is being renamed or deleted by another program.",
                    path.display()
                ),
                Self::Replaced => {
                    f.write_str("The shared folder was replaced. Choose it again to share it.")
                }
            }
        }
    }

    /// The granted folder, held in place for the drive's lifetime.
    pub(crate) struct BoundRoot {
        path: PathBuf,
        /// Volume root first, the granted folder last. Dropping them ends the guard.
        _guards: Vec<File>,
    }

    impl std::fmt::Debug for BoundRoot {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("BoundRoot")
                .field("path", &self.path)
                .finish_non_exhaustive()
        }
    }

    impl BoundRoot {
        /// Guard every component of `path` and verify that the folder there
        /// is the granted one.
        pub(crate) fn bind(
            path: &Path,
            volume_id: u64,
            file_id: [u8; 16],
        ) -> Result<Self, BindError> {
            let mut components = path.components();
            let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) =
                (components.next(), components.next())
            else {
                return Err(BindError::NotADriveFolder);
            };
            if !matches!(prefix.kind(), Prefix::Disk(_)) {
                return Err(BindError::NotADriveFolder);
            }
            let names: Vec<_> = components.collect();
            if names.is_empty() || names.iter().any(|c| !matches!(c, Component::Normal(_))) {
                return Err(BindError::NotADriveFolder);
            }
            // The volume root cannot be renamed; guard each folder below it in
            // order. A guarded parent cannot be renamed, so a child found under
            // it is the child at that path from then on.
            let mut current = PathBuf::from(prefix.as_os_str());
            current.push(Component::RootDir.as_os_str());
            let mut guards = Vec::with_capacity(names.len());
            let mut paths = Vec::with_capacity(names.len());
            for name in names {
                current.push(name.as_os_str());
                guards.push(guard(&current)?);
                paths.push(current.clone());
            }
            // With every guard held, check again that no component became a
            // link and that the root resolves to the granted path; a
            // substituted drive letter or a short name resolves elsewhere.
            for (file, path) in guards.iter().zip(&paths) {
                check_directory(file, path)?;
            }
            let root = guards.last().expect("at least one component");
            match resolves_to(handle(root), &current) {
                Ok(true) => {}
                Ok(false) => return Err(BindError::Replaced),
                Err(cause) => return Err(BindError::Unavailable(cause)),
            }
            let (volume, file) =
                identity(root).map_err(|e| BindError::Unavailable(e.to_string()))?;
            if (volume, file) != (volume_id, file_id) {
                return Err(BindError::Replaced);
            }
            Ok(Self {
                path: current,
                _guards: guards,
            })
        }

        /// The path the native backend reopens; it cannot change while bound.
        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    fn guard(path: &Path) -> Result<File, BindError> {
        let file = File::options()
            // Read and traverse access make the share mode binding on later opens.
            .access_mode(
                FILE_LIST_DIRECTORY.0 | FILE_TRAVERSE.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE,
            )
            .share_mode(SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            .map_err(|error| match error.raw_os_error() {
                Some(ERROR_SHARING_VIOLATION) => BindError::Busy(path.to_path_buf()),
                _ => BindError::Unavailable(format!("{}: {error}", path.display())),
            })?;
        check_directory(&file, path)?;
        Ok(file)
    }

    /// The open component is a plain directory, not a link.
    fn check_directory(file: &File, path: &Path) -> Result<(), BindError> {
        let attributes = attributes(file).map_err(|e| BindError::Unavailable(e.to_string()))?;
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(BindError::Link(path.to_path_buf()));
        }
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(BindError::NotADirectory(path.to_path_buf()));
        }
        Ok(())
    }

    /// The open handle's normalized final DOS path, with any `\\?\` prefix removed.
    fn final_dos_path(target_handle: HANDLE) -> Result<String, String> {
        let mut buffer = vec![0u16; 512];
        loop {
            // SAFETY: The buffer is owned and its length is passed; the handle
            // belongs to an open file for the duration of the call.
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    target_handle,
                    &mut buffer,
                    GETFINALPATHNAMEBYHANDLE_FLAGS(FILE_NAME_NORMALIZED.0 | VOLUME_NAME_DOS.0),
                )
            } as usize;
            if length == 0 {
                return Err("Could not resolve the folder's location.".into());
            }
            if length < buffer.len() {
                let resolved = String::from_utf16_lossy(&buffer[..length]);
                return Ok(resolved
                    .strip_prefix(r"\\?\")
                    .unwrap_or(&resolved)
                    .to_owned());
            }
            buffer.resize(length + 1, 0);
        }
    }

    /// Whether the open handle's final DOS path is `path` itself.
    pub(crate) fn resolves_to(target_handle: HANDLE, path: &Path) -> Result<bool, String> {
        let resolved = final_dos_path(target_handle)?;
        let chosen = path.to_string_lossy();
        Ok(resolved.to_lowercase() == chosen.trim_end_matches('\\').to_lowercase())
    }

    /// The normalized final DOS path of `root` opened without following a reparse point.
    pub(super) fn final_path_of(root: &Path) -> io::Result<String> {
        let root_file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .share_mode(0x7)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(root)?;
        final_dos_path(handle(&root_file)).map_err(io::Error::other)
    }

    /// Whether `target_handle`'s final DOS path lies strictly below `root_final` (Req 4.3).
    pub(super) fn handle_resolves_below(
        target_handle: HANDLE,
        root_final: &str,
    ) -> io::Result<bool> {
        let target_path = final_dos_path(target_handle).map_err(io::Error::other)?;
        Ok(super::dos_path_below(&target_path, root_final))
    }

    /// Whether the open handle is a junction, symbolic link, or other reparse point.
    pub(super) fn is_reparse_point(file: &File) -> io::Result<bool> {
        Ok(attributes(file)? & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }

    fn handle(file: &File) -> HANDLE {
        HANDLE(file.as_raw_handle())
    }

    fn attributes(file: &File) -> io::Result<u32> {
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: The buffer is an owned struct of the size passed; the handle
        // stays open for the call.
        unsafe {
            GetFileInformationByHandleEx(
                handle(file),
                FileAttributeTagInfo,
                (&raw mut tag).cast(),
                mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        }
        .map_err(io::Error::other)?;
        Ok(tag.FileAttributes)
    }

    fn identity(file: &File) -> io::Result<(u64, [u8; 16])> {
        let mut id = FILE_ID_INFO::default();
        // SAFETY: As in `attributes`.
        unsafe {
            GetFileInformationByHandleEx(
                handle(file),
                FileIdInfo,
                (&raw mut id).cast(),
                mem::size_of::<FILE_ID_INFO>() as u32,
            )
        }
        .map_err(io::Error::other)?;
        Ok((id.VolumeSerialNumber, id.FileId.Identifier))
    }

    /// For tests: the identity a grant would record for `path`.
    #[cfg(test)]
    pub(crate) fn identity_of(path: &Path) -> (u64, [u8; 16]) {
        identity(&guard(path).unwrap()).unwrap()
    }
}

#[cfg(all(test, windows))]
pub(crate) use windows_root::identity_of;

/// For tests: the identity a grant would record for `path`.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) fn identity_of(path: &std::path::Path) -> (u64, [u8; 16]) {
    let folder = unix::open_folder(path).unwrap();
    unix::identity(&nix::sys::stat::fstat(&folder).unwrap())
}
