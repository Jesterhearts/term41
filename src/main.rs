#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]

mod app;
mod command_catalog;
mod file_log;
mod history_runtime;
mod instance;
mod logging;
mod output_recording;
mod perf_ctrl_c;
mod renderer;
mod session;
mod window_host;

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;
#[cfg(feature = "deadlock-detection")]
use std::thread;
#[cfg(feature = "deadlock-detection")]
use std::time::Duration;
use std::time::Instant;

use pty_pipe41::LaunchCommand;
use term41::scripting;
use winit::event_loop::EventLoopProxy;

use crate::app::AppEvent;

#[macro_use]
extern crate log;

static LOG_TOAST_PROXY: OnceLock<EventLoopProxy<AppEvent>> = OnceLock::new();
static PENDING_LOG_TOAST: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

#[derive(Default)]
struct LogToastVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

struct LogToastLayer;

impl tracing::field::Visit for LogToastVisitor {
    fn record_debug(
        &mut self,
        field: &tracing::field::Field,
        value: &dyn fmt::Debug,
    ) {
        let value = clean_log_field_value(format!("{value:?}"));
        if field.name() == "message" {
            self.message = Some(value);
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

impl<S> tracing_subscriber::Layer<S> for LogToastLayer
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let level = *event.metadata().level();
        if !event.metadata().target().eq("term41::user_notification") {
            return;
        }

        let mut visitor = LogToastVisitor::default();
        event.record(&mut visitor);
        let message = log_toast_message(visitor, event.metadata().target());
        enqueue_log_toast(format!("{level}: {message}"));
    }
}

fn clean_log_field_value(value: String) -> String {
    let Some(trimmed) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return value;
    };
    trimmed.to_string()
}

fn log_toast_message(
    visitor: LogToastVisitor,
    target: &str,
) -> String {
    if let Some(message) = visitor.message {
        return message;
    }
    if !visitor.fields.is_empty() {
        return visitor.fields.join(" ");
    }
    target.to_string()
}

fn enqueue_log_toast(mut message: String) {
    let Some(proxy) = LOG_TOAST_PROXY.get() else {
        return;
    };
    message.truncate(message.floor_char_boundary(4096));
    let notify = PENDING_LOG_TOAST.lock().replace(message).is_none();
    if notify && proxy.send_event(AppEvent::LogToast).is_err() {
        PENDING_LOG_TOAST.lock().take();
    }
}

pub(crate) fn install_log_toast_forwarder(proxy: EventLoopProxy<AppEvent>) {
    let _ = LOG_TOAST_PROXY.set(proxy);
}

pub(crate) fn take_log_toast() -> Option<String> {
    PENDING_LOG_TOAST.lock().take()
}

enum LaunchTarget {
    Shell(Option<PathBuf>),
    Command(LaunchCommand),
}

fn terminal_uri(uri: &str) -> Result<LaunchTarget, &'static str> {
    use osc41::directory::DirectoryAction;
    use osc41::directory::parse_file_uri;

    let rest = uri
        .split_once("://")
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("terminal"))
        .map(|(_, rest)| rest)
        .ok_or("expected a terminal:// URI")?;
    if rest.is_empty() || rest.eq_ignore_ascii_case("localhost") {
        return Ok(LaunchTarget::Shell(None));
    }
    if rest.contains(['?', '#']) {
        return Err("terminal:// URIs cannot contain a query or fragment");
    }
    for escape in rest.split('%').skip(1) {
        if !escape
            .as_bytes()
            .get(..2)
            .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit))
        {
            return Err("invalid percent escape in terminal:// URI");
        }
    }
    // Use the same path decoding and platform rules as OSC 7.
    let Some(DirectoryAction::Set {
        path,
        local_uri: true,
    }) = parse_file_uri(format!("file://{rest}").as_bytes())
    else {
        return Err("expected a local absolute directory in terminal:// URI");
    };
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(std::path::Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::Disk(_)))
    {
        return Err("terminal:// requires a local drive path");
    }
    Ok(LaunchTarget::Shell(Some(path)))
}

