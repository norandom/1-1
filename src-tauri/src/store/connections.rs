//! Connection data model shared by the v1 legacy format and the unified
//! v2 library document (task 6.6): the persisted [`ConnectionConfig`], the
//! CRUD/import wire payload [`ConnectionInput`] (serde-defaulted ownership
//! fields), and the import parsers/mappers (`.rdp` files, SSH configs).
//!
//! The v1 `ConnectionStore` (bare-array `connections.json` owner) was
//! RETIRED by task 6.6: `store::library::LibraryStore` is now the single
//! owner of `connections.json` (v2 document) and serves all connection
//! CRUD through its single-lock transaction core (see `store::library`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DisplayMode {
    #[default]
    Fit,
    Native,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResizeMode {
    #[default]
    Dynamic,
    Fixed,
}
/// An explicit connection hint, not measured bandwidth or a rate limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkHint {
    #[default]
    Lan,
    Wan,
    BroadbandHigh,
    BroadbandLow,
    Satellite,
    Modem,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorDepth {
    #[serde(rename = "15")]
    Bpp15,
    #[serde(rename = "16")]
    Bpp16,
    #[serde(rename = "24")]
    Bpp24,
    #[default]
    #[serde(rename = "32")]
    Bpp32,
}
impl ColorDepth {
    pub fn bits(self) -> u32 {
        match self {
            Self::Bpp15 => 15,
            Self::Bpp16 => 16,
            Self::Bpp24 => 24,
            Self::Bpp32 => 32,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BulkCompression {
    #[default]
    Off,
    Rdp4,
    Rdp5,
    Rdp6,
    Rdp61,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClipboardDirection {
    Off,
    #[default]
    Bidirectional,
    LocalToRemote,
    RemoteToLocal,
}
impl ClipboardDirection {
    pub fn sends(self) -> bool {
        matches!(self, Self::Bidirectional | Self::LocalToRemote)
    }
    pub fn receives(self) -> bool {
        matches!(self, Self::Bidirectional | Self::RemoteToLocal)
    }
}

/// Where the session's bottom control bar appears.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BottomBar {
    /// A status row below the desktop.
    #[default]
    Always,
    /// An overlay shown and hidden with the top session toolbar.
    WithToolbar,
}

/// How the remote desktop follows the local display density (Retina, HiDPI).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DisplayScaling {
    /// Physical pixels, with the remote UI scaled to the local density.
    #[default]
    Automatic,
    /// Physical pixels at 100%: the most desktop space, small text on HiDPI.
    Off,
    /// Physical pixels at a chosen scale (`HostProfile::scale_percent`).
    Custom,
    /// One remote pixel per logical local pixel at 100%, enlarged locally.
    LowResolution,
}

/// How shared-folder file data shares the connection with input and frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferPace {
    /// Small slices: the pointer and typing stay smooth; copies are slower.
    #[default]
    Responsive,
    /// Medium slices.
    Balanced,
    /// Whole replies: the fastest copies; the session can stutter meanwhile.
    Fastest,
}

impl TransferPace {
    /// The most file data the operating system may queue for sending. Input
    /// and frame acknowledgements wait behind whatever is queued, so a small
    /// buffer keeps them prompt. `None` keeps the system's own sizing.
    pub fn send_buffer_bytes(self) -> Option<usize> {
        match self {
            Self::Responsive => Some(32 * 1024),
            Self::Balanced => Some(128 * 1024),
            Self::Fastest => None,
        }
    }

    /// File bytes written to the server per session-loop turn.
    pub fn slice_bytes(self) -> usize {
        match self {
            Self::Responsive => 16 * 1024,
            Self::Balanced => 64 * 1024,
            Self::Fastest => usize::MAX,
        }
    }
}

/// Which keyboard layout the session reports at connect (spec
/// rdp-keyboard-layout, requirement 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyboardLayoutChoice {
    /// `"automatic"` (the detected local layout) or `"serverDefault"`
    /// (report nothing, as before).
    Named(KeyboardLayoutName),
    /// A fixed Windows keyboard layout identifier (KLID).
    Fixed(u32),
}

