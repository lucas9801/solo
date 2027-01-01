# Reporting an agent's status to Solo

Solo shows what the AI agent in each terminal is doing on its tab, in the
agent board and on the title bar's workspace tabs: working, waiting for your
input, idle, done or failed. Claude Code, Codex and Copilot CLI report it
through hooks that Solo adds to each session it starts, and OpenCode through
a plugin Solo loads into each session (see below). Any other agent, or a script, can report it
the same way, as described here. A program that reports is shown as an agent
even if Solo doesn't know its command.

Reports also drive Solo's per-turn review: a report of `working` starts a
turn (Solo snapshots the working directory), and the next `idle` ends it
(Solo snapshots it again and offers the changes for review).

## Where

Solo's terminals are started with these environment variables:

| Variable | What it is |
|---|---|
| `SOLO_AGENT_HOOK` | The path of `solo-agent-hook`, which sends reports (only with an installed Solo, where it's next to `solo.exe`) |
| `SOLO_AGENT_TOKEN` | The terminal's secret, which every report must carry (`solo-agent-hook` adds it) |

If `SOLO_AGENT_HOOK` isn't set, the program isn't running in a Solo terminal
(or one started before Solo 1.28.4), and there's no one to report to.

Solo ignores reports without the terminal's `SOLO_AGENT_TOKEN` (since Solo
2.3.0): anything the terminal shows (a `cat`ed file, ssh or `curl` output)
could print the escape sequence, and a report starts a turn (Solo runs git
in the reported directory) and lets `solo-cli agent send` type into the
terminal. Programs started in the terminal inherit the variable; keep it out
of logs and output. Terminals started with custom shell arguments have no
nonce, and take no reports.

## The command

```sh
"$SOLO_AGENT_HOOK" report --state working --agent my-agent --seq 1
"$SOLO_AGENT_HOOK" report --state blocked --agent my-agent --seq 2
"$SOLO_AGENT_HOOK" report --state idle --agent my-agent --seq 3
```

```powershell
& $env:SOLO_AGENT_HOOK report --state working --agent my-agent --seq 1
```

| Option | Meaning |
|---|---|
| `--state working` | A turn started: the agent is working on a prompt. |
| `--state blocked` | The agent waits for the user: a permission, a question, a plan to approve. |
| `--state idle` | The turn ended; the agent waits for the next prompt. |
| `--state start` | A session started or resumed (optional). |
| `--agent <name>` | The agent's name, shown on the tab: up to 40 letters, digits, spaces, `-`, `_` or `.`. Optional for agents Solo knows by their command. |
| `--session <id>` | The agent's session id (optional): a UUID, or another id of up to 128 letters, digits, `-` or `_` (such as OpenCode's `ses_...`). Solo finds Claude Code's and Codex's transcripts by a UUID, and resumes OpenCode's session by its id after a restart. |
| `--seq <n>` | A number that grows with each report. Optional: by default it's the time in milliseconds. |
| `--directory <path>` | Where the agent works, when that isn't where its shell is (say, a session resumed from another folder). Optional. Solo snapshots, reviews and rolls back turns there. |

Reports may arrive out of order (on Windows the command returns before it
has written its report, and hooks often run in the background), so Solo
ignores a report whose `--seq` is lower than the last one's. Give every
report a `--seq` if you send them in quick succession.

The command writes to the terminal it runs in, so run it from the agent's
own process tree (a hook of the agent, or the script itself), not from
another terminal. It exits with 2 and prints its usage on bad arguments.

## The escape sequence

The command writes an OSC escape sequence to its terminal. Programs can write
it themselves instead:

```
ESC ] 6973 ; agent ; nonce=<nonce> ; <kind> ; <order> ; <session id> ; <agent> ; <directory> BEL
```

- `<nonce>`: the value of `SOLO_AGENT_TOKEN`. Reports without it, or with
  another terminal's, are ignored.
