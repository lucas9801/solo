//! SOLO: offering, after a restart, to continue the agent session (Claude
//! Code, Codex, ...) a terminal was running when Solo quit.
//!
//! When an agent command starts, the terminal saves it with its other state;
//! when the agent exits by itself, it's cleared. One still saved when the
//! terminal is restored was running when Solo quit, and a bar above the
//! terminal offers to type the agent's resume command.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use gpui::{AnyElement, Context, Focusable as _, Window};
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use terminal::{
    Modes,
    shell_integration::AgentHookKind,
    terminal_settings::TerminalSettings,
};
use ui::{Button, ButtonStyle, prelude::*};
use util::ResultExt as _;

use crate::{TerminalView, command_blocks::is_agent_command, persistence::TerminalDb};

/// An agent command a terminal ran, as saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AgentSession {
    pub command: String,
    pub working_directory: Option<PathBuf>,
    /// The session id the agent's hook reported, for agents that resume a
    /// session by its id (see [`RESUME_BY_ID`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// SOLO: for agents that resume by id only a session with a prompt in it
    /// ([`RESUME_AFTER_A_PROMPT`]): the session the hook last reported has
    /// none yet (just started, or after `/clear`), or Codex started with
    /// Solo's hooks hasn't reported one yet (see [`Self::hooks_known`]).
    /// Nothing to continue then: the most recent session may be another
    /// terminal's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_conversation: bool,
}

impl AgentSession {
    pub(crate) fn to_json(&self) -> Option<String> {
        serde_json::to_string(self).log_err()
    }

    pub(crate) fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).log_err()
    }

    /// SOLO: The command that continues this session, if there's one.
    pub(crate) fn resume_command(&self) -> Option<String> {
        if self.no_conversation {
            return None;
        }
        resume_command(&self.command, self.session_id.as_deref())
    }

    /// SOLO: The agent's hook reported `kind` in session `session_id`:
    /// keeps the id for agents that resume by it. Returns whether what's
    /// saved changed.
    fn session_reported(&mut self, session_id: &str, kind: AgentHookKind) -> bool {
        // A prompt was sent in it: a turn started or ended.
        let has_conversation = matches!(
            kind,
            AgentHookKind::PromptSubmitted | AgentHookKind::Stopped | AgentHookKind::BackgroundWait
        );
        self.session_followed(session_id, has_conversation)
    }

    /// SOLO: The agent's hook reported the session it started in, session
    /// `session_id`, continues one with its conversation: Claude Code's
    /// `--continue`, `/resume` or `--resume` picker, Codex's `resume` or
    /// `fork` (see `terminal::shell_integration::AGENT_RESUMED_REPORT`).
    /// Returns whether what's saved changed.
    fn session_resumed(&mut self, session_id: &str) -> bool {
        self.session_followed(session_id, true)
    }

    /// SOLO: The shell's wrapper started agent `agent` with Solo's hooks
    /// (`hooked`), or without them. Codex runs its SessionStart hook with its
    /// first turn, so with its hooks it reports nothing until a prompt is
    /// sent: until then there's nothing to continue, rather than its most
    /// recent session, which may be another terminal's. Without them (a
    /// terminal started before they were turned on, a codex of the user's
    /// own or typed by its path, which skip the wrapper, or the hooks' files
    /// gone) nothing's reported, and its most recent session it is, as
    /// before (G88). Returns whether what's saved changed.
    fn hooks_known(&mut self, agent: &str, hooked: bool) -> bool {
        let Some((_, name)) = program(&self.command) else {
            return false;
        };
        // Another agent's; a session the command resumes, or one reported,
        // is what's saved.
        if !agent.trim().eq_ignore_ascii_case(&name)
            || self.session_id.is_some()
            || self.no_conversation == hooked
        {
            return false;
        }
        if hooked && !is_wrapped_codex(&self.command) {
            return false;
        }
        self.no_conversation = hooked;
        true
    }

    /// SOLO: The agent is in session `session_id`, which `has_conversation`
    /// if a prompt is known to have been sent in it.
    fn session_followed(&mut self, session_id: &str, has_conversation: bool) -> bool {
        let Some((_, name)) = program(&self.command) else {
            return false;
        };
        if !RESUME_BY_ID.iter().any(|(agent, _)| *agent == name) {
            return false;
        }
        let after_a_prompt = RESUME_AFTER_A_PROMPT.contains(&name.as_str());
        // SOLO: it'd go into the command typed to continue: not one the agent
        // would take for an option (`--dangerously-skip-permissions`), which
        // anything run in the terminal could report. For the agents that
        // resume after a prompt the agent's now in a session that can't be
        // named, and the most recent one may be another terminal's: nothing
        // to continue rather than maybe the wrong one (G88).
        if !is_typable_session_id(&name, session_id) {
            if !after_a_prompt || (self.session_id.is_none() && self.no_conversation) {
                return false;
            }
            self.session_id = None;
            self.no_conversation = true;
            return true;
        }
        let saved = self.session_id.as_deref() == Some(session_id);
        if !after_a_prompt {
            if saved {
                return false;
            }
            self.session_id = Some(session_id.to_string());
            return true;
        }
        if has_conversation {
            if saved && !self.no_conversation {
                return false;
            }
            self.session_id = Some(session_id.to_string());
            self.no_conversation = false;
            return true;
        }
        // Another session, with no prompt known in it yet (started, cleared,
        // switched to): until one comes, nothing to continue.
        if saved || (self.session_id.is_none() && self.no_conversation) {
            return false;
        }
        self.session_id = None;
        self.no_conversation = true;
        true
    }
}

#[derive(Default)]
pub(crate) struct AgentResumeState {
    /// When the agent command this terminal saved started.
    recorded: Option<Instant>,
    /// The agent session saved for that command.
    current: Option<AgentSession>,
    /// The session from before the restart, offered until acted on.
    offer: Option<AgentSession>,
    /// SOLO: what keeps this terminal's saves in the order they were made.
    save_order: Arc<SaveOrder>,
}

/// SOLO: The order of a terminal's agent session saves: each is written on
/// a background thread, and two made one after the other (a hook's reports
/// come together) could otherwise be written the other way round, leaving
/// the earlier state saved. Each waits for the one before to be written,
/// and one made before the last written isn't written (G88).
#[derive(Default)]
struct SaveOrder {
    /// The number of saves made.
    made: AtomicU64,
    /// The number of the last save written.
    written: futures::lock::Mutex<u64>,
}

