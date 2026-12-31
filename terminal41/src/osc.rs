#[cfg(test)]
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;

#[cfg(test)]
use clip41::Clipboard;
#[cfg(test)]
use clip41::ClipboardKind;
use config41::ClipboardPermissions;
#[cfg(test)]
use config41::PermissionPolicy;
use osc41::directory::DirectoryAction;
use osc41::hyperlink::HyperlinkAction;

use self::clipboard::ClipboardAction;
use self::color_query::ColorControlAction;
use self::iterm::ItermQuery;
use crate::PaneCore;
use crate::TerminalEffects;
use crate::activity::ProgramReport;
use crate::activity::ProgressReport;
use crate::activity::{
    self,
};
use crate::dynamic_color::DynamicColorTarget;
#[cfg(test)]
use crate::io::clipboard::ClipboardRequest;
use crate::metadata::is_metadata_character;
use crate::screen::ActiveDisplay;

mod clipboard;

mod color_query;
mod iterm;
pub(crate) mod kitty_clipboard;
mod kitty_color;
pub(crate) mod kitty_transfer;
pub(crate) mod notification;
pub(crate) mod pointer;
pub(crate) mod shell_integration;

use crate::metadata::TitleTarget;
mod title;

const OFF_LOCK_THRESHOLD: usize = 4096;

// -- OSC command numbers ------------------------------------------------------
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum OscCommand {
    SetIconAndTitle = 0,
    SetIcon = 1,
    SetTitle = 2,
    PaletteColor = 4,
    SetDirectory = 7,
    Hyperlink = 8,
    ConEmu = 9,
    FgColor = 10,
    BgColor = 11,
    CursorColor = 12,
    KittyColor = 21,
    Pointer = 22,
    KittyNotification = 99,
    Notify = 777,
    PushColors = 30001,
    PopColors = 30101,
    Clipboard = 52,
    ResetPalette = 104,
    ResetFg = 110,
    ResetBg = 111,
    ResetCursorColor = 112,
    ShellIntegration = 133,
    VscodeShellIntegration = 633,
    Iterm2 = 1337,
    KittyTransfer = 5113,
    KittyClipboard = 5522,
    ProgramStatus = 7501,
}

#[derive(Debug, PartialEq)]
enum ParsedOscAction<'a> {
    Unsupported,
    SetMark,
    CursorShape(config41::CursorShape),
    RuntimeColor(crate::dynamic_color::ColorMutation),
    SetTitle(TitleTarget, Option<&'a str>),
    SetDirectory(DirectoryAction),
    SetHyperlink(HyperlinkAction<'a>),
    ColorControl(ColorControlAction),
    KittyColor(kitty_color::ColorBatch<'a>),
    ColorStack(crate::dynamic_color::StackAction),
    Clipboard(ClipboardAction),
    SetUserVar {
        name: &'a str,
        value: Option<String>,
    },
    ItermQuery(ItermQuery),
    Progress(ProgressReport),
    Pointer(&'a str),
    Notify(String),
    KittyNotification(notification::NotificationPacket<'a>),
    Program(ProgramReport),
}

impl TryFrom<u16> for OscCommand {
    type Error = ();

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::SetIconAndTitle),
            1 => Ok(Self::SetIcon),
            2 => Ok(Self::SetTitle),
            4 => Ok(Self::PaletteColor),
            7 => Ok(Self::SetDirectory),
            8 => Ok(Self::Hyperlink),
            9 => Ok(Self::ConEmu),
            10 => Ok(Self::FgColor),
            11 => Ok(Self::BgColor),
            12 => Ok(Self::CursorColor),
            21 => Ok(Self::KittyColor),
            22 => Ok(Self::Pointer),
            99 => Ok(Self::KittyNotification),
            777 => Ok(Self::Notify),
            30001 => Ok(Self::PushColors),
            30101 => Ok(Self::PopColors),
            52 => Ok(Self::Clipboard),
            104 => Ok(Self::ResetPalette),
            110 => Ok(Self::ResetFg),
            111 => Ok(Self::ResetBg),
            112 => Ok(Self::ResetCursorColor),
            133 => Ok(Self::ShellIntegration),
            633 => Ok(Self::VscodeShellIntegration),
            1337 => Ok(Self::Iterm2),
            5113 => Ok(Self::KittyTransfer),
            5522 => Ok(Self::KittyClipboard),
            7501 => Ok(Self::ProgramStatus),
            _ => Err(()),
        }
    }
}

pub(super) use osc41::split_osc;

pub(crate) fn bounded_metadata(
    text: &str,
    max_bytes: usize,
) -> String {
    let end = text.floor_char_boundary(max_bytes.min(text.len()));
    crate::single_line_display_text(&text[..end], None)
}

/// Dispatch an OSC payload to the appropriate handler. Unrecognised commands
/// are silently dropped - that's the standard behavior and avoids spurious
/// noise from apps probing for terminal features.
pub(super) fn handle_osc(
    payload: &[u8],
    terminator: vtepp::OscTerminator,
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
    pending: Option<&PendingOscGuard>,
) -> crate::dispatch::PendingApplication {
    let (prefix, rest) = split_osc(payload);
    let Some(command) = osc_number(prefix).and_then(|number| OscCommand::try_from(number).ok())
    else {
        return crate::dispatch::PendingApplication::None;
    };
    // These handlers bind incoming data to an active write before decoding.
    match command {
        OscCommand::KittyTransfer => {
            if pending.is_none_or(|guard| guard.accepts_transfer(&access.pane().protocol)) {
                return kitty_transfer::apply(
                    kitty_transfer::parse_transfer(rest),
                    access,
                    effects,
                );
            }
            return crate::dispatch::PendingApplication::None;
        }
        OscCommand::KittyClipboard => {
            if let Some(packet) = kitty_clipboard::parse_clipboard(rest)
                && pending
                    .is_none_or(|guard| guard.accepts_clipboard(&packet, &access.pane().protocol))
            {
                kitty_clipboard::apply(packet, access, effects);
            }
            return crate::dispatch::PendingApplication::None;
        }
        _ => {}
    }
    let permissions = &access.pane().protocol.feature_permissions.clipboard;
    let action = if payload.len() > OFF_LOCK_THRESHOLD {
        let permissions = permissions.clone();
        let action = access
            .without_lock(|| parse_osc_with_permissions(command, payload, rest, &permissions));
        if matches!(action, ParsedOscAction::Clipboard(_))
            && access.pane().protocol.feature_permissions.clipboard != permissions
        {
            return crate::dispatch::PendingApplication::None;
        }
        action
    } else {
        parse_osc_with_permissions(command, payload, rest, permissions)
    };
    apply_parsed_osc(action, terminator, access, effects);
    crate::dispatch::PendingApplication::None
}

#[cfg(test)]
fn parse_osc(payload: &[u8]) -> ParsedOscAction<'_> {
    let (prefix, rest) = split_osc(payload);
    osc_number(prefix)
        .and_then(|number| OscCommand::try_from(number).ok())
        .map_or(ParsedOscAction::Unsupported, |command| {
            parse_osc_with_permissions(command, payload, rest, &ClipboardPermissions::default())
        })
}

pub(super) use osc41::osc_number;

fn parse_osc_with_permissions<'a>(
    cmd: OscCommand,
    payload: &'a [u8],
    rest: &'a [u8],
    clipboard_permissions: &ClipboardPermissions,
) -> ParsedOscAction<'a> {
    match cmd {
        OscCommand::KittyColor => kitty_color::parse_color_batch(rest)
            .map_or(ParsedOscAction::Unsupported, ParsedOscAction::KittyColor),
        OscCommand::KittyNotification => notification::parse_notification(rest).map_or(
            ParsedOscAction::Unsupported,
            ParsedOscAction::KittyNotification,
        ),
        OscCommand::PushColors | OscCommand::PopColors => {
            use crate::dynamic_color::StackAction;
            if !rest.is_empty() {
                return ParsedOscAction::Unsupported;
            }
            ParsedOscAction::ColorStack(if cmd == OscCommand::PushColors {
                StackAction::Push(0)
            } else {
                StackAction::Pop(0)
            })
        }
        OscCommand::SetIconAndTitle | OscCommand::SetIcon | OscCommand::SetTitle => {
            TitleTarget::parse(cmd as u16)
                .zip(osc41::parse_title(rest))
                .map(|(target, title)| ParsedOscAction::SetTitle(target, title))
                .unwrap_or(ParsedOscAction::Unsupported)
        }
        OscCommand::SetDirectory => osc41::directory::parse_file_uri(rest)
            .map(ParsedOscAction::SetDirectory)
            .unwrap_or(ParsedOscAction::Unsupported),
        OscCommand::Hyperlink => ParsedOscAction::SetHyperlink(osc41::hyperlink::parse(rest)),
        OscCommand::PaletteColor => color_query::parse_palette(rest)
            .map(ParsedOscAction::ColorControl)
            .unwrap_or(ParsedOscAction::Unsupported),
        OscCommand::FgColor => parse_dynamic_color(rest, DynamicColorTarget::Foreground),
        OscCommand::BgColor => parse_dynamic_color(rest, DynamicColorTarget::Background),
        OscCommand::CursorColor => parse_dynamic_color(rest, DynamicColorTarget::Cursor),
        OscCommand::Clipboard => clipboard::parse(rest, clipboard_permissions)
            .map(ParsedOscAction::Clipboard)
            .unwrap_or(ParsedOscAction::Unsupported),
        OscCommand::ResetPalette => color_query::parse_palette_reset(rest)
            .map(ParsedOscAction::ColorControl)
            .unwrap_or(ParsedOscAction::Unsupported),
        OscCommand::ResetFg => parse_dynamic_color_reset(rest, DynamicColorTarget::Foreground),
        OscCommand::ResetBg => parse_dynamic_color_reset(rest, DynamicColorTarget::Background),
        OscCommand::ResetCursorColor => parse_dynamic_color_reset(rest, DynamicColorTarget::Cursor),
        OscCommand::ShellIntegration
        | OscCommand::VscodeShellIntegration
        | OscCommand::KittyTransfer
        | OscCommand::KittyClipboard => ParsedOscAction::Unsupported,
        OscCommand::Iterm2 => {
            iterm::prepare(osc41::iterm::parse_command(rest), clipboard_permissions)
        }
        OscCommand::Pointer => std::str::from_utf8(rest)
            .ok()
            .map(ParsedOscAction::Pointer)
            .unwrap_or(ParsedOscAction::Unsupported),
        OscCommand::Notify => {
            let Some((title, message)) = std::str::from_utf8(rest)
                .ok()
                .and_then(|s| s.strip_prefix("notify;"))
                .and_then(|s| s.split_once(';'))
            else {
                return ParsedOscAction::Unsupported;
            };
            let title = bounded_metadata(title, 128);
            let message = bounded_metadata(message, 512);
            ParsedOscAction::Notify(if title.is_empty() {
                message
            } else if message.is_empty() {
                title
            } else {
                format!("{title}: {message}")
            })
        }
        // Numeric subcommands belong to ConEmu, including progress (9;4).
        OscCommand::ConEmu if !matches!(rest, [b'4'] | [b'0'..=b'9', b';', ..]) => {
            std::str::from_utf8(rest)
                .map(|s| ParsedOscAction::Notify(bounded_metadata(s, 512)))
                .unwrap_or(ParsedOscAction::Unsupported)
        }
        OscCommand::ConEmu => activity::parse_progress(rest)
            .map(ParsedOscAction::Progress)
            .unwrap_or(ParsedOscAction::Unsupported),
        OscCommand::ProgramStatus => activity::parse_program(payload, rest)
            .map(ParsedOscAction::Program)
            .unwrap_or(ParsedOscAction::Unsupported),
    }
}

fn parse_dynamic_color<'a>(
    rest: &'a [u8],
    target: DynamicColorTarget,
) -> ParsedOscAction<'a> {
    color_query::parse_dynamic(rest, target)
        .map(ParsedOscAction::ColorControl)
        .unwrap_or(ParsedOscAction::Unsupported)
}

fn parse_dynamic_color_reset(
    rest: &[u8],
    target: DynamicColorTarget,
) -> ParsedOscAction<'_> {
    color_query::parse_dynamic_reset(rest, target)
        .map(ParsedOscAction::ColorControl)
        .unwrap_or(ParsedOscAction::Unsupported)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProtocolInstance(u64);

