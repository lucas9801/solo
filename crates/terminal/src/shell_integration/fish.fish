# Solo shell integration for fish.
#
# Marks each prompt and command with OSC 133 (A: prompt start, B: command input
# start, C: command executed, D;<exit code>: command finished), reports the
# command line with OSC 633 E and the working directory with OSC 7. Loaded with
# --init-command, after the user's config.

if set -q __solo_integration
    return
end
set -g __solo_integration 1
# The terminal's nonce goes with the sequences it trusts; programs run here
# don't inherit it.
set -g __solo_nonce "$SOLO_SHELL_NONCE"
set -e SOLO_SHELL_NONCE
set -g __solo_command_running

function __solo_preexec --on-event fish_preexec
    set -g __solo_command_running 1
    # OSC 633 E escaping: backslash doubled, ';' and newlines as \xAB.
    set -l command (string join \n -- $argv)
    set command (string replace -a -- '\\' '\\\\' $command)
    set command (string replace -a -- ';' '\x3b' $command)
    set command (string join '\x0a' -- $command)
    printf '\e]633;E;%s;%s\a\e]133;C\a' "$command" "$__solo_nonce"
end

function __solo_postexec --on-event fish_postexec
    set -l last_status $status
    if test -n "$__solo_command_running"
        set -g __solo_command_running
        printf '\e]133;D;%s\a' $last_status
    end
end

function __solo_report_cwd --on-variable PWD
    # SOLO: all but letters, digits and `/._~-` percent-encoded, control
    # characters (which a folder's name can have, and would end the sequence
    # early) and line breaks included.
    set -l path (string escape --style=url -- $PWD)
    printf '\e]7;file://%s%s\a' $hostname $path
end
__solo_report_cwd

# Wrap the user's prompt with the A and B marks.
if functions -q fish_prompt
    functions -c fish_prompt __solo_original_prompt
end
function __solo_set_status
    return $argv[1]
end
function fish_prompt
    set -l last_status $status
    printf '\e]133;A\a'
    if test "$SOLO_COMPACT_PROMPT" = 1
        # Solo's input editor shows the full path; keep the scrollback terse.
        printf '%s%s%s %s❯%s ' (set_color brblack) (basename $PWD) (set_color normal) (set_color cyan) (set_color normal)
    else if functions -q __solo_original_prompt
        # Keep $status for the user's prompt.
        __solo_set_status $last_status
        __solo_original_prompt
    end
    printf '\e]133;B\a'
end

# Agents' hooks (Claude Code's, Codex's, Copilot's, OpenCode's, and the others
# Solo's hook program reports for) write to this terminal.
if set -q SOLO_CLAUDE_SETTINGS; or set -q SOLO_CODEX_ARGS; or set -q SOLO_COPILOT_PLUGIN; or set -q SOLO_OPENCODE_CONFIG_DIR; or set -q SOLO_AGENT_HOOK
    set -l solo_tty (tty 2>/dev/null)
    and set -gx SOLO_AGENT_TTY $solo_tty
end

# SOLO: Whether Solo's files an agent wrapper passes to its agent are there.
# If one is gone (a temp or disk cleaner, by hand), Solo is asked to write its
# files again, and this waits a moment for them; if they don't come back, it
# says the agent runs without status reports here, and tells Solo so.
function __solo_ensure_files
    set -l agent $argv[1]
    set -e argv[1]
    for tries in (seq 0 40)
        set -l missing
        for path in $argv
            test -z "$path"; or test -e "$path"; or set missing 1
        end
        test -z "$missing"; and return 0
        test $tries -eq 0; and printf '\e]6973;agent;nonce=%s;restore-files\a' "$__solo_nonce"
        sleep 0.05
    end
    printf '\e]6973;agent;nonce=%s;no-hooks;%s\a' "$__solo_nonce" "$agent"
    printf '%s\n' "Solo: $agent runs without status reports in this terminal (Solo's files for it are missing). A new terminal fixes it." >&2
    return 1
end

