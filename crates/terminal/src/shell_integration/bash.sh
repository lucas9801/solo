# Solo shell integration for bash.
#
# Marks each prompt and command with OSC 133 (A: prompt start, B: command input
# start, C: command executed, D;<exit code>: command finished), reports the
# command line with OSC 633 E and the working directory with OSC 7. Loaded with
# --rcfile in place of ~/.bashrc, so it sources that first.

if [[ -n "${__solo_integration-}" ]]; then return; fi
__solo_integration=1
# The terminal's nonce goes with the sequences it trusts; programs run here
# don't inherit it.
__solo_nonce=${SOLO_SHELL_NONCE-}
unset SOLO_SHELL_NONCE

if [[ -r ~/.bashrc ]]; then
    . ~/.bashrc
fi

__solo_original_prompt_command=
if [[ -n "${PROMPT_COMMAND[*]-}" ]]; then
    printf -v __solo_original_prompt_command '%s;' "${PROMPT_COMMAND[@]}"
fi
__solo_at_prompt=
__solo_command_running=
__solo_has_cygpath=
if command -v cygpath >/dev/null 2>&1; then
    __solo_has_cygpath=1
fi

__solo_preexec() {
    [[ -n "$__solo_at_prompt" ]] || return
    [[ "$BASH_COMMAND" == __solo_prompt_command* ]] && return
    [[ -n "${COMP_LINE-}" ]] && return
    __solo_at_prompt=
    __solo_command_running=1

    local command
    command=$(HISTTIMEFORMAT= builtin history 1)
    if [[ "$command" =~ ^[[:space:]]*[0-9]+[*[:space:]]+(.*)$ ]]; then
        command=${BASH_REMATCH[1]}
    else
        command=$BASH_COMMAND
    fi
    # OSC 633 E escaping: backslash doubled, ';' and newlines as \xAB.
    command=${command//\\/\\\\}
    command=${command//;/\\x3b}
    command=${command//$'\n'/\\x0a}
    printf '\e]633;E;%s;%s\a\e]133;C\a' "$command" "$__solo_nonce"
}

__solo_prompt_command() {
    local status=$?
    if [[ -n "$__solo_command_running" ]]; then
        __solo_command_running=
        printf '\e]133;D;%s\a' "$status"
    fi

    local path=$PWD
    if [[ -n "$__solo_has_cygpath" ]]; then
        path=/$(cygpath -m "$PWD")
    fi
    path=${path//%/%25}
    path=${path// /%20}
    # SOLO: a control character, which a folder's name can have, would end
    # the sequence early.
    if [[ $path == *[[:cntrl:]]* ]]; then
        local encoded= c i
        for (( i = 0; i < ${#path}; i++ )); do
            c=${path:i:1}
            if [[ $c == [[:cntrl:]] ]]; then
                printf -v c '%%%02X' "'$c"
            fi
            encoded+=$c
        done
        path=$encoded
    fi
    printf '\e]7;file://%s%s\a' "${HOSTNAME-}" "$path"

    if [[ -n "$__solo_original_prompt_command" ]]; then
        (exit "$status")
        eval "$__solo_original_prompt_command"
    fi
    # Solo's input editor shows the full path; keep the scrollback terse.
    if [[ "${SOLO_COMPACT_PROMPT-}" == 1 ]]; then
        PS1='\[\e[2m\]\W\[\e[0m\] \[\e[36m\]❯\[\e[0m\] '
    fi
    # The user's prompt command may have replaced PS1; wrap it again.
    if [[ "$PS1" != *'133;A'* ]]; then
        PS1='\[\e]133;A\a\]'"$PS1"'\[\e]133;B\a\]'
    fi
    __solo_at_prompt=1
    return "$status"
}

# Tell the terminal which bash this is (a Windows path in Git Bash), so its
# input editor can run completion generators with the same one.
__solo_shell_path=$BASH
if [[ -n "$__solo_has_cygpath" ]]; then
    __solo_shell_path=$(cygpath -w "$BASH")
fi
__solo_shell_path=${__solo_shell_path//\\/\\\\}
printf '\e]633;P;Shell=%s;%s\a' "${__solo_shell_path//;/\\x3b}" "$__solo_nonce"
unset __solo_shell_path

# Agents' hooks (Claude Code's, Codex's, Copilot's, OpenCode's, and the others
# Solo's hook program reports for) write to this terminal.
if [[ -n "${SOLO_CLAUDE_SETTINGS-}${SOLO_CODEX_ARGS-}${SOLO_COPILOT_PLUGIN-}${SOLO_OPENCODE_CONFIG_DIR-}${SOLO_AGENT_HOOK-}" ]]; then
    if [[ -r /proc/$$/winpid ]]; then
        # Git Bash: the hooks attach to this shell's Windows console.
        export SOLO_AGENT_CONSOLE_PID=$(</proc/$$/winpid)
    elif __solo_tty=$(tty 2>/dev/null); then
        export SOLO_AGENT_TTY=$__solo_tty
    fi
    unset __solo_tty
fi

# SOLO: Whether Solo's files an agent wrapper passes to its agent are there.
# If one is gone (a temp or disk cleaner, by hand), Solo is asked to write its
# files again, and this waits a moment for them; if they don't come back, it
# says the agent runs without status reports here, and tells Solo so.
__solo_ensure_files() {
    local agent=$1 path missing tries
    shift
    for (( tries = 0; tries <= 40; tries++ )); do
        missing=
        for path in "$@"; do
            [[ -z $path || -e $path ]] || missing=1
        done
        [[ -z $missing ]] && return 0
        (( tries == 0 )) && printf '\e]6973;agent;nonce=%s;restore-files\a' "$__solo_nonce"
        sleep 0.05
    done
    printf '\e]6973;agent;nonce=%s;no-hooks;%s\a' "$__solo_nonce" "$agent"
    printf '%s\n' "Solo: $agent runs without status reports in this terminal (Solo's files for it are missing). A new terminal fixes it." >&2
    return 1
}

# Claude Code reports what it's doing through hooks in the settings file Solo
# passes it (see SOLO_CLAUDE_SETTINGS); the hooks write to this terminal.
# A claude function of the user's own stays.
if [[ -n "${SOLO_CLAUDE_SETTINGS-}" ]] && ! declare -F claude >/dev/null; then
    claude() {
        local arg own_prompt="" append=()
        # Subcommands, background sessions and the user's own --settings run as typed.
        case "${1-}" in
            agents|attach|auth|auto-mode|doctor|gateway|import|install|logs|mcp|plugin|plugins|purge|respawn|rm|setup-token|stop|kill|ultrareview|update|upgrade)
                command claude "$@"
                return
                ;;
        esac
        for arg in "$@"; do
            case $arg in
                --settings | --settings=* | --bg | --background)
                    command claude "$@"
                    return
                    ;;
                --append-system-prompt | --append-system-prompt=* | --append-system-prompt-file | --append-system-prompt-file=* | --system-prompt | --system-prompt=* | --system-prompt-file | --system-prompt-file=*)
                    own_prompt=1
                    ;;
            esac
        done
        # The citation request (claude_code_cite_paths), unless the user sets the prompt.
        if [[ -n "${SOLO_CLAUDE_APPEND_PROMPT-}" && -z "$own_prompt" ]]; then
            append=(--append-system-prompt "$SOLO_CLAUDE_APPEND_PROMPT")
        fi
        if __solo_ensure_files claude "$SOLO_CLAUDE_SETTINGS" "${SOLO_CLAUDE_MCP_CONFIG-}"; then
            # Solo's MCP servers (its browser, its IDE tools). --mcp-config adds to
            # the user's own MCP servers; it takes several files, so it goes
            # before --settings, which ends the list.
            if [[ -n "${SOLO_CLAUDE_MCP_CONFIG-}" && -r "$SOLO_CLAUDE_MCP_CONFIG" ]]; then
                command claude --mcp-config "$SOLO_CLAUDE_MCP_CONFIG" --settings "$SOLO_CLAUDE_SETTINGS" ${append[@]+"${append[@]}"} "$@"
            else
                command claude --settings "$SOLO_CLAUDE_SETTINGS" ${append[@]+"${append[@]}"} "$@"
            fi
        else
            command claude "$@"
        fi
    }
fi

# Codex reports what it's doing through hooks Solo adds to the session as
# config overrides, one argument per line in SOLO_CODEX_ARGS.
# A codex function of the user's own stays.
if [[ -n "${SOLO_CODEX_ARGS-}" ]] && ! declare -F codex >/dev/null; then
    codex() {
        # Commands that don't run a session run as typed.
        case "${1-}" in
            login|logout|mcp|mcp-server|plugin|completion|update|doctor|sandbox|debug|apply|app|app-server|remote-control|exec-server|cloud|features|help|agents|archive|delete|unarchive|migrate-rollouts|queue|-V)
                command codex "$@"
                return
                ;;
        esac
        local -a hooks
        IFS=$'\n' read -r -d '' -a hooks <<<"$SOLO_CODEX_ARGS" || true
        # SOLO: Solo's hooks report nothing before Codex's first turn: Solo
        # is told this one has them.
        if [[ $'\n'$SOLO_CODEX_ARGS == *$'\n'hooks.SessionStart=* ]]; then
            printf '\e]6973;agent;nonce=%s;hooked;codex\a' "$__solo_nonce"
        fi
        command codex "${hooks[@]}" "$@"
    }
fi

# GitHub Copilot CLI reports what it's doing through hooks in a plugin Solo
# loads for the session (see SOLO_COPILOT_PLUGIN).
# A copilot function of the user's own stays.
if [[ -n "${SOLO_COPILOT_PLUGIN-}" ]] && ! declare -F copilot >/dev/null; then
    copilot() {
        # Commands that don't run a session run as typed.
        case "${1-}" in
            app|login|help|init|config|update|version|sessions|memories|plugin|mcp|skill|instruction|lsp|sandbox|completion)
                command copilot "$@"
                return
                ;;
        esac
        if __solo_ensure_files copilot "$SOLO_COPILOT_PLUGIN"; then
            command copilot --plugin-dir "$SOLO_COPILOT_PLUGIN" "$@"
        else
            command copilot "$@"
        fi
    }
fi

# OpenCode reports what it's doing through plugins Solo loads for the session:
# OpenCode 2's from SOLO_OPENCODE_CLI_CONFIG, OpenCode 1's from the folder in
# SOLO_OPENCODE_CONFIG_DIR. Variables of the user's own stay.
# An opencode function of the user's own stays.
if [[ -n "${SOLO_OPENCODE_CONFIG_DIR-}" ]] && ! declare -F opencode >/dev/null; then
    opencode() {
        (
            if [[ -z "${OPENCODE_CLI_CONFIG_CONTENT+set}" && -n "${SOLO_OPENCODE_CLI_CONFIG-}" ]]; then
                export OPENCODE_CLI_CONFIG_CONTENT="$SOLO_OPENCODE_CLI_CONFIG"
            fi
            if [[ -z "${OPENCODE_CONFIG_DIR+set}" ]] && __solo_ensure_files opencode "$SOLO_OPENCODE_CONFIG_DIR"; then
                export OPENCODE_CONFIG_DIR="$SOLO_OPENCODE_CONFIG_DIR"
            fi
            command opencode "$@"
        )
    }
fi

# SOLO: Pi and oh-my-pi report what they're doing through an extension Solo
# loads for the session with -e (see SOLO_PI_EXTENSION).
# Functions of the user's own stay.
__solo_pi_like() {
    local program=$1
    shift
    case "${1-}" in
        install|remove|uninstall|update|list|config|plugin|plugins|help)
            command "$program" "$@"
            return
            ;;
    esac
    if [[ -n "${SOLO_PI_EXTENSION-}" ]] && __solo_ensure_files "$program" "$SOLO_PI_EXTENSION"; then
        command "$program" -e "$SOLO_PI_EXTENSION" "$@"
    else
        command "$program" "$@"
    fi
}
if [[ -n "${SOLO_PI_EXTENSION-}" ]]; then
    declare -F pi >/dev/null || pi() { __solo_pi_like pi "$@"; }
    declare -F omp >/dev/null || omp() { __solo_pi_like omp "$@"; }
fi

unset PROMPT_COMMAND
PROMPT_COMMAND=__solo_prompt_command
# Another DEBUG trap means the user has their own preexec; keep it and go without
# command lines and C marks.
if [[ -z "$(trap -p DEBUG)" ]]; then
    trap '__solo_preexec' DEBUG
fi