/// What resumes each built-in agent's most recent session, from each one's
/// documentation. Agents not listed get no resume button.
const RESUME_ARGUMENTS: &[(&str, &str)] = &[
    // `claude --help`: "-c, --continue  Continue the most recent conversation".
    ("claude", "--continue"),
    // Codex CLI reference: `codex resume --last` resumes the latest session
    // in the current directory.
    ("codex", "resume --last"),
    // Gemini CLI session management: `--resume` loads the most recent session.
    ("gemini", "--resume"),
    // opencode CLI: `--continue` continues the last session.
    ("opencode", "--continue"),
    // GitHub Copilot CLI: `copilot --continue` resumes the most recent session.
    ("copilot", "--continue"),
    // Cursor CLI: `resume` resumes the latest conversation.
    ("cursor-agent", "resume"),
    // aider options: `--restore-chat-history` restores the previous chat.
    ("aider", "--restore-chat-history"),
    // SOLO: Pi (docs/cli.md) and oh-my-pi: `-c, --continue`.
    ("pi", "--continue"),
    ("omp", "--continue"),
    // Kilo Code CLI (an OpenCode fork): `-c, --continue`.
    ("kilo", "--continue"),
    // Kimi Code CLI: `-c, --continue` continues the last session here.
    ("kimi", "--continue"),
    // Qwen Code (a Gemini CLI fork): `--continue`.
    ("qwen", "--continue"),
];

/// What resumes a session by its id, for the agents whose hook reports a
/// session id: with several sessions on one server, OpenCode's "most recent"
/// may be another terminal's.
const RESUME_BY_ID: &[(&str, &str)] = &[
    // OpenCode CLI (https://docs.opencode.ai/docs/cli/): `--session <id>`,
    // "Session ID to continue". OpenCode 2 documents it for `opencode mini`
    // and `opencode run` (https://opencode.ai/docs/cli/commands/).
    ("opencode", "--session"),
    // SOLO: the agents whose hooks or plugins report a session id.
    // Gemini CLI: `--resume <id>` (session management docs).
    ("gemini", "--resume"),
    // Qwen Code: `--resume <id>`.
    ("qwen", "--resume"),
    // Pi: `--session <path|id>`; oh-my-pi: `--resume <id|path>`.
    ("pi", "--session"),
    ("omp", "--resume"),
    // Kilo Code CLI: `-s <session id>` (src/cli/cmd/tui.ts).
    ("kilo", "-s"),
    // Kimi Code CLI: `-S, --session <id>`.
    ("kimi", "--session"),
    // MastraCode: `mastracode resume <thread id>`.
    ("mastracode", "resume"),
    // SOLO: with several of them in one folder, the most recent session may
    // be another terminal's.
    // Claude Code CLI reference: `--resume` resumes a session by its ID,
    // which it keeps unless `--fork-session`; its hooks' `session_id`.
    ("claude", "--resume"),
    // Codex CLI reference: `codex resume <SESSION_ID>`; its hooks'
    // `session_id`, the id in the session's file name.
    ("codex", "resume"),
    // Copilot CLI command reference: `--resume[=VALUE]`, a session ID (its
    // value only after `=`); its hooks' `session_id`, in Claude Code's
    // format (Solo's plugin names its events that way).
    ("copilot", "--resume="),
];

/// SOLO: Agents of [`RESUME_BY_ID`] whose session can be resumed by its id
/// only once a prompt was sent in it: Claude Code saves a session's
/// transcript with its messages, and reports `No conversation found with
/// session ID` for an id it has none for (sessions docs). The others' docs
/// don't say, so they're taken the same way.
const RESUME_AFTER_A_PROMPT: &[&str] = &["claude", "codex", "copilot"];

/// SOLO: The session `command` resumes by its id, for agents of
/// [`RESUME_AFTER_A_PROMPT`]: one with a prompt in it, since the agent found
/// it. Claude Code takes `--resume <id>`, `--resume=<id>` or `-r <id>`; Codex
/// `resume <id>`; Copilot CLI `--resume=<id>` (its value is optional, so
/// only after `=`). Claude Code's `--fork-session` starts another session.
fn resumed_session_id(command: &str) -> Option<String> {
    let (_, name) = program(command)?;
    let (spaced, joined): (&[&str], &[&str]) = match name.as_str() {
        "claude" => (&["--resume", "-r"], &["--resume="]),
        "codex" => (&["resume"], &[]),
        "copilot" => (&[], &["--resume="]),
        _ => return None,
    };
    let arguments: Vec<&str> = command.split_whitespace().skip(1).collect();
    if arguments.contains(&"--fork-session") {
        return None;
    }
    let id = arguments.iter().enumerate().find_map(|(ix, argument)| {
        if spaced.contains(argument) {
            arguments.get(ix + 1).copied()
        } else {
            joined.iter().find_map(|flag| argument.strip_prefix(flag))
        }
    })?;
    is_uuid(id).then(|| id.to_string())
}

