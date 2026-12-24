use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use ratatui::Frame;
use ratatui::layout::Constraint;
use ratatui::layout::Direction;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Block;
use ratatui::widgets::Borders;
use ratatui::widgets::Clear;
use ratatui::widgets::List;
use ratatui::widgets::ListItem;
use ratatui::widgets::ListState;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::app::AppAction;
use crate::capabilities;

struct Regions {
    pub menu: Rect,
    pub detail: Rect,
    pub controls: Rect,
    pub status: Rect,
    pub run_button: Rect,
    pub reprobe_button: Rect,
}

#[derive(Default)]
pub(crate) struct UiLayout {
    hit_targets: HitTargets,
    first_demo: usize,
    demo_count: usize,
    pub(crate) capability_scroll_limit: u16,
}

#[derive(Default)]
struct HitTargets {
    menu: Rect,
    run_button: Rect,
    reprobe_button: Rect,
    controls: Rect,
}

const DEMO_HEIGHT: u16 = 2;

pub fn draw(
    frame: &mut Frame<'_>,
    app: &App,
    ui_layout: &mut UiLayout,
) {
    let regions = layout_regions(frame.area());
    frame.render_widget(Clear, frame.area());

    let list_items: Vec<_> = app
        .demos()
        .iter()
        .map(|demo| {
            ListItem::new(vec![
                Line::from(Span::styled(
                    demo.title,
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                Line::from(Span::styled(
                    demo.summary,
                    Style::default().fg(Color::DarkGray),
                )),
            ])
        })
        .collect();
    let menu = Block::default().title("Feature Menu").borders(Borders::ALL);
    let inner = menu.inner(regions.menu);
    let list = List::new(list_items)
        .block(menu)
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    let mut list_state = ListState::default()
        .with_offset(ui_layout.first_demo)
        .with_selected(app.selected_demo().map(|_| app.selected_index()));
    frame.render_stateful_widget(list, regions.menu, &mut list_state);
    ui_layout.first_demo = list_state.offset();
    ui_layout.demo_count = app.demos().len();
    ui_layout.hit_targets = HitTargets {
        menu: inner,
        run_button: regions.run_button,
        reprobe_button: regions.reprobe_button,
        controls: regions.controls,
    };

    let detail = match app.selected_demo() {
        Some(selected) => vec![
            Line::from(Span::styled(
                selected.title,
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::default(),
            Line::from(selected.summary),
            Line::default(),
            Line::from(selected.detail),
            Line::default(),
            Line::from("Controls:"),
            Line::from("  Enter / Space  Run selected demo"),
            Line::from("  r              Reprobe DA1"),
            Line::from("  q / Esc        Quit"),
            Line::from("  Mouse          Select demos / click buttons / scroll menu"),
            Line::default(),
            Line::from("Demos suspend the TUI, emit escape sequences directly to the terminal,"),
            Line::from("then return here when you press a key."),
        ],
        None => vec![Line::from("No demos available.")],
    };
    let detail = Paragraph::new(detail)
        .block(Block::default().title("Demo Detail").borders(Borders::ALL))
        .wrap(Wrap { trim: false });
    frame.render_widget(detail, regions.detail);

    frame.render_widget(button(" Run Demo ", true), regions.run_button);
    frame.render_widget(button(" Reprobe ", false), regions.reprobe_button);

    let caps = capabilities::describe(app.capabilities());
    let caps_lines: Vec<_> = caps.into_iter().map(Line::from).collect();
    let controls = Paragraph::new(caps_lines)
        .block(
            Block::default()
                .title("Current Capability Probe")
                .borders(Borders::ALL),
        )
        .wrap(Wrap { trim: false });
    let max_scroll = controls
        .line_count(regions.controls.width)
        .saturating_sub(usize::from(regions.controls.height));
    ui_layout.capability_scroll_limit = u16::try_from(max_scroll).unwrap_or(u16::MAX);
    let scroll = app
        .capability_scroll()
        .min(ui_layout.capability_scroll_limit);
    frame.render_widget(controls.scroll((scroll, 0)), regions.controls);

    let mut status = app.status().to_owned();
    let remaining = usize::from(regions.status.width).saturating_sub(status.width() + 4);
    if remaining >= "DA1 VT300-L3".len() {
        status.push_str("    ");
        status.push_str(&capabilities::format_status(app.capabilities(), remaining));
    }
    let status = Paragraph::new(status)
        .style(Style::default().bg(Color::DarkGray).fg(Color::White))
        .block(Block::default());
    frame.render_widget(status, regions.status);
}

fn layout_regions(area: Rect) -> Regions {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(10), Constraint::Length(1)])
        .split(area);
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
        .split(outer[0]);
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(6),
            Constraint::Length(3),
            Constraint::Length(10),
        ])
        .split(body[1]);
    let buttons = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(14),
            Constraint::Length(14),
            Constraint::Min(0),
        ])
        .split(right[1]);

    Regions {
        menu: body[0],
        detail: right[0],
        controls: right[2],
        status: outer[1],
        run_button: buttons[0],
        reprobe_button: buttons[1],
    }
}

