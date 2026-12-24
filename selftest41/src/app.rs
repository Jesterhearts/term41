use crossterm::event::Event;
use crossterm::event::KeyCode;
use crossterm::event::KeyEventKind;

use crate::capabilities::CapabilityReport;
use crate::demo::Demo;

pub struct App {
    demos: Vec<Demo>,
    selected: usize,
    capabilities: CapabilityReport,
    capability_scroll: u16,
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

#[derive(Debug, PartialEq, Eq)]
pub enum AppAction {
    Select(usize),
    SelectNext,
    SelectPrevious,
    ScrollUp(u16),
    ScrollDown(u16),
    RunSelected,
    Reprobe,
}

impl App {
    pub fn new(
        demos: Vec<Demo>,
        capabilities: CapabilityReport,
    ) -> Self {
        Self {
            demos,
            selected: 0,
            capabilities,
            capability_scroll: 0,
            status: String::from("Enter run | PgUp/PgDn capabilities | r reprobe | q quit"),
            should_quit: false,
        }
    }

    pub fn demos(&self) -> &[Demo] {
        &self.demos
    }

    pub fn selected_demo(&self) -> Option<&Demo> {
        self.demos.get(self.selected)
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

    pub fn capability_scroll(&self) -> u16 {
        self.capability_scroll
    }

    pub fn clamp_capability_scroll(
        &mut self,
        limit: u16,
    ) {
        self.capability_scroll = self.capability_scroll.min(limit);
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn handle_event(
        &mut self,
        event: Event,
        scroll_limit: u16,
    ) -> AppCommand {
        let action = match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => {
                    self.should_quit = true;
                    return AppCommand::Quit;
                }
                KeyCode::Down | KeyCode::Char('j') => AppAction::SelectNext,
                KeyCode::Up | KeyCode::Char('k') => AppAction::SelectPrevious,
                KeyCode::Home => AppAction::Select(0),
                KeyCode::End => AppAction::Select(self.demos.len().saturating_sub(1)),
                KeyCode::PageUp => AppAction::ScrollUp(4),
                KeyCode::PageDown => AppAction::ScrollDown(4),
                KeyCode::Enter | KeyCode::Char(' ') => AppAction::RunSelected,
                KeyCode::Char('r') => AppAction::Reprobe,
                _ => return AppCommand::None,
            },
            Event::Resize(_, _) => return AppCommand::Redraw,
            _ => return AppCommand::None,
        };
        self.apply_action(action, scroll_limit)
    }

    pub fn apply_action(
        &mut self,
        action: AppAction,
        scroll_limit: u16,
    ) -> AppCommand {
        let previous = (self.selected, self.capability_scroll);
        match action {
            AppAction::Select(index) if index < self.demos.len() => self.selected = index,
            AppAction::Select(_) => {}
            AppAction::SelectNext => self.select_next(),
            AppAction::SelectPrevious => self.select_prev(),
            AppAction::ScrollDown(lines) => {
                self.capability_scroll = self
                    .capability_scroll
                    .saturating_add(lines)
                    .min(scroll_limit);
            }
            AppAction::ScrollUp(lines) => {
                self.capability_scroll = self.capability_scroll.saturating_sub(lines);
            }
            AppAction::RunSelected if self.selected_demo().is_some() => {
                return AppCommand::RunSelected;
            }
            AppAction::RunSelected => {}
            AppAction::Reprobe => return AppCommand::Reprobe,
        }
        if previous == (self.selected, self.capability_scroll) {
            AppCommand::None
        } else {
            AppCommand::Redraw
        }
    }

    fn select_next(&mut self) {
        if !self.demos.is_empty() {
            self.selected = (self.selected + 1) % self.demos.len();
        }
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

    use super::*;

    #[test]
    fn only_menu_changes_request_a_redraw() {
        let mut app = App::new(
            crate::demo::catalog(),
            crate::capabilities::fallback_report(),
        );
        let mut press = |code| app.handle_event(Event::Key(KeyEvent::from(code)), 3);

        assert!(matches!(press(KeyCode::Home), AppCommand::None));
        assert!(matches!(press(KeyCode::PageUp), AppCommand::None));
        assert!(matches!(press(KeyCode::PageDown), AppCommand::Redraw));
        assert!(matches!(press(KeyCode::PageDown), AppCommand::None));
        assert!(matches!(press(KeyCode::Down), AppCommand::Redraw));
        assert!(matches!(press(KeyCode::Char('x')), AppCommand::None));
        assert!(matches!(
            app.handle_event(Event::Resize(100, 30), 3),
            AppCommand::Redraw
        ));
    }
}
