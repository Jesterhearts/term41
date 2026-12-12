use std::ffi::OsStr;
use std::io;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::IntoRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr;
use std::sync::Arc;

use filedescriptor::FileDescriptor;
use winapi::shared::bcrypt::BCryptGenRandom;
use winapi::shared::bcrypt::BCRYPT_USE_SYSTEM_PREFERRED_RNG;
use winapi::shared::winerror::ERROR_BROKEN_PIPE;
use winapi::shared::winerror::ERROR_IO_PENDING;
use winapi::shared::winerror::ERROR_PIPE_CONNECTED;
use winapi::shared::winerror::ERROR_PIPE_NOT_CONNECTED;
use winapi::shared::winerror::WAIT_TIMEOUT;
use winapi::um::fileapi::CreateFileW;
use winapi::um::fileapi::ReadFile;
use winapi::um::fileapi::WriteFile;
use winapi::um::fileapi::OPEN_EXISTING;
use winapi::um::handleapi::INVALID_HANDLE_VALUE;
use winapi::um::ioapiset::CancelIoEx;
use winapi::um::ioapiset::GetOverlappedResult;
use winapi::um::minwinbase::OVERLAPPED;
use winapi::um::namedpipeapi::ConnectNamedPipe;
use winapi::um::namedpipeapi::CreateNamedPipeW;
use winapi::um::synchapi::CreateEventW;
use winapi::um::synchapi::ResetEvent;
use winapi::um::synchapi::SetEvent;
use winapi::um::synchapi::WaitForMultipleObjects;
use winapi::um::synchapi::WaitForSingleObject;
use winapi::um::winbase::FILE_FLAG_FIRST_PIPE_INSTANCE;
use winapi::um::winbase::FILE_FLAG_OVERLAPPED;
use winapi::um::winbase::INFINITE;
use winapi::um::winbase::PIPE_ACCESS_INBOUND;
use winapi::um::winbase::PIPE_REJECT_REMOTE_CLIENTS;
use winapi::um::winbase::WAIT_FAILED;
use winapi::um::winbase::WAIT_OBJECT_0;
use winapi::um::winnt::FILE_ATTRIBUTE_NORMAL;
use winapi::um::winnt::GENERIC_WRITE;
use winapi::um::winnt::HANDLE;

struct PipeIo {
    pipe: Arc<OwnedHandle>,
    completed: OwnedHandle,
    cancel: Arc<OwnedHandle>,
}

#[derive(Clone)]
pub struct CancelPipeIo(Arc<OwnedHandle>);

impl CancelPipeIo {
    pub fn cancel(&self) {
        // SAFETY: The shared owned handle keeps a valid event alive.
        unsafe { SetEvent(raw(&self.0)) };
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle().cast()
}

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: The null arguments select a private, unnamed event.
    let handle = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateEventW returned a new owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
}

unsafe fn transferred(
    pipe: HANDLE,
    operation: *mut OVERLAPPED,
) -> io::Result<usize> {
    let mut bytes = 0;
    // SAFETY: The caller keeps the operation and any I/O buffer alive until
    // the kernel completes the operation, including after cancellation.
    if unsafe { GetOverlappedResult(pipe, operation, &mut bytes, 1) } != 0 {
        Ok(bytes as usize)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn pipe_name() -> io::Result<Vec<u16>> {
    let mut random = [0; 16];
    // SAFETY: The system RNG writes to the provided buffer for this call.
    let status = unsafe {
        BCryptGenRandom(
            ptr::null_mut(),
            random.as_mut_ptr(),
            random.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "could not generate a ConPTY pipe name: NTSTATUS {status:#x}"
        )));
    }
    let nonce = u128::from_le_bytes(random);
    let name = format!(r"\\.\pipe\portable-pty-{nonce:032x}");
    Ok(OsStr::new(&name).encode_wide().chain(Some(0)).collect())
}

pub(super) fn output_pipe() -> io::Result<(OutputReader, FileDescriptor)> {
    let (server, client) = pipe_pair(true)?;
    Ok((
        OutputReader::new(Arc::new(server))?,
        into_descriptor(client),
    ))
}

pub(super) fn input_pipe() -> io::Result<(InputWriter, FileDescriptor)> {
    let (server, client) = pipe_pair(false)?;
    Ok((
        InputWriter(PipeIo::new(Arc::new(client))?),
        into_descriptor(server),
    ))
}

fn into_descriptor(handle: OwnedHandle) -> FileDescriptor {
    unsafe { FileDescriptor::from_raw_handle(handle.into_raw_handle()) }
}

fn pipe_pair(overlapped_reader: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (read_flags, write_flags) = if overlapped_reader {
        (FILE_FLAG_OVERLAPPED, 0)
    } else {
        (0, FILE_FLAG_OVERLAPPED)
    };
    let name = pipe_name()?;
    // SAFETY: The name is NUL-terminated. The server handle is not inheritable.
    let server = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_INBOUND | read_flags | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            0,
            64 * 1024,
            0,
            ptr::null_mut(),
        )
    };
    if server == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateNamedPipeW returned a new owned handle.
    let server = unsafe { OwnedHandle::from_raw_handle(server.cast()) };

    let client = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | write_flags,
            ptr::null_mut(),
        )
    };
    if client == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a new owned handle.
    let client = unsafe { OwnedHandle::from_raw_handle(client.cast()) };
    let connected = if overlapped_reader {
        let completed = event()?;
        let mut operation = operation(&completed);
        let operation = &raw mut operation;
        // SAFETY: The server has an overlapped handle and retains the event and
        // operation through completion. The connected client is still owned.
        if unsafe { ConnectNamedPipe(raw(&server), operation) } != 0 {
            Ok(())
        } else {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
                // SAFETY: The connection operation remains live on this stack.
                unsafe { transferred(raw(&server), operation) }.map(|_| ())
            } else {
                Err(error)
            }
        }
    } else if unsafe { ConnectNamedPipe(raw(&server), ptr::null_mut()) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    };
    if let Err(error) = connected {
        if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(error);
        }
    }
    Ok((server, client))
}

