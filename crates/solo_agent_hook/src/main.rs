//! SOLO: A Claude Code, Codex, Copilot CLI, Gemini CLI, Qwen Code, Kimi Code
//! and MastraCode hook (and the command the OpenCode, Kilo and Pi plugins run) that tells the Solo terminal the agent runs in
//! what it's doing, with
//! `OSC 6973 ; agent ; nonce=<nonce> ; <kind> ; <ms since the epoch> ; <session id>
//! [; <agent> [; <working directory>]]` (parsed by
//! `terminal::shell_integration::AgentHook`). The nonce is the terminal's
//! agent key (`SOLO_AGENT_TOKEN`), without which the terminal ignores the
//! report.
//! The working directory, where the agent works (which can differ from the
//! shell's, say for a resumed session), is percent-encoded UTF-8.
//!
//! The agent starts it for every hook event Solo asks for, so it does as
//! little as possible: read the event from stdin, write one escape sequence to
//! the terminal, exit. `--agent <name>` names the agent in the report.

// No console of its own: it attaches to the terminal's below, and allocating
// one would only slow down every hook.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Read as _;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // Hooks run in the background and may finish out of order; the terminal
    // orders them by this.
    let sent_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().to_string())
        .unwrap_or_default();
    // SOLO: not `args()`, which panics on an argument that isn't Unicode
    // (R3 L-H7); such an argument fails the checks below instead.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    // SOLO: before an agent's edit tool runs: keep the file as it is. It
    // never fails the agent's edit, whatever happens here.
    if args.first().map(String::as_str) == Some(RECORD_ORIGINAL) {
        let input = read_hook_input(std::io::stdin().lock());
        record_originals(&input);
        return;
    }
    let nonce = terminal_nonce();
    if args.first().map(String::as_str) == Some("report") {
        match report_sequence(&args[1..], &sent_at_ms, &nonce) {
            Ok(sequence) => {
                if let Err(error) = write_to_terminal(sequence.as_bytes()) {
                    eprintln!("solo-agent-hook: failed to write to the terminal: {error}");
                    std::process::exit(1);
                }
            }
            Err(error) => {
                eprintln!("solo-agent-hook: {error}\n{REPORT_USAGE}");
                std::process::exit(2);
            }
        }
        return;
    }
    // SOLO: hooks in an agent's own config (Kimi Code, MastraCode) run
    // outside Solo's terminals too, where there's nothing to tell: no key.
    if nonce.is_empty() {
        read_hook_input(std::io::stdin().lock());
        return;
    }
    let input = read_hook_input(std::io::stdin().lock());
    report_hook(
        args,
        input,
        nonce,
        sent_at_ms,
        |name| std::env::var(name).ok(),
        write_to_terminal,
    );
}

/// SOLO: Writes the reports of the hook event `input` to the terminal, with
/// `write_to_terminal`. `variable` reads the environment variables of a
/// context report.
fn report_hook(
    args: Vec<String>,
    input: String,
    nonce: String,
    sent_at_ms: String,
    variable: impl Fn(&str) -> Option<String>,
    write_to_terminal: impl Fn(&[u8]) -> std::io::Result<()>,
) {
    let (argument, agent) = hook_arguments(&args);
    let Some(kind) = kind_of(&input, argument) else {
        return;
    };
    let session_id = session_id_of(&input).unwrap_or_default();
    let agent = agent.filter(|agent| is_agent_name(agent));
    // SOLO: goes after the report itself, in one write.
    let context = context_sequence(&input, &nonce, &sent_at_ms, &session_id, agent, variable)
        .unwrap_or_default();
    // SOLO: the file the agent edited, in place of the working directory.
    if kind == "edit" {
        // SOLO: and each of the files one patch edited (R3 M5).
        let sequence: String = edited_files_of(&input)
            .iter()
            .map(|file| {
                format!(
                    "\x1b]6973;agent;nonce={nonce};edit;{sent_at_ms};{session_id};{};{file}\x07",
                    agent.unwrap_or_default()
                )
            })
            .collect();
        if sequence.is_empty() {
            return;
        }
        let sequence = sequence + &context;
        if let Err(error) = write_to_terminal(sequence.as_bytes()) {
            eprintln!("solo-agent-hook: failed to write to the terminal: {error}");
        }
        return;
    }
    // SOLO: the model Claude Code switched to (G89). Nothing goes to
    // stdout, which Claude would get as context.
    if kind == "model" {
        let Some(sequence) = model_sequence(&input, &nonce, &sent_at_ms, agent) else {
            return;
        };
        if let Err(error) = write_to_terminal(sequence.as_bytes()) {
            eprintln!("solo-agent-hook: failed to write to the terminal: {error}");
        }
        return;
    }
    // Claude Code runs its hooks without `--agent`.
    let project_directory = agent
        .is_none()
        .then(|| std::env::var("CLAUDE_PROJECT_DIR").ok())
        .flatten();
    let sequence = match (
        agent,
        working_directory_of(&input, project_directory.as_deref()),
    ) {
        (agent, Some(directory)) => format!(
            "\x1b]6973;agent;nonce={nonce};{kind};{sent_at_ms};{session_id};{};{directory}\x07",
            agent.unwrap_or_default()
        ),
        (Some(agent), None) => {
            format!("\x1b]6973;agent;nonce={nonce};{kind};{sent_at_ms};{session_id};{agent}\x07")
        }
        (None, None) => {
            format!("\x1b]6973;agent;nonce={nonce};{kind};{sent_at_ms};{session_id}\x07")
        }
    };
    let sequence = sequence + &context;
    // SOLO: with a session start that continues a session, the report that
    // says so (G88).
    let sequence = if kind == "start" {
        with_resumed_first(
            &sequence,
            resumed_report(&input, &nonce, &sent_at_ms, &session_id, agent),
        )
    } else {
        sequence
    };
    // SOLO: what Claude Code listed in the background, before the report it
    // explains, in one write.
    let sequence = match background_tasks_report(
        &input,
        &nonce,
        &sent_at_ms,
        &session_id,
        agent.unwrap_or_default(),
    ) {
        Some(tasks) => tasks + &sequence,
        None => sequence,
    };
    if let Err(error) = write_to_terminal(sequence.as_bytes()) {
        eprintln!("solo-agent-hook: failed to write to the terminal: {error}");
    }
}

const REPORT_USAGE: &str = "usage: solo-agent-hook report --state <working|blocked|idle> \
[--agent <name>] [--session <id>] [--seq <n>] [--directory <path>]
       solo-agent-hook report --state edit --file <absolute path> [--agent <name>] [--session <id>] [--seq <n>]
       solo-agent-hook report --state response [--agent <name>] [--session <id>] [--seq <n>] [--first-token-ms <ms>] [--output-tokens <n>] [--generation-ms <ms>] [--effort <level>]";

/// The terminal's agent key (`SOLO_AGENT_TOKEN`), which tells the terminal a
/// report comes from a program started in it rather than from output posing
/// as one. Empty (and the report ignored) if it's missing or could end the
/// escape sequence.
fn terminal_nonce() -> String {
    // SOLO_SHELL_NONCE: only what the shell itself has (the integration
    // scripts take it out of programs' environment), kept as a fallback.
    std::env::var("SOLO_AGENT_TOKEN")
        .or_else(|_| std::env::var("SOLO_SHELL_NONCE"))
        .ok()
        .map(|nonce| nonce.trim().to_string())
        .filter(|nonce| is_nonce(nonce))
        .unwrap_or_default()
}

/// Whether `nonce` can go into the escape sequence: up to 128 ASCII letters
/// and digits.
fn is_nonce(nonce: &str) -> bool {
    nonce.len() <= 128
        && nonce
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
}

/// The escape sequence for `solo-agent-hook report ...`: the public form of
/// the protocol (docs/agent-status-protocol.md), for agents and scripts.
fn report_sequence(args: &[String], sent_at_ms: &str, nonce: &str) -> Result<String, String> {
    let mut state = None;
    let mut agent = String::new();
    let mut session = String::new();
    let mut order = sent_at_ms.to_string();
    let mut directory = None;
    // SOLO: the file the agent edited, for `--state edit` (R3 M5).
    let mut file = None;
    // SOLO: how fast the model answered, for `--state response`.
    let mut measurements = Vec::new();
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--state" => state = Some(value()?),
            "--agent" => agent = value()?,
            "--session" => session = value()?,
            "--seq" => order = value()?,
            "--directory" => directory = Some(value()?),
            "--file" => file = Some(value()?),
            "--first-token-ms" | "--output-tokens" | "--generation-ms" => {
                let number = value()?;
                if number.parse::<u64>().is_err() {
                    return Err(format!("{flag} {number:?} isn't a number"));
                }
                let key = flag.trim_start_matches("--").replace('-', "_");
                measurements.push(format!("{key}={number}"));
            }
            "--effort" => {
                let effort = value()?;
                if !(1..=24).contains(&effort.len())
                    || !effort
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                {
                    return Err(format!(
                        "--effort {effort:?} must be up to 24 letters, digits, '-' or '_'"
                    ));
                }
                measurements.push(format!("effort={effort}"));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let kind = match state.as_deref() {
        Some("working" | "prompt") => "prompt",
        Some("blocked" | "input") => "input",
        Some("idle" | "stop") => "stop",
        Some("start") => "start",
        Some("response") => "response",
        Some("edit") => "edit",
        Some(other) => return Err(format!("unknown state {other:?}")),
        None => return Err("--state is required".to_string()),
    };
    if order.parse::<u64>().is_err() {
        return Err(format!("--seq {order:?} isn't a number"));
    }
    // Everything goes into an escape sequence: nothing that could end it.
    if !session.is_empty() && !is_session_id(&session) {
        return Err(format!(
            "--session {session:?} must be up to 128 letters, digits, '-' or '_'"
        ));
    }
    if !is_agent_name(&agent) {
        return Err(format!(
            "--agent {agent:?} must be up to 40 letters, digits, spaces, '-', '_' or '.'"
        ));
    }
    if kind == "response" {
        if measurements.is_empty() {
            return Err("--state response needs a measurement".to_string());
        }
        let measurements = measurements.join(",");
        return Ok(format!(
            "\x1b]6973;agent;nonce={nonce};response;{order};{session};{agent};{measurements}\x07"
        ));
    }
    if !measurements.is_empty() {
        return Err("measurements go with --state response only".to_string());
    }
    let file = file.map(|file| file.trim().to_string());
    if kind == "edit" {
        let Some(file) = file.filter(|file| std::path::Path::new(file).is_absolute()) else {
            return Err("--state edit needs the absolute path of the --file".to_string());
        };
        return Ok(format!(
            "\x1b]6973;agent;nonce={nonce};edit;{order};{session};{agent};{}\x07",
            percent_encode(&file)
        ));
    }
    if file.is_some() {
        return Err("--file goes with --state edit only".to_string());
    }
    let directory = directory
        .map(|directory| directory.trim().to_string())
        .filter(|directory| !directory.is_empty())
        .map(|directory| format!(";{}", percent_encode(&directory)))
        .unwrap_or_default();
    Ok(format!(
        "\x1b]6973;agent;nonce={nonce};{kind};{order};{session};{agent}{directory}\x07"
    ))
}

/// The arguments a hook is run with: the kind of report to fall back on, and
/// the agent's name after `--agent`.
fn hook_arguments(args: &[String]) -> (Option<&str>, Option<&str>) {
    let mut kind = None;
    let mut agent = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--agent" {
            agent = args.next().map(String::as_str);
        } else if kind.is_none() {
            kind = Some(arg.as_str());
        }
    }
    (kind, agent)
}

