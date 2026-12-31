use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use config41::FeaturePermissions;
use config41::TerminalLimits;
use utils41::Instant;

use crate::C1Mode;
use crate::ConformanceLevel;
use crate::LegacyKeys;
use crate::MouseEncoding;
use crate::MouseTracking;
use crate::dec::r#macro::MacroStore;
use crate::dec::udk::UdkState;
use crate::drcs::DrcsStore;

/// Safety deadline for mode 2026 synchronized updates. If an app sends BSU
/// (`CSI ? 2026 h`) but never sends ESU (because it crashed, was killed,
/// forgot the terminator, etc.) rendering resumes after this window so the
/// UI doesn't appear frozen.
pub(crate) const SYNCHRONIZED_UPDATE_TIMEOUT: Duration = Duration::from_millis(150);

/// Security-sensitive protocol state and VT extension storage.
#[derive(Debug, Default)]
pub struct TerminalProtocolState {
    /// Physical size of the host monitor for XTWINOPS. Headless hosts can
    /// leave this unset to decline screen-size queries.
    pub monitor_pixels: Option<(u32, u32)>,
    /// Host-configured permission gates for optional terminal features.
    pub feature_permissions: FeaturePermissions,
    pub notification_support: crate::NotificationSupport,
    pub(crate) kitty_file_policy_generation: Arc<AtomicU64>,
    pub(crate) kitty_transfers: crate::osc::kitty_transfer::Transfers,
    pub(crate) notifications: crate::osc::notification::Pending,
    pub(crate) kitty_clipboard: crate::osc::kitty_clipboard::ClipboardTransfer,
    pub(crate) paste_grant: Option<crate::osc::kitty_clipboard::PasteGrant>,
    /// Host-configured resource limits for protocol-owned state.
    pub limits: TerminalLimits,
    /// VT420 macro definitions accumulated from DECDMAC / related controls.
    pub macros: MacroStore,
    /// DEC user-defined keys and related keyboard-control state.
    pub udks: UdkState,
    /// Soft character-set storage for DRCS loads and reports.
    pub drcs: DrcsStore,
}

impl TerminalProtocolState {
    pub(crate) fn kitty_file_policy_generation(&self) -> u64 {
        self.kitty_file_policy_generation.load(Ordering::Acquire)
    }

    pub(crate) fn bump_kitty_file_policy_generation(&self) {
        self.kitty_file_policy_generation
            .fetch_add(1, Ordering::Release);
    }

    pub(crate) fn can_program_keys(&self) -> bool {
        self.feature_permissions.udks.allow()
            && self.limits.udk_storage_bytes > 0
            && self.limits.decudk_payload_bytes > 0
    }

    pub(crate) fn can_use_macros(&self) -> bool {
        self.macro_feature_enabled()
            && self.limits.macro_storage_bytes > 0
            && self.limits.macro_invocation_depth > 0
    }
}

/// Image-protocol storage and image-id allocation state.
#[derive(Debug, Default)]
pub struct TerminalImageState {
    pub(crate) render_budget: crate::screen::placement::RenderBudget,
    pub(crate) next_image_id: u64,
    pub(crate) screen_epoch: u64,
    pub(crate) reset_revision: u64,
    pub(crate) pending_kitty_files: crate::graphics::PendingKittyFiles,
    /// Kitty graphics protocol image store. Images transmitted via `a=t`
    /// live here until placed or deleted.
    pub kitty_images: image41::kitty::KittyImageStore,
    /// Accumulates chunks for multi-part kitty graphics transmissions.
    pub kitty_chunked: image41::kitty::ChunkedTransmission,
    pub(crate) kitty_upload: UploadActivity,
    /// Accumulates chunks for multi-part iTerm2 graphics transmissions
    /// (`MultipartFile` -> `FilePart*` -> `FileEnd`).
    pub iterm_chunked: image41::iterm::ChunkedTransmission,
    pub(crate) iterm_upload: UploadActivity,
}

impl TerminalImageState {
    pub(crate) fn mark_reset(&mut self) {
        self.reset_revision = self.reset_revision.wrapping_add(1);
    }

    pub(crate) fn cancel_kitty_upload(&mut self) {
        self.kitty_chunked.clear();
        self.kitty_upload.update(false);
    }

    pub(crate) fn cancel_iterm_upload(&mut self) {
        self.iterm_chunked.cancel();
        self.iterm_upload.update(false);
    }