impl Default for ProtocolInstance {
    fn default() -> Self {
        static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(0);
        Self(NEXT_INSTANCE.fetch_add(1, Relaxed))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProtocolRevision {
    instance: ProtocolInstance,
    revision: u64,
}

#[derive(Debug, Default)]
struct ProtocolCounter {
    instance: ProtocolInstance,
    revision: u64,
}

impl ProtocolCounter {
    fn instance(&self) -> ProtocolInstance {
        self.instance
    }

    fn current(&self) -> ProtocolRevision {
        ProtocolRevision {
            instance: self.instance,
            revision: self.revision,
        }
    }

    fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}

/// Single-processor state for an OSC string spanning multiple reads.
pub(super) enum PendingOsc {
    /// Active split OSC guarded against host-side protocol/metadata changes.
    Active(PendingOscGuard),
    /// Timed-out or overflowed OSC whose Kitty cancellation already ran, so
    /// the trailing `CancelOsc` emitted at the terminator does not cancel
    /// subsequent transfers.
    Cancelled,
}

/// Guard captured when an OSC string starts spanning multiple reads.
/// Prevents a split packet from mutating or reading host-replaced protocol or
/// metadata state or crossing clipboard write policy changes.
pub(super) struct PendingOscGuard {
    transfer_reset: ProtocolRevision,
    clipboard: ProtocolRevision,
    pub(super) shell: Option<Box<shell_integration::VscodeMetadataRevision>>,
}

impl PendingOscGuard {
    pub(super) fn capture(
        terminal: &PaneCore,
        payload: &[u8],
    ) -> Self {
        let needs_shell_guard = [b"633;E;".as_slice(), b"633;P;Cwd="]
            .iter()
            .any(|prefix| prefix.starts_with(payload) || payload.starts_with(prefix));
        Self {
            transfer_reset: terminal.protocol.kitty_transfers.reset_token(),
            clipboard: terminal.protocol.kitty_clipboard.revision(),
            shell: needs_shell_guard
                .then(|| Box::new(shell_integration::VscodeMetadataRevision::capture(terminal))),
        }
    }

    fn accepts_transfer(
        &self,
        protocol: &crate::TerminalProtocolState,
    ) -> bool {
        self.transfer_reset == protocol.kitty_transfers.reset_token()
    }

    fn accepts_clipboard(
        &self,
        packet: &kitty_clipboard::Packet<'_>,
        protocol: &crate::TerminalProtocolState,
    ) -> bool {
        let current = protocol.kitty_clipboard.revision();
        if packet.is_write() {
            self.clipboard == current
        } else {
            self.clipboard.instance == current.instance
        }
    }

    pub(super) fn refresh_deadline(
        &self,
        payload: &[u8],
        payload_complete: bool,
        protocol: &mut crate::TerminalProtocolState,
        deadline: utils41::Instant,
    ) {
        let (command, rest) = split_osc(payload);
        match osc_number(command) {
            Some(5113) if self.transfer_reset == protocol.kitty_transfers.reset_token() => {
                protocol
                    .kitty_transfers
                    .refresh_partial_chunk(rest, payload_complete, deadline);
            }
            Some(5522) if self.clipboard == protocol.kitty_clipboard.revision() => {
                protocol
                    .kitty_clipboard
                    .refresh_partial_write(rest, payload_complete, deadline);
            }
            _ => {}
        }
    }
}

pub(super) fn cancel_discarded_payload(
    payload: &[u8],
    payload_complete: bool,
    protocol: &mut crate::TerminalProtocolState,
    guard: Option<&PendingOscGuard>,
) {
    let (command, rest) = split_discarded_osc(payload);
    cancel_kitty_protocols(protocol, command, rest, payload_complete, guard);
}

pub(super) fn cancel_unfinished_data_payload(
    payload: &[u8],
    payload_complete: bool,
    protocol: &mut crate::TerminalProtocolState,
    guard: Option<&PendingOscGuard>,
) {
    let (command, rest) = split_discarded_osc(payload);
    match command {
        Some(5113)
            if guard.is_none_or(|guard| {
                guard.transfer_reset == protocol.kitty_transfers.reset_token()
            }) =>
        {
            protocol
                .kitty_transfers
                .cancel_unfinished_chunk(rest, payload_complete);
        }
        Some(5522)
            if guard.is_none_or(|guard| guard.clipboard == protocol.kitty_clipboard.revision()) =>
        {
            protocol
                .kitty_clipboard
                .cancel_unfinished_write(rest, payload_complete);
        }
        _ => {}
    }
}

fn split_discarded_osc(prefix: &[u8]) -> (Option<u16>, &[u8]) {
    let (command, rest) = split_osc(prefix);
    let command = prefix
        .contains(&b';')
        .then(|| osc_number(command))
        .flatten();
    (command, rest)
}

fn cancel_kitty_protocols(
    protocol: &mut crate::TerminalProtocolState,
    command: Option<u16>,
    rest: &[u8],
    payload_complete: bool,
    guard: Option<&PendingOscGuard>,
) {
    if guard.is_none_or(|guard| guard.transfer_reset == protocol.kitty_transfers.reset_token()) {
        match command {
            None => protocol.kitty_transfers.cancel_packet(b"", false),
            Some(5113) => protocol
                .kitty_transfers
                .cancel_packet(rest, payload_complete),
            _ => {}
        }
    }
    if guard.is_none_or(|guard| guard.clipboard == protocol.kitty_clipboard.revision())
        && matches!(command, None | Some(5522))
    {
        protocol.kitty_clipboard.cancel();
    }
}

pub(super) fn cancel(
    terminal: &mut PaneCore,
    prefix: &[u8],
    interrupted: bool,
    payload_complete: bool,
    pending: Option<&PendingOsc>,
) {
    let (discarded, rest) = split_discarded_osc(prefix);
    // An unknown prefix could have dropped a file part. Never offer a
    // partial download, but preserve transfers unrelated to a known command.
    if discarded.is_none()
        || (discarded == Some(1337)
            && image41::iterm::is_file_command_prefix(
                rest,
                image41::iterm::FileCommandPrefix::Multipart,
            ))
    {
        terminal.images.cancel_iterm_upload();
    }
    match pending {
        Some(PendingOsc::Cancelled) => {}
        Some(PendingOsc::Active(guard)) => {
            cancel_kitty_protocols(
                &mut terminal.protocol,
                discarded,
                rest,
                payload_complete,
                Some(guard),
            );
        }
        None => {
            cancel_kitty_protocols(
                &mut terminal.protocol,
                discarded,
                rest,
                payload_complete,
                None,
            );
        }
    }
    if matches!(discarded, None | Some(99)) {
        terminal.protocol.notifications.clear();
    }
    // A discarded link may have been a closing marker. An explicit abort
    // leaves the last successfully selected link in effect.
    if discarded == Some(8) && !interrupted {
        apply_hyperlink(terminal, HyperlinkAction::Clear);
    }
}

fn apply_directory(
    metadata: &mut crate::TerminalMetadata,
    action: DirectoryAction,
) {
    let (path, local_uri) = match action {
        DirectoryAction::Clear => (None, false),
        DirectoryAction::Set { path, local_uri } => (Some(path), local_uri),
    };
    match path.as_deref() {
        None => metadata.current_directory = None,
        Some(path) => {
            if metadata
                .current_directory
                .as_deref()
                .is_none_or(|existing| existing.as_os_str() != path.as_os_str())
            {
                metadata.current_directory = Some(std::sync::Arc::from(path));
            }
        }
    }
    metadata.current_directory_is_local_uri = local_uri;
    metadata.directory_revision += 1;
}

fn apply_hyperlink(
    terminal: &mut PaneCore,
    action: HyperlinkAction<'_>,
) {
    let screen = &mut terminal.active;
    let current = match screen.active_display {
        ActiveDisplay::Main => &mut screen.current_hyperlink,
        ActiveDisplay::Status => {
            let Some(status) = screen.status_line.as_mut() else {
                return;
            };
            &mut status.current_hyperlink
        }
    };
    *current = match action {
        HyperlinkAction::Clear => None,
        HyperlinkAction::Open { id, uri } => terminal.hyperlinks.intern(id, uri),
    };
}

fn apply_parsed_osc(
    action: ParsedOscAction<'_>,
    terminator: vtepp::OscTerminator,
    access: &mut crate::processing::TerminalAccess<'_, '_>,
    effects: &mut TerminalEffects,
) {
    use ParsedOscAction::*;

    let terminal = access.pane();
    let metadata = &mut terminal.metadata;
    let permissions = &terminal.protocol.feature_permissions;
    let c1_mode = terminal.modes.c1_mode;
    match action {
        Unsupported => {}
        CursorShape(shape) => terminal.cursor_style.shape = shape,
        RuntimeColor(mutation) => {
            let state = crate::control::ControlState::new(terminal, &mut []);
            crate::dynamic_color::apply_mutations(
                state.colors,
                [state.screens.active, state.screens.stash],
                [mutation],
            );
        }
        KittyNotification(data) => {
            if permissions.notifications {
                notification::apply(
                    data,
                    &mut terminal.protocol.notifications,
                    terminal.protocol.notification_support,
                    c1_mode,
                    effects,
                );
            }
        }
        SetMark => {
            if !terminal.active.is_alternate
                && !crate::screen::status_line_selected(&terminal.active)
            {
                let screen = &mut terminal.active;
                crate::screen::ensure_cursor_row_exists(screen, &terminal.viewport);
                let index = crate::screen::active_row_index(screen, &terminal.viewport);
                screen.grid.rows[index].marks.bookmark = true;
            }
        }
        KittyColor(data) => {
            let state = crate::control::ControlState::new(terminal, &mut []);
            kitty_color::apply(
                data,
                state.colors,
                [state.screens.active, state.screens.stash],
                c1_mode,
                terminator,
                &mut effects.host_bytes,
            );
        }
        ColorStack(action) => crate::dynamic_color::apply_stack(
            action,
            crate::control::ControlState::new(terminal, &mut []),
            effects,
        ),
        SetTitle(target, title) => title::apply(target, title, metadata),
        SetDirectory(action) => apply_directory(metadata, action),
        SetHyperlink(action) => apply_hyperlink(terminal, action),
        ColorControl(action) => {
            let state = crate::control::ControlState::new(terminal, &mut []);
            color_query::apply(
                action,
                &mut effects.host_bytes,
                c1_mode,
                terminator,
                state.colors,
                [state.screens.active, state.screens.stash],
            );
        }
        Clipboard(action) => clipboard::apply(
            action,
            &terminal.clipboard,
            &mut terminal.pending_clipboard_read,
            c1_mode,
            effects,
            &permissions.clipboard,
        ),
        SetUserVar { name, value } => iterm::apply_user_var(&mut metadata.user_vars, name, value),
        ItermQuery(query) => iterm::reply(
            query,
            &mut effects.host_bytes,
            c1_mode,
            permissions,
            terminal.metrics.cell_width,
            terminal.metrics.cell_height,
        ),
        Progress(report) => terminal.activity.apply_progress(report),
        Pointer(request) => pointer::apply(
            request,
            &mut terminal.modes,
            terminal.active.is_alternate,
            &mut effects.host_bytes,
        ),
        Notify(message) => {
            if permissions.notifications && !message.trim().is_empty() {
                effects.notification = Some(message);
            }
        }
        Program(ProgramReport::Query) => {
            crate::conformance::write_osc(
                &mut effects.host_bytes,
                c1_mode,
                format_args!(
                    "7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth"
                ),
            );
        }
        Program(report) => terminal.activity.apply_program(report),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::C1Mode;
    use crate::test_support::TestTerm;

    #[test]
    fn osc_progress_states_are_local_to_the_reporting_terminal() {
        use crate::ActivityState::*;

        let mut terminal = TestTerm::new_80x24();
        let mut other = TestTerm::new_80x24();
        for (sequence, expected) in [
            (&b"\x1b]9;4;1;42\x07"[..], Some((Working, Some(42)))),
            (b"\x1b]9;notification\x07", Some((Working, Some(42)))),
            (b"\x1b]9;4;1;150\x07", Some((Working, Some(42)))),
            (b"\x1b]9;4;3\x1b\\", Some((Working, None))),
            (b"\x1b]9;4;4\x07", Some((Paused, Some(42)))),
            (b"\x1b]9;4;2;65\x07", Some((Error, Some(65)))),
            (b"\x1b]9;4;0\x07", None),
        ] {
            terminal.process(sequence);
            let activity = crate::snapshot::snapshot_terminal(&mut terminal).activity;
            assert_eq!(activity.map(|a| (a.state, a.progress)), expected);
            assert_eq!(
                crate::snapshot::snapshot_terminal(&mut other).activity,
                None
            );
        }
    }

    #[test]
    fn osc_program_records_inherit_app_replace_fields_and_clear_subtrees() {
        use crate::ActivityState::*;

        let mut terminal = TestTerm::new_80x24();
        terminal.process(b"\x1b]7501;?\x07");
        assert_eq!(terminal.take_pending_output(), b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\");

        terminal.process(b"\x1b]9;4;1;15\x07");
        terminal.process(b"\x1b]7501;state=working:id=build:app=cargo:progress=25\x07");
        terminal.process(b"\x1b]7501;state=working:state=blocked:id=build/test:kind=question:progress=50:title=VGVzdA:msg=UmV0cnk/\x1b\\");
        let activity = crate::snapshot::snapshot_terminal(&mut terminal)
            .activity
            .unwrap();
        assert_eq!(activity.state, Blocked);
        assert_eq!(activity.progress, Some(50));
        assert_eq!(
            activity.detail.as_deref(),
            Some("cargo: Test: Answer required: Retry?")
        );

        terminal.process(b"\x1b]7501;state=blocked:id=build/test:unknown=x:msg=AA==\x07");
        assert_eq!(
            crate::snapshot::snapshot_terminal(&mut terminal).activity,
            Some(activity)
        );
        terminal.process(b"\x1b]9;4;0\x07");
        terminal.process(b"\x1b]7501;state=done:id=build/test\x07");
        terminal.process(b"\x1b]7501;state=idle:id=build:app=cargo\x07");
        let activity = crate::snapshot::snapshot_terminal(&mut terminal)
            .activity
            .unwrap();
        assert_eq!(activity.state, Done);
        assert_eq!(activity.progress, None);
        assert_eq!(activity.detail.as_deref(), Some("cargo"));

        terminal.process(b"\x1b]7501;state=clear:id=build\x07");
        assert_eq!(
            crate::snapshot::snapshot_terminal(&mut terminal).activity,
            None
        );
    }

    #[test]
    fn recent_program_results_are_visible_over_older_progress() {
        use crate::ActivityState::*;

        let mut terminal = TestTerm::new_80x24();
        for (sequence, expected) in [
            (&b"\x1b]9;4;1;33\x1b\\"[..], (Working, Some(33))),
            (b"\x1b]7501;state=error:id=older\x07", (Error, None)),
            (b"\x1b]9;4;1;50\x1b\\", (Working, Some(50))),
            (
                b"\x1b]7501;state=working:id=build:progress=80\x07",
                (Working, Some(80)),
            ),
            (b"\x1b]7501;state=done:id=build\x07", (Done, None)),
        ] {
            terminal.process(sequence);
            let activity = crate::snapshot::snapshot_terminal(&mut terminal)
                .activity
                .unwrap();
            assert_eq!((activity.state, activity.progress), expected);
        }
    }

    #[test]
    fn prompt_clears_unfinished_progress_and_its_saved_percentage() {
        for prompt in [b"\x1b]133;A\x07".as_slice(), b"\x1b]633;A\x07"] {
            let mut term = TestTerm::new_80x24();
            for update in [b"".as_slice(), b"\x1b]9;4;4\x07", b"\x1b]9;4;3\x07"] {
                term.process(b"\x1b]9;4;1;42\x1b\\");
                term.process(update);
                term.process(prompt);
                assert_eq!(crate::snapshot::snapshot_terminal(&mut term).activity, None);
            }

            term.process(b"\x1b]9;4;2\x07");
            term.process(prompt);
            let result = crate::snapshot::snapshot_terminal(&mut term)
                .activity
                .unwrap();
            assert_eq!(result.state, crate::ActivityState::Error);
            assert_eq!(result.progress, None);
        }
    }

    #[test]
    fn only_fresh_hook_prompts_clear_activity_after_integration_starts() {
        let mut term = TestTerm::new_80x24();
        term.set_shell_prompt_token(Some("local"));
        let prompt = b"\x1b]133;A;term41=local;bash=1\x07$ \x1b]133;B;term41=local\x07";
        term.process(prompt);
        term.process(b"\x1b]7501;state=working:id=build:progress=25\x07");
        let activity = crate::snapshot::snapshot_terminal(&mut term)
            .activity
            .unwrap();
        for marker in [
            prompt.as_slice(),
            b"\x1b]133;A\x07",
            b"\x1b]633;A\x07",
            b"\x1b]133;A;term41=wrong;bash=2\x07",
        ] {
            term.process(marker);
            assert_eq!(
                crate::snapshot::snapshot_terminal(&mut term)
                    .activity
                    .as_ref(),
                Some(&activity)
            );
        }
        term.process(b"\x1b]133;A;term41=local;bash=2\x07");
        assert_eq!(crate::snapshot::snapshot_terminal(&mut term).activity, None);
    }

    #[test]
    fn alternate_screen_prompt_start_preserves_primary_program_activity() {
        for prompt in [b"\x1b]133;A\x07".as_slice(), b"\x1b]633;A\x07"] {
            let mut term = TestTerm::new_80x24();
            term.process(b"\x1b]7501;state=working:id=build:progress=25\x07");
            let activity = crate::snapshot::snapshot_terminal(&mut term).activity;
            assert_eq!(
                activity.as_ref().unwrap().state,
                crate::ActivityState::Working
            );

            term.process(b"\x1b[?1049h");
            term.process(prompt);
            term.process(b"\x1b[?1049l");
            assert_eq!(
                crate::snapshot::snapshot_terminal(&mut term).activity,
                activity
            );

            term.process(prompt);
            assert_eq!(crate::snapshot::snapshot_terminal(&mut term).activity, None);
        }
    }

    #[test]
    fn osc_program_activity_survives_screen_switch_and_soft_reset() {
        use crate::ActivityState::*;

        let mut terminal = TestTerm::new_80x24();
        terminal.process(b"\x1b]7501;state=done:id=build\x07");
        terminal.process(b"\x1b]7501;state=working:id=test\x07");
        for sequence in [&b"\x1b[?1049h"[..], b"\x1b[!p", b"\x1b[?1049l"] {
            terminal.process(sequence);
            let activity = crate::snapshot::snapshot_terminal(&mut terminal)
                .activity
                .unwrap();
            assert_eq!(activity.state, Working);
        }
        terminal.process(b"\x1b]133;A\x07");
        let activity = crate::snapshot::snapshot_terminal(&mut terminal)
            .activity
            .unwrap();
        assert_eq!(activity.state, Done);
        // Cargo uses ST, includes a trailing semicolon on clear, and may
        // run in a tab where a previous program left a completed record.
        terminal.process(b"\x1b]7501;state=blocked:id=auth\x07\x1b]633;A\x07\x1b]9;4;1;33\x1b\\");
        let activity = crate::snapshot::snapshot_terminal(&mut terminal)
            .activity
            .unwrap();
        assert_eq!((activity.state, activity.progress), (Working, Some(33)));
        terminal.process(b"\x1b]9;4;0;\x1b\\");
        let activity = crate::snapshot::snapshot_terminal(&mut terminal)
            .activity
            .unwrap();
        assert_eq!(activity.state, Done);
        terminal.process(b"\x1b]9;4;1;10\x07\x1bc");
        assert_eq!(
            crate::snapshot::snapshot_terminal(&mut terminal).activity,
            None
        );
    }

    const ALLOW_CLIPBOARD: ClipboardPermissions = ClipboardPermissions {
        read: PermissionPolicy::Allow,
        write: PermissionPolicy::Allow,
    };

    fn osc_terminal(
        cols: u32,
        rows: u32,
        clipboard_permissions: ClipboardPermissions,
    ) -> TestTerm {
        let mut term = TestTerm::new(cols, rows, 100, 16, 8);
        term.pane.clipboard = Clipboard::in_memory();
        term.pane.protocol.feature_permissions.clipboard = clipboard_permissions;
        term
    }

    fn osc_terminal_with_clipboard() -> TestTerm {
        osc_terminal(4, 2, ALLOW_CLIPBOARD)
    }

    #[test]
    fn echoed_kitty_clipboard_replies_do_not_start_writes_or_trigger_more_replies() {
        let mut term = osc_terminal_with_clipboard();
        term.process(b"\x1b]5522;type=write:status=DONE\x07\x1b]5522;type=read:status=OK\x07\x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbg==\x07\x1b]5522;type=read:status=DONE\x07");
        assert!(term.effects.is_empty());
        assert!(term.pane.protocol.kitty_clipboard.deadline().is_none());
    }

    #[test]
    fn kitty_clipboard_round_trip_preserves_ids_chunk_boundaries_and_selection() {
        let stream = concat!(
            "\x1b]5522;type=write:loc=primary:id=w\x1b\\",
            "\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;aGV\x1b\\",
            "\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;sbG8=\x1b\\",
            "\x1b]5522;type=wdata\x1b\\",
            "\x1b]5522;type=read:id=r!:loc=primary;dGV4dC9wbGFpbg==\x1b\\",
            "\x1b[5n"
        )
        .as_bytes();
        for size in [1, stream.len()] {
            let mut term = osc_terminal_with_clipboard();
            for part in stream.chunks(size) {
                term.process(part);
            }
            assert_eq!(
                term.pane.clipboard.get(ClipboardKind::Primary).as_deref(),
                Some("hello")
            );
            assert_eq!(
                term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
                Some("")
            );
            assert_eq!(
                term.take_pending_output(),
                concat!(
                    "\x1b]5522;type=write:status=DONE:id=w\x1b\\",
                    "\x1b]5522;type=read:status=OK:loc=primary:id=r\x1b\\",
                    "\x1b]5522;type=read:status=DATA:id=r:mime=dGV4dC9wbGFpbg==;aGVsbG8=\x1b\\",
                    "\x1b]5522;type=read:status=DONE:id=r\x1b\\",
                    "\x1b[0n"
                )
                .as_bytes()
            );
        }
    }

    #[test]
    fn kitty_clipboard_lists_and_returns_binary_formats_in_request_order() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        let mut term = osc_terminal_with_clipboard();
        let types = STANDARD.encode("image/png text/html image/x-png image/png");
        let stream = format!(
            concat!(
                "\x1b]5522;type=write\x07",
                "\x1b]5522;type=walias:mime=aW1hZ2UvcG5n;{}\x07",
                "\x1b]5522;type=wdata:mime=dGV4dC9odG1s;PGI+\x07",
                "\x1b]5522;type=wdata:mime=aW1hZ2UvcG5n;AP8A\x07",
                "\x1b]5522;type=wdata\x07",
                "\x1b]5522;type=read;Lg==\x07",
                "\x1b]5522;type=read;{}\x07",
                "\x1b[5n"
            ),
            STANDARD.encode("image/x-png"),
            types
        );
        for bytes in stream.as_bytes().chunks(3) {
            term.process(bytes);
        }
        assert_eq!(
            term.take_pending_output(),
            format!(
                concat!(
                    "\x1b]5522;type=write:status=DONE\x1b\\",
                    "\x1b]5522;type=read:status=OK\x1b\\",
                    "\x1b]5522;type=read:status=DATA:mime=Lg==;{}\x1b\\",
                    "\x1b]5522;type=read:status=DONE\x1b\\",
                    "\x1b]5522;type=read:status=OK\x1b\\",
                    "\x1b]5522;type=read:status=DATA:mime=aW1hZ2UvcG5n;AP8A\x1b\\",
                    "\x1b]5522;type=read:status=DATA:mime=dGV4dC9odG1s;PGI+\x1b\\",
                    "\x1b]5522;type=read:status=DATA:mime={};AP8A\x1b\\",
                    "\x1b]5522;type=read:status=DONE\x1b\\\x1b[0n"
                ),
                STANDARD.encode("text/html image/png image/x-png"),
                STANDARD.encode("image/x-png")
            )
            .as_bytes()
        );
        term.pane.clipboard.set(ClipboardKind::Clipboard, "new");
        term.process(b"\x1b]5522;type=read;aW1hZ2UvcG5n\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5522;type=read:status=OK\x1b\\\x1b]5522;type=read:status=DONE\x1b\\"
        );
    }

    #[test]
    fn kitty_clipboard_accepts_more_than_the_osc52_limit() {
        let mut term = osc_terminal_with_clipboard();
        term.process(b"\x1b]5522;type=write\x07");
        let packet = format!(
            "\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;{}\x07",
            "QUFB".repeat(1024)
        );
        for _ in 0..342 {
            term.process(packet.as_bytes());
        }
        term.process(b"\x1b]5522;type=wdata\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5522;type=write:status=DONE\x1b\\"
        );
        assert_eq!(
            term.pane
                .clipboard
                .get(ClipboardKind::Clipboard)
                .unwrap()
                .len(),
            342 * 3072
        );
        term.process(b"\x1b]5522;type=read;dGV4dC9wbGFpbg==\x07");
        assert!(term.take_pending_output().len() > 1024 * 1024);
    }

    #[test]
    fn interrupted_hyperlink_keeps_the_previous_target() {
        let mut term = osc_terminal_with_clipboard();
        term.process(b"\x1b]8;;https://example.com\x07\x1b]8;;https://other.example\x18A");
        assert_eq!(term.hyperlink_at(0, 0), Some("https://example.com"));
    }

    #[test]
    fn canceled_titles_do_not_abort_kitty_clipboard_writes() {
        for abort in [b"\x18".as_slice(), b"\x1a", b"\x1b[0m"] {
            let mut term = osc_terminal_with_clipboard();
            term.process(
                b"\x1b]5522;type=write\x07\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;QQ==\x07",
            );
            term.process(b"\x1b]2;incomplete");
            term.process(abort);
            term.process(b"\x1b]5522;type=wdata\x07");
            assert_eq!(
                term.take_pending_output(),
                b"\x1b]5522;type=write:status=DONE\x1b\\"
            );
            assert_eq!(
                term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
                Some("A")
            );
        }
    }

    #[test]
    fn kitty_clipboard_cancellation_and_invalid_data_preserve_previous_text() {
        let mut term = osc_terminal_with_clipboard();
        term.pane.clipboard.set(ClipboardKind::Clipboard, "old");
        for abort in [b"\x1bc".as_slice(), b"\x1b]5522;type=wdata\x18"] {
            term.process(
                b"\x1b]5522;type=write\x07\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;QQ==\x07",
            );
            term.process(abort);
            term.process(b"\x1b]5522;type=wdata\x07");
            assert!(term.take_pending_output().is_empty());
        }
        term.process(b"\x1b]5522;type=write\x07\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;Q Q==\x07\x1b]5522;type=wdata\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5522;type=write:status=EINVAL\x1b\\"
        );
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("old")
        );
    }

    #[test]
    fn kitty_clipboard_supports_mime_aliases_and_bounded_read_packets() {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        let mut term = osc_terminal_with_clipboard();
        term.process(b"\x1b]5522;type=write\x07\x1b]5522;type=walias:mime=dGV4dC94;dGV4dC9wbGFpbg==\x07\x1b]5522;type=wdata:mime=dGV4dC94;QQ==\x07\x1b]5522;type=wdata\x07");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("A")
        );
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5522;type=write:status=DONE\x1b\\"
        );
        let text = "a".repeat(4097);
        term.pane.clipboard.set(ClipboardKind::Clipboard, &text);
        let types = STANDARD.encode("image/png text/plain");
        term.process(format!("\x1b]5522;type=read;{types}\x07").as_bytes());
        let first = STANDARD.encode(&text.as_bytes()[..4096]);
        assert_eq!(
            term.take_pending_output(),
            format!(
                "\x1b]5522;type=read:status=OK\x1b\\\x1b]5522;type=read:status=DATA:\
                 mime=dGV4dC9wbGFpbg==;{first}\x1b\\\x1b]5522;type=read:status=DATA:\
                 mime=dGV4dC9wbGFpbg==;YQ==\x1b\\\x1b]5522;type=read:status=DONE\x1b\\"
            )
            .as_bytes()
        );
    }

