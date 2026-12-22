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
# each task (only tasks have a type and a status) has a status that says it
# ended.
if [ "$kind" = stop ]; then
    input=$(cat)
    if printf '%s' "$input" | grep -q '"hook_event_name"[[:space:]]*:[[:space:]]*"Stop"' &&
        printf '%s' "$input" | grep -q '"background_tasks"[[:space:]]*:[[:space:]]*\[[[:space:]]*{'; then
        kind=wait
        statuses=$(printf '%s' "$input" | grep -o '"status"[[:space:]]*:[[:space:]]*"[^"]*"' |
            sed 's/.*"\([^"]*\)"$/\1/' | tr 'A-Z' 'a-z')
        types=$(($(printf '%s' "$input" | grep -o '"type"[[:space:]]*:' | wc -l)))
        if [ -n "$statuses" ] &&
            [ $(($(printf '%s\n' "$statuses" | wc -l))) -ge "$types" ] &&
            ! printf '%s\n' "$statuses" | grep -qv -x -e completed -e failed -e killed -e stopped -e cancelled -e canceled; then
            kind=stop
        fi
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