- `<kind>`: `prompt` (or `working`), `input` (or `blocked`), `stop`,
  `idle` (still waiting after a stop), `start`, `wait` (the agent answered,
  but work it runs in the background goes on and will start it again: still
  working, and an `idle` after it doesn't end the turn; 10 minutes after the
  report it counts as stopped, without a notification, in case that work
  never ends, such as a dev server; output meanwhile puts that off only when
  the work may start the agent again without a `prompt` report, see below).
- `<order>`: the `--seq` above, decimal; may be empty.
- `<session id>`: a UUID such as `0f6ed4b2-755b-4e18-8bd1-f60252548036`, or
  another id of up to 128 letters, digits, `-` or `_`; may be empty.
- `<agent>`: the agent's name, as for `--agent`; may be left out, or empty
  before a directory.
- `<directory>`: where the agent works, as an absolute path in UTF-8 with
  every byte that isn't printable ASCII, and `;` and `%`, written as `%XX`;
  may be left out. Solo uses it instead of the shell's directory. A network
  path (`\\server\share`) is ignored, and Solo doesn't snapshot folders on
  network drives.

Fields at the end can be left out along with their `;`. For example, with
`printf`:

```sh
printf '\033]6973;agent;nonce=%s;working;1;;my-agent\a' "$SOLO_AGENT_TOKEN"
```

An `edit` report names a file the agent edited, in place of the directory:
`ESC ] 6973 ; agent ; nonce=<nonce> ; edit ; <order> ; <session id> ; <agent> ; <file> BEL`,
the file absolute and encoded like the directory. Once a terminal's agent has
sent one, its turns are only the files it reported editing; the rest of what
changed in the folder during a turn is listed apart, and rejecting the turn
leaves it alone. Solo's hook sends one after each of Claude Code's Edit,
Write, MultiEdit and NotebookEdit tools, and Solo's OpenCode plugin one for
each file OpenCode's edit and write tools change. A script sends one with

```sh
"$SOLO_AGENT_HOOK" report --state edit --agent my-agent --file /abs/path/to/file
```

The hook also takes the input of another agent's `PostToolUse` hook for a
tool that writes files: the file in its arguments (`file_path`, `path`,
`filePath`), or each file a patch in Codex's `apply_patch` format names.

Solo's own hook for Claude Code, Codex and Copilot CLI sends
`ESC ] 6973 ; agent ; nonce=<nonce> ; <kind> ; <ms since the epoch> ; <session id> ; <agent> ; <directory> BEL`,
with the directory from the hook's `cwd`, which is the same format. For
Claude Code's `Stop` whose `background_tasks` list (background commands,
subagents, monitors) has a task still going on, it sends `wait` instead of
`stop`: a task whose `status` is `completed`, `failed`, `killed`, `stopped`,
`cancelled` or `canceled` has ended; any other status, or none, counts as
going on. Scheduled prompts (`session_crons`) don't count.

Before a `wait` or `stop` for a `Stop` with a non-empty list, it sends what
the list holds, each task's type and status only (not its description or
command):
`ESC ] 6973 ; agent ; nonce=<nonce> ; tasks ; <ms since the epoch> ; <session id> ; <agent> ; <count> ; <type>:<status>,... BEL`,
with the same time and session as the report it explains, at most 20 tasks
listed and `<count>` of them all; each type and status has only letters,
digits, spaces, `-`, `_` and `.`, and `?` stands for a missing one. Solo shows
it in `solo-cli agent why` and writes it to its log. A wait whose tasks still
going on are all subagents, which start Claude Code again with a `prompt`
report (its `UserPromptSubmit` hook runs for a background subagent reporting
back), ends 10 minutes after the report whatever Claude prints meanwhile;
for other tasks (background commands, monitors, workflows and other types),
a wait listing more than 20 tasks (not all of them listed), and a wait
without the list, output puts the end off as before. An older Solo ignores the `tasks`
report.

