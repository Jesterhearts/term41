#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

const BASH_HOOK: &str = r#"
if [ -z "${__TERM41_SHELL_INTEGRATION_INSTALLED:-}" ]; then
  __TERM41_SHELL_INTEGRATION_INSTALLED=1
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
    local __term41_output=
    local __term41_i __term41_char __term41_hex
    local LC_ALL=C
    local __term41_len=${#__term41_input}
    for ((__term41_i = 0; __term41_i < __term41_len; __term41_i++)); do
      __term41_char=${__term41_input:__term41_i:1}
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
    printf '%s' "$__term41_output"
  }

  __term41_emit_cwd() {
    local __term41_logical=${PWD:-}
    if [[ $OSTYPE == msys* && -n $__term41_logical ]]; then
      __term41_logical="/$(/usr/bin/cygpath -m -- "$__term41_logical")"
    fi
    if [ -n "$__term41_logical" ]; then
      printf '\033]7;file://localhost%s\007' "$(__term41_percent_encode_path "$__term41_logical")"
    fi
    local __term41_physical
    # Bash's builtin can re-resolve the cached logical path after a link swap.
    if __term41_physical=$(
      if [ -x /bin/pwd ]; then
        /bin/pwd -P
      else
        enable -n pwd
        command pwd -P
      fi && printf .
    ); then
      __term41_physical=${__term41_physical%$'\n.'}
      __term41_emit_history "$__term41_physical"
      if [[ $OSTYPE == msys* ]]; then
        __term41_physical="/$(/usr/bin/cygpath -m -- "$__term41_physical")"
      fi
      printf '\033]133;P;file://localhost%s\007' "$(__term41_percent_encode_path "$__term41_physical")"
    fi
  }

  __term41_emit_history() {
    if [[ ${HISTFILE:-} == /dev/null || ${HISTFILE:-} -ef /dev/null ]]; then
      printf '\033]133;H;disabled\007'
      return
    fi
    if [[ -n ${ATUIN_SESSION:-}${ATUIN_HISTORY_ID:-} ]]; then
      local __term41_atuin
      if __term41_atuin=$(type -P atuin); then
        if [[ $__term41_atuin != /* ]]; then
          __term41_atuin="$1/$__term41_atuin"
        fi
        if [[ $OSTYPE == msys* ]]; then
          __term41_atuin="/$(/usr/bin/cygpath -am -- "$__term41_atuin")" || return
        fi
        printf '\033]133;H;atuin;file://localhost%s\007' "$(__term41_percent_encode_path "$__term41_atuin")"
        return
      fi
    fi
    local __term41_history=${HISTFILE:-}
    if [[ ! -o history || -z $__term41_history || ${HISTSIZE:-} == 0 || ${HISTFILESIZE:-} == 0 ]]; then
      printf '\033]133;H;disabled\007'
      return
    fi
    if [[ $OSTYPE == msys* ]]; then
      # cygpath resolves relative paths from the actual process directory.
      __term41_history="/$(/usr/bin/cygpath -am -- "$__term41_history")" || return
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
    printf '\033]133;H;%s;file://localhost%s\007' "$__term41_history_format" "$(__term41_percent_encode_path "$__term41_history")"
  }

  __term41_prompt_command() {
    local __term41_status=${1-$?}
    local __term41_histcmd=${HISTCMD:-0}
    __term41_in_prompt=1
    if [ "${__term41_prompt_seen:-0}" = 1 ] && {
      [ "${__term41_command_running:-0}" = 1 ] || [ "$__term41_histcmd" != "${__term41_last_histcmd:-0}" ]
    }; then
      __term41_emit_osc133 "D;${__term41_status}"
    fi
    __term41_command_running=0
    __term41_prompt_seen=1
    __term41_last_histcmd=$__term41_histcmd
    __term41_emit_cwd
  }

  __term41_bash_multiline_replay() {
    [[ $- == *i* && -t 0 && -t 2 ]] || return 1
    (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 2) )) || return 1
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
    local __term41_old_prefix=${__term41_ps1_prefix-}
    local __term41_suffix='\[\033]133;B\007\]'
    if [[ -n $__term41_old_prefix ]]; then
      PS1=${PS1//"$__term41_old_prefix"/}
    fi
    __term41_prompt_serial=$(( ${__term41_prompt_serial:-0} + 1 ))
    local __term41_replay=
    if __term41_bash_multiline_replay; then
      __term41_replay=';multiline-replay=1'
    fi
    __term41_ps1_prefix='\[\033]133;A;bash='"$__term41_prompt_serial$__term41_replay"'\007\]'
    PS1="$__term41_ps1_prefix${PS1//"$__term41_suffix"/}$__term41_suffix"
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
    __term41_emit_osc133 'C;term41=;bash-history-unknown'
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
    if [ -z "$1" ]; then
      builtin trap '__term41_preexec "${FUNCNAME[0]-}" "$_"' DEBUG
      return
    fi
    # Decode Bash's quoted trap listing as arguments, without running its body.
    builtin eval "set -- ${1#trap -- }"
    # Run the user's code first so it sees the original status and PIPESTATUS.
    builtin trap "$1"$'\n''__term41_after_user_debug "$?" "$_"' DEBUG
  }

  __term41_bash_history_start() {
    local __term41_entry
    local LC_ALL=C
    if [[ -n ${HISTIGNORE:-} ]]; then
      __term41_emit_osc133 'C;term41=;bash-history-filtered'
    elif __term41_entry=$(HISTTIMEFORMAT= builtin history 1 && printf .) &&
         [[ ${__term41_entry%$'\n.'} =~ ^[[:space:]]*[0-9]+[[:space:]][[:space:]](.*)$ ]] &&
         (( ${#BASH_REMATCH[1]} <= 8192 )); then
      printf '\033]133;C;term41=;bash-history=%s\007' "$(__term41_percent_encode_path "${BASH_REMATCH[1]}")"
    else
      __term41_emit_osc133 'C;term41=;bash-history-unknown'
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
  # Query at top level so Bash does not hide a user's existing DEBUG trap.
  if [[ $- == *i* ]] || ! __term41_bash_supports_ps0; then
    __term41_install_debug "$(builtin trap -p DEBUG)"
  fi
fi
"#;

const ZSH_HOOK: &str = r#"
'builtin' 'unset' TERM41_ZSH_HOOK __TERM41_ZDOTDIR_SET __TERM41_ZDOTDIR_VALUE
if [[ -z ${__TERM41_SHELL_INTEGRATION_INSTALLED:-} ]]; then
  typeset -g __TERM41_SHELL_INTEGRATION_INSTALLED=1
  typeset -g __term41_prompt_seen=0
  typeset -g __term41_command_running=0
  typeset -g __term41_prompt_serial=0 __term41_prompt_prefix=
  typeset -g __term41_zsh_history_filtered=
  typeset -g __term41_prompt_suffix="%{"$'\e]133;B\a'"%}"
  typeset -g __term41_rprompt_prefix="%{"$'\e]133;R;start\a'"%}"
  typeset -g __term41_rprompt_suffix="%{"$'\e]133;R;end\a'"%}"

  __term41_percent_encode_path() {
    emulate -L zsh
    local __term41_input=$1
    local __term41_output=
    local __term41_i __term41_char __term41_hex
    local LC_ALL=C
    for (( __term41_i = 1; __term41_i <= ${#__term41_input}; __term41_i++ )); do
      __term41_char=${__term41_input[__term41_i]}
      case "$__term41_char" in
        [A-Za-z0-9._~/-])
          __term41_output="${__term41_output}${__term41_char}"
          ;;
        *)
          __term41_hex=$(printf '%02X' "'$__term41_char")
          __term41_output="${__term41_output}%${__term41_hex}"
          ;;
      esac
    done
    printf '%s' "$__term41_output"
  }

  __term41_emit_cwd() {
    if [[ -n ${PWD:-} ]]; then
      printf '\e]7;file://localhost%s\a' "$(__term41_percent_encode_path "$PWD")"
    fi
    local __term41_physical
    if __term41_physical=$(builtin pwd -P && printf .); then
      __term41_physical=${__term41_physical%$'\n.'}
      printf '\e]133;P;file://localhost%s\a' "$(__term41_percent_encode_path "$__term41_physical")"
      __term41_emit_history "$__term41_physical"
    fi
  }

  __term41_emit_history() {
    if [[ -n ${ATUIN_SESSION:-}${ATUIN_HISTORY_ID:-} ]]; then
      local __term41_atuin
      if __term41_atuin=$(whence -p atuin); then
        if [[ $__term41_atuin != /* ]]; then
          __term41_atuin="$1/$__term41_atuin"
        fi
        printf '\e]133;H;atuin;file://localhost%s\a' "$(__term41_percent_encode_path "$__term41_atuin")"
        return
      fi
    fi
    local __term41_history=${HISTFILE:-}
    if [[ -z $__term41_history || ${SAVEHIST:-0} == 0 ]]; then
      printf '\e]133;H;disabled\a'
      return
    fi
    if [[ $__term41_history != /* ]]; then
      __term41_history="$1/$__term41_history"
    fi
    printf '\e]133;H;zsh;file://localhost%s\a' "$(__term41_percent_encode_path "$__term41_history")"
  }

  __term41_precmd() {
    local __term41_status=$?
    if (( __term41_prompt_seen && __term41_command_running )); then
      printf '\e]133;D;%d\a' "$__term41_status"
    fi
    __term41_command_running=0
    __term41_prompt_seen=1
    if [[ -n $__term41_prompt_prefix && ${PROMPT:-} == *"$__term41_prompt_prefix"* ]]; then
      PROMPT=${PROMPT//"$__term41_prompt_prefix"/}
    fi
    __term41_prompt_serial=$((__term41_prompt_serial + 1))
    local __term41_start=$'\e]133;A;zsh='"$__term41_prompt_serial"$'\a'
    if [[ -o prompt_percent ]]; then
      __term41_prompt_prefix="%{$__term41_start%}"
      local __term41_left=${PROMPT-%m%# }
      PROMPT="$__term41_prompt_prefix${__term41_left//"$__term41_prompt_suffix"/}$__term41_prompt_suffix"
      if [[ -n ${RPROMPT:-} && $RPROMPT != *']133;R;'* ]]; then
        RPROMPT="$__term41_rprompt_prefix$RPROMPT$__term41_rprompt_suffix"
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
    __term41_emit_cwd
    __term41_zsh_history_filtered=${HISTORY_IGNORE:+1}
    printf '%s' "$__term41_start"
    return "$__term41_status"
  }

  __term41_preexec() {
    if [[ -n ${__term41_zsh_history_filtered}${HISTORY_IGNORE:+1} ]]; then
      printf '\e]133;C;term41=;zsh-history-filtered\a'
    else
      printf '\e]133;C;term41=;zsh-history\a'
    fi
    __term41_command_running=1
  }

  __term41_line_init() {
    # ZLE calls this after drawing the prompt. A later precmd hook may
    # have replaced PROMPT since our hook appended the command marker.
    if [[ ${CONTEXT:-} == start && ${PROMPT:-} != *"$__term41_prompt_suffix" ]] &&
       [[ -o prompt_percent || -z $BUFFER ]]; then
      printf '\e]133;B\a' >&2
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
            printf '\e]133;P;file://localhost%s\a' (__term41_percent_encode_path "$__term41_physical")
        end
    end

    function __term41_history_disabled
        if test -n "$fish_private_mode"
            return 0
        end
        set -q fish_history; and test -z "$fish_history"
    end

    function __term41_emit_history
        if __term41_history_disabled
            printf '\e]133;H;disabled\a'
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
                    printf '\e]133;H;atuin;file://localhost%s\a' (__term41_percent_encode_path "$__term41_atuin")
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
            printf '\e]133;H;fish;file://localhost%s\a' (__term41_percent_encode_path "$__term41_path")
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
            printf '\e]133;A;fish=%s\a' $__term41_prompt_serial
            set -e __term41_new_prompt
        end
        __term41_emit_history
        printf '%s\e]133;B\a' "$__term41_prompt"
    end
    if functions -q fish_right_prompt
        functions -c fish_right_prompt __term41_original_fish_right_prompt
        function fish_right_prompt
            set -l __term41_prompt (__term41_original_fish_right_prompt | string collect -N)
            printf '\e]133;R;start\a%s\e]133;R;end\a' "$__term41_prompt"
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
        __term41_latch_history_policy
        printf '\e]133;C;term41=;fish-history-pending\a'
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
            printf '\e]133;D;%s;term41=;%s\a' $__term41_status $__term41_history_policy
        end
        __term41_emit_cwd
        set -g __term41_new_prompt 1
        set -g __term41_command_running 0
        return $__term41_status
    end

    __term41_emit_cwd
end
"#;

const POWERSHELL_HOOK: &str = r#"
if (-not (Get-Variable -Name __TERM41_SHELL_INTEGRATION_INSTALLED -Scope Global -ValueOnly -ErrorAction Ignore)) {
    $global:__TERM41_SHELL_INTEGRATION_INSTALLED = $true
    $global:__term41PromptSeen = $false
    $global:__term41PromptSerial = 0L
    $global:__term41ReadingLine = $false
    $global:__term41CommandRunning = $false
    $global:__term41PreviousNativeExit = $null
    $global:__term41PreviousError = $null
    $global:__term41OriginalPrompt = (Get-Command prompt -CommandType Function).ScriptBlock
    $global:__term41OriginalPSConsoleHostReadLine = $null
    $term41ReadLineCommand = Get-Command PSConsoleHostReadLine -CommandType Function -ErrorAction Ignore
    if ($null -ne $term41ReadLineCommand) {
        $global:__term41OriginalPSConsoleHostReadLine = $term41ReadLineCommand.ScriptBlock
    }

    function global:__term41PercentEncodePath {
        param([string] $Path)

        $term41Builder = [System.Text.StringBuilder]::new()
        foreach ($term41Byte in [System.Text.Encoding]::UTF8.GetBytes($Path)) {
            $term41Allowed =
                ($term41Byte -ge 0x30 -and $term41Byte -le 0x39) -or
                ($term41Byte -ge 0x41 -and $term41Byte -le 0x5A) -or
                ($term41Byte -ge 0x61 -and $term41Byte -le 0x7A) -or
                $term41Byte -eq 0x2D -or
                $term41Byte -eq 0x2E -or
                $term41Byte -eq 0x2F -or
                $term41Byte -eq 0x5F -or
                $term41Byte -eq 0x7E

            if ($term41Allowed) {
                [void] $term41Builder.Append([char] $term41Byte)
            } else {
                [void] $term41Builder.Append('%')
                [void] $term41Builder.Append($term41Byte.ToString('X2', [Globalization.CultureInfo]::InvariantCulture))
            }
        }

        $term41Builder.ToString()
    }

    function global:__term41PathUri([string] $term41File) {
        $term41Path = $term41File
        if ([IO.Path]::DirectorySeparatorChar -eq '\') {
            $term41Path = $term41Path.Replace('\', '/')
            if ($term41Path -match '^[A-Za-z]:/') {
                $term41Path = "/$term41Path"
            }
        }
        "file://localhost$(__term41PercentEncodePath $term41Path)"
    }

    function global:__term41PhysicalDirectory([System.IO.DirectoryInfo] $term41Dir, [int] $term41Links) {
        if ($term41Links -gt 40 -or -not $term41Dir.Exists) { return }
        if ($null -eq $term41Dir.Parent) { return $term41Dir.FullName }
        $term41Parent = __term41PhysicalDirectory $term41Dir.Parent $term41Links
        if (-not $term41Parent) { return }
        $term41Dir = [System.IO.DirectoryInfo]::new([System.IO.Path]::Combine($term41Parent, $term41Dir.Name))
        if ($term41Dir.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            $term41Target = if ($term41Dir.PSObject.Methods['ResolveLinkTarget']) {
                $term41Dir.ResolveLinkTarget($false)
            } else {
                # Windows PowerShell exposes link targets through the provider.
                $term41Link = Get-Item -LiteralPath $term41Dir.FullName -Force -ErrorAction Stop
                $term41TargetName = @($term41Link.Target)[0]
                if ($term41TargetName) {
                    [System.IO.DirectoryInfo]::new([System.IO.Path]::Combine($term41Parent, $term41TargetName))
                }
            }
            if ($null -eq $term41Target) { return }
            return __term41PhysicalDirectory $term41Target ($term41Links + 1)
        }
        $term41Dir.FullName
    }

    function global:__term41EmitCwd {
        $term41Location = Get-Location
        if ($term41Location.Provider.Name -ne 'FileSystem') {
            [Console]::Write("$([char]27)]7;`a")
            return
        }
        $term41Logical = $term41Location.ProviderPath
        [Console]::Write("$([char]27)]7;$(__term41PathUri $term41Logical)`a")
        try {
            $term41Physical = __term41PhysicalDirectory ([System.IO.DirectoryInfo]::new($term41Logical)) 0
            if ($term41Physical) {
                [Console]::Write("$([char]27)]133;P;$(__term41PathUri $term41Physical)`a")
            }
        } catch {}
    }

    function global:__term41EmitHistoryPath {
        if (Get-Module -Name PSReadLine) {
            $term41HistoryOptions = Get-PSReadLineOption
            $term41HistoryPath = $term41HistoryOptions.HistorySavePath
            if ($term41HistoryOptions.HistorySaveStyle -eq 'SaveNothing') {
                [Console]::Write("$([char]27)]133;H;disabled`a")
                return
            }
            if ($term41HistoryPath) {
                [Console]::Write("$([char]27)]133;H;$(__term41PathUri $term41HistoryPath)`a")
            }
        }
    }

    function global:__term41EmitCommandStart {
        if (-not $global:__term41CommandRunning) {
            $global:__term41PreviousNativeExit = $ExecutionContext.SessionState.PSVariable.GetValue('global:LASTEXITCODE')
            $global:__term41PreviousError = if ($Error.Count -gt 0) { $Error[0] }
            [Console]::Write("$([char]27)]133;C;term41=;powershell-history-unknown`a")
            $global:__term41CommandRunning = $true
        }
    }

    function global:PSConsoleHostReadLine {
        $term41Line = if ($global:__term41ReadingLine = ($null -ne $global:__term41OriginalPSConsoleHostReadLine)) {
            try {
                & $global:__term41OriginalPSConsoleHostReadLine
            } finally {
                $global:__term41ReadingLine = $false
            }
        } else {
            [Console]::ReadLine()
        }

        if (-not [string]::IsNullOrWhiteSpace($term41Line)) {
            __term41EmitCommandStart
        }

        $term41Line
    }

    function global:prompt {
        # Evaluating the condition leaves $? intact for the original prompt.
        # Assigning a variable first would reset it.
        if ($?) {
            $term41PromptText = (& $global:__term41OriginalPrompt) -join ""
            $term41Exit = 0
        } else {
            $term41NativeExit, $term41Errors, $term41PromptText = $ExecutionContext.SessionState.PSVariable.GetValue('global:LASTEXITCODE'), $Error.GetRange(0, [Math]::Min(1, $Error.Count)), ((& $global:__term41OriginalPrompt) -join "")
            $term41Error = if ($term41Errors.Count -gt 0) { $term41Errors[0] }
            $term41NewError = $null -ne $term41Error -and -not [object]::ReferenceEquals($term41Error, $global:__term41PreviousError)
            $term41NativeError = $term41NewError -and $term41Error.Exception.GetType().Name -eq 'NativeCommandExitException'
            $term41NewNativeExit = -not [object]::ReferenceEquals($term41NativeExit, $global:__term41PreviousNativeExit)
            $term41Exit = if ($term41NewNativeExit -and $term41NativeExit -is [int] -and $term41NativeExit -ne 0 -and (-not $term41NewError -or $term41NativeError)) {
                $term41NativeExit
            } else {
                1
            }
        }

        if (-not $global:__term41ReadingLine -or -not $global:__term41PromptSeen) {
            if ($global:__term41PromptSeen -and $global:__term41CommandRunning) {
                [Console]::Write("$([char]27)]133;D;$term41Exit`a")
            }
            $global:__term41PromptSeen = $true
            $global:__term41CommandRunning = $false
            $global:__term41PromptSerial++
        }
        __term41EmitCwd
        __term41EmitHistoryPath
        [Console]::Write("$([char]27)]133;A;powershell=$global:__term41PromptSerial`a")
        "$term41PromptText$([char]27)]133;B`a"
    }

}
"#;

const NUSHELL_HOOK: &str =
    "$env.config.shell_integration.osc133 = true; $env.config.shell_integration.osc7 = true";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Nushell,
}

impl Shell {
    pub fn escape_character(self) -> char {
        match self {
            Self::PowerShell => '`',
            Self::Bash | Self::Zsh | Self::Fish | Self::Nushell => '\\',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellDetection {
    Supported { shell: Shell, path: OsString },
    Unsupported { name: String, path: OsString },
    Unknown,
}

impl ShellDetection {
    pub fn escape_character(&self) -> char {
        match self {
            Self::Supported { shell, .. } => shell.escape_character(),
            Self::Unsupported { .. } | Self::Unknown => '\\',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookedCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

#[derive(Debug)]
pub struct InstalledHooks {
    command: HookedCommand,
    temp_dir: Option<PathBuf>,
    temp_lock: Option<fs::File>,
    prompt_token: Option<String>,
}

impl InstalledHooks {
    pub fn command(&self) -> &HookedCommand {
        &self.command
    }

    pub fn prompt_token(&self) -> Option<&str> {
        self.prompt_token.as_deref()
    }
}

impl Drop for InstalledHooks {
    fn drop(&mut self) {
        drop(self.temp_lock.take());
        if let Some(temp_dir) = &self.temp_dir {
            let _ = fs::remove_dir_all(temp_dir);
        }
    }
}

#[derive(Debug)]
pub enum HookInstallError {
    Io(io::Error),
}

impl fmt::Display for HookInstallError {
    fn fmt(
        &self,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "failed to install shell hooks: {error}"),
        }
    }
}

impl std::error::Error for HookInstallError {}

impl From<io::Error> for HookInstallError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn detect_current_shell() -> ShellDetection {
    detect_shell_path(current_shell_path().as_deref())
}

pub fn detect_shell_path(shell: Option<&OsStr>) -> ShellDetection {
    let Some(path) = shell else {
        return ShellDetection::Unknown;
    };
    let name = shell_name(path);
    let shell = match name.as_deref() {
        Some("bash") => Some(Shell::Bash),
        #[cfg(windows)]
        Some("bash.exe") => Some(Shell::Bash),
        Some("zsh") => Some(Shell::Zsh),
        Some("fish") => Some(Shell::Fish),
        Some("pwsh" | "pwsh.exe" | "powershell" | "powershell.exe") => Some(Shell::PowerShell),
        Some("nu" | "nu.exe") => Some(Shell::Nushell),
        _ => None,
    };
    match (shell, name) {
        (Some(shell), _) => ShellDetection::Supported {
            shell,
            path: path.to_owned(),
        },
        (None, Some(name)) => ShellDetection::Unsupported {
            name,
            path: path.to_owned(),
        },
        (None, None) => ShellDetection::Unknown,
    }
}

pub fn install_shell_hooks(
    detection: ShellDetection
) -> Result<Option<InstalledHooks>, HookInstallError> {
    install_shell_hooks_with_environment(
        detection,
        HookEnvironment {
            zdotdir: std::env::var_os("ZDOTDIR").as_deref(),
            bash_env: std::env::var_os("ENV").as_deref(),
            posixly_correct: std::env::var_os("POSIXLY_CORRECT").as_deref(),
            shellopts: std::env::var_os("SHELLOPTS").as_deref(),
            bashopts: std::env::var_os("BASHOPTS").as_deref(),
        },
    )
}

#[derive(Default)]
pub struct HookEnvironment<'a> {
    pub zdotdir: Option<&'a OsStr>,
    pub bash_env: Option<&'a OsStr>,
    pub posixly_correct: Option<&'a OsStr>,
    pub shellopts: Option<&'a OsStr>,
    pub bashopts: Option<&'a OsStr>,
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

pub fn install_shell_hooks_with_environment(
    detection: ShellDetection,
    environment: HookEnvironment<'_>,
) -> Result<Option<InstalledHooks>, HookInstallError> {
    let (shell, path) = match detection {
        ShellDetection::Supported { shell, path } => (shell, path),
        ShellDetection::Unsupported { name, .. } => {
            log::warn!("shell hooks unavailable: no hooks for shell {name:?}");
            return Ok(None);
        }
        ShellDetection::Unknown => {
            log::warn!("shell hooks unavailable: could not identify current shell");
            return Ok(None);
        }
    };
    if shell == Shell::Bash
        && (environment.posixly_correct.is_some()
            || bash_option_requested(environment.shellopts, b"posix"))
    {
        // An explicitly POSIX shell already uses ENV as its startup file.
        // Let Bash run that startup natively.
        return Ok(None);
    }

    let installer = match shell {
        Shell::Bash => install_bash_hooks,
        Shell::Zsh => install_zsh_hooks,
        Shell::Fish => install_fish_hooks,
        Shell::PowerShell => install_powershell_hooks,
        Shell::Nushell => {
            return Ok(Some(InstalledHooks {
                command: HookedCommand {
                    program: path,
                    args: vec![
                        // The default Unix PTY launch uses a login shell.
                        #[cfg(unix)]
                        OsString::from("--login"),
                        OsString::from("--execute"),
                        OsString::from(NUSHELL_HOOK),
                    ],
                    env: Vec::new(),
                },
                temp_dir: None,
                temp_lock: None,
                prompt_token: None,
            }));
        }
    };
    let temp_dir = create_temp_dir()?;
    let mut hooks = InstalledHooks {
        command: HookedCommand {
            program: path,
            args: Vec::new(),
            env: Vec::new(),
        },
        temp_dir: Some(temp_dir),
        temp_lock: None,
        prompt_token: None,
    };
    let temp_dir = hooks.temp_dir.as_deref().unwrap();
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(temp_dir.join(".owner.lock"))?;
    lock.lock()?;
    hooks.temp_lock = Some(lock);
    static PRUNE: std::sync::Once = std::sync::Once::new();
    PRUNE.call_once(|| prune_hook_directories(temp_dir, SystemTime::now()));
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|error| io::Error::other(error.to_string()))?;
    use std::fmt::Write;
    let mut token = String::with_capacity(secret.len() * 2);
    for byte in secret {
        write!(&mut token, "{byte:02x}").expect("writing to a String");
    }
    hooks.command = installer(
        hooks.temp_dir.as_deref().unwrap(),
        hooks.command.program.clone(),
        &token,
    )?;
    if shell == Shell::Zsh {
        let (present, value) = environment
            .zdotdir
            .map_or(("0", OsStr::new("")), |value| ("1", value));
        hooks.command.env.extend([
            ("__TERM41_ZDOTDIR_SET".into(), present.into()),
            ("__TERM41_ZDOTDIR_VALUE".into(), value.to_owned()),
        ]);
    }
    if cfg!(unix) && shell == Shell::Bash {
        let (present, value) = environment
            .bash_env
            .map_or(("0", OsStr::new("")), |value| ("1", value));
        let inherit_errexit = if bash_option_requested(environment.bashopts, b"inherit_errexit") {
            "1"
        } else {
            "0"
        };
        hooks.command.env.extend([
            ("__TERM41_BASH_ENV_SET".into(), present.into()),
            ("__TERM41_BASH_ENV_VALUE".into(), value.to_owned()),
            (
                "__TERM41_BASH_INHERIT_ERREXIT".into(),
                inherit_errexit.into(),
            ),
        ]);
    }
    hooks.prompt_token = Some(token);
    Ok(Some(hooks))
}

fn current_shell_path() -> Option<OsString> {
    std::env::var_os("SHELL").or_else(|| std::env::var_os("ComSpec"))
}

fn shell_name(path: &OsStr) -> Option<String> {
    Path::new(path)
        .file_name()
        .and_then(OsStr::to_str)
        .map(|name| name.to_ascii_lowercase())
}

fn create_temp_dir() -> io::Result<PathBuf> {
    let root = std::env::temp_dir();
    #[cfg(unix)]
    let root = if root.to_str().is_none() {
        // Some hook bootstraps are parsed from Unicode shell source.
        PathBuf::from("/tmp")
    } else {
        root
    };
    if root.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "shell hook temporary directory is not valid Unicode",
        ));
    }
    let pid = std::process::id();
    for _ in 0..100 {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!("term41-hooks-{pid}-{id}"));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique hook temp directory",
    ))
}

fn prune_hook_directories(
    current: &Path,
    now: SystemTime,
) {
    let Some(parent) = current.parent() else {
        return;
    };
    let Ok(entries) = parent.read_dir() else {
        return;
    };
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    let Ok(owner) = current.metadata().map(|metadata| metadata.uid()) else {
        return;
    };
    let mut lockless = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, id)) = name
            .to_str()
            .and_then(|name| name.strip_prefix("term41-hooks-"))
            .and_then(|suffix| suffix.split_once('-'))
        else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if pid == 0 || id.parse::<u64>().is_err() {
            continue;
        }
        let Ok(metadata) = entry.path().symlink_metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        #[cfg(unix)]
        if metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
            continue;
        }
        let path = entry.path();
        let lock_path = path.join(".owner.lock");
        match lock_path.symlink_metadata() {
            // Give another process time to take its lock after creating the
            // file.
            Ok(metadata) if metadata.is_file() && old_enough_to_prune(&metadata, now) => {
                if let Ok(lock) = fs::File::options().read(true).write(true).open(lock_path)
                    && lock.try_lock().is_ok()
                {
                    let _ = fs::remove_dir_all(path);
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && old_enough_to_prune(&metadata, now) =>
            {
                // Older versions did not create locks. Preserve their files
                // for as long as the process named in the directory is alive.
                lockless.push((sysinfo::Pid::from_u32(pid), path));
            }
            _ => {}
        }
    }
    prune_lockless_hook_directories(lockless);
}

fn prune_lockless_hook_directories(directories: Vec<(sysinfo::Pid, PathBuf)>) {
    if directories.is_empty() {
        return;
    }
    let Ok(mut processes) = sysinfo::System::new() else {
        return;
    };
    let current_pid = sysinfo::Pid::from_u32(std::process::id());
    let pids: Vec<_> = directories
        .iter()
        .map(|(pid, _)| *pid)
        .chain(std::iter::once(current_pid))
        .collect();
    processes.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&pids),
        true,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    // If even this process is missing, the process list cannot establish
    // that the owners of the directories have exited.
    if processes.process(current_pid).is_none() {
        return;
    }
    for (pid, path) in directories {
        if processes.process(pid).is_none() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn old_enough_to_prune(
    metadata: &fs::Metadata,
    now: SystemTime,
) -> bool {
    metadata.modified().is_ok_and(|modified| {
        now.duration_since(modified)
            .is_ok_and(|age| age >= Duration::from_secs(60))
    })
}

fn install_bash_hooks(
    temp_dir: &Path,
    shell_path: OsString,
    prompt_token: &str,
) -> io::Result<HookedCommand> {
    let hook_path = write_hook(temp_dir, "term41.bash", BASH_HOOK, prompt_token)?;
    let rc_path = temp_dir.join("bashrc");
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
    fs::write(
        &rc_path,
        format!(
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
. {}
"#,
            shell_quote(&hook_path)
        ),
    )?;
    if cfg!(unix) {
        return Ok(HookedCommand {
            program: shell_path,
            args: ["--login", "--noprofile", "--posix", "-i"]
                .map(OsString::from)
                .into(),
            env: vec![
                // Let Bash expand the variable once, keeping the path literal.
                ("ENV".into(), "${__TERM41_BASH_INIT}".into()),
                ("__TERM41_BASH_INIT".into(), rc_path.into()),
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

fn install_zsh_hooks(
    temp_dir: &Path,
    shell_path: OsString,
    prompt_token: &str,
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
    Ok(HookedCommand {
        program: shell_path,
        args: vec![OsString::from("-l")],
        env: vec![
            (OsString::from("ZDOTDIR"), temp_dir.into()),
            (OsString::from("TERM41_ZSH_HOOK"), hook_path.into()),
        ],
    })
}

fn install_fish_hooks(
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

fn install_powershell_hooks(
    temp_dir: &Path,
    shell_path: OsString,
    prompt_token: &str,
) -> io::Result<HookedCommand> {
    let hook_path = write_hook(temp_dir, "term41.ps1", POWERSHELL_HOOK, prompt_token)?;
    Ok(HookedCommand {
        program: shell_path,
        args: vec![
            OsString::from("-NoLogo"),
            OsString::from("-NoExit"),
            OsString::from("-Command"),
            OsString::from(concat!(
                "try { . $env:TERM41_POWERSHELL_HOOK } ",
                "catch [System.Management.Automation.PSSecurityException] { ",
                "Write-Warning 'term41: PowerShell blocked the startup hook. ",
                "This session continues without term41 hooks or its command editor.' ",
                "-WarningAction Continue; throw ",
                "} finally { Remove-Item Env:TERM41_POWERSHELL_HOOK }",
            )),
        ],
        env: vec![(OsString::from("TERM41_POWERSHELL_HOOK"), hook_path.into())],
    })
}

fn write_hook(
    temp_dir: &Path,
    name: &str,
    contents: &str,
    prompt_token: &str,
) -> io::Result<PathBuf> {
    let path = temp_dir.join(name);
    let contents = contents
        .trim_start()
        .replace("133;R;start", &format!("133;R;start;term41={prompt_token}"))
        .replace("133;R;end", &format!("133;R;end;term41={prompt_token}"))
        .replace("133;P;", &format!("133;P;term41={prompt_token};"))
        .replace("133;H;", &format!("133;H;term41={prompt_token};"))
        .replace("133;A;bash=", &format!("133;A;term41={prompt_token};bash="))
        .replace("133;A;zsh=", &format!("133;A;term41={prompt_token};zsh="))
        .replace("133;A;fish=", &format!("133;A;term41={prompt_token};fish="))
        .replace(
            "133;D;%s;term41=;",
            &format!("133;D;%s;term41={prompt_token};"),
        )
        .replace(
            "133;A;powershell=",
            &format!("133;A;term41={prompt_token};powershell="),
        )
        .replace("133;B", &format!("133;B;term41={prompt_token}"))
        .replace("C;term41=", &format!("C;term41={prompt_token}"));
    fs::write(&path, contents)?;
    Ok(path)
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r#"'\''"#))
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
    use super::*;

    #[test]
    fn removes_unlocked_stale_hook_directories_and_preserves_active_ones() {
        let root = create_temp_dir().unwrap();
        let active = root.join("term41-hooks-1-0");
        let stale = root.join("term41-hooks-2-0");
        let current = root.join("current");
        fs::create_dir(&current).unwrap();
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        let write_old_lock = |path: &Path| {
            builder.create(path).unwrap();
            let file = fs::File::create_new(path.join(".owner.lock")).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
                .unwrap();
            file
        };
        let active_lock = write_old_lock(&active);
        active_lock.lock().unwrap();
        drop(write_old_lock(&stale));

        let legacy_active = root.join(format!("term41-hooks-{}-1", std::process::id()));
        let legacy_stale = root.join("term41-hooks-2147483647-0");
        for path in [&legacy_active, &legacy_stale] {
            builder.create(path).unwrap();
        }

        let now = SystemTime::now();
        prune_hook_directories(&current, now);
        assert!(legacy_stale.exists());
        prune_hook_directories(&current, now + Duration::from_secs(60));
        let remaining = [active, stale, legacy_active, legacy_stale].map(|path| path.exists());
        drop(active_lock);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(remaining, [true, false, true, false]);
    }

    #[test]
    fn detects_supported_shells_from_paths() {
        assert_eq!(
            detect_shell_path(Some(OsStr::new("/bin/bash"))),
            ShellDetection::Supported {
                shell: Shell::Bash,
                path: OsString::from("/bin/bash")
            }
        );
        assert_eq!(
            detect_shell_path(Some(OsStr::new("pwsh.exe"))),
            ShellDetection::Supported {
                shell: Shell::PowerShell,
                path: OsString::from("pwsh.exe")
            }
        );
        for path in ["/usr/bin/nu", "nu.exe"] {
            assert_eq!(
                detect_shell_path(Some(OsStr::new(path))),
                ShellDetection::Supported {
                    shell: Shell::Nushell,
                    path: OsString::from(path),
                }
            );
        }
    }

    #[test]
    fn shell_detection_exposes_shell_escape_character() {
        assert_eq!(Shell::Bash.escape_character(), '\\');
        assert_eq!(Shell::Zsh.escape_character(), '\\');
        assert_eq!(Shell::Fish.escape_character(), '\\');
        assert_eq!(Shell::PowerShell.escape_character(), '`');
        assert_eq!(
            detect_shell_path(Some(OsStr::new("pwsh.exe"))).escape_character(),
            '`'
        );
        assert_eq!(ShellDetection::Unknown.escape_character(), '\\');
    }

    #[test]
    fn reports_named_unsupported_shell() {
        assert_eq!(
            detect_shell_path(Some(OsStr::new("/bin/dash"))),
            ShellDetection::Unsupported {
                name: "dash".to_owned(),
                path: OsString::from("/bin/dash")
            }
        );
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
        assert!(rc.contains("term41.bash"));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires bash on PATH; run the shell integration tests explicitly"]
    fn hooked_bash_loads_login_profile_in_native_bash_mode() {
        let installed = install_shell_hooks_with_environment(
            detect_shell_path(Some(OsStr::new("bash"))),
            HookEnvironment {
                bash_env: Some(OsStr::new("original $ENV")),
                ..HookEnvironment::default()
            },
        )
        .unwrap()
        .unwrap();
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

        let command = installed.command();
        let output = std::process::Command::new(&command.program)
            .args(&command.args)
            .args([
                "-c",
                r#"printf '%s\n' "$TERM41_PROFILE_RAN" "$ENV"; type -t __term41_prompt_command"#,
            ])
            .env("HOME", home)
            .env_remove("POSIXLY_CORRECT")
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            .env_remove("TERM41_PROFILE_RAN")
            .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
            .envs(command.env.iter().map(|(key, value)| (key, value)))
            .env("__TERM41_BASH_INIT", literal_init_path)
            .output()
            .expect("run bash login hook test");
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stdout.ends_with(b"1\noriginal $ENV\nfunction\n"));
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
            let installed = install_shell_hooks_with_environment(
                detect_shell_path(Some(OsStr::new("bash"))),
                HookEnvironment {
                    shellopts: Some(OsStr::new("pipefail")),
                    bashopts: Some(OsStr::new(bashopts)),
                    ..HookEnvironment::default()
                },
            )
            .unwrap()
            .unwrap();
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
            let command = installed.command();
            let output = std::process::Command::new(&command.program)
                .args(&command.args)
                .args([
                    "-c",
                    r#"printf '%s\n' "$TERM41_TEST_BEFORE_RC" "$(term41_test_errexit)"
type -t __term41_prompt_command"#,
                ])
                .env("HOME", home)
                .env_remove("POSIXLY_CORRECT")
                .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
                .env("SHELLOPTS", "pipefail")
                .env("BASHOPTS", bashopts)
                .envs(command.env.iter().map(|(key, value)| (key, value)))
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
    #[ignore = "requires zsh on PATH or TERM41_TEST_ZSH; run the shell integration tests explicitly"]
    fn hooked_zsh_integrates_first_prompt_after_native_login_files() {
        let program = std::env::var_os("TERM41_TEST_ZSH").unwrap_or_else(|| "zsh".into());
        let detection = ShellDetection::Supported {
            shell: Shell::Zsh,
            path: program,
        };
        let installed = install_shell_hooks_with_environment(detection, HookEnvironment::default())
            .unwrap()
            .unwrap();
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
            let installed = install_shell_hooks_with_environment(
                ShellDetection::Supported {
                    shell: Shell::Zsh,
                    path: installed.command().program.clone(),
                },
                HookEnvironment {
                    zdotdir,
                    ..HookEnvironment::default()
                },
            )
            .unwrap()
            .unwrap();
            let command = installed.command();
            let output = std::process::Command::new(&command.program)
                .args(&command.args)
                .arg("-i")
                .stdin(fs::File::open(&input).unwrap())
                .current_dir(&config)
                .env("TERM", "dumb")
                .env("HOME", &home)
                .env("TERM41_TEST_CONFIG", &config)
                .env("TERM41_TEST_ORIGINAL", &original)
                .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
                .envs(command.env.iter().map(|(key, value)| (key, value)))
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
                .split_once(&format!("\x1b]133;C;term41={token};zsh-history\x07"))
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
            assert!(
                commands
                    .contains("direct-precmd:1\nfirst-precmd:1\nsecond-precmd:1\n\x1b]133;D;1\x07")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Zsh on PATH; run the shell integration tests explicitly"]
    fn zsh_reports_history_ignore_without_exposing_the_pattern() {
        let script = format!(
            r#"
            unset __TERM41_SHELL_INTEGRATION_INSTALLED HISTORY_IGNORE
            {ZSH_HOOK}
            __term41_precmd
            __term41_preexec
            HISTORY_IGNORE='synthetic-(sample|example)*'
            __term41_precmd
            __term41_preexec
            unset HISTORY_IGNORE
            __term41_preexec
            __term41_precmd
            HISTORY_IGNORE='synthetic-(sample|example)*'
            __term41_preexec
            HISTORY_IGNORE=''
            __term41_precmd
            __term41_preexec
            "#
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
                "C;term41=;zsh-history",
                "C;term41=;zsh-history-filtered",
                "C;term41=;zsh-history-filtered",
                "C;term41=;zsh-history-filtered",
                "C;term41=;zsh-history",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires zsh with zsh/zpty and xterm terminfo"]
    fn zsh_no_prompt_percent_preserves_native_pty_output() {
        let program = std::env::var_os("TERM41_TEST_ZSH").unwrap_or_else(|| "zsh".into());
        let installed = install_shell_hooks_with_environment(
            ShellDetection::Supported {
                shell: Shell::Zsh,
                path: program.clone(),
            },
            HookEnvironment::default(),
        )
        .unwrap()
        .unwrap();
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
            let mut command = std::process::Command::new(&program);
            command
                .args(["-fc", driver, "zsh"])
                .arg(&program)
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
        let c = format!("\x1b]133;C;term41={token};zsh-history\x07");
        assert_eq!(hooked.matches(&c).count(), 4, "{hooked:?}");
        assert!(
            hooked.contains(&format!("{c}\x1b]133;D;1\x07")),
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
                {BASH_HOOK}
                eval "$PROMPT_COMMAND" || exit 1
                printf '%s' "$PS1"
                "#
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
            {BASH_HOOK}
            false | true
            eval "$PROMPT_COMMAND"
            set -o pipefail
            false | true
            eval "$PROMPT_COMMAND"
            "#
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
            "{{\n{startup}\n{BASH_HOOK}\n}}\n{input}"
        )
        .unwrap();
        bash.wait_with_output().unwrap()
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
                            .matches("\x1b]133;C;term41=;bash-history-unknown\x07")
                            .count(),
                        3
                    );
                }
                assert_eq!(stdout.matches("\x1b]133;D;0\x07").count(), 2);
            }
        }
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
            assert!(stdout.contains("\x1b]133;D;0\x07"), "{label}: {stdout:?}");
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
                ["D;0", "D;1", "D;34", "D;0"],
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
            {BASH_HOOK}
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
            "#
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
            ["A;bash=1", "B", "C;term41=;bash-history-unknown", "D;0"]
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
                "C;term41=;bash-history=HISTIGNORE%3D%27echo%20sample%2A%27",
                "C;term41=;bash-history-filtered",
                "C;term41=;bash-history-filtered",
                "C;term41=;bash-history=echo%20ordinary",
                "C;term41=;bash-history=exit%200",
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
            {BASH_HOOK}
            {{ history -s -- "$1"; printf '%s' "${{PS0@P}}"; }}
            {{ history -s -- "$2"; printf '%s' "${{PS0@P}}"; }}
            "#
        );
        let payload = "é%".repeat(2729);
        let at_limit = format!(": '{payload}x'");
        let over_limit = format!(": '{payload}xx'");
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
            "C;term41=;bash-history=%3A%20%27{}x%27",
            "%C3%A9%25".repeat(2729)
        );
        assert_eq!(
            osc133_markers(&stdout),
            [encoded.as_str(), "C;term41=;bash-history-unknown"]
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
                BASH_HOOK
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
        assert!(markers.contains(&"C;term41=;bash-history-unknown"));
        let completed: Vec<_> = markers
            .into_iter()
            .filter(|marker| marker.starts_with("D;"))
            .collect();
        assert_eq!(completed, ["D;0", "D;1"]);
    }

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
            "#,
            fish_quote(&hook),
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
        let reports: Vec<_> = stdout
            .split('\x1b')
            .filter_map(|part| part.strip_prefix("]133;H;term41=test-token;"))
            .filter_map(|part| part.split_once('\x07').map(|(report, _)| report))
            .collect();
        assert_eq!(reports.len(), 5);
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
            {FISH_HOOK}
            false | true
            fish_prompt
            false | true
            fish_right_prompt
            test "$term41_test_left:$term41_test_right" = ran:ran
            "#
        );
        let output = std::process::Command::new("fish")
            .args(["--no-config", "-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("left 0:1,0\x1b]133;B\x07"));
        assert!(stdout.contains("\x1b]133;R;start\x07right 0:1,0\x1b]133;R;end\x07"));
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
            "unset __TERM41_SHELL_INTEGRATION_INSTALLED\n{BASH_HOOK}\ncd -- \"$1/current\" && ln \
             -sfn b \"$1/current\" && __term41_emit_cwd"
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
            "\x1b]133;P;file://localhost{}\x07",
            physical.canonicalize().unwrap().display()
        )));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn bash_null_history_paths_disable_recording_without_opening_the_device() {
        let root = create_temp_dir().unwrap();
        std::os::unix::fs::symlink("/dev/null", root.join("null-alias")).unwrap();
        let script = format!(
            "{BASH_HOOK}\nset -o history\nHISTSIZE=100 HISTFILESIZE=100\nfor HISTFILE in \
             /dev/null /dev/../dev/null null-alias ordinary; do __term41_emit_history \"$PWD\"; \
             done\nunset HISTFILE"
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
        assert_eq!(&markers[..3], ["H;disabled", "H;disabled", "H;disabled"]);
        assert!(markers[3].ends_with("/ordinary"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn bash_native_history_is_encoded_without_evaluating_command_text() {
        let command = "printf '%s' '!! $(printf unsafe) [*] \\ !'\nsecond line\n";
        let script = format!(
            "{BASH_HOOK}\nset -o history\nhistory -c\nHISTTIMEFORMAT='%s '\nbuiltin history -s -- \
             \"$1\"; __term41_bash_history_start\nunset HISTFILE"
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
                "C;term41=;bash-history=printf%20%27%25s%27%20%27%21%21%20%24%28printf%20unsafe%\
                 29%20%5B%2A%5D%20%5C%20%21%27%0Asecond%20line%0A"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_hook_distinguishes_unframed_history_from_timestamped_history() {
        let script = format!(
            "{BASH_HOOK}\n{}",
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
        .map(|format| format!("\x1b]133;H;{format};file://localhost/work/sample\x07"))
        .collect();
        assert_eq!(output.stdout, expected.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash on PATH; run the shell integration tests explicitly"]
    fn bash_reports_quoted_multiline_history_as_unframed_with_lithist_off() {
        let root = create_temp_dir().unwrap();
        let history = root.join("history");
        let output = run_interactive_bash(
            &format!(
                "unset HISTTIMEFORMAT HISTCONTROL \
                 HISTIGNORE\nHISTFILE={}\nHISTSIZE=100\nHISTFILESIZE=100\nset -o history\nshopt \
                 -s cmdhist\nshopt -u lithist",
                shell_quote(&history),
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
            stdout.contains("\x1b]133;H;bash-unframed;file://localhost"),
            "{stdout:?}"
        );
        assert!(!stdout.contains("\x1b]133;H;bash-lines"), "{stdout:?}");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Bash and Zsh on PATH; run the shell integration tests explicitly"]
    fn bash_and_zsh_hooks_report_history_paths_and_disabled_state() {
        for (program, hook, enable, history_format) in [
            (
                "bash",
                BASH_HOOK,
                "set -o history; shopt -s cmdhist; shopt -u lithist; unset HISTTIMEFORMAT \
                 histchars",
                "bash-unframed",
            ),
            (
                "bash",
                BASH_HOOK,
                "set -o history; HISTTIMEFORMAT='%s '; histchars='!^#'",
                "bash",
            ),
            (
                "bash",
                BASH_HOOK,
                "set -o history; HISTTIMEFORMAT='%s '; histchars='!^;'",
                "bash=3B",
            ),
            (
                "bash",
                BASH_HOOK,
                "set -o history; shopt -s cmdhist; shopt -u lithist; unset HISTTIMEFORMAT; \
                 histchars='!^é'",
                "bash-unframed=C3",
            ),
            ("zsh", ZSH_HOOK, "SAVEHIST=10", "zsh"),
        ] {
            let script = format!(
                "{hook}\n{enable}\nHISTFILE='h\u{f6}ry selected'; __term41_emit_history \
                 /work\nunset HISTFILE; __term41_emit_history /work"
            );
            let output = std::process::Command::new(program)
                .args(["-c", &script])
                .env_remove("__TERM41_SHELL_INTEGRATION_INSTALLED")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains(&format!(
                "\x1b]133;H;{history_format};file://localhost/work/h%C3%B6ry%20selected\x07"
            )));
            assert!(stdout.contains("\x1b]133;H;disabled\x07"));
        }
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

    #[test]
    #[ignore = "requires pwsh on PATH"]
    fn powershell_hook_loads_from_a_path_with_a_typographic_apostrophe() {
        let root = create_temp_dir().unwrap();
        let parent = root.join("O\u{2019}Neil");
        fs::create_dir(&parent).unwrap();
        let hook = install_powershell_hooks(&parent, OsString::from("pwsh"), "test").unwrap();
        let output = std::process::Command::new(hook.program)
            .args(["-NoProfile", "-NonInteractive"])
            .args(hook.args.iter().filter(|arg| *arg != "-NoExit"))
            .envs(hook.env)
            .output()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }

    #[test]
    #[ignore = "requires pwsh on PATH and permission to run a test .ps1 file"]
    fn powershell_hook_security_error_warns_and_keeps_the_shell_open() {
        use std::io::Write;
        use std::process::Command;
        use std::process::Stdio;

        let root = create_temp_dir().unwrap();
        let hook = install_powershell_hooks(&root, OsString::from("pwsh"), "test").unwrap();
        fs::write(
            root.join("term41.ps1"),
            "throw [System.Management.Automation.PSSecurityException]::new('simulated hook ' + \
             'denial')",
        )
        .unwrap();
        let mut child = Command::new(hook.program)
            .args(["-NoProfile", "-NonInteractive"])
            .args(hook.args)
            .envs(hook.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                b"if (Test-Path Env:TERM41_POWERSHELL_HOOK) { exit 1 }; 'term41-' + 'ready'; exit 0\n",
            )
            .unwrap();
        let output = child.wait_with_output().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("term41: PowerShell blocked the startup hook."),
            "{output:?}"
        );
        assert!(stdout.contains("term41-ready"), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("simulated hook denial"),
            "{output:?}"
        );
    }

    #[test]
    #[ignore = "requires pwsh on PATH; run the PowerShell integration test explicitly"]
    fn powershell_hook_reports_prompt_and_command_lifecycle() {
        let script = format!(
            r#"
            $ErrorActionPreference = 'Stop'
            Set-StrictMode -Version Latest
            function global:prompt {{ if ($?) {{ 'success prompt> ' }} else {{ 'failure prompt> ' }} }}
            $global:term41TestRedraw = $true
            function global:PSConsoleHostReadLine {{
                if (-not $?) {{ [Console]::Write('readline failure;') }}
                if ($global:term41TestRedraw) {{
                    [Console]::Write((prompt))
                    [Console]::Write((prompt))
                    $global:term41TestRedraw = $false
                }}
                'echo sample'
            }}
            {POWERSHELL_HOOK}
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            if ($line -cne 'echo sample') {{ throw 'Hook changed the input line' }}
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            if (Get-Variable -Name LASTEXITCODE -Scope Global -ErrorAction Ignore) {{ throw 'Hook initialized LASTEXITCODE' }}
            $ErrorActionPreference = 'SilentlyContinue'
            $PSNativeCommandUseErrorActionPreference = $false
            $native = (Get-Process -Id $PID).Path
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            $errorCount = $Error.Count
            Get-Item -LiteralPath 'term41-path-that-does-not-exist' -ErrorAction Ignore
            [Console]::Write((prompt))
            if ($Error.Count -ne $errorCount -or $LASTEXITCODE -ne 23) {{ throw 'Hook changed the error state' }}
            $line = PSConsoleHostReadLine
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            Get-Item -LiteralPath 'term41-path-that-does-not-exist'
            [Console]::Write((prompt))
            $PSNativeCommandUseErrorActionPreference = $PSVersionTable.PSVersion -ge '7.4'
            $line = PSConsoleHostReadLine
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            [Console]::Write((prompt))
            & $native -NoProfile -NonInteractive -Command 'exit 23'
            $line = PSConsoleHostReadLine
            "#
        );
        let output = std::process::Command::new("pwsh")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &script,
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run PowerShell prompt hook test");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.matches("success prompt> \x1b]133;B\x07").count(), 4);
        assert_eq!(stdout.matches("failure prompt> \x1b]133;B\x07").count(), 5);
        assert_eq!(stdout.matches("readline failure;").count(), 1);
        assert_eq!(
            osc133_markers(&stdout),
            [
                "A;powershell=1",
                "B",
                "A;powershell=1",
                "B",
                "A;powershell=1",
                "B",
                "C;term41=;powershell-history-unknown",
                "D;0",
                "A;powershell=2",
                "B",
                "C;term41=;powershell-history-unknown",
                "D;23",
                "A;powershell=3",
                "B",
                "C;term41=;powershell-history-unknown",
                "D;1",
                "A;powershell=4",
                "B",
                "C;term41=;powershell-history-unknown",
                "D;23",
                "A;powershell=5",
                "B",
                "C;term41=;powershell-history-unknown",
                "D;1",
                "A;powershell=6",
                "B",
                "C;term41=;powershell-history-unknown",
                "D;23",
                "A;powershell=7",
                "B",
                "C;term41=;powershell-history-unknown"
            ]
        );
        assert!(stdout.split('\x07').any(|part| {
            part.contains("\x1b]7;file://localhost") && part.ends_with("/hooks41")
        }));
    }

    #[test]
    #[ignore = "requires pwsh and PSReadLine on PATH"]
    fn powershell_hook_reports_the_effective_psreadline_path() {
        let root = create_temp_dir().unwrap();
        let history = root.join("profile history.txt");
        let script = format!(
            r#"
            $ErrorActionPreference = 'Stop'
            $global:__TERM41_SHELL_INTEGRATION_INSTALLED = $false
            Import-Module PSReadLine
            $global:term41TestHandlerCalls = 0
            Set-PSReadLineOption -HistorySavePath $env:TERM41_TEST_HISTORY -AddToHistoryHandler {{
                $global:term41TestHandlerCalls++
                'SkipAdding'
            }}
            $handler = (Get-PSReadLineOption).AddToHistoryHandler
            function global:PSConsoleHostReadLine {{ 'Write-Output sample' }}
            {POWERSHELL_HOOK}
            [Console]::Write((prompt))
            $line = PSConsoleHostReadLine
            if ($line -cne 'Write-Output sample' -or $global:term41TestHandlerCalls -ne 0 -or
                -not [object]::ReferenceEquals($handler, (Get-PSReadLineOption).AddToHistoryHandler)) {{
                throw 'Hook changed or invoked the native history handler'
            }}
            Set-PSReadLineOption -HistorySaveStyle SaveNothing
            [Console]::Write((prompt))
            [Console]::Write("`n$(__term41PathUri $env:TERM41_TEST_URI_PATH)")
            "#
        );
        let output = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .env("TERM41_TEST_HISTORY", &history)
            .env(
                "TERM41_TEST_URI_PATH",
                if cfg!(windows) { r"C:\a\b" } else { r"/a\b" },
            )
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.split('\x07').any(|marker| {
            marker.contains("\x1b]133;H;file://localhost/")
                && marker.ends_with("/profile%20history.txt")
        }));
        assert!(stdout.contains("\x1b]133;C;term41=;powershell-history-unknown\x07"));
        assert!(stdout.contains("\x1b]133;H;disabled\x07"));
        let expected = if cfg!(windows) {
            "file://localhost/C:/a/b"
        } else {
            "file://localhost/a%5Cb"
        };
        assert!(stdout.ends_with(expected), "{stdout:?}");
        fs::remove_dir_all(root).unwrap();
    }

    fn osc133_markers(stdout: &str) -> Vec<&str> {
        stdout
            .split('\x1b')
            .filter_map(|part| part.strip_prefix("]133;"))
            .filter_map(|part| part.split_once('\x07').map(|(marker, _)| marker))
            .filter(|marker| !marker.starts_with("P;") && !marker.starts_with("H;"))
            .collect()
    }

    #[test]
    fn powershell_preserves_the_users_history_handler() {
        assert!(!POWERSHELL_HOOK.contains("AddToHistoryHandler"));
        assert!(POWERSHELL_HOOK.contains("__term41EmitCommandStart"));
        assert!(POWERSHELL_HOOK.contains("C;term41=;powershell-history-unknown"));
    }
}
