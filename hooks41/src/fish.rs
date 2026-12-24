use std::ffi::OsString;
use std::io;
use std::path::Path;

use crate::HookedCommand;
use crate::write_hook;

const FISH_HOOK: &str = r#"
if not set -q __TERM41_SHELL_INTEGRATION_INSTALLED
    set -g __TERM41_SHELL_INTEGRATION_INSTALLED 1
    set -g __term41_command_running 0

    function __term41_percent_encode_path
        set -l __term41_path $argv[1]
        if test "$__term41_path" = /
            printf /
            return
        end

        set -l __term41_encoded
        set -l __term41_parts (string split / -- "$__term41_path")
        for __term41_i in (seq (count $__term41_parts))
            if test $__term41_i -gt 1
                set __term41_encoded "$__term41_encoded/"
            end
            set __term41_encoded "$__term41_encoded"(string escape --style=url -- $__term41_parts[$__term41_i])
        end
        printf %s "$__term41_encoded"
    end

    function __term41_emit_cwd
        if test -n "$PWD"
            printf '\e]7;file://localhost%s\a' (__term41_percent_encode_path "$PWD")
        end
        # Use the actual process directory rather than Fish's cached $PWD.
        set -l __term41_pwd pwd
        if test -x /bin/pwd
            set __term41_pwd /bin/pwd
        end
        set -l __term41_pwd_output (command $__term41_pwd -P | string collect -N)
        set -g __term41_physical (string split -r -m 1 -f 1 \n -- "$__term41_pwd_output")
        if test -n "$__term41_physical"
            printf '\e]133;P;term41=@TERM41_PROMPT_TOKEN@;file://localhost%s\a' (__term41_percent_encode_path "$__term41_physical")
        end
    end

    function __term41_history_disabled
        if test -n "$fish_private_mode"
            return 0
        end
        set -q fish_history; and test -z "$fish_history"
    end

    function __term41_has_history_filter
        # Listing names includes autoloaded functions without sourcing them.
        builtin functions --names | builtin string match --quiet -- fish_should_add_to_history
    end

    function __term41_emit_history
        if __term41_history_disabled
            printf '\e]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled\a'
            return
        end
        if test -n "$ATUIN_SESSION$ATUIN_HISTORY_ID"
            set -l __term41_atuin (command -s atuin)
            if test -n "$__term41_atuin"
                if not string match -q '/*' -- "$__term41_atuin"
                    if test -n "$__term41_physical"
                        set __term41_atuin "$__term41_physical/$__term41_atuin"
                    else
                        set __term41_atuin ''
                    end
                end
                if test -n "$__term41_atuin"
                    printf '\e]133;H;term41=@TERM41_PROMPT_TOKEN@;atuin;file://localhost%s\a' (__term41_percent_encode_path "$__term41_atuin")
                    return
                end
            end
        end
        set -l __term41_history fish
        if set -q fish_history
            set __term41_history "$fish_history"
        end
        if test -n "$__fish_user_data_dir"
            set -l __term41_path "$__fish_user_data_dir/"$__term41_history"_history"
            printf '\e]133;H;term41=@TERM41_PROMPT_TOKEN@;fish;file://localhost%s\a' (__term41_percent_encode_path "$__term41_path")
        end
    end

    function __term41_abbreviation_capability
        set -l __term41_definitions (builtin abbr --show 2>/dev/null)
        or begin
            printf ';abbreviations=1'
            return
        end
        if not set -q __term41_definitions[1]
            return
        end

        set -l __term41_names
        for __term41_definition in $__term41_definitions
            # Only names from recognized literal definitions cross the PTY.
            # Regexes and unrecognized options need a conservative handoff.
            set -l __term41_fields (string match -r -- '^abbr -a(?: --position anywhere)? -- ([-A-Za-z0-9_./+]+) ' "$__term41_definition")
            if not set -q __term41_fields[2]
                printf ';abbreviations=1'
                return
            end
            set -a __term41_names $__term41_fields[2]
        end
        set -l __term41_encoded (string join , -- $__term41_names)
        if test (string length -- "$__term41_encoded") -le 512
            printf ';abbreviations=list:%s' "$__term41_encoded"
        else
            printf ';abbreviations=1'
        end
    end

    set -g __term41_new_prompt 1
    set -g __term41_prompt_serial 0
    if functions -q fish_prompt
        functions -c fish_prompt __term41_original_fish_prompt
    else
        function __term41_original_fish_prompt
        end
    end
    function fish_prompt
        # The original prompt must run before marker commands replace $pipestatus.
        set -l __term41_prompt (__term41_original_fish_prompt | string collect -N)
        if set -q __term41_new_prompt
            set -g __term41_prompt_serial (math $__term41_prompt_serial + 1)
            set -l __term41_capability (__term41_abbreviation_capability | string collect)
            printf '\e]133;A;term41=@TERM41_PROMPT_TOKEN@;fish=%s%s\a' $__term41_prompt_serial "$__term41_capability"
            set -e __term41_new_prompt
            set -g __term41_history_filtered 0
            # A history filter can remove itself before fish_preexec runs.
            if __term41_has_history_filter
                set -g __term41_history_filtered 1
            end
        end
        __term41_emit_history
        printf '%s\e]133;B;term41=@TERM41_PROMPT_TOKEN@\a' "$__term41_prompt"
    end
    if functions -q fish_right_prompt
        functions -c fish_right_prompt __term41_original_fish_right_prompt
        function fish_right_prompt
            set -l __term41_prompt (__term41_original_fish_right_prompt | string collect -N)
            printf '\e]133;R;start;term41=@TERM41_PROMPT_TOKEN@\a%s\e]133;R;end;term41=@TERM41_PROMPT_TOKEN@\a' "$__term41_prompt"
        end
    end

    function __term41_latch_history_policy
        if __term41_history_disabled
            set -g __term41_history_policy fish-history-disabled
        end
    end

    function __term41_private_mode_changed --on-variable fish_private_mode --on-variable fish_history
        if test "$__term41_command_running" = 1
            __term41_latch_history_policy
        end
    end

    function __term41_preexec --on-event fish_preexec
        set -g __term41_history_policy fish-history
        set -g __term41_command_running 1
        # Fish does not tell event handlers whether it accepted the command.
        # Do not rerun a user filter or infer acceptance from old history.
        if test "$__term41_history_filtered" = 1; or __term41_has_history_filter
            set -g __term41_history_policy fish-history-disabled
        end
        __term41_latch_history_policy
        printf '\e]133;C;term41=@TERM41_PROMPT_TOKEN@;fish-history-pending\a'
    end

    function __term41_cancel --on-event fish_cancel
        if test "$__term41_command_running" = 0
            __term41_emit_cwd
            set -g __term41_new_prompt 1
            if status is-interactive
                commandline -f repaint
            end
        end
    end

    function __term41_postexec --on-event fish_postexec
        set -l __term41_status $status
        if test "$__term41_command_running" = 1
            __term41_latch_history_policy
            printf '\e]133;D;%s;term41=@TERM41_PROMPT_TOKEN@;%s\a' $__term41_status $__term41_history_policy
        end
        __term41_emit_cwd
        set -g __term41_new_prompt 1
        set -g __term41_command_running 0
        return $__term41_status
    end

    __term41_emit_cwd
