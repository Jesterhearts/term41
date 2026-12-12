use std::ffi::OsString;

use crate::HookedCommand;

const NUSHELL_HOOK: &str =
    "$env.config.shell_integration.osc133 = true; $env.config.shell_integration.osc7 = true";

pub(super) fn install(shell_path: OsString) -> HookedCommand {
    HookedCommand {
        program: shell_path,
        args: vec![
            // The default Unix PTY launch uses a login shell.
            #[cfg(unix)]
            OsString::from("--login"),
            OsString::from("--execute"),
            OsString::from(NUSHELL_HOOK),
        ],
        env: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;
    use crate::detect_shell_path;
    use crate::install_shell_hooks;

    #[test]
    fn enables_nushell_integration_after_startup_files() {
        let installed = install_shell_hooks(detect_shell_path(Some(OsStr::new("/usr/bin/nu"))))
            .unwrap()
            .unwrap();
        let command = installed.command();

        assert_eq!(command.program, OsString::from("/usr/bin/nu"));
        assert_eq!(
            command.args,
            [
                #[cfg(unix)]
                OsString::from("--login"),
                OsString::from("--execute"),
                OsString::from(NUSHELL_HOOK)
            ]
        );
        assert!(command.env.is_empty());
    }
}