    pub(crate) fn expire_uploads(
        &mut self,
        now: Instant,
    ) {
        if self
            .kitty_upload
            .deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.cancel_kitty_upload();
        }
        if self
            .iterm_upload
            .deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.cancel_iterm_upload();
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct UploadActivity {
    pub(crate) deadline: Option<Instant>,
    // Keep the revision under the lock while the buffer is out of the terminal.
    pub(crate) revision: u64,
}

impl UploadActivity {
    pub(crate) fn update(
        &mut self,
        pending: bool,
    ) {
        self.revision = self.revision.wrapping_add(1);
        self.deadline = pending.then(|| Instant::now() + crate::processing::PAYLOAD_IDLE_TIMEOUT);
    }
}

/// State machine for absorbing the two parameter bytes of a VT52
/// `ESC Y Pr Pc` direct cursor address. The bytes arrive as separate
/// parser actions after the `EscDispatch { byte: 'Y' }` is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vt52CursorAddr {
    /// Not inside a VT52 ESC Y sequence.
    Idle,
    /// Got `ESC Y`; the next byte(s) contain the row.
    AwaitingRow,
    /// Got the row byte; waiting for the column byte.
    AwaitingCol(u8),
}

/// Terminal-level modes toggled by escape sequences (DECSET/DECRST, mode
/// 2004, mode 2026, etc.) and reset together by RIS. Grouping them keeps
/// the `Terminal` struct focused and lets handler functions accept a single
/// `&mut TerminalModes` instead of five separate parameters.
#[derive(Debug)]
pub struct TerminalModes {
    pub pointer: cursor_icon::CursorIcon,
    pub(crate) default_pointer: cursor_icon::CursorIcon,
    pub(crate) grabbed_pointer: cursor_icon::CursorIcon,
    pub(crate) pointer_stacks: [Vec<cursor_icon::CursorIcon>; 2],
    pub keyboard_locked: bool,
    pub local_echo: bool,
    pub smooth_scroll: bool,
    pub(crate) checksum_flags: u16,
    pub legacy_keys: LegacyKeys,
    pub(crate) saved_alt_escape: Option<Option<bool>>,
    /// Currently-active mouse tracking mode requested by the app via DECSET.
    pub mouse_tracking: MouseTracking,
    pub(crate) allow_shift_escape: bool,
    pub(crate) shift_escape: bool,
    pub(crate) locator: crate::locator::Locator,
    /// Wire encoding used for mouse events.
    pub mouse_encoding: MouseEncoding,
    pub alternate_scroll: bool,
    /// Mode 2004 - when enabled, pasted text is wrapped in
    /// `\x1b[200~ ... \x1b[201~` so apps can distinguish it from typed input.
    pub bracketed_paste: bool,
    /// Mode 5522 sends a MIME list instead of pasted text.
    pub paste_events: bool,
    /// Mode `?1004` - when enabled, focus changes are reported to the
    /// foreground app as `\x1b[I` (focus in) and `\x1b[O` (focus out).
    pub focus_reporting: bool,
    /// Mode 2026 - Synchronized Output (BSU/ESU). `Some(t)` from the moment
    /// `CSI ? 2026 h` arrives until either `CSI ? 2026 l` clears it or the
    /// internal synchronized-update safety deadline passes; otherwise `None`.
    pub(crate) synchronized_update_since: Option<Instant>,
    /// Mode 2027 - use negotiated Unicode grapheme handling for UTF-8 text.
    pub(crate) grapheme_mode: bool,
    /// Mode 2031 - report configured palette changes to the foreground app.
    pub(crate) color_scheme_reporting: bool,
    /// Mode 2033 - report terminal view visibility changes.
    pub(crate) visibility_reporting: bool,
    /// Mode 2048. While enabled, stores the last text area reported or queued.
    pub(crate) in_band_resize: Option<crate::report::TextAreaSize>,
    /// IRM (ANSI mode 4) - Insert/Replace mode. When `true`, printing a
    /// character shifts existing text right before writing. Default is
    /// replace (overwrite) mode.
    pub insert_mode: bool,
    /// LNM (ANSI mode 20) - Line Feed/New Line mode. When `true`, LF, VT,
    /// and FF perform an implicit CR before the line feed. Default is off.
    pub newline_mode: bool,
    /// DECARM (`?8`) - whether to forward repeated key presses. Default is
    /// `true`.
    pub decarm: bool,
    /// DECLRMM (`?69`) - when `true`, left/right margins (set by DECSLRM)
    /// are active and constrain cursor movement, scrolling, and
    /// insertion/deletion. Default is `false`.
    pub declrmm: bool,
    /// DECNCSM (`?95`) - when `true`, DECCOLM switching does not clear
    /// the screen. Default is `false`.
    pub decncsm: bool,
    /// DECSCNM (`?5`) - when `true`, the entire screen renders in reverse
    /// video: the default bg becomes fg and vice versa. Per-cell SGR 7
    /// (REVERSE) XORs with this, so reversed cells appear normal.
    pub screen_reverse: bool,
    /// Mode 40 - when `true`, DECCOLM (mode 3) is honoured. Default is
    /// `false`, matching xterm. Without this gate a malicious escape
    /// sequence stream can repeatedly toggle 80/132 columns, triggering
    /// expensive grid resizes.
    pub allow_deccolm: bool,
    /// DECNRCM (`?42`) - when `true`, national replacement character-set
    /// designations replace their ASCII positions and the terminal behaves
    /// as a 7-bit national terminal.
    pub decnrcm: bool,
    /// Saved column count from before DECCOLM switched to 132 columns.
    /// `None` when in normal (80-column) mode.
    pub deccolm_saved_cols: Option<u32>,
    /// Current DEC operating level selected by DECSCL.
    pub conformance_level: ConformanceLevel,
    /// How terminal-generated C1 controls are transmitted to the host.
    pub c1_mode: C1Mode,
    pub s8c1t: config41::S8C1T,
    /// VT52 compatibility mode. Enter with `CSI ? 2 l` (reset DECANM).
    /// CSI sequences are ignored in VT52 mode. Leave with `ESC <` or RIS.
    pub vt52_mode: bool,
}

