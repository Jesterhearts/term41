use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::time::Duration;
use std::time::Instant;

use protocol41::Capability;
use protocol41::ChildExit;
use protocol41::Close;
use protocol41::Create;
use protocol41::Envelope;
use protocol41::EnvironmentVariable;
use protocol41::Hello;
use protocol41::List;
use protocol41::MAX_CONTROL_BYTES;
use protocol41::MAX_HELLO_BYTES;
use protocol41::SessionId;
use protocol41::SessionSummary;
use protocol41::child_exit::Status;
use protocol41::envelope::Body;
use protocol41::local::connect;
use protocol41::local::runtime_directory;
use protocol41::local::with_deadline;
use protocol41::read_frame_with_limit;
use protocol41::write_frame_with_limit;
use serde::Serialize;

const TIMEOUT: Duration = Duration::from_secs(5);
const USAGE: &str = "\
Usage:
  term41ctl create [-- PROGRAM [ARG ...]]
  term41ctl list [--json]
  term41ctl close SESSION_ID
  term41ctl --help";

enum Command {
    Help,
    Create(Vec<String>),
    List { json: bool },
    Close(SessionId),
}

pub(super) fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let mut output = io::stdout().lock();
    match parse_command(&args)? {
        Command::Help => writeln!(output, "{USAGE}")?,
        Command::Create(argv) => {
            let request = create_request(argv)?;
            let (instance, reply) = control(Body::Create(request))?;
            let Body::Created(created) = reply else {
                return Err(invalid_reply("Expected Created"));
            };
            let id = display_id(created.session_id.as_ref(), instance)?;
            writeln!(output, "{id}")?;
        }
        Command::List { json } => {
            let (instance, reply) = control(Body::List(List {}))?;
            let Body::SessionList(list) = reply else {
                return Err(invalid_reply("Expected SessionList"));
            };
            let sessions = list
                .sessions
                .into_iter()
                .map(|session| session_view(session, instance))
                .collect::<io::Result<Vec<_>>>()?;
            if json {
                serde_json::to_writer(&mut output, &sessions)?;
                writeln!(output)?;
            } else {
                for session in sessions {
                    let status = session
                        .exit
                        .as_ref()
                        .map_or_else(|| String::from("running"), |exit| exit.status.to_string());
                    let title = session.title.as_deref().unwrap_or_default().escape_debug();
                    let attachment = if session.attached {
                        "attached"
                    } else {
                        "detached"
                    };
                    writeln!(output, "{}\t{status}\t{attachment}\t{title}", session.id)?;
                }
            }
        }
        Command::Close(id) => {
            let (_, reply) = control(Body::Close(Close {
                session_id: Some(id.clone()),
            }))?;
            let Body::Closed(closed) = reply else {
                return Err(invalid_reply("Expected Closed"));
            };
            if closed.session_id.as_ref() != Some(&id) {
                return Err(invalid_reply(
                    "Closed did not identify the requested session",
                ));
            }
        }
    }
    output.flush()
}

fn parse_command(args: &[OsString]) -> io::Result<Command> {
    match args {
        [flag] if flag == "--help" || flag == "-h" => Ok(Command::Help),
        [name] if name == "create" => Ok(Command::Create(Vec::new())),
        [name, separator, program, args @ ..] if name == "create" && separator == "--" => {
            let argv = std::iter::once(program)
                .chain(args)
                .map(|argument| {
                    argument.to_str().map(str::to_owned).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Program arguments must be valid UTF-8",
                        )
                    })
                })
                .collect::<io::Result<_>>()?;
            Ok(Command::Create(argv))
        }
        [name] if name == "list" => Ok(Command::List { json: false }),
        [name, flag] if name == "list" && flag == "--json" => Ok(Command::List { json: true }),
        [name, id] if name == "close" => parse_id(id).map(Command::Close),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid command. Run term41ctl --help for usage.",
        )),
    }
}

fn create_request(argv: Vec<String>) -> io::Result<Create> {
    let mut create_id = [0; 16];
    getrandom::fill(&mut create_id).map_err(io::Error::other)?;
    let cwd = env::current_dir()?.into_os_string().into_vec();
    let environment = env::vars_os()
        .map(|(name, value)| EnvironmentVariable {
            name: name.into_vec(),
            value: value.into_vec(),
        })
        .collect();
    Ok(Create {
        create_id: create_id.to_vec(),
        cwd,
        argv,
        environment,
        cell_metrics: None,
    })
}

fn control(body: Body) -> io::Result<([u8; 16], Body)> {
    let stream = connect(&runtime_directory()?).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Could not connect to term41d: {error}"),
        )
    })?;
    let mut handshake = with_deadline(&stream, Instant::now() + TIMEOUT);
    let welcome = exchange(
        &mut handshake,
        1,
        Body::Hello(Hello {
            capabilities: vec![Capability::SessionControl.into()],
        }),
        MAX_HELLO_BYTES,
    )?;
    let Body::Welcome(welcome) = welcome else {
        return Err(invalid_reply("Expected Welcome"));
    };
    let instance = welcome
        .daemon_instance_id
        .try_into()
        .map_err(|_| invalid_reply("Invalid daemon instance ID"))?;
    if !welcome
        .capabilities
        .contains(&(Capability::SessionControl as i32))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "term41d does not support session control",
        ));
    }

    let mut management = with_deadline(&stream, Instant::now() + TIMEOUT);
    let reply = exchange(&mut management, 2, body, MAX_CONTROL_BYTES)?;
    Ok((instance, reply))
}