fn operation(completed: &OwnedHandle) -> OVERLAPPED {
    // SAFETY: OVERLAPPED starts with zero offsets and status.
    let mut operation: OVERLAPPED = unsafe { mem::zeroed() };
    operation.hEvent = raw(completed);
    operation
}

impl PipeIo {
    fn new(pipe: Arc<OwnedHandle>) -> io::Result<Self> {
        Ok(Self {
            pipe,
            completed: event()?,
            cancel: Arc::new(event()?),
        })
    }

    fn cancel_handle(&self) -> CancelPipeIo {
        CancelPipeIo(self.cancel.clone())
    }

    unsafe fn transfer(
        &mut self,
        submit: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        let cancel = raw(&self.cancel);
        match unsafe { WaitForSingleObject(cancel, 0) } {
            WAIT_TIMEOUT => {}
            WAIT_OBJECT_0 => return Err(io::ErrorKind::Interrupted.into()),
            WAIT_FAILED => return Err(io::Error::last_os_error()),
            _ => return Err(io::Error::other("unexpected ConPTY cancellation event")),
        }
        let mut operation = operation(&self.completed);
        let completed = operation.hEvent;
        let operation = &raw mut operation;
        let pipe = raw(&self.pipe);
        if unsafe { ResetEvent(completed) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if submit(pipe, operation) != 0 {
            // SAFETY: The pipe, operation and buffer remain live.
            return unsafe { transferred(pipe, operation) };
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }

        let handles = [cancel, completed];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait == WAIT_OBJECT_0 + 1 {
            // SAFETY: The pipe, operation and buffer remain live.
            return unsafe { transferred(pipe, operation) };
        }
        let wait_error = match wait {
            WAIT_OBJECT_0 => io::ErrorKind::Interrupted.into(),
            WAIT_FAILED => io::Error::last_os_error(),
            WAIT_TIMEOUT => io::ErrorKind::TimedOut.into(),
            _ => io::Error::other("unexpected wait result for the ConPTY pipe"),
        };
        // SAFETY: CancelIoEx may race with successful completion. In either
        // case, wait before releasing the stack operation and caller's buffer.
        unsafe {
            CancelIoEx(pipe, operation);
            let _ = transferred(pipe, operation);
        }
        Err(wait_error)
    }
}

pub(super) struct OutputReader(PipeIo);

impl OutputReader {
    pub(super) fn new(pipe: Arc<OwnedHandle>) -> io::Result<Self> {
        Ok(Self(PipeIo::new(pipe)?))
    }

    pub(super) fn pipe(&self) -> Arc<OwnedHandle> {
        self.0.pipe.clone()
    }

    pub(super) fn cancel_handle(&self) -> CancelPipeIo {
        self.0.cancel_handle()
    }
}

impl io::Read for OutputReader {
    fn read(
        &mut self,
        buffer: &mut [u8],
    ) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let length = buffer.len().min(u32::MAX as usize) as u32;
        let result = unsafe {
            self.0.transfer(|pipe, operation| {
                ReadFile(
                    pipe,
                    buffer.as_mut_ptr().cast(),
                    length,
                    ptr::null_mut(),
                    operation,
                )
            })
        };
        match result {
            Err(error)
                if matches!(
                    error.raw_os_error().map(|code| code as u32),
                    Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
                ) =>
            {
                Ok(0)
            }
            result => result,
        }
    }
}

pub(super) struct InputWriter(PipeIo);

impl InputWriter {
    pub(super) fn pipe(&self) -> Arc<OwnedHandle> {
        self.0.pipe.clone()
    }

    pub(super) fn cancel_handle(&self) -> CancelPipeIo {
        self.0.cancel_handle()
    }
}

impl io::Write for InputWriter {
    fn write(
        &mut self,
        buffer: &[u8],
    ) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let length = buffer.len().min(u32::MAX as usize) as u32;
        unsafe {
            self.0.transfer(|pipe, operation| {
                WriteFile(
                    pipe,
                    buffer.as_ptr().cast(),
                    length,
                    ptr::null_mut(),
                    operation,
                )
            })
        }
        .map_err(|error| match error.kind() {
            io::ErrorKind::Interrupted => io::ErrorKind::BrokenPipe.into(),
            _ => error,
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn cancels_a_pending_input_write_even_when_signaled_before_submission() {
        let (writer, _read_end) = input_pipe().unwrap();
        let mut pipe = writer.0;
        let cancel = pipe.cancel_handle();
        let (ready, ready_rx) = mpsc::channel();
        let (resume, resume_rx) = mpsc::channel();
        let (done, done_rx) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        let worker = thread::spawn(move || {
            let buffer = vec![b'x'; 1024 * 1024];
            let result = unsafe {
                pipe.transfer(|handle, operation| {
                    ready.send(()).unwrap();
                    resume_rx.recv().unwrap();
                    WriteFile(
                        handle,
                        buffer.as_ptr().cast(),
                        buffer.len() as u32,
                        ptr::null_mut(),
                        operation,
                    )
                })
            };
            done.send(result).unwrap();
        });
        ready_rx.recv_timeout(timeout).unwrap();
        cancel.cancel();
        resume.send(()).unwrap();
        assert_eq!(
            done_rx.recv_timeout(timeout).unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        worker.join().unwrap();
    }
}