fn parse_launch_command(args: Vec<OsString>) -> Result<LaunchTarget, &'static str> {
    // Desktop launchers omit %u for menu launches. Never interpret a desktop
    // operand as a program, even if the launcher supplies another URI scheme.
    let uri_args = match args.as_slice() {
        [flag, rest @ ..] if flag == "--terminal-uri" => Some(rest),
        [first, ..]
            if first
                .as_encoded_bytes()
                .get(..b"terminal:".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"terminal:")) =>
        {
            Some(args.as_slice())
        }
        _ => None,
    };
    if let Some(operands) = uri_args {
        return match operands {
            [] => Ok(LaunchTarget::Shell(None)),
            [uri] => terminal_uri(uri.to_str().ok_or("expected a UTF-8 terminal:// URI")?),
            _ => Err("a terminal:// URI must be the only operand"),
        };
    }
    let mut args = args.into_iter().peekable();
    match args.peek().and_then(|arg| arg.to_str()) {
        Some("--cmd") => {
            args.next();
            let command = args
                .next()
                .filter(|command| !command.is_empty() && args.next().is_none())
                .ok_or("--cmd requires exactly one nonempty COMMAND_STRING operand")?;
            #[cfg(windows)]
            let launch = LaunchCommand::Cmd(command);
            #[cfg(unix)]
            let launch = LaunchCommand::Argv(vec!["/bin/sh".into(), "-c".into(), command]);
            return Ok(LaunchTarget::Command(launch));
        }
        Some("--") => {
            args.next();
        }
        _ => {}
    }
    let argv: Vec<_> = args.collect();
    if argv.is_empty() {
        Ok(LaunchTarget::Shell(None))
    } else {
        Ok(LaunchTarget::Command(LaunchCommand::Argv(argv)))
    }
}

#[test]
fn terminal_uri_opens_only_a_shell() {
    for args in [
        vec![],
        vec!["--terminal-uri"],
        vec!["terminal://"],
        vec!["terminal://localhost"],
    ] {
        assert!(matches!(
            parse_launch_command(args.into_iter().map(OsString::from).collect()),
            Ok(LaunchTarget::Shell(None))
        ));
    }
    let (uri, expected) = if cfg!(windows) {
        (
            "TERMINAL://Localhost/C:/two%20words%2520",
            "C:/two words%20",
        )
    } else {
        ("TERMINAL://Localhost/two%20words%2520", "/two words%20")
    };
    for args in [vec![uri], vec!["--terminal-uri", uri]] {
        let LaunchTarget::Shell(Some(path)) =
            parse_launch_command(args.into_iter().map(OsString::from).collect()).unwrap()
        else {
            panic!("expected a shell with a working directory");
        };
        assert_eq!(path, PathBuf::from(expected));
    }
}

#[test]
fn terminal_uri_rejects_invalid_or_ambiguous_launches() {
    for args in [
        &["terminal://remote/tmp"][..],
        &["terminal://user@localhost/tmp"],
        &["terminal:/tmp"],
        &["terminal:///tmp?cmd=id"],
        &["terminal:///tmp#fragment"],
        &["terminal:///tmp/%00"],
        &["terminal:///tmp/%0A"],
        &["terminal:///tmp/%2"],
        &["terminal:///tmp/%zz"],
        &["terminal:///tmp", "id"],
        &["--terminal-uri", "id"],
        &["--terminal-uri", "file:///tmp"],
        &["--terminal-uri", "terminal://", "id"],
    ] {
        assert!(
            parse_launch_command(args.iter().map(OsString::from).collect()).is_err(),
            "{args:?}"
        );
    }
}

#[test]
fn terminal_uri_is_literal_after_a_separator_or_program() {
    for first in ["--", "echo"] {
        let args = [first, "terminal:///tmp"].map(OsString::from);
        let LaunchTarget::Command(LaunchCommand::Argv(argv)) =
            parse_launch_command(args.clone().into()).unwrap()
        else {
            panic!("expected ordinary argv");
        };
        assert_eq!(argv, args[usize::from(first == "--")..]);
    }
}

