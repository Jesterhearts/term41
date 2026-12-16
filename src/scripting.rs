use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::thread::Thread;
use std::time::Duration;
use std::time::Instant;

use arc_swap::ArcSwap;
use config41::ScriptPermissions;
use mlua::Function;
use mlua::HookTriggers;
use mlua::Lua;
use mlua::LuaOptions;
use mlua::StdLib;
use mlua::Table;
use mlua::Value;
use mlua::VmState;
use mlua::chunk::ChunkMode;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;

#[path = "scripting/discovery.rs"]
mod discovery;
#[path = "scripting/worker.rs"]
mod worker;

use discovery::Discovery;
use discovery::DiscoveryUpdate;
use discovery::ScriptSource;
pub use worker::run_script_worker;
pub use worker::supervise as supervise_script_worker;

const MAX_SCRIPT_TEXT_BYTES: usize = 4096;
const MAX_SCRIPT_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_LUA_BYTES: usize = 16 * 1024 * 1024;
const INSTRUCTION_CHECK_INTERVAL: u32 = 1000;
const INSTRUCTION_CHECKS_PER_CALL: u32 = 1000;
const SCRIPT_IDLE_UPDATE_INTERVAL: Duration = Duration::from_secs(1);

static LIVE_SUPERVISORS: AtomicUsize = AtomicUsize::new(0);

pub fn script_cleanup_pending() -> bool {
    LIVE_SUPERVISORS.load(Ordering::Acquire) != 0
}

struct SupervisorLifetime {
    live: Arc<AtomicBool>,
    render_thread: Arc<OnceLock<Thread>>,
}

