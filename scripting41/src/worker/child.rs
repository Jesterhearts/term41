use std::cell::RefCell;
use std::ffi::OsString;
use std::io;
#[cfg(windows)]
use std::io::Read;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;

use config41::ScriptPermissions;
use mlua::chunk::ChunkMode;

#[cfg(windows)]
use super::protocol::START_WORKER;
use super::protocol::WORKER_ARG;
use super::protocol::permissions_from_bits;
use super::protocol::read_messages;
use super::protocol::read_source;
use super::protocol::write_message;
use crate::ScriptFile;
use crate::ScriptOutput;
use crate::WorkerInput;
use crate::sandbox::INSTRUCTION_CHECKS_PER_CALL;
use crate::sandbox::install_instruction_limit;
use crate::sandbox::sandboxed_lua;
use crate::terminal_api::ScriptContext;
use crate::terminal_api::context_output;
use crate::terminal_api::install_terminal_module;
use crate::terminal_api::update_script_output;

/// Handle a worker invocation using arguments after the executable name.
/// Return `None` for ordinary launches. Otherwise the host should exit with
/// the returned status, including on malformed worker arguments.
pub fn run_script_worker(args: &[OsString]) -> Option<std::process::ExitCode> {
    if args.first().is_none_or(|arg| arg != WORKER_ARG) {
        return None;
    }
    let [_, path, mask] = args else {
        return Some(std::process::ExitCode::FAILURE);
    };
    let Some(permissions) = mask
        .to_str()
        .and_then(|value| value.parse::<u8>().ok())
        .and_then(permissions_from_bits)
    else {
        return Some(std::process::ExitCode::FAILURE);
    };
    let path = PathBuf::from(path);
    let script = ScriptFile {
        name: path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        path,
    };
    #[cfg(windows)]
    {
        let mut signal = [0];
        if io::stdin().read_exact(&mut signal).is_err() || signal[0] != START_WORKER {
            return Some(std::process::ExitCode::FAILURE);
        }
    }
    #[cfg(unix)]
    if watch_owner().is_err() {
        return Some(std::process::ExitCode::FAILURE);
    }
    let source = match read_source(io::stdin().lock()) {
        Ok(source) => source,
        Err(_) => return Some(std::process::ExitCode::FAILURE),
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    let input_failed = Arc::new(AtomicBool::new(false));
    let reader_failed = input_failed.clone();
    if thread::Builder::new()
        .spawn(move || {
            if read_messages(io::stdin(), |input| sender.send(input).is_ok()).is_err() {
                reader_failed.store(true, Ordering::Release);
            }
        })
        .is_err()
    {
        return Some(std::process::ExitCode::FAILURE);
    }
    let mut stdout = io::stdout().lock();
    run_script(script, source, permissions, receiver, |mut output| {
        if let Some(error) = &mut output.error {
            error.truncate(error.floor_char_boundary(crate::MAX_SCRIPT_TEXT_BYTES));
        }
        write_message(&mut stdout, &output).is_ok()
    });
    if input_failed.load(Ordering::Acquire) {
        return Some(std::process::ExitCode::FAILURE);
    }
    // An explicit final message distinguishes script completion from a child
    // that was killed or lost its connection.
    Some(
        if write_message(&mut stdout, &None::<ScriptOutput>).is_ok() {
            std::process::ExitCode::SUCCESS
        } else {
            std::process::ExitCode::FAILURE
        },
    )
}

#[cfg(unix)]
fn watch_owner() -> io::Result<()> {
    use rustix::event::PollFd;
    use rustix::event::PollFlags;
    use rustix::process::Signal;
    use rustix::process::getpgrp;
    use rustix::process::getpid;
    use rustix::process::kill_process_group;

    let group = getpgrp();
    if group != getpid() {
        return Err(io::Error::other("Lua worker must lead its process group"));
    }
    // Looking for HUP separately from the message reader works even when
    // Lua is blocked and the input channel is full.
    thread::Builder::new()
        .name("script-owner".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut fds = [PollFd::new(&stdin, PollFlags::empty())];
            loop {
                match rustix::event::poll(&mut fds, None) {
                    Err(rustix::io::Errno::INTR) => continue,
                    Ok(_)
                        if !fds[0]
                            .revents()
                            .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) =>
                    {
                        continue;
                    }
                    _ => break,
                }
            }
            let _ = kill_process_group(group, Signal::KILL);
        })?;
    Ok(())
}