/// SOLO: the most of the hook's JSON input read (R3 L-H8). More, as for a
/// Write of a huge file, is dropped whole: the report then goes by the hook's
/// argument alone.
const MAX_HOOK_INPUT: u64 = 32 * 1024 * 1024;

/// The hook's JSON input from `reader`, or nothing if it's longer than
/// [`MAX_HOOK_INPUT`] or can't be read.
fn read_hook_input(reader: impl std::io::Read) -> String {
    let mut input = String::new();
    match reader.take(MAX_HOOK_INPUT + 1).read_to_string(&mut input) {
        Ok(read) if read as u64 <= MAX_HOOK_INPUT => input,
        Ok(_) => {
            eprintln!("solo-agent-hook: the hook input is too long, ignored");
            String::new()
        }
        Err(error) => {
            eprintln!("solo-agent-hook: failed to read the hook input: {error}");
            String::new()
        }
    }
}

/// Whether `agent` can go into the escape sequence as an agent's name: up to
/// 40 letters, digits, spaces, '-', '_' or '.'.
fn is_agent_name(agent: &str) -> bool {
    agent.chars().count() <= 40
        && agent.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, '-' | '_' | '.' | ' ')
        })
}

/// The kind of report for a hook event, from the hook's JSON input, or else
/// from the argument the settings gave for it.
///
/// The kinds are those of `terminal::shell_integration::AgentHookKind`.
fn kind_of(input: &str, argument: Option<&str>) -> Option<&'static str> {
    let event = serde_json::from_str::<serde_json::Value>(input).ok();
    let field = |name: &str| {
        event
            .as_ref()
            .and_then(|event| event.get(name))
            .and_then(|value| value.as_str())
    };
    let from_argument = || match argument? {
        "start" => Some("start"),
        "prompt" => Some("prompt"),
        "input" => Some("input"),
        "stop" => Some("stop"),
        "idle" => Some("idle"),
        "edit" => Some("edit"),
        _ => None,
    };
    let Some(event_name) = field("hook_event_name") else {
        return from_argument();
    };
    let kind = match event_name {
        // Claude Code starts its session again after compacting it, often
        // in the middle of a turn that goes on: nothing to report.
        "SessionStart" if field("source") == Some("compact") => None,
        "SessionStart" => Some("start"),
        "UserPromptSubmit" => Some("prompt"),
        "PermissionRequest" => Some("input"),
        // Questions for the user and plan approval.
        "PreToolUse" => matches!(field("tool_name"), Some("AskUserQuestion" | "ExitPlanMode"))
            .then_some("input"),
        "Notification" => match field("notification_type")? {
            // SOLO: Gemini CLI's tool approval.
            "permission_prompt" | "elicitation_dialog" | "agent_needs_input" | "ToolPermission" => {
                Some("input")
            }
            "idle_prompt" => Some("idle"),
            _ => None,
        },
        // SOLO: Claude Code stops after each answer, also while work it
        // started in the background goes on, which starts it again when it
        // finishes: the turn goes on. Its scheduled prompts don't count, nor
        // do tasks it lists that have ended.
        "Stop"
            if background_tasks_of(event.as_ref())
                .iter()
                .any(BackgroundTask::in_progress) =>
        {
            Some("wait")
        }
        // Codex's Interrupt: the user stopped the turn.
        "Stop" | "StopFailure" | "Interrupt" => Some("stop"),
        // SOLO: Claude Code switched its model (G89).
        "PostModelSwitch" => Some("model"),
        // SOLO: the agent edited a file (R3 M5): Claude Code's tools, and
        // the other agents' that write files.
        "PostToolUse" => field("tool_name")
            .or_else(|| field("toolName"))
            .is_some_and(is_edit_tool)
            .then_some("edit"),
        _ => None,
    };
    // An event this doesn't know, under a name another agent uses for it:
    // the argument the hook was set up with says what it is.
    let known = matches!(
        event_name,
        "SessionStart"
            | "UserPromptSubmit"
            | "PermissionRequest"
            | "PreToolUse"
            | "PostToolUse"
            | "Notification"
    );
    kind.or_else(|| if known { None } else { from_argument() })
}

/// SOLO: The context limits a context report gives, in tokens; a hook's input
/// with one outside this has none.
const CONTEXT_LIMITS: std::ops::RangeInclusive<u64> = 1_000..=100_000_000;

/// SOLO: The environment variables that decide when Claude Code compacts the
/// conversation, which its hooks inherit, and what a context report calls
/// them.
const CONTEXT_VARIABLES: [(&str, &str); 5] = [
    ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "auto_compact_window"),
    ("DISABLE_AUTO_COMPACT", "disable_auto_compact"),
    ("DISABLE_COMPACT", "disable_compact"),
    ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "disable_1m_context"),
    ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", "autocompact_pct_override"),
];

/// SOLO: The report of the context limit Claude Code gives its hooks (`model`
/// and `context_window.context_window_size`, since 2.1.345, not for every
/// event) and of [`CONTEXT_VARIABLES`], read with `variable`: `OSC 6973 ;
/// agent ; nonce=<nonce> ; context ; <order> ; <session id> ; ;
/// <key>=<value>,...` (parsed by `agent_sessions::ContextReport`). What isn't
/// set isn't in it, so it may have no fields. `None` for a subagent's or a
/// teammate's hook (with an `agent_id`), whose model and limit aren't the
/// session's, for another agent's, and without a session.
fn context_sequence(
    input: &str,
    nonce: &str,
    sent_at_ms: &str,
    session_id: &str,
    agent: Option<&str>,
    variable: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if agent.is_some() || session_id.is_empty() {
        return None;
    }
    let event = serde_json::from_str::<serde_json::Value>(input).ok()?;
    if event.get("agent_id").is_some_and(|id| !id.is_null()) {
        return None;
    }
    let model = event
        .get("model")
        .and_then(|model| model.as_str())
        .filter(|model| is_model_id(model));
    let limit = event
        .pointer("/context_window/context_window_size")
        .and_then(|limit| limit.as_u64())
        .filter(|limit| CONTEXT_LIMITS.contains(limit));
    let mut fields = Vec::new();
    if let (Some(model), Some(limit)) = (model, limit) {
        fields.push(format!("model={model},context_window_size={limit}"));
    }
    for (name, key) in CONTEXT_VARIABLES {
        // A number or a switch: anything else isn't one of its values.
        let value = variable(name).unwrap_or_default();
        let value = value.trim();
        if (1..=24).contains(&value.len())
            && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
        {
            fields.push(format!("{key}={value}"));
        }
    }
    Some(format!(
        "\x1b]6973;agent;nonce={nonce};context;{sent_at_ms};{session_id};;{}\x07",
        fields.join(",")
    ))
}

/// SOLO: Whether `model` can go into the escape sequence as a model's id: up
/// to 128 ASCII letters, digits, `-`, `_`, `.`, `:`, `@`, `/`, `[` or `]`.
fn is_model_id(model: &str) -> bool {
    (1..=128).contains(&model.len())
        && model.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@' | '/' | '[' | ']')
        })
}

/// SOLO: The report of the model Claude Code's `PostModelSwitch` input says
/// it switched to (`to_model`), with `[1m]` when the switch asked for the
/// larger window (`requested_model`, as `/model sonnet[1m]` does), or nothing
/// without a model id that can go into the escape sequence (G89).
fn model_sequence(
    input: &str,
    nonce: &str,
    sent_at_ms: &str,
    agent: Option<&str>,
) -> Option<String> {
    let event = serde_json::from_str::<serde_json::Value>(input).ok()?;
    let mut model = event.get("to_model")?.as_str()?.trim().to_string();
    let requested = event.get("requested_model").and_then(|model| model.as_str());
    if requested.is_some_and(|requested| requested.trim().ends_with("[1m]"))
        && !model.ends_with("[1m]")
    {
        model.push_str("[1m]");
    }
    if !is_model_id(&model) {
        return None;
    }
    let session_id = session_id_of(input).unwrap_or_default();
    Some(format!(
        "\x1b]6973;agent;nonce={nonce};model;{sent_at_ms};{session_id};{};{model}\x07",
        agent.unwrap_or_default()
    ))
}

