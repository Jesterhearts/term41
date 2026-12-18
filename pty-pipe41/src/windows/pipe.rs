use std::io;
use std::io::Read;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::ptr::null;
use std::sync::Arc;

use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
use windows_sys::Win32::Foundation::ERROR_IO_PENDING;
use windows_sys::Win32::Foundation::ERROR_NO_DATA;
use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;
use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
use windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED;
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::WAIT_FAILED;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Storage::FileSystem::CreateFileW;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_FIRST_PIPE_INSTANCE;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
use windows_sys::Win32::Storage::FileSystem::OPEN_EXISTING;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_INBOUND;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_OUTBOUND;
use windows_sys::Win32::Storage::FileSystem::ReadFile;
use windows_sys::Win32::Storage::FileSystem::WriteFile;
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::IO::GetOverlappedResult;
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Pipes::ConnectNamedPipe;
use windows_sys::Win32::System::Pipes::CreateNamedPipeW;
use windows_sys::Win32::System::Pipes::PIPE_NOWAIT;
use windows_sys::Win32::System::Pipes::PIPE_REJECT_REMOTE_CLIENTS;
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::Threading::INFINITE;
use windows_sys::Win32::System::Threading::ResetEvent;
use windows_sys::Win32::System::Threading::SetEvent;
use windows_sys::Win32::System::Threading::WaitForMultipleObjects;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use super::pipe_security::PipeSecurity;

pub(super) fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}

