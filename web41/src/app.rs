use std::time::Duration;

use config41::Config;
use config41::PermissionPolicy;
use font41::FontSystem;
use renderer_sw41::Painter;
use terminal41::HostInput;
use terminal41::HostMouse;
use terminal41::KeyboardModes;
use terminal41::MouseButton;
use terminal41::MouseEventKind;
use terminal41::MouseModifiers;
use terminal41::Terminal;
use terminal41::TerminalEffects;
use terminal41::TerminalProcessor;
use terminal41::selection;
use terminal41::selection::SelectionMode;
use terminal41::snapshot_at;
use utils41::Instant;
#[path = "fixture.rs"]
mod fixture;

const COMMANDS: [&str; 9] = [
    "help",
    "colors",
    "graphics",
    "animation",
    "unicode",
    "mouse",
    "query",
    "selftest",
    "clear",
];
const PROMPT: &str = "\x1b[38;2;109;219;184m>\x1b[0m ";
const CLEAR_PROMPT: &str = "\r\x1b[2K";
const EXIT: &str = "\x1b[2mEscape returns to the prompt.\x1b[0m\r\n\r\n";
#[derive(Default)]
enum Mode {
    #[default]
    Prompt,
    Static,
    Mouse,
    Query(Instant),
    Animation {
        next: Instant,
        frame: usize,
    },
}