/// SOLO: A session start's report, `start`, with the `resumed` report if it
/// continues a session: that one first. Solo keeps the session's id from
/// it, and the `start` after it, for the session it keeps, changes nothing.
/// The other way round Solo would save, one after the other, that the
/// session has no prompt yet and then that it has, and its saves are on
/// threads of their own (G88).
fn with_resumed_first(start: &str, resumed: Option<String>) -> String {
    match resumed {
        Some(resumed) => format!("{resumed}{start}"),
        None => start.to_string(),
    }
}

/// SOLO: The `resumed` report for a SessionStart hook's input whose session
/// continues one with its conversation: Claude Code's and Codex's `source`
/// `resume` (`--resume`, `--continue`, `/resume`, `codex resume`) or `fork`,
/// unlike `startup` and `clear`. It tells Solo the session has a prompt in
/// it, to resume it by its id after a restart; Solo versions that don't know
/// the report ignore it (G88).
fn resumed_report(
    input: &str,
    nonce: &str,
    sent_at_ms: &str,
    session_id: &str,
    agent: Option<&str>,
) -> Option<String> {
    let event = serde_json::from_str::<serde_json::Value>(input).ok()?;
    let field = |name: &str| event.get(name).and_then(|value| value.as_str());
    let resumed = field("hook_event_name") == Some("SessionStart")
        && matches!(field("source"), Some("resume" | "fork"));
    (resumed && !session_id.is_empty()).then(|| {
        format!(
            "\x1b]6973;agent;nonce={nonce};resumed;{sent_at_ms};{session_id};{}\x07",
            agent.unwrap_or_default()
        )
    })
}

/// SOLO: One of the tasks Claude Code's Stop input lists in
/// `background_tasks`: its `type` (`shell`, `subagent`, `monitor`, ...) and
/// `status`, as given ("" when missing or not a string).
#[derive(Clone, Debug, PartialEq, Eq)]
struct BackgroundTask {
    kind: String,
    status: String,
}

/// SOLO: The statuses of a background task that has ended: its agent's task
/// states (`completed`, `failed`, `killed`) and its notifications'
/// (`stopped`), and cancelled. Any other, or none, counts as going on: better
/// to wait longer than to say the turn ended while that work goes on. Kept in
/// step with `terminal::shell_integration::ENDED_TASK_STATUSES`.
const ENDED_TASK_STATUSES: [&str; 6] = [
    "completed",
    "failed",
    "killed",
    "stopped",
    "cancelled",
    "canceled",
];

impl BackgroundTask {
    /// Whether the task still goes on, as far as its status tells.
    fn in_progress(&self) -> bool {
        let status = self.status.trim().to_ascii_lowercase();
        !ENDED_TASK_STATUSES.contains(&status.as_str())
    }
}

/// SOLO: The tasks Claude Code's Stop input lists as in the background
/// (`background_tasks`: background commands, subagents, monitors); none
/// without the list, or with one that isn't a list.
fn background_tasks_of(event: Option<&serde_json::Value>) -> Vec<BackgroundTask> {
    let Some(tasks) = event
        .and_then(|event| event.get("background_tasks"))
        .and_then(|tasks| tasks.as_array())
    else {
        return Vec::new();
    };
    tasks
        .iter()
        .map(|task| {
            let field = |name: &str| {
                task.get(name)
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            BackgroundTask {
                kind: field("type"),
                status: field("status"),
            }
        })
        .collect()
}

/// SOLO: The most tasks a background-tasks report lists; their number says
/// how many there were.
const MAX_LISTED_TASKS: usize = 20;

/// SOLO: The longest type or status a background-tasks report gives.
const MAX_TASK_FIELD_CHARS: usize = 32;

/// SOLO: The report of what Claude Code's Stop input lists in the
/// background, for "why this status": each task's type and status, nothing
/// else (not its description or command), and how many there are.
/// `OSC 6973 ; agent ; nonce=<nonce> ; tasks ; <order> ; <session id> ;
/// <agent> ; <count> ; <type>:<status>,...` (parsed by
/// `terminal::shell_integration::AgentBackgroundTasks`), sent right before
/// the `wait` or `stop` it explains, with the same order. `None` for any
/// other hook event, or a Stop without tasks.
fn background_tasks_report(
    input: &str,
    nonce: &str,
    sent_at_ms: &str,
    session_id: &str,
    agent: &str,
) -> Option<String> {
    let event = serde_json::from_str::<serde_json::Value>(input).ok()?;
    if event.get("hook_event_name")?.as_str()? != "Stop" {
        return None;
    }
    let tasks = background_tasks_of(Some(&event));
    if tasks.is_empty() {
        return None;
    }
    // Into an escape sequence, and a list: nothing that could end either.
    let clean = |text: &str| {
        let text: String = text
            .trim()
            .chars()
            .filter(|&c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
            .take(MAX_TASK_FIELD_CHARS)
            .collect();
        if text.is_empty() {
            "?".to_string()
        } else {
            text
        }
    };
    let listed = tasks
        .iter()
        .take(MAX_LISTED_TASKS)
        .map(|task| format!("{}:{}", clean(&task.kind), clean(&task.status)))
        .collect::<Vec<_>>()
        .join(",");
    Some(format!(
        "\x1b]6973;agent;nonce={nonce};tasks;{sent_at_ms};{session_id};{agent};{};{listed}\x07",
        tasks.len()
    ))
}

/// The session id from the hook's JSON input, if it looks like one: it goes
/// into an escape sequence, so nothing that could end it.
fn session_id_of(input: &str) -> Option<String> {
    let event = serde_json::from_str::<serde_json::Value>(input).ok()?;
    let session_id = event.get("session_id")?.as_str()?;
    is_session_id(session_id).then(|| session_id.to_string())
}

/// Whether `id` can go into the escape sequence as a session id: a UUID, or
/// another agent's id such as OpenCode's `ses_...`: up to 128 letters,
/// digits, '-' or '_'.
fn is_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// Where the agent works, percent-encoded for the escape sequence: Claude
/// Code's project directory (`CLAUDE_PROJECT_DIR`, where the session started),
/// or else the hook's `cwd` (Claude Code, Codex and Copilot CLI give it).
///
/// Claude Code's `cwd` follows a `cd` in its Bash tool, so after one it would
/// name a subdirectory; its project directory stays put.
fn working_directory_of(input: &str, project_directory: Option<&str>) -> Option<String> {
    let project_directory = project_directory
        .map(str::trim)
        .filter(|directory| !directory.is_empty());
    if let Some(directory) = project_directory {
        return Some(percent_encode(directory));
    }
    let event = serde_json::from_str::<serde_json::Value>(input).ok()?;
    let directory = event.get("cwd")?.as_str()?.trim();
    (!directory.is_empty()).then(|| percent_encode(directory))
}

/// SOLO: The file a Claude Code edit tool changed (`tool_input.file_path`,
/// or `notebook_path`), absolute (against the hook's `cwd` if it isn't),
/// percent-encoded for the escape sequence.
fn edited_files_of(input: &str) -> Vec<String> {
    let mut files = Vec::new();
    for path in edited_paths_of(input) {
        let file = percent_encode(&path.to_string_lossy());
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// SOLO: The absolute paths of the files an edit tool's input names (see
/// [`edited_files_of`]).
fn edited_paths_of(input: &str) -> Vec<std::path::PathBuf> {
    let Ok(event) = serde_json::from_str::<serde_json::Value>(input) else {
        return Vec::new();
    };
    // Claude Code's and Codex's `tool_input`; Copilot's `toolArgs`, which may
    // be JSON in a string.
    let tool_input = event
        .get("tool_input")
        .or_else(|| event.get("toolArgs"))
        .map(|arguments| match arguments.as_str() {
            Some(text) => serde_json::from_str(text).unwrap_or(arguments.clone()),
            None => arguments.clone(),
        })
        .unwrap_or_default();
    let mut paths: Vec<String> = ["file_path", "notebook_path", "filePath", "path"]
        .iter()
        .find_map(|field| tool_input.get(*field)?.as_str())
        .map(|path| vec![path.to_string()])
        .unwrap_or_default();
    // Codex's `apply_patch`: the files the patch names, wherever its text is.
    if paths.is_empty() {
        let mut texts = Vec::new();
        strings_in(&tool_input, &mut texts);
        for text in texts {
            paths.extend(patch_files(text).map(str::to_string));
        }
    }
    let cwd = event.get("cwd").and_then(|cwd| cwd.as_str()).map(str::trim);
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    for path in &paths {
        let path = path.trim();
        if path.is_empty() {
            continue;
        }
        let path = std::path::Path::new(path);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(cwd) = cwd {
            std::path::Path::new(cwd).join(path)
        } else {
            continue;
        };
        if path.is_absolute() && !files.contains(&path) {
            files.push(path);
        }
    }
    files
}

/// SOLO: whether `tool` writes files: Claude Code's edits, and those of
/// Codex (`apply_patch`), Copilot and the like (R3 M5). Not ones that only
/// read, like `view`.
fn is_edit_tool(tool: &str) -> bool {
    matches!(
        tool.to_ascii_lowercase().as_str(),
        "edit"
            | "write"
            | "multiedit"
            | "notebookedit"
            | "create"
            | "apply_patch"
            | "str_replace"
            | "edit_file"
            | "write_file"
            | "create_file"
    )
}

/// The strings in `value`, however deep.
fn strings_in<'a>(value: &'a serde_json::Value, strings: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => strings.push(text),
        serde_json::Value::Array(values) => {
            for value in values {
                strings_in(value, strings);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                strings_in(value, strings);
            }
        }
        _ => {}
    }
}

/// The files a patch in Codex's `apply_patch` format adds, updates, deletes
/// or moves to (`*** Update File: <path>`, `*** Move to: <path>`).
fn patch_files(text: &str) -> impl Iterator<Item = &str> {
    let is_patch = text.contains("*** Begin Patch");
    text.lines().filter(move |_| is_patch).filter_map(|line| {
        let line = line.trim_end_matches('\r');
        [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
        .map(str::trim)
    })
}

/// SOLO: The hook's argument for keeping a file as it is before the agent's
/// edit tool changes it.
const RECORD_ORIGINAL: &str = "record";

/// SOLO: Files bigger than this aren't kept (the limit of untracked files in
/// snapshots).
const MAX_ORIGINAL_BYTES: u64 = 50 * 1024 * 1024;

/// SOLO: Where the terminal's originals go: `SOLO_AGENT_ORIGINALS`, set by
/// Solo for the terminal (`<data>/agent_turns/originals/<terminal id>`).
fn originals_directory() -> Option<std::path::PathBuf> {
    let directory = std::path::PathBuf::from(std::env::var_os("SOLO_AGENT_ORIGINALS")?);
    directory.is_absolute().then_some(directory)
}

/// SOLO: Keeps each file an edit tool is about to change as it is now, in
/// the terminal's originals folder, unless it's kept there already: the
/// original of a file is what it was before the agent first edited it since
/// the review last accepted it. Solo reads them when the turn ends.
///
/// Whatever goes wrong is logged and swallowed: this must never stop the
/// agent's edit. A file that can't be kept (too big, unreadable) still gets
/// a note, so a later edit doesn't keep the already edited file as its
/// original.
fn record_originals(input: &str) {
    let Some(directory) = originals_directory() else {
        return;
    };
    // Only for files in a folder Solo records files one by one in (it lists
    // them in this file): elsewhere, nothing is kept.
    let (roots, excluded) = enabled_folders(&directory);
    if roots.is_empty() {
        return;
    }
    let result = std::panic::catch_unwind(|| {
        for path in edited_paths_of(input) {
            if !roots.iter().any(|root| is_inside(&path, root))
                || excluded.iter().any(|folder| is_inside(&path, folder))
            {
                continue;
            }
            if let Err(error) = record_original(&directory, &path) {
                log_failure(
                    &directory,
                    &format!("failed to keep {path:?} as it is: {error}"),
                );
            }
        }
    });
    if result.is_err() {
        log_failure(&directory, "failed to keep the files as they are");
    }
}

/// SOLO: The file in the originals folder whose presence tells the hook to
/// keep files (Solo writes it for a folder it records files one by one in).
const ENABLED_FILE: &str = "enabled";

/// SOLO: The folders the switch lists: where the hook keeps files, and the
/// folders below those where it keeps none.
fn enabled_folders(
    directory: &std::path::Path,
) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let Ok(contents) = std::fs::read(directory.join(ENABLED_FILE)) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(enabled) = serde_json::from_slice::<serde_json::Value>(&contents) else {
        return (Vec::new(), Vec::new());
    };
    let folders = |name: &str| -> Vec<std::path::PathBuf> {
        enabled
            .get(name)
            .and_then(|folders| folders.as_array())
            .map(|folders| {
                folders
                    .iter()
                    .filter_map(|folder| folder.as_str())
                    .map(std::path::PathBuf::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    (folders("roots"), folders("excluded"))
}

/// SOLO: The parts of `path`, for telling whether one is below another: on
/// Windows without letter case, with `/` as `\`, and without the `\\?\`
/// prefix (`\\?\UNC\` is `\\`). Not canonicalized: that would follow links
/// and ask the disk.
fn path_parts(path: &std::path::Path) -> Vec<String> {
    let text = path.to_string_lossy();
    let parts: Vec<String> = if !cfg!(windows) {
        text.split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        let mut text = text.replace('/', "\\").to_lowercase();
        if let Some(unc) = text.strip_prefix("\\\\?\\unc\\") {
            text = format!("\\\\{unc}");
        } else if let Some(plain) = text.strip_prefix("\\\\?\\") {
            text = plain.to_string();
        }
        text.split('\\')
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect()
    };
    // `.` and `..` are resolved by their text, not the disk's links.
    let mut resolved: Vec<String> = Vec::new();
    for part in parts {
        match part.as_str() {
            "." => {}
            ".." => {
                resolved.pop();
            }
            _ => resolved.push(part),
        }
    }
    resolved
}

/// SOLO: Whether `path` is `root` or below it, by whole parts (`Engine2` is
/// not in `Engine`).
fn is_inside(path: &std::path::Path, root: &std::path::Path) -> bool {
    let (path, root) = (path_parts(path), path_parts(root));
    path.len() >= root.len() && path[..root.len()] == root[..]
}

/// SOLO: Where failures are logged, next to stderr (which nobody sees).
const LOG_FILE: &str = "hook.log";

/// SOLO: The most `hook.log` holds: past this it starts over.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// SOLO: Writes `message` to stderr and appends it to the log next to the
/// terminal's folder (which is removed when nothing needs it), if that can
/// be written.
fn log_failure(directory: &std::path::Path, message: &str) {
    use std::io::Write as _;

    eprintln!("solo-agent-hook: {message}");
    let path = directory.parent().unwrap_or(directory).join(LOG_FILE);
    let too_long = std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > MAX_LOG_BYTES);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!too_long)
        .truncate(too_long)
        .open(&path);
    if let Ok(mut file) = file {
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or_default();
        file.write_all(format!("{at_ms} {message}\n").as_bytes())
            .ok();
    }
}

/// SOLO: The name the original of `path` is kept under: FNV-1a of the path
/// (lowercase on Windows, whose paths are case-insensitive).
fn original_name(path: &std::path::Path) -> String {
    let text = path_parts(path).join("/");
    let hash = text.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ byte as u64).wrapping_mul(0x100000001b3)
    });
    format!("{hash:016x}")
}

/// SOLO: The copy of a read-only file is read-only too, which would keep it
/// from being deleted later.
#[allow(
    clippy::permissions_set_readonly_false,
    reason = "a private copy in Solo's folder, and Windows has no other bits"
)]
fn make_writable(path: &std::path::Path) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