impl Drop for SupervisorLifetime {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        LIVE_SUPERVISORS.fetch_sub(1, Ordering::AcqRel);
        // A worker can exit without publishing output to wake the renderer.
        if let Some(thread) = self.render_thread.get() {
            thread.unpark();
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptInput {
    pub tab_id: u64,
    pub generation: u64,
    pub tab_title: Option<String>,
    pub cwd: Option<String>,
    pub tab_count: usize,
    /// One-based active tab index for Lua callers.
    pub active_tab_index: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptOutput {
    tab_id: u64,
    generation: u64,
    pub title: Option<String>,
    pub status_text: Option<StatusText>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusText {
    Replace(String),
    Append(String),
}

struct ScriptHandle {
    script: ScriptFile,
    source: Option<String>,
    live: Arc<AtomicBool>,
    permissions: ScriptPermissions,
    tx: mpsc::SyncSender<ScriptInput>,
    output: Arc<ArcSwap<ScriptOutput>>,
    delivered: std::cell::RefCell<Option<ScriptInput>>,
    tab_status: BTreeMap<u64, (ScriptInput, StatusText)>,
    last_error: Option<String>,
}

impl ScriptHandle {
    fn status_for(
        &mut self,
        input: &ScriptInput,
        current: Option<&ScriptOutput>,
    ) -> Option<&StatusText> {
        if let Some(output) = current {
            let Some(status) = &output.status_text else {
                self.tab_status.remove(&input.tab_id);
                return None;
            };
            let (saved, text) = self
                .tab_status
                .entry(input.tab_id)
                .or_insert_with(|| (input.clone(), status.clone()));
            if saved != input {
                saved.clone_from(input);
            }
            if text != status {
                text.clone_from(status);
            }
            return Some(text);
        }

        // Switching tabs starts a new request even when all Lua-visible inputs
        // match.
        let std::collections::btree_map::Entry::Occupied(mut entry) =
            self.tab_status.entry(input.tab_id)
        else {
            return None;
        };
        let (saved, _) = entry.get_mut();
        saved.generation = input.generation;
        if saved != input {
            entry.remove();
            return None;
        }
        Some(&entry.into_mut().1)
    }
}

#[derive(Default)]
pub struct ScriptRuntime {
    // Name order keeps output priority independent of read completion order.
    scripts: Vec<ScriptHandle>,
    latest_input: Option<ScriptInput>,
    discovery: Discovery,
}

impl ScriptRuntime {
    pub fn discover(
        scripts_dir: Option<PathBuf>,
        permissions: &BTreeMap<String, ScriptPermissions>,
        render_thread_handle: Arc<OnceLock<Thread>>,
    ) -> Self {
        let mut runtime = Self::default();
        runtime.reload(scripts_dir, permissions, render_thread_handle);
        runtime
    }

    pub fn reload(
        &mut self,
        scripts_dir: Option<PathBuf>,
        permissions: &BTreeMap<String, ScriptPermissions>,
        render_thread_handle: Arc<OnceLock<Thread>>,
    ) {
        if scripts_dir.is_none() {
            self.scripts.clear();
        }
        // Revoked permissions take effect even if reading the new files is
        // slow.
        self.scripts.retain(|script| {
            permissions
                .get(&script.script.name)
                .copied()
                .unwrap_or_default()
                == script.permissions
        });
        self.discovery
            .request(scripts_dir, permissions, render_thread_handle);
    }

    fn install_discovered_scripts(
        &mut self,
        update: DiscoveryUpdate,
    ) {
        if let Some(files) = update.files {
            let paths: BTreeSet<_> = files.iter().map(|file| &file.path).collect();
            self.scripts
                .retain(|handle| paths.contains(&handle.script.path));
        }
        for ScriptSource {
            file,
            source,
            permissions,
            render_thread,
        } in update.sources
        {
            let index = self
                .scripts
                .binary_search_by(|handle| handle.script.name.cmp(&file.name));
            let Some(source) = source.transpose() else {
                if let Ok(index) = index {
                    self.scripts.remove(index);
                }
                continue;
            };
            match index {
                Ok(index) => {
                    let handle = &self.scripts[index];
                    if handle.live.load(Ordering::Acquire)
                        && source
                            .as_ref()
                            .is_ok_and(|source| Some(source) == handle.source.as_ref())
                        && permissions == handle.permissions
                    {
                        continue;
                    }
                    self.scripts[index] = spawn_script(file, source, permissions, render_thread);
                }
                Err(index) => {
                    self.scripts.insert(
                        index,
                        spawn_script(file, source, permissions, render_thread),
                    );
                }
            }
        }
    }

    pub fn update(
        &mut self,
        mut input: ScriptInput,
    ) -> ScriptOutput {
        let discovered = self.discovery.poll(discovery::read_source);
        self.install_discovered_scripts(discovered);
        if let Some(previous) = &self.latest_input {
            input.generation = previous.generation;
            if input != *previous {
                input.generation = input.generation.wrapping_add(1);
            }
        }
        self.send_input(input.clone());
        let output = self.output_for(&input);
        self.latest_input = Some(input);
        output
    }

    fn send_input(
        &self,
        input: ScriptInput,
    ) -> bool {
        let mut delivered = true;
        for script in &self.scripts {
            if script.delivered.borrow().as_ref() == Some(&input) {
                continue;
            }
            match script.tx.try_send(input.clone()) {
                Ok(()) => *script.delivered.borrow_mut() = Some(input.clone()),
                Err(mpsc::TrySendError::Full(_)) => {
                    delivered = false;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {}
            }
        }
        delivered
    }

    pub fn is_empty(&self) -> bool {
        self.scripts.is_empty() && !self.discovery.is_pending()
    }

    pub fn forget_tab(
        &mut self,
        tab_id: u64,
    ) {
        for script in &mut self.scripts {
            script.tab_status.remove(&tab_id);
        }
    }

    fn output_for(
        &mut self,
        input: &ScriptInput,
    ) -> ScriptOutput {
        let mut merged = ScriptOutput::default();
        for script in &mut self.scripts {
            let output = script.output.load_full();
            if script.live.load(Ordering::Acquire) {
                let current = (output.tab_id == input.tab_id
                    && output.generation == input.generation)
                    .then_some(output.as_ref());
                if merged.title.is_none() {
                    merged.title = current.and_then(|output| output.title.clone());
                }
                let status = script.status_for(input, current);
                if merged.status_text.is_none() {
                    merged.status_text = status.cloned();
                }
            } else {
                script.tab_status.clear();
            }
            if output.error != script.last_error {
                if let Some(error) = &output.error {
                    log::warn!("lua script error in {}: {error}", script.script.name);
                }
                script.last_error.clone_from(&output.error);
            }
        }
        merged
    }
}

#[derive(Clone, Default)]
struct ScriptFile {
    name: String,
    path: PathBuf,
}

pub fn worker_executable() -> std::io::Result<PathBuf> {
    if cfg!(target_os = "linux") {
        // Resolving the link would lose access to the running image after
        // an upgrade atomically replaces the executable's original path.
        Ok(PathBuf::from("/proc/self/exe"))
    } else {
        std::env::current_exe()
    }
}

fn spawn_script(
    script: ScriptFile,
    worker_source: std::io::Result<String>,
    permissions: ScriptPermissions,
    render_thread_handle: Arc<OnceLock<Thread>>,
) -> ScriptHandle {
    let (tx, rx) = mpsc::sync_channel(1);
    let output = Arc::new(ArcSwap::from_pointee(ScriptOutput::default()));
    let thread_output = output.clone();
    let script_path = script.path.clone();
    let source = worker_source.as_ref().ok().cloned();
    let thread_name = format!("lua-script-{}", script.name);
    let builder = thread::Builder::new().name(thread_name);
    LIVE_SUPERVISORS.fetch_add(1, Ordering::AcqRel);
    let live = Arc::new(AtomicBool::new(true));
    let lifetime = SupervisorLifetime {
        live: live.clone(),
        render_thread: render_thread_handle.clone(),
    };
    if let Err(e) = builder.spawn(move || {
        let _lifetime = lifetime;
        let report = |message| {
            if publish_script_output_if_changed(&thread_output, message)
                && let Some(thread) = render_thread_handle.get()
            {
                thread.unpark();
            }
        };
        if let Err(error) = worker_executable().and_then(|executable| {
            let source = worker_source.map_err(|error| {
                std::io::Error::other(format!(
                    "could not read script {}: {error}",
                    script_path.display()
                ))
            })?;
            worker::supervise(
                &executable,
                &script_path,
                source,
                permissions,
                &rx,
                &report,
                &|| {
                    if let Some(thread) = render_thread_handle.get() {
                        thread.unpark();
                    }
                },
            )
        }) {
            report(ScriptOutput {
                error: Some(error.to_string()),
                ..ScriptOutput::default()
            });
        }
    }) {
        publish_script_output(
            &output,
            ScriptOutput {
                error: Some(format!("failed to spawn script thread: {e}")),
                ..ScriptOutput::default()
            },
        );
    }
    ScriptHandle {
        script,
        source,
        live,
        permissions,
        last_error: None,
        tx,
        output,
        delivered: Default::default(),
        tab_status: BTreeMap::new(),
    }
}

#[derive(Debug, Default)]
struct ScriptContext {
    input: ScriptInput,
    output: ScriptOutput,
}

fn run_script(
    script: ScriptFile,
    source: String,
    permissions: ScriptPermissions,
    rx: mpsc::Receiver<ScriptInput>,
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
    let context = Arc::new(Mutex::new(ScriptContext {
        input,
        ..ScriptContext::default()
    }));
    if let Err(e) = install_terminal_module(&lua, context.clone()) {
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

    if !publish(context_output(&context, None)) {
        return;
    }
    let mut next_update = Instant::now();
    loop {
        match rx.recv_timeout(next_update.saturating_duration_since(Instant::now())) {
            Ok(input) => {
                set_latest_script_input(&context, input);
                drain_pending_script_input(&context, &rx);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let update_started = Instant::now();
        budget.set(INSTRUCTION_CHECKS_PER_CALL);
        let result = call_update(&lua);
        let exhausted = budget.get() == 0;
        let error = result.err().map(|e| e.to_string());
        if !publish(context_output(&context, error)) || exhausted {
            break;
        }
        next_update = next_script_update_deadline(update_started, Instant::now());
    }
}

fn install_instruction_limit(lua: &Lua) -> mlua::Result<Rc<Cell<u32>>> {
    let remaining = Rc::new(Cell::new(INSTRUCTION_CHECKS_PER_CALL));
    let protected_call_budget = remaining.clone();
    let check =
        lua.create_function(move |_, ()| check_instruction_limit(&protected_call_budget))?;
    // A script must not be able to catch the limit error and start another
    // protected call. Check again after each pcall or xpcall returns.
    lua.load(
        r#"
        local check = ...
        local original_pcall, original_xpcall = pcall, xpcall
        local pack, unpack = table.pack, table.unpack
        local function checked_call(call, ...)
            check()
            local results = pack(call(...))
            check()
            return unpack(results, 1, results.n)
        end
        pcall = function(...) return checked_call(original_pcall, ...) end
        xpcall = function(...) return checked_call(original_xpcall, ...) end
        "#,
    )
    .call::<()>(check)?;
    let hook_budget = remaining.clone();
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(INSTRUCTION_CHECK_INTERVAL),
        move |_, _| {
            hook_budget.set(hook_budget.get().saturating_sub(1));
            check_instruction_limit(&hook_budget)?;
            Ok(VmState::Continue)
        },
    )?;
    Ok(remaining)
}

fn check_instruction_limit(remaining: &Cell<u32>) -> mlua::Result<()> {
    if remaining.get() == 0 {
        return Err(mlua::Error::runtime("script instruction limit exceeded"));
    }
    Ok(())
}

fn set_latest_script_input(
    context: &Arc<Mutex<ScriptContext>>,
    input: ScriptInput,
) {
    let mut context = context.lock();
    if context.input.tab_id != input.tab_id {
        context.output = ScriptOutput::default();
    }
    context.input = input;
}

fn drain_pending_script_input(
    context: &Arc<Mutex<ScriptContext>>,
    rx: &mpsc::Receiver<ScriptInput>,
) {
    while let Ok(input) = rx.try_recv() {
        set_latest_script_input(context, input);
    }
}

fn next_script_update_deadline(
    update_started: Instant,
    update_finished: Instant,
) -> Instant {
    update_started
        .checked_add(SCRIPT_IDLE_UPDATE_INTERVAL)
        .filter(|deadline| *deadline > update_finished)
        .unwrap_or(update_finished)
}

fn sandboxed_lua(permissions: ScriptPermissions) -> mlua::Result<Lua> {
    let mut libs = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8;
    if permissions.filesystem {
        libs |= StdLib::IO;
    }
    if permissions.shell
        || permissions.filesystem
        || permissions.process_info
        || permissions.resource_usage
    {
        libs |= StdLib::OS;
    }
    let lua = Lua::new_with(libs, LuaOptions::default())?;
    lua.set_memory_limit(MAX_LUA_BYTES)?;
    let globals = lua.globals();
    globals.set("print", Value::Nil)?;
    globals.set("warn", Value::Nil)?;
    globals.get::<Table>("string")?.set("dump", Value::Nil)?;
    restrict_chunk_loaders(&lua, permissions.filesystem)?;
    if !permissions.resource_usage {
        globals.set("collectgarbage", Value::Nil)?;
    }
    if !permissions.filesystem {
        globals.set("dofile", Value::Nil)?;
        globals.set("loadfile", Value::Nil)?;
    } else {
        let io = globals.get::<Table>("io")?;
        for name in [
            "stdin", "stdout", "stderr", "input", "output", "read", "write", "flush", "close",
            "lines",
        ] {
            io.set(name, Value::Nil)?;
        }
        io.set("popen", Value::Nil)?;
    }
    if let Ok(os) = globals.get::<Table>("os") {
        os.set("exit", Value::Nil)?;
        os.set("setlocale", Value::Nil)?;
        os.set("getenv", Value::Nil)?;
        if !permissions.shell {
            os.set("execute", Value::Nil)?;
        } else {
            let execute = lua.create_function(|_, command: Option<String>| {
                let Some(command) = command else {
                    return Ok((Some(true), None, None));
                };
                #[cfg(windows)]
                let mut child = {
                    use std::os::windows::process::CommandExt;
                    let mut child = std::process::Command::new("cmd.exe");
                    // /S strips the outer quotes so cmd receives the script's
                    // command string with its own quoting intact.
                    child
                        .args(["/D", "/S", "/C"])
                        .raw_arg(format!("\"{command}\""));
                    child
                };
                #[cfg(not(windows))]
                let mut child = {
                    let mut child = std::process::Command::new("/bin/sh");
                    child.args(["-c", &command]);
                    child
                };
                let status = child
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map_err(mlua::Error::external)?;
                let (kind, code) = match status.code() {
                    Some(code) => ("exit", code),
                    None => {
                        #[cfg(unix)]
                        let signal =
                            std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0);
                        #[cfg(not(unix))]
                        let signal = 0;
                        ("signal", signal)
                    }
                };
                Ok((status.success().then_some(true), Some(kind), Some(code)))
            })?;
            os.set("execute", execute)?;
        }
        if !permissions.filesystem {
            os.set("remove", Value::Nil)?;
            os.set("rename", Value::Nil)?;
            os.set("tmpname", Value::Nil)?;
        }
        if !permissions.process_info {
            os.set("date", Value::Nil)?;
            os.set("time", Value::Nil)?;
            os.set("difftime", Value::Nil)?;
        }
        if !permissions.resource_usage {
            os.set("clock", Value::Nil)?;
        }
    }
    Ok(lua)
}

fn restrict_chunk_loaders(
    lua: &Lua,
    filesystem: bool,
) -> mlua::Result<()> {
    // Keep the original loaders private and preserve the difference between an
    // omitted environment and an explicit nil environment.
    lua.load(
        r#"
        local filesystem = ...
        local original_load, original_loadfile = load, loadfile
        local find, raise, value_type = string.find, error, type
        local function text_mode(mode)
            if mode == nil or find(mode, 't', 1, true) then return 't' end
            return ''
        end

        load = function(chunk, name, mode, ...)
            return original_load(chunk, name, text_mode(mode), ...)
        end
        if filesystem then
            local function load_text_file(filename, mode, ...)
                if value_type(filename) ~= 'string' then
                    return nil, 'expected an explicit filename'
                end
                return original_loadfile(filename, text_mode(mode), ...)
            end
            loadfile = load_text_file
            dofile = function(filename)
                local fn, err = load_text_file(filename)
                if not fn then raise(err, 2) end
                return fn()
            end
        end
        "#,
    )
    .call(filesystem)
}

fn install_terminal_module(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
) -> mlua::Result<()> {
    let terminal = lua.create_table()?;
    terminal.set(
        "current_tab_title",
        current_tab_title_fn(lua, context.clone())?,
    )?;
    terminal.set("current_cwd", current_cwd_fn(lua, context.clone())?)?;
    terminal.set("tab_count", tab_count_fn(lua, context.clone())?)?;
    terminal.set(
        "active_tab_index",
        active_tab_index_fn(lua, context.clone())?,
    )?;
    terminal.set("info", info_fn(lua, context.clone())?)?;
    terminal.set(
        "set_current_tab_title",
        set_current_tab_title_fn(lua, context.clone())?,
    )?;
    terminal.set(
        "set_status_text",
        status_text_fn(lua, context.clone(), StatusText::Replace)?,
    )?;
    terminal.set(
        "append_status_text",
        status_text_fn(lua, context, StatusText::Append)?,
    )?;

    let terminal_key = lua.create_registry_value(terminal)?;
    let require = lua.create_function(move |lua, name: String| {
        if name == "terminal" {
            lua.registry_value::<Table>(&terminal_key)
        } else {
            Err(mlua::Error::RuntimeError(format!(
                "module {name:?} is not available"
            )))
        }
    })?;
    lua.globals().set("require", require)?;
    Ok(())
}

fn current_tab_title_fn(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.lock().input.tab_title.clone()))
}

fn current_cwd_fn(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.lock().input.cwd.clone()))
}

fn tab_count_fn(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.lock().input.tab_count))
}

