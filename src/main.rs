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

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;
#[cfg(feature = "deadlock-detection")]
use std::thread;
use std::time::Duration;
use std::time::Instant;

use pty_pipe41::LaunchCommand;
use term41::scripting;
use terminal41::PasteMode;
use terminal41::Terminal;
use terminal41::prompt::CommandBlockCommand;
use terminal41::prompt::CommandTextSource;
use winit::event_loop::EventLoopProxy;

use crate::app::AppEvent;
use crate::window_host::InputEndpoint;
use crate::window_host::MouseReportPosition;
use crate::window_host::PopupRerunPasteTarget;
use crate::window_host::SelectionAutoscroll;
use crate::window_host::SelectionCopySource;
use crate::window_host::TabId;

#[macro_use]
extern crate log;

static LOG_TOAST_PROXY: OnceLock<EventLoopProxy<AppEvent>> = OnceLock::new();
static PENDING_LOG_TOAST: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

const SELECTION_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(45);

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

fn reset_viewport_and_invalidate(terminal: &mut Terminal) {
    terminal.set_viewport_offset(0);
}

fn reset_tab_viewport_and_invalidate(
    input_endpoints: &HashMap<TabId, InputEndpoint>,
    tab_id: TabId,
) {
    let Some(target) = input_endpoints.get(&tab_id) else {
        return;
    };
    reset_viewport_and_invalidate(&mut target.terminal.lock());
}

fn format_duration(d: Duration) -> String {
    let seconds = d.as_secs();
    if seconds == 0 {
        return format!("{:.0}ms", d.as_secs_f64() * 1000.0);
    }
    if seconds < 60 {
        return format!("{:.1}s", d.as_secs_f64());
    }

    let seconds = seconds + u64::from(seconds < 3600 && d.subsec_millis() >= 500);
    let minutes = seconds / 60;
    if minutes < 60 {
        format!("{minutes}m {}s", seconds % 60)
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

#[test]
fn duration_rounding_carries_to_the_next_minute_or_hour() {
    for (millis, expected) in [
        (119_499, "1m 59s"),
        (119_600, "2m 0s"),
        (3_599_499, "59m 59s"),
        (3_599_500, "1h 0m"),
        (3_659_999, "1h 0m"),
    ] {
        assert_eq!(format_duration(Duration::from_millis(millis)), expected);
    }
}

fn popup_copy_command_text(command: CommandBlockCommand) -> String {
    match command.source {
        CommandTextSource::Observed => command.text.trim().to_owned(),
        CommandTextSource::UntrustedMetadata => command.text,
    }
}

fn popup_rerun_paste(
    text: String,
    editor_available: bool,
    bracketed_paste_enabled: bool,
) -> Option<(String, PopupRerunPasteTarget)> {
    if editor_available {
        return Some((text, PopupRerunPasteTarget::Editor));
    }

    if bracketed_paste_enabled {
        return Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Bracketed)));
    }

    if text.contains(char::is_control) {
        return None;
    }

    Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Terminal)))
}

/// Maximum time between clicks that still count as part of a sequence.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);

fn selection_autoscroll_direction(
    mouse_y: f64,
    cell_height: u32,
    viewport_rows: u32,
    cell_pitch: f32,
) -> Option<SelectionAutoscroll> {
    if cell_height == 0 || viewport_rows == 0 {
        return None;
    }

    let tab_bar = renderer41::layout::tab_bar_height(cell_height);
    let terminal_top = f64::from(tab_bar);
    let cell_height = f64::from(cell_pitch);
    let terminal_bottom = terminal_top + viewport_rows as f64 * cell_height;
    let top_edge = terminal_top + cell_height;
    let bottom_edge = terminal_bottom - cell_height;

    if mouse_y < top_edge {
        Some(SelectionAutoscroll::Up)
    } else if mouse_y >= bottom_edge {
        Some(SelectionAutoscroll::Down)
    } else {
        None
    }
}

fn selection_copy_source(
    terminal_has_selection: bool,
    editor_has_selection: bool,
    editor_open: bool,
) -> Option<SelectionCopySource> {
    if terminal_has_selection {
        Some(SelectionCopySource::Terminal)
    } else if editor_open && editor_has_selection {
        Some(SelectionCopySource::Editor)
    } else {
        None
    }
}

