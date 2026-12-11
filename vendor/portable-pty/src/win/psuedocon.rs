use std::ffi::OsString;
use std::io::Error as IoError;
use std::mem;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::ptr;
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::bail;
use anyhow::ensure;
use anyhow::Error;
use filedescriptor::FileDescriptor;
use filedescriptor::OwnedHandle;
use lazy_static::lazy_static;
use shared_library::shared_library;
use winapi::shared::minwindef::DWORD;
use winapi::shared::winerror::HRESULT;
use winapi::shared::winerror::S_OK;
use winapi::um::handleapi::*;
use winapi::um::processthreadsapi::*;
use winapi::um::winbase::CREATE_UNICODE_ENVIRONMENT;
use winapi::um::winbase::EXTENDED_STARTUPINFO_PRESENT;
use winapi::um::winbase::STARTF_USESTDHANDLES;
use winapi::um::winbase::STARTUPINFOEXW;
use winapi::um::wincon::COORD;
use winapi::um::winnt::HANDLE;

use super::WinChild;
use crate::cmdbuilder::CommandBuilder;
use crate::win::procthreadattr::ProcThreadAttributeList;

pub type HPCON = HANDLE;

pub const PSEUDOCONSOLE_RESIZE_QUIRK: DWORD = 0x2;
pub const PSEUDOCONSOLE_WIN32_INPUT_MODE: DWORD = 0x4;
#[allow(dead_code)]
pub const PSEUDOCONSOLE_PASSTHROUGH_MODE: DWORD = 0x8;

shared_library!(ConPtyFuncs,
    pub fn CreatePseudoConsole(
        size: COORD,
        hInput: HANDLE,
        hOutput: HANDLE,
        flags: DWORD,
        hpc: *mut HPCON
    ) -> HRESULT,
    pub fn ResizePseudoConsole(hpc: HPCON, size: COORD) -> HRESULT,
    pub fn ClosePseudoConsole(hpc: HPCON),
);

type ReleasePseudoConsole = unsafe extern "system" fn(HPCON) -> HRESULT;

fn load_conpty() -> (ConPtyFuncs, Option<ReleasePseudoConsole>) {
    // If the kernel doesn't export these functions then their system is
    // too old and we cannot run.
    let kernel = ConPtyFuncs::open(Path::new("kernel32.dll")).expect(
        "this system does not support conpty.  Windows 10 October 2018 or newer is required",
    );

    // We prefer to use a sideloaded conpty.dll and openconsole.exe host
    // deployed alongside the application.  We check for this after checking for
    // kernel support so that we don't try to proceed and do something crazy.
    let api = ConPtyFuncs::open(Path::new("conpty.dll")).unwrap_or(kernel);
    // SAFETY: The symbol has this ABI and signature. The same library owns
    // creation and release, and the loader guard lives for the process.
    let release = unsafe {
        api._library_guard
            .symbol::<()>("ReleasePseudoConsole")
            .ok()
            .map(|symbol| mem::transmute::<*mut (), ReleasePseudoConsole>(symbol))
    };
    (api, release)
}

lazy_static! {
    static ref CONPTY: (ConPtyFuncs, Option<ReleasePseudoConsole>) = load_conpty();
}

pub struct PsuedoCon {
    con: Arc<Mutex<Option<ConsoleHandle>>>,
    close: mpsc::Sender<()>,
}

struct ConsoleHandle(HPCON);

// SAFETY: ConPTY APIs can be called from any thread. The mutex prevents
// callers from using the handle after the close worker takes it.
unsafe impl Send for ConsoleHandle {}

impl Drop for PsuedoCon {
    fn drop(&mut self) {
        let _ = self.close.send(());
    }
}

