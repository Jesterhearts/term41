mod launch;
mod pipe;
mod pipe_security;

use std::io;
use std::mem::size_of;
use std::mem::transmute;
use std::os::windows::io::FromRawHandle;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::ptr::null;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::OnceLock;
use std::thread;

pub(crate) use launch::Command;
pub(super) use launch::shell_command;
use parking_lot::Mutex;
use pipe::Input;
pub(super) use pipe::Output;
pub(super) use pipe::StopRead;
use pipe::raw;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
use windows_sys::Win32::System::Console::COORD;
use windows_sys::Win32::System::Console::ClosePseudoConsole;
use windows_sys::Win32::System::Console::CreatePseudoConsole;
use windows_sys::Win32::System::Console::HPCON;
use windows_sys::Win32::System::Console::ResizePseudoConsole;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
use windows_sys::Win32::System::Threading::CREATE_UNICODE_ENVIRONMENT;
use windows_sys::Win32::System::Threading::CreateProcessW;
use windows_sys::Win32::System::Threading::DeleteProcThreadAttributeList;
use windows_sys::Win32::System::Threading::EXTENDED_STARTUPINFO_PRESENT;
use windows_sys::Win32::System::Threading::GetExitCodeProcess;
use windows_sys::Win32::System::Threading::InitializeProcThreadAttributeList;
use windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST;
use windows_sys::Win32::System::Threading::PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE;
use windows_sys::Win32::System::Threading::PROCESS_INFORMATION;
use windows_sys::Win32::System::Threading::STARTF_USESTDHANDLES;
use windows_sys::Win32::System::Threading::STARTUPINFOEXW;
use windows_sys::Win32::System::Threading::TerminateProcess;
use windows_sys::Win32::System::Threading::UpdateProcThreadAttribute;
use windows_sys::Win32::System::Threading::WaitForSingleObject;
use windows_sys::core::HRESULT;
use windows_sys::s;
use windows_sys::w;

use crate::ChildGuard;
use crate::PtyGeometry;
use crate::PtyWriter;
use crate::ReaderSource;
use crate::SpawnedSession;
use crate::child::ChildWatcherLifetime;

type Release = unsafe extern "system" fn(HPCON) -> HRESULT;

fn release_console(console: HPCON) -> bool {
    static RELEASE: OnceLock<Option<Release>> = OnceLock::new();
    RELEASE
        .get_or_init(|| unsafe {
            let kernel = GetModuleHandleW(w!("kernel32.dll"));
            if kernel.is_null() {
                return None;
            }
            GetProcAddress(kernel, s!("ReleasePseudoConsole"))
                .map(|proc| transmute::<unsafe extern "system" fn() -> isize, Release>(proc))
        })
        .is_some_and(|release| unsafe { release(console) == 0 })
}

struct NativeConsole(HPCON);

impl Drop for NativeConsole {
    fn drop(&mut self) {
        unsafe { ClosePseudoConsole(self.0) };
    }
}

#[derive(Clone)]
pub(crate) struct CloseConsole(Arc<Mutex<Option<NativeConsole>>>);

impl CloseConsole {
    pub(crate) fn close(&self) {
        let console = self.0.lock().take();
        if let Some(console) = console {
            let cleanup = (console, ChildWatcherLifetime::new());
            if let Err((error, cleanup)) = runtime41::spawn_blocking_owned(cleanup, drop) {
                log::debug!("Could not submit ConPTY close to the blocking pool: {error}");
                // The closure owns cleanup, so even a failed thread start
                // drops it. Prefer not to block the output pump on close.
                let _ = thread::Builder::new()
                    .name("conpty-close".into())
                    .spawn(move || drop(cleanup));
            }
        }
    }
}

pub(crate) struct Console {
    close: CloseConsole,
    discard_stop: StopRead,
    _retained_input: Option<Arc<OwnedHandle>>,
}

impl Console {
    pub(crate) fn spawn(
        size: PtySize,
        command: Command,
    ) -> io::Result<Session> {
        let prepared = command.prepare()?;
        let executable = prepared.executable_path();
        let (input, input_peer) = Input::open()?;
        let (output, output_peer) = Output::open()?;
        let mut native = 0;
        check_hresult("create ConPTY", unsafe {
            CreatePseudoConsole(
                dimensions(size),
                raw(&input_peer),
                raw(&output_peer),
                0,
                &mut native,
            )
        })?;
        let mut console = Self {
            close: CloseConsole(Arc::new(Mutex::new(Some(NativeConsole(native))))),
            discard_stop: output.discard_stop_handle(),
            _retained_input: None,
        };
        drop((input_peer, output_peer));
        let (process, legacy_close) = console.start(prepared, &input)?;
        Ok(Session {
            console,
            output,
            input,
            process,
            legacy_close,
            executable,
        })
    }

