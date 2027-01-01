use std::collections::BTreeMap;

use serde::Deserialize;
use utils41::ScriptPermissions;

use crate::MAX_DECUDK_PAYLOAD_BYTES;
use crate::MAX_DRCS_PAYLOAD_BYTES;
use crate::MAX_DRCS_TOTAL_STORAGE_BYTES;
use crate::MAX_MACRO_BYTES;
use crate::MAX_MACRO_INVOCATION_DEPTH;
use crate::MAX_UDK_BYTES;
use crate::deserialize::TolerantUsize;
use crate::deserialize::bool_default;
use crate::deserialize::tolerant_default;

const DEFAULT_XTGETTCAP_PAYLOAD_BYTES: usize = 4096;
const DEFAULT_GLYPH_STORAGE_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_KITTY_GRAPHICS_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_KITTY_GRAPHICS_STORAGE_BYTES: usize = 128 * 1024 * 1024;
const DEFAULT_INLINE_GRAPHICS_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_INLINE_GRAPHICS_DECODED_BYTES: usize = 128 * 1024 * 1024;

/// Permission gates for terminal features that can execute stored data or
/// otherwise need explicit host approval.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FeaturePermissions {
    /// Permission gate for VT420 programmable macros.
    pub macros: ProgramAllowlist,
    /// Permission gate for DEC user-defined keys and related keyboard controls.
    pub udks: ProgramAllowlist,
    /// Permission gates for host-driven OSC 52 clipboard access.
    pub clipboard: ClipboardPermissions,
    /// Permission gate for host-driven kitty graphics file reads.
    pub kitty_graphics_files: PermissionPolicy,
    /// Also allow requests to consume temporary files and shared memory.
    pub kitty_graphics_temporary_media: bool,
    /// Let terminal output request a change to the window grid size.
    pub host_resize: bool,
    /// Allow OSC 9 and 777 messages to reach the desktop.
    pub notifications: bool,
    /// Rectangle checksums can reveal screen contents one cell at a time.
    pub screen_checksums: bool,
}

/// Runtime resource limits for terminal-owned protocol state.
///
/// These are deliberately grouped separately from feature permissions:
/// permissions answer "may this feature run?", while limits answer "how much
/// state may this terminal retain or process for enabled features?".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct TerminalLimits {
    /// Maximum decoded bytes retained across all VT macro definitions.
    #[serde(deserialize_with = "TolerantUsize::<MAX_MACRO_BYTES>::deserialize")]
    pub macro_storage_bytes: usize,
    /// Maximum nested macro expansion depth.
    #[serde(deserialize_with = "TolerantUsize::<MAX_MACRO_INVOCATION_DEPTH>::deserialize")]
    pub macro_invocation_depth: usize,
    /// Maximum decoded bytes retained across all DEC user-defined keys.
    #[serde(deserialize_with = "TolerantUsize::<MAX_UDK_BYTES>::deserialize")]
    pub udk_storage_bytes: usize,
    /// Maximum bytes accumulated for one DECUDK DCS payload.
    #[serde(deserialize_with = "TolerantUsize::<MAX_DECUDK_PAYLOAD_BYTES>::deserialize")]
    pub decudk_payload_bytes: usize,
    /// Maximum bytes accumulated for one DRCS DCS payload.
    #[serde(deserialize_with = "TolerantUsize::<MAX_DRCS_PAYLOAD_BYTES>::deserialize")]
    pub drcs_payload_bytes: usize,
    /// Maximum bytes accumulated for one XTGETTCAP capability query payload.
    #[serde(deserialize_with = "TolerantUsize::<DEFAULT_XTGETTCAP_PAYLOAD_BYTES>::deserialize")]
    pub xtgettcap_payload_bytes: usize,
    /// DRCS budget: decoded pixels plus 128 bytes per glyph variant and
    /// 256 bytes per occupied font buffer. Excludes older snapshots.
    #[serde(deserialize_with = "TolerantUsize::<MAX_DRCS_TOTAL_STORAGE_BYTES>::deserialize")]
    pub drcs_storage_bytes: usize,
    /// Session glyph outlines, including a fixed charge per registration.
    #[serde(deserialize_with = "TolerantUsize::<DEFAULT_GLYPH_STORAGE_BYTES>::deserialize")]
    pub glyph_storage_bytes: usize,
    /// Maximum base64 payload bytes accepted for one kitty graphics command.
    #[serde(
        deserialize_with = "TolerantUsize::<DEFAULT_KITTY_GRAPHICS_PAYLOAD_BYTES>::deserialize"
    )]
    pub kitty_graphics_payload_bytes: usize,
    /// Maximum decoded kitty image bytes retained for reusable images.
    /// Also caps shared in-flight render bytes when starting a Kitty frame
    /// edit.
    #[serde(
        deserialize_with = "TolerantUsize::<DEFAULT_KITTY_GRAPHICS_STORAGE_BYTES>::deserialize"
    )]
    pub kitty_graphics_storage_bytes: usize,
    /// Maximum wire payload bytes for a Sixel or iTerm2 image transfer.
    #[serde(
        deserialize_with = "TolerantUsize::<DEFAULT_INLINE_GRAPHICS_PAYLOAD_BYTES>::deserialize"
    )]
    pub inline_graphics_payload_bytes: usize,
    /// Maximum decoded RGBA bytes retained by inline placements per terminal.
    /// Also caps shared in-flight render bytes when starting a sixel render.
    #[serde(
        deserialize_with = "TolerantUsize::<DEFAULT_INLINE_GRAPHICS_DECODED_BYTES>::deserialize"
    )]
    pub inline_graphics_decoded_bytes: usize,
}