impl Default for KeyboardLayoutChoice {
    fn default() -> Self {
        Self::AUTOMATIC
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyboardLayoutName {
    Automatic,
    ServerDefault,
}

impl KeyboardLayoutChoice {
    pub const AUTOMATIC: Self = Self::Named(KeyboardLayoutName::Automatic);
}

/// How key presses travel (requirement 2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyboardKeys {
    /// Printable characters as Unicode, everything else as scancodes.
    #[default]
    Automatic,
    /// Every key as a scancode (the behavior before 21 November 2026).
    Physical,
}

/// Which graphics codecs the host is offered (spec rdp-terminal-graphics,
/// requirement 4). Applies at the next connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GraphicsChoice {
    /// The graphics pipeline without H.264 (ClearCodec, planar, RemoteFX
    /// Progressive): what 1-1 offered before the setting existed.
    #[default]
    Automatic,
    /// The graphics pipeline with H.264 AVC420; needs the OpenH264 decoder.
    Avc420,
    /// The graphics pipeline with H.264 AVC444 and AVC420; needs the decoder.
    Avc444,
    /// No graphics pipeline; RemoteFX as a bitmap codec. One lowercase word
    /// so the saved value and the `--graphics` word are the same.
    #[serde(rename = "remotefx")]
    RemoteFx,
}

/// How the connection is secured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SecurityLayer {
    /// TLS, with NLA where the server offers it.
    #[default]
    Automatic,
    /// Standard RDP Security (128-bit RC4) for hosts that refuse TLS and NLA.
    /// The server's RSA key can be reviewed and confirmed per host; without a
    /// confirmed key, no password is sent. See `rdp/legacy_security.rs`.
    Legacy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HostProfile {
    pub idle_preview: bool,
    pub clipboard_direction: ClipboardDirection,
    pub color_depth: ColorDepth,
    pub bulk_compression: BulkCompression,
    pub display_mode: DisplayMode,
    pub resize_mode: ResizeMode,
    pub wallpaper: bool,
    pub full_window_drag: bool,
    pub menu_animations: bool,
    pub themes: bool,
    pub cursor_shadow: bool,
    pub cursor_blinking: bool,
    pub desktop_composition: bool,
    pub network_hint: NetworkHint,
    pub bottom_bar: BottomBar,
    pub scaling: DisplayScaling,
    /// The scale in percent for `DisplayScaling::Custom`.
    pub scale_percent: u32,
    /// Keep this host's password in the system keychain. When off, 1-1 asks
    /// for it at connect and holds it only for that session.
    pub save_password: bool,
    pub transfer_pace: TransferPace,
    /// The keyboard layout reported at connect.
    pub keyboard_layout: KeyboardLayoutChoice,
    pub keyboard_keys: KeyboardKeys,
    /// Super chords reach the remote as Ctrl chords; Super alone stays the
    /// Windows key.
    pub super_as_ctrl: bool,
    pub security: SecurityLayer,
    pub graphics: GraphicsChoice,
    /// The desktop scale factor (100–500%) requested for the running session,
    /// measured by the window at connect and resize. Runtime only, never saved.
    #[serde(skip)]
    pub desktop_scale: Option<u32>,
}
impl Default for HostProfile {
    fn default() -> Self {
        Self {
            idle_preview: false,
            clipboard_direction: ClipboardDirection::default(),
            color_depth: ColorDepth::default(),
            bulk_compression: BulkCompression::default(),
            display_mode: DisplayMode::Fit,
            resize_mode: ResizeMode::Dynamic,
            wallpaper: false,
            full_window_drag: true,
            menu_animations: false,
            themes: false,
            cursor_shadow: false,
            cursor_blinking: true,
            desktop_composition: false,
            network_hint: NetworkHint::Lan,
            bottom_bar: BottomBar::Always,
            scaling: DisplayScaling::Automatic,
            scale_percent: 100,
            save_password: true,
            transfer_pace: TransferPace::Responsive,
            keyboard_layout: KeyboardLayoutChoice::AUTOMATIC,
            keyboard_keys: KeyboardKeys::Automatic,
            super_as_ctrl: true,
            security: SecurityLayer::Automatic,
            graphics: GraphicsChoice::Automatic,
            desktop_scale: None,
        }
    }
}

/// `#rgb`, `#rrggbb` or `#rrggbbaa`, ASCII hex digits in either case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ColorAccent(String);

