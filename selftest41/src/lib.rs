#![forbid(unsafe_code)]

mod app;
use demos41::capabilities;
mod demo;
use demos41::reply_bytes;
mod terminal_io;
mod termination;
mod ui;

use std::io;
use std::time::Duration;

use app::App;
use app::AppCommand;
use crossterm::event::Event;
pub use demo::Demo;
pub use demo::DemoId;
pub use demo::Live;
pub use demo::LiveId;
pub use demo::catalog;
#[cfg(unix)]
#[doc(hidden)]
pub use termination::sigterm_flag;

/// Run the interactive self-test. Pass `true` to allow terminal resets.
pub fn run(disposable: bool) -> io::Result<()> {
    termination::check()?;
    let mut session = terminal_io::TerminalSession::enter()?;
    let capabilities = session.probe_capabilities()?;
    let mut app = App::new(catalog(), capabilities);

    let mut layout = ui::UiLayout::default();
    let mut redraw = true;
    while !app.should_quit() {
        if std::mem::take(&mut redraw) {
            session
                .terminal_mut()
                .draw(|frame| ui::draw(frame, &app, &mut layout))?;
            app.clamp_capability_scroll(layout.capability_scroll_limit);
        }
        let Some(event) = session.poll_event(Duration::from_millis(100))? else {
            continue;
        };
        let command = match event {
            Event::Mouse(mouse) => ui::hit_test(&layout, mouse)
                .map_or(AppCommand::None, |action| {
                    app.apply_action(action, layout.capability_scroll_limit)
                }),
            event => app.handle_event(event, layout.capability_scroll_limit),
        };
        match command {
            AppCommand::None | AppCommand::Quit => {}
            AppCommand::Redraw => redraw = true,
            AppCommand::RunSelected => {
                if let Some(selected) = app.selected_demo() {
                    session.run_demo(selected, app.capabilities(), disposable)?;
                }
                redraw = true;
            }
            AppCommand::Reprobe => {
                let capabilities = session.probe_capabilities()?;
                app.set_capabilities(capabilities);
                redraw = true;
            }
        }
    }

    Ok(())
}
