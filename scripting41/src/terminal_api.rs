use std::cell::RefCell;
use std::rc::Rc;

use mlua::Function;
use mlua::Lua;
use mlua::Table;
use mlua::Value;

use crate::MAX_SCRIPT_TEXT_BYTES;
use crate::ScriptOutput;
use crate::StatusText;
use crate::WorkerInput;
#[derive(Debug, Default)]
pub(super) struct ScriptContext {
    input: WorkerInput,
    output: ScriptOutput,
}

impl ScriptContext {
    pub(super) fn new(input: WorkerInput) -> Self {
        Self {
            input,
            ..Self::default()
        }
    }
}

fn set_latest_script_input(
    context: &Rc<RefCell<ScriptContext>>,
    input: WorkerInput,
) {
    let mut context = context.borrow_mut();
    if context.input.input.tab_id != input.input.tab_id {
        context.output = ScriptOutput::default();
    }
    context.input = input;
}

pub(super) fn install_terminal_module(
    lua: &Lua,
    context: Rc<RefCell<ScriptContext>>,
    permissions: config41::ScriptPermissions,
) -> mlua::Result<()> {
    let terminal = lua.create_table()?;
    if permissions.resource_usage {
        match sysinfo::System::new() {
            Ok(system) => terminal.set("system_usage", system_usage_fn(lua, system)?)?,
            Err(error) => log::warn!("Cannot sample system usage: {error}"),
        }
    }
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

fn system_usage_fn(
    lua: &Lua,
    mut system: sysinfo::System,
) -> mlua::Result<Function> {
    let mut sampled = None;
    let mut cpu = None;
    lua.create_function_mut(move |lua, ()| {
        let now = std::time::Instant::now();
        if sampled
            .is_none_or(|last| now.duration_since(last) >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL)
        {
            system.refresh_cpu_usage();
            system.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
            // CPU usage is a delta. The first sample only sets the baseline.
            if sampled.is_some() && !system.cpus().is_empty() {
                cpu = Some(system.global_cpu_usage().clamp(0.0, 100.0));
            }
            sampled = Some(now);
        }
        let sample = lua.create_table()?;
        sample.set("cpu_percent", cpu)?;
        sample.set("used_bytes", system.used_memory())?;
        sample.set("total_bytes", system.total_memory())?;
        Ok(sample)
    })
}

fn current_tab_title_fn(
    lua: &Lua,
    context: Rc<RefCell<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.borrow().input.input.tab_title.clone()))
}

fn current_cwd_fn(
    lua: &Lua,
    context: Rc<RefCell<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.borrow().input.input.cwd.clone()))
}

fn tab_count_fn(
    lua: &Lua,
    context: Rc<RefCell<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.borrow().input.input.tab_count))
}

fn active_tab_index_fn(
    lua: &Lua,
    context: Rc<RefCell<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, ()| Ok(context.borrow().input.input.active_tab_index))
}