pub(crate) fn hit_test(
    layout: &UiLayout,
    mouse: MouseEvent,
) -> Option<AppAction> {
    let targets = &layout.hit_targets;
    let contains = |rect| point_in_rect(mouse.column, mouse.row, rect);
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) if contains(targets.run_button) => {
            Some(AppAction::RunSelected)
        }
        MouseEventKind::Down(MouseButton::Left) if contains(targets.reprobe_button) => {
            Some(AppAction::Reprobe)
        }
        MouseEventKind::Down(MouseButton::Left) if contains(targets.menu) => {
            let offset = (mouse.row - targets.menu.y) / DEMO_HEIGHT;
            let index = layout.first_demo + usize::from(offset);
            (offset < targets.menu.height / DEMO_HEIGHT && index < layout.demo_count)
                .then_some(AppAction::Select(index))
        }
        MouseEventKind::ScrollDown if contains(targets.menu) => Some(AppAction::SelectNext),
        MouseEventKind::ScrollUp if contains(targets.menu) => Some(AppAction::SelectPrevious),
        MouseEventKind::ScrollDown if contains(targets.controls) => Some(AppAction::ScrollDown(1)),
        MouseEventKind::ScrollUp if contains(targets.controls) => Some(AppAction::ScrollUp(1)),
        _ => None,
    }
}

fn point_in_rect(
    x: u16,
    y: u16,
    rect: Rect,
) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

fn button(
    label: &str,
    primary: bool,
) -> Paragraph<'static> {
    let style = if primary {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    };
    Paragraph::new(label.to_string())
        .style(style)
        .block(Block::default().borders(Borders::ALL))
        .centered()
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyModifiers;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::AppCommand;

    #[test]
    fn terminal_capabilities_fit_at_eighty_columns() {
        let capabilities =
            crate::capabilities::parse_da1_reply(b"\x1b[?64;4;7;8;21;22;28;29c").unwrap();
        let app = App::new(crate::demo::catalog(), capabilities);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, &mut UiLayout::default()))
            .unwrap();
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
        let mut layout = UiLayout::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let click = |column, row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        terminal
            .draw(|frame| draw(frame, &app, &mut layout))
            .unwrap();
        let run = layout.hit_targets.run_button;
        let reprobe = layout.hit_targets.reprobe_button;
        assert_eq!(
            hit_test(&layout, click(run.x + 1, run.y + 1)),
            Some(AppAction::RunSelected)
        );
        assert_eq!(
            hit_test(&layout, click(reprobe.x + 1, reprobe.y + 1)),
            Some(AppAction::Reprobe)
        );
        assert_eq!(app.selected_index(), 0);

        app.apply_action(
            AppAction::Select(app.demos().len() - 1),
            layout.capability_scroll_limit,
        );
        terminal
            .draw(|frame| draw(frame, &app, &mut layout))
            .unwrap();
        let first = layout.first_demo;
        assert!(first > 0);
        let menu = layout.hit_targets.menu;
        let action = hit_test(&layout, click(menu.x, menu.y + 1)).unwrap();
        app.apply_action(action, layout.capability_scroll_limit);
        assert_eq!(app.selected_index(), first);
    }

    #[test]
    fn an_empty_menu_can_draw_and_ignores_demo_navigation() {
        let mut app = App::new(vec![], crate::capabilities::fallback_report());
        let mut layout = UiLayout::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, &mut layout))
            .unwrap();
        for action in [
            AppAction::SelectNext,
            AppAction::SelectPrevious,
            AppAction::RunSelected,
        ] {
            assert!(matches!(
                app.apply_action(action, layout.capability_scroll_limit),
                AppCommand::None
            ));
        }
        assert!(app.selected_demo().is_none());
    }
}
