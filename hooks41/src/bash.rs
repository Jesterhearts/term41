use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use crate::HookEnvironment;
use crate::HookedCommand;
use crate::write_hook;

pub(super) const BASH_HOOK: &str = r#"
if [ -z "${__TERM41_SHELL_INTEGRATION_INSTALLED:-}" ]; then
  # With allexport, Bash exports new functions as well as variables.
  if [[ $- == *a* ]]; then
    set +a
    __term41_restore_allexport=1
  fi
  __TERM41_SHELL_INTEGRATION_INSTALLED=1
  builtin export -n __TERM41_SHELL_INTEGRATION_INSTALLED
  __term41_prompt_seen=0
  __term41_command_running=0
  __term41_in_prompt=0
  __term41_empty=
  __term41_ps0_prefix=
  __term41_last_histcmd=${HISTCMD:-0}

  __term41_emit_osc133() {
    printf '\033]133;%s\007' "$1"
  }

  __term41_bash_supports_ps0() {
    [ "${BASH_VERSINFO[0]:-0}" -gt 4 ] || {
      [ "${BASH_VERSINFO[0]:-0}" -eq 4 ] && [ "${BASH_VERSINFO[1]:-0}" -ge 4 ]
    }
  }

  __term41_percent_encode_path() {
    local __term41_input=$1
    local LC_ALL=C
    if [[ $__term41_input != *[!A-Za-z0-9._~/-]* ]]; then
      __term41_encoded=$__term41_input
      return
    fi
    local __term41_len=${#__term41_input}
    local __term41_offset __term41_chunk __term41_chunk_len
    local __term41_output __term41_i __term41_char __term41_hex
    local -a __term41_chunks=()
    # Encode in bounded chunks, then join once into the caller's local variable.
    for ((__term41_offset = 0; __term41_offset < __term41_len; __term41_offset += 128)); do
      __term41_chunk=${__term41_input:__term41_offset:128}
      if [[ $__term41_chunk != *[!A-Za-z0-9._~/-]* ]]; then
        __term41_chunks+=("$__term41_chunk")
        continue
      fi
      __term41_output=
      __term41_chunk_len=${#__term41_chunk}
      for ((__term41_i = 0; __term41_i < __term41_chunk_len; __term41_i++)); do
        __term41_char=${__term41_chunk:__term41_i:1}
        case "$__term41_char" in
          [A-Za-z0-9._~/-])
            __term41_output+="$__term41_char"
            ;;
          *)
            printf -v __term41_hex '%%%02X' "'$__term41_char"
            __term41_output+="$__term41_hex"
            ;;
        esac
      done
      __term41_chunks+=("$__term41_output")
    done
    builtin printf -v __term41_encoded '%s' "${__term41_chunks[@]}"
  }

  __term41_emit_cwd() {
    local __term41_logical=${PWD:-}
    local __term41_encoded=
    if [[ $OSTYPE == msys* && -n $__term41_logical ]]; then
      __term41_logical="/$(/usr/bin/cygpath -m -- "$__term41_logical")"
    fi
    if [ -n "$__term41_logical" ]; then
      __term41_percent_encode_path "$__term41_logical"
      printf '\033]7;file://localhost%s\007' "$__term41_encoded"
    fi
    local __term41_physical
    # Bash's builtin can re-resolve the cached logical path after a link swap.
    if __term41_physical=$(
      if [ -x /bin/pwd ]; then
        /bin/pwd -P
      else
        enable -n pwd
        command pwd -P
      fi 2>/dev/null && printf .
    ); then
      __term41_physical=${__term41_physical%$'\n.'}
    else
      __term41_physical=
    fi
    __term41_emit_history "$__term41_physical"
    if [[ -n $__term41_physical ]]; then
      if [[ $OSTYPE == msys* ]]; then
        __term41_physical="/$(/usr/bin/cygpath -m -- "$__term41_physical")"
      fi
      if [ "$__term41_physical" != "$__term41_logical" ]; then
        __term41_percent_encode_path "$__term41_physical"
      fi
      printf '\033]133;P;term41=@TERM41_PROMPT_TOKEN@;file://localhost%s\007' "$__term41_encoded"
    fi
  }

  __term41_emit_history() {
    local __term41_encoded
    if [[ ${HISTFILE:-} == /dev/null || ${HISTFILE:-} -ef /dev/null ]]; then
      printf '\033]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled\007'
      return
    fi
    if [[ -n ${ATUIN_SESSION:-}${ATUIN_HISTORY_ID:-} ]]; then
      local __term41_atuin
      if __term41_atuin=$(type -P atuin); then
        if [[ $__term41_atuin != /* && -n $1 ]]; then
          __term41_atuin="$1/$__term41_atuin"
        fi
        if [[ $__term41_atuin == /* ]] &&
           { [[ $OSTYPE != msys* ]] || __term41_atuin="/$(/usr/bin/cygpath -am -- "$__term41_atuin")"; }; then
          __term41_percent_encode_path "$__term41_atuin"
          printf '\033]133;H;term41=@TERM41_PROMPT_TOKEN@;atuin;file://localhost%s\007' "$__term41_encoded"
          return
        fi
      fi
    fi
    local __term41_history=${HISTFILE:-}
    if [[ ! -o history || -z $__term41_history || ${HISTSIZE:-} == 0 || ${HISTFILESIZE:-} == 0 ]]; then
      printf '\033]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled\007'
      return
    fi
    # Without a physical base, an unresolved relative path must not fall back
    # to the inherited HISTFILE in the terminal.
    if [[ -z $1 && $__term41_history != /* ]] &&
       ! [[ $OSTYPE == msys* && ( $__term41_history == [a-zA-Z]:[/\\]* || $__term41_history == \\\\* ) ]]; then
      printf '\033]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled\007'
      return
    fi
    if [[ $OSTYPE == msys* ]]; then
      # cygpath resolves relative paths from the actual process directory.
      if ! __term41_history="/$(/usr/bin/cygpath -am -- "$__term41_history")"; then
        printf '\033]133;H;term41=@TERM41_PROMPT_TOKEN@;disabled\007'
        return
      fi
    elif [[ $__term41_history != /* ]]; then
      __term41_history="$1/$__term41_history"
    fi
    local __term41_history_format=bash
    if [[ -z ${HISTTIMEFORMAT+x} ]]; then
      __term41_history_format=bash-unframed
    fi
    local LC_ALL=C
    local __term41_histchars=${histchars-}
    local __term41_marker=${__term41_histchars:2:1}
    if [[ -n $__term41_marker && $__term41_marker != '#' ]]; then
      printf -v __term41_history_format '%s=%02X' "$__term41_history_format" "'$__term41_marker"
    fi
    __term41_percent_encode_path "$__term41_history"
    printf '\033]133;H;term41=@TERM41_PROMPT_TOKEN@;%s;file://localhost%s\007' "$__term41_history_format" "$__term41_encoded"
  }

  __term41_prompt_command() {
    local __term41_status=${1-$?}
    local __term41_histcmd=${HISTCMD:-0}
    __term41_in_prompt=1
    if [ "${__term41_prompt_seen:-0}" = 1 ] && {
      [ "${__term41_command_running:-0}" = 1 ] || [ "$__term41_histcmd" != "${__term41_last_histcmd:-0}" ]
    }; then
      __term41_emit_osc133 "D;${__term41_status};term41=@TERM41_PROMPT_TOKEN@"
    fi
    __term41_command_running=0
    __term41_prompt_seen=1
    __term41_last_histcmd=$__term41_histcmd
    __term41_emit_cwd
  }

  __term41_bash_multiline_replay() {
    [[ $- == *i* && -t 0 && -t 2 ]] || return 1
    (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 2) )) || return 1
    # ble.sh replaces Readline, so Ctrl+A and Ctrl+K act on the current line
    # instead of clearing the whole multiline buffer.
    [[ -z ${BLE_VERSION-} && -z ${BLE_ATTACHED-} ]] || return 1
    local __term41_vars __term41_bindings __term41_binding __term41_key
    __term41_vars=$(builtin bind -v 2>/dev/null) || return 1
    [[ $'\n'$__term41_vars$'\n' == *$'\nset editing-mode emacs\n'* &&
       $'\n'$__term41_vars$'\n' == *$'\nset keymap emacs\n'* &&
       $'\n'$__term41_vars$'\n' == *$'\nset enable-bracketed-paste on\n'* ]] || return 1
    __term41_bindings=$(builtin bind -p && builtin bind -s && builtin bind -X) 2>/dev/null || return 1
    for __term41_binding in '"\C-a": beginning-of-line' '"\C-k": kill-line' \
        '"\e[200~": bracketed-paste-begin' '"\C-x\C-x": exchange-point-and-mark' \
        '"\C-l": clear-screen'; do
      __term41_key=${__term41_binding%%\": *}
      [[ $'\n'$__term41_bindings$'\n' == *$'\n'"$__term41_binding"$'\n'* &&
         $'\n'$__term41_bindings$'\n' != *$'\n'"$__term41_key"[!\"]* ]] || return 1
    done
    for __term41_key in '"\e' '"\e[' '"\e[2' '"\e[20' '"\e[200' '"\C-x'; do
      [[ $'\n'$__term41_bindings$'\n' != *$'\n'"$__term41_key"'"'* ]] || return 1
    done
  }

  __term41_wrap_prompt() {
    local __term41_prompt=${PS1-}
    local __term41_old_prefix=${__term41_ps1_prefix-}
    local __term41_suffix='\[\033]133;B;term41=@TERM41_PROMPT_TOKEN@\007\]'
    if [[ -n $__term41_old_prefix ]]; then
      __term41_prompt=${__term41_prompt//"$__term41_old_prefix"/}
    fi
    __term41_prompt_serial=$(( ${__term41_prompt_serial:-0} + 1 ))
    local __term41_replay=
    if __term41_bash_multiline_replay; then
      __term41_replay=';multiline-replay=1'
    fi
    __term41_ps1_prefix='\[\033]133;A;term41=@TERM41_PROMPT_TOKEN@;bash='"$__term41_prompt_serial$__term41_replay"'\007\]'
    PS1="$__term41_ps1_prefix${__term41_prompt//"$__term41_suffix"/}$__term41_suffix"
    # PROMPT_COMMAND can re-export PS1, and allexport can export our assignments.
    builtin export -n PS1 __term41_ps1_prefix
  }

  __term41_prompt_command_end() {
    if [ -n "${__term41_original_status+x}" ]; then
      __term41_prompt_command "$__term41_original_status" || :
      unset __term41_original_status
    fi
    # Prompt frameworks rebuild PS1 in PROMPT_COMMAND, so attach markers last.
    __term41_wrap_prompt
    __term41_update_ps0
    __term41_in_prompt=0
  }

  __term41_preexec() {
    if [ "${__term41_command_running:-0}" = 1 ] ||
       [ "${__term41_in_prompt:-0}" = 1 ] ||
       [ -n "${READLINE_POINT+x}" ] ||
       [[ "${1-${FUNCNAME[1]-}}" == __term41_* ]]; then
      return
    fi
    case "${BASH_COMMAND:-}" in
      __term41_prompt_command*|*'__term41_original_status=$?'*) return ;;
    esac
    # When PS0 works, only Bash accepting a command should start a region.
    if __term41_bash_supports_ps0 && shopt -q promptvars; then
      return
    fi
    __term41_command_running=1
    __term41_emit_osc133 'C;term41=@TERM41_PROMPT_TOKEN@;bash-history-unknown'
  }

  __term41_after_user_debug() {
    local __term41_debug_status=$1
    # With extdebug, a failing DEBUG handler tells Bash to skip the command.
    if [ "$__term41_debug_status" = 0 ] || ! shopt -q extdebug; then
      __term41_preexec "${FUNCNAME[1]-}"
    fi
    return "$__term41_debug_status"
  }

  __term41_install_debug() {
    # Bash 5.3 in POSIX mode prints a reset command for an unset trap.
    if [[ -z $1 || $1 == 'trap -- - DEBUG' ]]; then
      builtin trap '__term41_preexec "${FUNCNAME[0]-}" "$_"' DEBUG
      return
    fi
    # Decode Bash's quoted trap listing as arguments, without running its body.
    builtin eval "set -- ${1#trap -- }"
    # Run the user's code first so it sees the original status and PIPESTATUS.
    builtin trap "$1"$'\n''__term41_after_user_debug "$?" "$_"' DEBUG
  }

  __term41_bash_history_start() {
    local __term41_entry __term41_encoded
    local LC_ALL=C
    if [[ -n ${HISTIGNORE:-} ]]; then
      __term41_emit_osc133 'C;term41=@TERM41_PROMPT_TOKEN@;bash-history-filtered'
    elif __term41_entry=$(HISTTIMEFORMAT= builtin history 1 && printf .) &&
         [[ ${__term41_entry%$'\n.'} =~ ^[[:space:]]*[0-9]+[[:space:]][[:space:]](.*)$ ]] &&
         (( ${#BASH_REMATCH[1]} <= 8192 )); then
      __term41_percent_encode_path "${BASH_REMATCH[1]}"
      printf '\033]133;C;term41=@TERM41_PROMPT_TOKEN@;bash-history=%s\007' "$__term41_encoded"
    else
      __term41_emit_osc133 'C;term41=@TERM41_PROMPT_TOKEN@;bash-history-unknown'
    fi
  }

  __term41_update_ps0() {
    # Remove only our contribution before honoring the current promptvars setting.
    PS0=${PS0-}
    PS0=${PS0#"$__term41_ps0_prefix"}
    __term41_ps0_prefix=
    if __term41_bash_supports_ps0 && shopt -q promptvars; then
      __term41_ps0_prefix='$(__term41_bash_history_start)'
      # shellcheck disable=SC2016
      __term41_ps0_prefix='${__term41_command_running:0:$((__term41_command_running=1,0))}'"$__term41_ps0_prefix"
      PS0="$__term41_ps0_prefix$PS0"
    fi
    builtin export -n PS0 __term41_ps0_prefix
  }

  __term41_prompt_decl="$(declare -p PROMPT_COMMAND 2>/dev/null)" || __term41_prompt_decl=
  if [[ $__term41_prompt_decl == 'declare -a'* ]] &&
     (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
    PROMPT_COMMAND=('__term41_original_status=$? __term41_in_prompt=1' "${PROMPT_COMMAND[@]}" __term41_prompt_command_end)
  elif [ -n "${PROMPT_COMMAND:-}" ]; then
    # Expansion captures the exit status without running an extra command.
    PROMPT_COMMAND='case "${__term41_empty:0:$((__term41_original_status=$?,__term41_in_prompt=1,0))}" in *)
'"$PROMPT_COMMAND"'
;; esac
__term41_prompt_command_end'
  else
    PROMPT_COMMAND='__term41_prompt_command || :; __term41_prompt_command_end'
  fi
  builtin export -n PROMPT_COMMAND
  unset __term41_prompt_decl

  __term41_update_ps0
  if [[ ${__term41_restore_allexport:-0} == 1 ]]; then
    unset __term41_restore_allexport
    set -a
  fi
  # Query in the same startup file that loaded the profiles. Sourcing another
  # file can hide their DEBUG trap here when functrace is off.
  if [[ $- == *i* ]] || ! __term41_bash_supports_ps0; then
    __term41_install_debug "$(builtin trap -p DEBUG)"
  fi
fi
"#;

pub(super) fn uses_native_posix_startup(environment: &HookEnvironment<'_>) -> bool {
    // An explicitly POSIX shell already uses ENV as its startup file.
    environment.posixly_correct.is_some() || bash_option_requested(environment.shellopts, b"posix")
}

pub(super) fn install(
    temp_dir: &Path,
    shell_path: OsString,
    prompt_token: &str,
    environment: &HookEnvironment<'_>,
) -> io::Result<HookedCommand> {
    let bootstrap = if cfg!(unix) {
        // Bash ignores --rcfile in login shells, but POSIX startup reads ENV.
        // Switch back before running the normal Bash login profiles.
        r#"set +o posix
if [ "$__TERM41_BASH_INHERIT_ERREXIT" != 1 ]; then
  builtin shopt -u inherit_errexit 2>/dev/null || :
fi
if [ "$__TERM41_BASH_ENV_SET" = 1 ]; then
  export ENV="$__TERM41_BASH_ENV_VALUE"
else
  unset ENV
fi
unset __TERM41_BASH_INIT __TERM41_BASH_ENV_SET __TERM41_BASH_ENV_VALUE __TERM41_BASH_INHERIT_ERREXIT
"#
    } else {
        ""
    };
    let rc = format!(
        r#"{bootstrap}if [ -r /etc/profile ]; then
  . /etc/profile
fi
for __term41_profile in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
  if [ -r "$__term41_profile" ]; then
    . "$__term41_profile"
    break
  fi
done
unset __term41_profile
{BASH_HOOK}
"#,
    );
    let rc_path = write_hook(temp_dir, "bashrc", &rc, prompt_token)?;
    if cfg!(unix) {
        let (present, value) = environment
            .bash_env
            .map_or(("0", OsStr::new("")), |value| ("1", value));
        let inherit_errexit = if bash_option_requested(environment.bashopts, b"inherit_errexit") {
            "1"
        } else {
            "0"
        };
        return Ok(HookedCommand {
            program: shell_path,
            args: ["--login", "--noprofile", "--posix", "-i"]
                .map(OsString::from)
                .into(),
            env: vec![
                // Let Bash expand the variable once, keeping the path literal.
                ("ENV".into(), "${__TERM41_BASH_INIT}".into()),
                ("__TERM41_BASH_INIT".into(), rc_path.into()),
                ("__TERM41_BASH_ENV_SET".into(), present.into()),
                ("__TERM41_BASH_ENV_VALUE".into(), value.to_owned()),
                (
                    "__TERM41_BASH_INHERIT_ERREXIT".into(),
                    inherit_errexit.into(),
                ),
            ],
        });
    }
    Ok(HookedCommand {
        program: shell_path,
        args: vec![
            OsString::from("--rcfile"),
            rc_path.into(),
            OsString::from("-i"),
        ],
        env: Vec::new(),
    })
}

fn bash_option_requested(
    options: Option<&OsStr>,
    option: &[u8],
) -> bool {
    options.is_some_and(|options| {
        options
            .as_encoded_bytes()
            .split(|&byte| byte == b':')
            .any(|entry| entry == option)
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    #[cfg(unix)]
    use crate::create_temp_dir;
    use crate::detect_shell_path;
    use crate::install_shell_hooks_with_environment;
    use crate::tests::osc133_markers;

    fn test_hook() -> String {
        crate::render_hook(BASH_HOOK, "test-token")
    }

    #[cfg(unix)]
    fn install_bash(environment: HookEnvironment<'_>) -> crate::InstalledHooks {
        install_shell_hooks_with_environment(
            detect_shell_path(Some(OsStr::new("bash"))),
            environment,
        )
        .unwrap()
        .unwrap()
    }

    #[cfg(unix)]
    fn login_bash(
        installed: &crate::InstalledHooks,
        home: &Path,
    ) -> std::process::Command {
        let command = installed.command();
        let mut shell = std::process::Command::new(&command.program);
        shell
            .args(&command.args)
            .env("HOME", home)
            .env_remove("POSIXLY_CORRECT")
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .envs(command.env.iter().map(|(key, value)| (key, value)));
        shell
    }

    #[test]
    fn installs_bash_with_temp_startup_file() {
        let installed = install_shell_hooks_with_environment(
            detect_shell_path(Some(OsStr::new("/bin/bash"))),
            HookEnvironment::default(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(installed.command.program, OsString::from("/bin/bash"));
        #[cfg(unix)]
        assert_eq!(
            installed.command.args,
            ["--login", "--noprofile", "--posix", "-i"]
        );
        #[cfg(not(unix))]
        assert_eq!(installed.command.args[0], OsString::from("--rcfile"));
        let rc = fs::read_to_string(installed.temp_dir.as_ref().unwrap().join("bashrc")).unwrap();
        assert!(rc.contains("/etc/profile"));
        assert!(rc.contains(".bash_profile"));
        assert!(rc.contains("__term41_install_debug"));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn relative_tmpdir_hook_loads_from_another_directory() {
        use std::process::Command;

        const RELATIVE_TMPDIR: &str = "relative hook temp";
        if std::env::var_os("TMPDIR").as_deref() != Some(OsStr::new(RELATIVE_TMPDIR)) {
            let root = create_temp_dir().unwrap();
            fs::create_dir(root.join(RELATIVE_TMPDIR)).unwrap();
            fs::create_dir(root.join("shell")).unwrap();
            // Use a subprocess to keep the relative TMPDIR and cwd local to
            // this test.
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "bash::tests::relative_tmpdir_hook_loads_from_another_directory",
                    "--include-ignored",
                ])
                .env("TMPDIR", RELATIVE_TMPDIR)
                .current_dir(&root)
                .output()
                .unwrap();
            fs::remove_dir_all(root).unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let installed = install_bash(HookEnvironment::default());
        let home = std::env::current_dir().unwrap().join("shell");
        fs::write(
            home.join(".bash_profile"),
            "export term41_test_profile=ran\n",
        )
        .unwrap();
        let output = login_bash(&installed, &home)
            .args([
                "-c",
                "test \"$term41_test_profile\" = ran && type -t __term41_prompt_command",
            ])
            .current_dir(&home)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stdout.ends_with(b"function\n"), "{output:?}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires bash on PATH; run the shell integration tests explicitly"]
    fn hooked_bash_loads_login_profile_in_native_bash_mode() {
        let installed = install_bash(HookEnvironment {
            bash_env: Some(OsStr::new("original $ENV")),
            ..HookEnvironment::default()
        });
        let home = installed.temp_dir.as_ref().unwrap();
        fs::write(
            home.join(".bash_profile"),
            r#"shopt -q login_shell && [[ ! -o posix ]] && export TERM41_PROFILE_RAN=1
unset PROMPT_COMMAND
set -e
"#,
        )
        .unwrap();
        fs::write(
            home.join(".profile"),
            "export TERM41_PROFILE_RAN=unexpected\n",
        )
        .unwrap();
        let literal_init_path = home.join("$literal-init");
        fs::rename(home.join("bashrc"), &literal_init_path).unwrap();

        let output = login_bash(&installed, home)
            .args([
                "-c",
                r#"printf '%s\n' "$TERM41_PROFILE_RAN" "$ENV"; type -t __term41_prompt_command"#,
            ])
            .env_remove("TERM41_PROFILE_RAN")
            .env("__TERM41_BASH_INIT", literal_init_path)
            .output()
            .expect("run bash login hook test");
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stdout.ends_with(b"1\noriginal $ENV\nfunction\n"));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn hooked_bash_preserves_the_login_profiles_debug_trap() {
        let installed = install_bash(HookEnvironment::default());
        let home = installed.temp_dir.as_ref().unwrap();
        fs::write(
            home.join(".bash_profile"),
            r#"shopt -u promptvars
set +o history
PS1='term41-test> '
trap 'if [[ $BASH_COMMAND == false ]]; then printf "profile DEBUG ran\n"; fi' DEBUG
"#,
        )
        .unwrap();
        let input = home.join("commands");
        fs::write(&input, "false\nexit 0\n").unwrap();
        let output = login_bash(&installed, home)
            .stdin(fs::File::open(input).unwrap())
            .env_remove("PROMPT_COMMAND")
            .output()
            .expect("run bash login hook test");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            stdout.matches("profile DEBUG ran\n").count(),
            1,
            "{stdout:?}"
        );
        let token = installed.prompt_token().unwrap();
        let start = format!("C;term41={token};bash-history-unknown");
        let end = format!("D;1;term41={token}");
        assert_eq!(osc133_markers(&stdout), [start.as_str(), &end, &start]);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash 4.4 or newer; run the shell integration tests explicitly"]
    fn hooked_bash_inherits_errexit_only_when_requested() {
        for (bashopts, before_rc, rc, after_rc) in [
            ("extglob", "off", "", "off"),
            ("extglob", "off", "shopt -s inherit_errexit", "on"),
            ("extglob:inherit_errexit", "on", "", "on"),
            (
                "inherit_errexit:extglob",
                "on",
                "shopt -u inherit_errexit",
                "off",
            ),
        ] {
            let installed = install_bash(HookEnvironment {
                shellopts: Some(OsStr::new("pipefail")),
                bashopts: Some(OsStr::new(bashopts)),
                ..HookEnvironment::default()
            });
            let home = installed.temp_dir.as_ref().unwrap();
            fs::write(
                home.join(".bash_profile"),
                r#"if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) )); then
  exit 77
fi
shopt -q login_shell && [[ ! -o posix && -o pipefail ]] && shopt -q extglob || exit 3
set -e
term41_test_errexit() {
  if [[ $- == *e* ]]; then printf 'on'; else printf 'off'; fi
}
TERM41_TEST_BEFORE_RC=$(term41_test_errexit)
. "$HOME/.bashrc"
"#,
            )
            .unwrap();
            fs::write(home.join(".bashrc"), rc).unwrap();
            let output = login_bash(&installed, home)
                .args([
                    "-c",
                    r#"printf '%s\n' "$TERM41_TEST_BEFORE_RC" "$(term41_test_errexit)"
type -t __term41_prompt_command"#,
                ])
                .env("SHELLOPTS", "pipefail")
                .env("BASHOPTS", bashopts)
                .output()
                .unwrap();
            assert_ne!(output.status.code(), Some(77), "requires Bash 4.4 or newer");
            assert!(output.status.success(), "{bashopts}, {rc}: {output:?}");
            let expected = format!("{before_rc}\n{after_rc}\nfunction\n");
            assert!(
                output.stdout.ends_with(expected.as_bytes()),
                "{bashopts}, {rc}: {output:?}"
            );
        }
    }

    #[test]
    fn explicitly_posix_bash_keeps_its_native_env_startup() {
        for environment in [
            HookEnvironment {
                posixly_correct: Some(OsStr::new("")),
                ..HookEnvironment::default()
            },
            HookEnvironment {
                shellopts: Some(OsStr::new("braceexpand:posix:vi")),
                ..HookEnvironment::default()
            },
        ] {
            let hooks = install_shell_hooks_with_environment(
                detect_shell_path(Some(OsStr::new("bash"))),
                environment,
            )
            .unwrap();
            assert!(hooks.is_none());
        }
    }
    #[cfg(unix)]
    #[test]
    #[ignore = "requires bash on PATH; run the shell integration tests explicitly"]
    fn bash_scalar_prompt_command_preserves_trailing_semicolons_and_comments() {
        for command in ["printf user-hook;", "printf user-hook # comment"] {
            let script = format!(
                r#"
                unset __TERM41_SHELL_INTEGRATION_INSTALLED
                PS1='prompt> '
                PROMPT_COMMAND='{command}'
                {hook}
                eval "$PROMPT_COMMAND" || exit 1
                printf '%s' "$PS1"
                "#,
                hook = test_hook(),
            );
            let output = std::process::Command::new("bash")
                .args(["--noprofile", "--norc", "-ic", &script])
                .env_remove("BASH_ENV")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("user-hook"), "{text:?}");
            assert!(text.contains(r"\033]133;A"));
            assert!(text.contains(r"\033]133;B"));
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires bash on PATH; run the shell integration tests explicitly"]
    fn bash_scalar_prompt_command_preserves_pipeline_status() {
        let script = format!(
            r#"
            set -u
            PS1='prompt> '
            PROMPT_COMMAND='printf "status=%s pipeline=%s\n" "$?" "${{PIPESTATUS[*]}}"'
            {hook}
            false | true
            eval "$PROMPT_COMMAND"
            set -o pipefail
            false | true
            eval "$PROMPT_COMMAND"
            "#,
            hook = test_hook(),
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .env_remove("BASH_ENV")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("status=0 pipeline=1 0"), "{stdout:?}");
        assert!(stdout.contains("status=1 pipeline=1 0"), "{stdout:?}");
    }

    #[cfg(unix)]
    fn run_interactive_bash(
        startup: &str,
        input: &str,
    ) -> std::process::Output {
        use std::io::Write;
        use std::process::Stdio;

        let mut bash = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-i"])
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .env_remove("POSIXLY_CORRECT")
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            .env_remove("PROMPT_COMMAND")
            .env_remove("ATUIN_SESSION")
            .env_remove("ATUIN_HISTORY_ID")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .env("HISTFILE", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        write!(
            bash.stdin.take().unwrap(),
            "{{\n{startup}\n{}\n}}\n{input}",
            test_hook(),
        )
        .unwrap();
        bash.wait_with_output().unwrap()
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_wraps_an_unset_prompt_with_nounset_enabled() {
        let output = run_interactive_bash(
            "set -u\nunset PS1 PROMPT_COMMAND",
            "PS1='visible prompt> '\nunset PS1\nexit 0\n",
        );
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains("unbound variable"), "{stderr:?}");
        let prompts: Vec<_> = osc133_markers(&stderr)
            .into_iter()
            .filter(|marker| marker.starts_with("A;") || marker.starts_with("B;"))
            .collect();
        let end = "B;term41=test-token";
        assert_eq!(
            prompts,
            [
                "A;term41=test-token;bash=1",
                end,
                "A;term41=test-token;bash=2",
                end,
                "A;term41=test-token;bash=3",
                end
            ]
        );
        assert!(stderr.contains(
            "\x1b]133;A;term41=test-token;bash=2\x07visible prompt> \
             \x1b]133;B;term41=test-token\x07"
        ));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_debug_trap_preserves_last_argument() {
        let user_trap = r#"trap 'case $BASH_COMMAND in "printf "*"<%s>"*) printf "user saw <%s>\n" "$_"; : user-last;; esac' DEBUG"#;
        for promptvars in ["-s", "-u"] {
            for (trap, expected) in [("", "<example.txt>\n"), (user_trap, "<user-last>\n")] {
                let output = run_interactive_bash(
                    &format!("PS0=\nunset HISTIGNORE\nshopt {promptvars} promptvars\n{trap}"),
                    "printf '%s' example.txt\nprintf '<%s>\\n' \"$_\"\nexit 0\n",
                );
                assert!(output.status.success(), "{output:?}");
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert!(
                    stdout.contains(expected),
                    "{promptvars}, {trap}: {stdout:?}"
                );
                assert_eq!(
                    stdout.contains("user saw <example.txt>\n"),
                    !trap.is_empty()
                );
                if promptvars == "-u" {
                    assert_eq!(
                        stdout
                            .matches("\x1b]133;C;term41=test-token;bash-history-unknown\x07")
                            .count(),
                        3
                    );
                }
                assert_eq!(
                    stdout.matches("\x1b]133;D;0;term41=test-token\x07").count(),
                    2
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_posix_startup_with_errexit_installs_an_unset_debug_trap() {
        let output = run_interactive_bash(
            "set -o posix\nset -e\ntrap - DEBUG\nshopt -u promptvars",
            "printf 'startup-completed\\n'\nexit 0\n",
        );
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("startup-completed\n"), "{stdout:?}");
        assert_eq!(
            osc133_markers(&stdout),
            [
                "C;term41=test-token;bash-history-unknown",
                "D;0;term41=test-token",
                "C;term41=test-token;bash-history-unknown"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_prompt_wrapper_stays_out_of_child_environments() {
        for (label, startup) in [
            (
                "exported unset",
                "unset PROMPT_COMMAND; export PROMPT_COMMAND",
            ),
            ("exported empty", "export PROMPT_COMMAND="),
            (
                "exported scalar",
                r#"export PROMPT_COMMAND='printf "parent-callback:%s:%s\n" "$?" "${PIPESTATUS[*]}"'"#,
            ),
            (
                "exported array",
                r#"if (( BASH_VERSINFO[0] < 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] < 1) )); then
                    exit 77
                fi
                PROMPT_COMMAND=([2]='printf "parent-callback:%s:%s\n" "$?" "${PIPESTATUS[*]}"'
                                [5]='printf "parent-second\n"')
                export PROMPT_COMMAND"#,
            ),
            (
                "allexport",
                r#"PROMPT_COMMAND='printf "parent-callback:%s:%s\n" "$?" "${PIPESTATUS[*]}"'
                set -a"#,
            ),
        ] {
            let output = run_interactive_bash(
                startup,
                concat!(
                    "false | true\n",
                    "bash --noprofile --norc -i <<< 'echo child-command; exit'\n",
                    "bash --noprofile --norc -c 'printf \"child-env:%s\\n\" ",
                    "\"${PROMPT_COMMAND-unset}\"'\nexit 0\n",
                ),
            );
            if label == "exported array" && output.status.code() == Some(77) {
                continue;
            }
            assert!(output.status.success(), "{label}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stdout.contains("child-command\n"), "{label}: {stdout:?}");
            assert!(stdout.contains("child-env:unset\n"), "{label}: {stdout:?}");
            assert!(!stderr.contains("command not found"), "{label}: {stderr:?}");
            assert!(
                stdout.contains("\x1b]133;D;0;term41=test-token\x07"),
                "{label}: {stdout:?}"
            );
            if matches!(label, "exported scalar" | "exported array" | "allexport") {
                assert!(
                    stdout.contains("parent-callback:0:1 0\n"),
                    "{label}: {stdout:?}"
                );
                assert_eq!(
                    stdout.matches("parent-callback:").count(),
                    4,
                    "{label}: {stdout:?}"
                );
            }
            if label == "exported array" {
                assert!(
                    stdout.contains("parent-callback:0:1 0\nparent-second\n"),
                    "{stdout:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_ps0_and_ps1_stay_out_of_nested_shells() {
        for (mode, settings) in [
            ("exported", "export PS0 PS1"),
            ("allexport at startup", "set -a"),
            (
                "allexport during prompt redraw",
                "PROMPT_COMMAND='set -a; PS0=parent-preexec; PS1=parent-prompt'",
            ),
        ] {
            let output = run_interactive_bash(
                &format!(
                    "unset PROMPT_COMMAND PS0 \
                     PS1\n{settings}\nPS0=parent-preexec\nPS1=parent-prompt"
                ),
                concat!(
                    "user_export=preserved\n",
                    "bash --noprofile --norc -i 2>&1 <<'CHILD'\n",
                    "printf 'child:%s:%s:%s\\n' \"${PS0-unset}\" ",
                    "\"${__TERM41_SHELL_INTEGRATION_INSTALLED-unset}\" ",
                    "\"${user_export-unset}\"\n",
                    "if declare -F __term41_bash_history_start; then exit 17; fi\n",
                    "exit 0\nCHILD\n",
                    "exit $?\n",
                ),
            );
            assert!(output.status.success(), "{mode}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let stderr = String::from_utf8(output.stderr).unwrap();
            let export = if mode == "exported" {
                "unset"
            } else {
                "preserved"
            };
            assert!(
                stdout.contains(&format!("child:unset:unset:{export}\n")),
                "{mode}: {stdout:?}"
            );
            assert!(!stdout.contains("parent-prompt"), "{mode}: {stdout:?}");
            assert!(!stdout.contains("parent-preexec"), "{mode}: {stdout:?}");
            assert!(!stdout.contains("command not found"), "{mode}: {stdout:?}");
            assert!(stderr.contains("parent-prompt"), "{mode}: {stderr:?}");
            assert!(
                stderr.contains("\x1b]133;A;term41=test-token;bash="),
                "{mode}: {stderr:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_prompt_keeps_errexit_and_the_previous_command_status() {
        for (label, startup) in [
            ("unset", "unset PROMPT_COMMAND"),
            ("empty", "PROMPT_COMMAND="),
            (
                "scalar",
                r#"PROMPT_COMMAND='printf "first:%s:%s\n" "$?" "${PIPESTATUS[*]}"; false && true'"#,
            ),
            (
                "array",
                r#"if (( BASH_VERSINFO[0] < 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] < 1) )); then
                    exit 77
                fi
                PROMPT_COMMAND=([2]='printf "first:%s:%s\n" "$?" "${PIPESTATUS[*]}"; false && true'
                                [5]='printf "second:%s:%s\n" "$?" "${PIPESTATUS[*]}"; false && true')"#,
            ),
        ] {
            let output = run_interactive_bash(
                &format!("set -e\n{startup}"),
                concat!(
                    "false | true\nfalse && true\n(exit 34) && true\n",
                    "printf 'alive:%s\\n' \"$?\"\nexit 0\n",
                ),
            );
            if label == "array" && output.status.code() == Some(77) {
                continue;
            }
            assert!(output.status.success(), "{label}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains("alive:34\n"), "{label}: {stdout:?}");
            if matches!(label, "scalar" | "array") {
                assert!(stdout.contains("first:0:1 0\n"), "{stdout:?}");
                assert!(stdout.contains("first:34:34\n"), "{stdout:?}");
            }
            if label == "array" {
                assert!(stdout.contains("first:0:1 0\nsecond:0:1 0\n"), "{stdout:?}");
                assert!(stdout.contains("first:34:34\nsecond:34:34\n"), "{stdout:?}");
            }
            let completed: Vec<_> = osc133_markers(&stdout)
                .into_iter()
                .filter(|marker| marker.starts_with("D;"))
                .collect();
            assert_eq!(
                completed,
                [
                    "D;0;term41=test-token",
                    "D;1;term41=test-token",
                    "D;34;term41=test-token",
                    "D;0;term41=test-token"
                ],
                "{label}: {stdout:?}"
            );
        }

        let output = run_interactive_bash("set -e\nPROMPT_COMMAND='false'", "exit 0\n");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash 4.4 or newer; run the shell integration tests explicitly"]
    fn bash_prompt_with_existing_markers_keeps_rendering_and_authenticates_each_draw() {
        let root = create_temp_dir().unwrap();
        let hook = write_hook(&root, "term41.bash", BASH_HOOK, "local").unwrap();
        let script = r#"
            PS1='\[\033]133;A\007\]$(echo render >> "$2"; printf left) \[\033]133;B\033\\\]'
            . "$1"
            __term41_wrap_prompt
            printf '%s\n' "${PS1@P}" "${PS1@P}"
            __term41_wrap_prompt
            printf '%s\n' "${PS1@P}"
        "#;
        let renders = root.join("renders");
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", script, "bash"])
            .arg(hook)
            .arg(&renders)
            .env_remove("BASH_ENV")
            .env_remove("POSIXLY_CORRECT")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .output()
            .expect("run bash prompt hook test");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let expected = [1, 1, 2].map(|serial| {
            format!(
                "\x1b]133;A;term41=local;bash={serial}\x07\x1b]133;A\x07left \
                 \x1b]133;B\x1b\\\x1b]133;B;term41=local\x07"
            )
        });
        assert_eq!(stdout.lines().collect::<Vec<_>>(), expected);
        assert_eq!(
            fs::read_to_string(renders).unwrap(),
            "render\nrender\nrender\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires Bash 4.4 or newer; run the shell integration tests explicitly"]
    fn bash_prompt_redraw_does_not_finish_a_command() {
        let script = format!(
            r#"
            if (( BASH_VERSINFO[0] < 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] < 4) )); then
                exit 77
            fi
            unset __TERM41_SHELL_INTEGRATION_INSTALLED
            PS0=
            PS1='test prompt> '
            unset HISTIGNORE
            PWD='/term41 test'
            {hook}
            __term41_prompt_command
            __term41_prompt_command_end
            printf '%s' "${{PS1@P}}"
            __term41_preexec
            : redraw
            __term41_prompt_command
            __term41_prompt_command_end
            printf '%s' "${{PS0@P}}"
            true
            __term41_prompt_command
            __term41_prompt_command_end
            : another redraw
            __term41_prompt_command
            __term41_prompt_command_end
            "#,
            hook = test_hook(),
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .env_remove("BASH_ENV")
            .env_remove("POSIXLY_CORRECT")
            .env_remove("SHELLOPTS")
            .output()
            .expect("run bash prompt hook test");
        assert_ne!(output.status.code(), Some(77), "requires Bash 4.4 or newer");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            osc133_markers(&stdout),
            [
                "A;term41=test-token;bash=1",
                "B;term41=test-token",
                "C;term41=test-token;bash-history-unknown",
                "D;0;term41=test-token",
            ]
        );
        assert!(stdout.contains("\x1b]7;file://localhost/term41%20test\x07"));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash 4.4 or newer; run the shell integration tests explicitly"]
    fn bash_reports_histignore_at_execution_without_exposing_patterns() {
        let output = run_interactive_bash(
            "PS0=; unset HISTIGNORE; shopt -s promptvars",
            "HISTIGNORE='echo sample*'\necho sample\nunset HISTIGNORE\necho ordinary\nexit 0\n",
        );
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        let markers: Vec<_> = osc133_markers(&stderr)
            .into_iter()
            .filter(|marker| marker.starts_with("C;"))
            .collect();
        assert_eq!(
            markers,
            [
                "C;term41=test-token;bash-history=HISTIGNORE%3D%27echo%20sample%2A%27",
                "C;term41=test-token;bash-history-filtered",
                "C;term41=test-token;bash-history-filtered",
                "C;term41=test-token;bash-history=echo%20ordinary",
                "C;term41=test-token;bash-history=exit%200",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash 4.4 or newer; run the shell integration tests explicitly"]
    fn bash_ps0_limits_history_by_bytes_before_encoding() {
        let script = format!(
            r#"
            unset __TERM41_SHELL_INTEGRATION_INSTALLED HISTIGNORE HISTCONTROL
            HISTSIZE=100
            PS0=
            set -o history
            shopt -s promptvars
            {hook}
            {{ history -s -- "$1"; printf '%s' "${{PS0@P}}"; }}
            {{ history -s -- "$2"; printf '%s' "${{PS0@P}}"; }}
            "#,
            hook = test_hook(),
        );
        let leading = "x".repeat(124);
        let safe = "A-Za_z09.~/-".repeat(22);
        let payload = format!("{leading}é%{safe}{}", "é%".repeat(2598));
        let at_limit = format!(": '{payload}xxx'");
        let over_limit = format!(": '{payload}xxxx'");
        assert_eq!(at_limit.len(), 8192);
        assert_eq!(over_limit.len(), 8193);
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script, "bash"])
            .args([at_limit, over_limit])
            .env_remove("BASH_ENV")
            .env_remove("POSIXLY_CORRECT")
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            .env("HISTFILE", "")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let encoded = format!(
            "C;term41=test-token;bash-history=%3A%20%27{leading}%C3%A9%25{safe}{}xxx%27",
            "%C3%A9%25".repeat(2598)
        );
        assert_eq!(
            osc133_markers(&stdout),
            [encoded.as_str(), "C;term41=test-token;bash-history-unknown"]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash; run the shell integration tests explicitly"]
    fn bash_tracks_commands_without_prompt_expansion_or_history() {
        use std::io::Write;
        use std::process::Stdio;

        let root = create_temp_dir().unwrap();
        let profile = root.join("bashrc");
        fs::write(
            &profile,
            format!(
                concat!(
                    "shopt -u promptvars\nset +o history\nPS1='term41-test> '\n",
                    "trap '[[ $BASH_COMMAND != false ]] || printf \"user DEBUG handler\\n\"' \
                     DEBUG\n",
                    "{}",
                ),
                test_hook()
            ),
        )
        .unwrap();
        let mut bash = std::process::Command::new("bash")
            .args(["--noprofile", "--rcfile"])
            .arg(profile)
            .arg("-i")
            .env_remove("BASH_ENV")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        bash.stdin
            .take()
            .unwrap()
            .write_all(b"printf 'command output\\n'\nfalse\nexit 0\n")
            .unwrap();
        let output = bash.wait_with_output().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.contains("command output\n"));
        assert!(stdout.contains("user DEBUG handler\n"));
        assert!(!stdout.contains("${__term41_command_running:"));
        assert!(!stderr.contains("${__term41_command_running:"));
        let markers = osc133_markers(&stdout);
        assert!(markers.contains(&"C;term41=test-token;bash-history-unknown"));
        let completed: Vec<_> = markers
            .into_iter()
            .filter(|marker| marker.starts_with("D;"))
            .collect();
        assert_eq!(
            completed,
            ["D;0;term41=test-token", "D;1;term41=test-token"]
        );
    }
    #[cfg(unix)]
    #[test]
    fn bash_encodes_prompt_paths_in_place_and_reuses_equal_cwd_paths() {
        let root = create_temp_dir().unwrap();
        fs::create_dir(root.join("work %")).unwrap();
        std::os::unix::fs::symlink("work %", root.join("link %")).unwrap();
        let hook = write_hook(&root, "term41.bash", BASH_HOOK, "local").unwrap();
        let script = r#"
            set -eu
            . "$1"
            definition=$(declare -f __term41_percent_encode_path)
            eval "${definition/__term41_percent_encode_path/__term41_original_encoder}"
            calls=0
            __term41_percent_encode_path() {
              calls=$((calls + 1))
              __term41_original_encoder "$@"
            }

            cd -- './work %'
            HISTFILE=/dev/null
            __term41_emit_cwd
            [[ $calls == 1 ]]

            cd -- '../link %'
            set -o history
            HISTFILE='history %' HISTSIZE=100 HISTFILESIZE=100 HISTTIMEFORMAT=
            __term41_emit_cwd
            [[ $calls == 4 ]]

            # Use a case-only alias for PWD even on case-insensitive filesystems.
            PWD=${PWD%/*}/'Work %'
            shopt -s nocasematch
            HISTFILE=/dev/null
            __term41_emit_cwd
            [[ $calls == 6 ]]
            unset HISTFILE
        "#;
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", script, "bash"])
            .arg(hook)
            .current_dir(&root)
            .env_remove("BASH_ENV")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .env_remove("ATUIN_SESSION")
            .env_remove("ATUIN_HISTORY_ID")
            .env_remove("histchars")
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");

        let stdout = String::from_utf8(output.stdout).unwrap();
        let markers: Vec<_> = stdout.split_terminator('\x07').collect();
        assert_eq!(markers.len(), 9, "{stdout:?}");
        let logical = markers[0].strip_prefix("\x1b]7;file://localhost").unwrap();
        assert!(logical.ends_with("/work%20%25"));
        assert_eq!(markers[1], "\x1b]133;H;term41=local;disabled");
        assert_eq!(
            markers[2],
            format!("\x1b]133;P;term41=local;file://localhost{logical}")
        );
        assert!(markers[3].ends_with("/link%20%25"), "{stdout:?}");
        assert_eq!(
            markers[4],
            format!("\x1b]133;H;term41=local;bash;file://localhost{logical}/history%20%25")
        );
        assert_eq!(markers[5], markers[2]);
        assert_eq!(
            markers[6],
            format!(
                "\x1b]7;file://localhost{}/Work%20%25",
                logical.strip_suffix("/work%20%25").unwrap()
            )
        );
        assert_eq!(markers[7], markers[1]);
        assert_eq!(markers[8], markers[2]);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_reports_the_entered_directory_even_after_retargeting_a_symlink() {
        let root = create_temp_dir().unwrap();
        let physical = root.join("a");
        let logical = root.join("current");
        fs::create_dir(&physical).unwrap();
        fs::create_dir(root.join("b")).unwrap();
        std::os::unix::fs::symlink("a", &logical).unwrap();
        let script = format!(
            "unset __TERM41_SHELL_INTEGRATION_INSTALLED\n{}\ncd -- \"$1/current\" && ln -sfn b \
             \"$1/current\" && __term41_emit_cwd",
            test_hook(),
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script, "bash"])
            .arg(&root)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(&format!("\x1b]7;file://localhost{}\x07", logical.display())));
        assert!(stdout.contains(&format!(
            "\x1b]133;P;term41=test-token;file://localhost{}\x07",
            physical.canonicalize().unwrap().display()
        )));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_reports_history_after_its_working_directory_is_deleted() {
        let root = create_temp_dir().unwrap();
        fs::create_dir(root.join("work")).unwrap();
        std::os::unix::fs::symlink("/bin/sh", root.join("atuin")).unwrap();
        let quoted_root = root.to_string_lossy().replace('\'', r#"'\''"#);
        let output = run_interactive_bash(
            &format!(
                "root='{quoted_root}'\nHISTFILE=\"$root/inherited\"\nHISTSIZE=100 \
                 HISTFILESIZE=100\nHISTTIMEFORMAT=\nset -o history"
            ),
            "cd -- \"$root/work\" && command rmdir -- \"$root/work\"; unset \
             HISTFILE\nHISTFILE=\"$root/absolute\"\nHISTFILE=relative\nPATH=\"$root:$PATH\" \
             ATUIN_SESSION=test\nexit 0\n",
        );
        fs::remove_dir_all(&root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let markers: Vec<_> = stdout
            .split("\x1b]133;")
            .skip(1)
            .filter_map(|part| part.split_once('\x07').map(|(marker, _)| marker))
            .collect();
        let history: Vec<_> = markers
            .iter()
            .copied()
            .filter(|marker| marker.starts_with("H;"))
            .collect();
        assert_eq!(history.len(), 5, "{stdout:?}");
        assert!(history[0].ends_with("/inherited"), "{stdout:?}");
        assert_eq!(history[1], "H;term41=test-token;disabled");
        assert!(history[2].starts_with("H;term41=test-token;bash;file://localhost/"));
        assert!(history[2].ends_with("/absolute"));
        assert_eq!(history[3], "H;term41=test-token;disabled");
        assert!(history[4].starts_with("H;term41=test-token;atuin;file://localhost/"));
        assert!(history[4].ends_with("/atuin"));
        assert_eq!(
            markers
                .iter()
                .filter(|marker| marker.starts_with("P;"))
                .count(),
            1,
            "{stdout:?}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("pwd:"),
            "{output:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_null_history_paths_disable_recording_without_opening_the_device() {
        let root = create_temp_dir().unwrap();
        std::os::unix::fs::symlink("/dev/null", root.join("null-alias")).unwrap();
        let script = format!(
            "{}\nset -o history\nHISTSIZE=100 HISTFILESIZE=100\nfor HISTFILE in /dev/null \
             /dev/../dev/null null-alias ordinary; do __term41_emit_history \"$PWD\"; done\nunset \
             HISTFILE",
            test_hook(),
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .current_dir(&root)
            .env_remove("BASH_ENV")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .env_remove("ATUIN_SESSION")
            .env_remove("ATUIN_HISTORY_ID")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let markers: Vec<_> = stdout
            .split("\x1b]133;")
            .skip(1)
            .filter_map(|part| part.split_once('\x07').map(|(marker, _)| marker))
            .collect();
        assert_eq!(&markers[..3], ["H;term41=test-token;disabled"; 3]);
        assert!(markers[3].ends_with("/ordinary"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn bash_native_history_is_encoded_without_evaluating_command_text() {
        let command = "printf '%s' '!! $(printf unsafe) [*] \\ !'\nsecond line\n";
        let script = format!(
            "{}\nset -o history\nhistory -c\nHISTTIMEFORMAT='%s '\nbuiltin history -s -- \"$1\"; \
             __term41_bash_history_start\nunset HISTFILE",
            test_hook(),
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script, "bash", command])
            .env_remove("BASH_ENV")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .env_remove("HISTIGNORE")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            osc133_markers(&stdout),
            [
                "C;term41=test-token;bash-history=printf%20%27%25s%27%20%27%21%21%20%24%28printf%\
                 20unsafe%29%20%5B%2A%5D%20%5C%20%21%27%0Asecond%20line%0A"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_hook_distinguishes_unframed_history_from_timestamped_history() {
        let script = format!(
            "{}\n{}",
            test_hook(),
            r#"
            set -o history
            HISTFILE=sample
            histchars='!^;'
            unset HISTTIMEFORMAT
            shopt -s cmdhist lithist
            __term41_emit_history /work
            HISTTIMEFORMAT=
            __term41_emit_history /work
            unset HISTTIMEFORMAT
            shopt -u lithist
            __term41_emit_history /work
            shopt -u cmdhist
            __term41_emit_history /work
            unset HISTFILE
            "#,
        );
        let output = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .env_remove("BASH_ENV")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .env_remove("ATUIN_SESSION")
            .env_remove("ATUIN_HISTORY_ID")
            .env("HISTSIZE", "100")
            .env("HISTFILESIZE", "100")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let expected: String = [
            "bash-unframed=3B",
            "bash=3B",
            "bash-unframed=3B",
            "bash-unframed=3B",
        ]
        .into_iter()
        .map(|format| {
            format!("\x1b]133;H;term41=test-token;{format};file://localhost/work/sample\x07")
        })
        .collect();
        assert_eq!(output.stdout, expected.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_reports_quoted_multiline_history_as_unframed_with_lithist_off() {
        let root = create_temp_dir().unwrap();
        let history = root.join("history");
        let quoted_history = history.to_string_lossy().replace('\'', r#"'\''"#);
        let output = run_interactive_bash(
            &format!(
                "unset HISTTIMEFORMAT HISTCONTROL \
                 HISTIGNORE\nHISTFILE='{quoted_history}'\nHISTSIZE=100\nHISTFILESIZE=100\nset -o \
                 history\nshopt -s cmdhist\nshopt -u lithist",
            ),
            "printf '%s\\n' 'first\necho quoted fragment\nlast'\nexit 0\n",
        );
        let raw = fs::read_to_string(history);
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let raw = raw.unwrap();
        assert!(
            raw.contains("printf '%s\\n' 'first\necho quoted fragment\nlast'\n"),
            "{raw:?}"
        );
        assert!(
            stdout.contains("\x1b]133;H;term41=test-token;bash-unframed;file://localhost"),
            "{stdout:?}"
        );
        assert!(
            !stdout.contains("\x1b]133;H;term41=test-token;bash-lines"),
            "{stdout:?}"
        );
    }
}
