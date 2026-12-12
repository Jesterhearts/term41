#![forbid(unsafe_code)]

mod app;
mod capabilities;
mod demo;
mod reply_bytes;
mod terminal_io;
mod termination;
mod ui;

use std::io;
use std::time::Duration;

use app::App;
use app::AppCommand;

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let disposable = match args.next().as_deref() {
        None => false,
        Some(arg) if arg == "--disposable-terminal" && args.next().is_none() => true,
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: selftest41 [--disposable-terminal]",
            ));
        }
    };
    termination::install()?;
    match run(disposable) {
        Err(error) if error.kind() == io::ErrorKind::Interrupted && termination::requested() => {
            Ok(())
        }
        result => result,
    }
}

fn run(disposable: bool) -> io::Result<()> {
    termination::check()?;
    let mut session = terminal_io::TerminalSession::enter()?;
    let capabilities = session.probe_capabilities()?;
    let demos = demo::catalog();
    let mut app = App::new(demos, capabilities);

    while !app.should_quit() {
        session
            .terminal_mut()
            .draw(|frame| ui::draw(frame, &mut app))?;
        let Some(event) = session.poll_event(Duration::from_millis(100))? else {
            continue;
        };
        match app.handle_event(event) {
            AppCommand::None | AppCommand::Quit => {}
            AppCommand::RunSelected => {
                let demo_id = app.selected_demo().id;
                let caps = app.capabilities().clone();
                session.run_demo(demo_id, &caps, disposable)?;
            }
            AppCommand::Reprobe => {
                let capabilities = session.probe_capabilities()?;
                app.set_capabilities(capabilities);
            }
        }
    }

    Ok(())
}