    #[cfg(feature = "native-session")]
    #[test]
    fn kitty_write_waits_for_approval_and_replaces_an_unapproved_request() {
        let mut term = osc_terminal(4, 2, ClipboardPermissions::default());
        for (id, text) in [("old", "QQ=="), ("new", "Qg==")] {
            term.process(
                format!(
                    "\x1b]5522;type=write:id={id}\x07\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;\
                     {text}\x07\x1b]5522;type=wdata\x07\x1b[5n"
                )
                .as_bytes(),
            );
        }
        assert!(term.take_pending_output().is_empty());
        let new = term.effects.clipboard_requests.pop().unwrap();
        let old = term.effects.clipboard_requests.pop().unwrap();
        assert!(old.approve(None, |_| {}).is_err());
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
        new.approve(None, |_| {}).unwrap();
        term.process(b"");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b[0n\x1b]5522;type=write:status=DONE:id=new\x1b\\\x1b[0n"
        );
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("B")
        );
    }

    #[test]
    fn kitty_clipboard_denials_preserve_reply_order() {
        let mut term = osc_terminal(4, 2, ClipboardPermissions::default());
        term.process(b"\x1b]5522;type=read;dGV4dC9wbGFpbg==\x07\x1b[5n");
        assert!(term.take_pending_output().is_empty());
        assert_eq!(term.effects.clipboard_requests.len(), 1);
        term.effects.clipboard_requests.clear();
        term.process(b"");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5522;type=read:status=EPERM\x1b\\\x1b[0n"
        );
        term.pane.protocol.feature_permissions.clipboard.write = PermissionPolicy::Deny;
        term.process(b"\x1b]5522;type=write\x07\x1b]5522;type=wdata\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]5522;type=write:status=EPERM\x1b\\"
        );
    }

    #[test]
    fn kitty_paste_events_replace_brackets_and_do_not_disclose_text() {
        let mut term = osc_terminal_with_clipboard();
        term.process(b"\x1b[?5522$p\x1b[?2004;5522h\x1b[?5522s\x1b[?5522l\x1b[?5522r\x1b[?5522$p");
        assert_eq!(term.take_pending_output(), b"\x1b[?5522;2$y\x1b[?5522;1$y");
        let event = crate::processing::apply_host_input(
            &mut term.inner,
            crate::processing::HostInput::PasteText {
                text: "private",
                mode: crate::processing::PasteMode::Clipboard(ClipboardKind::Clipboard),
            },
        );
        assert_eq!(
            event.host_bytes,
            concat!(
                "\x1b]5522;type=read:status=OK\x1b\\",
                "\x1b]5522;type=read:status=DATA:mime=Lg==;dGV4dC9wbGFpbg==\x1b\\",
                "\x1b]5522;type=read:status=DONE\x1b\\"
            )
            .as_bytes()
        );
    }

    #[test]
    fn kitty_events_do_not_replace_rerun_text_or_a_paste_with_reads_denied() {
        use crate::processing::HostInput;
        use crate::processing::PasteMode;
        use crate::processing::apply_host_input;
        let mut term = osc_terminal_with_clipboard();
        term.process(b"\x1b[?5522h");
        let rerun = HostInput::PasteText {
            text: "ls",
            mode: PasteMode::Terminal,
        };
        assert_eq!(apply_host_input(&mut term.inner, rerun).host_bytes, b"ls");
        term.pane.protocol.feature_permissions.clipboard.read = PermissionPolicy::Deny;
        let paste = HostInput::PasteText {
            text: "hello",
            mode: PasteMode::Clipboard(ClipboardKind::Clipboard),
        };
        assert_eq!(
            apply_host_input(&mut term.inner, paste).host_bytes,
            b"hello"
        );
    }

    #[test]
    fn pointer_effects_follow_changes_and_return_to_the_shell() {
        let mut t = TestTerm::new_80x24();
        t.process(b"\x1b]22;wait\x07");
        assert!(std::mem::take(&mut t.effects.pointer_changed));
        t.process(b"\x1b]22;wait\x07");
        assert!(!t.effects.pointer_changed);
        t.process(b"\x1b]133;A\x07");
        assert!(std::mem::take(&mut t.effects.pointer_changed));
        assert_eq!(t.pane.modes.pointer, cursor_icon::CursorIcon::Default);
        t.process(b"\x1b]22;pointer\x07\x1bc");
        assert!(!t.effects.pointer_changed);
    }

    #[test]
    fn iterm_copy_uses_the_clipboard_limit_above_the_metadata_limit() {
        let expected = "abc".repeat(40_000);
        let encoded = "YWJj".repeat(40_000);
        for command in ["1337", "01337", "+01337"] {
            let mut term = osc_terminal_with_clipboard();
            term.process(format!("\x1b]{command};Copy=:{encoded}\x07").as_bytes());
            assert_eq!(
                term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
                Some(expected.as_str()),
                "OSC {command}"
            );
        }
    }

    #[test]
    fn osc_host_requests_obey_permissions_and_keep_progress_separate() {
        let mut term = osc_terminal_with_clipboard();
        term.process(b"\x1b]1337;Copy=:aGk=\x07\x1b]1337;Copy=:?\x07");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("hi")
        );
        assert!(term.effects.host_bytes.is_empty());
        term.process(b"\x1b]9;hello\x07");
        assert!(term.effects.notification.is_none());
        term.pane.protocol.feature_permissions.notifications = true;
        term.process(b"\x1b]9;hello\x07\x1b]9;4;1;50\x07");
        assert_eq!(term.effects.notification.as_deref(), Some("hello"));
        term.process(b"\x1b]777;notify;Build;Done\x07\x1b]22;pointer\x07");
        assert_eq!(term.effects.notification.as_deref(), Some("Build: Done"));
        assert_eq!(term.pane.modes.pointer, cursor_icon::CursorIcon::Pointer);
        term.process(b"\x1b]22;\x07");
        assert_eq!(term.pane.modes.pointer, cursor_icon::CursorIcon::Default);
    }

    fn dispatch_osc(
        term: &mut TestTerm,
        payload: &[u8],
    ) {
        let mut sequence = b"\x1b]".to_vec();
        sequence.extend_from_slice(payload);
        sequence.extend_from_slice(b"\x1b\\");
        term.process(&sequence);
    }

    #[test]
    fn osc_11_query_returns_default_background_with_bell_and_split_st() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]11;?\x07");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]11;rgb:0000/0000/0000\x07"
        );
        term.process(b"\x1b]11;?\x1b");
        assert!(term.take_pending_output().is_empty());
        term.process(b"\\");
        assert_eq!(
            term.take_pending_output(),
            b"\x1b]11;rgb:0000/0000/0000\x1b\\"
        );
    }

    #[test]
    fn osc_cell_size_response_is_not_a_query() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]1337;ReportCellSize\x07");
        let reply = term.take_pending_output();
        assert!(reply.starts_with(b"\x1b]1337;ReportCellSize="));
        term.process(&reply);
        assert!(term.take_pending_output().is_empty());
    }

    fn move_cursor(
        term: &mut TestTerm,
        col: u32,
        row: u32,
    ) {
        term.pane.active.cursor.col = col;
        term.pane.active.cursor.row = row;
    }

    #[test]
    fn osc_parse_maps_title_semantically() {
        assert!(matches!(
            parse_osc(b"2;term41"),
            ParsedOscAction::SetTitle(TitleTarget::Window, Some("term41"))
        ));
    }

    #[test]
    fn osc_parse_maps_icon_title_semantically() {
        assert!(matches!(
            parse_osc(b"1;term41"),
            ParsedOscAction::SetTitle(TitleTarget::Icon, Some("term41"))
        ));
    }

    #[test]
    fn osc_parse_maps_clipboard_query_semantically() {
        assert!(matches!(
            parse_osc(b"52;p;?"),
            ParsedOscAction::Clipboard(ClipboardAction::Read {
                kind: ClipboardKind::Primary,
                response_selector,
            }) if response_selector == b"p"
        ));
    }

    #[test]
    fn osc_parse_maps_hyperlink_semantically() {
        assert!(matches!(
            parse_osc(b"8;id=docs;https://example.test"),
            ParsedOscAction::SetHyperlink(HyperlinkAction::Open {
                id: Some("docs"),
                uri: "https://example.test",
            })
        ));
    }

    #[test]
    fn osc_parse_maps_shell_lifecycle_semantically() {
        assert!(matches!(
            shell_integration::parse_shell_marker(b"133;D;42"),
            Some(shell_integration::ShellMarker::Lifecycle {
                action: shell_integration::ShellIntegrationAction::CommandFinished {
                    exit: Some(42)
                },
                ..
            })
        ));
    }

    #[test]
    fn osc_parse_maps_vscode_cwd_semantically() {
        assert!(matches!(
            shell_integration::parse_shell_marker(b"633;P;Cwd=/tmp"),
            Some(shell_integration::ShellMarker::SetDirectory(
                DirectoryAction::Set { path, .. },
            )) if path.as_path() == Path::new("/tmp")
        ));
    }

    #[test]
    fn osc_52_writes_clipboard_with_c_selector() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"52;c;aGVsbG8=");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("hello")
        );
        assert!(term.effects.host_bytes.is_empty());
    }

    #[test]
    fn osc_52_writes_primary_with_p_selector() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"52;p;aGVsbG8=");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Primary).as_deref(),
            Some("hello")
        );
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
    }

    #[test]
    fn osc_52_empty_selector_defaults_to_clipboard() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"52;;aGVsbG8=");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn osc_52_multi_selector_sets_both() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"52;cp;aGVsbG8=");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("hello")
        );
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Primary).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn osc_52_tolerates_embedded_whitespace_in_base64() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"52;c;aGVs\nbG8=");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn osc_52_rejects_invalid_base64() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"52;c;!!not-base64!!");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
    }

    #[test]
    fn osc_52_query_emits_base64_response() {
        let mut term = osc_terminal_with_clipboard();
        term.pane.clipboard.set(ClipboardKind::Clipboard, "hi");
        dispatch_osc(&mut term, b"52;c;?");
        assert_eq!(term.effects.host_bytes, b"\x1b]52;c;aGk=\x1b\\");
    }

    #[test]
    fn osc_52_query_echoes_original_selector() {
        let mut term = osc_terminal_with_clipboard();
        term.pane.clipboard.set(ClipboardKind::Primary, "hi");
        dispatch_osc(&mut term, b"52;p;?");
        assert_eq!(term.effects.host_bytes, b"\x1b]52;p;aGk=\x1b\\");
    }

    #[test]
    fn iterm_copy_honors_clipboard_denial_and_approval() {
        for write in [PermissionPolicy::Deny, PermissionPolicy::Ask] {
            let mut term = osc_terminal(
                4,
                2,
                ClipboardPermissions {
                    read: PermissionPolicy::Allow,
                    write,
                },
            );
            term.process(b"\x1b]1337;Copy=:aGVsbG8=\x07\x1b]1337;Copy=:\x07\x1b]1337;Copy=:?\x07");
            assert_eq!(
                term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
                Some("")
            );
            assert!(term.effects.host_bytes.is_empty());
            assert_eq!(
                term.effects.clipboard_requests.len(),
                usize::from(write == PermissionPolicy::Ask)
            );
            if let Some(approval) = term.effects.clipboard_requests.first() {
                assert_eq!(
                    approval.request(),
                    &ClipboardRequest::Write {
                        kinds: vec![ClipboardKind::Clipboard],
                        text: "hello".into(),
                    }
                );
            }
        }
    }

    #[test]
    fn osc_52_ask_write_defers_clipboard_mutation() {
        let mut term = osc_terminal(
            4,
            2,
            ClipboardPermissions {
                read: PermissionPolicy::Allow,
                write: PermissionPolicy::Ask,
            },
        );
        dispatch_osc(&mut term, b"52;c;aGVsbG8=");

        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
        let [approval] = term.effects.clipboard_requests.as_slice() else {
            panic!("expected one clipboard write approval");
        };
        assert_eq!(
            approval.request(),
            &ClipboardRequest::Write {
                kinds: vec![ClipboardKind::Clipboard],
                text: "hello".to_string(),
            }
        );
    }

    #[test]
    fn osc_52_ask_read_defers_clipboard_query() {
        let mut term = osc_terminal(
            4,
            2,
            ClipboardPermissions {
                read: PermissionPolicy::Ask,
                write: PermissionPolicy::Allow,
            },
        );
        term.pane.clipboard.set(ClipboardKind::Clipboard, "hi");
        dispatch_osc(&mut term, b"52;;?");

        assert!(term.effects.host_bytes.is_empty());
        let [approval] = term.effects.clipboard_requests.as_slice() else {
            panic!("expected one clipboard read approval");
        };
        assert_eq!(
            approval.request(),
            &ClipboardRequest::Read {
                kind: ClipboardKind::Clipboard,
                response_selector: b"c".to_vec(),
                c1_mode: C1Mode::SevenBit,
            }
        );
    }

    #[test]
    fn osc_52_limits_permission_requests_per_processing_batch() {
        let mut term = osc_terminal(
            4,
            2,
            ClipboardPermissions {
                read: PermissionPolicy::Ask,
                write: PermissionPolicy::Ask,
            },
        );
        let effects = crate::TerminalProcessor::new().process_bytes(
            &mut term.inner,
            b"\x1b]52;c;?\x07\x1b]52;p;?\x07\x1b]52;c;YQ==\x07\x1b]52;c;Yg==\x07\
              \x1b]52;c;Yw==\x07\x1b]52;cp;?\x07",
        );

        assert_eq!(
            effects.clipboard_requests.len(),
            crate::MAX_PERMISSION_REQUESTS
        );
        let writes: Vec<_> = effects
            .clipboard_requests
            .iter()
            .filter_map(|approval| match approval.request() {
                ClipboardRequest::Write { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(writes, ["a", "b"]);
        assert!(effects.host_bytes.is_empty());
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
    }

    #[test]
    fn osc_52_deny_blocks_clipboard_access() {
        let mut term = osc_terminal(
            4,
            2,
            ClipboardPermissions {
                read: PermissionPolicy::Deny,
                write: PermissionPolicy::Deny,
            },
        );
        term.pane.clipboard.set(ClipboardKind::Clipboard, "old");
        dispatch_osc(&mut term, b"52;c;aGVsbG8=");
        dispatch_osc(&mut term, b"52;c;?");

        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("old")
        );
        assert!(term.effects.host_bytes.is_empty());
        assert!(term.effects.clipboard_requests.is_empty());
    }

    #[test]
    fn osc_52_ignored_for_unknown_command() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"99;nothing");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
        assert!(term.effects.host_bytes.is_empty());
    }

    #[test]
    fn osc_52_ignored_when_non_utf8() {
        // \xFF\xFE is valid base64 of 0xF5 0xFD 0xBF which is invalid UTF-8.
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"52;c;//2/");
        assert_eq!(
            term.pane.clipboard.get(ClipboardKind::Clipboard).as_deref(),
            Some("")
        );
    }

    // ---- OSC 7 ----

    #[test]
    fn directory_reports_update_locality_only_for_recognized_paths() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"7;file://localhost/tmp/project");
        assert!(term.pane.metadata.current_directory_is_local_uri);

        dispatch_osc(&mut term, b"7;ftp://server/tmp/project");
        assert!(term.pane.metadata.current_directory_is_local_uri);

        dispatch_osc(&mut term, b"633;P;Cwd=/tmp/project");
        assert!(!term.pane.metadata.current_directory_is_local_uri);
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(Path::new("/tmp/project"))
        );

        dispatch_osc(&mut term, b"633;P;Cwd=file:///tmp/project");
        assert!(term.pane.metadata.current_directory_is_local_uri);
        dispatch_osc(&mut term, b"7;");
        assert!(!term.pane.metadata.current_directory_is_local_uri);
        assert!(term.pane.metadata.current_directory.is_none());
    }

    #[test]
    fn osc_7_decodes_simple_path() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"7;file://localhost/home/jessica");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(Path::new("/home/jessica"))
        );
    }

    #[test]
    fn osc_7_percent_decodes_path() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"7;file:///home/has%20space/proj");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(Path::new("/home/has space/proj"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn osc_7_normalizes_powershell_host_absolute_path() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"7;file://workstation//home/has%20space/proj");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(Path::new("/home/has space/proj"))
        );
    }

    #[test]
    fn osc_7_empty_clears() {
        let mut term = osc_terminal_with_clipboard();
        term.pane.metadata.current_directory = Some(Path::new("/old").into());
        dispatch_osc(&mut term, b"7;");
        assert_eq!(term.pane.metadata.current_directory, None);
    }

    #[test]
    fn osc_7_ignores_non_file_scheme() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"7;ftp://server/some/path");
        assert_eq!(term.pane.metadata.current_directory, None);
    }

    #[test]
    fn osc_7_ignores_invalid_utf8() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"7;file:///\xFF\xFE");
        assert_eq!(term.pane.metadata.current_directory, None);
    }

    // ---- OSC 8 ----

    #[test]
    fn osc_8_sets_current_link_with_uri() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"8;;https://example.com");
        let id = term.pane.active.current_hyperlink.expect("link set");
        assert_eq!(term.pane.hyperlinks.get(id), Some("https://example.com"));
    }

    #[test]
    fn osc_8_empty_uri_clears_current_link() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"8;;https://example.com");
        dispatch_osc(&mut term, b"8;;");
        assert!(term.pane.active.current_hyperlink.is_none());
    }

    #[test]
    fn osc_8_keeps_main_and_status_line_links_separate() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b[2$~\x1b]8;;https://main.example\x07A");
        term.process(b"\x1b[1$}\x1b]8;;https://status.example\x07B");
        term.process(b"\x1b[0$}C\x1b[1$}\x1b]8;;\x07D\x1b[0$}E");

        let status = &term.pane.active.status_line.as_ref().unwrap().row;
        assert_eq!(
            crate::view::hyperlink_in_row(status, &term.pane.hyperlinks, 0),
            Some("https://status.example")
        );
        assert_eq!(
            crate::view::hyperlink_in_row(status, &term.pane.hyperlinks, 1),
            None
        );
        for col in 0..3 {
            assert_eq!(term.hyperlink_at(0, col), Some("https://main.example"));
        }
    }

    #[test]
    fn osc_8_distinct_id_keys_separate_link_ids() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"8;id=a;https://example.com");
        let id_a = term.pane.active.current_hyperlink.unwrap();
        dispatch_osc(&mut term, b"8;id=b;https://example.com");
        let id_b = term.pane.active.current_hyperlink.unwrap();
        assert_ne!(id_a, id_b);
    }

    // ---- OSC 0 / OSC 2 ----

    #[test]
    fn osc_0_sets_window_title() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"0;hello");
        assert_eq!(term.pane.metadata.current_title.as_deref(), Some("hello"));
    }

    #[test]
    fn osc_title_keeps_joined_emoji_and_drops_stray_joiners() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, "2;👩🏽\u{200d}💻 a\u{200d}b".as_bytes());
        assert_eq!(
            term.pane.metadata.current_title.as_deref(),
            Some("👩🏽\u{200d}💻 ab")
        );
    }

    #[test]
    fn osc_metadata_excludes_line_and_paragraph_separators() {
        for separator in ['\u{2028}', '\u{2029}'] {
            let mut term = osc_terminal_with_clipboard();
            dispatch_osc(&mut term, format!("2;build {separator}done").as_bytes());
            assert_eq!(
                term.pane.metadata.current_title.as_deref(),
                Some("build done")
            );

            dispatch_osc(&mut term, b"8;;https://example.com");
            assert!(term.pane.active.current_hyperlink.is_some());
            dispatch_osc(
                &mut term,
                format!("8;;https://example.com/a{separator}b").as_bytes(),
            );
            assert!(term.pane.active.current_hyperlink.is_none());

            dispatch_osc(&mut term, b"633;A");
            dispatch_osc(&mut term, format!("633;E;echo a{separator}b").as_bytes());
            assert!(
                term.pane.metadata.command_metas[&0]
                    .untrusted_command_line
                    .is_none()
            );
        }
    }

    #[test]
    fn osc_2_sets_window_title() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"2;build done");
        assert_eq!(
            term.pane.metadata.current_title.as_deref(),
            Some("build done")
        );
    }

    #[test]
    fn osc_2_empty_clears_title() {
        let mut term = osc_terminal_with_clipboard();
        term.pane.metadata.current_title = Some("stale".into());
        dispatch_osc(&mut term, b"2;");
        assert!(term.pane.metadata.current_title.is_none());
    }

    #[test]
    fn osc_2_drops_invalid_utf8() {
        let mut term = osc_terminal_with_clipboard();
        term.pane.metadata.current_title = Some("kept".into());
        dispatch_osc(&mut term, b"2;\xff\xfe");
        // Invalid UTF-8 leaves the previous title untouched rather than
        // wiping it; that's safer than displaying garbage.
        assert_eq!(term.pane.metadata.current_title.as_deref(), Some("kept"));
    }

    #[test]
    fn osc_1_sets_only_the_icon_title() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"1;icon-name-only");
        assert_eq!(
            term.pane.metadata.icon_title.as_deref(),
            Some("icon-name-only")
        );
        assert!(term.pane.metadata.current_title.is_none());
    }

    // ---- OSC 4 / OSC 10 / OSC 11 color controls ----

    #[test]
    fn osc_10_query_returns_default_foreground() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]10;?\x1b\\");

        assert_eq!(
            term.take_pending_output(),
            b"\x1b]10;rgb:cccc/cccc/cccc\x1b\\"
        );
    }

    #[test]
    fn osc_10_sets_and_queries_foreground() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"10;rgb:1234/5678/9abc");
        assert_eq!(
            term.pane.colors.palette.fg,
            palette::Srgb::new(0x12, 0x56, 0x9a)
        );
        assert_eq!(term.pane.active.pen.fg, term.pane.colors.palette.fg);

        dispatch_osc(&mut term, b"10;?");
        assert_eq!(term.effects.host_bytes, b"\x1b]10;rgb:1212/5656/9a9a\x1b\\");
    }

    #[test]
    fn osc_4_query_returns_palette_color() {
        let mut term = osc_terminal_with_clipboard();
        // Palette color 1 = (205, 0, 0) -> cd00/0000/0000
        dispatch_osc(&mut term, b"4;1;?");
        assert_eq!(
            term.effects.host_bytes,
            b"\x1b]4;1;rgb:cdcd/0000/0000\x1b\\"
        );
    }

    #[test]
    fn osc_4_query_canonicalizes_the_index() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"4;001;?");
        assert_eq!(
            term.effects.host_bytes,
            b"\x1b]4;1;rgb:cdcd/0000/0000\x1b\\"
        );
    }

    #[test]
    fn osc_4_query_high_index() {
        let mut term = osc_terminal_with_clipboard();
        // Palette color 15 = (255,255,255) -> ffff/ffff/ffff
        dispatch_osc(&mut term, b"4;15;?");
        assert_eq!(
            term.effects.host_bytes,
            b"\x1b]4;15;rgb:ffff/ffff/ffff\x1b\\"
        );
    }

    #[test]
    fn osc_4_sets_multiple_indices_and_queries_in_order() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"4;1;#123456;196;rgb:ffff/8080/0000;1;?;196;?");
        assert_eq!(
            term.pane.colors.palette.indexed_color(1),
            palette::Srgb::new(0x12, 0x34, 0x56)
        );
        assert_eq!(
            term.pane.colors.palette.indexed_color(196),
            palette::Srgb::new(255, 128, 0)
        );
        assert_eq!(
            term.effects.host_bytes,
            b"\x1b]4;1;rgb:1212/3434/5656\x1b\\\x1b]4;196;rgb:ffff/8080/0000\x1b\\"
        );
    }

    #[test]
    fn osc_4_invalid_index_is_ignored() {
        let mut term = osc_terminal_with_clipboard();
        let original = term.pane.colors.palette.indexed_color(255);
        dispatch_osc(&mut term, b"4;999;?;255;#010203;255;?");
        assert_eq!(term.pane.colors.palette.indexed_color(255), original);
        assert!(term.effects.host_bytes.is_empty());
    }

    #[test]
    fn osc_4_indices_zero_and_seven_do_not_change_dynamic_defaults() {
        let mut term = osc_terminal_with_clipboard();
        let foreground = term.pane.colors.palette.fg;
        let background = term.pane.colors.palette.bg;
        let dec_background = term.pane.colors.dec_color.table[0];
        let dec_foreground = term.pane.colors.dec_color.table[7];
        dispatch_osc(&mut term, b"4;0;#ff0000;7;#0000ff");
        assert_eq!(term.pane.colors.palette.fg, foreground);
        assert_eq!(term.pane.colors.palette.bg, background);
        assert_eq!(term.pane.colors.dec_color.table[0], dec_background);
        assert_eq!(term.pane.colors.dec_color.table[7], dec_foreground);
    }

    // ---- OSC 12 cursor color controls ----

    #[test]
    fn osc_12_query_returns_fg_when_no_cursor_color() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"12;?");
        // No cursor color set -> falls back to fg (204,204,204).
        assert_eq!(term.effects.host_bytes, b"\x1b]12;rgb:cccc/cccc/cccc\x1b\\");
    }

    #[test]
    fn osc_12_query_returns_explicit_cursor_color() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"12;rgb:ffff/8080/0000");
        dispatch_osc(&mut term, b"12;?");
        assert_eq!(term.effects.host_bytes, b"\x1b]12;rgb:ffff/8080/0000\x1b\\");
    }

    #[test]
    fn osc_10_parameters_continue_through_background_and_cursor() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"10;#ff0000;#00ff00;#0000ff");
        assert_eq!(term.pane.colors.palette.fg, palette::Srgb::new(255, 0, 0));
        assert_eq!(term.pane.colors.palette.bg, palette::Srgb::new(0, 255, 0));
        assert_eq!(
            term.pane.colors.palette.cursor,
            Some(palette::Srgb::new(0, 0, 255))
        );
    }

    #[test]
    fn dynamic_queries_use_colors_from_before_the_control_sequence() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"10;#ff0000;?;?");
        assert_eq!(term.pane.colors.palette.fg, palette::Srgb::new(255, 0, 0));
        assert_eq!(
            term.effects.host_bytes,
            b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b]12;rgb:cccc/cccc/cccc\x1b\\"
        );
    }

    #[test]
    fn dynamic_colors_skip_invalid_slots_and_continue() {
        let mut term = osc_terminal_with_clipboard();
        let background = term.pane.colors.palette.bg;
        dispatch_osc(&mut term, b"10;#010203;;#070809");
        assert_eq!(term.pane.colors.palette.fg, palette::Srgb::new(1, 2, 3));
        assert_eq!(term.pane.colors.palette.bg, background);
        assert_eq!(
            term.pane.colors.palette.cursor,
            Some(palette::Srgb::new(7, 8, 9))
        );
    }

    // ---- OSC 104/110/111/112 color resets ----

    #[test]
    fn osc_104_without_indices_resets_the_full_indexed_palette() {
        let mut term = osc_terminal_with_clipboard();
        let original_1 = term.pane.colors.base_palette.indexed_color(1);
        let original_196 = term.pane.colors.base_palette.indexed_color(196);
        dispatch_osc(&mut term, b"4;1;#ff0000;196;#0000ff");
        dispatch_osc(&mut term, b"104");
        assert_eq!(term.pane.colors.palette.indexed_color(1), original_1);
        assert_eq!(term.pane.colors.palette.indexed_color(196), original_196);
    }

    #[test]
    fn osc_104_resets_only_the_listed_indices() {
        let mut term = osc_terminal_with_clipboard();
        let original_1 = term.pane.colors.base_palette.indexed_color(1);
        dispatch_osc(&mut term, b"4;1;#ff0000;196;#0000ff");
        dispatch_osc(&mut term, b"104;1");
        assert_eq!(term.pane.colors.palette.indexed_color(1), original_1);
        assert_eq!(
            term.pane.colors.palette.indexed_color(196),
            palette::Srgb::new(0, 0, 255)
        );
    }

    #[test]
    fn osc_104_stops_at_the_first_invalid_index() {
        let mut term = osc_terminal_with_clipboard();
        let original_1 = term.pane.colors.base_palette.indexed_color(1);
        dispatch_osc(&mut term, b"4;1;#010203;2;#040506");
        dispatch_osc(&mut term, b"104;1;bad;2");
        assert_eq!(term.pane.colors.palette.indexed_color(1), original_1);
        assert_eq!(
            term.pane.colors.palette.indexed_color(2),
            palette::Srgb::new(4, 5, 6)
        );
    }

    #[test]
    fn osc_110_restores_configured_foreground() {
        let mut term = osc_terminal_with_clipboard();
        let original = term.pane.colors.base_palette.fg;
        dispatch_osc(&mut term, b"10;#ff0000");
        dispatch_osc(&mut term, b"110");
        assert_eq!(term.pane.colors.palette.fg, original);
    }

    #[test]
    fn osc_111_restores_configured_background() {
        let mut term = osc_terminal_with_clipboard();
        let original = term.pane.colors.base_palette.bg;
        dispatch_osc(&mut term, b"11;#ff0000");
        dispatch_osc(&mut term, b"111");
        assert_eq!(term.pane.colors.palette.bg, original);
    }

    #[test]
    fn osc_112_restores_configured_cursor_fallback() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"12;#ff0000");
        dispatch_osc(&mut term, b"112");
        assert_eq!(
            term.pane.colors.palette.cursor,
            Some(
                term.pane
                    .colors
                    .base_palette
                    .cursor
                    .unwrap_or(term.pane.colors.base_palette.fg)
            )
        );
    }

    #[test]
    fn osc_112_restores_the_configured_cursor_after_foreground_changes() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"10;#ff0000");
        dispatch_osc(&mut term, b"12;#0000ff");
        dispatch_osc(&mut term, b"112");
        dispatch_osc(&mut term, b"12;?");
        assert_eq!(term.effects.host_bytes, b"\x1b]12;rgb:cccc/cccc/cccc\x1b\\");
    }

    #[test]
    fn osc_4_updates_existing_and_future_extended_indexed_cells() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[38;5;196mA");
        term.process(b"\x1b]4;196;#123456\x07B");

        let row = &term.pane.active.grid.rows[0];
        assert_eq!(row.meta[0].fg, palette::Srgb::new(0x12, 0x34, 0x56));
        assert_eq!(row.meta[1].fg, palette::Srgb::new(0x12, 0x34, 0x56));
    }

    #[test]
    fn osc_4_updates_only_cells_from_the_selected_index() {
        let mut term = TestTerm::new(6, 2, 10, 16, 8);
        term.process(b"\x1b[91mA\x1b[38;5;196mB\x1b[38;2;255;0;0mC\x1b]4;196;#123456\x07");

        let row = &term.pane.active.grid.rows[0];
        assert_eq!(row.meta[0].fg, palette::Srgb::new(255, 0, 0));
        assert_eq!(row.meta[1].fg, palette::Srgb::new(0x12, 0x34, 0x56));
        assert_eq!(row.meta[2].fg, palette::Srgb::new(255, 0, 0));
    }

    #[test]
    fn osc_104_does_not_reset_equal_truecolor_cells() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b]4;196;#123456\x07\x1b[38;5;196mA\x1b[38;2;18;52;86mB\x1b]104;196\x07");

        let row = &term.pane.active.grid.rows[0];
        assert_eq!(
            row.meta[0].fg,
            term.pane.colors.base_palette.indexed_color(196)
        );
        assert_eq!(row.meta[1].fg, palette::Srgb::new(0x12, 0x34, 0x56));
    }

    #[test]
    fn dynamic_defaults_do_not_recolor_equal_truecolor_cells() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[38;2;204;204;204mA\x1b[39mB\x1b]10;#123456\x07");

        let row = &term.pane.active.grid.rows[0];
        assert_eq!(row.meta[0].fg, palette::Srgb::new(204, 204, 204));
        assert_eq!(row.meta[1].fg, palette::Srgb::new(0x12, 0x34, 0x56));
    }

    #[test]
    fn erased_cells_retain_indexed_background_identity() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[48;5;196m\x1b[2K\x1b]4;196;#123456\x07");

        assert!(
            term.pane.active.grid.rows[0]
                .meta
                .iter()
                .all(|cell| cell.bg == palette::Srgb::new(0x12, 0x34, 0x56))
        );
    }

    #[test]
    fn writable_status_defaults_follow_dynamic_colors_and_resets() {
        let mut term = TestTerm::new(4, 3, 10, 16, 8);
        let original = term.pane.colors.palette.clone();
        term.process(b"\x1b[2$~\x1b[1$}A\x1b[38;2;1;2;3mB");
        term.process(b"\x1b]10;#c80000\x07\x1b]11;#0000c8\x07\x1b[0mC");

        let row = &term.pane.active.status_line.as_ref().unwrap().row;
        let red = palette::Srgb::new(200, 0, 0);
        let direct = palette::Srgb::new(1, 2, 3);
        assert_eq!(
            row.meta[..3].iter().map(|cell| cell.fg).collect::<Vec<_>>(),
            [red, direct, red]
        );
        assert_eq!(
            row.meta[..3].iter().map(|cell| cell.bg).collect::<Vec<_>>(),
            [palette::Srgb::new(50, 0, 150); 3]
        );

        term.process(b"\x1b]110\x07\x1b]111\x07");
        let row = &term.pane.active.status_line.as_ref().unwrap().row;
        assert_eq!(
            row.meta[..3].iter().map(|cell| cell.fg).collect::<Vec<_>>(),
            [original.status_line_fg(), direct, original.status_line_fg()]
        );
        assert_eq!(
            row.meta[..3].iter().map(|cell| cell.bg).collect::<Vec<_>>(),
            [original.status_line_bg(); 3]
        );
    }

    #[test]
    fn writable_status_erases_retain_indexed_background_identity() {
        let mut term = TestTerm::new(4, 3, 10, 16, 8);
        term.process(b"\x1b[2$~\x1b[1$}\x1b[48;5;196m\x1b[2K\x1b]4;196;#123456\x07");

        let status = term.pane.active.status_line.as_ref().expect("status line");
        assert!(
            status
                .row
                .meta
                .iter()
                .all(|cell| cell.bg == palette::Srgb::new(0x12, 0x34, 0x56))
        );
    }

    #[test]
    fn dececm_erases_follow_default_background_changes() {
        let mut term = TestTerm::new(4, 3, 10, 16, 8);
        term.process(b"\x1b[?117h\x1b[2J\x1b]11;#123456\x07");

        assert!(
            term.pane.active.grid.rows[0]
                .meta
                .iter()
                .all(|cell| cell.bg == palette::Srgb::new(0x12, 0x34, 0x56))
        );
    }

    #[test]
    fn restored_background_resynchronizes_erase_provenance() {
        let mut term = TestTerm::new(4, 3, 10, 16, 8);
        term.process(b"\x1b[48;5;196m\x1b7\x1b[48;2;1;2;3m\x1b8\x1b[2K\x1b]4;196;#123456\x07");

        assert!(
            term.pane.active.grid.rows[0]
                .meta
                .iter()
                .all(|cell| cell.bg == palette::Srgb::new(0x12, 0x34, 0x56))
        );
    }

    #[test]
    fn soft_reset_resynchronizes_default_erase_provenance() {
        let mut term = TestTerm::new(4, 3, 10, 16, 8);
        term.process(b"\x1b[48;5;196m\x1b[!p\x1b[2K\x1b]11;#123456\x07");

        assert!(
            term.pane.active.grid.rows[0]
                .meta
                .iter()
                .all(|cell| cell.bg == palette::Srgb::new(0x12, 0x34, 0x56))
        );
    }

    #[test]
    fn osc_4_updates_completed_blocks_and_saved_cursor_colors() {
        let mut term = TestTerm::new(8, 3, 10, 16, 8);
        term.process(b"\x1b[38;5;196mold\x1b7\x1b]133;A\x07new");
        let original = term.pane.colors.palette.indexed_color(196);
        term.process(b"\x1b]4;196;#123456\x07\x1b8");

        assert_eq!(
            term.pane.active.archive.blocks()[0].grid.rows[0].meta[0].fg,
            original
        );
        term.inner.set_viewport_offset(u32::MAX);
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(snapshot.rows[0].cells[0], "o");
        assert_eq!(snapshot.rows[0].fg[0], palette::Srgb::new(0x12, 0x34, 0x56));
        assert_eq!(
            term.pane.active.pen.fg,
            palette::Srgb::new(0x12, 0x34, 0x56)
        );
    }

    #[test]
    fn scrollback_resolves_latest_colors_and_preserves_direct_colors() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(
            b"\x1b[38;5;196;48;5;196;58;5;196mA\x1b[38;2;255;0;0;58;2;255;0;0mB\r\none\r\ntwo",
        );
        let red = term.pane.colors.palette.indexed_color(196);
        term.process(b"\x1b]4;196;#123456\x07");
        term.process(b"\x1b]4;196;#abcdef\x07");
        assert_eq!(term.pane.active.grid.rows[0].meta[0].fg, red);
        assert_eq!(
            term.pane.active.grid.rows[0].meta[0].underline_color,
            Some(red)
        );
        term.inner.set_viewport_offset(u32::MAX);
        let current = palette::Srgb::new(0xab, 0xcd, 0xef);
        let row = crate::view::visible_row(
            &term.pane.active,
            &term.pane.viewport,
            term.viewport_offset(),
            0,
        )
        .unwrap();
        assert_eq!([row.meta[0].fg, row.meta[1].fg], [current, red]);
        assert_eq!(
            row.meta[0].underline_index(),
            crate::ColorSource::Indexed(196)
        );
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        let row = &snapshot.rows[0];
        assert_eq!(row.fg[..2], [current, red]);
        assert_eq!(row.bg[..2], [current; 2]);
        assert_eq!(row.underline_color[..2], [Some(current), Some(red)]);
        term.resize(2, 5);
        term.inner.set_viewport_offset(u32::MAX);
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert_eq!(
            snapshot.rows[0].underline_color[..2],
            [Some(current), Some(red)]
        );
    }

    #[test]
    fn restored_cursor_accepts_emoji_after_prompt_boundary() {
        let mut term = TestTerm::new(8, 3, 10, 16, 8);
        term.process(b"old\x1b[2;3H\x1b7\x1b]133;A\x07\x1b8");
        term.process("\u{1f600}".as_bytes());

        assert_eq!(term.pane.active.grid.rows[1].cells[2].as_str(), "\u{1f600}");
    }

    #[test]
    fn palette_changes_preserve_completed_block_erase_provenance() {
        let mut term = TestTerm::new(8, 3, 10, 16, 8);
        term.process(b"\x1b[48;5;196mold\x1b]133;A\x07new\x1b]12;#123456\x07");

        let block = &term.pane.active.archive.blocks()[0];
        assert_eq!(
            block.grid.default_bg_source,
            crate::color::ColorSource::Indexed(196)
        );
        assert_eq!(
            block.grid.default_bg,
            term.pane.colors.palette.indexed_color(196)
        );
    }

    #[test]
    fn indexed_color_identity_survives_reflow() {
        let mut term = TestTerm::new(4, 3, 10, 16, 8);
        term.process(b"\x1b[38;5;196;58;5;196mabcdef");
        term.resize(2, 3);
        term.resize(6, 3);
        term.process(b"\x1b]4;196;#123456\x07");

        let colors = term
            .pane
            .active
            .grid
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().zip(row.meta.iter().map(|cell| &cell.fg)))
            .filter(|(cell, _)| cell.as_str() != " ")
            .map(|(_, color)| *color)
            .collect::<Vec<_>>();
        assert_eq!(colors, vec![palette::Srgb::new(0x12, 0x34, 0x56); 6]);
        let underline_colors = term
            .pane
            .active
            .grid
            .rows
            .iter()
            .flat_map(|row| {
                row.cells
                    .iter()
                    .zip(row.meta.iter().map(|cell| &cell.underline_color))
            })
            .filter(|(cell, _)| cell.as_str() != " ")
            .map(|(_, color)| *color)
            .collect::<Vec<_>>();
        assert_eq!(
            underline_colors,
            vec![Some(palette::Srgb::new(0x12, 0x34, 0x56)); 6]
        );
    }

    #[test]
    fn same_rgb_override_survives_theme_change_without_recoloring_rows() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b[38;5;196mA");
        let generation = term.pane.active.palette_generation;
        term.process(b"\x1b]4;196;#ff0000\x07");
        let mut theme = term.pane.colors.base_palette.clone();
        let replacement = palette::Srgb::new(1, 2, 3);
        theme.set_indexed_color(196, replacement);
        term.set_palette(theme);
        assert_eq!(term.pane.active.palette_generation, generation);
        assert_eq!(
            term.visible_row(0).meta[0].fg,
            palette::Srgb::new(255, 0, 0)
        );
        term.process(b"\x1b]104;196\x07");
        assert_eq!(term.visible_row(0).meta[0].fg, replacement);
    }

    #[test]
    fn osc_4_keeps_the_dec_color_table_synchronized() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        let original = term.pane.colors.dec_color.table[196];
        term.process(b"\x1b]4;196;#123456\x07");
        assert_eq!(
            term.pane.colors.dec_color.table[196],
            palette::Srgb::new(0x12, 0x34, 0x56)
        );

        term.process(b"\x1b]104;196\x07");
        assert_eq!(term.pane.colors.dec_color.table[196], original);
    }

    #[test]
    fn osc_overrides_survive_theme_reload_and_reset_to_the_new_theme() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        let override_color = palette::Srgb::new(1, 2, 3);
        term.process(b"\x1b]4;1;#010203\x07");

        let mut new_theme = term.pane.colors.base_palette.clone();
        let new_theme_color = palette::Srgb::new(9, 8, 7);
        new_theme.set_indexed_color(1, new_theme_color);
        term.set_palette(new_theme);
        assert_eq!(term.pane.colors.palette.indexed_color(1), override_color);
        assert_eq!(term.pane.colors.dec_color.table[1], override_color);

        term.process(b"\x1b]104;1\x07");
        assert_eq!(term.pane.colors.palette.indexed_color(1), new_theme_color);
        assert_eq!(term.pane.colors.dec_color.table[1], new_theme_color);
    }

    #[test]
    fn hard_reset_clears_runtime_color_overrides() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        let original = term.pane.colors.base_palette.indexed_color(196);
        term.process(b"\x1b]4;196;#010203\x07\x1bc");

        assert_eq!(term.pane.colors.palette.indexed_color(196), original);
    }

    #[test]
    fn hard_reset_preserves_dynamic_color_overrides() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"\x1b]10;#010203;#040506;#070809\x07\x1bc");
        assert_eq!(term.pane.colors.palette.fg, palette::Srgb::new(1, 2, 3));
        assert_eq!(term.pane.colors.palette.bg, palette::Srgb::new(4, 5, 6));
        assert_eq!(
            term.pane.colors.palette.cursor,
            Some(palette::Srgb::new(7, 8, 9))
        );
    }

    #[test]
    fn hard_reset_remaps_retained_indexed_scrollback() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        let original = term.pane.colors.base_palette.indexed_color(196);
        term.process(b"\x1b]4;196;#010203\x07\x1b[38;5;196mold\r\none\r\ntwo\x1bc");

        term.inner.set_viewport_offset(u32::MAX);
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        let indexed_cells = snapshot
            .rows
            .iter()
            .flat_map(|row| row.fg.iter().zip(&row.fg_source))
            .filter(|(_, source)| **source == crate::color::ColorSource::Indexed(196))
            .collect::<Vec<_>>();
        assert!(!indexed_cells.is_empty());
        assert!(indexed_cells.iter().all(|(color, _)| **color == original));
    }

    #[test]
    fn dynamic_color_resets_restore_custom_theme_values() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        let mut theme = term.pane.colors.base_palette.clone();
        theme.fg = palette::Srgb::new(10, 20, 30);
        theme.bg = palette::Srgb::new(40, 50, 60);
        theme.cursor = Some(palette::Srgb::new(70, 80, 90));
        term.set_palette(theme.clone());

        term.process(b"\x1b]10;#ff0000;#00ff00;#0000ff\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07");
        assert_eq!(term.pane.colors.palette.fg, theme.fg);
        assert_eq!(term.pane.colors.palette.bg, theme.bg);
        assert_eq!(term.pane.colors.palette.cursor, theme.cursor);
    }

    #[test]
    fn dynamic_color_updates_both_screen_buffers() {
        let mut term = TestTerm::new(4, 2, 10, 16, 8);
        term.process(b"A\x1b[?1049hB\x1b]10;#123456\x07");
        let color = palette::Srgb::new(0x12, 0x34, 0x56);
        assert_eq!(term.pane.active.grid.rows[0].meta[0].fg, color);
        assert_eq!(term.pane.stash.grid.rows[0].meta[0].fg, color);
    }

    // ---- OSC 1337 - iTerm2 non-image commands ----

    #[test]
    fn iterm_marks_ignore_other_displays_and_survive_command_archival() {
        use crate::view::ScrollTarget;
        let mut term = TestTerm::new(20, 4, 100, 16, 8);
        term.process(b"\x1b[?1049hA\x1b]1337;SetMark\x07");
        assert!(!term.visible_row(0).marks.bookmark);
        term.process(b"\x1b[?1049l\x1b[2$~\x1b[1$}\x1b]1337;SetMark\x07\x1b[0$}");
        assert!(
            !term
                .pane
                .active
                .grid
                .rows
                .iter()
                .any(|row| row.marks.bookmark)
        );
        term.process(b"\x1bc\x1b]133;A\x07$ \x1b]133;B\x07run\x1b]133;C\x07\r\n\x1b]1337;SetMark\x07result\x1b]133;D;0\x07");
        term.process(b"\r\n\x1b]133;A\x07$ next\r\n1\r\n2\r\n3\r\n4");
        assert!(!term.pane.active.archive.blocks().is_empty());
        term.resize(10, 4);
        term.inner.scroll_to(ScrollTarget::PreviousMark);
        let snapshot = crate::snapshot::snapshot_terminal(&mut term.inner);
        assert!(snapshot.rows[0].cells.concat().starts_with("result"));
    }

    #[test]
    fn iterm_marks_follow_rows_through_reflow_and_eviction() {
        use crate::view::ScrollTarget;
        let mut term = TestTerm::new(10, 3, 20, 16, 8);
        term.process(
            b"\x1b]1337;SetMark\x07first1234\r\n\x1b]1337;SetMark\x07two\r\n3\r\n4\r\n5\r\n6",
        );
        assert!(term.effects.host_bytes.is_empty());
        term.resize(6, 3);
        term.inner.scroll_to(ScrollTarget::PreviousMark);
        assert!(term.row_text(0).starts_with("two"));
        term.inner.scroll_to(ScrollTarget::PreviousMark);
        assert!(term.row_text(0).starts_with("first"));
        assert!(!term.visible_row(0).marks.prompt_start);
        term.inner.scroll_to(ScrollTarget::NextMark);
        assert!(term.row_text(0).starts_with("two"));
        term.inner.set_viewport_offset(0);
        term.process(&b"\r\nx".repeat(30));
        term.inner.scroll_to(ScrollTarget::PreviousMark);
        assert_eq!(term.viewport_offset(), 0);
    }

    #[test]
    fn osc_1337_reports_policy_filtered_capabilities() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"1337;Capabilities");
        let reply = String::from_utf8(term.take_pending_output()).unwrap();
        assert!(reply.starts_with("\x1b]1337;Capabilities="));
        assert!(reply.contains("Cw"));
        assert!(reply.contains("Sx"));
        assert!(reply.ends_with("P\x1b\\"));
    }

    #[test]
    fn osc_1337_capabilities_hide_clipboard_when_writes_are_denied() {
        let mut term = osc_terminal(
            4,
            2,
            ClipboardPermissions {
                write: PermissionPolicy::Deny,
                ..ClipboardPermissions::default()
            },
        );
        dispatch_osc(&mut term, b"1337;Capabilities");
        let reply = String::from_utf8(term.take_pending_output()).unwrap();
        assert!(!reply.contains("Cw"));
        assert!(reply.contains("Sx"));
    }

    #[test]
    fn osc_8_same_id_reuses_link_id() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"8;id=foo;https://example.com");
        let id_first = term.pane.active.current_hyperlink.unwrap();
        dispatch_osc(&mut term, b"8;;"); // close
        dispatch_osc(&mut term, b"8;id=foo;https://example.com");
        let id_again = term.pane.active.current_hyperlink.unwrap();
        assert_eq!(id_first, id_again);
    }

    // ---- OSC 133 - shell integration ----

    #[test]
    fn osc_133_a_marks_prompt_row_and_records_prompt_pointer() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 2);
        dispatch_osc(&mut term, b"133;A");
        assert!(term.visible_row(2).marks.prompt_start);
        assert_eq!(term.pane.metadata.current_prompt_row, Some(2));
    }

    #[test]
    fn osc_133_b_is_parsed_without_storing() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 1);
        dispatch_osc(&mut term, b"133;B");
        // B is deliberately a no-op at the storage layer - it shouldn't
        // mark prompt/output rows or record a prompt pointer.
        assert!(!term.visible_row(1).marks.prompt_start);
        assert!(!term.visible_row(1).marks.output_start);
        assert_eq!(term.pane.metadata.current_prompt_row, None);
    }

    #[test]
    fn osc_133_c_marks_output_row() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 3);
        dispatch_osc(&mut term, b"133;C");
        assert!(term.visible_row(3).marks.output_start);
    }

    #[test]
    fn osc_133_d_stamps_exit_status_onto_prompt_row() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 1);
        dispatch_osc(&mut term, b"133;A");
        // Cursor moves with output; D arrives on a later row but the exit
        // status must land on the prompt's row.
        move_cursor(&mut term, 5, 3);
        dispatch_osc(&mut term, b"133;D;42");
        assert_eq!(term.visible_row(1).marks.exit_status, Some(42));
        assert_eq!(term.visible_row(3).marks.exit_status, None);
    }

    #[test]
    fn osc_133_d_defaults_exit_to_zero_when_missing() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 0);
        dispatch_osc(&mut term, b"133;A");
        dispatch_osc(&mut term, b"133;D");
        assert_eq!(term.visible_row(0).marks.exit_status, Some(0));
    }

    #[test]
    fn osc_133_d_ignores_non_numeric_exit() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 0);
        dispatch_osc(&mut term, b"133;A");
        // A shell that omits the numeric status (e.g. emits D;aid=xyz)
        // still marks "command finished" - we pick success by default
        // rather than painting every prompt red.
        dispatch_osc(&mut term, b"133;D;not-a-number");
        assert_eq!(term.visible_row(0).marks.exit_status, Some(0));
    }

    #[test]
    fn osc_133_d_without_prior_a_is_silent() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 5, 2);
        dispatch_osc(&mut term, b"133;D;1");
        // No A preceded -> no row to stamp. Must not accidentally blow up
        // or mark the current-cursor row.
        for screen_row in 0..term.pane.viewport.rows {
            assert_eq!(term.visible_row(screen_row).marks.exit_status, None);
        }
    }

    #[test]
    fn osc_133_a_overwrites_previous_pending_prompt() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 0);
        dispatch_osc(&mut term, b"133;A");
        move_cursor(&mut term, 0, 2);
        dispatch_osc(&mut term, b"133;A");
        // A-without-D sequences are common when shell integration is
        // mid-transition. A metadata-only first prompt should not become an
        // empty historical command block, and the second A should take over
        // as the target of the next D.
        dispatch_osc(&mut term, b"133;D;7");
        assert_eq!(term.visible_row(2).marks.exit_status, Some(7));
        assert!(term.visible_row(2).marks.prompt_start);
        assert!(term.pane.active.archive.blocks().is_empty());
    }

    #[test]
    fn osc_133_ignores_extra_key_value_args() {
        // iTerm2-style payloads include `aid=...`, `cl=...`, etc. We ignore
        // them rather than reject, matching how other terminals behave.
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 1);
        dispatch_osc(&mut term, b"133;A;aid=abc;cl=m");
        assert!(term.visible_row(1).marks.prompt_start);
        assert_eq!(term.pane.metadata.current_prompt_row, Some(1));
    }

    #[test]
    fn osc_133_unknown_kind_is_silent() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 1);
        dispatch_osc(&mut term, b"133;Z");
        assert!(!term.visible_row(1).marks.prompt_start);
        assert!(!term.visible_row(1).marks.output_start);
    }

    #[test]
    fn osc_133_a_clears_stale_exit_status_on_recycled_row() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 0);
        dispatch_osc(&mut term, b"133;A");
        dispatch_osc(&mut term, b"133;D;5");
        // Same row later becomes a fresh prompt (e.g. in-place redraw).
        move_cursor(&mut term, 0, 0);
        dispatch_osc(&mut term, b"133;A");
        assert_eq!(term.visible_row(0).marks.exit_status, None);
    }

    // ---- OSC 633 - VS Code shell integration ----

    #[test]
    fn osc_633_a_b_c_d_alias_osc_133_lifecycle() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        move_cursor(&mut term, 0, 1);
        dispatch_osc(&mut term, b"633;A");
        move_cursor(&mut term, 2, 1);
        dispatch_osc(&mut term, b"633;B");
        move_cursor(&mut term, 0, 2);
        dispatch_osc(&mut term, b"633;C");
        dispatch_osc(&mut term, b"633;D;12");

        assert!(term.visible_row(1).marks.prompt_start);
        assert!(term.visible_row(2).marks.output_start);
        assert_eq!(term.visible_row(1).marks.exit_status, Some(12));
        let meta = term
            .pane
            .metadata
            .command_metas
            .get(&1)
            .expect("prompt metadata");
        assert_eq!(meta.command_col, Some(2));
        assert_eq!(meta.command_row, Some(1));
        assert_eq!(meta.output_row, Some(2));
        assert_eq!(meta.output_col, Some(0));
        assert_eq!(meta.finished_row, Some(2));
        assert_eq!(meta.finished_col, Some(0));
        assert!(meta.started_at.is_some());
        assert!(meta.finished_at.is_some());
    }

    #[test]
    fn osc_633_cwd_property_accepts_absolute_local_path() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"633;P;Cwd=/tmp/project");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(Path::new("/tmp/project"))
        );
    }

    #[test]
    fn osc_633_cwd_property_accepts_file_uri_like_osc_7() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"633;P;Cwd=file://localhost/tmp/project%20space");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(Path::new("/tmp/project space"))
        );
    }

    #[test]
    fn osc_633_cwd_property_rejects_relative_path() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"633;P;Cwd=relative/project");
        assert_eq!(term.pane.metadata.current_directory, None);
    }

    #[test]
    fn osc_633_command_line_is_recorded_as_untrusted_metadata() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        dispatch_osc(&mut term, b"633;A");
        dispatch_osc(&mut term, b"633;E;cargo\\x20test;nonce-123");

        let meta = term
            .pane
            .metadata
            .command_metas
            .get(&0)
            .expect("prompt metadata");
        assert_eq!(meta.untrusted_command_line.as_deref(), Some("cargo test"));
    }

    #[test]
    fn osc_633_command_line_decodes_escaped_ascii_and_backslash() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        dispatch_osc(&mut term, b"633;A");
        dispatch_osc(&mut term, b"633;E;printf\\x20foo\\x3Bbar\\\\baz\\x0Aline2");

        let meta = term
            .pane
            .metadata
            .command_metas
            .get(&0)
            .expect("prompt metadata");
        assert_eq!(
            meta.untrusted_command_line.as_deref(),
            Some("printf foo;bar\\baz\nline2")
        );
    }

    #[test]
    fn osc_633_command_line_invalid_escape_is_ignored() {
        let mut term = osc_terminal(10, 4, ALLOW_CLIPBOARD);
        dispatch_osc(&mut term, b"633;A");
        dispatch_osc(&mut term, b"633;E;cargo\\qtest");

        let meta = term
            .pane
            .metadata
            .command_metas
            .get(&0)
            .expect("prompt metadata");
        assert_eq!(meta.untrusted_command_line, None);
    }

    #[test]
    fn osc_633_command_line_without_prompt_is_silent() {
        let mut term = osc_terminal_with_clipboard();
        dispatch_osc(&mut term, b"633;E;cargo test;nonce-123");
        assert!(term.pane.metadata.command_metas.is_empty());
    }
}

