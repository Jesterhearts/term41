use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;
use crossterm::event::MouseButton;
use crossterm::event::MouseEventKind;

use crate::capabilities::CapabilityReport;
use crate::demo::Demo;
use crate::ui;

pub struct App {
    pub(crate) hit_targets: ui::HitTargets,
    demos: Vec<Demo>,
    selected: usize,
    capabilities: CapabilityReport,
    capability_scroll: u16,
    capability_scroll_limit: u16,
    status: String,
    should_quit: bool,
}

pub enum AppCommand {
    None,
    Redraw,
    Quit,
    RunSelected,
    Reprobe,
}

impl App {
    pub fn new(
        demos: Vec<Demo>,
        capabilities: CapabilityReport,
    ) -> Self {
        Self {
            hit_targets: ui::HitTargets::default(),
            demos,
            selected: 0,
            capabilities,
            capability_scroll: 0,
            capability_scroll_limit: 0,
            status: String::from("Enter run | PgUp/PgDn capabilities | r reprobe | q quit"),
            should_quit: false,
        }
    }

    pub fn demos(&self) -> &[Demo] {
        &self.demos
    }

    pub fn selected_demo(&self) -> &Demo {
        &self.demos[self.selected]
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn capabilities(&self) -> &CapabilityReport {
        &self.capabilities
    }

    pub fn set_capabilities(
        &mut self,
        capabilities: CapabilityReport,
    ) {
        self.capabilities = capabilities;
        self.capability_scroll = 0;
        self.status = String::from("Reprobed terminal capabilities.");
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn update_capability_scroll_limit(
        &mut self,
        limit: u16,
    ) -> u16 {
        self.capability_scroll_limit = limit;
        self.capability_scroll = self.capability_scroll.min(limit);
        self.capability_scroll
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn handle_event(
        &mut self,
        event: Event,
    ) -> AppCommand {
        let previous = (self.selected, self.capability_scroll);
        let command = match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => {
                    self.should_quit = true;
                    AppCommand::Quit
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.select_next();
                    AppCommand::None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.select_prev();
                    AppCommand::None
                }
                KeyCode::Home => {
                    self.selected = 0;
                    AppCommand::None
                }
                KeyCode::End => {
                    self.selected = self.demos.len().saturating_sub(1);
                    AppCommand::None
                }
                KeyCode::PageUp => {
                    self.capability_scroll = self.capability_scroll.saturating_sub(4);
                    AppCommand::None
                }
                KeyCode::PageDown => {
                    self.scroll_capabilities_down(4);
                    AppCommand::None
                }
                KeyCode::Enter | KeyCode::Char(' ') => AppCommand::RunSelected,
                KeyCode::Char('r') => AppCommand::Reprobe,
                _ => AppCommand::None,
            },
            Event::Mouse(mouse) => self.handle_mouse(mouse.kind, mouse.column, mouse.row),
            Event::Resize(_, _) => AppCommand::Redraw,
            _ => AppCommand::None,
        };
        match command {
            AppCommand::None if previous != (self.selected, self.capability_scroll) => {
                AppCommand::Redraw
            }
            _ => command,
        }
    }

    fn handle_mouse(
        &mut self,
        kind: MouseEventKind,
        column: u16,
        row: u16,
    ) -> AppCommand {
        let targets = &self.hit_targets;
        match kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if ui::point_in_rect(column, row, targets.run_button) {
                    return AppCommand::RunSelected;
                }
                if ui::point_in_rect(column, row, targets.reprobe_button) {
                    return AppCommand::Reprobe;
                }
                if let Some(index) = ui::hit_test_demo_list(targets, column, row, self.demos.len())
                {
                    self.selected = index;
                }
                AppCommand::None
            }
            MouseEventKind::ScrollDown => {
                if ui::point_in_rect(column, row, targets.menu) {
                    self.select_next();
                } else if ui::point_in_rect(column, row, targets.controls) {
                    self.scroll_capabilities_down(1);
                }
                AppCommand::None
            }
            MouseEventKind::ScrollUp => {
                if ui::point_in_rect(column, row, targets.menu) {
                    self.select_prev();
                } else if ui::point_in_rect(column, row, targets.controls) {
                    self.capability_scroll = self.capability_scroll.saturating_sub(1);
                }
                AppCommand::None
            }
            _ => AppCommand::None,
        }
    }

    fn scroll_capabilities_down(
        &mut self,
        lines: u16,
    ) {
        self.capability_scroll = self
            .capability_scroll
            .saturating_add(lines)
            .min(self.capability_scroll_limit);
    }

    fn select_next(&mut self) {
        self.selected = (self.selected + 1) % self.demos.len();
    }

    fn select_prev(&mut self) {
        self.selected = if self.selected == 0 {
            self.demos.len().saturating_sub(1)
        } else {
            self.selected - 1
        };
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    #[test]
    fn only_menu_changes_request_a_redraw() {
        let mut app = App::new(
            crate::demo::catalog(),
            crate::capabilities::fallback_report(),
        );
        app.update_capability_scroll_limit(3);
        let mut press = |code| app.handle_event(Event::Key(KeyEvent::from(code)));

        assert!(matches!(press(KeyCode::Home), AppCommand::None));
        assert!(matches!(press(KeyCode::PageUp), AppCommand::None));
        assert!(matches!(press(KeyCode::PageDown), AppCommand::Redraw));
        assert!(matches!(press(KeyCode::PageDown), AppCommand::None));
        assert!(matches!(press(KeyCode::Down), AppCommand::Redraw));
        assert!(matches!(press(KeyCode::Char('x')), AppCommand::None));
        assert!(matches!(
            app.handle_event(Event::Resize(100, 30)),
            AppCommand::Redraw
        ));
    }

    #[test]
    fn terminal_capabilities_fit_at_eighty_columns() {
        let capabilities =
            crate::capabilities::parse_da1_reply(b"\x1b[?64;4;7;8;21;22;28;29c").unwrap();
        let mut app = App::new(crate::demo::catalog(), capabilities);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let rows: Vec<_> = terminal
            .backend()
            .buffer()
            .content()
            .chunks(80)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect();
        let detail = rows[..23]
            .iter()
            .map(|row| row.chars().skip(28).take(51).collect::<String>())
            .collect::<Vec<_>>()
            .join(" ");
        let detail = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        for label in [
            "Sixel graphics",
            "User-defined keys",
            "Horizontal",
            "ANSI color",
            "Rectangular",
            "ANSI text locator",
        ] {
            assert!(detail.contains(label), "missing {label} in {detail}");
        }
        assert!(!rows[23].trim_end().ends_with('|'));
    }

    #[test]
    fn buttons_and_scrolled_menu_hit_the_rendered_targets() {
        let mut app = App::new(
            crate::demo::catalog(),
            crate::capabilities::fallback_report(),
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let button = app.hit_targets.run_button;
        assert!(matches!(
            app.handle_mouse(
                MouseEventKind::Down(MouseButton::Left),
                button.x + 1,
                button.y + 1
            ),
            AppCommand::RunSelected
        ));
        let button = app.hit_targets.reprobe_button;
        assert!(matches!(
            app.handle_mouse(
                MouseEventKind::Down(MouseButton::Left),
                button.x + 1,
                button.y + 1
            ),
            AppCommand::Reprobe
        ));
        assert_eq!(app.selected_index(), 0);

        app.handle_event(Event::Key(KeyEvent::from(KeyCode::End)));
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let first = app.hit_targets.first_demo;
        assert!(first > 0);
        let menu = app.hit_targets.menu;
        app.handle_mouse(MouseEventKind::Down(MouseButton::Left), menu.x, menu.y + 1);
        assert_eq!(app.selected_index(), first);
    }
}