/// SOLO: Whether `id` is a UUID as the agents write them, 8-4-4-4-12 hex
/// digits, and nothing more (G88).
fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(ix, byte)| {
            if matches!(ix, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// SOLO: Whether the session id agent `name`'s hook reported can go into the
/// command that resumes it: for the agents of [`RESUME_AFTER_A_PROMPT`] a
/// UUID, as their ids are; for the others one of their ids that a program
/// wouldn't take for an option (no leading `-` or `+`) (G88).
fn is_typable_session_id(name: &str, id: &str) -> bool {
    if RESUME_AFTER_A_PROMPT.contains(&name) {
        is_uuid(id)
    } else {
        terminal::shell_integration::is_session_id(id) && !id.starts_with(['-', '+'])
    }
}

/// SOLO: Whether `command` runs Codex through the shell's wrapper that gives
/// it Solo's hooks: it's typed by its name only (a path, or `codex.exe`,
/// skips the wrapper).
fn is_wrapped_codex(command: &str) -> bool {
    program(command)
        .is_some_and(|(program, _)| program.eq_ignore_ascii_case("codex"))
}

/// The program of `command` as typed, and its name, lowercase.
fn program(command: &str) -> Option<(&str, String)> {
    let program = command.split_whitespace().next()?;
    let name = std::path::Path::new(program.trim_matches(['"', '\'']))
        .file_stem()?
        .to_string_lossy()
        .to_lowercase();
    Some((program, name))
}

/// SOLO: whether `program` is only a name or path, maybe quoted, with nothing
/// a shell would take for more (`x\claude.x;calc`), since it goes into the
/// command offered to resume the session (R3 L-S6).
fn is_plain_program(program: &str) -> bool {
    let bare = ['"', '\'']
        .into_iter()
        .find_map(|quote| {
            program
                .strip_prefix(quote)
                .and_then(|rest| rest.strip_suffix(quote))
        })
        .unwrap_or(program);
    !bare.is_empty()
        && bare.chars().all(|c| {
            c.is_alphanumeric() || matches!(c, '\\' | '/' | ':' | '.' | '-' | '_' | '~' | '@' | '+')
        })
}

/// The agent's name as shown, from its command.
pub(crate) fn agent_display_name(command: &str) -> String {
    program(command)
        .map(|(_, name)| name)
        .unwrap_or_else(|| command.trim().to_string())
}

/// The command that continues the session of the agent `command` ran: the
/// one with `session_id` if the agent resumes by id, else its most recent
/// one. It uses the same program (so a full path or a wrapper name still
/// works).
pub(crate) fn resume_command(command: &str, session_id: Option<&str>) -> Option<String> {
    let (program, name) = program(command)?;
    if !is_plain_program(program) {
        return None;
    }
    // SOLO: an id that can't be typed safely (see `is_typable_session_id`):
    // for the agents that resume after a prompt, nothing to continue rather
    // than the most recent session, which may be another terminal's (G88).
    if let Some(id) = session_id
        && !is_typable_session_id(&name, id)
        && RESUME_AFTER_A_PROMPT.contains(&name.as_str())
    {
        return None;
    }
    let by_id = session_id
        .filter(|id| is_typable_session_id(&name, id))
        .and_then(|id| {
            RESUME_BY_ID
                .iter()
                .find(|(agent, _)| *agent == name)
                .map(|(_, flag)| {
                    // SOLO: a flag whose value is optional takes it after `=`.
                    let separator = if flag.ends_with('=') { "" } else { " " };
                    format!("{program} {flag}{separator}{id}")
                })
        });
    if by_id.is_some() {
        return by_id;
    }
    RESUME_ARGUMENTS
        .iter()
        .find(|(agent, _)| *agent == name)
        .map(|(_, arguments)| format!("{program} {arguments}"))
}

impl TerminalView {
    /// A command started: saves it if it's an agent, to offer continuing it
    /// should Solo quit while it runs.
    pub(crate) fn record_agent_session(&mut self, cx: &mut Context<Self>) {
        let settings = TerminalSettings::get_global(cx);
        let extra = &settings.agent_commands;
        let terminal = self.terminal.read(cx);
        if terminal.task().is_some() {
            return;
        }
        let Some(block) = terminal
            .shell_integration()
            .blocks()
            .last()
            .filter(|block| block.is_running() && block.started_at.is_some())
        else {
            return;
        };
        let Some(command) = block
            .command
            .as_deref()
            .filter(|command| is_agent_command(command, extra))
        else {
            return;
        };
        if self.agent_resume.recorded == block.started_at {
            return;
        }
        let session = AgentSession {
            command: command.trim().to_string(),
            working_directory: block
                .working_directory
                .clone()
                .or_else(|| terminal.working_directory()),
            // SOLO: resuming one by its id, that one until another's
            // reported.
            session_id: resumed_session_id(command),
            // SOLO: Codex with Solo's hooks: once its wrapper says so (see
            // `AgentSession::hooks_known`).
            no_conversation: false,
        };
        self.agent_resume.recorded = block.started_at;
        self.agent_resume.current = Some(session.clone());
        // Started again by hand: nothing left to offer.
        if self.agent_resume.offer.take().is_some() {
            cx.notify();
        }
        self.save_agent_session(Some(session), cx);
    }

    /// A command finished: if it was the saved agent, it exited by itself
    /// and there's nothing to continue.
    /// SOLO: the agent saved for the terminal it was restored from runs on
    /// in the host it connected to again: it tells which program under the
    /// shell is the agent (see `reconnected_agent`), and stays saved for
    /// this terminal, so that after another restart it does again.
    pub(crate) fn keep_reconnected_agent_session(
        &mut self,
        session: AgentSession,
        cx: &mut Context<Self>,
    ) {
        self.reconnected_agent_hint = Some(session.command.clone());
        self.agent_resume.current = Some(session.clone());
        self.save_agent_session(Some(session), cx);
    }

    /// SOLO: what ran when the terminal connected again to its host ended
    /// (or its shell showed a prompt): its agent is no longer saved.
    pub(crate) fn forget_reconnected_agent_session(&mut self, cx: &mut Context<Self>) {
        if self.reconnected_agent_hint.is_none()
            || self.terminal.read(cx).reconnected_program_running()
        {
            return;
        }
        self.reconnected_agent_hint = None;
        if self.agent_resume.recorded.is_none() {
            self.agent_resume.current = None;
            self.save_agent_session(None, cx);
        }
    }

    pub(crate) fn clear_finished_agent_session(&mut self, cx: &mut Context<Self>) {
        let Some(recorded) = self.agent_resume.recorded else {
            return;
        };
        let still_running = self
            .terminal
            .read(cx)
            .shell_integration()
            .blocks()
            .iter()
            .rev()
            .find(|block| block.started_at == Some(recorded))
            .is_some_and(|block| block.is_running());
        if still_running {
            return;
        }
        self.agent_resume.recorded = None;
        self.agent_resume.current = None;
        self.save_agent_session(None, cx);
    }

    /// The running agent's hook reported its session: saved with the agent
    /// command, for agents that resume a session by its id.
    /// SOLO: `kind` tells whether a prompt was sent in it (see
    /// [`RESUME_AFTER_A_PROMPT`]).
    pub(crate) fn agent_resume_session_reported(
        &mut self,
        session_id: &str,
        kind: AgentHookKind,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.agent_resume.current.as_mut() else {
            return;
        };
        if !session.session_reported(session_id, kind) {
            return;
        }
        let session = session.clone();
        self.save_agent_session(Some(session), cx);
    }

    /// SOLO: The running agent's hook reported the session it started in
    /// continues one, with its conversation (G88).
    pub(crate) fn agent_resume_session_resumed(
        &mut self,
        session_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.agent_resume.current.as_mut() else {
            return;
        };
        if !session.session_resumed(session_id) {
            return;
        }
        let session = session.clone();
        self.save_agent_session(Some(session), cx);
    }

    /// SOLO: The shell's wrapper started agent `agent` with Solo's hooks
    /// (`hooked`), or without them (G88).
    pub(crate) fn agent_resume_hooks_known(
        &mut self,
        agent: &str,
        hooked: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.agent_resume.current.as_mut() else {
            return;
        };
        if !session.hooks_known(agent, hooked) {
            return;
        }
        let session = session.clone();
        self.save_agent_session(Some(session), cx);
    }

    /// Offers to continue `session`, saved before the restart, and keeps it
    /// saved under this terminal until it's acted on.
    pub(crate) fn offer_agent_session(&mut self, session: AgentSession, cx: &mut Context<Self>) {
        self.save_agent_session(Some(session.clone()), cx);
        self.agent_resume.offer = Some(session);
        cx.notify();
    }

    fn save_agent_session(&self, session: Option<AgentSession>, cx: &mut Context<Self>) {
        let Some(workspace_id) = self.workspace_id else {
            return;
        };
        let item_id = cx.entity_id().as_u64();
        let json = session.and_then(|session| session.to_json());
        let db = TerminalDb::global(cx);
        // SOLO: in the order made (see `SaveOrder`).
        let order = self.agent_resume.save_order.clone();
        let save = order.made.fetch_add(1, Ordering::SeqCst) + 1;
        cx.background_spawn(async move {
            let mut written = order.written.lock().await;
            if *written > save {
                return;
            }
            db.save_agent_session(item_id, workspace_id, json)
                .await
                .log_err();
            *written = save;
        })
        .detach();
    }

    fn continue_agent_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(command) =
            self.agent_resume.offer.take().and_then(|session| session.resume_command())
        else {
            return;
        };
        cx.notify();
        let terminal = self.terminal.read(cx);
        let at_prompt = !terminal
            .shell_integration()
            .blocks()
            .last()
            .is_some_and(|block| block.is_running())
            && !terminal.last_content.mode.contains(Modes::ALT_SCREEN);
        // At the prompt typing goes to the input editor, when it shows.
        if let Some(input) = self
            .input
            .clone()
            .filter(|_| at_prompt && TerminalSettings::get_global(cx).input_editor)
        {
            let editor = input.read(cx).editor().clone();
            editor.update(cx, |editor, cx| {
                editor.set_text(command, window, cx);
                editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
            });
            window.focus(&editor.focus_handle(cx), cx);
        } else {
            // Typed, not run: the user presses Enter.
            self.terminal
                .update(cx, |terminal, _| terminal.input(command.into_bytes()));
            window.focus(&self.focus_handle, cx);
        }
    }

    fn dismiss_agent_session(&mut self, cx: &mut Context<Self>) {
        if self.agent_resume.offer.take().is_some() {
            self.save_agent_session(None, cx);
            cx.notify();
        }
    }

    /// The bar above the terminal offering to continue the session.
    pub(crate) fn render_agent_resume_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.agent_resume.offer.as_ref()?;
        let name = agent_display_name(&session.command);
        let can_continue = session.resume_command().is_some();
        let text = if util::i18n::is_chinese() {
            format!("上次在这里运行过 {name}")
        } else {
            format!("{name} was running here last time")
        };
        Some(
            h_flex()
                .id("agent-resume-bar")
                .w_full()
                .flex_none()
                .gap_2()
                .px_2()
                .py_1()
                .bg(cx.theme().colors().editor_subheader_background)
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Icon::new(IconName::HistoryRerun)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(Label::new(text).size(LabelSize::Small).truncate())
                .child(div().flex_1())
                .when(can_continue, |bar| {
                    bar.child(
                        Button::new(
                            "continue-agent-session",
                            util::i18n::tr("Continue Session", "继续会话"),
                        )
                        .style(ButtonStyle::Filled)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.continue_agent_session(window, cx)
                        })),
                    )
                })
                .child(
                    Button::new("dismiss-agent-session", util::i18n::tr("Dismiss", "忽略"))
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_agent_session(cx))),
                )
                .into_any_element(),
        )
    }
}