/// Mouse protocols use the integer cell dimensions reported to the terminal.
fn font_grid_pixel(
    pixel: u32,
    pitch: f32,
    nominal: u32,
) -> u32 {
    ((pixel as f64 + 0.5) * f64::from(nominal) / f64::from(pitch)) as u32
}

fn mouse_report_position_from_pixels(
    raw_x: u32,
    raw_y: u32,
    cell_w: u32,
    cell_h: u32,
    (gutter_w, pitch_x): (u32, f32),
    cols: u32,
    rows: u32,
    terminal_row_offset: u32,
    pitch_y: f32,
) -> MouseReportPosition {
    let cell_w = cell_w.max(1);
    let cell_h = cell_h.max(1);
    let cols = cols.max(1);
    let rows = rows.max(1);
    let tab_bar = renderer41::layout::tab_bar_height(cell_h);
    let pixel_x = font_grid_pixel(raw_x.saturating_sub(gutter_w), pitch_x, cell_w)
        .min(cols.saturating_mul(cell_w).saturating_sub(1));
    let pixel_y = font_grid_pixel(raw_y.saturating_sub(tab_bar), pitch_y, cell_h)
        .saturating_add(terminal_row_offset.saturating_mul(cell_h))
        .min(rows.saturating_mul(cell_h).saturating_sub(1));

    MouseReportPosition {
        col: (pixel_x / cell_w).min(cols.saturating_sub(1)),
        row: (pixel_y / cell_h).min(rows.saturating_sub(1)),
        pixel_x,
        pixel_y,
    }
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
    use tracing_subscriber::fmt::format::FmtSpan;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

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
    let start_time = Instant::now();
    if let Ok(executable) = scripting::worker_executable() {
        clip41::configure_platform_worker(executable);
    }
    if let Some(path) = config41::data_dir_path().map(|dir| dir.join("startup_background_.png")) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("Could not remove the old startup background: {error}"),
        }
    }

    let (file_writer, _log_guard) = file_log::open().unzip();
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

    let result = run_launch(start_time, target, umask);
    result.unwrap_or_else(|error| {
        eprintln!("Failed to launch term41: {error}");
        ExitCode::FAILURE
    })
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
        Ok(path) => Some(path.into_os_string()),
        Err(error) if command.is_some() => {
            return Err(std::io::Error::new(
                error.kind(),
                format!("could not get the working directory for the requested command: {error}"),
            ));
        }
        Err(_) => None,
    };
    let (argv, cmd): (_, Option<OsString>) = match command {
        Some(LaunchCommand::Argv(argv)) => (Some(argv), None),
        #[cfg(windows)]
        Some(LaunchCommand::Cmd(command)) => (None, Some(command)),
        None => (None, None),
    };
    let launch = instance::Launch {
        cwd,
        command: argv,
        environment: std::env::vars_os().collect(),
        umask,
    };
    let election = if cmd.is_some() {
        instance::Election::Independent
    } else {
        instance::elect(&launch)?
    };
    let master = match election {
        instance::Election::Master(master) => Some(master),
        instance::Election::Independent => None,
        instance::Election::Forwarded => return Ok(ExitCode::SUCCESS),
    };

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

    app::run(
        launch,
        start_time,
        master,
        #[cfg(windows)]
        cmd,
    )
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
    use config41::StatusLineMode;
    use terminal41::view;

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

    #[test]
    fn selection_autoscroll_detects_terminal_edges() {
        assert_eq!(
            selection_autoscroll_direction(25.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(
            selection_autoscroll_direction(49.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Up)
        );
        assert_eq!(selection_autoscroll_direction(50.0, 20, 5, 20.0), None);
        assert_eq!(
            selection_autoscroll_direction(110.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
        assert_eq!(
            selection_autoscroll_direction(135.0, 20, 5, 20.0),
            Some(SelectionAutoscroll::Down)
        );
    }

    #[test]
    fn selection_autoscroll_ignores_empty_viewports() {
        assert_eq!(selection_autoscroll_direction(0.0, 0, 5, 22.5), None);
        assert_eq!(selection_autoscroll_direction(0.0, 20, 0, 22.5), None);
    }

    #[test]
    fn extra_pixels_preserve_columns_and_adjust_rows() {
        // After the gutter and tab bar, 43 x 65 pixels hold 4 x 3 cells.
        let hit =
            |x, y| mouse_report_position_from_pixels(x, y, 10, 20, (8, 10.0), 4, 3, 0, 65.0 / 3.0);
        assert_eq!((hit(17, 51).col, hit(17, 51).row), (0, 0));
        assert_eq!((hit(18, 52).col, hit(18, 52).row), (1, 1));
        assert_eq!((hit(50, 94).col, hit(50, 94).row), (3, 2));
    }

    #[test]
    fn mouse_position_adds_visible_terminal_row_offset() {
        assert_eq!(
            mouse_report_position_from_pixels(28, 30, 10, 20, (8, 10.0), 80, 24, 0, 20.0),
            MouseReportPosition {
                col: 2,
                row: 0,
                pixel_x: 20,
                pixel_y: 0,
            }
        );
        assert_eq!(
            mouse_report_position_from_pixels(28, 30, 10, 20, (8, 10.0), 80, 24, 3, 20.0),
            MouseReportPosition {
                col: 2,
                row: 3,
                pixel_x: 20,
                pixel_y: 60,
            }
        );
    }

    #[test]
    fn copy_source_prefers_terminal_selection_over_editor_selection() {
        assert_eq!(
            selection_copy_source(true, true, true),
            Some(SelectionCopySource::Terminal)
        );
        assert_eq!(
            selection_copy_source(false, true, true),
            Some(SelectionCopySource::Editor)
        );
        assert_eq!(selection_copy_source(false, true, false), None);
        assert_eq!(selection_copy_source(false, false, true), None);
    }

    #[test]
    fn reset_viewport_and_invalidate_marks_visible_rows_dirty() {
        let mut terminal = Terminal::new(
            4,
            3,
            10,
            StatusLineMode::Off,
            config41::FeaturePermissions::default(),
            config41::TerminalLimits::default(),
            16,
            8,
            config41::ColorPalette::default(),
        );
        let mut processor = terminal41::TerminalProcessor::new();
        processor.process_bytes(&mut terminal, b"1\r\n2\r\n3\r\n4\r\n");
        let (mut publisher, mut output) = terminal41::terminal_snapshot_buffer(&mut terminal);
        output.update();
        let first = output.read().clone();
        let first_generations: Vec<u64> = first.rows.iter().map(|row| row.generation).collect();

        terminal.scroll_viewport_up(1);
        reset_viewport_and_invalidate(&mut terminal);
        terminal41::publish_terminal_snapshot(&mut terminal, &mut publisher);
        output.update();
        let snap = output.read().clone();

        assert_eq!(view::viewport_offset(terminal.active()), 0);
        assert!(!snap.reset_cached_rows);
        assert!(
            snap.rows
                .iter()
                .zip(first_generations)
                .all(|(row, generation)| row.generation > generation)
        );
    }

    #[test]
    fn popup_copy_trims_observed_command() {
        let text = popup_copy_command_text(CommandBlockCommand {
            text: " cargo test \r".into(),
            source: CommandTextSource::Observed,
        });
        assert_eq!(text, "cargo test");
    }

    #[test]
    fn popup_copy_preserves_metadata() {
        let text = popup_copy_command_text(CommandBlockCommand {
            text: "cargo test\ncargo publish".into(),
            source: CommandTextSource::UntrustedMetadata,
        });
        assert_eq!(text, "cargo test\ncargo publish");
    }

    #[test]
    fn popup_rerun_pastes_single_line_raw_without_bracketed_mode() {
        let paste = popup_rerun_paste(" cargo test ".into(), false, false);
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Terminal)))
                if text == " cargo test "
        ));
    }

    #[test]
    fn popup_rerun_pastes_to_editor_when_available() {
        let paste = popup_rerun_paste("cargo test\ncargo publish".into(), true, true);
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Editor))
                if text == "cargo test\ncargo publish"
        ));
    }

    #[test]
    fn popup_rerun_pastes_bracketed_when_mode_is_enabled() {
        let paste = popup_rerun_paste("cargo test".into(), false, true);
        assert!(matches!(
            paste,
            Some((text, PopupRerunPasteTarget::Terminal(PasteMode::Bracketed)))
                if text == "cargo test"
        ));
    }

    #[test]
    fn popup_rerun_rejects_controls_without_editor_or_bracketed_paste() {
        for control in ('\0'..='\x1f').chain('\x7f'..='\u{9f}') {
            let command = format!("cargo{control}test");
            assert!(
                popup_rerun_paste(command, false, false).is_none(),
                "{control:?}"
            );
        }
    }
}