impl TerminalModes {
    /// Timestamp when `DECSET 2026` synchronized output began, if active.
    pub fn synchronized_update_since(&self) -> Option<Instant> {
        self.synchronized_update_since
    }

    /// Only tracking modes that encode modifiers can report Shift to the
    /// application.
    pub fn reports_shift_mouse(&self) -> bool {
        self.shift_escape
            && matches!(
                self.mouse_tracking,
                MouseTracking::Normal | MouseTracking::ButtonEvent | MouseTracking::AnyEvent
            )
    }

    pub(crate) fn select_c1(
        &mut self,
        requested: C1Mode,
    ) {
        self.c1_mode = match self.s8c1t {
            _ if !self.conformance_level.supports_c1_negotiation() => C1Mode::SevenBit,
            config41::S8C1T::Auto => requested,
            config41::S8C1T::Off => C1Mode::SevenBit,
            config41::S8C1T::On => C1Mode::EightBit,
        };
    }

    pub(crate) fn new() -> Self {
        Self {
            mouse_tracking: MouseTracking::Off,
            allow_shift_escape: true,
            shift_escape: false,
            locator: Default::default(),
            mouse_encoding: MouseEncoding::Default,
            alternate_scroll: true,
            pointer: cursor_icon::CursorIcon::Default,
            default_pointer: Default::default(),
            grabbed_pointer: Default::default(),
            pointer_stacks: Default::default(),
            keyboard_locked: false,
            local_echo: false,
            smooth_scroll: false,
            checksum_flags: 0,
            legacy_keys: LegacyKeys::DEFAULT,
            saved_alt_escape: None,
            bracketed_paste: false,
            paste_events: false,
            focus_reporting: false,
            synchronized_update_since: None,
            grapheme_mode: false,
            color_scheme_reporting: false,
            visibility_reporting: false,
            in_band_resize: None,
            insert_mode: false,
            newline_mode: false,
            decarm: true,
            declrmm: false,
            decncsm: false,
            screen_reverse: false,
            allow_deccolm: false,
            decnrcm: false,
            deccolm_saved_cols: None,
            conformance_level: ConformanceLevel::Level4,
            c1_mode: C1Mode::SevenBit,
            s8c1t: config41::S8C1T::Auto,
            vt52_mode: false,
        }
    }
}

impl TerminalProtocolState {
    pub(crate) fn macro_feature_enabled(&self) -> bool {
        self.feature_permissions.macros.allow()
    }

    pub(crate) fn udk_feature_enabled(&self) -> bool {
        self.feature_permissions.udks.allow()
    }
}