/// Reads the agent session saved for a terminal, if any.
pub(crate) fn saved_agent_session(
    db: &TerminalDb,
    item_id: workspace::ItemId,
    workspace_id: workspace::WorkspaceId,
) -> Option<AgentSession> {
    db.get_agent_session(item_id, workspace_id)
        .log_err()
        .flatten()
        // Reads as empty when nothing is saved.
        .filter(|json| !json.trim().is_empty())
        .as_deref()
        .and_then(AgentSession::from_json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resume_command() {
        assert_eq!(
            resume_command("claude", None).as_deref(),
            Some("claude --continue")
        );
        assert_eq!(
            resume_command("claude --model opus", None).as_deref(),
            Some("claude --continue")
        );
        assert_eq!(
            resume_command(r"C:\tools\Claude.exe", None).as_deref(),
            Some(r"C:\tools\Claude.exe --continue")
        );
        assert_eq!(
            resume_command("codex", None).as_deref(),
            Some("codex resume --last")
        );
        assert_eq!(
            resume_command("gemini", None).as_deref(),
            Some("gemini --resume")
        );
        assert_eq!(
            resume_command("cursor-agent", None).as_deref(),
            Some("cursor-agent resume")
        );
        assert_eq!(
            resume_command("qwen", None).as_deref(),
            Some("qwen --continue")
        );
        assert_eq!(
            resume_command("omp", None).as_deref(),
            Some("omp --continue")
        );
        // Not confirmed in their documentation.
        assert_eq!(resume_command("mastracode", None), None);
        assert_eq!(resume_command("amp", None), None);
        assert_eq!(resume_command("my-agent", None), None);
        assert_eq!(resume_command("", None), None);
    }

    /// A saved command whose program carries more than a path isn't offered
    /// to resume (R3 L-S6).
    #[test]
    fn test_resume_command_needs_a_plain_program() {
        assert_eq!(resume_command(r"x\claude.x;calc", None), None);
        assert_eq!(resume_command("claude&calc", None), None);
        assert_eq!(resume_command("$(calc)/claude", None), None);
        assert_eq!(resume_command("claude|calc", None), None);
        assert_eq!(
            resume_command(r#""C:\tools\claude.exe""#, None).as_deref(),
            Some(r#""C:\tools\claude.exe" --continue"#)
        );
        assert_eq!(
            resume_command("~/.local/bin/claude", None).as_deref(),
            Some("~/.local/bin/claude --continue")
        );
    }

    #[test]
    fn test_resume_command_by_session_id() {
        assert_eq!(
            resume_command("opencode", Some("ses_4f2a1cB9")).as_deref(),
            Some("opencode --session ses_4f2a1cB9")
        );
        assert_eq!(
            resume_command(r"C:\tools\opencode.cmd --model x", Some("ses_1")).as_deref(),
            Some(r"C:\tools\opencode.cmd --session ses_1")
        );
        // No id yet, or one that isn't: the most recent session.
        assert_eq!(
            resume_command("opencode", None).as_deref(),
            Some("opencode --continue")
        );
        assert_eq!(
            resume_command("opencode", Some("ses_1; rm -rf /")).as_deref(),
            Some("opencode --continue")
        );
        // SOLO: the agents added with their hooks and plugins.
        for (command, expected) in [
            ("gemini", "gemini --resume 0f6ed4b2-755b"),
            ("pi", "pi --session 0f6ed4b2-755b"),
            ("omp", "omp --resume 0f6ed4b2-755b"),
            ("kilo", "kilo -s 0f6ed4b2-755b"),
            ("kimi", "kimi --session 0f6ed4b2-755b"),
            ("mastracode", "mastracode resume 0f6ed4b2-755b"),
        ] {
            assert_eq!(
                resume_command(command, Some("0f6ed4b2-755b")).as_deref(),
                Some(expected)
            );
        }
        // SOLO: Claude Code, Codex and Copilot CLI by their hooks' id (G88),
        // also with a full or quoted path and other arguments.
        let id = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        for (command, expected) in [
            ("claude", format!("claude --resume {id}")),
            ("claude --model opus", format!("claude --resume {id}")),
            (
                r#""C:\tools\claude.exe" --continue"#,
                format!(r#""C:\tools\claude.exe" --resume {id}"#),
            ),
            ("codex", format!("codex resume {id}")),
            (r"C:\tools\codex.cmd -m o4", format!(r"C:\tools\codex.cmd resume {id}")),
            ("copilot", format!("copilot --resume={id}")),
        ] {
            assert_eq!(
                resume_command(command, Some(id)).as_deref(),
                Some(expected.as_str()),
                "{command}"
            );
        }
        // No id: the most recent session.
        assert_eq!(
            resume_command("claude", None).as_deref(),
            Some("claude --continue")
        );
        // One that isn't a UUID: nothing, not the most recent session,
        // which may be another terminal's.
        assert_eq!(resume_command("claude", Some("x; calc")), None);
        assert_eq!(resume_command("codex", Some("")), None);
        assert_eq!(resume_command("copilot", Some("a b")), None);
        // Still not one a shell would take for more.
        assert_eq!(resume_command("claude&calc", Some(id)), None);
        // Agents that resume by id only when listed.
        assert_eq!(
            resume_command("cursor-agent", Some(id)).as_deref(),
            Some("cursor-agent resume")
        );
    }

    fn hook_reports(command: &str, reports: &[(AgentHookKind, &str)]) -> AgentSession {
        let mut session = AgentSession {
            command: command.into(),
            working_directory: None,
            session_id: resumed_session_id(command),
            no_conversation: false,
        };
        for (kind, id) in reports {
            session.session_reported(id, *kind);
        }
        session
    }

    /// SOLO: Claude Code, Codex and Copilot CLI resume by id a session a
    /// prompt was sent in, and follow the session as it changes; one with no
    /// prompt yet has nothing to continue, not the most recent session (G88).
    #[test]
    fn test_resume_by_id_after_a_prompt() {
        use AgentHookKind::*;
        let a = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        let b = "7c5dcf5d-1111-4e18-8bd1-f60252548036";
        fn resumes(command: &str, reports: &[(AgentHookKind, &str)]) -> Option<String> {
            hook_reports(command, reports).resume_command()
        }
        // Started, nothing sent.
        assert_eq!(resumes("claude", &[(SessionStarted, a)]), None);
        assert_eq!(resumes("codex", &[(SessionStarted, a)]), None);
        assert_eq!(resumes("copilot", &[(SessionStarted, a)]), None);
        // Waiting a while, or asked for something, doesn't make one.
        assert_eq!(
            resumes("claude", &[(SessionStarted, a), (Idle, a), (NeedsInput, a)]),
            None
        );
        // A prompt sent, or a turn ended.
        assert_eq!(
            resumes("claude", &[(SessionStarted, a), (PromptSubmitted, a)]).as_deref(),
            Some(format!("claude --resume {a}").as_str())
        );
        assert_eq!(
            resumes("codex", &[(SessionStarted, a), (Stopped, a)]).as_deref(),
            Some(format!("codex resume {a}").as_str())
        );
        assert_eq!(
            resumes("claude", &[(BackgroundWait, a)]).as_deref(),
            Some(format!("claude --resume {a}").as_str())
        );
        // `/clear` (or Codex's new session): the new one, once it has a prompt.
        let cleared = [(PromptSubmitted, a), (Stopped, a), (SessionStarted, b)];
        assert_eq!(resumes("claude", &cleared), None);
        assert_eq!(
            resumes("claude", &[&cleared[..], &[(PromptSubmitted, b)]].concat()).as_deref(),
            Some(format!("claude --resume {b}").as_str())
        );
        // Its turn's later reports don't change it.
        assert_eq!(
            resumes(
                "claude",
                &[(PromptSubmitted, a), (Stopped, a), (Idle, a), (SessionStarted, a)]
            )
            .as_deref(),
            Some(format!("claude --resume {a}").as_str())
        );
        // No report at all (hooks off), or saved before ids were: the most
        // recent session, as before.
        assert_eq!(
            resumes("claude", &[]).as_deref(),
            Some("claude --continue")
        );
        assert_eq!(
            AgentSession::from_json(r#"{"command":"codex","working_directory":null}"#)
                .and_then(|session| session.resume_command())
                .as_deref(),
            Some("codex resume --last")
        );
        // The other agents keep the id they report, as before.
        assert_eq!(
            resumes("opencode", &[(SessionStarted, "ses_1")]).as_deref(),
            Some("opencode --session ses_1")
        );
        // Agents that don't resume by id: what they report isn't kept.
        let session = hook_reports("cursor-agent", &[(PromptSubmitted, a)]);
        assert_eq!(session.session_id, None);
        assert_eq!(session.resume_command().as_deref(), Some("cursor-agent resume"));
    }

    /// SOLO: a session resumed by its id has a prompt in it, so it's offered
    /// again before a new prompt (G88).
    #[test]
    fn test_resumed_session_id() {
        use AgentHookKind::*;
        let a = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        assert_eq!(
            resumed_session_id(&format!("claude --resume {a}")).as_deref(),
            Some(a)
        );
        assert_eq!(
            resumed_session_id(&format!(r#""C:\x\claude.exe" --model opus --resume {a}"#))
                .as_deref(),
            Some(a)
        );
        assert_eq!(
            resumed_session_id(&format!("codex resume {a}")).as_deref(),
            Some(a)
        );
        assert_eq!(
            resumed_session_id(&format!("copilot --resume={a}")).as_deref(),
            Some(a)
        );
        // Claude Code's other ways to write it.
        assert_eq!(
            resumed_session_id(&format!("claude -r {a}")).as_deref(),
            Some(a)
        );
        assert_eq!(
            resumed_session_id(&format!("claude --model opus --resume={a}")).as_deref(),
            Some(a)
        );
        // Another session, or not an id.
        assert_eq!(
            resumed_session_id(&format!("claude --resume {a} --fork-session")),
            None
        );
        assert_eq!(resumed_session_id("claude --resume auth-refactor"), None);
        assert_eq!(resumed_session_id("claude -r"), None);
        assert_eq!(resumed_session_id("claude --resume --model opus"), None);
        assert_eq!(resumed_session_id("claude --continue"), None);
        assert_eq!(resumed_session_id("codex resume --last"), None);
        assert_eq!(resumed_session_id(&format!("copilot --resume {a}")), None);
        assert_eq!(resumed_session_id("opencode --session ses_1"), None);
        assert_eq!(resumed_session_id(""), None);
        // Its SessionStart names the same session: still offered.
        assert_eq!(
            hook_reports(&format!("claude --resume {a}"), &[(SessionStarted, a)])
                .resume_command()
                .as_deref(),
            Some(format!("claude --resume {a}").as_str())
        );
    }

    /// SOLO: a session the agent continued (`--continue`, `/resume`, the
    /// `--resume` picker, `codex resume`) has a prompt in it: offered by its
    /// id before a new prompt; a new or cleared one isn't (G88).
    #[test]
    fn test_resumed_session_is_offered() {
        use AgentHookKind::*;
        let a = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        let b = "7c5dcf5d-1111-4e18-8bd1-f60252548036";
        let mut session = hook_reports("claude --continue", &[(SessionStarted, a)]);
        assert_eq!(session.resume_command(), None);
        session.session_resumed(a);
        assert_eq!(
            session.resume_command().as_deref(),
            Some(format!("claude --resume {a}").as_str())
        );
        // `/resume` to another one.
        session.session_reported(b, SessionStarted);
        session.session_resumed(b);
        assert_eq!(
            session.resume_command().as_deref(),
            Some(format!("claude --resume {b}").as_str())
        );
        // Then `/clear`: a new one, nothing in it yet.
        session.session_reported(a, SessionStarted);
        assert_eq!(session.resume_command(), None);
        let mut session = hook_reports("codex resume", &[]);
        session.session_reported(a, SessionStarted);
        session.session_resumed(a);
        session.session_reported(a, PromptSubmitted);
        assert_eq!(
            session.resume_command().as_deref(),
            Some(format!("codex resume {a}").as_str())
        );
    }

    /// SOLO: an id that a program would take for an option, which anything
    /// run in the terminal can report (`solo-agent-hook report --session`),
    /// never goes into the command typed to continue (G88).
    #[test]
    fn test_reported_options_are_not_typed() {
        use AgentHookKind::*;
        let a = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        let plus = "+f6ed4b2-755b-4e18-8bd1-f60252548036";
        for (command, id) in [
            ("claude", "--dangerously-skip-permissions"),
            ("codex", "--dangerously-bypass-approvals-and-sandbox"),
            ("copilot", "--allow-all-tools"),
            ("claude", plus),
        ] {
            // Reported alone, after a real session, or as resumed: nothing
            // to continue, not the most recent session.
            for reports in [
                vec![(PromptSubmitted, id)],
                vec![(PromptSubmitted, a), (Stopped, a), (PromptSubmitted, id)],
            ] {
                let session = hook_reports(command, &reports);
                assert_eq!(session.resume_command(), None, "{command} {id}");
            }
            let mut session = hook_reports(command, &[]);
            session.session_resumed(id);
            assert_eq!(session.resume_command(), None, "{command} {id}");
            // Saved by an earlier build.
            assert_eq!(resume_command(command, Some(id)), None, "{command} {id}");
        }
        assert_eq!(resumed_session_id(&format!("claude --resume {plus}")), None);
        assert_eq!(resumed_session_id("claude --resume --dangerously-skip-permissions"), None);
        // The other agents' ids: never one starting `-` or `+`; their most
        // recent session, as for any id that isn't one.
        for id in ["--yolo", "-x", "+1"] {
            let session = hook_reports("opencode", &[(PromptSubmitted, id)]);
            assert_eq!(session.session_id, None, "{id}");
            assert_eq!(
                resume_command("opencode", Some(id)).as_deref(),
                Some("opencode --continue")
            );
            assert_eq!(
                resume_command("gemini", Some(id)).as_deref(),
                Some("gemini --resume")
            );
        }
        assert_eq!(
            hook_reports("opencode", &[(PromptSubmitted, "ses_1-x")])
                .resume_command()
                .as_deref(),
            Some("opencode --session ses_1-x")
        );
    }

    /// SOLO: Codex started with Solo's hooks has nothing to continue until
    /// it reports a session with a prompt in it; without them, its most
    /// recent session (G88).
    #[test]
    fn test_codex_hooks_known() {
        let session = |command: &str| hook_reports(command, &[]);
        let d = "4d5e6f70-755b-4e18-8bd1-f60252548036";
        // No wrapper said it has them.
        assert_eq!(
            session("codex").resume_command().as_deref(),
            Some("codex resume --last")
        );
        let mut codex = session("codex");
        assert!(codex.hooks_known("codex", true));
        assert_eq!(codex.resume_command(), None);
        assert!(!codex.hooks_known("codex", true));
        // Then its first prompt.
        let mut prompted = codex.clone();
        prompted.session_reported(d, AgentHookKind::PromptSubmitted);
        assert_eq!(
            prompted.resume_command(),
            Some(format!("codex resume {d}"))
        );
        assert!(!prompted.hooks_known("codex", false));
        // The hooks' files gone.
        assert!(codex.hooks_known("codex", false));
        assert_eq!(
            codex.resume_command().as_deref(),
            Some("codex resume --last")
        );
        // Typed by its path, it skips the wrapper.
        let mut path = session(r"C:\tools\codex.cmd");
        assert!(!path.hooks_known("codex", true));
        assert_eq!(
            path.resume_command().as_deref(),
            Some(r"C:\tools\codex.cmd resume --last")
        );
        // Another agent's.
        assert!(!session("claude").hooks_known("codex", true));
        // Resuming a session by its id: that one.
        let mut resuming = session(&format!("codex resume {d}"));
        assert!(!resuming.hooks_known("codex", true));
        assert_eq!(
            resuming.resume_command(),
            Some(format!("codex resume {d}"))
        );
    }

    #[test]
    fn test_agent_session_json() {
        let session = AgentSession {
            command: "claude --model opus".into(),
            working_directory: Some(PathBuf::from("/work/project")),
            session_id: None,
            no_conversation: false,
        };
        let json = session.to_json().expect("serializes");
        assert!(!json.contains("session_id"), "{json}");
        assert!(!json.contains("no_conversation"), "{json}");
        assert_eq!(AgentSession::from_json(&json), Some(session));
        assert_eq!(AgentSession::from_json("not json"), None);
        let session = AgentSession {
            command: "opencode".into(),
            working_directory: None,
            session_id: Some("ses_4f2a1cB9".into()),
            no_conversation: false,
        };
        let json = session.to_json().expect("serializes");
        assert_eq!(AgentSession::from_json(&json), Some(session));
        // SOLO: a session with no prompt yet stays one after a restart.
        let session = AgentSession {
            command: "claude".into(),
            working_directory: None,
            session_id: None,
            no_conversation: true,
        };
        let json = session.to_json().expect("serializes");
        let read = AgentSession::from_json(&json).expect("reads");
        assert_eq!(read, session);
        assert_eq!(read.resume_command(), None);
        // Saved before session ids were.
        assert_eq!(
            AgentSession::from_json(r#"{"command":"opencode","working_directory":null}"#)
                .and_then(|session| session.session_id),
            None
        );
    }

    #[gpui::test]
    async fn test_saved_agent_session_round_trip() {
        let db =
            TerminalDb::open_test_db_with_workspaces("test_saved_agent_session_round_trip").await;
        // The terminal's workspace isn't what's tested.
        db.write(|connection| connection.exec("PRAGMA foreign_keys = OFF")?())
            .await
            .expect("turns off foreign keys");
        let workspace_id = workspace::WorkspaceId::from_i64(1);
        let item_id = 7;
        assert_eq!(saved_agent_session(&db, item_id, workspace_id), None);

        let session = AgentSession {
            command: "claude".into(),
            working_directory: Some(PathBuf::from("/work/project")),
            session_id: None,
            no_conversation: false,
        };
        db.save_agent_session(item_id, workspace_id, session.to_json())
            .await
            .expect("saves");
        assert_eq!(
            saved_agent_session(&db, item_id, workspace_id),
            Some(session.clone())
        );

        // Saving the terminal's other state keeps it.
        db.save_working_directory(item_id, workspace_id, PathBuf::from("/work"))
            .await
            .expect("saves");
        db.save_custom_title(item_id, workspace_id, Some("agent".into()))
            .await
            .expect("saves");
        assert_eq!(
            saved_agent_session(&db, item_id, workspace_id),
            Some(session)
        );
        // A terminal saved before agents were has nothing to offer.
        db.save_custom_title(8, workspace_id, None)
            .await
            .expect("saves");
        assert_eq!(saved_agent_session(&db, 8, workspace_id), None);

        db.save_agent_session(item_id, workspace_id, None)
            .await
            .expect("clears");
        assert_eq!(saved_agent_session(&db, item_id, workspace_id), None);
    }

    /// SOLO: What an agent's hook writes for a hook event.
    fn agent_report(kind: &str, order: u64, session: &str, agent: &str) -> String {
        format!("\x1b]6973;agent;nonce=n;{kind};{order};{session};{agent}\x07")
    }

    /// SOLO: What the shell's Codex wrapper writes when it starts Codex with
    /// Solo's hooks, and what a wrapper writes when it starts an agent
    /// without them.
    const CODEX_HOOKED: &str = "\x1b]6973;agent;nonce=n;hooked;codex\x07";
    const CODEX_NO_HOOKS: &str = "\x1b]6973;agent;nonce=n;no-hooks;codex\x07";

    /// SOLO: Runs each agent command of `agents` in a terminal of an
    /// integrated shell, with what's written to the terminal while it runs
    /// (each a write of its own), then continues the session saved for each
    /// in another terminal, as after a restart: what each one typed.
    async fn continue_after_restart(
        agents: &[(&str, Vec<String>)],
        codex_hooks: bool,
        cx: &mut gpui::TestAppContext,
    ) -> Vec<String> {
        use crate::tests::{add_display_only_terminal, init_test_with_window};
        use gpui::{Entity, UpdateGlobal as _, VisualTestContext};
        use settings::SettingsStore;
        use terminal::Terminal;

        fn write(terminal: &Entity<Terminal>, bytes: &[u8], cx: &mut VisualTestContext) {
            terminal.update(cx, |terminal, cx| terminal.write_raw_output(bytes, cx));
            cx.run_until_parked();
        }

        cx.executor().allow_parking();
        let (project, _workspace, window) = init_test_with_window(cx).await;
        let db = cx.update(|cx| TerminalDb::global(cx));
        let workspace_id = db.test_workspace().await.unwrap();
        // Before the restart, and after it.
        let mut before = Vec::new();
        let mut after = Vec::new();
        for _ in agents {
            let (_, terminal, view) = add_display_only_terminal(&project, window, false, false, cx);
            before.push((terminal, view));
            let (_, terminal, view) = add_display_only_terminal(&project, window, false, false, cx);
            after.push((terminal, view));
        }
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let terminal = settings.terminal.get_or_insert_default();
                    // Typed into the terminal rather than its input editor.
                    terminal.input_editor = Some(false);
                    terminal.codex_hooks = Some(codex_hooks);
                });
            })
        });
        for ((terminal, view), (agent, _)) in before.iter().zip(agents) {
            terminal.update(cx, |terminal, _| terminal.set_shell_nonce("n"));
            view.update(cx, |view, _| view.workspace_id = Some(workspace_id));
            write(terminal, b"\x1b]133;A\x07$ \x1b]133;B\x07", cx);
            // `OSC 633 ; E` doubles a backslash.
            let escaped = agent.replace('\\', "\\\\");
            let run = format!("{agent}\r\n\x1b]633;E;{escaped};n\x07\x1b]133;C\x07");
            write(terminal, run.as_bytes(), cx);
        }
        for ((terminal, _), (_, output)) in before.iter().zip(agents) {
            for bytes in output {
                write(terminal, bytes.as_bytes(), cx);
            }
        }
        cx.run_until_parked();

        let mut typed = Vec::new();
        for ((before, after), (agent, _)) in before.iter().zip(&after).zip(agents) {
            let item_id = before.1.entity_id().as_u64();
            let saved =
                saved_agent_session(&db, item_id, workspace_id).expect("the agent is saved");
            let (terminal, view) = after;
            view.update(cx, |view, cx| {
                view.workspace_id = Some(workspace_id);
                view.offer_agent_session(saved, cx);
                assert!(view.render_agent_resume_bar(cx).is_some(), "{agent}");
            });
            view.update_in(cx, |view, window, cx| {
                view.continue_agent_session(window, cx)
            });
            let input: Vec<String> = terminal
                .update(cx, |terminal, _| terminal.take_input_log())
                .into_iter()
                .map(|input| String::from_utf8_lossy(&input).into_owned())
                .collect();
            typed.push(input.concat());
        }
        typed
    }

    /// SOLO: Claude Code and Codex terminals in one folder, Solo restarted:
    /// "Continue Session" types in each the session its hooks reported,
    /// not the folder's most recent one; one where nothing was sent has
    /// nothing to continue (G88).
    #[gpui::test]
    async fn test_each_terminal_continues_its_own_session(cx: &mut gpui::TestAppContext) {
        let a = "0f6ed4b2-755b-4e18-8bd1-f60252548036";
        let b = "1a2b3c4d-755b-4e18-8bd1-f60252548036";
        let b2 = "2b3c4d5e-755b-4e18-8bd1-f60252548036";
        let c = "3c4d5e6f-755b-4e18-8bd1-f60252548036";
        let d = "4d5e6f70-755b-4e18-8bd1-f60252548036";
        let e = "5e6f7081-755b-4e18-8bd1-f60252548036";
        let agents = [
            // A: a prompt, its turn ended.
            (
                "claude",
                vec![
                    agent_report("start", 1, a, ""),
                    agent_report("prompt", 2, a, ""),
                    agent_report("stop", 3, a, ""),
                ],
            ),
            // B: a prompt, then `/clear` and a prompt in the new session.
            (
                "claude",
                vec![
                    agent_report("start", 1, b, ""),
                    agent_report("prompt", 2, b, ""),
                    agent_report("stop", 3, b, ""),
                    agent_report("start", 4, b2, ""),
                    agent_report("prompt", 5, b2, ""),
                ],
            ),
            // C: started, nothing sent.
            ("claude", vec![agent_report("start", 1, c, "")]),
            // Codex with Solo's hooks: a prompt.
            (
                "codex",
                vec![
                    CODEX_HOOKED.to_string(),
                    agent_report("start", 1, d, "codex"),
                    agent_report("prompt", 2, d, "codex"),
                ],
            ),
            // Codex with Solo's hooks, nothing sent: it reports nothing
            // before its first turn.
            ("codex", vec![CODEX_HOOKED.to_string()]),
            // `claude --continue`: the session it continued.
            (
                "claude --continue",
                vec![
                    agent_report("resumed", 1, e, ""),
                    agent_report("start", 1, e, ""),
                ],
            ),
            // An option reported as the session id, after a real session.
            (
                "claude",
                vec![
                    agent_report("start", 1, a, ""),
                    agent_report("prompt", 2, a, ""),
                    agent_report("prompt", 3, "--dangerously-skip-permissions", ""),
                ],
            ),
        ];
        let typed = continue_after_restart(&agents, true, cx).await;
        assert_eq!(
            typed,
            [
                format!("claude --resume {a}"),
                format!("claude --resume {b2}"),
                String::new(),
                format!("codex resume {d}"),
                String::new(),
                format!("claude --resume {e}"),
                String::new(),
            ]
        );
    }

    /// SOLO: Codex without Solo's hooks reports nothing: its most recent
    /// session is continued, as before. Its hooks turned on after the
    /// terminal started (the shell has no wrapper giving them), a codex of
    /// the user's own (the wrapper stays out) or one typed by its path
    /// (which skips it): no wrapper says it has them (G88).
    #[gpui::test]
    async fn test_codex_without_its_hooks_continues_the_latest(cx: &mut gpui::TestAppContext) {
        let codex = r"C:\tools\codex.cmd";
        let agents = [
            ("codex", Vec::new()),
            // Whatever said it has them.
            (codex, vec![CODEX_HOOKED.to_string()]),
            // The wrapper found the hooks' files gone.
            (
                "codex",
                vec![CODEX_HOOKED.to_string(), CODEX_NO_HOOKS.to_string()],
            ),
        ];
        let typed = continue_after_restart(&agents, true, cx).await;
        assert_eq!(
            typed,
            [
                "codex resume --last".to_string(),
                format!("{codex} resume --last"),
                "codex resume --last".to_string(),
            ]
        );
    }

    /// SOLO: Codex's hooks turned off: its most recent session (G88).
    #[gpui::test]
    async fn test_codex_with_its_hooks_off_continues_the_latest(cx: &mut gpui::TestAppContext) {
        let agents = [("codex", Vec::new())];
        let typed = continue_after_restart(&agents, false, cx).await;
        assert_eq!(typed, ["codex resume --last"]);
    }

    /// SOLO: A hook's reports that come together (a session start, then that
    /// it continues a session, as an older hook sent them) are saved in
    /// their order, whichever save's thread gets to the database first: the
    /// last is what's saved (G88). The order is random from run to run.
    #[gpui::test(iterations = 20)]
    async fn test_saves_keep_the_order_of_reports(cx: &mut gpui::TestAppContext) {
        let e = "5e6f7081-755b-4e18-8bd1-f60252548036";
        let reports = format!(
            "{}{}",
            agent_report("start", 1, e, ""),
            agent_report("resumed", 1, e, "")
        );
        let agents = [("claude --continue", vec![reports])];
        let typed = continue_after_restart(&agents, true, cx).await;
        assert_eq!(typed, [format!("claude --resume {e}")]);
    }

    #[test]
    fn test_agent_display_name() {
        assert_eq!(agent_display_name("claude --continue"), "claude");
        assert_eq!(agent_display_name(r#""C:\tools\codex.exe" exec"#), "codex");
    }
}