impl Default for TerminalLimits {
    fn default() -> Self {
        Self {
            macro_storage_bytes: MAX_MACRO_BYTES,
            macro_invocation_depth: MAX_MACRO_INVOCATION_DEPTH,
            udk_storage_bytes: MAX_UDK_BYTES,
            decudk_payload_bytes: MAX_DECUDK_PAYLOAD_BYTES,
            drcs_payload_bytes: MAX_DRCS_PAYLOAD_BYTES,
            xtgettcap_payload_bytes: DEFAULT_XTGETTCAP_PAYLOAD_BYTES,
            drcs_storage_bytes: MAX_DRCS_TOTAL_STORAGE_BYTES,
            glyph_storage_bytes: DEFAULT_GLYPH_STORAGE_BYTES,
            kitty_graphics_payload_bytes: DEFAULT_KITTY_GRAPHICS_PAYLOAD_BYTES,
            kitty_graphics_storage_bytes: DEFAULT_KITTY_GRAPHICS_STORAGE_BYTES,
            inline_graphics_payload_bytes: DEFAULT_INLINE_GRAPHICS_PAYLOAD_BYTES,
            inline_graphics_decoded_bytes: DEFAULT_INLINE_GRAPHICS_DECODED_BYTES,
        }
    }
}

/// Coarse allow/deny gate for a protocol feature.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub enum ProgramAllowlist {
    /// Deny all requests for this feature.
    #[default]
    #[serde(alias = "none", alias = "deny")]
    DenyAll,
    /// Allow all requests for this feature.
    #[serde(alias = "*", alias = "all")]
    AllowAll,
}

impl ProgramAllowlist {
    /// Whether this gate allows the protected feature.
    pub fn allow(&self) -> bool {
        match self {
            Self::DenyAll => false,
            Self::AllowAll => true,
        }
    }
}

/// Permission gates for host-driven clipboard access.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct ClipboardPermissions {
    /// Whether host programs may read local clipboard contents.
    #[serde(deserialize_with = "tolerant_default")]
    pub read: PermissionPolicy,
    /// Whether host programs may write local clipboard contents.
    #[serde(deserialize_with = "tolerant_default")]
    pub write: PermissionPolicy,
}

/// Privacy policy for local desktop notifications sent by term41.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct NotificationSecurityConfig {
    /// Include verified command text in command-completion desktop
    /// notifications.
    #[serde(deserialize_with = "bool_default")]
    pub display_command_text: bool,
}

/// Permission policy for one host-mediated local resource access direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionPolicy {
    /// Ask the user for this request.
    #[default]
    #[serde(alias = "request")]
    Ask,
    /// Allow every request without prompting.
    #[serde(alias = "*", alias = "all")]
    Allow,
    /// Deny every request without prompting.
    #[serde(alias = "no", alias = "none")]
    Deny,
}

#[derive(Deserialize)]
struct ScriptPermissionSettings {
    #[serde(default, deserialize_with = "bool_default")]
    filesystem: bool,
    #[serde(default, deserialize_with = "bool_default")]
    shell: bool,
    #[serde(default, deserialize_with = "bool_default")]
    process_info: bool,
    #[serde(default, deserialize_with = "bool_default")]
    resource_usage: bool,
}

impl From<ScriptPermissionSettings> for ScriptPermissions {
    fn from(settings: ScriptPermissionSettings) -> Self {
        Self {
            filesystem: settings.filesystem,
            shell: settings.shell,
            process_info: settings.process_info,
            resource_usage: settings.resource_usage,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct SecuritySettings {
    features: AllowFeaturesConfig,
    clipboard: ClipboardPermissions,
    kitty_graphics: KittyGraphicsPermissionsConfig,
    notifications: NotificationSecurityConfig,
    limits: TerminalLimits,
    scripts: BTreeMap<String, ScriptPermissionSettings>,
}

#[derive(Debug)]
pub(crate) struct BuiltSecurity {
    pub feature_permissions: FeaturePermissions,
    pub notification_security: NotificationSecurityConfig,
    pub limits: TerminalLimits,
    pub script_permissions: BTreeMap<String, ScriptPermissions>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AllowFeaturesConfig {
    #[serde(deserialize_with = "bool_default")]
    host_resize: bool,
    #[serde(deserialize_with = "bool_default")]
    notifications: bool,
    #[serde(deserialize_with = "bool_default")]
    screen_checksums: bool,
    #[serde(deserialize_with = "tolerant_default")]
    macros: ProgramAllowlist,
    #[serde(deserialize_with = "tolerant_default")]
    udks: ProgramAllowlist,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct KittyGraphicsPermissionsConfig {
    #[serde(deserialize_with = "tolerant_default")]
    files: PermissionPolicy,
    #[serde(deserialize_with = "bool_default")]
    temporary_media: bool,
}

impl SecuritySettings {
    pub(crate) fn into_built(self) -> BuiltSecurity {
        BuiltSecurity {
            feature_permissions: FeaturePermissions {
                macros: self.features.macros,
                udks: self.features.udks,
                clipboard: self.clipboard,
                kitty_graphics_files: self.kitty_graphics.files,
                kitty_graphics_temporary_media: self.kitty_graphics.temporary_media,
                host_resize: self.features.host_resize,
                notifications: self.features.notifications,
                screen_checksums: self.features.screen_checksums,
            },
            notification_security: self.notifications,
            limits: self.limits,
            script_permissions: self
                .scripts
                .into_iter()
                .map(|(name, settings)| (name, settings.into()))
                .collect(),
        }
    }
}