#[cfg(test)]
mod process_tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    use crate::test_support::TestTerm;
    use crate::test_support::emit_prompt;

    #[cfg(unix)]
    #[test]
    fn osc_1337_current_dir_shares_terminal_cwd_with_osc_7() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]7;file:///tmp/initial\x1b\\");
        term.process(b"\x1b]1337;CurrentDir=/tmp/work space;=100%\x07");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/work space;=100%"))
        );
        term.process(b"\x1b]1337;CurrentDir=relative/path\x1b\\");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/work space;=100%"))
        );
        term.process(b"\x1b]1337;CurrentDir=file://localhost/tmp/new%20path\x1b\\");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/new path"))
        );
        term.process(b"\x1b]1337;CurrentDir=\x07");
        assert!(term.pane.metadata.current_directory.is_none());
        assert!(term.take_pending_output().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn directory_reports_with_nul_or_unicode_line_breaks_leave_terminal_cwd_unchanged() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]7;file:///tmp/initial\x07");
        for report in [
            b"\x1b]7;file:///tmp/bad%00path\x07".as_slice(),
            b"\x1b]7;file:///tmp/bad%E2%80%A8path\x07",
            b"\x1b]7;file:///tmp/bad%E2%80%A9path\x07",
            "\x1b]633;P;Cwd=/tmp/bad\u{2028}path\x07".as_bytes(),
            "\x1b]633;P;Cwd=/tmp/bad\u{2029}path\x07".as_bytes(),
            b"\x1b]633;P;Cwd=/tmp/bad\0path\x07",
            b"\x1b]1337;CurrentDir=/tmp/bad\0path\x07",
            b"\x1b]1337;CurrentDir=file:///tmp/bad%00path\x07",
        ] {
            term.process(report);
            assert_eq!(
                term.pane.metadata.current_directory.as_deref(),
                Some(std::path::Path::new("/tmp/initial"))
            );
        }
    }

    #[test]
    fn osc_1337_sets_replaces_and_unsets_user_vars() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]1337;SetUserVar=project=Y2Fm");
        term.process(b"w6k=\x1b\\");
        assert_eq!(term.pane.metadata.user_vars["project"], "caf\u{e9}");

        term.process(b"\x1b]1337;SetUserVar=project=MQ\x07");
        assert_eq!(term.pane.metadata.user_vars["project"], "1");

        term.process(
            b"\x1b]1337;SetUserVar=project=!\x07\
              \x1b]1337;SetUserVar=project=/w==\x07\
              \x1b]1337;SetUserVar=project=M\nQ==\x07\
              \x1b]1337;SetUserVar=a.b=MQ==\x07\
              \x1b]1337;SetUserVar=a\0b=MQ==\x07\
              \x1b]1337;SetUserVar=a\xffb=MQ==\x07\
              \x1b]1337;SetUserVar==MQ==\x07",
        );
        for ch in ['\u{2028}', '\u{2029}', '\u{202e}'] {
            term.process(format!("\x1b]1337;SetUserVar=a{ch}b=MQ==\x07").as_bytes());
        }
        assert_eq!(term.pane.metadata.user_vars.len(), 1);
        assert_eq!(term.pane.metadata.user_vars["project"], "1");

        term.process(b"\x1bc");
        assert_eq!(term.pane.metadata.user_vars["project"], "1");

        term.process(b"\x1b]1337;SetUserVar=project=\x07");
        assert_eq!(term.pane.metadata.user_vars["project"], "");
        term.process(b"\x1b]1337;SetUserVar=project\x1b\\");
        assert!(term.pane.metadata.user_vars.is_empty());
        assert!(term.take_pending_output().is_empty());
    }

    #[test]
    fn osc_1337_limits_user_var_storage() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        for i in 0..256 {
            term.process(format!("\x1b]1337;SetUserVar=var{i}=\x07").as_bytes());
        }
        term.process(b"\x1b]1337;SetUserVar=extra=MQ==\x07");
        assert_eq!(term.pane.metadata.user_vars.len(), 256);
        assert!(!term.pane.metadata.user_vars.contains_key("extra"));

        let max_value = "x".repeat(4096);
        let encoded = STANDARD.encode(&max_value);
        term.process(format!("\x1b]1337;SetUserVar=var0={encoded}\x07").as_bytes());
        assert_eq!(term.pane.metadata.user_vars["var0"], max_value);

        let oversized = STANDARD.encode("x".repeat(4097));
        term.process(format!("\x1b]1337;SetUserVar=var0={oversized}\x07").as_bytes());
        assert_eq!(term.pane.metadata.user_vars["var0"], max_value);

        term.process(b"\x1b]1337;SetUserVar=var0\x07");
        let oversized_name = "x".repeat(257);
        term.process(format!("\x1b]1337;SetUserVar={oversized_name}=\x07").as_bytes());
        assert_eq!(term.pane.metadata.user_vars.len(), 255);
        term.process(b"\x1b]1337;SetUserVar=extra=MQ==\x07");
        assert_eq!(term.pane.metadata.user_vars["extra"], "1");
    }

    #[test]
    fn osc_7_updates_terminal_cwd() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]7;file://localhost/tmp/work\x1b\\");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/work"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn osc_7_bel_terminated_powershell_uri_updates_terminal_cwd() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]7;file://workstation//tmp/pwsh%20work\x07");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/pwsh work"))
        );
    }

    #[test]
    fn osc_8_attaches_link_to_subsequent_cells() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\after");
        assert_eq!(term.hyperlink_at(0, 0), Some("https://example.com"));
        assert_eq!(term.hyperlink_at(0, 3), Some("https://example.com"));
        assert_eq!(term.hyperlink_at(0, 4), None);
    }

    #[test]
    fn osc_8_close_clears_current_link() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]8;;https://example.com\x1b\\");
        assert!(term.pane.active.current_hyperlink.is_some());
        term.process(b"\x1b]8;;\x1b\\");
        assert!(term.pane.active.current_hyperlink.is_none());
    }

    #[test]
    fn icon_and_window_titles_have_independent_stacks() {
        let mut term = TestTerm::new_80x24();
        term.process(b"\x1b]0;both\x07\x1b[22t\x1b]1;icon\x07");
        assert_eq!(term.pane.metadata.current_title.as_deref(), Some("both"));
        term.process(b"\x1b]2;window\x07\x1b[22;1t\x1b]1;\x07");
        assert_eq!(term.pane.metadata.icon_title, None);
        term.process(b"\x1b[23;1t\x1b[23;3t");
        assert_eq!(term.pane.metadata.icon_title.as_deref(), Some("icon"));
        assert_eq!(term.pane.metadata.current_title.as_deref(), Some("window"));
        term.process(b"\x1b[23;2t");
        assert_eq!(term.pane.metadata.current_title.as_deref(), Some("both"));
        assert_eq!(term.pane.metadata.icon_title.as_deref(), Some("icon"));
        term.process(b"\x1b[23;0t");
        assert_eq!(term.pane.metadata.icon_title.as_deref(), Some("both"));
        term.process(b"\x1b[22t\x1bc\x1b[23t");
        assert_eq!(term.pane.metadata.current_title, None);
        assert_eq!(term.pane.metadata.icon_title, None);
    }

    #[test]
    fn osc_2_updates_terminal_title() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]2;build ok\x1b\\");
        assert_eq!(
            term.pane.metadata.current_title.as_deref(),
            Some("build ok")
        );
    }

    #[test]
    fn osc_0_updates_terminal_title() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]0;hi\x1b\\");
        assert_eq!(term.pane.metadata.current_title.as_deref(), Some("hi"));
    }

    #[test]
    fn osc_133_stamps_exit_status_onto_prompt_row_through_process() {
        let mut term = TestTerm::new(10, 6, 100, 16, 8);
        emit_prompt(&mut term, "$ ls", 1, 0);
        let prompt_row = &term.pane.active.grid.rows[0];
        assert!(prompt_row.marks.prompt_start);
        assert_eq!(prompt_row.marks.exit_status, Some(0));
    }

    #[test]
    fn osc_633_marks_prompt_lifecycle_through_process() {
        let mut term = TestTerm::new(10, 6, 100, 16, 8);
        term.process(b"\x1b]633;A\x1b\\");
        term.process(b"$ ls");
        term.process(b"\x1b]633;B\x1b\\");
        term.process(b"\n\x1b]633;C\x1b\\");
        term.process(b"out\n");
        term.process(b"\x1b]633;D;7\x1b\\");

        let prompt_row = &term.pane.active.grid.rows[0];
        assert!(prompt_row.marks.prompt_start);
        assert_eq!(prompt_row.marks.exit_status, Some(7));
        assert!(term.pane.active.grid.rows[1].marks.output_start);
    }

    #[test]
    fn osc_633_cwd_property_updates_terminal_cwd() {
        let mut term = TestTerm::new(20, 3, 100, 16, 8);
        term.process(b"\x1b]633;P;Cwd=/tmp/work\x1b\\");
        assert_eq!(
            term.pane.metadata.current_directory.as_deref(),
            Some(std::path::Path::new("/tmp/work"))
        );
    }

    #[test]
    fn osc_133_exit_status_survives_scrollback_pop() {
        let mut term = TestTerm::new(10, 3, 100, 16, 8);
        emit_prompt(&mut term, "$ first", 2, 0);
        emit_prompt(&mut term, "$ second", 2, 1);
        let first = term
            .pane
            .active
            .archive
            .blocks()
            .iter()
            .flat_map(|block| block.grid.rows.iter())
            .find(|r| r.marks.prompt_start)
            .expect("first prompt row survived");
        assert_eq!(first.marks.exit_status, Some(0));
    }

    #[test]
    fn prompt_marks_ride_reflow_shrink_then_grow() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x1b\\");
        term.process(b"$ this is a long prompt line");
        term.process(b"\x1b]133;B\x1b\\\n");
        term.process(b"\x1b]133;D;0\x1b\\");

        term.resize(8, 6);
        term.resize(20, 6);

        let prompt_rows: Vec<_> = term
            .pane
            .active
            .grid
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.marks.prompt_start)
            .collect();
        assert_eq!(
            prompt_rows.len(),
            1,
            "exactly one prompt mark after reflow round-trip, got {}: {:#?}",
            prompt_rows.len(),
            prompt_rows
                .iter()
                .map(|(i, r)| (i, r.cells.iter().map(|c| c.as_str()).collect::<String>()))
                .collect::<Vec<_>>()
        );
        assert_eq!(prompt_rows[0].1.marks.exit_status, Some(0));
    }

    #[test]
    fn prompt_marks_do_not_duplicate_on_continuation_rows() {
        let mut term = TestTerm::new(20, 6, 100, 16, 8);
        term.process(b"\x1b]133;A\x1b\\");
        term.process(b"$ a command that will definitely wrap");
        term.process(b"\x1b]133;B\x1b\\\n");

        term.resize(8, 6);

        for i in 0..term.pane.active.grid.rows.len() {
            let is_head = i == 0 || !term.pane.active.grid.rows[i - 1].wrapped;
            if !is_head {
                let row = &term.pane.active.grid.rows[i];
                assert!(
                    !row.marks.prompt_start,
                    "continuation row {i} unexpectedly carries prompt_start"
                );
                assert!(
                    !row.marks.output_start,
                    "continuation row {i} unexpectedly carries output_start"
                );
            }
        }
    }

    #[test]
    fn row_clear_drops_marks() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        emit_prompt(&mut term, "$ cmd", 1, 0);
        term.process(b"\x1b[2J");
        let any_marks = term
            .pane
            .active
            .grid
            .rows
            .iter()
            .rev()
            .take(term.pane.viewport.rows as usize)
            .any(|r| r.marks.prompt_start || r.marks.output_start || r.marks.exit_status.is_some());
        assert!(!any_marks, "ED 2 must drop marks on visible rows");
    }
    #[cfg(unix)]
    #[test]
    fn local_file_uri_preserves_a_non_utf8_directory() {
        use std::os::unix::ffi::OsStrExt;

        let mut term = crate::test_support::TestTerm::new_80x24();
        term.inner.set_shell_prompt_token(Some("directory-token"));
        term.process(
            b"\x1b]7;file://localhost/old\x07\x1b]133;A\x07\x1b]133;B;term41=directory-token\x07",
        );
        term.process(
        b"\x1b]7;file://localhost/work/%FF\x07\x1b]133;A\x07\x1b]133;B;term41=directory-token\x07",
    );
        assert_eq!(
            term.inner
                .local_reported_directory()
                .unwrap()
                .as_os_str()
                .as_bytes(),
            b"/work/\xff"
        );
    }

    #[test]
    fn links_remain_hit_testable_after_command_output_is_archived() {
        let mut term = TestTerm::new(10, 4, 100, 16, 8);
        term.process(
            b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]8;;https://example.com\x07L\x1b]8;;\x07",
        );
        let find_link = |term: &TestTerm| {
            (0..term.pane.viewport.rows).find(|&row| {
                crate::view::rendered_hyperlink_at(
                    &term.pane.active,
                    &term.pane.viewport,
                    term.viewport_offset(),
                    &term.pane.hyperlinks,
                    row,
                    0,
                ) == Some("https://example.com")
            })
        };
        assert!(find_link(&term).is_some());
        term.process(b"\x1b]133;D;0\x07\x1b]133;A\x07$ ");
        let link_row = find_link(&term).expect("archived output link");
        assert!(
            crate::view::rendered_hyperlink_at(
                &term.pane.active,
                &term.pane.viewport,
                term.viewport_offset(),
                &term.pane.hyperlinks,
                link_row + 1,
                0,
            )
            .is_none()
        );
        assert_eq!(term.pane.active.archive.blocks().len(), 1);
    }
}