#[test]
fn ordinary_cli_preserves_argv_after_the_separator() {
    let argv = ["--cmd", r#"C:\Program Files\app.exe"#, "two words", ""];
    let args = ["--"].into_iter().chain(argv).map(OsString::from).collect();
    let LaunchTarget::Command(LaunchCommand::Argv(parsed)) = parse_launch_command(args).unwrap()
    else {
        panic!("expected ordinary argv");
    };
    assert_eq!(parsed, argv.map(OsString::from));
}

#[test]
fn ordinary_cli_does_not_infer_cmd_mode() {
    let argv = ["cmd.exe", "/C", r#"type "source file.txt""#];
    let LaunchTarget::Command(LaunchCommand::Argv(parsed)) =
        parse_launch_command(argv.map(OsString::from).into()).unwrap()
    else {
        panic!("expected ordinary argv");
    };
    assert_eq!(parsed, argv.map(OsString::from));
}

#[test]
fn cmd_cli_preserves_exactly_one_quoted_command_string() {
    let command = r#"".\copy file.cmd" "source file.txt""#;
    let launch = parse_launch_command(["--cmd", command].map(OsString::from).into()).unwrap();
    #[cfg(windows)]
    assert!(
        matches!(launch, LaunchTarget::Command(LaunchCommand::Cmd(parsed)) if parsed == command)
    );
    #[cfg(unix)]
    assert!(
        matches!(launch, LaunchTarget::Command(LaunchCommand::Argv(argv)) if argv == ["/bin/sh", "-c", command].map(OsString::from))
    );
    for args in [
        &["--cmd"][..],
        &["--cmd", ""],
        &["--cmd", "type", "file.txt"],
    ] {
        assert!(parse_launch_command(args.iter().map(OsString::from).collect()).is_err());
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(result) = clip41::run_platform_worker(&args) {
        return result;
    }
    if let Some(result) = scripting::run_script_worker(&args) {
        return result;
    }
    match args.first().and_then(|arg| arg.to_str()) {
        Some("--help" | "-h") => {
            println!(
                "Usage: term41 [--] [COMMAND [ARG ...]]\n       term41 [--terminal-uri] \
                 terminal://[localhost]/PATH\n\nOpen a local directory in the default \
                 shell.\n\nOptions:\n  -h, --help     Show this help\n  -V, --version  Show the \
                 version"
            );
            #[cfg(windows)]
            println!(
                "  --cmd COMMAND_STRING  Run one command string in system cmd.exe in a dedicated \
                 process\n\nEnvironment: TERM41_PROFILE_DIR sets an absolute directory for \
                 configuration, data and logs."
            );
            #[cfg(unix)]
            println!(
                "  --cmd COMMAND_STRING  Run one command string with /bin/sh -c in a dedicated \
                 process"
            );
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-V") => {
            println!("term41 {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let target = match parse_launch_command(args) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("term41: {error}");
            return ExitCode::FAILURE;
        }
    };
    // Capture the process mask before startup can create any background
    // threads. The broker must never change its own mask for another launch.
    #[cfg(unix)]
    let umask = {
        let mask = rustix::process::umask(
            rustix::fs::Mode::RWXU | rustix::fs::Mode::RWXG | rustix::fs::Mode::RWXO,
        );
        rustix::process::umask(mask);
        Some((mask.bits() & 0o777) as u16)
    };
    #[cfg(not(unix))]
    let umask = None;
    run_launch(Instant::now(), target, umask).unwrap_or_else(|error| {
        eprintln!("Failed to launch term41: {error}");
        ExitCode::FAILURE
    })
}

fn remove_legacy_startup_background() {
    if let Some(path) = config41::data_dir_path().map(|dir| dir.join("startup_background_.png")) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("Could not remove the old startup background: {error}"),
        }
    }
}

fn start_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::fmt::format::FmtSpan;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let (file_writer, log_guard) = file_log::open().unzip();
    tracing_subscriber::registry()
        .with(logging::filter_layer())
        .with(file_writer.map(|writer| {
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer)
                .with_span_events(FmtSpan::CLOSE)
        }))
        .with(tracing_subscriber::fmt::layer().with_span_events(FmtSpan::CLOSE))
        .with(LogToastLayer)
        .init();
    #[cfg(target_os = "linux")]
    window_host::enable_download_picker_diagnostics();

    log_guard
}