pub struct App {
    config: Config,
    terminal: Terminal,
    processor: TerminalProcessor,
    painter: Painter,
    pixels: Vec<u32>,
    width: u32,
    height: u32,
    mode: Mode,
    line: String,
    history: Vec<String>,
    history_at: usize,
    status: String,
    scale: f32,
}
fn terminal(
    config: &Config,
    cols: u32,
    rows: u32,
    fonts: &FontSystem,
) -> Terminal {
    let mut term = Terminal::with_clipboard(
        cols,
        rows,
        config.scrollback_lines,
        config.status_line,
        config.feature_permissions.clone(),
        config.limits,
        fonts.cell_height(),
        fonts.cell_width(),
        config.palette.clone(),
        clip41::Clipboard::in_memory(),
    );
    term.apply_settings(config.into());
    term
}
impl App {
    #[cfg(test)]
    fn new(now: Instant) -> Result<Self, &'static str> {
        Self::with_scale(now, 1.0)
    }

    pub fn with_scale(
        now: Instant,
        scale: f32,
    ) -> Result<Self, &'static str> {
        let mut config = Config::parse_embedded(
            "scrollback_lines=256\ncursor_blink=false\nfont_size=18",
            vec![],
        )
        .map_err(|_| "invalid embedded settings")?;
        config.feature_permissions.clipboard.read = PermissionPolicy::Deny;
        config.feature_permissions.clipboard.write = PermissionPolicy::Deny;
        config.feature_permissions.kitty_graphics_files = PermissionPolicy::Deny;
        config.feature_permissions.host_resize = false;
        config.limits.inline_graphics_payload_bytes = 65536;
        config.limits.inline_graphics_decoded_bytes = 4 * 1024 * 1024;
        let scale = scale.clamp(0.75, 3.0);
        let fonts = FontSystem::embedded(config.font_size * scale, 1);
        let mut app = Self {
            width: 80 * fonts.cell_width(),
            height: 24 * fonts.cell_height(),
            terminal: terminal(&config, 80, 24, &fonts),
            painter: Painter::terminal(fonts, now),
            config,
            processor: TerminalProcessor::new(),
            pixels: vec![],
            mode: Mode::Prompt,
            line: String::new(),
            history: vec![],
            history_at: 0,
            status: "prompt".into(),
            scale,
        };
        let reply = app.output(fixture::INPUT, now);
        if !fixture::matches(&snapshot_at(&mut app.terminal, now), &reply) {
            return Err("VT startup check failed");
        }
        app.output(
            format!("    Local terminal demos\r\n\r\nType help to list commands.\r\n\r\n{PROMPT}")
                .as_bytes(),
            now,
        );
        Ok(app)
    }

    fn effects(
        &mut self,
        mut effects: TerminalEffects,
        now: Instant,
    ) -> Vec<u8> {
        for request in std::mem::take(&mut effects.kitty_file_requests) {
            let denied = self.terminal.deny_kitty_file_request(request);
            self.terminal
                .append_pty_replies(&mut effects, denied.host_bytes)
        }
        // The host owns geometry. Input reads modes and cell dimensions
        // directly on every event.
        let TerminalEffects {
            mut host_bytes,
            clipboard_replies,
            clipboard_requests,
            kitty_file_requests: _,
            kitty_file_denials: _,
            bell,
            input_context_changed: _,
            pane_input_mirror_changed: _,
            view_input_mirror_changed: _,
            text_area_changed: _,
            resize_request: _,
            notification: _,
            kitty_notifications: _,
            pointer_changed: _,
            command_finished: _,
            iterm_downloads: _,
            dropped_iterm_downloads: _,
            emoji_compatibility_mode: _,
        } = effects;
        for reply in clipboard_replies {
            if let Ok(bytes) = reply.into_unguarded() {
                host_bytes.extend(bytes)
            }
        }
        // Dropping an approval cancels its sender. The next tick releases
        // deferred replies.
        drop(clipboard_requests);

        if bell {
            self.painter.bell(now)
        }
        host_bytes
    }

    fn output(
        &mut self,
        bytes: &[u8],
        now: Instant,
    ) -> Vec<u8> {
        // Only fixed samples and bounded, printable prompt lines reach the
        // parser.
        assert!(bytes.len() <= 16384);
        let effects = self.processor.process_bytes(&mut self.terminal, bytes);
        self.effects(effects, now)
    }

    pub fn mouse_active(&self) -> bool {
        matches!(self.mode, Mode::Mouse)
    }

    fn fresh(&mut self) {
        self.terminal = terminal(
            &self.config,
            self.width / self.terminal.cell_width(),
            self.height / self.terminal.cell_height(),
            self.painter.fonts(),
        );
        self.processor = TerminalProcessor::new();
        self.painter.invalidate();
        self.mode = Mode::Prompt;
        self.status = "prompt".into();
        self.line.clear();
        self.history_at = self.history.len();
    }

    fn prompt(
        &mut self,
        now: Instant,
    ) {
        // Keep editing on one row so erasing the line never leaves old text
        // above the cursor. UTF-8 byte length bounds the displayed cell count.
        let cols = self.terminal.viewport().cols as usize;
        let room = cols.saturating_sub(2);
        let start = self
            .line
            .ceil_char_boundary(self.line.len().saturating_sub(room));
        let prefix = if cols > 2 { PROMPT } else { ">" };
        let visible = &self.line[start..];
        self.output(format!("{CLEAR_PROMPT}{prefix}{visible}").as_bytes(), now);
    }

    pub fn input(
        &mut self,
        bytes: &[u8],
        now: Instant,
    ) {
        if bytes == b"\x1b" || bytes == b"\x03" {
            self.fresh();
            self.prompt(now);
            return;
        }
        if !matches!(self.mode, Mode::Prompt) {
            return;
        }
        match bytes {
            b"\x15" => self.line.clear(),
            b"\r" => {
                self.run(now);
                return;
            }
            b"\x7f" | b"\x08" => {
                self.line.pop();
            }
            b"\x1b[A" | b"\x1b[B" => {
                self.history_at = if bytes.ends_with(b"A") {
                    self.history_at.saturating_sub(1)
                } else {
                    (self.history_at + 1).min(self.history.len())
                };
                self.line = self
                    .history
                    .get(self.history_at)
                    .cloned()
                    .unwrap_or_default();
            }
            b"\t" => {
                let mut choices = COMMANDS.iter().filter(|c| c.starts_with(&self.line));
                if let Some(c) = choices.next()
                    && choices.next().is_none()
                {
                    self.line = (*c).into()
                }
            }
            _ => {
                let Ok(text) = std::str::from_utf8(bytes) else {
                    return;
                };
                if bytes.len() > 128 - self.line.len() || text.chars().any(char::is_control) {
                    return;
                }
                self.line.push_str(text)
            }
        }
        self.prompt(now)
    }

    fn run(
        &mut self,
        now: Instant,
    ) {
        let line = std::mem::take(&mut self.line);
        let command = line.trim();
        if !command.is_empty() {
            if self.history.len() == 32 {
                self.history.remove(0);
            }
            self.history.push(command.into());
        }
        self.history_at = self.history.len();
        if command == "clear" {
            self.fresh();
            self.prompt(now);
            return;
        }
        if command == "help" || !COMMANDS.contains(&command) {
            let message = match command {
                "help" => COMMANDS.join("  "),
                "" => String::new(),
                _ => format!("Unknown command: {command}"),
            };
            self.output(format!("\r\n{message}\r\n").as_bytes(), now);
            self.prompt(now);
            return;
        }
        self.fresh();
        self.status = command.into();
        self.mode = Mode::Static;
        self.output(b"\x1b[?1049h\x1b[?25l", now);
        if command != "animation" {
            self.output(EXIT.as_bytes(), now);
        }
        match command {
            "colors" => {
                let mut sample = vec![];
                demos41::run_sgr_demo(&mut sample).unwrap();
                self.output(&sample, now);
            }
            "graphics" => {
                self.output(demos41::SIXEL_SAMPLE.as_bytes(), now);
            }
            "animation" => {
                self.mode = Mode::Animation {
                    next: now,
                    frame: 0,
                }
            }
            "unicode" => {
                self.output("Unicode\r\n\r\nΚαλημέρα   Привет   こんにちは\r\nA\u{308}   e\u{301}   ┌─┬─┐   ░▒▓█".as_bytes(),now);
            }
            "mouse" => {
                self.mode = Mode::Mouse;
                self.output(b"Move or click here to see SGR mouse reports.\x1b[?1003h\x1b[?1006h\x1b[?2004h",now);
            }
            "selftest" => {
                self.status = self.selftest(now);
                self.output(self.status.clone().as_bytes(), now);
            }
            "query" => {
                self.mode = Mode::Query(now + Duration::from_secs(1));
                let bytes = self.output(demos41::DA1, now);
                self.reply(&bytes, now);
            }
            _ => unreachable!(),
        }
    }

    fn selftest(
        &self,
        now: Instant,
    ) -> String {
        // Advance a private processor to the parser deadline without
        // blocking the browser.
        let mut check = terminal(&self.config, 80, 24, self.painter.fonts());
        let mut processor = TerminalProcessor::new();
        let effects = processor.process_bytes(&mut check, fixture::INPUT);
        let vt = fixture::matches(&snapshot_at(&mut check, now), &effects.host_bytes);
        processor.process_bytes(&mut check, b"\x1b]2;unfinished");
        let expired = processor.payload_deadline(&check).is_some_and(|end| {
            processor.tick(&mut check, end);
            processor.process_bytes(&mut check, b"tail\x07");
            snapshot_at(&mut check, end).current_title.is_none()
        });
        let image = processor.process_bytes(&mut check, demos41::SIXEL_SAMPLE.as_bytes());
        let decoded = !snapshot_at(&mut check, now).visuals.images.is_empty() && !image.bell;
        if vt && expired && decoded {
            "PASS: SGR, cursor reply, parser expiry, SIXEL"
        } else {
            "FAIL: terminal self-test"
        }
        .into()
    }

    fn reply(
        &mut self,
        bytes: &[u8],
        now: Instant,
    ) {
        if matches!(self.mode, Mode::Query(_))
            && let Some(report) = demos41::capabilities::parse_da1_reply(bytes)
        {
            let message = demos41::capabilities::format_status(&report, 78);
            self.status = message.clone();
            self.mode = Mode::Static;
            self.output(message.as_bytes(), now);
        }
    }

    pub fn host(
        &mut self,
        input: HostInput,
        now: Instant,
    ) {
        let report = terminal41::apply_host_input(&mut self.terminal, input);
        if matches!(self.mode, Mode::Mouse) && !report.host_bytes.is_empty() {
            let message = String::from_utf8_lossy(&report.host_bytes)
                .escape_default()
                .to_string();
            self.status = message.clone();
            self.output(format!("\x1b[5;1H\x1b[2K{message}").as_bytes(), now);
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let term = &self.terminal;
        selection::selection_text(term.selection(), term.active())
    }

    pub fn has_selection(&self) -> bool {
        self.terminal.selection().is_some_and(|s| !s.is_empty())
    }

    // A zero click count extends the original drag, including reverse drags.
    pub fn select(
        &mut self,
        x: u32,
        y: u32,
        clicks: u32,
        extend: bool,
        rectangular: bool,
    ) -> bool {
        let (col, row) = self.pixel_to_cell(x, y);
        let term = &mut self.terminal;
        let screen = term.active();
        let viewport = term.viewport();
        let offset = term.viewport_offset();
        let next = if clicks == 0 || (extend && term.selection().is_some()) {
            let Some(current) = term.selection() else {
                return false;
            };
            let anchor =
                extend.then(|| selection::restart_document_selection(current, screen, rectangular));
            let current = anchor.as_ref().unwrap_or(current);
            let Some(next) =
                selection::extend_rendered_selection(current, screen, viewport, offset, col, row)
            else {
                return false;
            };
            Some(next)
        } else {
            let mode = if rectangular {
                SelectionMode::Block
            } else {
                match clicks {
                    1 => SelectionMode::Char,
                    2 => SelectionMode::Word,
                    _ => SelectionMode::Line,
                }
            };
            selection::start_rendered_selection(screen, viewport, offset, col, row, mode)
        };
        if next.as_ref() == term.selection() {
            return false;
        }
        term.set_selection(next);
        true
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn keyboard_modes(&self) -> KeyboardModes {
        self.terminal.keyboard_modes()
    }

    pub fn set_hidden(
        &mut self,
        hidden: bool,
    ) {
        self.terminal.set_view_hidden(hidden);
    }

    fn pixel_to_cell(
        &self,
        x: u32,
        y: u32,
    ) -> (u32, u32) {
        (
            x / self.terminal.cell_width(),
            y / self.terminal.cell_height(),
        )
    }

    pub fn pointer(
        &mut self,
        kind: MouseEventKind,
        button: MouseButton,
        (x, y): (u32, u32),
        mods: MouseModifiers,
        now: Instant,
    ) {
        if !self.mouse_active() || x >= self.width || y >= self.height {
            return;
        }
        let (col, row) = self.pixel_to_cell(x, y);
        self.host(
            HostInput::Mouse(HostMouse {
                kind,
                button,
                col,
                row,
                pixel_x: x,
                pixel_y: y,
                mods,
            }),
            now,
        );
    }

    pub fn resize(
        &mut self,
        w: u32,
        h: u32,
        scale: f32,
        now: Instant,
    ) {
        let scale = scale.clamp(0.75, 3.0);
        if scale != self.scale {
            self.scale = scale;
            self.painter
                .replace_fonts(FontSystem::embedded(self.config.font_size * scale, 1));
        }
        let fonts = self.painter.fonts();
        let (cw, ch) = (fonts.cell_width(), fonts.cell_height());
        // At most 240 x 100 cells and 4096 x 2160 backing pixels.
        let cols = (w.min(4096) / cw).clamp(1, 240);
        let rows = (h.min(2160) / ch).clamp(1, 100);
        let prompt_redraw_at = (matches!(self.mode, Mode::Prompt)
            && cols != self.terminal.viewport().cols)
            .then_some(now);
        if let Some(now) = prompt_redraw_at {
            // Otherwise terminal reflow can split the old input across rows.
            self.output(CLEAR_PROMPT.as_bytes(), now);
        }
        self.width = cw * cols;
        self.height = ch * rows;
        self.terminal.set_cell_dimensions(cw, ch);
        self.terminal.resize(cols, rows);
        if let Some(now) = prompt_redraw_at {
            self.prompt(now);
        }
    }

    pub fn frame(
        &mut self,
        now: Instant,
    ) -> Result<Option<Instant>, &'static str> {
        let (effects, protocol) = self.processor.tick(&mut self.terminal, now);
        let bytes = self.effects(effects, now);
        self.reply(&bytes, now);
        let demo = match self.mode {
            Mode::Query(end) if now >= end => {
                self.fresh();
                self.output(b"Query timed out\r\n", now);
                self.prompt(now);
                None
            }
            Mode::Query(end) => Some(end),
            Mode::Animation { next, frame } if now >= next => {
                // Advance only once even if the browser suspended this tab.
                self.output(demos41::ANIMATION[frame], now);
                if frame + 1 == demos41::ANIMATION.len() {
                    self.mode = Mode::Static;
                    None
                } else {
                    let next = now + demos41::STEP_PAUSE;
                    self.mode = Mode::Animation {
                        next,
                        frame: frame + 1,
                    };
                    Some(next)
                }
            }
            Mode::Animation { next, .. } => Some(next),
            _ => None,
        };
        let snap = snapshot_at(&mut self.terminal, now);
        self.pixels.resize((self.width * self.height) as usize, 0);
        if snap.synchronized_update_active {
            return Ok(protocol.into_iter().chain(demo).min());
        }
        let images =
            terminal41::view::crop_visible_images(snap.visuals.images.iter().cloned()).collect();
        let result =
            self.painter
                .paint(&mut self.pixels, self.width, self.height, snap, images, now)?;
        Ok(protocol
            .into_iter()
            .chain(demo)
            .chain(result.next_redraw)
            .min())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_frame_and_buffer_replacement() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        assert!(app.frame(now).unwrap().is_none());
        let first = std::mem::take(&mut app.pixels);
        assert!(first.contains(&0xff5c2f));
        app.frame(now).unwrap();
        assert_eq!(first, app.pixels);
        let snapshot = snapshot_at(&mut app.terminal, now);
        assert!(
            app.painter
                .paint(&mut [], 1, 1, snapshot, vec![], now)
                .is_err()
        );
        app.painter.invalidate();
        app.frame(now).unwrap();
        assert_eq!(first, app.pixels);
        app.output(b"\x1b[2;1Hred", now);
        app.frame(now).unwrap();
        let pitch = (app.width * app.terminal.cell_height()) as usize;
        // Primary screens align the rendered block at the bottom of the
        // viewport.
        let start = first.len() - 5 * pitch;
        assert_eq!(
            &first[start..start + pitch],
            &app.pixels[start..start + pitch]
        );
        assert_ne!(
            &first[start + pitch..start + pitch * 2],
            &app.pixels[start + pitch..start + pitch * 2]
        );
        app.painter.replace_fonts(FontSystem::embedded(16., 1));
        let old = app.pixels.clone();
        app.frame(now).unwrap();
        assert_ne!(old, app.pixels);
    }
    #[test]
    fn split_queries_denials_alt_screen_and_idle_expiry() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        app.fresh();
        app.output(b"A\x1b[", now);
        assert_eq!(
            app.output(b"6n\x1b]52;c;?\x07\x1b[5n", now),
            b"\x1b[1;2R\x1b[0n"
        );
        app.output(b"\x1b[?1049hB\x1b[?1049l", now);
        assert_eq!(snapshot_at(&mut app.terminal, now).rows[0].cells[0], "A");
        app.output(b"\x1b]2;unfinished", now);
        let deadline = app.frame(now).unwrap().unwrap();
        assert_eq!(app.frame(deadline).unwrap(), None);
        app.output(b"end\x07", deadline);
        assert!(
            snapshot_at(&mut app.terminal, deadline)
                .current_title
                .is_none()
        );
        app.output(b"\x1b[?2026h", now);
        let deadline = app.frame(now).unwrap().unwrap();
        assert_eq!(app.frame(deadline).unwrap(), None);
    }
    #[test]
    fn prompt_and_playback() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        for cmd in COMMANDS.into_iter().cycle().take(36) {
            app.input(cmd.as_bytes(), now);
            app.input(b"\r", now);
            let next = app.frame(now).unwrap();
            match cmd {
                "selftest" => assert!(app.status.starts_with("PASS")),
                "query" => assert!(app.status.starts_with("DA1")),
                "animation" => {
                    let pixels = app.pixels.clone();
                    app.frame(next.unwrap()).unwrap();
                    assert_ne!(pixels, app.pixels)
                }
                "graphics" => assert!(
                    !snapshot_at(&mut app.terminal, now)
                        .visuals
                        .images
                        .is_empty()
                ),
                _ => {}
            }
            app.input(b"\x1b", now);
            assert_eq!(app.frame(now).unwrap(), None)
        }
        assert_eq!(app.history.len(), 32);
        app.input(b"\x1b[A", now);
        assert_eq!(app.line, "clear");
        app.input(b"\x1b[B", now);
        app.input(b"col", now);
        app.input(b"\t", now);
        assert_eq!(app.line, "colors");
        app.input(b"\x7f", now);
        assert_eq!(app.line, "color");
        app.mode = Mode::Query(now);
        app.frame(now).unwrap();
        assert!(matches!(app.mode, Mode::Prompt));
    }
    #[test]
    fn long_input_stays_on_one_row_and_rejects_control_sequences() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        let before = snapshot_at(&mut app.terminal, now).cursor;
        app.input("界".repeat(42).as_bytes(), now);
        app.input(b"\x1b[2J", now);
        app.input(b"abc", now);
        assert_eq!(app.line.len(), 126);
        app.input(b"\x15", now);
        assert_eq!(snapshot_at(&mut app.terminal, now).cursor, before);
        assert!(app.line.is_empty());
    }

    #[test]
    fn narrowing_and_clearing_the_prompt_leaves_no_old_input() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        app.fresh();
        app.output(b"Keep\r\n", now);
        let input = "x".repeat(48);
        app.input(input.as_bytes(), now);

        app.resize(9 * app.terminal.cell_width(), app.height, 1., now);
        assert_eq!(app.line, input);
        let narrowed = snapshot_at(&mut app.terminal, now);
        assert_eq!(narrowed.viewport_cols, 9);
        assert!(narrowed.rows.iter().any(|row| {
            row.cells[0] == ">"
                && row.cells[1] == " "
                && row.cells[2..].iter().all(|cell| cell.as_str() == "x")
        }));
        assert_eq!(
            narrowed
                .rows
                .iter()
                .flat_map(|row| row.cells.iter())
                .filter(|cell| cell.as_str() == "x")
                .count(),
            7
        );

        app.input(b"\x15", now);
        let cleared = snapshot_at(&mut app.terminal, now);
        assert!(app.line.is_empty());
        assert!(
            cleared
                .rows
                .iter()
                .all(|row| row.cells.iter().all(|cell| cell.as_str() != "x"))
        );
        assert!(cleared.rows.iter().any(|row| {
            row.cells
                .iter()
                .take(4)
                .map(|cell| cell.as_str())
                .eq(["K", "e", "e", "p"])
        }));
    }

    #[test]
    fn resize_preserves_geometry_and_mouse_reports() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        app.resize(app.width * 2, app.height * 2, 2., now);
        let snap = snapshot_at(&mut app.terminal, now);
        assert_eq!((snap.viewport_cols, snap.viewport_rows), (80, 24));
        app.input(b"mouse", now);
        app.input(b"\r", now);
        assert!(app.mouse_active());
        let cw = app.terminal.cell_width();
        let ch = app.terminal.cell_height();
        let mods = MouseModifiers {
            alt: false,
            ctrl: false,
            shift: false,
        };
        app.pointer(
            MouseEventKind::Press,
            MouseButton::Left,
            (cw * 3 - 1, ch * 4 - 1),
            mods,
            now,
        );
        let status = app.status.clone();
        app.pointer(
            MouseEventKind::Press,
            MouseButton::Right,
            (app.width, 0),
            mods,
            now,
        );
        assert_eq!(app.status, status);
        assert!(app.status().ends_with("[<0;3;4M"));
        let (width, height) = app.size();
        app.set_hidden(true);
        app.set_hidden(false);
        app.frame(now).unwrap();
        assert_eq!(app.pixels().len(), (width * height) as usize);
        app.output(b"\x1b[?1h", now);
        assert!(app.keyboard_modes().app_cursor_keys);
    }

    #[test]
    fn pointer_selection_extends_a_reverse_drag() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        app.fresh();
        app.output(b"\x1b[?1049halpha beta", now);
        let cw = app.terminal.cell_width();
        assert!(!app.has_selection());
        assert!(app.select(8 * cw, 0, 1, false, false));
        assert!(app.select(6 * cw, 0, 0, false, false));
        assert!(app.has_selection());
        assert_eq!(app.selected_text().as_deref(), Some("bet"));
    }

    #[test]
    fn rectangular_pointer_selection_copies_column_slice_and_shift_extends() {
        let now = Instant::now();
        let mut app = App::new(now).unwrap();
        app.fresh();
        app.output(b"\x1b[?1049habcdef\r\n123456\r\nABCDEF", now);
        let cw = app.terminal.cell_width();
        let ch = app.terminal.cell_height();

        assert!(app.select(4 * cw, 0, 1, false, true));
        assert!(app.select(2 * cw, ch, 0, false, false));
        assert_eq!(app.selected_text().as_deref(), Some("cde\n345"));

        // Shift-click without Alt keeps rectangular mode from the top-left
        // corner.
        assert!(app.select(3 * cw, 2 * ch, 1, true, false));
        assert_eq!(app.selected_text().as_deref(), Some("cd\n34\nCD"));
    }
}
