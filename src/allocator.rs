//! Global allocator selection and idle memory reclamation.
//!
//! Main `term41` processes use `mimalloc` to avoid glibc multi-arena memory
//! retention across window open/close cycles. Internal clipboard and Lua
//! script workers -- and Linux processes running under a tight `RLIMIT_AS`
//! address-space ceiling -- route directly to `std::alloc::System` so
//! mimalloc's virtual arena reservations cannot starve worker memory budgets
//! or thread stacks.
//!
//! Load-time initialization tradeoff:
//! Upstream `libmimalloc-sys` compiles `mi_process_attach` unconditionally as
//! a C load-time constructor (`__attribute__((constructor(101)))`), which
//! reserves a ~2.06 MiB virtual page map before any Rust code can inspect
//! `RLIMIT_AS`. We intentionally accept this ~2 MiB startup floor rather than
//! vendoring and patching `mimalloc` or splitting worker binaries. Once Rust
//! starts, choosing `System` tears down mimalloc's unused load-time state
//! (`mi_option_destroy_on_exit` + `mi_process_done`) so any larger
//! `MIMALLOC_RESERVE_OS_MEMORY` or huge-page reservations are unmapped before
//! worker threads spawn.
//!
//! Memory reclamation uses two coarse mechanisms by design:
//! 1. `AppHost` schedules a 1-second debounced background purge
//!    (`reclaim_memory_async`) when windows or tabs close, keeping forced arena
//!    purges off the UI event loop.
//! 2. `runtime41` invokes `reclaim_current_thread` on retiring blocking worker
//!    threads after their 10-second idle keep-alive. This flushes thread-local
//!    heaps (including aborted launches and cross-thread frees) and purges
//!    shared arenas without coupling launch or event-loop modules to allocator
//!    details.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use mimalloc::MiMalloc;

struct Term41Allocator;

#[global_allocator]
static GLOBAL: Term41Allocator = Term41Allocator;

const MODE_UNINIT: u8 = 0;
const MODE_INITING: u8 = 1;
const MODE_MIMALLOC: u8 = 2;
const MODE_SYSTEM: u8 = 3;

static ALLOC_MODE: AtomicU8 = AtomicU8::new(MODE_UNINIT);
static RECLAIM_SCHEDULER: ReclaimScheduler = ReclaimScheduler::new();

#[cfg(any(target_os = "linux", test))]
const MIN_MIMALLOC_ADDRESS_SPACE_FLOOR_BYTES: u64 = 512 * 1024 * 1024;
#[cfg(any(target_os = "linux", test))]
const MIMALLOC_ADDRESS_SPACE_HEADROOM_MULTIPLIER: u64 = 4;

