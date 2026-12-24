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

    let mut redraw = true;
    while !app.should_quit() {
        if std::mem::take(&mut redraw) {
            session
                .terminal_mut()
                .draw(|frame| ui::draw(frame, &mut app))?;
        }
        let Some(event) = session.poll_event(Duration::from_millis(100))? else {
            continue;
        };
        match app.handle_event(event) {
            AppCommand::None | AppCommand::Quit => {}
            AppCommand::Redraw => redraw = true,
            AppCommand::RunSelected => {
                session.run_demo(app.selected_demo(), app.capabilities(), disposable)?;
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