fn info_fn(
    lua: &Lua,
    context: Rc<RefCell<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |lua, ()| {
        let input = context.borrow().input.input.clone();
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
    context: Rc<RefCell<ScriptContext>>,
) -> mlua::Result<Function> {
    lua.create_function(move |_, value: Value| {
        context.borrow_mut().output.title = lua_optional_text(value)?;
        Ok(())
    })
}

fn status_text_fn(
    lua: &Lua,
    context: Rc<RefCell<ScriptContext>>,
    mode: fn(String) -> StatusText,
) -> mlua::Result<Function> {
    lua.create_function(move |_, value: Value| {
        context.borrow_mut().output.status_text = lua_optional_text(value)?.map(mode);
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
    text[..text.floor_char_boundary(MAX_SCRIPT_TEXT_BYTES)].to_owned()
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

pub(super) fn update_script_output(
    lua: &Lua,
    context: &Rc<RefCell<ScriptContext>>,
    input: WorkerInput,
) -> mlua::Result<ScriptOutput> {
    set_latest_script_input(context, input);
    let previous = context.borrow().output.clone();
    if let Err(error) = call_update(lua) {
        context.borrow_mut().output = previous;
        return Err(error);
    }
    Ok(context_output(context, None))
}

pub(super) fn context_output(
    context: &Rc<RefCell<ScriptContext>>,
    error: Option<String>,
) -> ScriptOutput {
    let context = context.borrow();
    let mut script_output = context.output.clone();
    script_output.tab_id = context.input.input.tab_id;
    script_output.generation = context.input.generation;
    script_output.error = error;
    script_output
}

#[cfg(test)]
mod tests {
    use config41::ScriptPermissions;

    use super::*;
    use crate::ScriptInput;
    use crate::sandbox::sandboxed_lua;
    #[test]
    fn sys_info_example_runs_with_filesystem_permission_only() {
        let lua = sandboxed_lua(ScriptPermissions {
            filesystem: true,
            ..ScriptPermissions::default()
        })
        .unwrap();
        let context = Rc::new(RefCell::new(ScriptContext::default()));
        install_terminal_module(
            &lua,
            context.clone(),
            ScriptPermissions {
                filesystem: true,
                ..Default::default()
            },
        )
        .unwrap();
        lua.load("assert(require('terminal').system_usage == nil)")
            .exec()
            .unwrap();

        lua.load(include_str!("../../examples/sys_info.lua"))
            .set_name("sys_info.lua")
            .exec()
            .unwrap();
        call_update(&lua).unwrap();

        let context = context.borrow();
        let Some(StatusText::Append(status)) = &context.output.status_text else {
            panic!("sys_info should append its status text");
        };
        assert!(status.contains("CPU"));
        assert!(status.contains("MEM"));
    }

    #[test]
    fn system_usage_needs_only_resource_permission() {
        let permissions = ScriptPermissions {
            resource_usage: true,
            ..Default::default()
        };
        let lua = sandboxed_lua(permissions).unwrap();
        let context = Rc::new(RefCell::new(ScriptContext::default()));
        install_terminal_module(&lua, context.clone(), permissions).unwrap();
        lua.load(
            "local s = require('terminal').system_usage(); assert(s.cpu_percent == nil and \
             s.total_bytes > 0 and s.used_bytes <= s.total_bytes)",
        )
        .exec()
        .unwrap();
        lua.load(include_str!("../../examples/sys_info.lua"))
            .exec()
            .unwrap();
        assert!(
            matches!(&context.borrow().output.status_text, Some(StatusText::Append(text)) if text.contains("GiB"))
        );
    }

    #[test]
    fn sys_info_does_not_count_linux_guest_time_twice() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        let context = Rc::new(RefCell::new(ScriptContext::default()));
        install_terminal_module(&lua, context.clone(), ScriptPermissions::default()).unwrap();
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
        lua.load(include_str!("../../examples/sys_info.lua"))
            .exec()
            .unwrap();
        call_update(&lua).unwrap();
        match &context.borrow().output.status_text {
            Some(StatusText::Append(status)) => assert!(status.contains("CPU 50%"), "{status}"),
            other => panic!("missing status: {other:?}"),
        }
    }

    #[test]
    fn terminal_module_reads_input_and_records_output() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        let context = Rc::new(RefCell::new(ScriptContext {
            input: WorkerInput {
                input: ScriptInput {
                    tab_title: Some("build".to_owned()),
                    cwd: Some("/tmp/project".to_owned()),
                    tab_count: 3,
                    active_tab_index: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
            output: ScriptOutput::default(),
        }));
        install_terminal_module(&lua, context.clone(), ScriptPermissions::default()).unwrap();

        lua.load(
            r#"
local terminal = require("terminal")
terminal.set_current_tab_title(terminal.current_tab_title() .. " ok")
terminal.set_status_text(terminal.current_cwd())
"#,
        )
        .exec()
        .unwrap();

        let output = &context.borrow().output;
        assert_eq!(output.title.as_deref(), Some("build ok"));
        assert_eq!(
            output.status_text,
            Some(StatusText::Replace("/tmp/project".to_owned()))
        );
    }

    #[test]
    fn a_top_level_status_survives_same_tab_directory_changes() {
        let lua = sandboxed_lua(ScriptPermissions::default()).unwrap();
        let context = Rc::new(RefCell::new(ScriptContext {
            input: WorkerInput {
                generation: 1,
                input: ScriptInput {
                    tab_id: 1,
                    cwd: Some("/old".into()),
                    ..Default::default()
                },
            },
            ..Default::default()
        }));
        install_terminal_module(&lua, context.clone(), ScriptPermissions::default()).unwrap();
        lua.load(r#"require("terminal").set_status_text("build ready")"#)
            .exec()
            .unwrap();

        let mut input = context.borrow().input.clone();
        input.input.cwd = Some("/new".into());
        input.generation = 2;
        set_latest_script_input(&context, input.clone());
        let output = context_output(&context, None);
        assert_eq!(output.generation, 2);
        assert_eq!(
            output.status_text,
            Some(StatusText::Replace("build ready".into()))
        );

        input.input.tab_id = 2;
        set_latest_script_input(&context, input);
        assert!(context_output(&context, None).status_text.is_none());
    }
}
