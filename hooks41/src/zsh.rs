use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;

use crate::HookedCommand;
use crate::write_hook;

pub(super) const ZSH_HOOK: &str = r#"
'builtin' 'unset' TERM41_ZSH_HOOK __TERM41_ZDOTDIR_SET __TERM41_ZDOTDIR_VALUE
if [[ -z ${__TERM41_SHELL_INTEGRATION_INSTALLED:-} ]]; then
  typeset -g __TERM41_SHELL_INTEGRATION_INSTALLED=1
  # Keep the guard local to this shell even if .zshenv enabled allexport.
  'builtin' 'typeset' -g +x __TERM41_SHELL_INTEGRATION_INSTALLED
  typeset -g __term41_prompt_seen=0
  typeset -g __term41_command_running=0
  typeset -g __term41_prompt_serial=0 __term41_prompt_prefix=
  typeset -g __term41_zsh_history_filtered=
  typeset -g __term41_prompt_suffix="%{"$'\e]133;B;term41=@TERM41_PROMPT_TOKEN@\a'"%}"
  typeset -g __term41_rprompt_prefix="%{"$'\e]133;R;start;term41=@TERM41_PROMPT_TOKEN@\a'"%}"
  typeset -g __term41_rprompt_suffix="%{"$'\e]133;R;end;term41=@TERM41_PROMPT_TOKEN@\a'"%}"
  'builtin' 'typeset' -g +x __term41_prompt_prefix __term41_prompt_suffix \
    __term41_rprompt_prefix __term41_rprompt_suffix

  __term41_percent_encode() {
    emulate -L zsh
    local __term41_input=$1
    local LC_ALL=C
    local __term41_len=${#__term41_input}
    local __term41_offset __term41_chunk __term41_chunk_len
    local __term41_output __term41_i __term41_char __term41_hex
    # Stream bounded chunks so each append copies at most one chunk's output.
    for (( __term41_offset = 0; __term41_offset < __term41_len; __term41_offset += 128 )); do
      __term41_chunk=${__term41_input:__term41_offset:128}
      if [[ $__term41_chunk != *[!A-Za-z0-9._~/-]* ]]; then
        printf '%s' "$__term41_chunk"
        continue
      fi
      __term41_output=
      __term41_chunk_len=${#__term41_chunk}
      for (( __term41_i = 1; __term41_i <= __term41_chunk_len; __term41_i++ )); do
        __term41_char=${__term41_chunk[__term41_i]}
        case "$__term41_char" in
          [A-Za-z0-9._~/-])
            __term41_output+="$__term41_char"
            ;;
          *)
            builtin printf -v __term41_hex '%%%02X' "'$__term41_char"
            __term41_output+="$__term41_hex"
            ;;
        esac
      done
      printf '%s' "$__term41_output"
    done
  }

  __term41_emit_cwd() {
    if [[ -n ${PWD:-} ]]; then
      printf '\e]7;file://localhost%s\a' "$(__term41_percent_encode "$PWD")"
    fi
    local __term41_physical
    if __term41_physical=$(builtin pwd -P && printf .); then
      __term41_physical=${__term41_physical%$'\n.'}
      printf '\e]133;P;term41=@TERM41_PROMPT_TOKEN@;file://localhost%s\a' "$(__term41_percent_encode "$__term41_physical")"
    else
      __term41_physical=
    fi
    __term41_emit_history "$__term41_physical"
  }

  __term41_emit_history() {
    local __term41_history=${HISTFILE:-}
    if [[ $__term41_history == /dev/null || $__term41_history -ef /dev/null ]]; then
      __term41_zsh_history_filtered=1
      printf '\e]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled\a'
      return
    fi
    if [[ -n ${ATUIN_SESSION:-}${ATUIN_HISTORY_ID:-} ]]; then
      local __term41_atuin
      if __term41_atuin=$(whence -p atuin) &&
         [[ $__term41_atuin == /* || -n $1 ]]; then
        if [[ $__term41_atuin != /* ]]; then
          __term41_atuin="$1/$__term41_atuin"
        fi
        printf '\e]133;H;term41=@TERM41_PROMPT_TOKEN@;atuin;file://localhost%s\a' "$(__term41_percent_encode "$__term41_atuin")"
        return
      fi
    fi
    # A relative history path needs a verified working directory.
    if [[ -z $__term41_history || ${SAVEHIST:-0} == 0 ||
          ( $__term41_history != /* && -z $1 ) ]]; then
      __term41_zsh_history_filtered=1
      printf '\e]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled\a'
      return
    fi
    if [[ $__term41_history != /* ]]; then
      __term41_history="$1/$__term41_history"
    fi
    printf '\e]133;H;term41=@TERM41_PROMPT_TOKEN@;zsh;file://localhost%s\a' "$(__term41_percent_encode "$__term41_history")"
  }

  __term41_has_history_filter() {
    # Preexec cannot tell which lines Zsh will save. For example, a leading
    # space from an alias can exclude a command that was typed without one.
    [[ -o hist_ignore_space || -o hist_no_functions || -o hist_no_store ||
       -n ${HISTORY_IGNORE:-} || -n ${zshaddhistory_functions[*]:-} ]] ||
      'builtin' 'functions' zshaddhistory >/dev/null
  }

  __term41_precmd() {
    local __term41_status=$?
    if (( __term41_prompt_seen && __term41_command_running )); then
      printf '\e]133;D;%d;term41=@TERM41_PROMPT_TOKEN@\a' "$__term41_status"
    fi
    __term41_command_running=0
    __term41_prompt_seen=1
    if [[ -n $__term41_prompt_prefix && ${PROMPT:-} == *"$__term41_prompt_prefix"* ]]; then
      PROMPT=${PROMPT//"$__term41_prompt_prefix"/}
    fi
    __term41_prompt_serial=$((__term41_prompt_serial + 1))
    local __term41_start=$'\e]133;A;term41=@TERM41_PROMPT_TOKEN@;zsh='"$__term41_prompt_serial"$'\a'
    'builtin' 'typeset' +x __term41_start
    if [[ -o prompt_percent ]]; then
      __term41_prompt_prefix="%{$__term41_start%}"
      local __term41_left=${PROMPT-%m%# }
      'builtin' 'typeset' +x __term41_left
      PROMPT="$__term41_prompt_prefix${__term41_left//"$__term41_prompt_suffix"/}$__term41_prompt_suffix"
      if [[ -n ${RPROMPT:-} && $RPROMPT != *']133;R;'* ]]; then
        RPROMPT="$__term41_rprompt_prefix$RPROMPT$__term41_rprompt_suffix"
      fi
      # Keep tagged prompts out of nested shells, even with allexport.
      'builtin' 'typeset' -g +x PROMPT PS1
      if [[ ${RPROMPT:-} == *"$__term41_rprompt_prefix"* || ${RPROMPT:-} == *"$__term41_rprompt_suffix"* ]]; then
        'builtin' 'typeset' -g +x RPROMPT RPS1
      fi
    else
      __term41_prompt_prefix=
      if [[ ${PROMPT:-} == *"$__term41_prompt_suffix"* ]]; then
        PROMPT=${PROMPT//"$__term41_prompt_suffix"/}
      fi
      if [[ ${RPROMPT:-} == *"$__term41_rprompt_prefix"* || ${RPROMPT:-} == *"$__term41_rprompt_suffix"* ]]; then
        RPROMPT=${RPROMPT//"$__term41_rprompt_prefix"/}
        RPROMPT=${RPROMPT//"$__term41_rprompt_suffix"/}
      fi
    fi
    # allexport can restore the export flag on each assignment.
    'builtin' 'typeset' -g +x __term41_prompt_prefix
    __term41_zsh_history_filtered=
    __term41_emit_cwd
    if __term41_has_history_filter; then
      __term41_zsh_history_filtered=1
    fi
    printf '%s' "$__term41_start"
    return "$__term41_status"
  }

  __term41_preexec() {
    local LC_ALL=C
    # The first preexec argument comes from history, after history expansion
    # but before alias expansion. Empty means there is no history text.
    if [[ -z ${1-} || -n $__term41_zsh_history_filtered ]] || __term41_has_history_filter; then
      printf '\e]133;C;term41=@TERM41_PROMPT_TOKEN@;zsh-history-filtered\a'
    elif (( ${#1} <= 8192 )); then
      printf '\e]133;C;term41=@TERM41_PROMPT_TOKEN@;zsh-history=%s\a' "$(__term41_percent_encode "$1")"
    else
      printf '\e]133;C;term41=@TERM41_PROMPT_TOKEN@;zsh-history-unknown\a'
    fi
    __term41_command_running=1
  }

  __term41_line_init() {
    # ZLE calls this after drawing the prompt. A later precmd hook may
    # have replaced PROMPT since our hook appended the command marker.
    if [[ ${CONTEXT:-} == start && ${PROMPT:-} != *"$__term41_prompt_suffix" ]] &&
       [[ -o prompt_percent || -z $BUFFER ]]; then
      printf '\e]133;B;term41=@TERM41_PROMPT_TOKEN@\a' >&2
    fi
  }

  __term41_start_prompt_hooks() {
    local __term41_status=$?
    emulate -L zsh
    if [[ -o zle ]] && zmodload zsh/zle; then
      autoload -Uz add-zle-hook-widget
      add-zle-hook-widget line-init __term41_line_init 2>/dev/null || :
    fi
    typeset -ga precmd_functions preexec_functions
    precmd_functions=("${(@)precmd_functions:#(__term41_start_prompt_hooks|__term41_precmd)}" __term41_precmd)
    preexec_functions=("${(@)preexec_functions:#__term41_preexec}" __term41_preexec)
    __term41_precmd || :
    return "$__term41_status"
  }

  if ! 'builtin' 'zmodload' -F zsh/sched b:sched 2>/dev/null ||
     ! 'builtin' 'sched' +0 '__term41_start_prompt_hooks && :'; then
    typeset -ga precmd_functions
    precmd_functions+=(__term41_start_prompt_hooks)
  fi
fi
"#;

pub(super) fn install(
    temp_dir: &Path,
    shell_path: OsString,
    prompt_token: &str,
    zdotdir: Option<&OsStr>,
) -> io::Result<HookedCommand> {
    let hook_path = write_hook(temp_dir, "term41.zsh", ZSH_HOOK, prompt_token)?;
    fs::write(
        temp_dir.join(".zshenv"),
        r#"if [[ $__TERM41_ZDOTDIR_SET == 1 ]]; then
  'builtin' 'export' ZDOTDIR="$__TERM41_ZDOTDIR_VALUE"
else
  'builtin' 'unset' ZDOTDIR
fi
'builtin' 'unset' __TERM41_ZDOTDIR_SET __TERM41_ZDOTDIR_VALUE
if [[ -r "${ZDOTDIR-$HOME}/.zshenv" ]]; then
  'builtin' 'source' '--' "${ZDOTDIR-$HOME}/.zshenv"
fi
if [[ -o interactive && -n ${TERM41_ZSH_HOOK:-} ]]; then
  'builtin' 'source' '--' "$TERM41_ZSH_HOOK"
fi
"#,
    )?;
    let (present, value) = zdotdir.map_or(("0", OsStr::new("")), |value| ("1", value));
    Ok(HookedCommand {
        program: shell_path,
        args: vec![OsString::from("-l")],
        env: vec![
            (OsString::from("ZDOTDIR"), temp_dir.into()),
            (OsString::from("TERM41_ZSH_HOOK"), hook_path.into()),
            ("__TERM41_ZDOTDIR_SET".into(), present.into()),
            ("__TERM41_ZDOTDIR_VALUE".into(), value.to_owned()),
        ],
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::HookEnvironment;
    use crate::Shell;
    use crate::ShellDetection;
    use crate::install_shell_hooks_with_environment;
    use crate::tests::osc133_markers;

    fn zsh_program() -> OsString {
        std::env::var_os("TERM41_TEST_ZSH").unwrap_or_else(|| "zsh".into())
    }

    fn install_zsh(zdotdir: Option<&std::ffi::OsStr>) -> crate::InstalledHooks {
        install_shell_hooks_with_environment(
            ShellDetection::Supported {
                shell: Shell::Zsh,
                path: zsh_program(),
            },
            HookEnvironment {
                zdotdir,
                ..HookEnvironment::default()
            },
        )
        .unwrap()
        .unwrap()
    }

    fn interactive_zsh(
        installed: &crate::InstalledHooks,
        flags: &str,
        input: &Path,
        home: &Path,
        cwd: &Path,
    ) -> std::process::Command {
        let command = installed.command();
        let mut shell = std::process::Command::new(&command.program);
        shell
            .args(&command.args)
            .arg(flags)
            .stdin(fs::File::open(input).unwrap())
            .current_dir(cwd)
            .env("TERM", "dumb")
            .env("HOME", home)
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .envs(command.env.iter().map(|(key, value)| (key, value)));
        shell
    }

    #[test]
    #[ignore = "requires zsh on PATH or TERM41_TEST_ZSH; run the shell integration tests explicitly"]
    fn hooked_zsh_integrates_first_prompt_after_native_login_files() {
        let installed = install_zsh(None);
        let fixtures = installed.temp_dir.as_ref().unwrap();
        let home = fixtures.join("home");
        let original = fixtures.join("original");
        let config = fixtures.join("config directory");
        for directory in [&home, &original, &config] {
            fs::create_dir(directory).unwrap();
        }
        fs::write(
            home.join(".zshenv"),
            "[[ ! -v ZDOTDIR ]] || exit 90\nZDOTDIR=$TERM41_TEST_CONFIG\n",
        )
        .unwrap();
        fs::write(
            original.join(".zshenv"),
            "[[ $ZDOTDIR == $TERM41_TEST_ORIGINAL ]] || exit 91\nZDOTDIR=$TERM41_TEST_CONFIG\n",
        )
        .unwrap();
        fs::write(
            config.join(".zprofile"),
            "HISTFILE=$ZDOTDIR/history\nSAVEHIST=10\nTERM41_TEST_ORDER=p\n",
        )
        .unwrap();
        fs::write(
            config.join(".zshrc"),
            r#"TERM41_TEST_ORDER+=r
precmd_functions=(rc_hook)
preexec_functions=(rc_hook)
rc_hook() { print -r -- replaced-rc-hook; }
"#,
        )
        .unwrap();
        fs::write(
            config.join(".zlogin"),
            r#"TERM41_TEST_ORDER+=l
precmd_functions=(first_prompt_hook second_prompt_hook)
preexec_functions=(user_preexec)
precmd() { print -r -- "direct-precmd:$?"; }
first_prompt_hook() { print -r -- "first-precmd:$?"; }
second_prompt_hook() {
  print -r -- "second-precmd:$?"
  setopt prompt_subst
  PROMPT='%{'$'\e]133;A\a''%}$(echo render >> "$ZDOTDIR/renders"; printf custom) prompt> %{'$'\e]133;B;aid=example\e\\''%}'
}
user_preexec() { print -r -- user-preexec; }
return 42
"#,
        )
        .unwrap();
        let input = fixtures.join("commands");
        fs::write(
            &input,
            r#"print -r -- "startup:$?" "$TERM41_TEST_ORDER" "$ZDOTDIR" "$HISTFILE"
false
print -r -- "precmd: ${precmd_functions[*]}" "preexec: ${preexec_functions[*]}"
exit 0
"#,
        )
        .unwrap();

        for zdotdir in [None, Some(original.as_os_str())] {
            let renders = config.join("renders");
            fs::write(&renders, "").unwrap();
            let installed = install_zsh(zdotdir);
            let output = interactive_zsh(&installed, "-i", &input, &home, &config)
                .env("TERM41_TEST_CONFIG", &config)
                .env("TERM41_TEST_ORIGINAL", &original)
                .output()
                .expect("run zsh login hook test");
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            let token = installed.prompt_token().unwrap();
            assert!(stdout.contains(&format!(
                "startup:42 prl {} {}/history",
                config.display(),
                config.display()
            )));
            assert!(!stdout.contains("replaced-rc-hook"), "{stdout:?}");
            assert!(stdout.contains(
                "precmd: first_prompt_hook second_prompt_hook __term41_precmd preexec: \
                 user_preexec __term41_preexec"
            ));
            let start = |serial| format!("\x1b]133;A;term41={token};zsh={serial}\x07");
            for serial in 1..=4 {
                let start = start(serial);
                assert_eq!(stdout.matches(&start).count(), 1, "{stdout:?}");
                assert_eq!(
                    stderr
                        .matches(&format!(
                            "{start}\x1b]133;A\x07custom prompt> \
                             \x1b]133;B;aid=example\x1b\\\x1b]133;B;term41={token}\x07"
                        ))
                        .count(),
                    1,
                    "{stderr:?}"
                );
            }
            assert_eq!(fs::read_to_string(renders).unwrap(), "render\n".repeat(4));
            let (first_prompt, commands) = stdout
                .split_once(&format!("\x1b]133;C;term41={token};zsh-history="))
                .unwrap();
            assert!(
                first_prompt.starts_with("direct-precmd:42\nfirst-precmd:42\nsecond-precmd:42\n")
            );
            assert!(first_prompt.ends_with(&format!("{}user-preexec\n", start(1))));
            assert!(first_prompt.split('\x07').any(|part| {
                part.contains("\x1b]7;file://localhost") && part.ends_with("/config%20directory")
            }));
            assert!(
                first_prompt.contains(&format!("\x1b]133;H;term41={token};zsh;file://localhost"))
            );
            assert!(commands.contains(&format!(
                "direct-precmd:1\nfirst-precmd:1\nsecond-precmd:1\n\x1b]133;D;1;term41={token}\x07"
            )));
        }
    }

    #[test]
    #[ignore = "requires Zsh on PATH or TERM41_TEST_ZSH; run the shell integration tests explicitly"]
    fn hooked_zsh_integrates_nested_sessions_with_allexport() {
        let installed = install_zsh(None);
        let fixtures = installed.temp_dir.as_ref().unwrap();
        let home = fixtures.join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join(".zshenv"), "setopt allexport\n").unwrap();
        fs::write(
            home.join(".zshrc"),
            r#"HISTFILE=$HOME/history
HISTSIZE=100
SAVEHIST=100
export PROMPT='parent> '
RPROMPT='right>'
"#,
        )
        .unwrap();
        fs::write(
            fixtures.join("child-input"),
            "print -r -- child-output\nexit 0\n",
        )
        .unwrap();
        let parent_input = fixtures.join("parent-input");
        fs::write(
            &parent_input,
            r#"[[ -o allexport ]] || exit 90
"$TERM41_TEST_PROGRAM" -dfi > /dev/null 2> "$TERM41_TEST_INSTALL/plain-stderr" <<'PLAIN_CHILD' || exit 91
print -ru2 -- "plain-child:$RPROMPT"
for parameter in __term41_prompt_prefix __term41_prompt_suffix __term41_rprompt_prefix __term41_rprompt_suffix; do
  if [[ -v $parameter ]]; then
    print -ru2 -- "inherited marker: $parameter"
  fi
done
exit 0
PLAIN_CHILD
ZDOTDIR="$TERM41_TEST_INSTALL" TERM41_ZSH_HOOK="$TERM41_TEST_INSTALL/term41.zsh" __TERM41_ZDOTDIR_SET=0 "$TERM41_TEST_PROGRAM" -ldi < "$TERM41_TEST_INSTALL/child-input"
exit $?
"#,
        )
        .unwrap();
        let command = installed.command();
        let output = interactive_zsh(&installed, "-di", &parent_input, &home, fixtures)
            .env("TERM41_TEST_INSTALL", fixtures)
            .env("TERM41_TEST_PROGRAM", &command.program)
            .env_remove("ATUIN_SESSION")
            .env_remove("ATUIN_HISTORY_ID")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let token = installed.prompt_token().unwrap();
        let plain_stderr = fs::read_to_string(fixtures.join("plain-stderr")).unwrap();
        assert!(!plain_stderr.contains("\x1b]133;"), "{plain_stderr:?}");
        assert!(plain_stderr.contains("plain-child:\n"), "{plain_stderr:?}");
        assert!(
            !plain_stderr.contains("inherited marker:"),
            "{plain_stderr:?}"
        );
        assert!(stdout.contains("child-output\n"), "{stdout:?}");
        assert_eq!(
            stdout
                .matches(&format!("\x1b]133;A;term41={token};zsh=1\x07"))
                .count(),
            2,
            "{stdout:?}"
        );
        assert!(
            stdout.contains(&format!(
                "\x1b]133;C;term41={token};zsh-history=print%20-r%20--%20child-output\x07"
            )),
            "{stdout:?}"
        );
    }

    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn zsh_null_history_paths_disable_recording_even_with_atuin() {
        use std::os::unix::fs::PermissionsExt;

        let root = crate::create_temp_dir().unwrap();
        std::os::unix::fs::symlink("/dev/null", root.join("null-alias")).unwrap();
        let atuin = root.join("atuin");
        fs::write(&atuin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&atuin, fs::Permissions::from_mode(0o700)).unwrap();
        let script = format!(
            r#"
            unset __TERM41_SHELL_INTEGRATION_INSTALLED ATUIN_SESSION ATUIN_HISTORY_ID
            {hook}
            SAVEHIST=100
            for HISTFILE in /dev/null /dev/../dev/null null-alias ordinary; do
              __term41_emit_history "$PWD"
            done
            export PATH="$PWD:$PATH" ATUIN_SESSION=synthetic
            for HISTFILE in /dev/null /dev/../dev/null null-alias ordinary; do
              __term41_emit_history "$PWD"
            done
            "#,
            hook = crate::render_hook(ZSH_HOOK, "test-token"),
        );
        let output = std::process::Command::new(zsh_program())
            .args(["-fc", &script])
            .current_dir(&root)
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let markers: Vec<_> = stdout
            .split("\x1b]133;H;term41=test-token;")
            .skip(1)
            .filter_map(|part| part.split_once('\x07').map(|(marker, _)| marker))
            .collect();
        assert_eq!(markers.len(), 8, "{markers:?}");
        assert_eq!(&markers[..3], ["disabled"; 3]);
        assert!(markers[3].starts_with("zsh;file://localhost"));
        assert!(markers[3].ends_with("/ordinary"));
        assert_eq!(&markers[4..7], ["disabled"; 3]);
        assert!(markers[7].starts_with("atuin;file://localhost"));
        assert!(markers[7].ends_with("/atuin"));
    }

    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn zsh_history_policy_without_a_physical_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = crate::create_temp_dir().unwrap();
        let atuin = root.join("atuin");
        fs::write(&atuin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&atuin, fs::Permissions::from_mode(0o700)).unwrap();
        let script = format!(
            r#"
            unset __TERM41_SHELL_INTEGRATION_INSTALLED ATUIN_SESSION ATUIN_HISTORY_ID
            {hook}
            disable pwd
            unset HISTFILE
            SAVEHIST=100
            __term41_precmd
            __term41_preexec 'echo private'
            HISTFILE="$PWD/history"
            SAVEHIST=0
            __term41_precmd
            __term41_preexec 'echo private'
            SAVEHIST=100
            HISTFILE=relative
            __term41_precmd
            __term41_preexec 'echo private'
            export PATH=. ATUIN_SESSION=synthetic
            HISTFILE="$PWD/history"
            __term41_precmd
            export PATH="$PWD"
            HISTFILE=relative
            __term41_precmd
            "#,
            hook = crate::render_hook(ZSH_HOOK, "test-token"),
        );
        let output = std::process::Command::new(zsh_program())
            .args(["-fc", &script])
            .current_dir(&root)
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("\x1b]133;P;"));
        let history: Vec<_> = stdout
            .split("\x1b]133;H;term41=test-token;")
            .skip(1)
            .filter_map(|part| part.split_once('\x07').map(|(marker, _)| marker))
            .collect();
        assert_eq!(history.len(), 5, "{history:?}");
        assert_eq!(&history[..3], ["disabled"; 3]);
        assert!(history[3].starts_with("zsh;file://localhost/"));
        assert!(history[3].ends_with("/history"));
        assert!(history[4].starts_with("atuin;file://localhost/"));
        assert!(history[4].ends_with("/atuin"));
        let commands: Vec<_> = osc133_markers(&stdout)
            .into_iter()
            .filter_map(|marker| marker.strip_prefix("C;term41=test-token;"))
            .collect();
        assert_eq!(commands, ["zsh-history-filtered"; 3]);
    }

    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn hooked_zsh_reports_expanded_history_and_unexpanded_aliases() {
        let installed = install_zsh(None);
        let home = installed.temp_dir.as_ref().unwrap();
        let config = home.join("config");
        fs::create_dir(&config).unwrap();
        fs::write(
            config.join(".zshrc"),
            "HISTFILE=$HOME/history\nHISTSIZE=100\nSAVEHIST=100\nsetopt inc_append_history\nalias \
             ordinary='echo alias-output'\n",
        )
        .unwrap();
        let input = home.join("commands");
        fs::write(
            &input,
            "echo seed\n!!\nordinary\nprintf '%s' 'line 1\nline 2; %'\nexit 0\n",
        )
        .unwrap();
        let output = interactive_zsh(&installed, "-di", &input, &config, home)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            fs::read_to_string(config.join("history")).unwrap(),
            "echo seed\necho seed\nordinary\nprintf '%s' 'line 1\\\nline 2; %'\nexit 0\n",
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let token = installed.prompt_token().unwrap();
        let prefix = format!("C;term41={token};zsh-history=");
        let accepted: Vec<_> = osc133_markers(&stdout)
            .into_iter()
            .filter_map(|marker| marker.strip_prefix(&prefix))
            .collect();
        assert_eq!(
            accepted,
            [
                "echo%20seed",
                "echo%20seed",
                "ordinary",
                "printf%20%27%25s%27%20%27line%201%0Aline%202%3B%20%25%27",
                "exit%200",
            ]
        );
    }

    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn zsh_reports_history_ignore_without_exposing_the_pattern() {
        let script = format!(
            r#"
            unset __TERM41_SHELL_INTEGRATION_INSTALLED HISTORY_IGNORE
            HISTFILE=$HOME/history
            SAVEHIST=10
            {hook}
            __term41_precmd
            __term41_preexec 'echo ordinary'
            HISTORY_IGNORE='synthetic-(sample|example)*'
            __term41_precmd
            __term41_preexec 'synthetic-command'
            unset HISTORY_IGNORE
            __term41_preexec 'synthetic-command'
            __term41_precmd
            HISTORY_IGNORE='synthetic-(sample|example)*'
            __term41_preexec 'synthetic-command'
            HISTORY_IGNORE=''
            __term41_precmd
            __term41_preexec 'echo ordinary'
            __term41_preexec "${{(l:8193::x:)HISTORY_IGNORE}}"
            "#,
            hook = crate::render_hook(ZSH_HOOK, "test-token"),
        );
        let output = std::process::Command::new("zsh")
            .args(["-fc", &script])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("synthetic-"), "{stdout:?}");
        let markers: Vec<_> = osc133_markers(&stdout)
            .into_iter()
            .filter(|marker| marker.starts_with("C;"))
            .collect();
        assert_eq!(
            markers,
            [
                "C;term41=test-token;zsh-history=echo%20ordinary",
                "C;term41=test-token;zsh-history-filtered",
                "C;term41=test-token;zsh-history-filtered",
                "C;term41=test-token;zsh-history-filtered",
                "C;term41=test-token;zsh-history=echo%20ordinary",
                "C;term41=test-token;zsh-history-unknown",
            ]
        );
    }

    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn zsh_preexec_encodes_history_bytes_at_the_limit() {
        use std::fmt::Write;
        use std::os::unix::ffi::OsStringExt;

        let script = format!(
            r#"
            unset __TERM41_SHELL_INTEGRATION_INSTALLED HISTORY_IGNORE
            {hook}
            __term41_preexec "$1"
            __term41_preexec "$2"
            "#,
            hook = crate::render_hook(ZSH_HOOK, "test-token"),
        );
        let mut payload = vec![b'x'; 127];
        payload.extend_from_slice("é".as_bytes());
        payload.extend(std::iter::repeat_n(b'/', 256));
        payload.extend(
            b"%\\;\x1b\x07\n\xff"
                .iter()
                .copied()
                .cycle()
                .take(8192 - payload.len()),
        );
        let mut expected = String::from("\x1b]133;C;term41=test-token;zsh-history=");
        for &byte in &payload {
            if byte.is_ascii_alphanumeric() || b"._~/-".contains(&byte) {
                expected.push(char::from(byte));
            } else {
                write!(expected, "%{byte:02X}").unwrap();
            }
        }
        expected.push_str("\x07\x1b]133;C;term41=test-token;zsh-history-unknown\x07");

        let mut over_limit = payload.clone();
        over_limit.push(b'x');
        let output = std::process::Command::new(zsh_program())
            .args(["-fc", &script, "zsh"])
            .args([OsString::from_vec(payload), OsString::from_vec(over_limit)])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected.as_bytes());
    }

    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn zsh_history_hooks_keep_private_commands_out_of_term41_history() {
        let installed = install_zsh(None);
        let fixtures = installed.temp_dir.as_ref().unwrap();
        let input = fixtures.join("commands");
        fs::write(
            &input,
            "print -r -- private-command\nprint -r -- ordinary-command\nexit 0\n",
        )
        .unwrap();
        let token = installed.prompt_token().unwrap();

        for (kind, registration, remove_hook, status) in [
            (
                "direct",
                "functions -c history_filter zshaddhistory",
                "unfunction zshaddhistory",
                1,
            ),
            (
                "array",
                "zshaddhistory_functions=(history_filter)",
                "zshaddhistory_functions=()",
                2,
            ),
        ] {
            for hooked in [false, true] {
                let home = fixtures.join(format!("{kind}-{hooked}"));
                fs::create_dir(&home).unwrap();
                fs::write(
                    home.join(".zshrc"),
                    format!(
                        r#"HISTFILE=$HOME/history
HISTSIZE=100
SAVEHIST=100
setopt inc_append_history
unset HISTORY_IGNORE
history_filter() {{
    [[ $1 == 'print -r -- private-command'$'\n' ]] || return 0
    print -r -- history-hook-ran
    {remove_hook}
    return {status}
}}
{registration}
"#
                    ),
                )
                .unwrap();
                let mut command = std::process::Command::new(&installed.command().program);
                command
                    .arg("-di")
                    .stdin(fs::File::open(&input).unwrap())
                    .current_dir(&home)
                    .env("TERM", "dumb")
                    .env("HOME", &home)
                    .env_remove("ZDOTDIR")
                    .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED");
                if hooked {
                    command.envs(installed.command().env.iter().cloned());
                }
                let output = command.output().unwrap();
                assert!(output.status.success(), "{output:?}");
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert_eq!(
                    stdout.matches("history-hook-ran\n").count(),
                    1,
                    "{stdout:?}"
                );
                assert_eq!(
                    fs::read_to_string(home.join("history")).unwrap(),
                    "print -r -- ordinary-command\nexit 0\n",
                    "{kind}, hooked={hooked}"
                );
                if hooked {
                    let markers: Vec<_> = osc133_markers(&stdout)
                        .into_iter()
                        .filter(|marker| marker.starts_with("C;"))
                        .collect();
                    assert_eq!(
                        markers,
                        [
                            format!("C;term41={token};zsh-history-filtered"),
                            format!(
                                "C;term41={token};zsh-history=print%20-r%20--%20ordinary-command"
                            ),
                            format!("C;term41={token};zsh-history=exit%200"),
                        ],
                        "{kind}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn hooked_zsh_respects_native_history_exclusion_options() {
        let installed = install_zsh(None);
        let fixtures = installed.temp_dir.as_ref().unwrap();
        let token = installed.prompt_token().unwrap();
        for (option, excluded) in [
            ("hist_ignore_space", "private-alias"),
            ("hist_no_functions", "private_function() { :; }"),
            ("hist_no_store", "fc -l"),
        ] {
            let home = fixtures.join(option);
            fs::create_dir(&home).unwrap();
            fs::write(
                home.join(".zshrc"),
                format!(
                    r#"HISTFILE=$HOME/history
HISTSIZE=100
SAVEHIST=100
setopt inc_append_history {option}
unset HISTORY_IGNORE
alias private-alias=' print -r -- expanded-private-alias'
"#
                ),
            )
            .unwrap();
            let input = home.join("commands");
            fs::write(
                &input,
                format!(
                    "true initial-history\n{excluded}\nunsetopt {option}\ntrue \
                     ordinary-history\nexit 0\n"
                ),
            )
            .unwrap();
            let output = interactive_zsh(&installed, "-di", &input, &home, &home)
                .output()
                .unwrap();
            assert!(output.status.success(), "{option}: {output:?}");
            let history = fs::read_to_string(home.join("history")).unwrap();
            assert_eq!(
                history,
                format!("true initial-history\nunsetopt {option}\ntrue ordinary-history\nexit 0\n"),
                "{option}"
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            if option == "hist_ignore_space" {
                assert!(stdout.contains("expanded-private-alias\n"), "{stdout:?}");
            }
            let markers: Vec<_> = osc133_markers(&stdout)
                .into_iter()
                .filter(|marker| marker.starts_with("C;"))
                .collect();
            let filtered = format!("C;term41={token};zsh-history-filtered");
            assert_eq!(
                markers,
                [
                    &filtered,
                    &filtered,
                    &filtered,
                    &format!("C;term41={token};zsh-history=true%20ordinary-history"),
                    &format!("C;term41={token};zsh-history=exit%200"),
                ],
                "{option}: {stdout:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires zsh with zsh/zpty and xterm terminfo"]
    fn zsh_no_prompt_percent_preserves_native_pty_output() {
        let installed = install_zsh(None);
        let program = &installed.command().program;
        let home = installed.temp_dir.as_ref().unwrap().join("home");
        fs::create_dir(&home).unwrap();
        fs::write(
            home.join(".zshrc"),
            r#"bindkey -e
unsetopt prompt_sp
setopt prompt_percent prompt_subst
original_left=$'header\n''left%? $(printf value)> '
original_right='right%?'
PROMPT=$original_left
RPROMPT=$original_right
verify_originals() {
    [[ $PROMPT == "$original_left" && $RPROMPT == "$original_right" ]] && print -r -- originals-ok
}
reset_test_prompt() { zle reset-prompt; }
zle -N reset_test_prompt
bindkey '^Xr' reset_test_prompt
"#,
        )
        .unwrap();
        let driver = r#"
            zmodload zsh/zpty || exit 1
            zmodload zsh/datetime || exit 1
            zpty -b shell "${(q)1}" -li || exit 1
            read_until() {
                local chunk result= deadline=$(( EPOCHREALTIME + 5 ))
                while [[ $result != *"$1"* ]]; do
                    if (( EPOCHREALTIME >= deadline )); then
                        print -ru2 -- "missing ${(V)1}: ${(V)result}"
                        exit 1
                    fi
                    if zpty -r shell chunk; then
                        result+=$chunk
                    else
                        sleep .01
                    fi
                done
                print -rn -- "$result"
            }
            ready=$'\e[?2004h'
            read_until "$ready"
            zpty -w shell 'unsetopt prompt_percent; false' || exit 1
            read_until "$ready"
            zpty -w shell verify_originals || exit 1
            read_until "$ready"
            zpty -wn shell $'ab\x01\x18r' || exit 1
            read_until 'right%?'
            zpty -w shell $'\x15print -z draft' || exit 1
            read_until "$ready"
            zpty -w shell $'\x15setopt prompt_percent' || exit 1
            read_until "$ready"
            zpty -w shell 'exit' || exit 1
            read_until $'\e[?2004l'
        "#;
        let run = |hooked| {
            let mut command = std::process::Command::new(program);
            command
                .args(["-fc", driver, "zsh"])
                .arg(program)
                .env("HOME", &home)
                .env("TERM", "xterm")
                .env("COLUMNS", "48")
                .env("LINES", "24")
                .env_remove("TERMINFO")
                .env_remove("TERMINFO_DIRS")
                .env_remove("ZDOTDIR")
                .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED");
            if hooked {
                command.envs(installed.command().env.iter().cloned());
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let native = run(false);
        let hooked = run(true);
        let strip_hook_markers = |stream: &str| {
            let mut output = String::new();
            let mut rest = stream;
            while let Some((text, osc)) = rest.split_once("\x1b]") {
                output.push_str(text);
                let (marker, tail) = osc.split_once('\x07').unwrap();
                assert!(marker.starts_with("7;") || marker.starts_with("133;"));
                rest = tail;
            }
            output.push_str(rest);
            output
        };
        assert_eq!(strip_hook_markers(&hooked), native);
        assert!(native.contains("\r\noriginals-ok\r\n"), "{native:?}");
        assert!(hooked.contains("left%? value> "), "{hooked:?}");
        assert!(hooked.contains("left%? value> ab"), "{hooked:?}");
        let token = installed.prompt_token().unwrap();
        let b = format!("\x1b]133;B;term41={token}\x07");
        let c = format!("\x1b]133;C;term41={token};zsh-history-filtered\x07");
        assert_eq!(hooked.matches(&c).count(), 4, "{hooked:?}");
        assert!(
            hooked.contains(&format!("{c}\x1b]133;D;1;term41={token}\x07")),
            "{hooked:?}"
        );
        let ready = "\x1b[?2004h";
        let prompts: Vec<_> = hooked.split(ready).collect();
        assert_eq!(prompts.len(), 6, "{hooked:?}");
        for (index, prompt) in prompts[..5].iter().enumerate() {
            let serial = index + 1;
            let a = format!("\x1b]133;A;term41={token};zsh={serial}\x07");
            let percent = matches!(serial, 1 | 5);
            assert_eq!(prompt.matches(&a).count(), if percent { 2 } else { 1 });
            assert_eq!(prompt.matches(&b).count(), usize::from(serial != 4));
            assert_eq!(prompt.contains("\x1b]133;R;start;"), percent);
            if matches!(serial, 2 | 3) {
                assert!(prompt.ends_with(&b), "{prompt:?}");
            }
            if serial == 4 {
                assert!(prompt.contains("left%? value> draft"), "{prompt:?}");
            }
        }
    }
}