fn run_launch(
    start_time: Instant,
    target: LaunchTarget,
    umask: Option<u16>,
) -> std::io::Result<ExitCode> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_DEFAULT_DIRS;
        use windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories;

        if unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) } == 0 {
            let error = std::io::Error::last_os_error();
            return Err(std::io::Error::other(format!(
                "could not restrict the Windows DLL search path: {error}"
            )));
        }
    }

    let (directory, command) = match target {
        LaunchTarget::Shell(directory) => (directory, None),
        LaunchTarget::Command(command) => (None, Some(command)),
    };
    let cwd = match directory.map_or_else(std::env::current_dir, Ok) {
        Ok(path) => Some(path),
        Err(error) if command.is_some() => {
            return Err(std::io::Error::new(
                error.kind(),
                format!("could not get the working directory for the requested command: {error}"),
            ));
        }
        Err(_) => None,
    };
    let launch = app::InitialLaunch {
        cwd,
        command,
        environment: std::env::vars_os().collect(),
        umask,
    };
    let election = match launch.broker_request() {
        Some(request) => instance::elect(&request)?,
        None => instance::Election::Independent { warning: None },
    };
    let (master, warning) = match election {
        instance::Election::Master(master) => (Some(master), None),
        instance::Election::Independent { warning } => (None, warning),
        instance::Election::Forwarded => return Ok(ExitCode::SUCCESS),
    };

    remove_legacy_startup_background();
    let _log_guard = start_logging();
    if let Some(warning) = warning {
        tracing::warn!("Starting without launch forwarding: {warning}");
    }
    match runtime41::worker_executable() {
        Ok(executable) => clip41::configure_platform_worker(executable),
        Err(error) => {
            clip41::configure_local_clipboard();
            tracing::warn!(
                "Could not locate the clipboard worker; using the local buffer: {error}"
            );
        }
    }

    #[cfg(feature = "deadlock-detection")]
    {
        use parking_lot::deadlock;

        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_secs(10));
                let deadlocks = deadlock::check_deadlock();
                if deadlocks.is_empty() {
                    continue;
                }

                error!("{} deadlocks detected", deadlocks.len());
                for (i, threads) in deadlocks.iter().enumerate() {
                    error!("Deadlock #{}", i);
                    for t in threads {
                        error!("Thread Id {:#?}", t.thread_id());
                        error!("{:#?}", t.backtrace());
                    }
                }
            }
        });
    }

    app::run(launch, start_time, master)
}

fn resolve_command_palette_working_directory(
    home: Option<&std::path::Path>,
    argument: &str,
) -> Option<PathBuf> {
    if argument.is_empty() {
        return None;
    }
    let path = if argument == "~" {
        home?.to_owned()
    } else if let Some(rest) = argument
        .strip_prefix('~')
        .filter(|rest| rest.starts_with(std::path::is_separator))
    {
        let rest = std::path::Path::new(rest.trim_start_matches(std::path::is_separator));
        if matches!(
            rest.components().next(),
            Some(std::path::Component::Prefix(_))
        ) {
            return None;
        }
        home?.join(rest)
    } else {
        PathBuf::from(argument)
    };
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_tilde_paths_keep_the_home_directory() {
        let home = std::path::Path::new(if cfg!(windows) {
            r"C:\Users\term41"
        } else {
            "/home/term41"
        });
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~//tmp"),
            Some(home.join("tmp"))
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~///"),
            Some(home.to_owned())
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~/tmp  "),
            Some(home.join("tmp  "))
        );
        assert_eq!(
            resolve_command_palette_working_directory(Some(home), "~ "),
            Some(PathBuf::from("~ "))
        );
        #[cfg(windows)]
        {
            assert_eq!(
                resolve_command_palette_working_directory(Some(home), r"~\/tmp"),
                Some(home.join("tmp"))
            );
            assert_eq!(
                resolve_command_palette_working_directory(Some(home), "~/D:/tmp"),
                None
            );
        }
    }
}
