use std::cell::Cell;
use std::rc::Rc;

use config41::ScriptPermissions;
use mlua::HookTriggers;
use mlua::Lua;
use mlua::LuaOptions;
use mlua::StdLib;
use mlua::Table;
use mlua::Value;
use mlua::VmState;
const MAX_LUA_BYTES: usize = 16 * 1024 * 1024;
const INSTRUCTION_CHECK_INTERVAL: u32 = 1000;
pub(super) const INSTRUCTION_CHECKS_PER_CALL: u32 = 1000;

pub(super) fn install_instruction_limit(lua: &Lua) -> mlua::Result<Rc<Cell<u32>>> {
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

pub(super) fn sandboxed_lua(permissions: ScriptPermissions) -> mlua::Result<Lua> {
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
    configure_io_table(&globals, permissions.filesystem)?;
    configure_os_table(&lua, &globals, permissions)?;
    Ok(lua)
}

fn configure_io_table(
    globals: &Table,
    filesystem: bool,
) -> mlua::Result<()> {
    if !filesystem {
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
    Ok(())
}

fn configure_os_table(
    lua: &Lua,
    globals: &Table,
    permissions: ScriptPermissions,
) -> mlua::Result<()> {
    if let Ok(os) = globals.get::<Table>("os") {
        os.set("exit", Value::Nil)?;
        os.set("setlocale", Value::Nil)?;
        os.set("getenv", Value::Nil)?;
        if !permissions.shell {
            os.set("execute", Value::Nil)?;
        } else {
            let execute = lua.create_function(|_, command| run_shell_command(command))?;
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
    Ok(())
}

type ShellResult = (Option<bool>, Option<&'static str>, Option<i32>);

fn run_shell_command(command: Option<String>) -> mlua::Result<ShellResult> {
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
            let signal = std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0);
            #[cfg(not(unix))]
            let signal = 0;
            ("signal", signal)
        }
    };
    Ok((status.success().then_some(true), Some(kind), Some(code)))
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