fn pipe_pair(input: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let name = format!(
        r"\\.\pipe\term41-conpty-{:032x}",
        u128::from_ne_bytes(random)
    );
    let name: Vec<_> = name.encode_utf16().chain([0]).collect();
    let (access, mode, read_buffer, write_buffer, peer_access) = if input {
        (
            PIPE_ACCESS_OUTBOUND,
            PIPE_NOWAIT,
            0,
            64 * 1024,
            GENERIC_READ,
        )
    } else {
        (
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED,
            0,
            64 * 1024,
            0,
            GENERIC_WRITE,
        )
    };
    let mut security = PipeSecurity::new()?;
    let attributes = security.attributes();
    let server = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            access | FILE_FLAG_FIRST_PIPE_INSTANCE,
            mode | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            write_buffer,
            read_buffer,
            0,
            &attributes,
        )
    };
    if server == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let server = unsafe { OwnedHandle::from_raw_handle(server) };
    let peer = unsafe {
        CreateFileW(
            name.as_ptr(),
            peer_access,
            0,
            null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if peer == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let peer = unsafe { OwnedHandle::from_raw_handle(peer) };
    let completed = if input { None } else { Some(event()?) };
    let mut operation = OVERLAPPED {
        hEvent: completed.as_ref().map_or_else(std::ptr::null_mut, raw),
        ..OVERLAPPED::default()
    };
    let pending = if input {
        std::ptr::null_mut()
    } else {
        &raw mut operation
    };
    if unsafe { ConnectNamedPipe(raw(&server), pending) } == 0 {
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_PIPE_CONNECTED) => {}
            Some(ERROR_IO_PENDING) if !input => {
                let mut count = 0;
                if unsafe { GetOverlappedResult(raw(&server), &operation, &mut count, 1) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            _ => return Err(error),
        }
    }
    Ok((server, peer))
}

fn event() -> io::Result<OwnedHandle> {
    let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

#[derive(Clone)]
pub(crate) struct StopRead(Arc<OwnedHandle>);

impl StopRead {
    pub(crate) fn cancel(&self) {
        unsafe { SetEvent(raw(&self.0)) };
    }
}

pub(crate) struct Output {
    pipe: OwnedHandle,
    completed: OwnedHandle,
    stop: StopRead,
    discard_stop: StopRead,
}

impl Output {
    #[cfg(test)]
    pub(crate) fn queued_bytes(&self) -> io::Result<u32> {
        use std::ptr::null_mut;

        use windows_sys::Win32::System::Pipes::PeekNamedPipe;

        let mut available = 0;
        // The borrowed pipe stays open. Only the byte count is requested.
        let ok = unsafe {
            PeekNamedPipe(
                raw(&self.pipe),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(available)
    }

    pub(super) fn open() -> io::Result<(Self, OwnedHandle)> {
        let (pipe, peer) = pipe_pair(false)?;
        Ok((
            Self {
                pipe,
                completed: event()?,
                stop: StopRead(Arc::new(event()?)),
                discard_stop: StopRead(Arc::new(event()?)),
            },
            peer,
        ))
    }

    pub(crate) fn stop_handle(&self) -> StopRead {
        self.stop.clone()
    }

    pub(super) fn discard_stop_handle(&self) -> StopRead {
        self.discard_stop.clone()
    }

    pub(crate) fn discard(&mut self) {
        let mut buffer = [0; crate::MAX_READ_CHUNK];
        let stop = raw(&self.discard_stop.0);
        while matches!(self.read_until_stopped(&mut buffer, stop), Ok(n) if n != 0) {}
    }

    fn read_until_stopped(
        &mut self,
        buf: &mut [u8],
        stop: HANDLE,
    ) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match unsafe { WaitForSingleObject(stop, 0) } {
            WAIT_OBJECT_0 => return Err(io::ErrorKind::Interrupted.into()),
            WAIT_FAILED => return Err(io::Error::last_os_error()),
            _ => {}
        }
        let pipe = raw(&self.pipe);
        let completed = raw(&self.completed);
        if unsafe { ResetEvent(completed) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut operation = OVERLAPPED {
            hEvent: completed,
            ..OVERLAPPED::default()
        };
        let mut waited_error = None;
        if unsafe {
            ReadFile(
                pipe,
                buf.as_mut_ptr(),
                length(buf),
                std::ptr::null_mut(),
                &mut operation,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return read_error(error);
            }
            let handles = [completed, stop];
            let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if wait != WAIT_OBJECT_0 {
                if wait == WAIT_FAILED {
                    waited_error = Some(io::Error::last_os_error());
                }
                unsafe { CancelIoEx(pipe, &operation) };
            }
        }
        let mut count = 0;
        let completed = unsafe { GetOverlappedResult(pipe, &operation, &mut count, 1) };
        if completed != 0 {
            Ok(count as usize)
        } else if let Some(error) = waited_error {
            Err(error)
        } else {
            read_error(io::Error::last_os_error())
        }
    }
}

impl Read for Output {
    fn read(
        &mut self,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        self.read_until_stopped(buf, raw(&self.stop.0))
    }
}

fn read_error(error: io::Error) -> io::Result<usize> {
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED) => Ok(0),
        Some(ERROR_OPERATION_ABORTED) => Err(io::ErrorKind::Interrupted.into()),
        _ => Err(error),
    }
}

fn length(bytes: &[u8]) -> u32 {
    bytes.len().min(u32::MAX as usize) as u32
}

pub(crate) struct Input {
    pub(super) pipe: Arc<OwnedHandle>,
}

impl Input {
    pub(super) fn open() -> io::Result<(Self, OwnedHandle)> {
        let (pipe, peer) = pipe_pair(true)?;
        Ok((
            Self {
                pipe: Arc::new(pipe),
            },
            peer,
        ))
    }
}

impl Write for Input {
    fn write(
        &mut self,
        buf: &[u8],
    ) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut count = 0;
        if unsafe {
            WriteFile(
                raw(&self.pipe),
                buf.as_ptr(),
                length(buf),
                &mut count,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(count as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_backpressure_reports_only_accepted_bytes_and_can_be_reused() {
        let (mut input, peer) = Input::open().unwrap();
        let mut peer = std::fs::File::from(peer);
        let offered = vec![b'x'; 4096];
        let mut accepted = 0;
        loop {
            match input.write(&offered) {
                Ok(written) => {
                    assert!((1..=offered.len()).contains(&written));
                    accepted += written;
                    assert!(accepted < 1024 * 1024, "pipe did not return backpressure");
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert!(accepted > 0);
        let mut bytes = vec![0; accepted];
        peer.read_exact(&mut bytes).unwrap();
        assert!(bytes.iter().all(|&byte| byte == b'x'));
        input.write_all(b"interrupt").unwrap();
        let mut interrupt = [0; 9];
        peer.read_exact(&mut interrupt).unwrap();
        assert_eq!(&interrupt, b"interrupt");
    }
}