impl ColorAccent {
    /// Parse an accent colour in `#rgb`, `#rrggbb`, or `#rrggbbaa` hex form.
    pub fn parse(value: &str) -> Option<Self> {
        let bytes = value.as_bytes();
        if bytes.first() == Some(&b'#')
            && matches!(bytes.len(), 4 | 7 | 9)
            && bytes[1..].iter().all(u8::is_ascii_hexdigit)
        {
            Some(Self(value.to_string()))
        } else {
            None
        }
    }

    /// Borrow the validated hex colour string.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "ColorAccent API method; serialized directly via serde(transparent)"
        )
    )]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// For `Option<ColorAccent>` fields: any other value reads as `None`.
fn lenient_accent<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ColorAccent>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|v| v.as_str().and_then(ColorAccent::parse)))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default, deserialize_with = "lenient_accent")]
    pub color_accent: Option<ColorAccent>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub display_width: Option<u32>,
    #[serde(default)]
    pub display_height: Option<u32>,
    #[serde(default = "default_font_smoothing")]
    pub font_smoothing: bool,
    #[serde(default)]
    pub host_profile: HostProfile,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub last_connected_at: Option<DateTime<Utc>>,
    /// Task 5.3 (Req 12.2/12.10): marks a synthetic (mock) saved connection.
    /// Data only — production builds reject mock-session requests at the
    /// connect boundary (`rdp::session::admit_mock_session`) and reject
    /// mock-flagged CREATE requests at the store boundary (task 6.6); no
    /// production write path sets it. Test-support builds seed and persist
    /// it for the harness.
    #[serde(default)]
    pub mock: bool,
    /// Task 6.1 (Req 10.1/10.8): owning library in the v2 library document
    /// (design "LibraryStore v2", ConnectionConfigV2). Empty for v1-era
    /// records until the migration (task 6.3) assigns a default library;
    /// `store::library::LibraryDocument::validate` rejects unowned entries.
    #[serde(default)]
    pub library_id: String,
    /// Task 6.1: optional folder placement inside the owning library.
    #[serde(default)]
    pub folder_id: Option<String>,
}

/// Input type for creating/updating connections (no id or timestamps).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionInput {
    pub name: String,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default, deserialize_with = "lenient_accent")]
    pub color_accent: Option<ColorAccent>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub display_width: Option<u32>,
    #[serde(default)]
    pub display_height: Option<u32>,
    #[serde(default = "default_font_smoothing")]
    pub font_smoothing: bool,
    #[serde(default)]
    pub host_profile: Option<HostProfile>,
    /// Task 5.3: persisted mock flag (see `ConnectionConfig::mock`).
    /// Rejected on create in production builds (Req 12.10).
    #[serde(default)]
    pub mock: bool,
    /// Task 6.6 (design "Data Contracts & Integration"): CRUD payloads gain
    /// library/folder ownership. Empty `library_id` routes the connection
    /// to the store's default library; a `folder_id` without a library
    /// resolves the folder's own library. Ownership is assigned on CREATE
    /// only — updates preserve placement (moves go through `move_node`).
    #[serde(default)]
    pub library_id: String,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

fn default_port() -> u16 {
    3389
}

fn default_font_smoothing() -> bool {
    true
}

/// Map a parsed SSH-config host entry into a connection input (Req 1.3):
/// host, PORT (where available — regression for baseline defect B3-3,
/// which hardcoded 3389 and discarded the parsed Port), username, the
/// `ssh-import` tag, and a hard-coded non-mock flag (Req 12.10: imports
/// never create synthetic connections).
pub fn ssh_host_to_connection_input(host: &crate::utils::ssh_config::SshHost) -> ConnectionInput {
    ConnectionInput {
        name: host.name.clone(),
        host: host.hostname.clone(),
        port: host.port.unwrap_or(3389),
        username: host.user.clone().unwrap_or_default(),
        domain: String::new(),
        color_accent: None,
        tags: vec!["ssh-import".to_string()],
        display_width: None,
        display_height: None,
        font_smoothing: true,
        host_profile: Default::default(),
        mock: false,
        library_id: String::new(),
        folder_id: None,
        password: None,
    }
}

