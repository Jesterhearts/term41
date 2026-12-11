use std::ffi::OsStr;
use std::io;
use std::mem;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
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

pub(super) struct OutputReader {
    pipe: Arc<OwnedHandle>,
    completed: OwnedHandle,
    cancel: Arc<OwnedHandle>,
}

pub struct CancelOutputRead(Arc<OwnedHandle>);

impl CancelOutputRead {
    /// Wake a pending read, or cancel the next pending read if it has not
    /// started.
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
    // A pipe name must exist briefly before we open the write end.
    let nonce = u128::from_le_bytes(random);
    let name = format!(r"\\.\pipe\portable-pty-output-{nonce:032x}");
    Ok(OsStr::new(&name).encode_wide().chain(Some(0)).collect())
}

pub(super) fn output_pipe() -> io::Result<(OutputReader, FileDescriptor)> {
    let name = pipe_name()?;
    // SAFETY: The name is NUL-terminated. The server handle is not inheritable.
    let server = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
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
    let reader = OutputReader::new(Arc::new(unsafe {
        OwnedHandle::from_raw_handle(server.cast())
    }))?;

    // SAFETY: The name is NUL-terminated. The client handle is synchronous
    // so ConPTY can write to it with ordinary WriteFile.
    let client = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            0,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if client == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a new owned handle.
    let writer = unsafe { FileDescriptor::from_raw_handle(client.cast()) };
    let mut operation = reader.operation();
    let operation = &raw mut operation;
    // SAFETY: The server has an overlapped handle and retains the event and
    // operation through completion. The connected client is still owned.
    if unsafe { ConnectNamedPipe(server, operation) } == 0 {
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_PIPE_CONNECTED) => {}
            Some(ERROR_IO_PENDING) => {
                // SAFETY: The connection operation remains live on this stack.
                unsafe { transferred(server, operation) }?;
            }
            _ => return Err(error),
        }
    }
    Ok((reader, writer))
}

impl OutputReader {
    pub(super) fn new(pipe: Arc<OwnedHandle>) -> io::Result<Self> {
        Ok(Self {
            pipe,
            completed: event()?,
            cancel: Arc::new(event()?),
        })
    }

    fn operation(&self) -> OVERLAPPED {
        // SAFETY: OVERLAPPED starts with zero offsets and status.
        let mut operation: OVERLAPPED = unsafe { mem::zeroed() };
        operation.hEvent = raw(&self.completed);
        operation
    }

    pub(super) fn pipe(&self) -> Arc<OwnedHandle> {
        self.pipe.clone()
    }

    pub(super) fn cancel_handle(&self) -> CancelOutputRead {
        CancelOutputRead(self.cancel.clone())
    }

    fn read_pipe(
        &mut self,
        buffer: &mut [u8],
    ) -> io::Result<usize> {
        let mut operation = self.operation();
        let completed = operation.hEvent;
        let operation = &raw mut operation;
        let pipe = raw(&self.pipe);
        let length = buffer.len().min(u32::MAX as usize) as u32;
        // SAFETY: Only this reader uses its completion event. A pending
        // operation is always completed before returning from this function.
        if unsafe { ResetEvent(completed) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe {
            ReadFile(
                pipe,
                buffer.as_mut_ptr().cast(),
                length,
                ptr::null_mut(),
                operation,
            )
        } != 0
        {
            // SAFETY: The pipe, operation and buffer remain live.
            return unsafe { transferred(pipe, operation) };
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }

        // The cancellation event stays signaled even if teardown races ahead
        // of ReadFile. If both events are signaled, cancellation takes
        // priority.
        let handles = [raw(&self.cancel), completed];
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait == WAIT_OBJECT_0 + 1 {
            // SAFETY: The pipe, operation and buffer remain live.
            return unsafe { transferred(pipe, operation) };
        }
        let wait_error = match wait {
            WAIT_OBJECT_0 => io::ErrorKind::Interrupted.into(),
            WAIT_FAILED => io::Error::last_os_error(),
            WAIT_TIMEOUT => io::ErrorKind::TimedOut.into(),
            _ => io::Error::other("unexpected wait result for the ConPTY output pipe"),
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

impl io::Read for OutputReader {
    fn read(
        &mut self,
        buffer: &mut [u8],
    ) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        match self.read_pipe(buffer) {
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