fn active_tab_index_fn(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.lock().input.active_tab_index))
}

fn info_fn(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |lua, ()| {
        let input = context.lock().input.clone();
        let table = lua.create_table()?;
        table.set("tab_title", input.tab_title)?;
        table.set("cwd", input.cwd)?;
        table.set("tab_count", input.tab_count)?;
        table.set("active_tab_index", input.active_tab_index)?;
        Ok(table)
    })
}

fn set_current_tab_title_fn(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, value: Value| {
        context.lock().output.title = lua_optional_text(value)?;
        Ok(())
    })
}

fn status_text_fn(
    lua: &Lua,
    context: Arc<Mutex<ScriptContext>>,
    mode: fn(String) -> StatusText,
) -> mlua::Result<Function> {
    lua.create_function(move |_, value: Value| {
        context.lock().output.status_text = lua_optional_text(value)?.map(mode);
        Ok(())
    })
}

fn lua_optional_text(value: Value) -> mlua::Result<Option<String>> {
    match value {
        Value::Nil => Ok(None),
        Value::String(s) => Ok(Some(clamp_script_text(s.to_str()?.as_ref()))),
        other => Err(mlua::Error::RuntimeError(format!(
            "expected string or nil, got {}",
            other.type_name()
        ))),
    }
}

fn clamp_script_text(text: &str) -> String {
    if text.len() <= MAX_SCRIPT_TEXT_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_SCRIPT_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn call_update(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    match globals.get::<Value>("update")? {
        Value::Function(update) => update.call::<()>(()),
        Value::Nil => Ok(()),
        other => Err(mlua::Error::RuntimeError(format!(
            "global update must be a function, got {}",
            other.type_name()
        ))),
    }
}

fn context_output(
    context: &Arc<Mutex<ScriptContext>>,
    error: Option<String>,
) -> ScriptOutput {
    let context = context.lock();
    let mut script_output = context.output.clone();
    script_output.tab_id = context.input.tab_id;
    script_output.generation = context.input.generation;
    script_output.error = error;
    script_output
}

fn publish_script_output(
    output: &ArcSwap<ScriptOutput>,
    script_output: ScriptOutput,
) {
    output.store(Arc::new(script_output));
}

fn publish_script_output_if_changed(
    output: &ArcSwap<ScriptOutput>,
    script_output: ScriptOutput,
) -> bool {
    if output.load().as_ref() == &script_output {
        return false;
    }
    publish_script_output(output, script_output);
    true
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn poll_discovery_until(
        runtime: &mut ScriptRuntime,
        read_source: impl Fn(&Path) -> std::io::Result<Option<String>> + Clone + Send + 'static,
        ready: impl Fn(&ScriptRuntime) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let update = runtime.discovery.poll(read_source.clone());
            runtime.install_discovered_scripts(update);
            if ready(runtime) {
                return;
            }
            assert!(Instant::now() < deadline, "Lua discovery stalled");
            thread::park_timeout(Duration::from_millis(1));
        }
    }

    #[test]
    fn replacing_the_scripts_directory_with_a_file_unloads_scripts() {
        let root = tempfile::tempdir().unwrap();
        let scripts = root.path().join("scripts");
        fs::create_dir(&scripts).unwrap();
        fs::write(scripts.join("example.lua"), "return 1").unwrap();
        let permissions = BTreeMap::new();
        let mut runtime =
            ScriptRuntime::discover(Some(scripts.clone()), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 1);

        fs::rename(&scripts, root.path().join("retired")).unwrap();
        fs::write(&scripts, "").unwrap();
        runtime.reload(Some(scripts), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert!(runtime.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_launch_can_reopen_the_executable_after_atomic_replacement() {
        const CHILD: &str = "TERM41_TEST_REPLACED_WORKER_EXECUTABLE";
        const TEST: &str =
            "scripting::tests::worker_launch_can_reopen_the_executable_after_atomic_replacement";
        let running = std::env::current_exe().unwrap();
        if std::env::var_os(CHILD).as_deref() == Some(running.as_os_str())
            && running
                .file_name()
                .is_some_and(|name| name == "worker-test")
        {
            let replacement = running.with_file_name("replacement");
            std::fs::File::create_new(&replacement).unwrap();
            std::fs::rename(replacement, running).unwrap();
            let child = std::process::Command::new(worker_executable().unwrap())
                .args(["--exact", TEST, "--list"])
                .output()
                .unwrap();
            assert!(child.status.success());
            assert!(String::from_utf8(child.stdout).unwrap().contains(TEST));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let copy = root.path().join("worker-test");
        if std::fs::hard_link(&running, &copy).is_err() {
            std::fs::copy(&running, &copy).unwrap();
        }
        let child = std::process::Command::new(&copy)
            .args(["--exact", TEST])
            .env(CHILD, copy.canonicalize().unwrap())
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_uninspectable_entry_does_not_hide_healthy_script_updates() {
        let root = tempfile::tempdir().unwrap();
        let changed = root.path().join("changed.lua");
        let removed = root.path().join("removed.lua");
        fs::write(&changed, "return 1").unwrap();
        fs::write(&removed, "return 2").unwrap();
        let mut runtime = ScriptRuntime::discover(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 2);
        std::os::unix::fs::symlink("loop.lua", root.path().join("loop.lua")).unwrap();
        fs::write(&changed, "return 3").unwrap();
        fs::remove_file(removed).unwrap();
        runtime.reload(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 1);
        assert_eq!(runtime.scripts[0].script.path, changed);
        assert_eq!(runtime.scripts[0].source.as_deref(), Some("return 3"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_and_rescans_skip_open_writers_without_delaying_healthy_scripts() {
        use std::io::Write as _;

        let root = tempfile::tempdir().unwrap();
        let busy = root.path().join("a-busy.lua");
        let healthy = root.path().join("b-healthy.lua");
        let mut writer = fs::File::create(&busy).unwrap();
        writeln!(writer, "local value = 'finished'").unwrap();
        assert_eq!(
            discovery::read_source(&busy).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        fs::write(&healthy, "return 1").unwrap();
        let permissions = BTreeMap::new();
        let mut runtime =
            ScriptRuntime::discover(Some(root.path().to_owned()), &permissions, Arc::default());
        let assert_healthy = |runtime: &ScriptRuntime, source| {
            assert!(
                runtime
                    .scripts
                    .iter()
                    .all(|script| script.script.path != busy)
            );
            runtime
                .scripts
                .first()
                .is_some_and(|script| script.source.as_deref() == Some(source))
        };
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            assert_healthy(runtime, "return 1")
        });
        fs::write(&healthy, "return 2").unwrap();
        runtime.reload(Some(root.path().to_owned()), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            assert_healthy(runtime, "return 2")
        });

        writeln!(writer, "return value").unwrap();
        drop(writer);
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts.len(), 2);
        assert_eq!(runtime.scripts[0].script.path, busy);
        assert_eq!(
            runtime.scripts[0].source.as_deref(),
            Some("local value = 'finished'\nreturn value\n")
        );
    }

    #[test]
    fn stalled_script_reads_do_not_hold_up_other_scripts_or_newer_scans() {
        let root = tempfile::tempdir().unwrap();
        let stalled = root.path().join("a-stalled.lua");
        let healthy = root.path().join("b-healthy.lua");
        fs::write(&stalled, "return 'new'").unwrap();
        fs::write(&healthy, "return 1").unwrap();
        let (release, blocked) = mpsc::channel();
        let blocked = Arc::new(Mutex::new(Some(blocked)));
        let reads = Arc::new(AtomicUsize::new(0));
        let started = reads.clone();
        let read_source = move |path: &Path| {
            if path.file_name().unwrap() == "a-stalled.lua" {
                started.fetch_add(1, Ordering::AcqRel);
                let blocked = blocked.lock().take();
                if let Some(blocked) = blocked {
                    let _ = blocked.recv();
                    return Ok(Some("return 'old'".into()));
                }
            }
            discovery::read_source(path)
        };
        let permissions = BTreeMap::new();
        let mut runtime =
            ScriptRuntime::discover(Some(root.path().to_owned()), &permissions, Arc::default());
        poll_discovery_until(&mut runtime, read_source.clone(), |runtime| {
            reads.load(Ordering::Acquire) == 1
                && runtime
                    .scripts
                    .first()
                    .is_some_and(|script| script.source.as_deref() == Some("return 1"))
        });
        for version in 2..=6 {
            let updated = format!("return {version}");
            fs::write(&healthy, &updated).unwrap();
            runtime.reload(Some(root.path().to_owned()), &permissions, Arc::default());
            poll_discovery_until(&mut runtime, read_source.clone(), |runtime| {
                runtime.scripts.len() == 1
                    && runtime.scripts[0].source.as_deref() == Some(updated.as_str())
            });
            assert_eq!(reads.load(Ordering::Acquire), 1);
        }

        release.send(()).unwrap();
        poll_discovery_until(&mut runtime, read_source, |runtime| {
            assert!(
                runtime
                    .scripts
                    .iter()
                    .all(|script| { script.source.as_deref() != Some("return 'old'") })
            );
            !runtime.discovery.is_pending()
        });
        assert_eq!(runtime.scripts[0].script.path, stalled);
        assert_eq!(runtime.scripts[0].source.as_deref(), Some("return 'new'"));
        assert_eq!(runtime.scripts[1].script.path, healthy);
        assert_eq!(reads.load(Ordering::Acquire), 2);
    }

    #[test]
    fn sandbox_only_loads_text_chunks() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        lua.load(
            r#"
            assert(string.dump == nil)
            assert(load("return x", nil, "bt", { x = 42 })() == 42)
            local fn, err = load("\27Lua", nil, "b")
            assert(fn == nil and err:find("binary"))
            "#,
        )
        .exec()
        .unwrap();
    }

    #[test]
    fn default_sandbox_does_not_expose_filesystem_helpers() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        let globals = lua.globals();

        assert!(matches!(
            globals.get::<Value>("dofile").unwrap(),
            Value::Nil
        ));
        assert!(matches!(
            globals.get::<Value>("loadfile").unwrap(),
            Value::Nil
        ));
        assert!(matches!(
            globals.get::<Value>("collectgarbage").unwrap(),
            Value::Nil
        ));
        assert!(globals.get::<Table>("io").is_err());
    }

    #[test]
    fn filesystem_scripts_need_shell_permission_to_launch_processes() {
        for shell in [false, true] {
            let lua = sandboxed_lua(ScriptPermissions {
                filesystem: true,
                shell,
                ..ScriptPermissions::default()
            })
            .unwrap();
            let globals = lua.globals();
            let io = globals.get::<Table>("io").unwrap();
            let os = globals.get::<Table>("os").unwrap();

            assert!(matches!(
                io.get::<Value>("open").unwrap(),
                Value::Function(_)
            ));
            for name in ["popen", "stdin", "stdout", "stderr", "read"] {
                assert!(io.get::<Value>(name).unwrap().is_nil(), "io.{name}");
            }
            assert!(matches!(
                (shell, os.get::<Value>("execute").unwrap()),
                (false, Value::Nil) | (true, Value::Function(_))
            ));
        }
    }

    #[test]
    fn sys_info_example_runs_with_filesystem_permission_only() {
        let lua = sandboxed_lua(ScriptPermissions {
            filesystem: true,
            ..ScriptPermissions::default()
        })
        .unwrap();
        let context = Arc::new(Mutex::new(ScriptContext::default()));
        install_terminal_module(&lua, context.clone()).unwrap();

        lua.load(include_str!("../examples/sys_info.lua"))
            .set_name("sys_info.lua")
            .exec()
            .unwrap();
        call_update(&lua).unwrap();

        let context = context.lock();
        let Some(StatusText::Append(status)) = &context.output.status_text else {
            panic!("sys_info should append its status text");
        };
        assert!(status.contains("CPU"));
        assert!(status.contains("MEM"));
    }

    #[test]
    fn sys_info_does_not_count_linux_guest_time_twice() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        let context = Arc::new(Mutex::new(ScriptContext::default()));
        install_terminal_module(&lua, context.clone()).unwrap();
        lua.load(
            r#"
            local next_sample = 0
            local samples = {"cpu 0 0 0 0 0 0 0 0 0 0", "cpu 50 0 0 50 0 0 0 0 40 0"}
            io = {open = function(path)
                if path ~= "/proc/stat" then return nil end
                next_sample = next_sample + 1
                return {read = function() return samples[next_sample] end, close = function() end}
            end}
        "#,
        )
        .exec()
        .unwrap();
        lua.load(include_str!("../examples/sys_info.lua"))
            .exec()
            .unwrap();
        call_update(&lua).unwrap();
        match &context.lock().output.status_text {
            Some(StatusText::Append(status)) => assert!(status.contains("CPU 50%"), "{status}"),
            other => panic!("missing status: {other:?}"),
        }
    }

    #[test]
    fn resource_usage_permission_exposes_collectgarbage_and_os_clock() {
        let lua = sandboxed_lua(ScriptPermissions {
            resource_usage: true,
            ..ScriptPermissions::default()
        })
        .unwrap();
        let globals = lua.globals();

        assert!(matches!(
            globals.get::<Value>("collectgarbage").unwrap(),
            Value::Function(_)
        ));
        let os = globals.get::<Table>("os").unwrap();
        assert!(matches!(
            os.get::<Value>("clock").unwrap(),
            Value::Function(_)
        ));
        assert!(matches!(os.get::<Value>("time").unwrap(), Value::Nil));
    }

    #[test]
    fn terminal_module_reads_input_and_records_output() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        let context = Arc::new(Mutex::new(ScriptContext {
            input: ScriptInput {
                tab_title: Some("build".to_owned()),
                cwd: Some("/tmp/project".to_owned()),
                tab_count: 3,
                active_tab_index: 2,
                ..ScriptInput::default()
            },
            output: ScriptOutput::default(),
        }));
        install_terminal_module(&lua, context.clone()).unwrap();

        lua.load(
            r#"
local terminal = require("terminal")
terminal.set_current_tab_title(terminal.current_tab_title() .. " ok")
terminal.set_status_text(terminal.current_cwd())
"#,
        )
        .exec()
        .unwrap();

        let output = &context.lock().output;
        assert_eq!(output.title.as_deref(), Some("build ok"));
        assert_eq!(
            output.status_text,
            Some(StatusText::Replace("/tmp/project".to_owned()))
        );
    }

    #[test]
    fn a_top_level_status_survives_same_tab_directory_changes() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        let context = Arc::new(Mutex::new(ScriptContext {
            input: ScriptInput {
                tab_id: 1,
                generation: 1,
                cwd: Some("/old".into()),
                ..Default::default()
            },
            ..Default::default()
        }));
        install_terminal_module(&lua, context.clone()).unwrap();
        lua.load(r#"require("terminal").set_status_text("build ready")"#)
            .exec()
            .unwrap();

        let mut input = context.lock().input.clone();
        input.cwd = Some("/new".into());
        input.generation = 2;
        set_latest_script_input(&context, input.clone());
        let output = context_output(&context, None);
        assert_eq!(output.generation, 2);
        assert_eq!(
            output.status_text,
            Some(StatusText::Replace("build ready".into()))
        );

        input.tab_id = 2;
        set_latest_script_input(&context, input);
        assert!(context_output(&context, None).status_text.is_none());
    }

    #[test]
    fn publishing_unchanged_output_does_not_store_again() {
        let output = ArcSwap::from_pointee(ScriptOutput {
            title: Some("build".to_owned()),
            status_text: Some(StatusText::Replace("ok".to_owned())),
            ..ScriptOutput::default()
        });

        assert!(!publish_script_output_if_changed(
            &output,
            ScriptOutput {
                title: Some("build".to_owned()),
                status_text: Some(StatusText::Replace("ok".to_owned())),
                ..ScriptOutput::default()
            }
        ));
        assert!(publish_script_output_if_changed(
            &output,
            ScriptOutput {
                title: Some("build".to_owned()),
                status_text: Some(StatusText::Append("ok".to_owned())),
                ..ScriptOutput::default()
            }
        ));
        assert_eq!(
            output.load().status_text,
            Some(StatusText::Append("ok".to_owned()))
        );
    }

    #[test]
    fn next_script_update_deadline_throttles_fast_updates() {
        let started = Instant::now();
        let finished = started + Duration::from_millis(10);

        assert_eq!(
            next_script_update_deadline(started, finished),
            started + SCRIPT_IDLE_UPDATE_INTERVAL
        );
    }

    #[test]
    fn next_script_update_deadline_keeps_slow_updates_continuous() {
        let started = Instant::now();
        let finished = started + SCRIPT_IDLE_UPDATE_INTERVAL + Duration::from_millis(10);

        assert_eq!(next_script_update_deadline(started, finished), finished);
    }

    #[test]
    fn a_rescan_replaces_changed_workers_and_keeps_unchanged_mailboxes() {
        fn script(
            root: &Path,
            name: &str,
        ) -> (ScriptHandle, mpsc::Receiver<ScriptInput>) {
            let (tx, rx) = mpsc::sync_channel(1);
            (
                ScriptHandle {
                    script: ScriptFile {
                        name: name.to_owned(),
                        path: root.join(format!("{name}.lua")),
                    },
                    source: Some("return true".to_owned()),
                    live: Arc::new(AtomicBool::new(true)),
                    permissions: ScriptPermissions::default(),
                    tx,
                    output: Arc::new(ArcSwap::from_pointee(ScriptOutput::default())),
                    delivered: Default::default(),
                    tab_status: BTreeMap::new(),
                    last_error: None,
                },
                rx,
            )
        }

        let root = tempfile::tempdir().unwrap();
        let (kept, kept_mailbox) = script(root.path(), "kept");
        let (removed, removed_mailbox) = script(root.path(), "removed");
        let (changed, changed_mailbox) = script(root.path(), "changed");
        let (stopped, stopped_mailbox) = script(root.path(), "stopped");
        stopped.live.store(false, Ordering::Release);
        fs::write(&kept.script.path, "return true").unwrap();
        fs::write(&changed.script.path, "return false").unwrap();
        fs::write(&stopped.script.path, "return true").unwrap();
        let mut runtime = ScriptRuntime {
            scripts: vec![changed, kept, removed, stopped],
            ..ScriptRuntime::default()
        };
        runtime.reload(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        poll_discovery_until(&mut runtime, discovery::read_source, |runtime| {
            !runtime.discovery.is_pending()
        });

        let input = ScriptInput {
            tab_id: 7,
            ..Default::default()
        };
        runtime.update(input.clone());
        assert_eq!(kept_mailbox.try_recv().unwrap(), input);
        assert!(matches!(
            removed_mailbox.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            changed_mailbox.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            stopped_mailbox.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert_eq!(runtime.scripts.len(), 3);
        assert_eq!(runtime.scripts[0].source.as_deref(), Some("return false"));

        runtime.update(input);
        assert!(matches!(
            kept_mailbox.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn disabling_scripts_discards_a_superseded_discovery() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("disabled.lua"), "return true").unwrap();
        let mut runtime = ScriptRuntime::discover(
            Some(root.path().to_owned()),
            &BTreeMap::new(),
            Arc::default(),
        );
        assert!(!runtime.is_empty());
        runtime.reload(None, &BTreeMap::new(), Arc::default());
        runtime.update(ScriptInput::default());
        assert!(runtime.is_empty());
    }

    #[test]
    fn send_input_reports_full_script_mailboxes() {
        let (tx, _rx) = mpsc::sync_channel(1);
        tx.try_send(ScriptInput::default()).unwrap();
        let runtime = ScriptRuntime {
            scripts: vec![ScriptHandle {
                script: ScriptFile {
                    name: "status".to_owned(),
                    ..ScriptFile::default()
                },
                source: None,
                live: Arc::new(AtomicBool::new(true)),
                permissions: ScriptPermissions::default(),
                last_error: None,
                tx,
                output: Arc::new(ArcSwap::from_pointee(ScriptOutput::default())),
                delivered: Default::default(),
                tab_status: BTreeMap::new(),
            }],
            ..ScriptRuntime::default()
        };

        assert!(!runtime.send_input(ScriptInput {
            tab_title: Some("build".to_owned()),
            cwd: None,
            tab_count: 1,
            active_tab_index: 1,
            ..ScriptInput::default()
        }));
    }

    fn status_runtime() -> (
        ScriptRuntime,
        mpsc::Receiver<ScriptInput>,
        Arc<ArcSwap<ScriptOutput>>,
    ) {
        let (tx, rx) = mpsc::sync_channel(1);
        let output = Arc::new(ArcSwap::from_pointee(ScriptOutput::default()));
        let runtime = ScriptRuntime {
            scripts: vec![ScriptHandle {
                script: ScriptFile {
                    name: "project".to_owned(),
                    ..ScriptFile::default()
                },
                source: None,
                live: Arc::new(AtomicBool::new(true)),
                permissions: ScriptPermissions::default(),
                last_error: None,
                tx,
                output: output.clone(),
                delivered: Default::default(),
                tab_status: BTreeMap::new(),
            }],
            ..ScriptRuntime::default()
        };
        (runtime, rx, output)
    }

    #[test]
    fn closed_tabs_and_stopped_workers_discard_saved_status() {
        let (mut runtime, rx, output) = status_runtime();
        for tab_id in [1, 2] {
            let input = ScriptInput {
                tab_id,
                ..Default::default()
            };
            runtime.update(input.clone());
            let request = rx.recv().unwrap();
            output.store(Arc::new(ScriptOutput {
                tab_id,
                generation: request.generation,
                status_text: Some(StatusText::Replace(tab_id.to_string())),
                ..Default::default()
            }));
            assert!(runtime.update(input).status_text.is_some());
        }
        runtime.forget_tab(1);
        assert_eq!(
            runtime
                .update(ScriptInput {
                    tab_id: 1,
                    ..Default::default()
                })
                .status_text,
            None
        );
        rx.recv().unwrap();
        runtime.scripts[0].live.store(false, Ordering::Release);
        assert_eq!(
            runtime
                .update(ScriptInput {
                    tab_id: 2,
                    ..Default::default()
                })
                .status_text,
            None
        );
    }

    #[test]
    fn stopped_workers_discard_titles_for_the_current_snapshot() {
        let (mut runtime, rx, output) = status_runtime();
        let input = ScriptInput {
            tab_id: 1,
            ..Default::default()
        };
        runtime.update(input.clone());
        let request = rx.recv().unwrap();
        output.store(Arc::new(ScriptOutput {
            tab_id: request.tab_id,
            generation: request.generation,
            title: Some("Build".into()),
            ..Default::default()
        }));
        assert_eq!(
            runtime.update(input.clone()).title.as_deref(),
            Some("Build")
        );

        runtime.scripts[0].live.store(false, Ordering::Release);
        assert_eq!(runtime.update(input), ScriptOutput::default());
    }

    #[test]
    fn tab_switch_preserves_matching_status_until_the_worker_replies() {
        let (mut runtime, rx, output) = status_runtime();
        let a = ScriptInput {
            tab_id: 1,
            ..Default::default()
        };
        let b = ScriptInput {
            tab_id: 2,
            ..Default::default()
        };
        runtime.update(a.clone());
        let first = rx.recv().unwrap();
        output.store(Arc::new(ScriptOutput {
            tab_id: first.tab_id,
            generation: first.generation,
            title: Some("Project A".into()),
            status_text: Some(StatusText::Replace("A".into())),
            ..Default::default()
        }));
        assert_eq!(
            runtime.update(a.clone()).title.as_deref(),
            Some("Project A")
        );
        assert_eq!(runtime.update(b.clone()), ScriptOutput::default());
        let second = rx.recv().unwrap();
        output.store(Arc::new(ScriptOutput {
            tab_id: second.tab_id,
            generation: second.generation,
            status_text: Some(StatusText::Append("B".into())),
            ..Default::default()
        }));
        assert_eq!(
            runtime.update(b.clone()).status_text,
            Some(StatusText::Append("B".into()))
        );

        let pending = runtime.update(a.clone());
        assert_eq!(pending.title, None);
        assert_eq!(pending.status_text, Some(StatusText::Replace("A".into())));
        let refresh = rx.recv().unwrap();
        output.store(Arc::new(ScriptOutput {
            tab_id: first.tab_id,
            generation: first.generation,
            title: Some("Old title".into()),
            status_text: Some(StatusText::Replace("Late reply".into())),
            ..Default::default()
        }));
        assert_eq!(runtime.update(a.clone()), pending);

        output.store(Arc::new(ScriptOutput {
            tab_id: refresh.tab_id,
            generation: refresh.generation,
            ..Default::default()
        }));
        assert_eq!(runtime.update(a), ScriptOutput::default());
        assert_eq!(
            runtime.update(ScriptInput {
                cwd: Some("/changed".into()),
                ..b
            }),
            ScriptOutput::default()
        );
    }
}