/// Parse a .rdp file and extract connection info.
pub fn parse_rdp_file(path: &str) -> Result<ConnectionInput, String> {
    // File size check (max 1MB)
    let metadata =
        std::fs::metadata(path).map_err(|e| format!("Failed to read file metadata: {}", e))?;
    if metadata.len() > 1_048_576 {
        return Err("RDP file exceeds maximum size of 1MB".to_string());
    }

    let content =
        std::fs::read_to_string(path).map_err(|e| format!("Failed to read file: {}", e))?;

    let mut host = String::new();
    let mut port: u16 = 3389;
    let mut username = String::new();
    let mut domain = String::new();
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut font_smoothing = default_font_smoothing();
    let mut host_profile = HostProfile::default();

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        // RDP file format: "key:type:value"
        let parts: Vec<&str> = line.splitn(3, ':').collect();
        if parts.len() < 3 {
            continue;
        }

        let key = parts[0].trim();
        let value = parts[2].trim();

        match key {
            "full address" => {
                // May contain host:port
                if let Some((h, p)) = value.rsplit_once(':') {
                    host = h.to_string();
                    port = p.parse().unwrap_or(3389);
                } else {
                    host = value.to_string();
                }
            }
            "username" => username = value.to_string(),
            "domain" => domain = value.to_string(),
            "desktopwidth" => width = value.parse().ok(),
            "desktopheight" => height = value.parse().ok(),
            "allow font smoothing" if parts[1].trim() == "i" => match value {
                "0" => font_smoothing = false,
                "1" => font_smoothing = true,
                _ => {}
            },
            key if parts[1].trim() == "i" => {
                if key == "session bpp" {
                    host_profile.color_depth = match value {
                        "15" => ColorDepth::Bpp15,
                        "16" => ColorDepth::Bpp16,
                        "24" => ColorDepth::Bpp24,
                        "32" => ColorDepth::Bpp32,
                        _ => host_profile.color_depth,
                    };
                } else if key == "compression" {
                    host_profile.bulk_compression = match value {
                        "0" => BulkCompression::Off,
                        // The .rdp boolean enables the highest supported bulk mode.
                        "1" => BulkCompression::Rdp61,
                        _ => host_profile.bulk_compression,
                    };
                } else if key == "connection type" {
                    host_profile.network_hint = match value {
                        "1" => NetworkHint::Modem,
                        "2" => NetworkHint::BroadbandLow,
                        "3" => NetworkHint::Satellite,
                        "4" => NetworkHint::BroadbandHigh,
                        "5" => NetworkHint::Wan,
                        "6" => NetworkHint::Lan,
                        _ => host_profile.network_hint,
                    };
                } else if let Some(enabled) = match value {
                    "0" => Some(false),
                    "1" => Some(true),
                    _ => None,
                } {
                    match key {
                        "disable wallpaper" => host_profile.wallpaper = !enabled,
                        "disable full window drag" => host_profile.full_window_drag = !enabled,
                        "disable menu anims" => host_profile.menu_animations = !enabled,
                        "disable themes" => host_profile.themes = !enabled,
                        "disable cursor shadow" => host_profile.cursor_shadow = !enabled,
                        "disable cursor setting" => host_profile.cursor_blinking = !enabled,
                        "allow desktop composition" => host_profile.desktop_composition = enabled,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if host.is_empty() {
        return Err("No host found in .rdp file".to_string());
    }

    let name = format!("{} (imported)", host);

    Ok(ConnectionInput {
        name,
        host,
        port,
        username,
        domain,
        color_accent: None,
        tags: vec!["imported".to_string()],
        display_width: width,
        display_height: height,
        font_smoothing,
        host_profile: Some(host_profile),
        mock: false,
        library_id: String::new(),
        folder_id: None,
        password: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp_rdp(content: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f.flush().unwrap();
        f
    }

    /// Spec rdp-keyboard-layout 4.3: hosts from older versions read as
    /// Automatic; the three settings round-trip.
    #[test]
    fn keyboard_settings_default_to_automatic_and_round_trip() {
        let old: HostProfile =
            serde_json::from_value(serde_json::json!({"idlePreview": true})).unwrap();
        assert_eq!(old.keyboard_layout, KeyboardLayoutChoice::AUTOMATIC);
        assert_eq!(old.keyboard_keys, KeyboardKeys::Automatic);
        assert!(old.super_as_ctrl);

        for (json, choice) in [
            (
                serde_json::json!("automatic"),
                KeyboardLayoutChoice::AUTOMATIC,
            ),
            (
                serde_json::json!("serverDefault"),
                KeyboardLayoutChoice::Named(KeyboardLayoutName::ServerDefault),
            ),
            (serde_json::json!(1031), KeyboardLayoutChoice::Fixed(0x407)),
        ] {
            let profile: HostProfile = serde_json::from_value(serde_json::json!({
                "keyboardLayout": json, "keyboardKeys": "physical", "superAsCtrl": false
            }))
            .unwrap();
            assert_eq!(profile.keyboard_layout, choice);
            assert_eq!(profile.keyboard_keys, KeyboardKeys::Physical);
            assert!(!profile.super_as_ctrl);
            let back = serde_json::to_value(&profile).unwrap();
            assert_eq!(back["keyboardLayout"], json);
        }
        assert!(
            serde_json::from_value::<HostProfile>(serde_json::json!({"keyboardLayout": "qwerty"}))
                .is_err()
        );
    }

    #[test]
    fn security_defaults_to_automatic_and_legacy_is_a_saved_choice() {
        let old: HostProfile = serde_json::from_str("{}").unwrap();
        assert_eq!(old.security, SecurityLayer::Automatic);
        assert_eq!(serde_json::to_value(&old).unwrap()["security"], "automatic");
        let legacy: HostProfile = serde_json::from_str(r#"{"security":"legacy"}"#).unwrap();
        assert_eq!(legacy.security, SecurityLayer::Legacy);
        assert_eq!(serde_json::to_value(&legacy).unwrap()["security"], "legacy");
        assert!(serde_json::from_str::<HostProfile>(r#"{"security":"none"}"#).is_err());
    }

    #[test]
    fn graphics_defaults_to_automatic_and_each_choice_round_trips() {
        let old: HostProfile = serde_json::from_str(r#"{"idlePreview":true}"#).unwrap();
        assert_eq!(old.graphics, GraphicsChoice::Automatic);
        assert_eq!(serde_json::to_value(&old).unwrap()["graphics"], "automatic");
        for (wire, choice) in [
            ("automatic", GraphicsChoice::Automatic),
            ("avc420", GraphicsChoice::Avc420),
            ("avc444", GraphicsChoice::Avc444),
            ("remotefx", GraphicsChoice::RemoteFx),
        ] {
            let profile: HostProfile =
                serde_json::from_value(serde_json::json!({ "graphics": wire })).unwrap();
            assert_eq!(profile.graphics, choice);
            assert_eq!(serde_json::to_value(&profile).unwrap()["graphics"], wire);
        }
        assert!(serde_json::from_str::<HostProfile>(r#"{"graphics":"h264"}"#).is_err());
    }

    #[test]
    fn graphics_preferences_default_validate_and_import() {
        let defaults: HostProfile = serde_json::from_str("{}").unwrap();
        let value = serde_json::to_value(defaults).unwrap();
        assert_eq!(value["colorDepth"], "32");
        assert_eq!(value["idlePreview"], false);
        assert_eq!(value["bulkCompression"], "off");
        assert!(serde_json::from_str::<HostProfile>(r#"{"colorDepth":"8"}"#).is_err());
        assert!(serde_json::from_str::<HostProfile>(r#"{"bulkCompression":"unknown"}"#).is_err());
        for depth in [15, 16, 24, 32] {
            for (compression, expected) in [(0, "off"), (1, "rdp61")] {
                let f = write_temp_rdp(&format!(
                    "full address:s:graphics.invalid\nsession bpp:i:{depth}\ncompression:i:{compression}\n"
                ));
                let imported = parse_rdp_file(f.path().to_str().unwrap()).unwrap();
                let profile = serde_json::to_value(imported.host_profile.unwrap()).unwrap();
                assert_eq!(profile["colorDepth"], depth.to_string());
                assert_eq!(profile["idlePreview"], false);
                assert_eq!(profile["bulkCompression"], expected);
            }
        }
    }

    #[test]
    fn bottom_bar_defaults_to_always_and_round_trips() {
        let legacy: HostProfile = serde_json::from_str(r#"{"idlePreview":true}"#).unwrap();
        assert_eq!(legacy.bottom_bar, BottomBar::Always);
        let chosen: HostProfile = serde_json::from_str(r#"{"bottomBar":"withToolbar"}"#).unwrap();
        assert_eq!(chosen.bottom_bar, BottomBar::WithToolbar);
        assert_eq!(
            serde_json::to_value(chosen).unwrap()["bottomBar"],
            "withToolbar"
        );
        assert!(serde_json::from_str::<HostProfile>(r#"{"bottomBar":"sometimes"}"#).is_err());
    }

    #[test]
    fn host_profile_rdp_import_applies_disable_polarity() {
        let f = write_temp_rdp(
            "full address:s:profile.invalid\ndisable wallpaper:i:0\ndisable full window drag:i:1\ndisable menu anims:i:0\ndisable themes:i:0\ndisable cursor shadow:i:0\ndisable cursor setting:i:1\nallow desktop composition:i:1\nconnection type:i:3\nallow font smoothing:i:0\n",
        );
        let input = parse_rdp_file(f.path().to_str().unwrap()).unwrap();
        let value = serde_json::to_value(input).unwrap();
        assert_eq!(value["hostProfile"]["fullWindowDrag"], false);
        assert_eq!(value["hostProfile"]["wallpaper"], true);
        assert_eq!(value["hostProfile"]["networkHint"], "satellite");
        assert_eq!(value["fontSmoothing"], false);
    }

    #[test]
    fn host_profile_rdp_import_handles_each_value_and_ignores_unknowns() {
        for (key, field, inverse) in [
            ("disable wallpaper", "wallpaper", true),
            ("disable full window drag", "fullWindowDrag", true),
            ("disable menu anims", "menuAnimations", true),
            ("disable themes", "themes", true),
            ("disable cursor shadow", "cursorShadow", true),
            ("disable cursor setting", "cursorBlinking", true),
            ("allow desktop composition", "desktopComposition", false),
        ] {
            for enabled in [false, true] {
                let file = write_temp_rdp(&format!(
                    "full address:s:test.invalid\n{key}:i:{}\n",
                    u8::from(enabled)
                ));
                let parsed = parse_rdp_file(file.path().to_str().unwrap()).unwrap();
                assert_eq!(
                    serde_json::to_value(parsed).unwrap()["hostProfile"][field],
                    enabled != inverse
                );
            }
        }
        for (number, hint) in [
            (1, "modem"),
            (2, "broadbandLow"),
            (3, "satellite"),
            (4, "broadbandHigh"),
            (5, "wan"),
            (6, "lan"),
            (7, "lan"),
        ] {
            let file = write_temp_rdp(&format!(
                "full address:s:test.invalid\nconnection type:i:{number}\ndisable wallpaper:s:0\ndisable full window drag:i:9\nunknown:i:1\n"
            ));
            let parsed = parse_rdp_file(file.path().to_str().unwrap()).unwrap();
            let profile = serde_json::to_value(parsed).unwrap()["hostProfile"].clone();
            assert_eq!(profile["networkHint"], hint);
            assert_eq!(profile["wallpaper"], false);
            assert_eq!(profile["fullWindowDrag"], true);
        }
    }

    #[test]
    fn test_parse_valid_rdp_file() {
        let f = write_temp_rdp(
            "full address:s:server.example.com\n\
             username:s:admin\n\
             domain:s:CORP\n",
        );
        let result = parse_rdp_file(f.path().to_str().unwrap()).unwrap();
        assert_eq!(result.host, "server.example.com");
        assert_eq!(result.port, 3389);
        assert_eq!(result.username, "admin");
        assert_eq!(result.domain, "CORP");
        // Task 6.6: .rdp imports default to the store's default-library
        // destination and are always non-mock (Req 1.3/12.10).
        assert_eq!(result.library_id, "");
        assert_eq!(result.folder_id, None);
        assert!(!result.mock);
    }

    #[test]
    fn test_parse_rdp_file_with_port_in_address() {
        let f = write_temp_rdp("full address:s:myhost:3390\n");
        let result = parse_rdp_file(f.path().to_str().unwrap()).unwrap();
        assert_eq!(result.host, "myhost");
        assert_eq!(result.port, 3390);
    }

    #[test]
    fn test_parse_rdp_file_missing_host() {
        let f = write_temp_rdp("username:s:admin\n");
        let result = parse_rdp_file(f.path().to_str().unwrap());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("No host"));
    }

    #[test]
    fn test_parse_rdp_file_empty() {
        let f = write_temp_rdp("");
        let result = parse_rdp_file(f.path().to_str().unwrap());
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_rdp_file_with_resolution() {
        let f = write_temp_rdp(
            "full address:s:host.local\n\
             desktopwidth:i:1920\n\
             desktopheight:i:1080\n",
        );
        let result = parse_rdp_file(f.path().to_str().unwrap()).unwrap();
        assert_eq!(result.display_width, Some(1920));
        assert_eq!(result.display_height, Some(1080));
    }

    // DEFECT B3-5 (baseline-coverage.md row 1.3): IPv6 literals in `full address`
    // are mangled — rsplit_once(':') treats the last colon-group separator as a
    // host:port split, yielding host "fe80:" and port 1.
    #[test]
    fn test_parse_rdp_ipv6_literal_mangled_defect_b3_5() {
        let f = write_temp_rdp("full address:s:fe80::1\n");
        let result = parse_rdp_file(f.path().to_str().unwrap()).unwrap();
        assert_eq!(result.host, "fe80:", "current (defective) host split");
        assert_eq!(result.port, 1, "current (defective) port parse");
    }

    // The task 3.1/5.3 ConnectionStore CRUD/persistence tests were PORTED
    // to the unified v2 store (task 6.6): see `store::library` modules
    // `connection_crud_tests` (round-trips, validation incl. the flipped
    // B3-1 regression, secret-free file, delete, duplicate),
    // `unification_tests` (the fail-closed replacement for defect B3-4's
    // corrupt-file characterization) and the cfg-gated mock-policy modules
    // (the v1 mock round-trip, split per build). The .rdp parser tests
    // above stay: the parser itself is unchanged (incl. the pinned B3-5,
    // restored verbatim — baseline-coverage.md row 1.3 evidence).

    // ---- Task 6.6 (Req 1.3): v2 CRUD payload ownership + import mapping ---

    #[test]
    fn test_connection_input_defaults_ownership_when_fields_are_absent() {
        // The wire payload (create/update) accepts v1-era bodies without
        // libraryId/folderId: serde defaults route them to the default
        // library destination (design "Data Contracts & Integration").
        let input: ConnectionInput =
            serde_json::from_str(r#"{"name":"Legacy Body","host":"legacy.invalid","port":3389}"#)
                .unwrap();
        assert_eq!(input.library_id, "");
        assert_eq!(input.folder_id, None);

        let round: ConnectionInput =
            serde_json::from_str(&serde_json::to_string(&input).unwrap()).unwrap();
        assert_eq!(round.library_id, "");
        assert_eq!(round.folder_id, None);
    }

    #[test]
    fn test_connection_input_carries_library_and_folder_ownership() {
        let input: ConnectionInput = serde_json::from_str(
            r#"{"name":"Filed","host":"filed.invalid","port":3390,
                "libraryId":"11111111-1111-4111-8111-111111111111",
                "folderId":"22222222-2222-4222-8222-222222222222"}"#,
        )
        .unwrap();
        assert_eq!(input.library_id, "11111111-1111-4111-8111-111111111111");
        assert_eq!(
            input.folder_id.as_deref(),
            Some("22222222-2222-4222-8222-222222222222")
        );
    }

    /// Regression for baseline defect B3-3: the SSH import command used to
    /// hardcode port 3389 and discard the parsed `Port`. The mapping helper
    /// now carries the parsed port (defaulting to 3389) and keeps imports
    /// non-mock (Req 1.3, 12.10).
    #[test]
    fn test_ssh_host_to_connection_input_uses_the_parsed_port_regression_b3_3() {
        use crate::utils::ssh_config::SshHost;

        let with_port = SshHost {
            name: "db".into(),
            hostname: "db.example.com".into(),
            port: Some(2222),
            user: Some("ops".into()),
        };
        let input = ssh_host_to_connection_input(&with_port);
        assert_eq!(input.name, "db");
        assert_eq!(input.host, "db.example.com");
        assert_eq!(input.port, 2222, "parsed SSH Port is not discarded");
        assert_eq!(input.username, "ops");
        assert!(!input.mock, "imports are always non-mock");
        assert_eq!(input.tags, vec!["ssh-import".to_string()]);
        assert_eq!(input.password, None);

        let without_port = SshHost {
            name: "plain".into(),
            hostname: "plain.example.com".into(),
            port: None,
            user: None,
        };
        let default_input = ssh_host_to_connection_input(&without_port);
        assert_eq!(default_input.port, 3389);
        assert_eq!(default_input.username, "");
    }

    #[test]
    fn color_accent_accepts_hex_formats_and_rejects_everything_else() {
        for valid in [
            "#abc",
            "#ABC",
            "#aBc",
            "#ff8800",
            "#FF8800",
            "#aB12cD",
            "#11223344",
            "#AABBCCDD",
            "#12ab34EF",
        ] {
            let parsed = ColorAccent::parse(valid).unwrap_or_else(|| {
                panic!("expected valid hex color {valid:?} to parse");
            });
            assert_eq!(parsed.as_str(), valid);
        }

        for invalid in [
            "url(https://evil.example/x)",
            "red",
            "#fff; background: url(x)",
            "ff0000",
            "#12",
            "#1234",
            "#12345",
            "#1234567",
            "#123456789",
            "#zzzzzz",
            " #ff0000 ",
            "",
            "#",
            "#ff0000\n",
        ] {
            assert_eq!(
                ColorAccent::parse(invalid),
                None,
                "expected invalid accent {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn color_accent_deserializes_leniently_and_round_trips_valid_values() {
        for valid in ["#abc", "#AbC123", "#001122Ff"] {
            let input_json = serde_json::json!({
                "name": "ValidHost",
                "host": "valid.invalid",
                "port": 3390,
                "colorAccent": valid,
            });
            let input: ConnectionInput = serde_json::from_value(input_json).unwrap();
            assert_eq!(input.color_accent, ColorAccent::parse(valid));
            let input_out = serde_json::to_value(&input).unwrap();
            assert_eq!(input_out["colorAccent"], valid);

            let cfg_json = serde_json::json!({
                "id": "11111111-1111-4111-8111-111111111111",
                "name": "ValidHost",
                "host": "valid.invalid",
                "port": 3390,
                "colorAccent": valid,
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z",
                "libraryId": "lib-1",
            });
            let cfg: ConnectionConfig = serde_json::from_value(cfg_json).unwrap();
            assert_eq!(cfg.color_accent, ColorAccent::parse(valid));
            let cfg_out = serde_json::to_value(&cfg).unwrap();
            assert_eq!(cfg_out["colorAccent"], valid);
        }

        for invalid in [
            serde_json::json!("url(https://evil.example/x)"),
            serde_json::json!("red"),
            serde_json::json!("#fff; background: url(x)"),
            serde_json::json!("ff0000"),
            serde_json::json!("#12"),
            serde_json::json!("#1234"),
            serde_json::json!("#12345"),
            serde_json::json!("#1234567"),
            serde_json::json!("#123456789"),
            serde_json::json!("#zzzzzz"),
            serde_json::json!(" #ff0000 "),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!(null),
            serde_json::json!({"hex": "#ff0000"}),
            serde_json::json!(["#ff0000"]),
        ] {
            let input: ConnectionInput = serde_json::from_value(serde_json::json!({
                "name": "Host",
                "host": "host.invalid",
                "port": 3391,
                "colorAccent": invalid,
            }))
            .unwrap();
            assert_eq!(input.name, "Host");
            assert_eq!(input.host, "host.invalid");
            assert_eq!(input.port, 3391);
            assert_eq!(input.color_accent, None);

            let cfg: ConnectionConfig = serde_json::from_value(serde_json::json!({
                "id": "11111111-1111-4111-8111-111111111111",
                "name": "Host",
                "host": "host.invalid",
                "port": 3391,
                "colorAccent": invalid,
                "createdAt": "2026-01-01T00:00:00Z",
                "updatedAt": "2026-01-01T00:00:00Z",
                "libraryId": "lib-1",
            }))
            .unwrap();
            assert_eq!(cfg.id, "11111111-1111-4111-8111-111111111111");
            assert_eq!(cfg.name, "Host");
            assert_eq!(cfg.host, "host.invalid");
            assert_eq!(cfg.port, 3391);
            assert_eq!(cfg.library_id, "lib-1");
            assert_eq!(cfg.color_accent, None);
        }

        // Absent field reads as None as well.
        let absent_input: ConnectionInput = serde_json::from_value(serde_json::json!({
            "name": "Host",
            "host": "host.invalid",
        }))
        .unwrap();
        assert_eq!(absent_input.color_accent, None);
    }
}