/// SOLO: `<name>.json` tells what became of the file (`file`: its copy is
/// `<name>.orig`; `absent`: there was none; `skipped`: it couldn't be
/// kept) and `ingested`, which Solo sets once it has read the copy.
fn record_original(directory: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write as _;

    std::fs::create_dir_all(directory)?;
    let name = original_name(path);
    let note_path = directory.join(format!("{name}.json"));
    if note_path.exists() {
        return Ok(());
    }
    let copy = directory.join(format!("{name}.{}.tmp", std::process::id()));
    let state = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() || metadata.len() > MAX_ORIGINAL_BYTES => "skipped",
        Ok(_) => match std::fs::copy(path, &copy).and_then(|_| make_writable(&copy)) {
            Ok(()) => "file",
            Err(error) => {
                std::fs::remove_file(&copy).ok();
                log_failure(directory, &format!("failed to copy {path:?}: {error}"));
                "skipped"
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "absent",
        Err(error) => {
            log_failure(directory, &format!("failed to read {path:?}: {error}"));
            "skipped"
        }
    };
    let note = |state: &str| {
        let at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default();
        serde_json::json!({
            "path": path.to_string_lossy(),
            "state": state,
            "ingested": false,
            "at_ms": at_ms,
        })
        .to_string()
    };
    // Whoever creates the note first keeps its copy.
    let mut claimed = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&note_path)
    {
        Ok(file) => file,
        Err(error) => {
            std::fs::remove_file(&copy).ok();
            return if error.kind() == std::io::ErrorKind::AlreadyExists {
                Ok(())
            } else {
                Err(error)
            };
        }
    };
    claimed.write_all(note(state).as_bytes())?;
    drop(claimed);
    if state == "file"
        && let Err(error) = std::fs::rename(&copy, directory.join(format!("{name}.orig")))
    {
        std::fs::remove_file(&copy).ok();
        std::fs::write(&note_path, note("skipped"))?;
        return Err(error);
    }
    Ok(())
}

