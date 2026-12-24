use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;

pub const MAX_ACTIVE_SCRIPTS: usize = 8;

#[derive(Default)]
pub struct LuaScriptPaths {
    pub files: BTreeMap<String, PathBuf>,
    pub skipped: usize,
}

/// List top-level Lua entries in name order, keeping at most eight paths.
/// Resolve file types and symlink targets after selection.
pub fn list_lua_scripts(directory: &Path) -> io::Result<LuaScriptPaths> {
    let entries = match directory.read_dir() {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(LuaScriptPaths::default());
        }
        Err(error) => return Err(error),
    };
    let mut selected = LuaScriptPaths::default();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "lua")
            && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
        {
            selected.files.insert(name.to_owned(), path);
            if selected.files.len() > MAX_ACTIVE_SCRIPTS {
                selected.files.pop_last();
                selected.skipped += 1;
            }
        }
    }
    Ok(selected)
}