For a `SessionStart` whose `source` is `resume` or `fork` (Claude Code's
`--continue`, `--resume`, `/resume`; Codex's `resume`, `fork`), it first sends
`ESC ] 6973 ; agent ; nonce=<nonce> ; resumed ; <order> ; <session id> ; <agent> BEL`,
then the `start` report: that session has a conversation in it, so Solo
continues it by its id after a restart even before a new prompt. Solo
versions that don't know `resumed` ignore it.

Codex runs its `SessionStart` hook with its first turn, so its hooks report
nothing before a prompt is sent. The shell's `codex` wrapper, when it starts
Codex with Solo's hooks, sends
`ESC ] 6973 ; agent ; nonce=<nonce> ; hooked ; codex BEL`: until a session
with a prompt is reported, Solo has nothing to continue after a restart.
Without it (a terminal opened before Codex's hooks were turned on, a `codex`
function or alias of your own, Codex typed by its path), Solo continues
Codex's most recent session in that folder (`codex resume --last`).

## How fast the model answers

An agent can also report how fast its model answered a request, which Solo
shows on the usage bar and the tab's card (the time to the first token and
the output speed):

```sh
"$SOLO_AGENT_HOOK" report --state response --agent my-agent --session <id> \
    --first-token-ms 812 --output-tokens 640 --generation-ms 5120 --effort high
```

| Option | Meaning |
|---|---|
| `--first-token-ms <ms>` | From sending the request to the first token of the answer. |
| `--output-tokens <n>` | The answer's tokens, thinking included. |
| `--generation-ms <ms>` | From the first token to the last. |
| `--effort <level>` | The reasoning effort the request ran at: up to 24 letters, digits, `-` or `_`. |

Give at least one of them. Solo works out the speed only for answers of 200
tokens or more that took half a second or more. The escape sequence is
`ESC ] 6973 ; agent ; nonce=<nonce> ; response ; <order> ; <session id> ; <agent> ; <measurements> BEL`,
the measurements `key=value` pairs separated by `,`
(`first_token_ms=812,output_tokens=640,generation_ms=5120,effort=high`).
These reports don't change the agent's status.

## How much context it has room for

After each report of its own for Claude Code, Solo's hook program sends what
decides the context window Solo shows:
`ESC ] 6973 ; agent ; nonce=<nonce> ; context ; <order> ; <session id> ; <agent> ; <fields> BEL`,
the fields `key=value` pairs separated by `,`, each left out when it isn't
set or isn't valid (there may be none):

- `model` and `context_window_size`, always together: the model in use and
  its context limit in tokens (1,000 to 100,000,000), from the hook input's
  `model` and `context_window.context_window_size`, which Claude Code 2.1.345
  or later gives for `PostToolUse`, `Stop` and some other events.
