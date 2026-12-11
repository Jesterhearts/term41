use std::io::Error as IoError;
use std::io::Result as IoResult;
use std::os::windows::io::AsRawHandle;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;

use anyhow::Context as _;
use winapi::shared::minwindef::DWORD;
use winapi::shared::winerror::WAIT_TIMEOUT;
use winapi::um::processthreadsapi::*;
use winapi::um::synchapi::WaitForSingleObject;
use winapi::um::winbase::INFINITE;
use winapi::um::winbase::WAIT_OBJECT_0;

use crate::Child;
use crate::ChildKiller;
use crate::ExitStatus;

pub mod conpty;
mod procthreadattr;
mod psuedocon;

use filedescriptor::OwnedHandle;

#[derive(Debug)]
pub struct WinChild {
    proc: Mutex<OwnedHandle>,
    legacy_console: Option<std::sync::Weak<Mutex<conpty::Inner>>>,
}

impl WinChild {
    fn is_complete(&mut self) -> IoResult<Option<ExitStatus>> {
        let proc = self.proc.lock().unwrap();
        match unsafe { WaitForSingleObject(proc.as_raw_handle() as _, 0) } {
            WAIT_OBJECT_0 => {
                if let Some(console) = self.legacy_console.take() {
                    conpty::close_after_child_exits(console);
                }
                exit_status(&proc).map(Some)
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(IoError::last_os_error()),
        }
    }
}

fn exit_status(proc: &OwnedHandle) -> IoResult<ExitStatus> {
    let mut status: DWORD = 0;
    if unsafe { GetExitCodeProcess(proc.as_raw_handle() as _, &mut status) } != 0 {
        Ok(ExitStatus::with_exit_code(status))
    } else {
        Err(IoError::last_os_error())
    }
}

fn terminate_process(proc: &OwnedHandle) -> IoResult<()> {
    if unsafe { TerminateProcess(proc.as_raw_handle() as _, 1) } != 0 {
        Ok(())
    } else {
        Err(IoError::last_os_error())
    }
}

impl ChildKiller for WinChild {
    fn kill(&mut self) -> IoResult<()> {
        terminate_process(&self.proc.lock().unwrap())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        let proc = self.proc.lock().unwrap().try_clone().unwrap();
        Box::new(WinChildKiller { proc })
    }
}

#[derive(Debug)]
pub struct WinChildKiller {
    proc: OwnedHandle,
}

impl ChildKiller for WinChildKiller {
    fn kill(&mut self) -> IoResult<()> {
        terminate_process(&self.proc)
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        let proc = self.proc.try_clone().unwrap();
        Box::new(WinChildKiller { proc })
    }
}

impl Child for WinChild {
    fn try_wait(&mut self) -> IoResult<Option<ExitStatus>> {
        self.is_complete()
    }

    fn wait(&mut self) -> IoResult<ExitStatus> {
        let proc = self
            .proc
            .lock()
            .unwrap()
            .try_clone()
            .map_err(IoError::other)?;
        if unsafe { WaitForSingleObject(proc.as_raw_handle() as _, INFINITE) } == WAIT_OBJECT_0 {
            if let Some(console) = self.legacy_console.take() {
                conpty::close_after_child_exits(console);
            }
            exit_status(&proc)
        } else {
            Err(IoError::last_os_error())
        }
    }

    fn process_id(&self) -> Option<u32> {
        let res = unsafe { GetProcessId(self.proc.lock().unwrap().as_raw_handle() as _) };
        if res == 0 {
            None
        } else {
            Some(res)
        }
    }

    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        let proc = self.proc.lock().unwrap();
        Some(proc.as_raw_handle())
    }
}

impl std::future::Future for WinChild {
    type Output = anyhow::Result<ExitStatus>;

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
    ) -> Poll<anyhow::Result<ExitStatus>> {
        match self.is_complete() {
            Ok(Some(status)) => Poll::Ready(Ok(status)),
            Err(err) => Poll::Ready(Err(err).context("Failed to retrieve process exit status")),
            Ok(None) => {
                let proc = self.proc.lock().unwrap().try_clone()?;
                let waker = cx.waker().clone();
                std::thread::spawn(move || {
                    unsafe {
                        WaitForSingleObject(proc.as_raw_handle() as _, INFINITE);
                    }
                    waker.wake();
                });
                Poll::Pending
            }
        }
    }
}