#[inline]
fn allocator_mode() -> u8 {
    let mode = ALLOC_MODE.load(Ordering::Acquire);
    if mode >= MODE_MIMALLOC {
        mode
    } else {
        init_allocator_mode()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllocatorSelection {
    MiMalloc,
    System,
}

/// Choose the permanent allocator mode before the first Rust heap allocation.
///
/// Rust's runtime allocates before `main` begins, so this runs lazily on the
/// first `GlobalAlloc` call using only zero-allocation platform inspection.
/// Note that `libmimalloc-sys` still runs its C constructor
/// (`mi_process_attach`, ~2.06 MiB page map) at process load time; deferring
/// that constructor is intentionally out of scope without vendoring mimalloc.
#[cold]
fn init_allocator_mode() -> u8 {
    match ALLOC_MODE.compare_exchange(
        MODE_UNINIT,
        MODE_INITING,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => {
            let mode = match select_allocator() {
                AllocatorSelection::System => {
                    release_unused_mimalloc();
                    MODE_SYSTEM
                }
                AllocatorSelection::MiMalloc => {
                    configure_mimalloc_defaults();
                    MODE_MIMALLOC
                }
            };
            ALLOC_MODE.store(mode, Ordering::Release);
            mode
        }
        Err(_) => loop {
            let mode = ALLOC_MODE.load(Ordering::Acquire);
            if mode >= MODE_MIMALLOC {
                return mode;
            }
            std::hint::spin_loop();
        },
    }
}

fn configure_mimalloc_defaults() {
    // SAFETY: `mi_option_set_default` only updates options not already set in
    // the environment and is safe to call before the first mimalloc allocation.
    unsafe {
        // Allow splitting transparent huge pages when purging (1 instead of 2)
        // so freed 64 KiB arena slices return to the OS. Unlike `allow_thp=0`
        // (`no_thp`), this never calls `prctl(PR_SET_THP_DISABLE, 1)`, so
        // shells and other child processes keep the parent's THP policy.
        mimalloc::sys::mi_option_set_default(mimalloc::sys::mi_option_allow_thp, 1);
    }
}

/// Tear down mimalloc's load-time state when selecting `System`.
///
/// mimalloc's C load-time constructor (`mi_process_attach`) runs before Rust
/// begins and immediately reserves any `MIMALLOC_RESERVE_OS_MEMORY` or huge
/// page request. Because no Rust allocation has used mimalloc yet and
/// `ALLOC_MODE` is transitioning permanently to `MODE_SYSTEM`, destroying
/// mimalloc's arenas here unmaps those reservations so constrained processes
/// retain full address-space headroom for glibc and thread stacks.
fn release_unused_mimalloc() {
    // SAFETY: Runs once inside `init_allocator_mode` before `ALLOC_MODE`
    // leaves `MODE_INITING`, so no thread has allocated from mimalloc and none
    // will after `MODE_SYSTEM` is stored. `mi_process_done` is idempotent when
    // `mi_process_detach` later runs at process exit.
    unsafe {
        mimalloc::sys::mi_option_set(mimalloc::sys::mi_option_destroy_on_exit, 1);
        mimalloc::sys::mi_process_done();
    }
}

// SAFETY: Each method delegates to a single permanent underlying `GlobalAlloc`
// (`MiMalloc` or `System`) chosen once before the first allocation returns.
unsafe impl GlobalAlloc for Term41Allocator {
    #[inline]
    unsafe fn alloc(
        &self,
        layout: Layout,
    ) -> *mut u8 {
        match allocator_mode() {
            MODE_SYSTEM => {
                // SAFETY: Caller upholds `GlobalAlloc::alloc` preconditions.
                unsafe { System.alloc(layout) }
            }
            _ => {
                // SAFETY: Caller upholds `GlobalAlloc::alloc` preconditions.
                unsafe { MiMalloc.alloc(layout) }
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(
        &self,
        layout: Layout,
    ) -> *mut u8 {
        match allocator_mode() {
            MODE_SYSTEM => {
                // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed`
                // preconditions.
                unsafe { System.alloc_zeroed(layout) }
            }
            _ => {
                // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed`
                // preconditions.
                unsafe { MiMalloc.alloc_zeroed(layout) }
            }
        }
    }

    #[inline]
    unsafe fn dealloc(
        &self,
        ptr: *mut u8,
        layout: Layout,
    ) {
        match ALLOC_MODE.load(Ordering::Acquire) {
            MODE_SYSTEM => {
                // SAFETY: Caller upholds `GlobalAlloc::dealloc` preconditions.
                unsafe { System.dealloc(ptr, layout) }
            }
            _ => {
                // SAFETY: Caller upholds `GlobalAlloc::dealloc` preconditions.
                unsafe { MiMalloc.dealloc(ptr, layout) }
            }
        }
    }

    #[inline]
    unsafe fn realloc(
        &self,
        ptr: *mut u8,
        layout: Layout,
        new_size: usize,
    ) -> *mut u8 {
        match ALLOC_MODE.load(Ordering::Acquire) {
            MODE_SYSTEM => {
                // SAFETY: Caller upholds `GlobalAlloc::realloc` preconditions.
                unsafe { System.realloc(ptr, layout, new_size) }
            }
            _ => {
                // SAFETY: Caller upholds `GlobalAlloc::realloc` preconditions.
                unsafe { MiMalloc.realloc(ptr, layout, new_size) }
            }
        }
    }
}

/// Coalesces asynchronous reclaim requests onto at most one background worker
/// thread at a time.
struct ReclaimScheduler(AtomicU8);

impl ReclaimScheduler {
    const IDLE: u8 = 0;
    const RERUN: u8 = 2;
    const RUNNING: u8 = 1;

    const fn new() -> Self {
        Self(AtomicU8::new(Self::IDLE))
    }

    fn is_running(&self) -> bool {
        self.0.load(Ordering::Acquire) != Self::IDLE
    }

    fn request(
        &'static self,
        work: fn(),
    ) {
        let mut state = self.0.load(Ordering::Acquire);
        loop {
            let next = match state {
                Self::IDLE => Self::RUNNING,
                Self::RUNNING => Self::RERUN,
                _ => return,
            };
            match self
                .0
                .compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if state == Self::IDLE {
                        self.spawn_worker(work);
                    }
                    return;
                }
                Err(current) => state = current,
            }
        }
    }

    fn spawn_worker(
        &'static self,
        work: fn(),
    ) {
        let spawned = std::thread::Builder::new()
            .name("term41-reclaim".into())
            .spawn(move || {
                loop {
                    work();
                    match self.0.compare_exchange(
                        Self::RUNNING,
                        Self::IDLE,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return,
                        Err(Self::RERUN) => {
                            self.0.store(Self::RUNNING, Ordering::Release);
                        }
                        Err(_) => return,
                    }
                }
            });
        if spawned.is_err() {
            // Release the state if thread creation fails so later requests can
            // retry.
            self.0.store(Self::IDLE, Ordering::Release);
        }
    }
}

fn force_collect_arenas() {
    mimalloc::collect(true);
}

/// Schedule a background mimalloc arena purge if mimalloc is active.
///
/// mimalloc defers arena purging until later allocations occur after its purge
/// delay, and exited threads abandon pages without purging arenas. Running
/// `mimalloc::collect(true)` on a single coalesced background thread avoids
/// blocking the window event loop when large scrollback buffers are purged.
pub(crate) fn reclaim_memory_async() {
    if ALLOC_MODE.load(Ordering::Acquire) != MODE_MIMALLOC {
        return;
    }
    RECLAIM_SCHEDULER.request(force_collect_arenas);
}

/// Report whether a background allocator reclaim worker is currently running.
pub(crate) fn reclaim_in_progress() -> bool {
    RECLAIM_SCHEDULER.is_running()
}

/// Force-collect the calling background worker thread's mimalloc heap and
/// purge shared arenas.
///
/// Registered as `runtime41`'s blocking-worker retirement hook so empty pages
/// and cross-thread frees accumulated on idle blocking threads return to the
/// OS when those threads retire. Only call this from background worker threads,
/// never from the UI event loop.
pub(crate) fn reclaim_current_thread() {
    if ALLOC_MODE.load(Ordering::Acquire) == MODE_MIMALLOC {
        mimalloc::collect(true);
    }
}

#[cfg(any(target_os = "linux", test))]
const fn select_for_address_space_limit(
    limit: Option<u64>,
    arena_reserve: u64,
    reserve_os_memory: u64,
) -> AllocatorSelection {
    let Some(limit) = limit else {
        return AllocatorSelection::MiMalloc;
    };
    let requested = if arena_reserve > reserve_os_memory {
        arena_reserve
    } else {
        reserve_os_memory
    };
    let scaled = requested.saturating_mul(MIMALLOC_ADDRESS_SPACE_HEADROOM_MULTIPLIER);
    let required = if scaled > MIN_MIMALLOC_ADDRESS_SPACE_FLOOR_BYTES {
        scaled
    } else {
        MIN_MIMALLOC_ADDRESS_SPACE_FLOOR_BYTES
    };
    if limit < required {
        AllocatorSelection::System
    } else {
        AllocatorSelection::MiMalloc
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdlineMatcher {
    Empty,
    SkipArg0,
    MatchArg1 {
        matched: usize,
        clipboard: bool,
        script: bool,
    },
    ExpectEnd,
    Worker,
    NotWorker,
}

#[cfg(any(target_os = "linux", test))]
impl CmdlineMatcher {
    const fn new() -> Self {
        Self::Empty
    }

    fn feed(
        &mut self,
        chunk: &[u8],
    ) {
        let clipboard_arg = clip41::WORKER_ARG.as_bytes();
        let script_arg = scripting41::WORKER_ARG.as_bytes();
        for &byte in chunk {
            *self = match *self {
                Self::Empty | Self::SkipArg0 => {
                    if byte == 0 {
                        Self::MatchArg1 {
                            matched: 0,
                            clipboard: true,
                            script: true,
                        }
                    } else {
                        Self::SkipArg0
                    }
                }
                Self::MatchArg1 {
                    matched,
                    clipboard,
                    script,
                } => {
                    if byte == 0 {
                        if script && matched == script_arg.len() {
                            Self::Worker
                        } else if clipboard && matched == clipboard_arg.len() {
                            Self::ExpectEnd
                        } else {
                            Self::NotWorker
                        }
                    } else {
                        let clipboard = clipboard && clipboard_arg.get(matched) == Some(&byte);
                        let script = script && script_arg.get(matched) == Some(&byte);
                        if clipboard || script {
                            Self::MatchArg1 {
                                matched: matched + 1,
                                clipboard,
                                script,
                            }
                        } else {
                            Self::NotWorker
                        }
                    }
                }
                Self::ExpectEnd | Self::NotWorker => Self::NotWorker,
                Self::Worker => Self::Worker,
            };
            if matches!(self, Self::Worker | Self::NotWorker) {
                return;
            }
        }
    }

    const fn finish(self) -> AllocatorSelection {
        match self {
            // Fall back to `System` when `/proc/self/cmdline` is empty so a
            // worker cannot exceed its `RLIMIT_AS` ceiling on a failed or
            // empty cmdline read.
            Self::Empty | Self::ExpectEnd | Self::Worker => AllocatorSelection::System,
            Self::SkipArg0 | Self::MatchArg1 { .. } | Self::NotWorker => {
                AllocatorSelection::MiMalloc
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn configured_mimalloc_arena_reserve() -> u64 {
    // SAFETY: `mi_option_get_size` reads the static option table without
    // triggering Rust or mimalloc heap allocations.
    unsafe { mimalloc::sys::mi_option_get_size(mimalloc::sys::mi_option_arena_reserve) as u64 }
}

#[cfg(target_os = "linux")]
fn configured_mimalloc_reserve_os_memory() -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    // SAFETY: `mi_option_get_size` and `mi_option_get` read the static option
    // table without triggering Rust or mimalloc heap allocations.
    unsafe {
        let os_memory =
            mimalloc::sys::mi_option_get_size(mimalloc::sys::mi_option_reserve_os_memory) as u64;
        let huge_pages =
            mimalloc::sys::mi_option_get(mimalloc::sys::mi_option_reserve_huge_os_pages).max(0)
                as u64;
        os_memory.saturating_add(huge_pages.saturating_mul(GIB))
    }
}

#[cfg(target_os = "linux")]
fn select_allocator() -> AllocatorSelection {
    use rustix::fs::Mode;
    use rustix::fs::OFlags;
    use rustix::fs::open;
    use rustix::io::Errno;
    use rustix::io::read;
    use rustix::process::Resource;
    use rustix::process::getrlimit;

    // Fall back to `System` if `/proc/self/cmdline` cannot be inspected so an
    // internal worker still fits inside its memory limit.
    let Ok(fd) = open(
        c"/proc/self/cmdline",
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return AllocatorSelection::System;
    };
    let mut matcher = CmdlineMatcher::new();
    let mut buf = [0_u8; 256];
    let cmdline_selection = loop {
        match read(&fd, &mut buf) {
            Ok(0) => break matcher.finish(),
            Ok(n) => {
                matcher.feed(&buf[..n]);
                match matcher {
                    CmdlineMatcher::Worker => break AllocatorSelection::System,
                    CmdlineMatcher::NotWorker => break AllocatorSelection::MiMalloc,
                    _ => {}
                }
            }
            Err(Errno::INTR) => continue,
            Err(_) => return AllocatorSelection::System,
        }
    };
    if cmdline_selection == AllocatorSelection::System {
        return AllocatorSelection::System;
    }
    let Some(limit) = getrlimit(Resource::As).current else {
        return AllocatorSelection::MiMalloc;
    };
    select_for_address_space_limit(
        Some(limit),
        configured_mimalloc_arena_reserve(),
        configured_mimalloc_reserve_os_memory(),
    )
}

#[cfg(target_os = "macos")]
fn select_allocator() -> AllocatorSelection {
    use std::ffi::CStr;
    use std::ffi::c_char;
    use std::ffi::c_int;

    unsafe extern "C" {
        fn _NSGetArgc() -> *mut c_int;
        fn _NSGetArgv() -> *mut *mut *mut c_char;
    }

    // SAFETY: `_NSGetArgc` and `_NSGetArgv` return pointers to the process's
    // static argument count and vector initialized before `main`.
    unsafe {
        let argc = _NSGetArgc();
        let argv = _NSGetArgv();
        if argc.is_null() || argv.is_null() {
            return AllocatorSelection::System;
        }
        let argc = *argc;
        if argc < 2 {
            return AllocatorSelection::MiMalloc;
        }
        let args = *argv;
        if args.is_null() {
            return AllocatorSelection::System;
        }
        let arg1 = *args.add(1);
        if arg1.is_null() {
            return AllocatorSelection::System;
        }
        let arg1 = CStr::from_ptr(arg1).to_bytes();
        if (argc == 2 && arg1 == clip41::WORKER_ARG.as_bytes())
            || arg1 == scripting41::WORKER_ARG.as_bytes()
        {
            AllocatorSelection::System
        } else {
            AllocatorSelection::MiMalloc
        }
    }
}

#[cfg(windows)]
fn select_allocator() -> AllocatorSelection {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::System::Environment::GetCommandLineW;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    // SAFETY: `GetCommandLineW` returns a NUL-terminated UTF-16 string owned by
    // the OS, and `CommandLineToArgvW` allocates with `LocalAlloc` (not Rust's
    // global allocator) and is freed with `LocalFree`.
    unsafe {
        let cmdline = GetCommandLineW();
        if cmdline.is_null() {
            return AllocatorSelection::System;
        }
        let mut argc = 0;
        let argv = CommandLineToArgvW(cmdline, &mut argc);
        if argv.is_null() {
            return AllocatorSelection::System;
        }
        let selection = if argc < 2 {
            AllocatorSelection::MiMalloc
        } else {
            let arg1 = *argv.add(1);
            if arg1.is_null()
                || (argc == 2 && utf16_equals_ascii(arg1, clip41::WORKER_ARG.as_bytes()))
                || utf16_equals_ascii(arg1, scripting41::WORKER_ARG.as_bytes())
            {
                AllocatorSelection::System
            } else {
                AllocatorSelection::MiMalloc
            }
        };
        let _ = LocalFree(argv.cast());
        selection
    }
}

#[cfg(windows)]
unsafe fn utf16_equals_ascii(
    wide: *const u16,
    ascii: &[u8],
) -> bool {
    for (idx, &expected) in ascii.iter().enumerate() {
        // SAFETY: Caller guarantees `wide` is NUL-terminated; stopping on the
        // first mismatch guarantees we never read past the NUL terminator.
        let unit = unsafe { *wide.add(idx) };
        if unit != u16::from(expected) {
            return false;
        }
    }
    // SAFETY: Every preceding unit was non-zero, so `wide.add(ascii.len())` is
    // within the NUL-terminated string.
    unsafe { *wide.add(ascii.len()) == 0 }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn select_allocator() -> AllocatorSelection {
    AllocatorSelection::MiMalloc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify_cmdline(
        bytes: &[u8],
        chunk_size: usize,
    ) -> AllocatorSelection {
        let mut matcher = CmdlineMatcher::new();
        for chunk in bytes.chunks(chunk_size) {
            matcher.feed(chunk);
        }
        matcher.finish()
    }

    #[test]
    fn cmdline_matcher_selects_system_for_internal_workers_and_empty_input() {
        let exact_clipboard = format!("/usr/bin/term41\0{}\0", clip41::WORKER_ARG);
        for chunk_size in [1, 3, 7, 16, 256] {
            assert_eq!(
                classify_cmdline(exact_clipboard.as_bytes(), chunk_size),
                AllocatorSelection::System
            );
        }

        let lua_worker = format!(
            "/usr/bin/term41\0{}\0/tmp/test.lua\00\0",
            scripting41::WORKER_ARG
        );
        for chunk_size in [1, 3, 7, 16, 256] {
            assert_eq!(
                classify_cmdline(lua_worker.as_bytes(), chunk_size),
                AllocatorSelection::System
            );
        }

        let malformed_lua_worker = format!("/usr/bin/term41\0{}\0", scripting41::WORKER_ARG);
        assert_eq!(
            classify_cmdline(malformed_lua_worker.as_bytes(), 16),
            AllocatorSelection::System
        );

        let long_arg0 = format!("{}\0{}\0", "a".repeat(600), clip41::WORKER_ARG);
        assert_eq!(
            classify_cmdline(long_arg0.as_bytes(), 64),
            AllocatorSelection::System
        );

        // Empty `/proc/self/cmdline` falls back conservatively to `System`.
        assert_eq!(classify_cmdline(b"", 16), AllocatorSelection::System);

        let extra_arg = format!("/usr/bin/term41\0{}\0extra\0", clip41::WORKER_ARG);
        assert_eq!(
            classify_cmdline(extra_arg.as_bytes(), 16),
            AllocatorSelection::MiMalloc
        );

        let empty_extra_arg = format!("/usr/bin/term41\0{}\0\0", clip41::WORKER_ARG);
        assert_eq!(
            classify_cmdline(empty_extra_arg.as_bytes(), 16),
            AllocatorSelection::MiMalloc
        );

        let truncated = format!("/usr/bin/term41\0{}", clip41::WORKER_ARG);
        assert_eq!(
            classify_cmdline(truncated.as_bytes(), 16),
            AllocatorSelection::MiMalloc
        );

        let prefix = format!(
            "/usr/bin/term41\0{}\0",
            &clip41::WORKER_ARG[..clip41::WORKER_ARG.len() - 1]
        );
        assert_eq!(
            classify_cmdline(prefix.as_bytes(), 16),
            AllocatorSelection::MiMalloc
        );

        let other_flag = b"/usr/bin/term41\0--version\0";
        assert_eq!(
            classify_cmdline(other_flag, 16),
            AllocatorSelection::MiMalloc
        );
        assert_eq!(
            classify_cmdline(b"/usr/bin/term41\0", 16),
            AllocatorSelection::MiMalloc
        );
    }

    #[test]
    fn address_space_limit_requires_headroom_over_arena_reserve() {
        const MIB: u64 = 1024 * 1024;
        const GIB: u64 = 1024 * MIB;

        assert_eq!(
            select_for_address_space_limit(None, GIB, 0),
            AllocatorSelection::MiMalloc
        );
        assert_eq!(
            select_for_address_space_limit(Some(1150 * MIB), GIB, 0),
            AllocatorSelection::System
        );
        assert_eq!(
            select_for_address_space_limit(Some(4 * GIB - 1), GIB, 0),
            AllocatorSelection::System
        );
        assert_eq!(
            select_for_address_space_limit(Some(4 * GIB), GIB, 0),
            AllocatorSelection::MiMalloc
        );
        assert_eq!(
            select_for_address_space_limit(Some(1150 * MIB), 128 * MIB, 0),
            AllocatorSelection::MiMalloc
        );
        assert_eq!(
            select_for_address_space_limit(Some(256 * MIB), 0, 0),
            AllocatorSelection::System
        );
        assert_eq!(
            select_for_address_space_limit(Some(384 * MIB), 0, 256 * MIB),
            AllocatorSelection::System
        );
        assert_eq!(
            select_for_address_space_limit(Some(1024 * MIB), 0, 256 * MIB),
            AllocatorSelection::MiMalloc
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn configured_arena_reserve_reports_bytes() {
        const ROLE: &str = "TERM41_TEST_ARENA_RESERVE_ROLE";
        if std::env::var(ROLE).as_deref() == Ok("child") {
            assert_eq!(configured_mimalloc_arena_reserve(), 64 * 1024 * 1024);
            assert_eq!(configured_mimalloc_reserve_os_memory(), 0);
            return;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        utils41::scrub_allocator_env(&mut command);
        let output = command
            .args([
                "--exact",
                "allocator::tests::configured_arena_reserve_reports_bytes",
            ])
            .env(ROLE, "child")
            .env("MIMALLOC_ARENA_RESERVE", "64M")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn constrained_rlimit_releases_inherited_mimalloc_os_reservation_for_threads() {
        use std::os::unix::process::CommandExt;

        const ROLE: &str = "TERM41_TEST_CONSTRAINED_RESERVE_ROLE";
        const LIMIT_BYTES: u64 = 384 * 1024 * 1024;
        if std::env::var(ROLE).as_deref() == Ok("child") {
            assert_eq!(ALLOC_MODE.load(Ordering::Acquire), MODE_SYSTEM);
            let done = runtime41::spawn_blocking_join(|| 42_u32).unwrap();
            assert_eq!(done.blocking_recv().unwrap(), 42);
            return;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        utils41::scrub_allocator_env(&mut command);
        command
            .args([
                "--exact",
                "allocator::tests::constrained_rlimit_releases_inherited_mimalloc_os_reservation_for_threads",
            ])
            .env(ROLE, "child")
            .env("MIMALLOC_RESERVE_OS_MEMORY", "256M");
        // SAFETY: `setrlimit` is async-signal-safe and only lowers the child's
        // virtual address space ceiling before `exec`.
        unsafe {
            command.pre_exec(|| {
                let mut limit = rustix::process::getrlimit(rustix::process::Resource::As);
                limit.current = Some(
                    limit
                        .current
                        .map_or(LIMIT_BYTES, |cur| cur.min(LIMIT_BYTES)),
                );
                rustix::process::setrlimit(rustix::process::Resource::As, limit)
                    .map_err(std::io::Error::from)
            });
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn reclaim_scheduler_coalesces_concurrent_requests_and_clears_running_state() {
        use std::sync::Condvar;
        use std::sync::Mutex;
        use std::sync::OnceLock;
        use std::time::Duration;
        use std::time::Instant;

        struct Gate {
            state: Mutex<(usize, bool)>,
            changed: Condvar,
        }

        static SCHEDULER: ReclaimScheduler = ReclaimScheduler::new();
        static GATE: OnceLock<Gate> = OnceLock::new();

        GATE.get_or_init(|| Gate {
            state: Mutex::new((0, false)),
            changed: Condvar::new(),
        });

        fn run_once() {
            let gate = GATE.get().unwrap();
            let mut state = gate.state.lock().unwrap();
            state.0 += 1;
            gate.changed.notify_all();
            while !state.1 {
                state = gate.changed.wait(state).unwrap();
            }
        }

        let timeout = Duration::from_secs(5);
        SCHEDULER.request(run_once);
        {
            let gate = GATE.get().unwrap();
            let mut state = gate.state.lock().unwrap();
            let deadline = Instant::now() + timeout;
            while state.0 == 0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "first reclaim run did not start");
                let (next, _) = gate.changed.wait_timeout(state, remaining).unwrap();
                state = next;
            }
            assert!(SCHEDULER.is_running());
            // Coalesce multiple requests while the worker is busy into one
            // rerun.
            SCHEDULER.request(run_once);
            SCHEDULER.request(run_once);
            state.1 = true;
            gate.changed.notify_all();
        }

        let deadline = Instant::now() + timeout;
        while SCHEDULER.is_running() {
            assert!(
                Instant::now() < deadline,
                "reclaim scheduler did not return to idle"
            );
            std::thread::yield_now();
        }
        assert_eq!(GATE.get().unwrap().state.lock().unwrap().0, 2);
        assert!(!SCHEDULER.is_running());
    }
}