/// Everything but printable ASCII, `;` and `%` as `%XX` bytes of UTF-8, so
/// nothing can end the sequence or split its fields, whatever the console's
/// code page.
fn percent_encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if (byte.is_ascii_graphic() && byte != b';' && byte != b'%') || byte == b' ' {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Claude Code may start hooks without a console, or in a hidden one of their
/// own, so this attaches to the console of the shell Claude was started from
/// (`SOLO_AGENT_CONSOLE_PID`), or else Claude's own, and writes to that.
#[cfg(windows)]
fn write_to_terminal(bytes: &[u8]) -> std::io::Result<()> {
    use std::ffi::c_void;
    use std::io::Error;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FreeConsole() -> i32;
        fn AttachConsole(process_id: u32) -> i32;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *const c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: *mut c_void,
        ) -> *mut c_void;
        fn WriteFile(
            file: *mut c_void,
            buffer: *const u8,
            bytes_to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetConsoleMode(console: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(console: *mut c_void, mode: u32) -> i32;
    }
    // SOLO: without it the console prints the escape sequence as text (and
    // the terminal never sees it); Windows PowerShell turns it off while it
    // runs a program, which is when hooks run.
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
    const OPEN_EXISTING: u32 = 3;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    let shell = std::env::var("SOLO_AGENT_CONSOLE_PID")
        .ok()
        .and_then(|pid| pid.trim().parse::<u32>().ok());
    // SAFETY: plain Win32 calls with valid arguments; the handle is closed
    // before returning.
    unsafe {
        FreeConsole();
        let attached = shell.is_some_and(|pid| AttachConsole(pid) != 0)
            || AttachConsole(ATTACH_PARENT_PROCESS) != 0;
        if !attached {
            return Err(Error::last_os_error());
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let console = CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if console.is_null() || console == INVALID_HANDLE_VALUE {
            return Err(Error::last_os_error());
        }
        let mut mode = 0u32;
        let restore_mode = (GetConsoleMode(console, &mut mode) != 0
            && mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING == 0
            && SetConsoleMode(console, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0)
            .then_some(mode);
        let mut remaining = bytes;
        let mut result = Ok(());
        while !remaining.is_empty() {
            let mut written = 0u32;
            let length = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
            if WriteFile(
                console,
                remaining.as_ptr(),
                length,
                &mut written,
                std::ptr::null_mut(),
            ) == 0
                || written == 0
            {
                result = Err(Error::last_os_error());
                break;
            }
            remaining = remaining.get(written as usize..).unwrap_or_default();
        }
        if let Some(mode) = restore_mode {
            SetConsoleMode(console, mode);
        }
        CloseHandle(console);
        result
    }
}

/// Writes to the terminal of the shell Claude was started from
/// (`SOLO_AGENT_TTY`), or else the controlling one.
#[cfg(not(windows))]
fn write_to_terminal(bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let path = std::env::var_os("SOLO_AGENT_TTY").unwrap_or_else(|| "/dev/tty".into());
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hook input is read up to a limit (R3 L-H8).
    #[test]
    fn hook_input_has_a_limit() {
        use std::io::Read as _;
        let input = r#"{"hook_event_name":"Stop"}"#;
        assert_eq!(read_hook_input(input.as_bytes()), input);
        let long = std::io::repeat(b' ').take(MAX_HOOK_INPUT + 1);
        assert_eq!(read_hook_input(long), "");
        let longest = std::io::repeat(b' ').take(MAX_HOOK_INPUT);
        assert_eq!(read_hook_input(longest).len() as u64, MAX_HOOK_INPUT);
    }

    /// SOLO: Claude Code's edits are reported with the file (R3 M5).
    /// `report --state edit` says which file the agent edited (R3 M5).
    #[test]
    fn reports_say_which_file_was_edited() {
        let args =
            |args: &[&str]| -> Vec<String> { args.iter().map(|arg| arg.to_string()).collect() };
        let file = if cfg!(windows) {
            r"C:\repo\a;b.rs"
        } else {
            "/repo/a;b.rs"
        };
        let sequence = report_sequence(
            &args(&["--state", "edit", "--agent", "opencode", "--file", file]),
            "5",
            "k",
        )
        .unwrap();
        assert_eq!(
            sequence,
            format!(
                "\x1b]6973;agent;nonce=k;edit;5;;opencode;{}\x07",
                file.replace(';', "%3B")
            )
        );
        assert!(report_sequence(&args(&["--state", "edit"]), "5", "k").is_err());
        assert!(report_sequence(&args(&["--state", "edit", "--file", "a.rs"]), "5", "k").is_err());
        assert!(report_sequence(&args(&["--state", "idle", "--file", file]), "5", "k").is_err());
    }

    #[test]
    fn other_agents_edits_report_their_files() {
        let cwd = if cfg!(windows) { r"C:\repo" } else { "/repo" };
        // Codex's apply_patch: the files its patch names.
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Add File: b.rs\n+new\n*** End Patch\n";
        let input = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "apply_patch",
            "cwd": cwd,
            "tool_input": { "command": ["apply_patch", patch] },
        })
        .to_string();
        assert_eq!(kind_of(&input, None), Some("edit"));
        let files = edited_files_of(&input);
        assert_eq!(files.len(), 2, "{files:?}");
        assert!(
            files[0].starts_with(cwd) && files[0].ends_with("a.rs"),
            "{files:?}"
        );
        assert!(
            files[1].starts_with(cwd) && files[1].ends_with("b.rs"),
            "{files:?}"
        );
        // Copilot's arguments, as JSON in a string.
        let input = serde_json::json!({
            "toolName": "edit",
            "cwd": cwd,
            "toolArgs": serde_json::json!({ "path": "c.rs" }).to_string(),
        })
        .to_string();
        assert_eq!(kind_of(&input, Some("edit")), Some("edit"));
        assert_eq!(edited_files_of(&input).len(), 1);
        // Reading isn't editing; text that isn't a patch names no files.
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"PostToolUse","tool_name":"view"}"#,
                Some("edit")
            ),
            None
        );
        assert_eq!(patch_files("*** Update File: x").count(), 0);
    }

    /// SOLO: The input Codex 0.162 gives its `PostToolUse` hook for
    /// `apply_patch`, as a real session sent it: the patch is a string in
    /// `tool_input.command`, its paths relative to `cwd`; its shell tool is
    /// `Bash`, which isn't an edit (R3 M5).
    #[test]
    fn codex_apply_patch_input_reports_its_files() {
        let input = r#"{"session_id":"01a1ec11-629b-7681-8029-a0f503e33373","turn_id":"01a1ec11-6dae-7432-afa5-5a3bb9df4c6d","transcript_path":"C:\\Users\\me\\.codex\\sessions\\2026\\11\\18\\rollout.jsonl","cwd":"C:\\Users\\me\\repo","hook_event_name":"PostToolUse","model":"gpt-5","permission_mode":"bypassPermissions","tool_name":"apply_patch","tool_input":{"command":"*** Begin Patch\n*** Add File: hello.txt\n+hi\n*** Update File: a.py\n@@\n def a():\n     return 1\n+\n+\n+def b():\n+    return 2\n*** End Patch"},"tool_response":"Exit code: 0\nWall time: 14.8 seconds\nOutput:\nSuccess. Updated the following files:\nA hello.txt\nM a.py\n","tool_use_id":"exec-60496958-8682-4efd-9cec-b1163c1a04ae"}"#;
        assert_eq!(kind_of(input, Some("edit")), Some("edit"));
        assert_eq!(
            session_id_of(input).as_deref(),
            Some("01a1ec11-629b-7681-8029-a0f503e33373")
        );
        let files = edited_files_of(input);
        if cfg!(windows) {
            assert_eq!(
                files,
                [r"C:\Users\me\repo\hello.txt", r"C:\Users\me\repo\a.py"]
            );
        } else {
            assert_eq!(files.len(), 2, "{files:?}");
        }
        let shell = r#"{"cwd":"C:\\Users\\me\\repo","hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"Get-Content a.py"},"tool_response":"*** Begin Patch\n*** Add File: x\n"}"#;
        assert_eq!(kind_of(shell, None), None);
    }

    #[test]
    fn edits_report_the_file() {
        let (root, cwd) = if cfg!(windows) {
            (r"C:\\repo\\a;b.rs", r"C:\\repo")
        } else {
            ("/repo/a;b.rs", "/repo")
        };
        let input = format!(
            r#"{{"hook_event_name":"PostToolUse","tool_name":"Edit","cwd":"{cwd}","tool_input":{{"file_path":"{root}"}}}}"#
        );
        assert_eq!(kind_of(&input, Some("edit")), Some("edit"));
        let expected = if cfg!(windows) {
            r"C:\repo\a%3Bb.rs"
        } else {
            "/repo/a%3Bb.rs"
        };
        assert_eq!(edited_files_of(&input), [expected]);
        // Relative to the hook's directory; notebooks by their own field.
        let input = format!(
            r#"{{"hook_event_name":"PostToolUse","tool_name":"NotebookEdit","cwd":"{cwd}","tool_input":{{"notebook_path":"n.ipynb"}}}}"#
        );
        assert!(edited_files_of(&input)[0].ends_with("n.ipynb"));
        // Other tools aren't edits.
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"PostToolUse","tool_name":"Bash"}"#,
                Some("edit")
            ),
            None
        );
    }

    #[test]
    fn working_directory_is_encoded() {
        let input = r#"{"hook_event_name":"UserPromptSubmit","cwd":"G:\\Git\\龙 x;%"}"#;
        assert_eq!(
            working_directory_of(input, None).as_deref(),
            Some(r"G:\Git\%E9%BE%99 x%3B%25")
        );
        assert_eq!(working_directory_of(r#"{"cwd":"  "}"#, None), None);
        assert_eq!(working_directory_of("{}", None), None);
    }

    #[test]
    fn claude_code_project_directory_outlasts_a_cd() {
        // After `cd src` in Claude Code's Bash tool, the hook's cwd is the
        // subdirectory; CLAUDE_PROJECT_DIR is still where the session started.
        let input = r#"{"hook_event_name":"UserPromptSubmit","cwd":"G:\\Git\\app\\src"}"#;
        assert_eq!(
            working_directory_of(input, Some(r"G:\Git\app")).as_deref(),
            Some(r"G:\Git\app")
        );
        assert_eq!(
            working_directory_of(input, Some(" ")).as_deref(),
            Some(r"G:\Git\app\src")
        );
        assert_eq!(
            working_directory_of("{}", Some(r"G:\Git\app")).as_deref(),
            Some(r"G:\Git\app")
        );
    }

    #[test]
    fn reports_from_the_command_line() {
        let args =
            |args: &[&str]| -> Vec<String> { args.iter().map(|arg| arg.to_string()).collect() };
        assert_eq!(
            report_sequence(
                &args(&["--state", "working", "--agent", "my agent", "--seq", "7"]),
                "123",
                "n0nce"
            ),
            Ok("\x1b]6973;agent;nonce=n0nce;prompt;7;;my agent\x07".to_string())
        );
        assert_eq!(
            report_sequence(
                &args(&[
                    "--state",
                    "blocked",
                    "--session",
                    "0f6ed4b2-755b-4e18-8bd1-f60252548036"
                ]),
                "123",
                "n0nce"
            ),
            Ok(
                "\x1b]6973;agent;nonce=n0nce;input;123;0f6ed4b2-755b-4e18-8bd1-f60252548036;\x07"
                    .to_string()
            )
        );
        assert_eq!(
            report_sequence(&args(&["--state", "idle"]), "5", ""),
            Ok("\x1b]6973;agent;nonce=;stop;5;;\x07".to_string())
        );
        // What OpenCode's plugin runs.
        assert_eq!(
            report_sequence(
                &args(&[
                    "--state",
                    "blocked",
                    "--agent",
                    "opencode",
                    "--seq",
                    "8",
                    "--session",
                    "ses_4f2a1cB9",
                    "--directory",
                    r"C:\work dir",
                ]),
                "123",
                "n0nce"
            ),
            Ok(
                "\x1b]6973;agent;nonce=n0nce;input;8;ses_4f2a1cB9;opencode;C:\\work dir\x07"
                    .to_string()
            )
        );
        // How fast the model answered, from OpenCode's plugin.
        assert_eq!(
            report_sequence(
                &args(&[
                    "--state",
                    "response",
                    "--agent",
                    "opencode",
                    "--seq",
                    "9",
                    "--session",
                    "ses_4f2a1cB9",
                    "--first-token-ms",
                    "1500",
                    "--output-tokens",
                    "2000",
                    "--generation-ms",
                    "10000",
                    "--effort",
                    "high",
                ]),
                "123",
                "n0nce"
            ),
            Ok("\x1b]6973;agent;nonce=n0nce;response;9;ses_4f2a1cB9;opencode;first_token_ms=1500,output_tokens=2000,generation_ms=10000,effort=high\x07".to_string())
        );
        for bad in [
            &["--state", "response"][..],
            &["--state", "response", "--first-token-ms", "1.5"][..],
            &["--state", "response", "--effort", "a;b"][..],
            &["--state", "idle", "--output-tokens", "5"][..],
            &["--state", "dancing"][..],
            &[][..],
            &["--state"][..],
            &["--state", "idle", "--seq", "x"][..],
            &["--state", "idle", "--agent", "a\x07b"][..],
            &["--state", "idle", "--session", "x;y"][..],
            &["--state", "idle", "--what", "x"][..],
        ] {
            assert!(
                report_sequence(&args(bad), "1", "n0nce").is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn nonces_that_could_end_the_sequence_are_left_out() {
        assert!(is_nonce("0123456789abcdef"));
        assert!(is_nonce(""));
        for bad in ["a;b", "a\x07", "a\x1b\\", "é"] {
            assert!(!is_nonce(bad), "{bad:?}");
        }
    }

    #[test]
    fn session_ids_from_hook_input() {
        assert_eq!(
            session_id_of(r#"{"session_id":"0f6ed4b2-755b-4e18-8bd1-f60252548036"}"#).as_deref(),
            Some("0f6ed4b2-755b-4e18-8bd1-f60252548036")
        );
        assert_eq!(session_id_of("{\"session_id\":\"a\\u0007b\"}"), None);
        assert_eq!(session_id_of("not json"), None);
        assert_eq!(
            session_id_of(r#"{"session_id":"ses_4f2a1cB9"}"#).as_deref(),
            Some("ses_4f2a1cB9")
        );
        assert_eq!(session_id_of(r#"{"session_id":"a;b"}"#), None);
        assert_eq!(session_id_of(r#"{"session_id":""}"#), None);
    }

    /// SOLO: Claude Code's model switch is reported with the model it
    /// switched to (G89).
    #[test]
    fn model_switches_report_the_model() {
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"PostModelSwitch","to_model":"claude-opus-5-6"}"#,
                Some("model")
            ),
            Some("model")
        );
        // Without the input there's no model to report.
        assert_eq!(kind_of("", Some("model")), None);
        let input = r#"{"session_id":"0f6ed4b2-755b-4e18-8bd1-f60252548036","transcript_path":"C:\\Users\\me\\.claude\\projects\\D--repo\\0f6ed4b2-755b-4e18-8bd1-f60252548036.jsonl","cwd":"D:\\repo","hook_event_name":"PostModelSwitch","from_model":"claude-fable-5-2","to_model":"claude-opus-5-6","requested_model":"opus","source":"command","context_tokens":182340,"prompt_cache_warm":true,"cache_ttl":"5m","estimated_cache_write_usd":1.1396,"pricing":"catalog"}"#;
        assert_eq!(
            model_sequence(input, "n0nce", "1793624689993", None).as_deref(),
            Some(
                "\x1b]6973;agent;nonce=n0nce;model;1793624689993;0f6ed4b2-755b-4e18-8bd1-f60252548036;;claude-opus-5-6\x07"
            )
        );
        let model = |input: &str| {
            let sequence = model_sequence(input, "n", "1", None)?;
            let model = sequence
                .strip_prefix("\x1b]6973;agent;nonce=n;model;1;;;")?
                .strip_suffix('\x07')?;
            Some(model.to_string())
        };
        // The larger window asked for.
        assert_eq!(
            model(r#"{"hook_event_name":"PostModelSwitch","to_model":"claude-sonnet-4-5","requested_model":"sonnet[1m]"}"#).as_deref(),
            Some("claude-sonnet-4-5[1m]")
        );
        assert_eq!(
            model(r#"{"hook_event_name":"PostModelSwitch","to_model":"claude-sonnet-4-5[1m]","requested_model":"sonnet[1m]"}"#).as_deref(),
            Some("claude-sonnet-4-5[1m]")
        );
        // A fallback asks for none.
        assert_eq!(
            model(r#"{"hook_event_name":"PostModelSwitch","to_model":"claude-sonnet-5-6","requested_model":null,"source":"auto"}"#).as_deref(),
            Some("claude-sonnet-5-6")
        );
        assert_eq!(
            model(r#"{"hook_event_name":"PostModelSwitch","to_model":"us.anthropic.claude-opus-4-1-20250805-v1:0"}"#).as_deref(),
            Some("us.anthropic.claude-opus-4-1-20250805-v1:0")
        );
        // Nothing that could end the sequence or split its fields.
        for input in [
            r#"{"hook_event_name":"PostModelSwitch"}"#,
            r#"{"hook_event_name":"PostModelSwitch","to_model":""}"#,
            r#"{"hook_event_name":"PostModelSwitch","to_model":42}"#,
            r#"{"hook_event_name":"PostModelSwitch","to_model":"a;b"}"#,
            r#"{"hook_event_name":"PostModelSwitch","to_model":"a\u0007b"}"#,
            r#"{"hook_event_name":"PostModelSwitch","to_model":"a\u001b\\"}"#,
            r#"{"hook_event_name":"PostModelSwitch","to_model":"my model"}"#,
            "not json",
        ] {
            assert_eq!(model_sequence(input, "n", "1", None), None, "{input}");
        }
    }

    /// SOLO: Claude Code's hooks report the context limit from their input
    /// and what the environment says about compacting; a subagent's don't.
    #[test]
    fn hooks_report_the_context_limit() {
        let report = |input: &str, variables: &[(&str, &str)]| {
            let session_id = session_id_of(input).unwrap_or_default();
            let sequence = context_sequence(input, "n", "7", &session_id, None, |name| {
                variables
                    .iter()
                    .find(|(variable, _)| *variable == name)
                    .map(|(_, value)| value.to_string())
            })?;
            let fields = sequence
                .strip_prefix("\x1b]6973;agent;nonce=n;context;7;s1;;")?
                .strip_suffix('\x07')?;
            Some(fields.to_string())
        };
        // The shape of Claude Code 2.1.358's inputs.
        let stop = r#"{"session_id":"s1","transcript_path":"C:\\s1.jsonl","cwd":"D:\\repo","permission_mode":"default","hook_event_name":"Stop","model":"claude-opus-5-6","context_window":{"context_window_size":1000000},"stop_hook_active":false}"#;
        let limit = "model=claude-opus-5-6,context_window_size=1000000";
        assert_eq!(report(stop, &[]).as_deref(), Some(limit));
        // In an agent started with `--agent`, too, but not in a subagent.
        assert_eq!(
            report(
                &stop.replace("\"cwd\"", "\"agent_type\":\"reviewer\",\"cwd\""),
                &[]
            )
            .as_deref(),
            Some(limit)
        );
        assert_eq!(
            report(
                &stop.replace("\"cwd\"", "\"agent_id\":\"a1\",\"cwd\""),
                &[("DISABLE_COMPACT", "1")]
            ),
            None
        );
        // Another agent's hook, or no session.
        assert_eq!(
            context_sequence(stop, "n", "7", "s1", Some("qwen"), |_| None),
            None
        );
        assert_eq!(report(r#"{"hook_event_name":"Stop"}"#, &[]), None);
        assert_eq!(report("", &[]), None);

        // A start has no limit yet, but the environment.
        let start = r#"{"session_id":"s1","hook_event_name":"SessionStart","source":"startup","model":"claude-opus-5-6"}"#;
        assert_eq!(report(start, &[]).as_deref(), Some(""));
        assert_eq!(
            report(
                start,
                &[
                    ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", " 300000 "),
                    ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1"),
                    ("ANTHROPIC_API_KEY", "secret"),
                ]
            )
            .as_deref(),
            Some("auto_compact_window=300000,disable_1m_context=1")
        );
        // Nothing that could end the sequence or split its fields.
        for value in ["", "a;b", "1,model=x", "1\u{7}", "1234567890123456789012345"] {
            assert_eq!(
                report(start, &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", value)]).as_deref(),
                Some(""),
                "{value:?}"
            );
        }

        // A limit that isn't one, or without its model.
        for bad in ["0", "-1", "999", "100000001", "1e6", "\"1000000\"", "null", "[1]"] {
            let input = stop.replace(":1000000}", &format!(":{bad}}}"));
            assert_ne!(input, stop);
            assert_eq!(report(&input, &[]).as_deref(), Some(""), "{bad}");
        }
        for model in ["\"a;b\"", "\"\"", "7", "null", "\"my model\""] {
            let input = stop.replace("\"claude-opus-5-6\"", model);
            assert_eq!(report(&input, &[]).as_deref(), Some(""), "{model}");
        }
    }

    /// SOLO: the context report is written right after the report of the
    /// event, in one write, for an edit too.
    #[test]
    fn the_context_report_follows_the_events() {
        let written = |input: serde_json::Value| {
            let writes = std::cell::RefCell::new(Vec::new());
            report_hook(
                Vec::new(),
                input.to_string(),
                "n".to_string(),
                "7".to_string(),
                |name| (name == "DISABLE_COMPACT").then(|| "1".to_string()),
                |bytes| {
                    writes
                        .borrow_mut()
                        .push(String::from_utf8_lossy(bytes).into_owned());
                    Ok(())
                },
            );
            writes.into_inner()
        };
        let context = "\x1b]6973;agent;nonce=n;context;7;s1;;model=claude-opus-5-6,context_window_size=1000000,disable_compact=1\x07";
        let file = std::env::temp_dir().join("a.rs");
        let event = |name: &str| {
            serde_json::json!({
                "session_id": "s1",
                "hook_event_name": name,
                "model": "claude-opus-5-6",
                "context_window": { "context_window_size": 1_000_000 },
                "tool_name": "Edit",
                "tool_input": { "file_path": file },
            })
        };
        for (name, kind) in [("Stop", "stop"), ("PostToolUse", "edit")] {
            let writes = written(event(name));
            assert_eq!(writes.len(), 1, "{writes:?}");
            let reports = &writes[0];
            assert!(
                reports.starts_with(&format!("\x1b]6973;agent;nonce=n;{kind};7;s1")),
                "{reports:?}"
            );
            assert!(reports.ends_with(&format!("\x07{context}")), "{reports:?}");
        }
        // A subagent's edit is the session's; its model and limit aren't.
        let mut event = event("PostToolUse");
        event["agent_id"] = "a1".into();
        let writes = written(event);
        assert_eq!(writes.len(), 1, "{writes:?}");
        assert!(!writes[0].contains(";context;"), "{writes:?}");
    }

    #[test]
    fn kinds_from_hook_input() {
        let kind = |input: &str| kind_of(input, None);
        assert_eq!(
            kind(r#"{"hook_event_name":"SessionStart","source":"startup"}"#),
            Some("start")
        );
        // After compacting, mid-turn.
        assert_eq!(
            kind(r#"{"hook_event_name":"SessionStart","source":"compact"}"#),
            None
        );
        assert_eq!(
            kind(r#"{"session_id":"s","hook_event_name": "UserPromptSubmit","prompt":"hi"}"#),
            Some("prompt")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#),
            Some("input")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion"}"#),
            Some("input")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"PreToolUse","tool_name":"Bash"}"#),
            None
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"Notification","notification_type":"permission_prompt"}"#),
            Some("input")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"Notification","notification_type":"idle_prompt"}"#),
            Some("idle")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"Notification","notification_type":"auth_success"}"#),
            None
        );
        assert_eq!(kind(r#"{"hook_event_name":"Stop"}"#), Some("stop"));
        assert_eq!(kind(r#"{"hook_event_name":"StopFailure"}"#), Some("stop"));
        // Work going on in the background: the turn goes on.
        assert_eq!(
            kind(
                r#"{"session_id":"s1","hook_event_name":"Stop","background_tasks":[{"id":"t1","type":"shell","status":"running"},{"id":"t2","type":"subagent","status":"running"}],"session_crons":[{"id":"c1","schedule":"* * * * *"}]}"#
            ),
            Some("wait")
        );
        assert_eq!(
            kind(
                r#"{"hook_event_name":"Stop","background_tasks":[{"id":"t1","type":"shell","status":"running","command":"Start-Sleep 90"}],"session_crons":[]}"#
            ),
            Some("wait")
        );
        // Only scheduled prompts, none, no list or no JSON: it stopped.
        assert_eq!(
            kind(
                r#"{"hook_event_name":"Stop","background_tasks":[],"session_crons":[{"id":"c1","schedule":"* * * * *"}]}"#
            ),
            Some("stop")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"Stop","background_tasks":[],"session_crons":[]}"#),
            Some("stop")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"Stop","background_tasks":null}"#),
            Some("stop")
        );
        assert_eq!(
            kind(r#"{"hook_event_name":"Stop","background_tasks":"t1"}"#),
            Some("stop")
        );
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"Stop","background_tasks":[{"#,
                Some("stop")
            ),
            Some("stop")
        );
        // A failed request ends the turn, whatever goes on.
        assert_eq!(
            kind(r#"{"hook_event_name":"StopFailure","background_tasks":[{"id":"t1"}]}"#),
            Some("stop")
        );
        assert_eq!(kind(r#"{"hook_event_name":"PostToolUse"}"#), None);
    }

    /// SOLO: only tasks that still go on keep the turn going; a status this
    /// doesn't know counts as going on (G87).
    #[test]
    fn only_background_tasks_still_going_on_are_a_wait() {
        let stop_with = |tasks: &str| {
            kind_of(
                &format!(
                    r#"{{"session_id":"s1","hook_event_name":"Stop","background_tasks":{tasks},"session_crons":[]}}"#
                ),
                Some("stop"),
            )
        };
        // All ended: the foreground subagent that finished, a command that
        // failed, one stopped or killed, one cancelled.
        assert_eq!(
            stop_with(
                r#"[{"id":"a1","type":"subagent","status":"completed","description":"web-fetch"},{"id":"b1","type":"shell","status":"failed"},{"id":"b2","type":"shell","status":"killed"},{"id":"m1","type":"monitor","status":"stopped"},{"id":"w1","type":"workflow","status":"Cancelled"},{"id":"w2","type":"workflow","status":"canceled"}]"#
            ),
            Some("stop")
        );
        // Ended and still going on together.
        assert_eq!(
            stop_with(
                r#"[{"id":"a1","type":"subagent","status":"completed"},{"id":"b1","type":"shell","status":"running"}]"#
            ),
            Some("wait")
        );
        assert_eq!(
            stop_with(r#"[{"id":"a1","type":"subagent","status":"pending"}]"#),
            Some("wait")
        );
        // A status not known, or none: going on.
        assert_eq!(
            stop_with(
                r#"[{"id":"a1","type":"subagent","status":"completed"},{"id":"t1","type":"teammate","status":"paused"}]"#
            ),
            Some("wait")
        );
        assert_eq!(stop_with(r#"[{"id":"t1","type":"shell"}]"#), Some("wait"));
        assert_eq!(
            stop_with(r#"[{"id":"t1","type":"shell","status":7}]"#),
            Some("wait")
        );
        // None at all.
        assert_eq!(stop_with("[]"), Some("stop"));
    }

    /// SOLO: a Stop with tasks in the background is explained by a report of
    /// their types and statuses, and how many, without their descriptions or
    /// commands (G87).
    #[test]
    fn background_tasks_are_reported_by_type_and_status() {
        let report = |input: &str| background_tasks_report(input, "abc", "17", "s1", "");
        assert_eq!(
            report(
                r#"{"hook_event_name":"Stop","background_tasks":[{"id":"a1","type":"subagent","status":"completed","description":"secret plan","agent_type":"web-fetch"},{"id":"b1","type":"shell","status":"running","command":"npm run dev; rm -rf /"}]}"#
            )
            .as_deref(),
            Some("\x1b]6973;agent;nonce=abc;tasks;17;s1;;2;subagent:completed,shell:running\x07")
        );
        // Types with spaces as Claude Code names them; nothing that could end
        // the sequence or the list; a missing field is "?".
        assert_eq!(
            report(
                r#"{"hook_event_name":"Stop","background_tasks":[{"type":"cloud session","status":"run;ning\u0007"},{"type":"MCP task,x:y"},{}]}"#
            )
            .as_deref(),
            Some("\x1b]6973;agent;nonce=abc;tasks;17;s1;;3;cloud session:running,MCP taskxy:?,?:?\x07")
        );
        // Many: the first ones listed, all counted.
        let many = format!(
            r#"{{"hook_event_name":"Stop","background_tasks":[{}]}}"#,
            vec![r#"{"type":"shell","status":"running"}"#; 25].join(",")
        );
        let many = report(&many).expect("no report");
        assert!(many.contains(";tasks;17;s1;;25;shell:running,"), "{many:?}");
        assert_eq!(many.matches("shell:running").count(), MAX_LISTED_TASKS);
        // None for no tasks, another event or input that isn't JSON.
        assert_eq!(
            report(r#"{"hook_event_name":"Stop","background_tasks":[]}"#),
            None
        );
        assert_eq!(report(r#"{"hook_event_name":"Stop"}"#), None);
        assert_eq!(
            report(r#"{"hook_event_name":"StopFailure","background_tasks":[{"type":"shell"}]}"#),
            None
        );
        assert_eq!(report("not JSON"), None);
    }

    #[test]
    fn hook_arguments_name_the_agent() {
        let args =
            |args: &[&str]| -> Vec<String> { args.iter().map(|arg| arg.to_string()).collect() };
        assert_eq!(hook_arguments(&args(&["stop"])), (Some("stop"), None));
        assert_eq!(
            hook_arguments(&args(&["--agent", "codex"])),
            (None, Some("codex"))
        );
        assert_eq!(
            hook_arguments(&args(&["prompt", "--agent", "codex"])),
            (Some("prompt"), Some("codex"))
        );
        assert_eq!(hook_arguments(&args(&["--agent"])), (None, None));
        assert!(is_agent_name("codex"));
        assert!(!is_agent_name("a;b"));
        assert_eq!(
            kind_of(r#"{"hook_event_name":"Interrupt","turn_id":"t"}"#, None),
            Some("stop")
        );
    }

    /// SOLO: the events of the agents added after Claude Code, Codex and
    /// Copilot CLI, as their hooks give them (fake inputs, after each
    /// agent's docs), with the argument Solo sets each hook up with.
    #[test]
    fn reads_more_agents_events() {
        // Gemini CLI (docs/hooks/reference.md).
        let gemini = |event: &str, argument| {
            kind_of(
                &format!(
                    r#"{{"session_id":"0b6f","hook_event_name":"{event}","cwd":"/r","timestamp":"t"}}"#
                ),
                Some(argument),
            )
        };
        assert_eq!(gemini("SessionStart", "start"), Some("start"));
        assert_eq!(gemini("BeforeAgent", "prompt"), Some("prompt"));
        assert_eq!(gemini("AfterAgent", "stop"), Some("stop"));
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"Notification","notification_type":"ToolPermission","message":"Allow?"}"#,
                Some("input")
            ),
            Some("input")
        );
        // Kimi Code CLI and MastraCode: Claude Code's events plus their own.
        for (event, argument, expected) in [
            ("PermissionResult", "prompt", "prompt"),
            ("Interrupt", "stop", "stop"),
            ("AgentStart", "prompt", "prompt"),
            ("AgentEnd", "stop", "stop"),
            ("StopFailure", "stop", "stop"),
        ] {
            assert_eq!(
                kind_of(
                    &format!(r#"{{"hook_event_name":"{event}","session_id":"s-1","cwd":"/r"}}"#),
                    Some(argument)
                ),
                Some(expected),
                "{event}"
            );
        }
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion","session_id":"k"}"#,
                Some("input")
            ),
            Some("input")
        );
        assert_eq!(
            session_id_of(r#"{"hook_event_name":"SessionStart","session_id":"a1b2-c3"}"#),
            Some("a1b2-c3".to_string())
        );
    }

    /// SOLO: a session start that continues a session comes with a
    /// `resumed` report; a new or cleared one doesn't (G88).
    #[test]
    fn resumed_sessions_are_reported() {
        let id = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        let report = |source: &str, agent: Option<&str>| {
            let input = format!(
                r#"{{"hook_event_name":"SessionStart","source":"{source}","session_id":"{id}"}}"#
            );
            resumed_report(&input, "n", "7", id, agent)
        };
        assert_eq!(
            report("resume", None).as_deref(),
            Some(format!("\x1b]6973;agent;nonce=n;resumed;7;{id};\x07").as_str())
        );
        assert_eq!(
            report("fork", Some("codex")).as_deref(),
            Some(format!("\x1b]6973;agent;nonce=n;resumed;7;{id};codex\x07").as_str())
        );
        assert_eq!(report("startup", None), None);
        assert_eq!(report("clear", None), None);
        assert_eq!(report("compact", None), None);
        // Not a session start, or no session id.
        assert_eq!(
            resumed_report(
                r#"{"hook_event_name":"UserPromptSubmit","source":"resume"}"#,
                "n",
                "7",
                id,
                None
            ),
            None
        );
        assert_eq!(
            resumed_report(
                r#"{"hook_event_name":"SessionStart","source":"resume"}"#,
                "n",
                "7",
                "",
                None
            ),
            None
        );
        // The session start itself is still reported, as before.
        assert_eq!(
            kind_of(r#"{"hook_event_name":"SessionStart","source":"resume"}"#, None),
            Some("start")
        );
    }

    /// SOLO: the `resumed` report comes before the session start's (G88).
    #[test]
    fn resumed_is_reported_before_start() {
        assert_eq!(
            with_resumed_first("<start>", Some("<resumed>".to_string())),
            "<resumed><start>"
        );
        assert_eq!(with_resumed_first("<start>", None), "<start>");
    }

    #[test]
    fn the_argument_decides_without_input() {
        assert_eq!(kind_of("", Some("stop")), Some("stop"));
        assert_eq!(kind_of("not json", Some("prompt")), Some("prompt"));
        assert_eq!(kind_of("", Some("dance")), None);
        assert_eq!(kind_of("", None), None);
        // The input wins over the argument.
        assert_eq!(
            kind_of(r#"{"hook_event_name":"Stop"}"#, Some("prompt")),
            Some("stop")
        );
        // Unless it's an event under a name this doesn't know.
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"userPromptSubmitted"}"#,
                Some("prompt")
            ),
            Some("prompt")
        );
        // A known event this doesn't report stays unreported.
        assert_eq!(
            kind_of(
                r#"{"hook_event_name":"PreToolUse","tool_name":"Bash"}"#,
                Some("input")
            ),
            None
        );
    }

    /// SOLO: A file is kept as it was before the agent's first edit, once.
    #[test]
    fn originals_are_kept_once() {
        let directory = tempfile::tempdir().unwrap();
        let originals = directory.path().join("originals");
        let file = directory.path().join("a.txt");
        std::fs::write(&file, b"one\r\ntwo").unwrap();
        record_original(&originals, &file).unwrap();
        std::fs::write(&file, b"changed").unwrap();
        record_original(&originals, &file).unwrap();
        let name = original_name(&file);
        assert_eq!(
            std::fs::read(originals.join(format!("{name}.orig"))).unwrap(),
            b"one\r\ntwo"
        );
        let note: serde_json::Value =
            serde_json::from_slice(&std::fs::read(originals.join(format!("{name}.json"))).unwrap())
                .unwrap();
        assert_eq!(note["state"], "file");
        assert_eq!(note["ingested"], false);
    }

    /// SOLO: The copy of a read-only file can be removed, as Solo does once
    /// it has read it.
    #[test]
    fn copies_of_read_only_files_can_be_removed() {
        let directory = tempfile::tempdir().unwrap();
        let originals = directory.path().join("originals");
        let file = directory.path().join("locked.txt");
        std::fs::write(&file, b"v0").unwrap();
        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions).unwrap();
        record_original(&originals, &file).unwrap();
        let copy = originals.join(format!("{}.orig", original_name(&file)));
        assert!(!std::fs::metadata(&copy).unwrap().permissions().readonly());
        std::fs::remove_file(&copy).unwrap();
        // Let the temporary folder go.
        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false, reason = "a test file")]
        permissions.set_readonly(false);
        std::fs::set_permissions(&file, permissions).unwrap();
    }

    /// SOLO: A file that isn't there yet is noted as absent, and one that
    /// can't be kept as skipped, so a later edit doesn't keep it as it was.
    #[test]
    fn originals_of_new_and_unkept_files_are_noted() {
        let directory = tempfile::tempdir().unwrap();
        let originals = directory.path().join("originals");
        let new_file = directory.path().join("new.txt");
        record_original(&originals, &new_file).unwrap();
        std::fs::write(&new_file, b"created").unwrap();
        record_original(&originals, &new_file).unwrap();
        let name = original_name(&new_file);
        let note: serde_json::Value =
            serde_json::from_slice(&std::fs::read(originals.join(format!("{name}.json"))).unwrap())
                .unwrap();
        assert_eq!(note["state"], "absent");
        assert!(!originals.join(format!("{name}.orig")).exists());

        let big = directory.path().join("big.bin");
        let handle = std::fs::File::create(&big).unwrap();
        handle.set_len(MAX_ORIGINAL_BYTES + 1).unwrap();
        drop(handle);
        record_original(&originals, &big).unwrap();
        let name = original_name(&big);
        let note: serde_json::Value =
            serde_json::from_slice(&std::fs::read(originals.join(format!("{name}.json"))).unwrap())
                .unwrap();
        assert_eq!(note["state"], "skipped");
        assert!(!originals.join(format!("{name}.orig")).exists());
    }

    /// SOLO: The paths of an edit tool's input, whatever the field.
    #[test]
    fn edited_paths_come_from_the_tool_input() {
        let (file, directory) = if cfg!(windows) {
            (r"C:\repo\a.rs", r"C:\repo")
        } else {
            ("/repo/a.rs", "/repo")
        };
        let input = serde_json::json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Edit",
            "cwd": directory,
            "tool_input": { "file_path": file },
        })
        .to_string();
        assert_eq!(
            edited_paths_of(&input),
            vec![std::path::PathBuf::from(file)]
        );
        let relative = serde_json::json!({
            "tool_name": "NotebookEdit",
            "cwd": directory,
            "tool_input": { "notebook_path": "n.ipynb" },
        })
        .to_string();
        assert_eq!(
            edited_paths_of(&relative),
            vec![std::path::Path::new(directory).join("n.ipynb")]
        );
        assert!(edited_paths_of("not json").is_empty());
    }

    /// SOLO: Whether a path is in a folder doesn't depend on how it's
    /// spelled, and goes by whole parts.
    #[test]
    fn paths_are_inside_folders_by_whole_parts() {
        use std::path::Path;
        // The folder itself, below it, and a sibling whose name starts the same.
        assert!(is_inside(
            Path::new("/repo/Engine"),
            Path::new("/repo/Engine")
        ));
        assert!(is_inside(
            Path::new("/repo/Engine/a.rs"),
            Path::new("/repo/Engine")
        ));
        assert!(!is_inside(
            Path::new("/repo/Engine2/a.rs"),
            Path::new("/repo/Engine")
        ));
        assert!(!is_inside(Path::new("/repo"), Path::new("/repo/Engine")));
        assert!(is_inside(
            Path::new("/repo/Engine/../Engine/a.rs"),
            Path::new("/repo/Engine")
        ));
        assert!(is_inside(
            Path::new("/repo/Engine/./a.rs"),
            Path::new("/repo/Engine/")
        ));
        assert!(!is_inside(
            Path::new("/repo/Engine/../Other/a.rs"),
            Path::new("/repo/Engine")
        ));
        // The same file is kept under one name, however it's spelled.
        assert_eq!(
            original_name(Path::new("/repo/Engine/a.rs")),
            original_name(Path::new("/repo/Other/../Engine/./a.rs"))
        );
        if cfg!(windows) {
            let inside = |path: &str, root: &str| is_inside(Path::new(path), Path::new(root));
            // Letter case, and either slash.
            assert!(inside(r"C:\Repo\ENGINE\a.rs", r"c:\repo\engine"));
            assert!(inside("C:/repo/Engine/a.rs", r"C:\repo\Engine"));
            assert!(inside(r"C:\repo\Engine\a.rs", "C:/repo/Engine/"));
            // The verbatim prefix.
            assert!(inside(r"\\?\C:\repo\Engine\a.rs", r"C:\repo\Engine"));
            assert!(inside(r"C:\repo\Engine\a.rs", r"\\?\C:\repo\Engine"));
            // Network shares, whichever way they're written.
            assert!(inside(
                r"\\server\share\dir\a.rs",
                r"\\?\UNC\server\share\dir"
            ));
            assert!(inside("//server/share/dir/a.rs", r"\\server\share\dir"));
            assert!(!inside(r"\\server\share2\dir\a.rs", r"\\server\share\dir"));
            // Dots are resolved by their text.
            assert!(inside(r"C:\repo\Engine\..\Engine\a.rs", r"C:\repo\Engine"));
            assert!(inside(r"C:\repo\Engine\.\a.rs", r"C:\repo\Engine"));
            assert!(!inside(r"C:\repo\Engine\..\Other\a.rs", r"C:\repo\Engine"));
            // Another drive.
            assert!(!inside(r"D:\repo\Engine\a.rs", r"C:\repo\Engine"));
            assert!(!inside(r"C:\repo\Engine2\a.rs", r"C:\repo\Engine"));
        }
    }
}