- `auto_compact_window`, `disable_auto_compact`, `disable_compact`,
  `disable_1m_context` and `autocompact_pct_override`: the environment
  variables `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, `DISABLE_AUTO_COMPACT`,
  `DISABLE_COMPACT`, `CLAUDE_CODE_DISABLE_1M_CONTEXT` and
  `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` that Claude Code runs with.

A report counts for the session it names, and its limit for the model it
names, ahead of the limits Solo knows. One sent before the session's last one
is ignored. Subagents' hooks (with an `agent_id`) send none. It doesn't change
the agent's status. An older Solo ignores it. Only Solo's hook program sends
it, not the PowerShell and sh scripts used without it.

## The model it switched to

Solo's hook for Claude Code (2.1.251 or later) reports the model the session
switched to, from Claude Code's `PostModelSwitch` hook (`/model`, an
automatic fallback, the model a resumed session restores):
`ESC ] 6973 ; agent ; nonce=<nonce> ; model ; <order> ; <session id> ; <agent> ; <model id> BEL`,
the model id `to_model` (with `[1m]` when `requested_model` ends with it), up
to 128 ASCII letters, digits, `-`, `_`, `.`, `:`, `@`, `/`, `[` or `]`. Solo
shows the model at once on the usage bar, with the same context out of the
model's auto-compact window, until the transcript records the main conversation's answer
to a request sent after the switch (by the transcript's `api-request` time,
or else the time the answer was written), or an answer on the model switched
to, even to a request sent before the switch: then the transcript has the
last word. Answers on another model to requests sent before the switch, read
after the report, don't take it back. As with the other hook reports, the
session id names the session the terminal follows from then on, once its
transcript is found; if the terminal then follows another session (the named
one's transcript not found), the switch is ignored. A report sent before the
last one, even after an answer replaced what that one said, changes nothing.
It doesn't change the agent's status. Only Solo's hook program sends it, not
the PowerShell and sh scripts used without it. The hook prints nothing:
Claude Code hands a `PostModelSwitch` hook's stdout to Claude as context.

## OpenCode

OpenCode has no command hooks, only JavaScript plugins. In a Solo terminal,
the `opencode` wrapper loads Solo's plugin for that session (nothing goes into
OpenCode's config), and the plugin runs `solo-agent-hook report ... --agent
opencode --session <its session id> --directory <where it works>`:

| OpenCode event | Report |
|---|---|
| `session.execution.started` (OpenCode 2); `session.status` busy or retry (OpenCode 1), once per turn | `working` |
| `permission.asked` (`permission.updated` in older OpenCode 1), `question.asked`, `form.created`, also from a subagent's session | `blocked` |
| `session.execution.succeeded`, `failed` or `interrupted` (OpenCode 2); `session.status` idle, `session.idle`, `session.error` (OpenCode 1), once per turn | `idle` |
| `session.created` of a top-level session (OpenCode 1); the OpenCode 2 window switching to a session | `start` (and `working` if that session is busy) |

- **OpenCode 2** runs one background server for all its clients, so the
  plugin is a TUI plugin (it runs in the terminal, in `opencode`'s process)
  and reports only the session that window shows. It's loaded through
  `OPENCODE_CLI_CONFIG_CONTENT`, whose `plugins` list replaces the one in
  `cli.json`, so Solo puts the list from your `cli.json` first
  (<https://opencode.ai/docs/cli/config/#inline-config>,
  <https://opencode.ai/docs/build/plugins/cli/#events>).
- **OpenCode 1** runs its server in `opencode`'s process; the plugin is a
  server plugin loaded from the extra config folder in `OPENCODE_CONFIG_DIR`
  (<https://docs.opencode.ai/docs/config/#custom-directory>,
  <https://docs.opencode.ai/docs/plugins/#events>).
- Either variable set by you wins, and Solo's plugin isn't loaded for that
  version.
- Events of subagents' sessions don't start or end the turn; their
  permission requests do report `blocked`.
- The plugin also times the model's answers in its own process and reports
  them with `--state response`: an assistant message (`message.updated`) is
  the request, its first text, reasoning or tool part
  (`message.part.updated`, `message.part.delta`) the first token, and its
  completion (`time.completed`, with `tokens.output` and `tokens.reasoning`)
  the last; the effort is the messages' `variant`. Subagents' messages
  aren't timed. This hasn't been checked against a real OpenCode yet, only
  with made-up events.

## What Solo shows

| Last report | Tab |
|---|---|
| `working` | Working (a spinner) |
| `blocked` | Needs your input; a desktop notification if Solo is in the background |
| `idle` while you look at the terminal | Idle |
| `idle` while you don't | Done, until you look at the terminal; then Idle. A desktop notification if Solo is in the background and the turn took a while |
| the program exits | Done, or Failed with a non-zero exit code |

After a report, typing in the terminal counts: an agent that showed a
question and then drew nothing after you answered is taken to be working on
it while it keeps drawing, and idle once it's been quiet for a few seconds.