impl PsuedoCon {
    pub fn new(
        size: COORD,
        input: FileDescriptor,
        output: FileDescriptor,
    ) -> Result<Self, Error> {
        let mut con: HPCON = INVALID_HANDLE_VALUE;
        let result = unsafe {
            (CONPTY.0.CreatePseudoConsole)(
                size,
                input.as_raw_handle() as _,
                output.as_raw_handle() as _,
                PSEUDOCONSOLE_RESIZE_QUIRK | PSEUDOCONSOLE_WIN32_INPUT_MODE,
                &mut con,
            )
        };
        ensure!(
            result == S_OK,
            "failed to create psuedo console: HRESULT {}",
            result
        );
        let shared = Arc::new(Mutex::new(Some(ConsoleHandle(con))));
        let worker_handle = shared.clone();
        let (close, receiver) = mpsc::channel::<()>();
        // Legacy ClosePseudoConsole can write output before returning. Keep
        // the caller free to drain or drop the read pipe during shutdown.
        if let Err(error) = std::thread::Builder::new()
            .name("conpty-close".into())
            .spawn(move || {
                let _ = receiver.recv();
                let handle = worker_handle.lock().unwrap().take();
                if let Some(handle) = handle {
                    unsafe { (CONPTY.0.ClosePseudoConsole)(handle.0) };
                }
            })
        {
            unsafe { (CONPTY.0.ClosePseudoConsole)(con) };
            return Err(error.into());
        }
        Ok(Self { con: shared, close })
    }

    pub(super) fn close_sender(&self) -> mpsc::Sender<()> {
        self.close.clone()
    }

    pub fn resize(
        &self,
        size: COORD,
    ) -> Result<(), Error> {
        let con = self.con.lock().unwrap();
        let con = con
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("console has closed"))?;
        let result = unsafe { (CONPTY.0.ResizePseudoConsole)(con.0, size) };
        ensure!(
            result == S_OK,
            "failed to resize console to {}x{}: HRESULT: {}",
            size.X,
            size.Y,
            result
        );
        Ok(())
    }

    pub fn spawn_command(
        &self,
        cmd: CommandBuilder,
    ) -> anyhow::Result<WinChild> {
        let mut si: STARTUPINFOEXW = unsafe { mem::zeroed() };
        si.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
        // Explicitly set the stdio handles as invalid handles otherwise
        // we can end up with a weird state where the spawned process can
        // inherit the explicitly redirected output handles from its parent.
        // For example, when daemonizing wezterm-mux-server, the stdio handles
        // are redirected to a log file and the spawned process would end up
        // writing its output there instead of to the pty we just created.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;

        let con = self.con.lock().unwrap();
        let con = con
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("console has closed"))?;
        let mut attrs = ProcThreadAttributeList::with_capacity(1)?;
        attrs.set_pty(con.0)?;
        si.lpAttributeList = attrs.as_mut_ptr();

        let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };

        let (mut exe, mut cmdline) = cmd.cmdline()?;
        let cmd_os = OsString::from_wide(&cmdline);

        let cwd = cmd.current_directory();

        let res = unsafe {
            CreateProcessW(
                exe.as_mut_slice().as_mut_ptr(),
                cmdline.as_mut_slice().as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                cmd.environment_block().as_mut_slice().as_mut_ptr() as *mut _,
                cwd.as_ref()
                    .map(|c| c.as_slice().as_ptr())
                    .unwrap_or(ptr::null()),
                &mut si.StartupInfo,
                &mut pi,
            )
        };
        if res == 0 {
            let err = IoError::last_os_error();
            let msg = format!(
                "CreateProcessW `{:?}` in cwd `{:?}` failed: {}",
                cmd_os,
                cwd.as_ref().map(|c| OsString::from_wide(c)),
                err
            );
            log::error!("{}", msg);
            bail!("{}", msg);
        }

        // Make sure we close out the thread handle so we don't leak it;
        // we do this simply by making it owned
        let _main_thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread as _) };
        let proc = unsafe { OwnedHandle::from_raw_handle(pi.hProcess as _) };

        Ok(WinChild {
            proc: Mutex::new(proc),
        })
    }

    pub(super) fn release_owner(&self) -> bool {
        let con = self.con.lock().unwrap();
        CONPTY
            .1
            .zip(con.as_ref())
            .is_some_and(|(release, con)| (unsafe { release(con.0) }) == S_OK)
    }
}