fn run_script(
    script: ScriptFile,
    source: String,
    permissions: ScriptPermissions,
    rx: mpsc::Receiver<WorkerInput>,
    mut publish: impl FnMut(ScriptOutput) -> bool,
) {
    let lua = match sandboxed_lua(permissions) {
        Ok(lua) => lua,
        Err(e) => {
            publish(ScriptOutput {
                error: Some(format!("failed to create Lua state: {e}")),
                ..ScriptOutput::default()
            });
            return;
        }
    };
    let Ok(input) = rx.recv() else {
        return;
    };
    let context = Rc::new(RefCell::new(ScriptContext::new(input)));
    if let Err(e) = install_terminal_module(&lua, context.clone(), permissions) {
        publish(ScriptOutput {
            error: Some(format!("failed to install terminal module: {e}")),
            ..ScriptOutput::default()
        });
        return;
    }
    let budget = match install_instruction_limit(&lua) {
        Ok(budget) => budget,
        Err(e) => {
            publish(context_output(&context, Some(e.to_string())));
            return;
        }
    };
    if let Err(e) = lua
        .load(&source)
        .set_mode(ChunkMode::Text)
        .set_name(&script.name)
        .exec()
    {
        publish(ScriptOutput {
            error: Some(format!("failed to load script: {e}")),
            ..ScriptOutput::default()
        });
        return;
    }

    let mut committed = context_output(&context, None);
    if !publish(committed.clone()) {
        return;
    }
    while let Ok(input) = rx.recv() {
        budget.set(INSTRUCTION_CHECKS_PER_CALL);
        let reply = match update_script_output(&lua, &context, input) {
            Ok(output) => {
                committed = output;
                committed.clone()
            }
            // Report the failure without making the previous display output
            // look current for the failed input.
            Err(error) => ScriptOutput {
                error: Some(error.to_string()),
                ..committed.clone()
            },
        };
        if !publish(reply) || budget.get() == 0 {
            break;
        }
    }
}

#[cfg(test)]
#[test]
fn a_failed_update_preserves_the_last_successful_output_and_generation() {
    use crate::ScriptInput;
    use crate::StatusText;

    let (tx, rx) = mpsc::channel();
    for (generation, title) in ["startup", "good", "fail", "recover"]
        .into_iter()
        .enumerate()
    {
        tx.send(WorkerInput {
            generation: generation as u64,
            input: ScriptInput {
                tab_id: 1,
                tab_title: Some(title.to_owned()),
                ..ScriptInput::default()
            },
        })
        .unwrap();
    }
    drop(tx);

    let mut replies = Vec::new();
    run_script(
        ScriptFile::default(),
        r#"
        local terminal = require("terminal")
        function update()
            local title = terminal.current_tab_title()
            if title == "good" then
                terminal.set_current_tab_title("good title")
                terminal.set_status_text("good status")
            elseif title == "fail" then
                terminal.set_current_tab_title("partial title")
                error("update failed")
            end
        end
        "#
        .to_owned(),
        ScriptPermissions::default(),
        rx,
        |output| {
            replies.push(output);
            true
        },
    );
    let [_, good, failed, recovered] = replies.as_slice() else {
        panic!("expected one reply per input: {replies:?}");
    };
    assert_eq!(good.generation, 1);
    assert_eq!(good.title.as_deref(), Some("good title"));
    assert_eq!(
        good.status_text,
        Some(StatusText::Replace("good status".into()))
    );
    assert!(failed.error.as_deref().unwrap().contains("update failed"));
    assert_eq!(
        failed,
        &ScriptOutput {
            error: failed.error.clone(),
            ..good.clone()
        }
    );
    assert_eq!(
        recovered,
        &ScriptOutput {
            generation: 3,
            ..good.clone()
        }
    );
}