fn exchange(
    stream: &mut (impl io::Read + Write),
    request_id: u64,
    body: Body,
    max_payload: usize,
) -> io::Result<Body> {
    let request = Envelope {
        request_id,
        body: Some(body),
    };
    write_frame_with_limit(stream, &request, max_payload).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput
            && matches!(request.body, Some(Body::Create(_)))
        {
            io::Error::new(
                error.kind(),
                format!(
                    "Create request exceeds {} KiB. Reduce the size of the environment or program \
                     arguments.",
                    max_payload / 1024
                ),
            )
        } else {
            error
        }
    })?;
    let reply = read_frame_with_limit(stream, max_payload)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "term41d closed the connection without replying",
        )
    })?;
    if reply.request_id != request_id {
        return Err(invalid_reply("Unexpected reply ID"));
    }
    match reply.body {
        Some(Body::Error(error)) => Err(io::Error::other(error.message)),
        Some(body) => Ok(body),
        None => Err(invalid_reply("Empty reply")),
    }
}

fn parse_id(id: &OsStr) -> io::Result<SessionId> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid session ID; use an ID reported by create or list",
        )
    };
    let (instance, number) = id
        .to_str()
        .and_then(|id| id.split_once(':'))
        .ok_or_else(invalid)?;
    if instance.len() != 32
        || !instance.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(invalid());
    }
    let instance = u128::from_str_radix(instance, 16).map_err(|_| invalid())?;
    let number = number
        .parse()
        .ok()
        .filter(|&number| number != 0)
        .ok_or_else(invalid)?;
    Ok(SessionId {
        daemon_instance_id: instance.to_be_bytes().to_vec(),
        number,
    })
}

fn display_id(
    id: Option<&SessionId>,
    instance: [u8; 16],
) -> io::Result<String> {
    let id = id
        .filter(|id| id.daemon_instance_id == instance && id.number != 0)
        .ok_or_else(|| invalid_reply("Invalid session ID in response"))?;
    Ok(format!(
        "{:032x}:{}",
        u128::from_be_bytes(instance),
        id.number
    ))
}

fn invalid_reply(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Serialize)]
struct SessionView {
    id: String,
    attached: bool,
    title: Option<String>,
    exit: Option<ExitView>,
    reply_delivery_failed: bool,
}

#[derive(Serialize)]
struct ExitView {
    #[serde(flatten)]
    status: ExitStatus,
    output_incomplete: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ExitStatus {
    ExitCode(u32),
    SignalDescription(String),
    WaitFailed(bool),
}

impl std::fmt::Display for ExitStatus {
    fn fmt(
        &self,
        formatter: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match self {
            Self::ExitCode(code) => write!(formatter, "exit {code}"),
            Self::SignalDescription(signal) => {
                write!(formatter, "signal {}", signal.escape_debug())
            }
            Self::WaitFailed(_) => formatter.write_str("wait failed"),
        }
    }
}

fn session_view(
    session: SessionSummary,
    instance: [u8; 16],
) -> io::Result<SessionView> {
    Ok(SessionView {
        id: display_id(session.session_id.as_ref(), instance)?,
        attached: session.attached,
        title: session.title,
        exit: session.exit.map(exit_view).transpose()?,
        reply_delivery_failed: session.reply_delivery_failed,
    })
}

fn exit_view(exit: ChildExit) -> io::Result<ExitView> {
    let status = match exit.status {
        Some(Status::ExitCode(code)) => ExitStatus::ExitCode(code),
        Some(Status::Signal(signal)) => ExitStatus::SignalDescription(signal),
        Some(Status::WaitFailed(true)) => ExitStatus::WaitFailed(true),
        _ => return Err(invalid_reply("Invalid child exit status")),
    };
    Ok(ExitView {
        status,
        output_incomplete: exit.output_incomplete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_create_reports_the_limit_without_writing_the_request() {
        let request = Body::Create(Create {
            environment: vec![EnvironmentVariable {
                name: b"LARGE".to_vec(),
                value: vec![b'x'; MAX_CONTROL_BYTES],
            }],
            ..Create::default()
        });
        let mut stream = io::Cursor::new(Vec::new());
        let error = exchange(&mut stream, 2, request, MAX_CONTROL_BYTES).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            error
                .to_string()
                .contains("Reduce the size of the environment or program arguments")
        );
        assert!(stream.into_inner().is_empty());
    }

    #[test]
    fn json_labels_the_signal_as_a_description() {
        let exit = exit_view(ChildExit {
            status: Some(Status::Signal("Terminated".into())),
            output_incomplete: false,
        })
        .unwrap();
        assert_eq!(
            serde_json::to_value(exit).unwrap(),
            serde_json::json!({
                "signal_description": "Terminated",
                "output_incomplete": false,
            })
        );
    }
}