# Claude Code reports what it's doing through hooks in the settings file Solo
# passes it (see SOLO_CLAUDE_SETTINGS); the hooks write to this terminal.
# A claude function of the user's own stays.
if set -q SOLO_CLAUDE_SETTINGS; and not functions -q claude
    function claude
        # The citation request (claude_code_cite_paths), unless the user sets the prompt.
        set -l append
        if set -q SOLO_CLAUDE_APPEND_PROMPT; and test -n "$SOLO_CLAUDE_APPEND_PROMPT"
            set append --append-system-prompt "$SOLO_CLAUDE_APPEND_PROMPT"
            for arg in $argv
                if string match -q -r -- '^--(append-system-prompt|append-system-prompt-file|system-prompt|system-prompt-file)(=|$)' $arg
                    set append
                    break
                end
            end
        end
        # Subcommands, background sessions and the user's own --settings run as typed.
        if contains -- "$argv[1]" agents attach auth auto-mode doctor gateway import install logs mcp plugin plugins purge respawn rm setup-token stop kill ultrareview update upgrade
            or contains -- --settings $argv
            or contains -- --bg $argv
            or contains -- --background $argv
            or string match -q -- '--settings=*' $argv
            or not __solo_ensure_files claude "$SOLO_CLAUDE_SETTINGS" "$SOLO_CLAUDE_MCP_CONFIG"
            command claude $argv
        else if set -q SOLO_CLAUDE_MCP_CONFIG; and test -r "$SOLO_CLAUDE_MCP_CONFIG"
            # Solo's MCP servers: its browser, its IDE tools (before --settings,
            # which ends --mcp-config's list of files).
            command claude --mcp-config "$SOLO_CLAUDE_MCP_CONFIG" --settings "$SOLO_CLAUDE_SETTINGS" $append $argv
        else
            command claude --settings "$SOLO_CLAUDE_SETTINGS" $append $argv
        end
    end
end

# Codex reports what it's doing through hooks Solo adds to the session as
# config overrides, one argument per line in SOLO_CODEX_ARGS.
# A codex function of the user's own stays.
if set -q SOLO_CODEX_ARGS; and not functions -q codex
    function codex
        # Commands that don't run a session run as typed.
        if contains -- "$argv[1]" login logout mcp mcp-server plugin completion update doctor sandbox debug apply app app-server remote-control exec-server cloud features help agents archive delete unarchive migrate-rollouts queue -V
            command codex $argv
        else
            # SOLO: Solo's hooks report nothing before Codex's first turn:
            # Solo is told this one has them.
            if string match -q -- 'hooks.SessionStart=*' (string split \n -- $SOLO_CODEX_ARGS)
                printf '\e]6973;agent;nonce=%s;hooked;codex\a' "$__solo_nonce"
            end
            command codex (string split \n -- $SOLO_CODEX_ARGS) $argv
        end
    end
end

# GitHub Copilot CLI reports what it's doing through hooks in a plugin Solo
# loads for the session (see SOLO_COPILOT_PLUGIN).
# A copilot function of the user's own stays.
if set -q SOLO_COPILOT_PLUGIN; and not functions -q copilot
    function copilot
        # Commands that don't run a session run as typed.
        if contains -- "$argv[1]" app login help init config update version sessions memories plugin mcp skill instruction lsp sandbox completion
            or not __solo_ensure_files copilot "$SOLO_COPILOT_PLUGIN"
            command copilot $argv
        else
            command copilot --plugin-dir "$SOLO_COPILOT_PLUGIN" $argv
        end
    end
end

# OpenCode reports what it's doing through plugins Solo loads for the session:
# OpenCode 2's from SOLO_OPENCODE_CLI_CONFIG, OpenCode 1's from the folder in
# SOLO_OPENCODE_CONFIG_DIR. Variables of the user's own stay.
# An opencode function of the user's own stays.
if set -q SOLO_OPENCODE_CONFIG_DIR; and not functions -q opencode
    function opencode
        set -l solo_env
        if not set -q OPENCODE_CLI_CONFIG_CONTENT; and test -n "$SOLO_OPENCODE_CLI_CONFIG"
            set -a solo_env OPENCODE_CLI_CONFIG_CONTENT=$SOLO_OPENCODE_CLI_CONFIG
        end
        if not set -q OPENCODE_CONFIG_DIR; and __solo_ensure_files opencode "$SOLO_OPENCODE_CONFIG_DIR"
            set -a solo_env OPENCODE_CONFIG_DIR=$SOLO_OPENCODE_CONFIG_DIR
        end
        env $solo_env opencode $argv
    end
end

# SOLO: Pi and oh-my-pi report what they're doing through an extension Solo
# loads for the session with -e (see SOLO_PI_EXTENSION).
# Functions of the user's own stay.
function __solo_pi_like
    set -l program $argv[1]
    set -e argv[1]
    if contains -- "$argv[1]" install remove uninstall update list config plugin plugins help
        or not __solo_ensure_files $program "$SOLO_PI_EXTENSION"
        command $program $argv
    else
        command $program -e "$SOLO_PI_EXTENSION" $argv
    end
end
if set -q SOLO_PI_EXTENSION
    if not functions -q pi
        function pi
            __solo_pi_like pi $argv
        end
    end
    if not functions -q omp
        function omp
            __solo_pi_like omp $argv
        end
    end
end

printf '\e]633;P;Shell=%s;%s\a' (command -s fish) "$__solo_nonce"