end
"#;

pub(super) fn install(
    temp_dir: &Path,
    shell_path: OsString,
    prompt_token: &str,
) -> io::Result<HookedCommand> {
    let hook_path = write_hook(temp_dir, "term41.fish", FISH_HOOK, prompt_token)?;
    Ok(HookedCommand {
        program: shell_path,
        args: vec![
            OsString::from("--login"),
            OsString::from("--features=no-mark-prompt"),
            OsString::from("--init-command"),
            OsString::from(format!("source {}", fish_quote(&hook_path))),
        ],
        env: Vec::new(),
    })
}

fn fish_quote(path: &Path) -> String {
    format!(
        "'{}'",
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('\'', "\\'")
    )
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::ffi::OsStr;
    use std::fs;

    use super::*;
    use crate::create_temp_dir;
    #[cfg(unix)]
    use crate::detect_shell_path;
    #[cfg(unix)]
    use crate::install_shell_hooks;
    use crate::tests::osc133_markers;

    #[test]
    #[ignore = "requires fish on PATH; run the shell integration tests explicitly"]
    fn fish_hook_reports_prompt_cancel_and_command_lifecycle() {
        let root = create_temp_dir().unwrap();
        let hook = write_hook(&root, "term41.fish", FISH_HOOK, "test-token").unwrap();
        let script = format!(
            r#"
            set -e __TERM41_SHELL_INTEGRATION_INSTALLED
            set -g fish_history ''
            function fish_prompt
                printf 'test prompt (status %s)> ' $status
            end
            source {}
            false
            fish_prompt
            fish_prompt
            emit fish_cancel
            fish_prompt
            emit fish_preexec 'false'
            emit fish_cancel
            false
            emit fish_postexec 'false'
            fish_prompt
            "#,
            fish_quote(&hook),
        );
        let output = std::process::Command::new("fish")
            .args(["--no-config", "-c", &script])
            .env_remove("ATUIN_SESSION")
            .env_remove("ATUIN_HISTORY_ID")
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run fish prompt hook test");
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let b = "B;term41=test-token";
        assert!(stdout.contains("test prompt (status 1)> \x1b]133;B;term41=test-token\x07"));
        assert_eq!(
            osc133_markers(&stdout),
            [
                "A;term41=test-token;fish=1",
                b,
                b,
                "A;term41=test-token;fish=2",
                b,
                "C;term41=test-token;fish-history-pending",
                "D;1;term41=test-token;fish-history-disabled",
                "A;term41=test-token;fish=3",
                b,
            ]
        );
        assert_eq!(
            stdout
                .matches("\x1b]133;P;term41=test-token;file://localhost")
                .count(),
            3
        );
        assert_eq!(
            stdout
                .matches("\x1b]133;H;term41=test-token;disabled\x07")
                .count(),
            4
        );
        assert!(stdout.split('\x07').any(|part| {
            part.contains("\x1b]7;file://localhost") && part.ends_with("/hooks41")
        }));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires fish on PATH; run the shell integration tests explicitly"]
    fn fish_history_policy_respects_effective_private_mode_and_latches_changes() {
        use std::os::unix::fs::PermissionsExt;

        let root = create_temp_dir().unwrap();
        let atuin = root.join("atuin");
        fs::write(&atuin, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&atuin, fs::Permissions::from_mode(0o700)).unwrap();
        let mut path = vec![root.clone()];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        fs::write(
            root.join("fish_should_add_to_history.fish"),
            "echo filter-must-not-run-from-hooks\nfunction fish_should_add_to_history; return 1; \
             end\n",
        )
        .unwrap();
        let hook = write_hook(&root, "term41.fish", FISH_HOOK, "test-token").unwrap();
        let script = format!(
            r#"
            set -e __TERM41_SHELL_INTEGRATION_INSTALLED
            set -g ATUIN_SESSION fake-session
            function fish_prompt
                printf 'test prompt> '
            end
            source {}
            fish_prompt
            emit fish_preexec 'synthetic test command'
            set -e fish_private_mode
            set -g fish_history custom
            emit fish_postexec 'synthetic test command'
            fish_prompt
            emit fish_preexec 'synthetic test command'
            set -g fish_private_mode 0
            set -e fish_private_mode
            emit fish_postexec 'synthetic test command'
            set -e ATUIN_SESSION
            set -g fish_private_mode ''
            fish_prompt
            emit fish_preexec 'synthetic test command'
            emit fish_postexec 'synthetic test command'
            set -g fish_private_mode '' ''
            fish_prompt
            emit fish_preexec 'synthetic test command'
            emit fish_postexec 'synthetic test command'
            set -e fish_private_mode
            fish_prompt
            emit fish_preexec 'synthetic test command'
            set -g fish_history ''
            set -g fish_history custom
            emit fish_postexec 'synthetic test command'
            function fish_should_add_to_history
                echo filter-must-not-run-from-hooks
                return 1
            end
            fish_prompt
            functions --erase fish_should_add_to_history
            emit fish_preexec 'synthetic test command'
            emit fish_postexec 'synthetic test command'
            fish_prompt
            emit fish_preexec 'synthetic test command'
            emit fish_postexec 'synthetic test command'
            set -p fish_function_path {}
            fish_prompt
            emit fish_preexec 'synthetic test command'
            emit fish_postexec 'synthetic test command'
            "#,
            fish_quote(&hook),
            fish_quote(&root),
        );
        let output = std::process::Command::new("fish")
            .args(["--no-config", "--private", "-c", &script])
            .env_remove("ATUIN_HISTORY_ID")
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("XDG_DATA_HOME", &root)
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("synthetic test command"));
        assert!(!stdout.contains("fake-session"));
        assert!(!stdout.contains("filter-must-not-run-from-hooks"));
        let reports: Vec<_> = stdout
            .split('\x1b')
            .filter_map(|part| part.strip_prefix("]133;H;term41=test-token;"))
            .filter_map(|part| part.split_once('\x07').map(|(report, _)| report))
            .collect();
        assert_eq!(reports.len(), 8);
        assert_eq!(reports[0], "disabled");
        assert!(reports[1].starts_with("atuin;file://localhost/"));
        assert!(reports[1].ends_with("/atuin"));
        assert!(reports[2].starts_with("fish;file://localhost/"));
        assert!(reports[2].ends_with("/fish/custom_history"));
        assert_eq!(reports[3], "disabled");
        assert_eq!(reports[4], reports[2]);
        let outcomes: Vec<_> = osc133_markers(&stdout)
            .into_iter()
            .filter(|marker| marker.starts_with("D;"))
            .map(|marker| marker.split_once(";term41=test-token;").unwrap().1)
            .collect();
        assert_eq!(
            outcomes,
            [
                "fish-history-disabled",
                "fish-history-disabled",
                "fish-history",
                "fish-history-disabled",
                "fish-history-disabled",
                "fish-history-disabled",
                "fish-history",
                "fish-history-disabled",
            ]
        );
    }

    #[test]
    #[ignore = "requires fish on PATH; run the shell integration tests explicitly"]
    fn fish_prompts_preserve_the_previous_pipeline_status() {
        let script = format!(
            r#"
            set -e __TERM41_SHELL_INTEGRATION_INSTALLED
            function fish_prompt
                set -l term41_observed $status $pipestatus
                set -g term41_test_left ran
                printf 'left %s:%s,%s' $term41_observed
            end
            function fish_right_prompt
                set -l term41_observed $status $pipestatus
                set -g term41_test_right ran
                printf 'right %s:%s,%s' $term41_observed
            end
            {hook}
            false | true
            fish_prompt
            false | true
            fish_right_prompt
            test "$term41_test_left:$term41_test_right" = ran:ran
            "#,
            hook = crate::render_hook(FISH_HOOK, "test-token"),
        );
        let output = std::process::Command::new("fish")
            .args(["--no-config", "-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("left 0:1,0\x1b]133;B;term41=test-token\x07"));
        assert!(stdout.contains(
            "\x1b]133;R;start;term41=test-token\x07right 0:1,0\x1b]133;R;end;term41=test-token\x07"
        ));
    }

    #[test]
    #[ignore = "requires fish on PATH; run the shell integration tests explicitly"]
    fn fish_prompt_reports_abbreviations_without_changing_them() {
        let root = create_temp_dir().unwrap();
        let hook = write_hook(&root, "term41.fish", FISH_HOOK, "test-token").unwrap();
        let script = format!(
            r#"
            set -e __TERM41_SHELL_INTEGRATION_INSTALLED
            function fish_prompt; end
            source {}
            fish_prompt
            abbr --add ll 'ls -l --regex'
            abbr --add --position anywhere go+ 'echo +'
            emit fish_cancel
            fish_prompt
            abbr --query ll; or exit 1
            abbr --add --regex '^ll$' regex-name 'ls -l'
            emit fish_cancel
            fish_prompt
            abbr --erase ll go+ regex-name
            abbr --add (string repeat -n 513 a) echo
            emit fish_cancel
            fish_prompt
            abbr --erase (string repeat -n 513 a)
            emit fish_cancel
            fish_prompt
            "#,
            fish_quote(&hook),
        );
        let output = std::process::Command::new("fish")
            .args(["--no-config", "--private", "-c", &script])
            .env("XDG_CONFIG_HOME", &root)
            .env("XDG_DATA_HOME", &root)
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            osc133_markers(&stdout)
                .into_iter()
                .filter(|marker| marker.starts_with("A;"))
                .collect::<Vec<_>>(),
            [
                "A;term41=test-token;fish=1",
                "A;term41=test-token;fish=2;abbreviations=list:ll,go+",
                "A;term41=test-token;fish=3;abbreviations=1",
                "A;term41=test-token;fish=4;abbreviations=1",
                "A;term41=test-token;fish=5",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires fish on PATH; run the shell integration tests explicitly"]
    fn installed_fish_hook_preserves_login_shell_status() {
        let hooks = install_shell_hooks(detect_shell_path(Some(OsStr::new("fish"))))
            .unwrap()
            .unwrap();
        let launched = hooks.command();
        let output = std::process::Command::new(&launched.program)
            .args(&launched.args)
            .args(["--no-config", "-c", "status is-login"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}
