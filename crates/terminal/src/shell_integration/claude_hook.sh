#!/bin/sh
# Solo: a Claude Code hook that tells the terminal what Claude is doing, with
# OSC 6973 ; agent ; nonce=<the terminal's nonce> ; <kind> ; <ms since the epoch>.
# The terminal ignores reports without its agent key (SOLO_AGENT_TOKEN). Written to
# the terminal of the shell Claude was started from (SOLO_AGENT_TTY), or else the
# controlling one.

exec 2>/dev/null
kind=$1
# A stop while work goes on in the background (a non-empty background_tasks
# list), which starts Claude again when it finishes: the turn goes on. Unless
# each task has a status that says it ended; one without a status, or not
# known, goes on. awk reads the list task by task (strings may hold anything
# JSON allows) and says wait, stop, or none (no list, or an empty one).
tasks_program='
function ended(status) {
    sub(/^[ \t\r\n]+/, "", status)
    sub(/[ \t\r\n]+$/, "", status)
    status = tolower(status)
    return status == "completed" || status == "failed" || status == "killed" ||
        status == "stopped" || status == "cancelled" || status == "canceled"
}
{ text = text $0 "\n" }
END {
    n = length(text)
    depth = 0; in_string = 0; escaped = 0; list = 0; task = 0; next_task = 0
    seen = 0; going = 0
    for (i = 1; i <= n; i++) {
        c = substr(text, i, 1)
        if (in_string) {
            if (escaped) escaped = 0
            else if (c == "\\") escaped = 1
            else if (c == "\"") {
                in_string = 0
                value = substr(text, start, i - start)
                if (kind[depth] == "{" && expects_key[depth]) key[depth] = value
                else if (task && depth == list + 1 && key[depth] == "status") status = value
            }
            continue
        }
        if (c == " " || c == "\t" || c == "\r" || c == "\n") continue
        if (next_task && depth == list) {
            next_task = 0
            if (c == "{") { task = 1; status = ""; has_status = 0 }
            else if (c != "]") { seen++; going = 1 }
        }
        if (c == "\"") {
            in_string = 1; start = i + 1
            if (task && depth == list + 1 && !expects_key[depth] && key[depth] == "status") has_status = 1
        } else if (c == "{" || c == "[") {
            if (c == "[" && !list && depth == 1 && key[1] == "background_tasks" && !expects_key[1]) {
                list = 2; next_task = 1
            }
            depth++; kind[depth] = c; expects_key[depth] = (c == "{"); key[depth] = ""
        } else if (c == "}" || c == "]") {
            if (c == "}" && task && depth == list + 1) {
                task = 0; seen++
                if (!has_status || !ended(status)) going = 1
            }
            if (c == "]" && depth == list) { list = -1; next_task = 0 }
            depth--
        } else if (c == ":") {
            expects_key[depth] = 0
            # A later status replaces an earlier one, as in the program.
            if (task && depth == list + 1 && key[depth] == "status") { status = ""; has_status = 0 }
        } else if (c == ",") {
            if (kind[depth] == "{") expects_key[depth] = 1
            if (depth == list) next_task = 1
        }
    }
    # A list cut short: what it held may go on.
    if (list > 0) { seen++; going = 1 }
    print (seen == 0 ? "none" : (going ? "wait" : "stop"))
}'
if [ "$kind" = stop ]; then
    input=$(cat)
    if printf '%s' "$input" | grep -q '"hook_event_name"[[:space:]]*:[[:space:]]*"Stop"'; then
        case $(printf '%s' "$input" | awk "$tasks_program") in
            wait) kind=wait ;;
            stop | none) ;;
            # No awk to read the list: a non-empty one is a wait.
            *) printf '%s' "$input" | tr -d '\r\n' |
                grep -q '"background_tasks"[[:space:]]*:[[:space:]]*\[[[:space:]]*[^][:space:]]' &&
                kind=wait ;;
        esac
    fi
else
    cat >/dev/null
fi
# Hooks run in the background and may finish out of order; the terminal orders
# them by this. Not every date has %N.
sent_at=$(date +%s%3N)
case $sent_at in
    '' | *[!0-9]*) sent_at= ;;
esac
nonce=${SOLO_AGENT_TOKEN:-}
case $nonce in
    *[!0-9A-Za-z]*) nonce= ;;
esac
printf '\033]6973;agent;nonce=%s;%s;%s\007' "$nonce" "$kind" "$sent_at" >"${SOLO_AGENT_TTY:-/dev/tty}"
exit 0