    fn start(
        &mut self,
        mut prepared: launch::Prepared,
        input: &Input,
    ) -> io::Result<(Process, Option<CloseConsole>)> {
        let handle = self.close.0.lock();
        let console = handle.as_ref().ok_or(io::ErrorKind::BrokenPipe)?.0;
        let mut attrs = Attributes::new(console)?;
        let mut startup = STARTUPINFOEXW {
            lpAttributeList: attrs.as_ptr(),
            ..STARTUPINFOEXW::default()
        };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        let mut info = PROCESS_INFORMATION::default();
        let ok = unsafe {
            CreateProcessW(
                prepared.executable.as_ptr(),
                prepared.line.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                prepared.environment.as_ptr().cast(),
                prepared.cwd.as_ref().map_or(null(), |cwd| cwd.as_ptr()),
                &startup.StartupInfo,
                &mut info,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
        let process = Process {
            handle: unsafe { OwnedHandle::from_raw_handle(info.hProcess) },
            id: info.dwProcessId,
            close: self.close.clone(),
        };
        drop(thread);
        let legacy = if release_console(console) {
            self._retained_input = Some(input.pipe.clone());
            None
        } else {
            Some(self.close.clone())
        };
        Ok((process, legacy))
    }

    pub(crate) fn resize(
        &self,
        size: PtySize,
    ) -> io::Result<()> {
        let lock = self.close.0.lock();
        let console = lock.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        check_hresult("resize ConPTY", unsafe {
            ResizePseudoConsole(console.0, dimensions(size))
        })
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.discard_stop.cancel();
        self.close.close();
    }
}

pub(crate) struct Session {
    pub(crate) console: Console,
    pub(crate) output: Output,
    pub(crate) input: Input,
    pub(crate) process: Process,
    pub(crate) legacy_close: Option<CloseConsole>,
    pub(crate) executable: std::ffi::OsString,
}

pub(super) fn spawn_session(
    size: PtySize,
    command: Command,
    _umask: Option<u16>,
    cwd: Option<&Path>,
) -> io::Result<SpawnedSession> {
    let Session {
        console,
        output,
        input,
        process,
        legacy_close,
        executable,
    } = Console::spawn(size, command).map_err(|error| crate::spawn_error(cwd, error))?;
    let child = ChildGuard::new(process);
    let writer = PtyWriter::spawn_serialized(input).map_err(crate::child_started_error)?;
    Ok(SpawnedSession {
        master: console,
        reader: ReaderSource {
            reader: output,
            legacy_console: legacy_close,
        },
        writer,
        child,
        executable,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PtySize {
    cols: i16,
    rows: i16,
}

pub(super) fn pty_size(geometry: PtyGeometry) -> PtySize {
    // Cache the cell dimensions ConPTY accepts. It does not receive pixel
    // dimensions.
    let clamp = |value: u32| value.clamp(1, i16::MAX as u32) as i16;
    PtySize {
        cols: clamp(geometry.cols),
        rows: clamp(geometry.rows),
    }
}

fn dimensions(size: PtySize) -> COORD {
    COORD {
        X: size.cols,
        Y: size.rows,
    }
}

fn check_hresult(
    context: &str,
    result: HRESULT,
) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::other(format!(
            "Could not {context}: HRESULT {result:#010x}"
        )))
    } else {
        Ok(())
    }
}

struct Attributes(Vec<usize>);

impl Attributes {
    fn new(console: HPCON) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0; bytes.div_ceil(size_of::<usize>())];
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attrs = Self(storage);
        if unsafe {
            UpdateProcThreadAttribute(
                attrs.as_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as *const _,
                size_of::<HPCON>(),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(attrs)
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

pub(crate) struct Process {
    handle: OwnedHandle,
    id: u32,
    close: CloseConsole,
}

impl Process {
    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn try_wait(&self) -> io::Result<Option<crate::ExitStatus>> {
        self.wait_for(0)
    }

    pub(crate) fn start_rollback(&self) {
        let _ = self.kill();
        self.close.close();
    }

    pub(crate) fn rollback(&self) {
        self.start_rollback();
        if !matches!(self.wait_for(250), Ok(Some(_))) {
            log::debug!("PTY process {} did not finish during cleanup", self.id);
        }
    }

    fn wait_for(
        &self,
        millis: u32,
    ) -> io::Result<Option<crate::ExitStatus>> {
        let process = raw(&self.handle);
        match unsafe { WaitForSingleObject(process, millis) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(crate::ExitStatus::with_exit_code(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(crate) fn kill(&self) -> io::Result<()> {
        let process: HANDLE = raw(&self.handle);
        if unsafe { TerminateProcess(process, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
