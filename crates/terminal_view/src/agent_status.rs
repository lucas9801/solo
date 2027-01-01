//! SOLO: what an AI agent running in a terminal (Claude Code, Codex, ...) is
//! doing, shown on its tab: working, waiting for you, idle, done or failed.
//!
//! Claude Code started from Solo's shell integration reports it through hooks
//! (see `terminal::shell_integration::integrate_claude_code`): a submitted
//! prompt starts a turn, a permission request or question waits for the user,
//! and stopping ends the turn. Once an agent has reported, its reports decide.
//! Other agents and scripts can report the same way
//! (docs/agent-status-protocol.md), which also makes a program Solo doesn't
//! know an agent.
//!
//! A turn that ends while you aren't looking at its terminal shows as done
//! until you do; then the agent is idle.
//!
//! Other agents don't report it, so it's read from the screen, with rules for
//! each agent (`crate::agent_detection`): its spinner, its prompt, its
//! questions. A question plainly on screen also wins over a hook's report.
//! Agents without rules are judged by their output: they animate a spinner
//! while they work and go quiet when they stop, and ring the bell or ask for
//! a notification when they need the user. Output right after input (echoed
//! keys, redraws after a resize or a focus change) doesn't count as working.
//! Read from the screen, working starts a turn and stopping ends it, as hooks
//! do.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{Context, EventEmitter, Task, Window};
use settings::Settings;
use terminal::UserInput;
use terminal::shell_integration::{AgentBackgroundTasks, AgentHook, AgentHookKind};
use terminal::terminal_settings::TerminalSettings;
use workspace::item::ItemEvent;

use crate::agent_detection::{self, ScreenReading};
use crate::{TerminalView, command_blocks::is_agent_command};

/// How often the screen is read while output keeps coming.
const SCREEN_READ_INTERVAL: Duration = Duration::from_millis(150);
/// After output, when the screen is read again if nothing else happens.
const SCREEN_SETTLE: Duration = Duration::from_millis(300);

/// SOLO: An agent that reports through hooks started or ended a turn: from the
/// prompt the user submitted to when it stopped, was interrupted or exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentTurnEvent {
    Started,
    Ended,
}

impl EventEmitter<AgentTurnEvent> for TerminalView {}

/// SOLO: The agent's hook reported it edited this file, so its turn is only
/// what it changed, not what others changed meanwhile (R3 M5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentEditedFile(pub std::path::PathBuf);

impl EventEmitter<AgentEditedFile> for TerminalView {}

/// Output this soon after input is taken as the program answering it.
const ECHO_WINDOW: Duration = Duration::from_millis(400);
/// An agent that printed nothing of its own for this long has stopped working.
const QUIET_AFTER: Duration = Duration::from_secs(3);
/// The working icon turns in steps: animating it every display frame would
/// redraw its tab bar, and the terminal shown below it, 60 to 144 times a
/// second for as long as an agent works.
const SPINNER_STEP: Duration = Duration::from_millis(125);
const SPINNER_STEPS_PER_TURN: u128 = 16;
/// SOLO: the ring around an agent waiting for you breathes, in steps too, and
/// slower; after a while it stops, so an agent left waiting doesn't keep
/// redrawing.
const BREATH_STEP: Duration = Duration::from_millis(250);
const BREATH_STEPS: u128 = 8;
const BREATHE_FOR: Duration = Duration::from_secs(120);
/// SOLO: An agent waiting for its work in the background is taken to have
/// stopped this long after it said so: that work may never end (a dev
/// server), or was stopped without the agent starting again. When that work
/// wakes the agent, its prompt report starts the next turn. Its output while
/// it waits (Claude Code's summary when you come back, a redraw) doesn't put
/// this off, except for work that may wake it without that report (see
/// `TASKS_WAKING_WITH_A_PROMPT`): then it's this long without output.
const WAIT_QUIET_AFTER: Duration = Duration::from_secs(10 * 60);
/// Notify when an agent stops after working at least this long in the background.
pub(crate) const NOTIFY_AFTER_WORKING: Duration = Duration::from_secs(10);
/// An agent's screen isn't read for this long after you scroll it: it shows
/// its history then, not what it's doing.
const SCROLL_HOLD: Duration = Duration::from_secs(2);

/// SOLO: what the agent is doing; shown alike on its tab, its workspace's tab
/// and the agent board.
pub(crate) use workspace::agent_activity::AgentState as AgentStatus;

#[derive(Default)]
pub(crate) struct AgentActivity {
    /// When the agent last printed something of its own.
    output_at: Option<Instant>,
    /// When the agent last rang the bell or asked for a notification.
    attention_at: Option<Instant>,
    /// When the agent seen running started; one that finished before Solo
    /// saw it run (say, restored from the last session) isn't shown as done.
    started_at: Option<Instant>,
    working_since: Option<Instant>,
    /// When the agent started waiting for you.
    waiting_since: Option<Instant>,
    status: Option<(String, AgentStatus)>,
    /// When the pending recheck is due, and its timer.
    recheck: Option<(Instant, Task<()>)>,
    /// Animates the status icon while the agent works or waits for you, for
    /// that status.
    spinner: Option<(AgentStatus, Task<()>)>,
    /// What the agent last reported through a hook.
    hook: Option<HookReport>,
    /// SOLO: what Claude Code listed in the background with its last report
    /// (a wait or a stop), for "why this status".
    background_tasks: Option<AgentBackgroundTasks>,
    /// Whether a turn reported by the agent's hooks is under way.
    in_turn: bool,
    /// The name the agent gave in its reports.
    reported_agent: Option<String>,
    /// SOLO: The session id the agent gave in its reports, as it gave it
    /// (Codex's is its telemetry's `conversation.id`).
    reported_session: Option<String>,
    /// Where the agent said it works, in its reports.
    reported_directory: Option<PathBuf>,
    /// Whether the agent finished a turn you haven't looked at since.
    unseen_finish: bool,
    /// What the agent's screen last said, for agents with screen rules.
    screen: ScreenReading,
    /// Whether the screen was read for this run (the agent has rules).
    screen_read: bool,
    screen_read_at: Option<Instant>,
    /// SOLO: since when the screen has plainly shown the idle prompt, without
    /// work or a question on it, while a hook's report says the agent works.
    screen_idle_since: Option<Instant>,
    /// SOLO: when the screen, not a report, ended the turn the hook said was
    /// under way (Codex doesn't report a request that failed). The turn stays
    /// ended until the agent reports again or its screen shows work or a
    /// question: a screen that merely says less (its title cleared, say)
    /// doesn't start it again.
    screen_ended_at: Option<Instant>,
    /// How often the stop of a turn was notified, in tests.
    #[cfg(test)]
    stop_notifications: usize,
    /// SOLO: how long the agent has worked in its turns.
    pub(crate) clock: TurnClock,
    /// SOLO: how fast the model answered, as the agent (or Solo's plugin for
    /// it) reported, for agents whose own records don't tell.
    pub(crate) responses: agent_sessions::ResponseTimings,
    /// SOLO: the reasoning effort the agent reported.
    pub(crate) reported_effort: Option<String>,
    /// SOLO: reads Copilot CLI's telemetry file for how fast its model
    /// answers, while Copilot runs.
    pub(crate) copilot_telemetry: Option<Task<()>>,
    /// SOLO: what decided the status last, for "why this status".
    source: Option<StatusSource>,
    /// SOLO: what tells whether the running agent runs without Solo's
    /// hooks, for "why this status" (worked out when it's asked).
    hooks_check: Option<HooksCheck>,
}

/// SOLO: What tells whether a running agent runs without Solo's hooks,
/// besides its reports (see [`hooks_missing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HooksCheck {
    /// The agent gets Solo's hooks in an integrated terminal.
    gets_hooks: bool,
    /// Solo integrated the terminal's shell.
    integrated: bool,
    /// When the shell last said it started an agent without them.
    without_hooks_at: Option<Instant>,
}

/// SOLO: An agent that can report its status through Solo's hooks runs
/// without them, so its status is read from the screen and its turns may not
/// list the files they changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HooksMissing {
    /// Its shell's wrapper started it without them: their files were missing
    /// and Solo couldn't write them again.
    FilesMissing,
    /// No report has come in the time it's been running.
    NoReports(Duration),
}

/// SOLO: An agent that reports through hooks does so when its session
/// starts; one quiet for this long likely runs without them.
const NO_REPORTS_AFTER: Duration = Duration::from_secs(15);

/// SOLO: Whether the agent `program` (lowercased) gets Solo's hooks in an
/// integrated terminal, by the settings that give them.
fn gets_hooks(program: &str, settings: &TerminalSettings) -> bool {
    match program {
        "claude" => settings.claude_code_hooks,
        "codex" => settings.codex_hooks,
        "copilot" => settings.copilot_hooks,
        "opencode" => settings.opencode_hooks,
        "pi" | "omp" | "kilo" | "gemini" | "qwen" => settings.more_agent_hooks,
        _ => false,
    }
}

/// SOLO: Why a running agent seems to run without Solo's hooks, if it does:
/// its shell said it started it without them (at `without_hooks_at`), or it
/// `gets_hooks` but hasn't `reported` since it started.
fn hooks_missing(
    gets_hooks: bool,
    integrated: bool,
    reported: bool,
    started_at: Option<Instant>,
    without_hooks_at: Option<Instant>,
    now: Instant,
) -> Option<HooksMissing> {
    if reported || !integrated {
        return None;
    }
    let started_at = started_at?;
    if without_hooks_at.is_some_and(|at| at >= started_at) {
        return Some(HooksMissing::FilesMissing);
    }
    let running_for = now.saturating_duration_since(started_at);
    (gets_hooks && running_for >= NO_REPORTS_AFTER).then_some(HooksMissing::NoReports(running_for))
}

/// SOLO: What decided an agent's status, for "why this status"
/// (`solo-cli agent why`, the terminal's context menu).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusSource {
    /// The agent's last hook report (and, after it, your answer or the
    /// agent going quiet).
    Hook,
    /// The screen plainly showed a question or work, which wins over the
    /// hook's last report.
    ScreenOverHook,
    /// The screen rules for the agent.
    Screen,
    /// Neither: the agent's output (a spinner while it works, quiet when it
    /// stops, the bell when it needs you).
    Output,
    /// The program isn't running any more.
    Exit,
}

/// SOLO: how long an agent works in its turns: from when it's shown working
/// until it stops, less the time it waits for you in between. A turn the
/// agent is in shows how long it's been so far; after it, the last turn's.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TurnClock {
    /// Since when the agent works, if it does now.
    working_since: Option<Instant>,
    /// Whether a turn is under way (working, or waiting for you within it).
    in_turn: bool,
    /// The turn's working time before `working_since`.
    turn_worked: Duration,
    last_turn: Option<Duration>,
    /// The finished turns' working time.
    session_worked: Duration,
}

impl TurnClock {
    /// The agent is shown as `status` from `now` on. A stop only inferred
    /// from the agent going quiet ended at `ended_at`, its last sign of work.
    pub(crate) fn update(&mut self, status: Option<AgentStatus>, now: Instant, ended_at: Instant) {
        match status {
            Some(AgentStatus::Working) => {
                self.in_turn = true;
                self.working_since.get_or_insert(now);
            }
            Some(AgentStatus::NeedsInput) => {
                if let Some(since) = self.working_since.take() {
                    self.turn_worked += now.saturating_duration_since(since);
                }
            }
            _ => {
                if let Some(since) = self.working_since.take() {
                    let end = if ended_at >= since {
                        ended_at.min(now)
                    } else {
                        now
                    };
                    self.turn_worked += end.saturating_duration_since(since);
                }
                if std::mem::take(&mut self.in_turn) {
                    let worked = std::mem::take(&mut self.turn_worked);
                    self.last_turn = Some(worked);
                    self.session_worked += worked;
                }
            }
        }
    }

    /// How long the agent has worked in the turn it's in, or else the last.
    pub(crate) fn turn(&self, now: Instant) -> Option<Duration> {
        if self.in_turn {
            Some(self.turn_worked + self.working_for(now))
        } else {
            self.last_turn
        }
    }

    /// How long the agent has worked in all its turns.
    pub(crate) fn session(&self, now: Instant) -> Option<Duration> {
        (self.in_turn || self.last_turn.is_some())
            .then(|| self.session_worked + self.turn_worked + self.working_for(now))
    }

    /// Whether it's counting now.
    pub(crate) fn is_running(&self) -> bool {
        self.working_since.is_some()
    }

    /// Starts the session's count again (a new session in the same run),
    /// leaving the turn under way.
    pub(crate) fn restart_session(&mut self) {
        self.session_worked = Duration::ZERO;
        if !self.in_turn {
            self.last_turn = None;
        }
    }

    fn working_for(&self, now: Instant) -> Duration {
        self.working_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }
}

#[derive(Clone, Copy, Debug)]
struct HookReport {
    kind: AgentHookKind,
    received_at: Instant,
    sent_at_ms: Option<u64>,
    /// SOLO: for a wait: the agent's output puts off the end of the wait
    /// (see [`WAIT_QUIET_AFTER`]), as some of the work it waits for may wake
    /// it without a prompt report, or the report didn't say what it waits for.
    wait_counts_output: bool,
}

/// SOLO: Whether the agent's output puts off the end of a wait for its work
/// in the background, `tasks` (`None`: the hook didn't list them): unless
/// all of it that goes on wakes the agent with a prompt report.
fn wait_counts_output(tasks: Option<&AgentBackgroundTasks>) -> bool {
    tasks.is_none_or(|tasks| !tasks.all_wake_with_a_prompt())
}

/// SOLO: Since when an agent waiting for its work in the background has
/// been quiet: since its report, or its last output after it if that
/// `counts`.
fn wait_quiet_since(reported_at: Instant, output_at: Option<Instant>, counts: bool) -> Instant {
    match output_at {
        Some(output_at) if counts => output_at.max(reported_at),
        _ => reported_at,
    }
}

/// Whether a hook sent at `sent_at_ms` is newer than the last one. Hooks run
/// in the background, so one sent later can arrive first.
fn supersedes(last_sent_at_ms: Option<u64>, sent_at_ms: Option<u64>) -> bool {
    match (last_sent_at_ms, sent_at_ms) {
        (Some(last), Some(sent)) => sent >= last,
        _ => true,
    }
}

/// The user input that can end what an agent reported through a hook without
/// another report: answering its question (keys or a click), or interrupting
/// a turn (Esc or Ctrl+C), which agents don't report. Scrolling, switching
/// windows and resizing don't count, nor does typing the next prompt while
/// it works.
fn answer_to_hook(kind: AgentHookKind, user_input: UserInput) -> Option<Instant> {
    match kind {
        AgentHookKind::NeedsInput => user_input.typed_at,
        AgentHookKind::PromptSubmitted | AgentHookKind::BackgroundWait => user_input.interrupted_at,
        AgentHookKind::SessionStarted | AgentHookKind::Stopped | AgentHookKind::Idle => None,
    }
}

/// What an agent that reports through hooks is doing, from its last report.
///
/// An answer after the report (see [`answer_to_hook`]; moving through a
/// question's choices redraws it, which counts as echo) ends it without a
/// report. After that the agent works on only while it keeps drawing its
/// spinner.
/// SOLO: `wait_counts_output`: for a wait, whether output since the report
/// puts off its end (see [`HookReport::wait_counts_output`]).
fn status_from_hook(
    kind: AgentHookKind,
    reported_at: Instant,
    wait_counts_output: bool,
    output_at: Option<Instant>,
    user_input: UserInput,
    now: Instant,
) -> AgentStatus {
    let Some(input_at) =
        answer_to_hook(kind, user_input).filter(|input_at| *input_at > reported_at)
    else {
        return match kind {
            AgentHookKind::PromptSubmitted => AgentStatus::Working,
            // SOLO: waiting for its work in the background is still the turn,
            // until it has been quiet for WAIT_QUIET_AFTER.
            AgentHookKind::BackgroundWait => {
                let last_sign = wait_quiet_since(reported_at, output_at, wait_counts_output);
                if now.saturating_duration_since(last_sign) >= WAIT_QUIET_AFTER {
                    AgentStatus::Idle
                } else {
                    AgentStatus::Working
                }
            }
            AgentHookKind::NeedsInput => AgentStatus::NeedsInput,
            AgentHookKind::SessionStarted | AgentHookKind::Stopped | AgentHookKind::Idle => {
                AgentStatus::Idle
            }
        };
    };
    let output_since_input = output_at.filter(|output_at| *output_at > input_at);
    let quiet = |since: Instant| now.duration_since(since) >= QUIET_AFTER;
    match kind {
        AgentHookKind::SessionStarted | AgentHookKind::Stopped | AgentHookKind::Idle => {
            AgentStatus::Idle
        }
        // Still choosing, or turned it down and asked what to do instead.
        AgentHookKind::NeedsInput if output_since_input.is_none() => AgentStatus::NeedsInput,
        AgentHookKind::PromptSubmitted
        | AgentHookKind::BackgroundWait
        | AgentHookKind::NeedsInput => {
            if quiet(output_since_input.unwrap_or(input_at)) {
                AgentStatus::Idle
            } else {
                AgentStatus::Working
            }
        }
    }
}

/// When a working agent's status should be looked at again if nothing else
/// happens: once it's been quiet long enough to count as stopped.
/// SOLO: `hook`: the last report's kind, when it came and, for a wait,
/// whether output puts off its end.
fn quiet_deadline(
    hook: Option<(AgentHookKind, Instant, bool)>,
    output_at: Option<Instant>,
    user_input: UserInput,
) -> Option<Instant> {
    let last_sign = match hook {
        None => output_at?,
        // Only an answer after the report makes going quiet matter.
        Some((kind, reported_at, wait_counts_output)) => {
            match answer_to_hook(kind, user_input).filter(|input_at| *input_at > reported_at) {
                Some(input_at) => output_at.map_or(input_at, |output_at| output_at.max(input_at)),
                // SOLO: or a long quiet while it waits for its background work.
                None if kind == AgentHookKind::BackgroundWait => {
                    let last_sign = wait_quiet_since(reported_at, output_at, wait_counts_output);
                    return Some(last_sign + WAIT_QUIET_AFTER);
                }
                None => return None,
            }
        }
    };
    Some(last_sign + QUIET_AFTER)
}

/// The agents whose idle screen ends a turn they didn't report ending, by
/// their bundled rules: Codex, whose hooks don't say when a request failed.
/// Others report that (Claude Code) or keep their prompt on screen while they
/// answer (Qwen Code), which the idle rules can't tell from stopping.
fn screen_may_end_turn(manifest: &::agent_detection::Manifest) -> bool {
    manifest.id == "codex" && manifest.origin.is_none()
}

/// Since when the screen has plainly shown an agent waiting for a prompt with
/// nothing else on it, given since when it did (`idle_since`) and the screen's
/// last reading.
fn screen_shows_idle(
    screen_read: bool,
    screen: &ScreenReading,
    idle_since: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    let plainly_idle = screen_read
        && screen.visible_idle
        && !screen.visible_working
        && !screen.visible_blocker
        && screen.manifest.is_some_and(screen_may_end_turn);
    plainly_idle.then(|| idle_since.unwrap_or(now))
}

/// When the screen's idle prompt, shown since `idle_since`, and the agent's
/// last output (`output_at`) were both over `QUIET_AFTER` ago, if they are:
/// Codex's idle prompt is only read from its title, which an older version
/// or a title setting leaves unchanged while it prints its answer.
fn screen_quiet_since(
    idle_since: Option<Instant>,
    output_at: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    let idle_since = idle_since?;
    let quiet_since = output_at.map_or(idle_since, |output_at| output_at.max(idle_since));
    (now.saturating_duration_since(quiet_since) >= QUIET_AFTER).then_some(quiet_since)
}

/// What to show for an agent that is `status` now and was shown as
/// `previous`, and whether it has finished a turn you haven't seen: a turn
/// that ends while you aren't looking stays done until you look.
fn shown_status(
    status: AgentStatus,
    previous: Option<AgentStatus>,
    watched: bool,
    unseen_finish: bool,
) -> (AgentStatus, bool) {
    if status != AgentStatus::Idle {
        return (status, false);
    }
    let unseen_finish = unseen_finish || (previous == Some(AgentStatus::Working) && !watched);
    if unseen_finish {
        (AgentStatus::Finished, true)
    } else {
        (AgentStatus::Idle, false)
    }
}

/// What an agent is doing, from what was seen of it.
fn status_from(
    running: bool,
    exit_code: Option<i32>,
    output_at: Option<Instant>,
    attention_at: Option<Instant>,
    typed_at: Option<Instant>,
    now: Instant,
) -> AgentStatus {
    if !running {
        return match exit_code {
            Some(code) if code != 0 => AgentStatus::Failed,
            _ => AgentStatus::Done,
        };
    }
    if let Some(attention_at) = attention_at
        && typed_at.is_none_or(|typed_at| typed_at < attention_at)
        && output_at.is_none_or(|output_at| output_at <= attention_at + Duration::from_secs(1))
    {
        return AgentStatus::NeedsInput;
    }
    match output_at {
        Some(output_at) if now.duration_since(output_at) < QUIET_AFTER => AgentStatus::Working,
        _ => AgentStatus::Idle,
    }
}

impl AgentActivity {
    /// Whether the agent's stop is one it reported through a hook, or its
    /// screen plainly shows an idle prompt: either lasting (`screen_ended_at`:
    /// the screen ended a turn the hook never reported ending) or at once.
    fn stop_confirmed(&self) -> bool {
        match self.hook {
            Some(hook) => {
                self.screen_ended_at.is_some()
                    || matches!(
                        hook.kind,
                        AgentHookKind::Stopped | AgentHookKind::Idle | AgentHookKind::SessionStarted
                    )
            }
            None => self.screen_read && self.screen.visible_idle,
        }
    }
}

impl TerminalView {
    /// Where the agent running in this terminal said it works, which can
    /// differ from where its shell is (a session resumed from another
    /// folder, say).
    pub(crate) fn agent_reported_directory(&self) -> Option<&PathBuf> {
        self.agent_activity.reported_directory.as_ref()
    }

    /// SOLO: when the agent run Solo sees started, if it saw it start.
    pub(crate) fn agent_run_started_at(&self) -> Option<Instant> {
        self.agent_activity.started_at
    }

    /// The agent this terminal runs or last ran, with what it's doing.
    pub(crate) fn agent_status(&self) -> Option<(&str, AgentStatus)> {
        self.agent_activity
            .status
            .as_ref()
            .map(|(name, status)| (name.as_str(), *status))
    }

    #[cfg(test)]
    pub(crate) fn set_agent_status_for_test(&mut self, name: &str, status: AgentStatus) {
        self.agent_activity.status = Some((name.to_string(), status));
    }

    /// Shows a turn the agent finished while nobody was looking.
    #[cfg(test)]
    pub(crate) fn set_unseen_finish_for_test(&mut self, name: &str) {
        self.agent_activity.status = Some((name.to_string(), AgentStatus::Finished));
        self.agent_activity.unseen_finish = true;
    }

    /// Makes the agent's last hook report, and its last output, count as
    /// `by` older.
    #[cfg(test)]
    pub(crate) fn backdate_hook_for_test(&mut self, by: Duration) {
        let activity = &mut self.agent_activity;
        if let Some(hook) = activity.hook.as_mut()
            && let Some(received_at) = hook.received_at.checked_sub(by)
        {
            hook.received_at = received_at;
        }
        activity.output_at = activity
            .output_at
            .and_then(|output_at| output_at.checked_sub(by));
    }

    /// Makes the screen's idle prompt, and the agent's last output, count as
    /// `by` older.
    #[cfg(test)]
    pub(crate) fn backdate_screen_for_test(&mut self, by: Duration, output_too: bool) {
        let activity = &mut self.agent_activity;
        activity.screen_idle_since = activity
            .screen_idle_since
            .and_then(|idle_since| idle_since.checked_sub(by));
        if output_too {
            activity.output_at = activity
                .output_at
                .and_then(|output_at| output_at.checked_sub(by));
        }
    }

    #[cfg(test)]
    pub(crate) fn stop_notifications_for_test(&self) -> usize {
        self.agent_activity.stop_notifications
    }

    #[cfg(test)]
    pub(crate) fn has_unseen_finish(&self) -> bool {
        self.agent_activity.unseen_finish
    }

    /// The terminal printed something: if the agent did on its own, it's working.
    pub(crate) fn agent_output(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let answering_input = self
            .terminal
            .read(cx)
            .last_sent_to_pty()
            .is_some_and(|input_at| now.duration_since(input_at) < ECHO_WINDOW);
        if !answering_input {
            self.agent_activity.output_at = Some(now);
        }
        self.update_agent_status(window, cx);
    }

    /// The terminal rang the bell or asked for a notification.
    pub(crate) fn agent_wants_attention(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_activity.attention_at = Some(Instant::now());
        self.update_agent_status(window, cx);
    }

    /// How far the working icon has turned, or the waiting ring has
    /// breathed, from 0 to 1; `None` when the status icon stands still.
    pub(crate) fn agent_status_phase(&self) -> Option<f32> {
        let (_, status) = self.agent_status()?;
        let (since, step, steps) = match status {
            AgentStatus::Working => (
                self.agent_activity.working_since?,
                SPINNER_STEP,
                SPINNER_STEPS_PER_TURN,
            ),
            AgentStatus::NeedsInput => {
                let since = self.agent_activity.waiting_since?;
                if since.elapsed() >= BREATHE_FOR {
                    return None;
                }
                (since, BREATH_STEP, BREATH_STEPS)
            }
            _ => return None,
        };
        let step = since.elapsed().as_millis() / step.as_millis();
        Some((step % steps) as f32 / steps as f32)
    }

    /// The agent's hook reported what it's doing.
    pub(crate) fn agent_hook(
        &mut self,
        hook: AgentHook,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session_id) = hook.session_id {
            self.agent_session_reported(session_id, cx);
        }
        if hook.kind == AgentHookKind::Stopped {
            self.agent_turn_recorded(cx);
        }
        // SOLO: kept to resume that session by its id after a restart.
        if let Some(session_id) = hook.raw_session_id.as_deref() {
            self.agent_resume_session_reported(session_id, hook.kind, cx);
        }
        let activity = &mut self.agent_activity;
        let last_sent_at_ms = activity.hook.and_then(|last| last.sent_at_ms);
        if !supersedes(last_sent_at_ms, hook.sent_at_ms) {
            log::debug!("agent hook {hook:?} arrived after a later one");
            return;
        }
        // SOLO: Claude Code says it waits for a prompt a minute after its
        // answer, also while its work in the background goes on, which starts
        // it again: still the turn.
        if hook.kind == AgentHookKind::Idle
            && activity
                .hook
                .is_some_and(|last| last.kind == AgentHookKind::BackgroundWait)
        {
            log::debug!("agent hook {hook:?} while it waits for background tasks");
            return;
        }
        if hook.agent.is_some() {
            activity.reported_agent = hook.agent.clone();
        }
        if hook.raw_session_id.is_some() {
            activity.reported_session = hook.raw_session_id.clone();
        }
        if hook.working_directory.is_some() {
            activity.reported_directory = hook.working_directory.clone();
        }
        let needs_input = hook.kind == AgentHookKind::NeedsInput;
        // What the screen says now, to check the report against.
        activity.screen_read_at = None;
        // A report starts what the screen has to show for a while again.
        activity.screen_idle_since = None;
        activity.screen_ended_at = None;
        // SOLO: what it listed in the background, in Solo.log too (G87).
        match (hook.kind, hook.background_tasks.as_ref()) {
            (AgentHookKind::BackgroundWait, Some(tasks)) => {
                log::info!("agent waits for background tasks: {}", tasks.summary())
            }
            (AgentHookKind::BackgroundWait, None) => {
                log::info!("agent waits for background tasks (not listed)")
            }
            (AgentHookKind::Stopped, Some(tasks)) => log::info!(
                "agent stopped; the background tasks it listed have ended: {}",
                tasks.summary()
            ),
            _ => {}
        }
        // Claude Code says it's idle a minute after its stop, listing
        // nothing: what the stop listed still explains how the turn ended,
        // until the next report of another kind (a prompt starts a turn).
        let last_kind = activity.hook.map(|last| last.kind);
        let keeps_the_stops_list = hook.kind == AgentHookKind::Idle
            && hook.background_tasks.is_none()
            && matches!(last_kind, Some(AgentHookKind::Stopped | AgentHookKind::Idle));
        if !keeps_the_stops_list {
            activity.background_tasks = hook.background_tasks.clone();
        }
        activity.hook = Some(HookReport {
            kind: hook.kind,
            received_at: Instant::now(),
            sent_at_ms: hook.sent_at_ms,
            wait_counts_output: wait_counts_output(hook.background_tasks.as_ref()),
        });
        if matches!(
            hook.kind,
            AgentHookKind::PromptSubmitted | AgentHookKind::BackgroundWait
        ) && !activity.in_turn
        {
            activity.in_turn = true;
            cx.emit(AgentTurnEvent::Started);
        }
        self.update_agent_status(window, cx);
        if needs_input
            && self.agent_status().map(|(_, status)| status) == Some(AgentStatus::NeedsInput)
        {
            self.notify_agent_needs_input(window, cx);
        }
    }

    /// SOLO: The Codex session running in the terminal, as its hooks
    /// reported it: its id is its telemetry's `conversation.id`.
    pub(crate) fn reported_codex_session(&self) -> Option<String> {
        let activity = &self.agent_activity;
        activity
            .reported_agent
            .as_deref()
            .is_some_and(|agent| agent.eq_ignore_ascii_case("codex"))
            .then(|| activity.reported_session.clone())
            .flatten()
    }

    /// The terminal's title changed, which agents use to say what they're
    /// doing: read the screen again now.
    pub(crate) fn agent_title_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_activity.screen_read_at = None;
        self.update_agent_status(window, cx);
    }

    /// You're looking at the terminal: a turn it finished is seen.
    pub(crate) fn agent_seen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_activity.unseen_finish {
            self.agent_activity.unseen_finish = false;
            self.update_agent_status(window, cx);
        }
    }

    pub(crate) fn is_watched(&self, window: &Window, cx: &Context<Self>) -> bool {
        window.is_window_active() && self.focus_handle.contains_focused(window, cx)
    }

    pub(crate) fn update_agent_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.forget_reconnected_agent_session(cx);
        let now = Instant::now();
        let mut status = self.compute_agent_status(now, cx);
        if status.is_none() {
            // Reports are about the agent that sent them; the next one starts afresh.
            self.agent_activity.hook = None;
            self.agent_activity.background_tasks = None;
            self.agent_activity.reported_agent = None;
            self.agent_activity.reported_session = None;
            self.agent_activity.reported_directory = None;
        }
        let previous = self
            .agent_activity
            .status
            .as_ref()
            .map(|(_, status)| *status);
        if let Some((_, current)) = status.as_mut() {
            let watched = self.is_watched(window, cx);
            (*current, self.agent_activity.unseen_finish) = shown_status(
                *current,
                previous,
                watched,
                self.agent_activity.unseen_finish,
            );
        } else {
            self.agent_activity.unseen_finish = false;
        }
        let new = status.as_ref().map(|(_, status)| *status);
        // SOLO: the turn's time. A stop inferred from quiet came with the
        // agent's last output.
        let ended_at = if let Some(ended_at) = self.agent_activity.screen_ended_at {
            ended_at
        } else if self.agent_activity.stop_confirmed() {
            now
        } else {
            self.agent_activity.output_at.unwrap_or(now)
        };
        self.agent_activity.clock.update(new, now, ended_at);
        // Agents without hooks start a turn when their screen shows them at work.
        // SOLO: so does one that waited for its work in the background so
        // long it counted as stopped, and prints again (started again).
        let wait_resumed = self
            .agent_activity
            .hook
            .is_some_and(|hook| hook.kind == AgentHookKind::BackgroundWait);
        if new == Some(AgentStatus::Working)
            && !self.agent_activity.in_turn
            && ((self.agent_activity.hook.is_none() && self.agent_activity.screen_read)
                || wait_resumed)
        {
            self.agent_activity.in_turn = true;
            cx.emit(AgentTurnEvent::Started);
        }
        if self.agent_activity.in_turn
            && !matches!(new, Some(AgentStatus::Working | AgentStatus::NeedsInput))
        {
            self.agent_activity.in_turn = false;
            cx.emit(AgentTurnEvent::Ended);
        }
        if new == Some(AgentStatus::Working) {
            self.agent_activity.working_since.get_or_insert(now);
        }
        if new == Some(AgentStatus::NeedsInput) {
            self.agent_activity.waiting_since.get_or_insert(now);
        } else {
            self.agent_activity.waiting_since = None;
        }
        if new.is_some_and(AgentStatus::is_running) {
            self.keep_agent_session(cx);
            self.keep_copilot_telemetry(cx);
        }
        if previous != new {
            log::debug!("agent status {previous:?} -> {new:?}");
            let worked_for = match (previous, new) {
                (Some(AgentStatus::Working), Some(AgentStatus::Finished)) => self
                    .agent_activity
                    .working_since
                    .map(|since| now.duration_since(since)),
                _ => None,
            };
            if new != Some(AgentStatus::Working) {
                self.agent_activity.working_since = None;
            }
            self.agent_activity.status = status;
            // Only a stop the agent reported, or its screen plainly shows: one
            // that's only inferred from quiet may be wrong.
            if let Some(worked_for) = worked_for
                && self.agent_activity.stop_confirmed()
            {
                #[cfg(test)]
                {
                    self.agent_activity.stop_notifications += 1;
                }
                self.notify_agent_stopped(worked_for, window, cx);
            }
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
            workspace::agent_activity::notify(cx);
        } else {
            self.agent_activity.status = status;
        }

        let animation_step = match new {
            Some(AgentStatus::Working) => Some(SPINNER_STEP),
            Some(AgentStatus::NeedsInput) => Some(BREATH_STEP),
            _ => None,
        };
        match (new, animation_step) {
            (Some(new), Some(step)) => {
                if self
                    .agent_activity
                    .spinner
                    .as_ref()
                    .is_none_or(|(animated, _)| *animated != new)
                {
                    let task = cx.spawn(async move |this, cx| {
                        let mut shown_second = None;
                        loop {
                            cx.background_executor().timer(step).await;
                            let animating = this.update(cx, |this, cx| {
                                cx.emit(ItemEvent::UpdateTab);
                                // SOLO: the usage bar shows the turn's time
                                // to the second.
                                let second = this
                                    .agent_activity
                                    .clock
                                    .turn(Instant::now())
                                    .map(|turn| turn.as_secs());
                                if this.agent_activity.clock.is_running() && second != shown_second
                                {
                                    shown_second = second;
                                    cx.notify();
                                }
                                this.agent_status_phase().is_some()
                            });
                            if !matches!(animating, Ok(true)) {
                                break;
                            }
                        }
                    });
                    self.agent_activity.spinner = Some((new, task));
                }
            }
            _ => self.agent_activity.spinner = None,
        }

        // Look again once it has been quiet for long enough.
        let deadline = match new {
            Some(AgentStatus::Working) => quiet_deadline(
                self.agent_activity
                    .hook
                    .map(|hook| (hook.kind, hook.received_at, hook.wait_counts_output)),
                self.agent_activity.output_at,
                self.terminal.read(cx).user_input(),
            ),
            _ => None,
        };
        // Read the screen again once it settles after output, or once a
        // working agent's idle screen has lasted.
        let screen_deadline = if self.agent_activity.screen_read && new.is_some() {
            let after_output = self
                .agent_activity
                .output_at
                .zip(self.agent_activity.screen_read_at)
                .filter(|(output_at, read_at)| output_at >= read_at)
                .map(|(output_at, _)| output_at + SCREEN_SETTLE);
            let after_scrolling = self
                .terminal
                .read(cx)
                .user_input()
                .scrolled_at
                .map(|scrolled_at| scrolled_at + SCROLL_HOLD)
                .filter(|at| *at > now);
            let idle_lasted = (new == Some(AgentStatus::Working))
                .then(|| {
                    let idle_since = self.agent_activity.screen_idle_since?;
                    let quiet_since = self
                        .agent_activity
                        .output_at
                        .map_or(idle_since, |output_at| output_at.max(idle_since));
                    Some(quiet_since + QUIET_AFTER)
                })
                .flatten()
                .filter(|at| *at > now);
            [
                after_output,
                after_scrolling,
                idle_lasted,
                agent_detection::recheck_at(&self.agent_activity.screen),
            ]
            .into_iter()
            .flatten()
            .min()
        } else {
            None
        };
        let deadline = match (deadline, screen_deadline) {
            (Some(deadline), Some(screen)) => Some(deadline.min(screen)),
            (deadline, screen) => deadline.or(screen),
        };
        match deadline {
            // A recheck that comes before the deadline schedules the next one,
            // so output, which moves the deadline on, doesn't start a timer
            // each time.
            Some(deadline)
                if self
                    .agent_activity
                    .recheck
                    .as_ref()
                    .is_some_and(|(at, _)| *at <= deadline) => {}
            Some(deadline) => {
                let delay = deadline.saturating_duration_since(now) + Duration::from_millis(50);
                let task = cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(delay).await;
                    this.update_in(cx, |this, window, cx| {
                        this.agent_activity.recheck = None;
                        this.update_agent_status(window, cx)
                    })
                    .ok();
                });
                self.agent_activity.recheck = Some((deadline, task));
            }
            None => self.agent_activity.recheck = None,
        }
    }

    fn compute_agent_status(
        &mut self,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Option<(String, AgentStatus)> {
        let extra = &TerminalSettings::get_global(cx).agent_commands;
        let terminal = self.terminal.read(cx);
        let user_input = terminal.user_input();
        let activity = &mut self.agent_activity;
        let block = terminal
            .shell_integration()
            .blocks()
            .iter()
            .rev()
            .find(|block| block.started_at.is_some());
        let (name, running, exit_code) = match block {
            Some(block) => {
                let command = block.command.as_deref()?;
                if block.is_running() {
                    if activity.started_at != block.started_at {
                        // Reports from a previous run don't apply to this one.
                        let reported_before = |received_at: Instant| {
                            block
                                .started_at
                                .is_some_and(|started_at| received_at < started_at)
                        };
                        if activity
                            .hook
                            .is_some_and(|hook| reported_before(hook.received_at))
                        {
                            activity.hook = None;
                            activity.background_tasks = None;
                            activity.reported_agent = None;
                            activity.reported_session = None;
                            activity.reported_directory = None;
                        }
                        activity.screen = ScreenReading::default();
                        activity.screen_read = false;
                        activity.screen_read_at = None;
                        activity.screen_idle_since = None;
                        activity.screen_ended_at = None;
                        // SOLO: and its times and speeds are its own.
                        activity.clock = TurnClock::default();
                        activity.responses = Default::default();
                        activity.reported_effort = None;
                        activity.copilot_telemetry = None;
                    }
                    activity.started_at = block.started_at;
                } else if activity.started_at != block.started_at {
                    return None;
                }
                let name = if is_agent_command(command, extra) {
                    agent_name(command)
                } else {
                    // A program that reports its status is an agent.
                    activity.reported_agent.clone()?
                };
                (name, block.is_running(), block.exit_code)
            }
            // Without shell integration, go by the foreground process.
            // SOLO: and in a terminal connected again to the host an earlier
            // Solo left running, by what runs under its shell (see
            // `reconnected_agent`), until the shell's next prompt.
            None => match terminal.foreground_process_command_name() {
                Some(command) if is_agent_command(&command, extra) => {
                    (agent_name(&command), true, None)
                }
                _ => (
                    reconnected_agent(
                        terminal,
                        self.reconnected_agent_hint.as_deref(),
                        activity.reported_agent.as_deref(),
                        activity.hook.is_some(),
                        extra,
                    )?,
                    true,
                    None,
                ),
            },
        };
        // SOLO: for "why this status".
        activity.hooks_check = running.then(|| {
            let program = command_program(block.and_then(|block| block.command.as_deref()))
                .unwrap_or_else(|| name.to_lowercase());
            HooksCheck {
                gets_hooks: gets_hooks(&program, TerminalSettings::get_global(cx)),
                integrated: terminal.shell_integration().is_integrated(),
                without_hooks_at: terminal.agent_without_hooks().map(|(_, at)| at),
            }
        });
        if running {
            let due = activity
                .screen_read_at
                .is_none_or(|read_at| now.duration_since(read_at) >= SCREEN_READ_INTERVAL);
            // A screen you just scrolled shows the agent's history: keep what
            // it said before, unless it's the first reading of this run.
            let scrolled = user_input
                .scrolled_at
                .is_some_and(|scrolled_at| now.duration_since(scrolled_at) < SCROLL_HOLD);
            if due && !(scrolled && activity.screen_read) {
                let program = command_program(block.and_then(|block| block.command.as_deref()))
                    .unwrap_or_else(|| name.to_lowercase());
                activity.screen_read =
                    agent_detection::read_screen(&program, terminal, &mut activity.screen, now)
                        .is_some();
                activity.screen_read_at = Some(now);
            }
        }
        let screen_status = activity
            .screen_read
            .then_some(activity.screen.status)
            .flatten();
        activity.screen_idle_since = screen_shows_idle(
            activity.screen_read,
            &activity.screen,
            activity.screen_idle_since,
            now,
        );
        // Work or a question on the screen means the agent isn't done.
        if activity.screen_read && (activity.screen.visible_working || activity.screen.visible_blocker)
        {
            activity.screen_ended_at = None;
        }
        let (status, source) = match activity.hook {
            Some(hook) if running => {
                let status = status_from_hook(
                    hook.kind,
                    hook.received_at,
                    hook.wait_counts_output,
                    activity.output_at,
                    user_input,
                    now,
                );
                // A question plainly on screen wins over what the hook said.
                if activity.screen_read
                    && activity.screen.visible_blocker
                    && screen_status == Some(AgentStatus::NeedsInput)
                {
                    (AgentStatus::NeedsInput, StatusSource::ScreenOverHook)
                } else if status == AgentStatus::Idle
                    && activity.screen_read
                    && activity.screen.visible_working
                    && screen_status == Some(AgentStatus::Working)
                {
                    // So does work plainly on screen ("esc to interrupt"):
                    // a report or a quiet spell that said it stopped was about
                    // something else.
                    (AgentStatus::Working, StatusSource::ScreenOverHook)
                } else if status == AgentStatus::Working
                    && let Some(ended_at) = activity.screen_ended_at.or_else(|| {
                        screen_quiet_since(activity.screen_idle_since, activity.output_at, now)
                    })
                {
                    // The agent never reported the end of its turn (a request
                    // that failed, say), but its screen has shown it waiting
                    // for a prompt, with no work or question, and it printed
                    // nothing, all this while.
                    activity.screen_ended_at = Some(ended_at);
                    (AgentStatus::Idle, StatusSource::ScreenOverHook)
                } else {
                    (status, StatusSource::Hook)
                }
            }
            _ if running && screen_status.is_some() => (
                screen_status.unwrap_or(AgentStatus::Idle),
                StatusSource::Screen,
            ),
            _ => (
                status_from(
                    running,
                    exit_code,
                    activity.output_at,
                    activity.attention_at,
                    user_input.typed_at,
                    now,
                ),
                if running {
                    StatusSource::Output
                } else {
                    StatusSource::Exit
                },
            ),
        };
        activity.source = Some(source);
        Some((name, status))
    }
}

impl TerminalView {
    /// SOLO: Why the agent in this terminal shows the status it does: what
    /// decided it (a hook report, the screen rules, the agent's output), the
    /// rule that matched and when the last hook report came. `None` without
    /// an agent.
    pub(crate) fn agent_status_explanation(&self) -> Option<StatusExplanation> {
        let (agent, status) = self.agent_status()?;
        let activity = &self.agent_activity;
        let now = Instant::now();
        let screen = activity.screen_read.then_some(&activity.screen);
        Some(StatusExplanation {
            agent: agent.to_string(),
            status,
            source: activity.source,
            hook: activity
                .hook
                .map(|hook| (hook.kind, now.saturating_duration_since(hook.received_at))),
            rules: screen.and_then(|screen| {
                let manifest = screen.manifest?;
                Some(RulesUsed {
                    agent: manifest.id.clone(),
                    file: manifest.origin.clone(),
                    rule: screen.rule.clone(),
                    screen_status: screen.status,
                    skipped_by: screen.skipped_by.clone(),
                    holding_working: agent_detection::holds_working(screen),
                })
            }),
            output_ago: activity
                .output_at
                .map(|output_at| now.saturating_duration_since(output_at)),
            unseen_finish: activity.unseen_finish,
            hooks_missing: self.agent_hooks_missing(now),
            background_tasks: activity.hook.and_then(|hook| match hook.kind {
                AgentHookKind::BackgroundWait => Some(BackgroundTasksSeen {
                    waiting: true,
                    summary: activity
                        .background_tasks
                        .as_ref()
                        .map(AgentBackgroundTasks::summary),
                    output_counts: hook.wait_counts_output,
                }),
                // An idle report after a stop keeps the stop's list.
                AgentHookKind::Stopped | AgentHookKind::Idle => {
                    activity
                        .background_tasks
                        .as_ref()
                        .map(|tasks| BackgroundTasksSeen {
                            waiting: false,
                            summary: Some(tasks.summary()),
                            output_counts: false,
                        })
                }
                _ => None,
            }),
        })
    }

    /// SOLO: Whether the running agent runs without Solo's hooks, as of
    /// `now` (see [`hooks_missing`]).
    pub(crate) fn agent_hooks_missing(&self, now: Instant) -> Option<HooksMissing> {
        let activity = &self.agent_activity;
        let check = activity.hooks_check?;
        hooks_missing(
            check.gets_hooks,
            check.integrated,
            activity.hook.is_some(),
            activity.started_at,
            check.without_hooks_at,
            now,
        )
    }
}

/// SOLO: The answer to "why this status".
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StatusExplanation {
    pub agent: String,
    pub status: AgentStatus,
    pub source: Option<StatusSource>,
    /// The last hook report and how long ago it came.
    pub hook: Option<(AgentHookKind, Duration)>,
    /// The screen rules read, if the agent has them.
    pub rules: Option<RulesUsed>,
    /// How long ago the agent last printed something of its own.
    pub output_ago: Option<Duration>,
    /// Shown as done: a turn ended while you weren't looking.
    pub unseen_finish: bool,
    /// SOLO: the agent can report through Solo's hooks but runs without them.
    pub hooks_missing: Option<HooksMissing>,
    /// SOLO: what the agent's last report (a wait, or a stop that listed
    /// tasks) said of its work in the background (G87).
    pub background_tasks: Option<BackgroundTasksSeen>,
}

/// SOLO: What the agent's last report said of its work in the background.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BackgroundTasksSeen {
    /// It waits for that work; else it stopped, all the tasks it listed
    /// having ended.
    pub waiting: bool,
    /// Each task's type and status (`<type>:<status>,...`); `None` when its
    /// hook didn't list them (an older one).
    pub summary: Option<String>,
    /// For a wait: its output puts off the wait's end.
    pub output_counts: bool,
}

impl BackgroundTasksSeen {
    fn text(&self, chinese: bool) -> String {
        let minutes = WAIT_QUIET_AFTER.as_secs() / 60;
        if !self.waiting {
            let summary = self.summary.as_deref().unwrap_or_default();
            return if chinese {
                format!("后台任务都已结束，不算在等：{summary}")
            } else {
                format!("Background tasks listed, all ended (not waited for): {summary}")
            };
        }
        let summary = match (&self.summary, chinese) {
            (Some(summary), _) => summary.clone(),
            (None, true) => "（hook 没有列出是哪些）".to_string(),
            (None, false) => "(the hook didn't list them)".to_string(),
        };
        match (self.output_counts, chinese) {
            (true, true) => format!("等后台任务：{summary}（连续 {minutes} 分钟没有输出算空闲）"),
            (false, true) => format!(
                "等后台任务：{summary}（从上报起满 {minutes} 分钟算空闲，期间的输出不算；被叫醒时会上报新的一轮）"
            ),
            (true, false) => format!(
                "Waiting for background tasks: {summary} (idle after {minutes} minutes without output)"
            ),
            (false, false) => format!(
                "Waiting for background tasks: {summary} (idle {minutes} minutes after the report, whatever it prints meanwhile; waking it up reports a new turn)"
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RulesUsed {
    /// The rules' agent id.
    pub agent: String,
    /// The user's rules file; `None` for the bundled rules.
    pub file: Option<PathBuf>,
    /// The rule that matched last; `None`: none did, which reads as idle.
    pub rule: Option<String>,
    pub screen_status: Option<AgentStatus>,
    /// A rule for a screen that says nothing (a menu, a viewer) matched last.
    pub skipped_by: Option<String>,
    /// The screen reads as idle, but it's held as working for a moment.
    pub holding_working: bool,
}

fn hook_kind_text(kind: AgentHookKind, chinese: bool) -> &'static str {
    match (kind, chinese) {
        (AgentHookKind::SessionStarted, false) => "session started",
        (AgentHookKind::SessionStarted, true) => "会话开始",
        (AgentHookKind::PromptSubmitted, false) => "prompt submitted (turn started)",
        (AgentHookKind::PromptSubmitted, true) => "提交了提示（本轮开始）",
        (AgentHookKind::NeedsInput, false) => "needs input (permission or question)",
        (AgentHookKind::NeedsInput, true) => "需要你（权限或提问）",
        (AgentHookKind::Stopped, false) => "stopped (turn ended)",
        (AgentHookKind::Stopped, true) => "停止（本轮结束）",
        (AgentHookKind::Idle, false) => "idle",
        (AgentHookKind::Idle, true) => "空闲",
        (AgentHookKind::BackgroundWait, false) => "waiting for background tasks (turn goes on)",
        (AgentHookKind::BackgroundWait, true) => "等后台任务（本轮未结束）",
    }
}

fn status_text(status: AgentStatus, chinese: bool) -> &'static str {
    match (status, chinese) {
        (AgentStatus::Working, false) => "working",
        (AgentStatus::Working, true) => "工作中",
        (AgentStatus::NeedsInput, false) => "needs input",
        (AgentStatus::NeedsInput, true) => "需要你",
        (AgentStatus::Idle, false) => "idle",
        (AgentStatus::Idle, true) => "空闲",
        (AgentStatus::Finished, false) => "done",
        (AgentStatus::Finished, true) => "已完成",
        (AgentStatus::Done, false) => "exited",
        (AgentStatus::Done, true) => "已退出",
        (AgentStatus::Failed, false) => "failed",
        (AgentStatus::Failed, true) => "失败",
    }
}

fn ago(duration: Duration, chinese: bool) -> String {
    let secs = duration.as_secs();
    let amount = if secs < 120 {
        format!("{secs}s")
    } else {
        format!("{}m", secs / 60)
    };
    if chinese {
        format!("{amount}前")
    } else {
        format!("{amount} ago")
    }
}

impl StatusExplanation {
    /// The explanation as lines of text.
    pub(crate) fn text(&self, chinese: bool) -> String {
        let mut lines = Vec::new();
        lines.push(if chinese {
            format!("{}：{}", self.agent, status_text(self.status, true))
        } else {
            format!("{}: {}", self.agent, status_text(self.status, false))
        });
        let hook = self.hook.map(|(kind, age)| {
            if chinese {
                format!(
                    "最后一次 hook 上报：{}，{}",
                    hook_kind_text(kind, true),
                    ago(age, true)
                )
            } else {
                format!(
                    "Last hook report: {}, {}",
                    hook_kind_text(kind, false),
                    ago(age, false)
                )
            }
        });
        let rule_line = self.rules.as_ref().map(|rules| {
            let file = match (&rules.file, chinese) {
                (Some(file), _) => file.display().to_string(),
                (None, false) => "bundled rules".to_string(),
                (None, true) => "内置规则".to_string(),
            };
            let matched = match (&rules.rule, &rules.skipped_by, chinese) {
                (_, Some(skip), false) => {
                    format!("rule \"{skip}\" matched a screen that says nothing (a menu or viewer), so the last state stays")
                }
                (_, Some(skip), true) => format!("规则 \"{skip}\" 匹配到不说明状态的界面（菜单、查看器），保持上一个状态"),
                (Some(rule), None, false) => format!(
                    "rule \"{rule}\" matched ({})",
                    rules.screen_status.map_or("-", |status| status_text(status, false))
                ),
                (Some(rule), None, true) => format!(
                    "匹配规则 \"{rule}\"（{}）",
                    rules.screen_status.map_or("-", |status| status_text(status, true))
                ),
                (None, None, false) => {
                    "no rule matched, which reads as idle (only known prompts count as needing you)".to_string()
                }
                (None, None, true) => "没有规则匹配，按空闲处理（只有认得的批准、提问界面才算需要你）".to_string(),
            };
            let held = match (rules.holding_working, chinese) {
                (true, false) => "; the screen looks idle, held as working for a moment",
                (true, true) => "；屏幕像是空闲，暂时仍按工作中处理",
                _ => "",
            };
            if chinese {
                format!("屏幕规则（{}，{file}）：{matched}{held}", rules.agent)
            } else {
                format!("Screen rules ({}, {file}): {matched}{held}", rules.agent)
            }
        });
        let source = match (self.source, chinese) {
            (Some(StatusSource::Hook), false) => {
                "Decided by the agent's hook report (a hook report wins over the screen, except for a question or work plainly on screen; after you answer or interrupt, the agent counts as working only while it keeps printing)."
            }
            (Some(StatusSource::Hook), true) => {
                "由 agent 的 hook 上报决定（hook 优先于屏幕，除非屏幕上明确显示提问或工作；你回答或打断之后，只在它继续输出时算工作中）。"
            }
            (Some(StatusSource::ScreenOverHook), false) => {
                "Decided by the screen: it plainly shows a question or work, which wins over the hook's last report; or it has shown the idle prompt for 3 seconds while the hook said the agent works (the agent didn't report the end of its turn, as when a request fails)."
            }
            (Some(StatusSource::ScreenOverHook), true) => {
                "由屏幕决定：屏幕上明确显示提问或工作，优先于 hook 的最后一次上报；或者 hook 说在工作，但屏幕已经连续 3 秒显示空闲的输入框（agent 没有上报本轮结束，比如请求出错时）。"
            }
            (Some(StatusSource::Screen), false) => {
                "Decided by the screen rules (no hook reports from this agent)."
            }
            (Some(StatusSource::Screen), true) => {
                "由屏幕规则决定（没有收到这个 agent 的 hook 上报）。"
            }
            (Some(StatusSource::Output), false) => {
                "Decided by the agent's output: no hook reports and no screen rules for it. Printing means working, 3 seconds of quiet means idle, the bell means it needs you."
            }
            (Some(StatusSource::Output), true) => {
                "由输出推测：没有 hook 上报，也没有它的屏幕规则。有输出算工作中，安静 3 秒算空闲，响铃算需要你。"
            }
            (Some(StatusSource::Exit), false) => "The program has exited.",
            (Some(StatusSource::Exit), true) => "程序已经退出。",
            (None, false) => "Not known yet.",
            (None, true) => "还不知道。",
        };
        lines.push(source.to_string());
        lines.extend(self.hooks_missing.map(|missing| match (missing, chinese) {
            (HooksMissing::FilesMissing, false) => "It was started without Solo's status hooks: their files were missing and couldn't be written again, so its status is read from the screen and its turns don't list the files they changed. A new terminal fixes it.".to_string(),
            (HooksMissing::FilesMissing, true) => "它启动时没有带上 Solo 的状态 hooks：hook 文件丢失，也没能重新写出，所以状态只能从屏幕读取，每轮也列不出改动的文件。新开一个终端即可恢复。".to_string(),
            (HooksMissing::NoReports(running_for), false) => format!(
                "It can report through Solo's hooks, but none has come since it started {}: it likely runs without them (started by its full path or from a shell Solo didn't set up, given settings of its own, a version that doesn't run them, or their files were missing), so its status is read from the screen and its turns may not list the files they changed. Starting it in a new terminal usually fixes it.",
                ago(running_for, false)
            ),
            (HooksMissing::NoReports(running_for), true) => format!(
                "它能通过 Solo 的 hooks 上报状态，但从启动（{}）到现在一次也没收到：很可能没带上 hooks（用完整路径或在 Solo 没接管的 shell 里启动、自己传了设置、版本不支持，或 hook 文件丢失），所以状态只能从屏幕读取，每轮也可能列不出改动的文件。在新终端里重新启动它通常就能恢复。",
                ago(running_for, true)
            ),
        }));
        lines.extend(hook);
        lines.extend(
            self.background_tasks
                .as_ref()
                .map(|background| background.text(chinese)),
        );
        lines.extend(rule_line);
        if let Some(output_ago) = self.output_ago {
            lines.push(if chinese {
                format!("最后一次输出：{}", ago(output_ago, true))
            } else {
                format!("Last output: {}", ago(output_ago, false))
            });
        }
        if self.unseen_finish {
            lines.push(
                if chinese {
                    "显示为已完成：本轮在你没看这个终端时结束，看过之后变为空闲。"
                } else {
                    "Shown as done: the turn ended while you weren't looking at this terminal; it turns idle once you do."
                }
                .to_string(),
            );
        }
        lines.join("\n")
    }
}

/// The program a command runs, lowercased, to find its screen rules.
fn command_program(command: Option<&str>) -> Option<String> {
    let program = agent_name(command?);
    (!program.is_empty()).then(|| program.to_lowercase())
}

/// The agent's program name, for display.
/// SOLO: the agent running in a terminal connected again to the host an
/// earlier Solo left running, before its shell's next prompt: of the programs
/// under its shell, the first that's an agent; else the agent saved for the
/// terminal (`hint`, its command) when a program under the shell is it
/// (named in its command line); else the agent that reported to the
/// terminal (with its nonce) since, `hooked`: Claude Code's hooks don't say
/// their agent. `None` once what ran ended.
fn reconnected_agent(
    terminal: &terminal::Terminal,
    hint: Option<&str>,
    reported: Option<&str>,
    hooked: bool,
    extra: &[String],
) -> Option<String> {
    if !terminal.reconnected_to_host() || !terminal.reconnected_program_running() {
        return None;
    }
    let programs = terminal.reconnected_programs();
    if let Some(program) = programs
        .iter()
        .find(|program| is_agent_command(&program.command, extra))
    {
        return Some(agent_name(&program.command));
    }
    if let Some(hint) = hint.filter(|hint| is_agent_command(hint, extra)) {
        let name = agent_name(hint).to_lowercase();
        if programs
            .iter()
            .any(|program| program.command_line.to_lowercase().contains(&name))
        {
            return Some(agent_name(hint));
        }
    }
    reported
        .map(str::to_string)
        .or_else(|| hooked.then(|| "claude".to_string()))
}

fn agent_name(command: &str) -> String {
    let program = command
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(['"', '\'']);
    std::path::Path::new(program)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_finished_unseen_stay_done_until_seen() {
        use AgentStatus::*;
        // Stopping while you look: idle.
        assert_eq!(
            shown_status(Idle, Some(Working), true, false),
            (Idle, false)
        );
        // Stopping in the background: done, and it stays done.
        assert_eq!(
            shown_status(Idle, Some(Working), false, false),
            (Finished, true)
        );
        assert_eq!(
            shown_status(Idle, Some(Finished), false, true),
            (Finished, true)
        );
        assert_eq!(
            shown_status(Idle, Some(Finished), true, true),
            (Finished, true)
        );
        // Once seen (`agent_seen` clears it): idle.
        assert_eq!(
            shown_status(Idle, Some(Finished), true, false),
            (Idle, false)
        );
        // A new turn, or a question, starts afresh.
        assert_eq!(
            shown_status(Working, Some(Finished), false, true),
            (Working, false)
        );
        assert_eq!(
            shown_status(NeedsInput, Some(Finished), false, true),
            (NeedsInput, false)
        );
        // Idle without a turn ending isn't done.
        assert_eq!(shown_status(Idle, None, false, false), (Idle, false));
    }

    #[test]
    fn explains_where_a_status_came_from() {
        let explanation = StatusExplanation {
            agent: "codex".to_string(),
            status: AgentStatus::NeedsInput,
            source: Some(StatusSource::ScreenOverHook),
            hook: Some((AgentHookKind::PromptSubmitted, Duration::from_secs(4))),
            rules: Some(RulesUsed {
                agent: "codex".to_string(),
                file: None,
                rule: Some("live_strong_blocker".to_string()),
                screen_status: Some(AgentStatus::NeedsInput),
                skipped_by: None,
                holding_working: false,
            }),
            output_ago: Some(Duration::from_secs(1)),
            unseen_finish: false,
            hooks_missing: None,
            background_tasks: None,
        };
        let text = explanation.text(false);
        assert!(text.starts_with("codex: needs input\n"), "{text}");
        assert!(text.contains("wins over the hook's last report"), "{text}");
        assert!(
            text.contains("Last hook report: prompt submitted (turn started), 4s ago"),
            "{text}"
        );
        assert!(
            text.contains("Screen rules (codex, bundled rules): rule \"live_strong_blocker\" matched (needs input)"),
            "{text}"
        );
        let chinese = explanation.text(true);
        assert!(
            chinese.contains("匹配规则 \"live_strong_blocker\""),
            "{chinese}"
        );

        let unmatched = StatusExplanation {
            source: Some(StatusSource::Screen),
            hook: None,
            rules: Some(RulesUsed {
                rule: None,
                screen_status: Some(AgentStatus::Idle),
                ..explanation.rules.clone().unwrap()
            }),
            ..explanation
        };
        let text = unmatched.text(false);
        assert!(
            text.contains("no rule matched, which reads as idle"),
            "{text}"
        );
        assert!(!text.contains("Last hook report"), "{text}");
    }

    #[test]
    fn says_when_an_agent_runs_without_its_hooks() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        // Its shell said it started it without them.
        assert_eq!(
            hooks_missing(true, true, false, Some(at(0)), Some(at(1)), at(2)),
            Some(HooksMissing::FilesMissing)
        );
        // That was about an earlier run.
        assert_eq!(
            hooks_missing(true, true, false, Some(at(5)), Some(at(1)), at(6)),
            None
        );
        // No report for a while from an agent that gets hooks.
        assert_eq!(
            hooks_missing(true, true, false, Some(at(0)), None, at(20)),
            Some(HooksMissing::NoReports(Duration::from_secs(20)))
        );
        // Not yet, or it reported, or it gets none, or the shell isn't Solo's.
        assert_eq!(
            hooks_missing(true, true, false, Some(at(0)), None, at(5)),
            None
        );
        assert_eq!(
            hooks_missing(true, true, true, Some(at(0)), None, at(20)),
            None
        );
        assert_eq!(
            hooks_missing(false, true, false, Some(at(0)), None, at(20)),
            None
        );
        assert_eq!(
            hooks_missing(true, false, false, Some(at(0)), None, at(20)),
            None
        );

        let explanation = StatusExplanation {
            agent: "claude".to_string(),
            status: AgentStatus::Working,
            source: Some(StatusSource::Screen),
            hook: None,
            rules: None,
            output_ago: None,
            unseen_finish: false,
            hooks_missing: Some(HooksMissing::FilesMissing),
            background_tasks: None,
        };
        let text = explanation.text(false);
        assert!(
            text.contains("started without Solo's status hooks"),
            "{text}"
        );
        assert!(text.contains("A new terminal fixes it"), "{text}");
        let text = StatusExplanation {
            hooks_missing: Some(HooksMissing::NoReports(Duration::from_secs(150))),
            ..explanation.clone()
        }
        .text(false);
        assert!(
            text.contains("none has come since it started 2m ago"),
            "{text}"
        );
        assert!(explanation.text(true).contains("hook 文件丢失"));
        let text = StatusExplanation {
            hooks_missing: None,
            ..explanation
        }
        .text(false);
        assert!(!text.contains("Solo's hooks"), "{text}");
    }

    #[test]
    fn test_status_from() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        // Finished.
        assert_eq!(
            status_from(false, Some(0), None, None, None, at(0)),
            AgentStatus::Done
        );
        assert_eq!(
            status_from(false, Some(2), None, None, None, at(0)),
            AgentStatus::Failed
        );
        // Printing on its own, then quiet.
        assert_eq!(
            status_from(true, None, Some(at(10)), None, Some(at(1)), at(11)),
            AgentStatus::Working
        );
        assert_eq!(
            status_from(true, None, Some(at(10)), None, Some(at(1)), at(14)),
            AgentStatus::Idle
        );
        assert_eq!(
            status_from(true, None, None, None, None, at(0)),
            AgentStatus::Idle
        );
        // Rang the bell: waiting until the user answers or it carries on.
        assert_eq!(
            status_from(true, None, Some(at(10)), Some(at(10)), Some(at(1)), at(30)),
            AgentStatus::NeedsInput
        );
        assert_eq!(
            status_from(true, None, Some(at(10)), Some(at(10)), Some(at(31)), at(32)),
            AgentStatus::Idle
        );
        assert_eq!(
            status_from(true, None, Some(at(20)), Some(at(10)), Some(at(1)), at(21)),
            AgentStatus::Working
        );
    }

    fn typed(at: Instant) -> UserInput {
        UserInput {
            typed_at: Some(at),
            ..UserInput::default()
        }
    }

    fn interrupted(at: Instant) -> UserInput {
        UserInput {
            typed_at: Some(at),
            interrupted_at: Some(at),
            ..UserInput::default()
        }
    }

    #[test]
    fn test_status_from_hook() {
        use AgentHookKind::*;
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        // Each report decides, however long the agent has been quiet.
        assert_eq!(
            status_from_hook(PromptSubmitted, at(10), false, None, typed(at(9)), at(100)),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(NeedsInput, at(10), false, Some(at(50)), typed(at(9)), at(100)),
            AgentStatus::NeedsInput
        );
        for kind in [SessionStarted, Stopped, Idle] {
            // Output after the report (redraws, the user typing) changes nothing.
            assert_eq!(
                status_from_hook(kind, at(10), false, Some(at(99)), interrupted(at(99)), at(100)),
                AgentStatus::Idle
            );
        }
        // Choosing, or turned down: nothing drawn since but echo.
        assert_eq!(
            status_from_hook(NeedsInput, at(10), false, Some(at(15)), typed(at(20)), at(40)),
            AgentStatus::NeedsInput
        );
        assert_eq!(
            status_from_hook(NeedsInput, at(10), false, None, typed(at(20)), at(40)),
            AgentStatus::NeedsInput
        );
        // Answered: working while it keeps drawing, then interrupted.
        assert_eq!(
            status_from_hook(NeedsInput, at(10), false, Some(at(21)), typed(at(20)), at(22)),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(NeedsInput, at(10), false, Some(at(30)), typed(at(20)), at(32)),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(NeedsInput, at(10), false, Some(at(30)), typed(at(20)), at(34)),
            AgentStatus::Idle
        );
        // Esc during a turn: no Stop report, but the spinner stops.
        assert_eq!(
            status_from_hook(
                PromptSubmitted,
                at(10),
                false,
                Some(at(19)),
                interrupted(at(20)),
                at(22)
            ),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(
                PromptSubmitted,
                at(10),
                false,
                Some(at(19)),
                interrupted(at(20)),
                at(24)
            ),
            AgentStatus::Idle
        );
        // Waiting for its work in the background: working while quiet for
        // less than WAIT_QUIET_AFTER, and typing doesn't end it; Esc or
        // Ctrl+C does, once it's quiet.
        let wait = WAIT_QUIET_AFTER.as_secs();
        assert_eq!(
            status_from_hook(BackgroundWait, at(10), true, None, UserInput::default(), at(100)),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(BackgroundWait, at(10), true, None, UserInput::default(), at(9 + wait)),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(BackgroundWait, at(10), true, None, UserInput::default(), at(10 + wait)),
            AgentStatus::Idle
        );
        // Output since the report starts the quiet again, for work that may
        // wake it without a prompt report.
        assert_eq!(
            status_from_hook(
                BackgroundWait,
                at(10),
                true,
                Some(at(50)),
                UserInput::default(),
                at(10 + wait)
            ),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(BackgroundWait, at(10), true, Some(at(19)), typed(at(20)), at(100)),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(
                BackgroundWait,
                at(10),
                true,
                Some(at(19)),
                interrupted(at(20)),
                at(22)
            ),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(
                BackgroundWait,
                at(10),
                true,
                Some(at(19)),
                interrupted(at(20)),
                at(24)
            ),
            AgentStatus::Idle
        );
        // SOLO: for work that wakes it with a prompt report (subagents), the
        // wait ends WAIT_QUIET_AFTER after the report, whatever it printed
        // meanwhile (G87).
        assert_eq!(
            status_from_hook(
                BackgroundWait,
                at(10),
                false,
                Some(at(50)),
                UserInput::default(),
                at(9 + wait)
            ),
            AgentStatus::Working
        );
        assert_eq!(
            status_from_hook(
                BackgroundWait,
                at(10),
                false,
                Some(at(50)),
                UserInput::default(),
                at(10 + wait)
            ),
            AgentStatus::Idle
        );
        assert_eq!(
            status_from_hook(
                BackgroundWait,
                at(10),
                false,
                Some(at(5 + wait)),
                typed(at(5 + wait)),
                at(10 + wait)
            ),
            AgentStatus::Idle
        );
        // Esc or Ctrl+C still ends it once it's quiet.
        assert_eq!(
            status_from_hook(
                BackgroundWait,
                at(10),
                false,
                Some(at(19)),
                interrupted(at(20)),
                at(24)
            ),
            AgentStatus::Idle
        );
    }

    /// SOLO: whether output puts off the end of a wait, by what it waits for
    /// (G87).
    #[test]
    fn test_what_a_wait_waits_for_decides_whether_output_counts() {
        let tasks = |count: usize, listed: &str| {
            let params: Vec<String> = ["tasks", "1", "", "", &count.to_string(), listed]
                .iter()
                .map(|param| param.to_string())
                .collect();
            AgentBackgroundTasks::parse(&params).expect("not parsed")
        };
        // Not listed (an older hook): as before.
        assert!(wait_counts_output(None));
        // Subagents wake it with a prompt report; ended tasks don't count.
        assert!(!wait_counts_output(Some(&tasks(1, "subagent:running"))));
        assert!(!wait_counts_output(Some(&tasks(
            2,
            "subagent:running,shell:completed"
        ))));
        // Commands, monitors and others may not.
        assert!(wait_counts_output(Some(&tasks(1, "shell:running"))));
        assert!(wait_counts_output(Some(&tasks(1, "monitor:running"))));
        assert!(wait_counts_output(Some(&tasks(
            2,
            "subagent:running,workflow:pending"
        ))));
        // Some not listed may be anything.
        assert!(wait_counts_output(Some(&tasks(30, "subagent:running"))));
    }

    #[test]
    fn test_scrolling_and_typing_dont_end_a_turn() {
        use AgentHookKind::*;
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        // Scrolling the agent's screen (which may stop it redrawing) and
        // switching windows during a turn: still working, however quiet.
        let scrolled = UserInput {
            scrolled_at: Some(at(20)),
            ..UserInput::default()
        };
        assert_eq!(
            status_from_hook(PromptSubmitted, at(10), false, Some(at(19)), scrolled, at(60)),
            AgentStatus::Working
        );
        assert_eq!(
            quiet_deadline(Some((PromptSubmitted, at(10), false)), Some(at(19)), scrolled),
            None
        );
        // Typing the next prompt while it works.
        assert_eq!(
            status_from_hook(PromptSubmitted, at(10), false, Some(at(19)), typed(at(20)), at(60)),
            AgentStatus::Working
        );
        // Scrolling doesn't answer a question either.
        assert_eq!(
            status_from_hook(NeedsInput, at(10), false, Some(at(21)), scrolled, at(60)),
            AgentStatus::NeedsInput
        );
    }

    #[test]
    fn test_quiet_deadline() {
        use AgentHookKind::*;
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        // Without reports, by output alone.
        assert_eq!(
            quiet_deadline(None, Some(at(10)), typed(at(20))),
            Some(at(13))
        );
        assert_eq!(quiet_deadline(None, None, typed(at(20))), None);
        // With reports, only after an answer since the last one.
        assert_eq!(
            quiet_deadline(Some((NeedsInput, at(10), false)), Some(at(30)), typed(at(5))),
            None
        );
        assert_eq!(
            quiet_deadline(Some((NeedsInput, at(10), false)), Some(at(30)), typed(at(20))),
            Some(at(33))
        );
        assert_eq!(
            quiet_deadline(Some((NeedsInput, at(10), false)), None, typed(at(20))),
            Some(at(23))
        );
        assert_eq!(
            quiet_deadline(Some((PromptSubmitted, at(10), false)), None, interrupted(at(20))),
            Some(at(23))
        );
        // Waiting for its work in the background: after a long quiet since
        // the report or its last output, or the usual one after Esc.
        assert_eq!(
            quiet_deadline(Some((BackgroundWait, at(10), true)), None, typed(at(20))),
            Some(at(10) + WAIT_QUIET_AFTER)
        );
        assert_eq!(
            quiet_deadline(Some((BackgroundWait, at(10), true)), Some(at(40)), typed(at(20))),
            Some(at(40) + WAIT_QUIET_AFTER)
        );
        assert_eq!(
            quiet_deadline(Some((BackgroundWait, at(10), true)), None, interrupted(at(20))),
            Some(at(23))
        );
        // SOLO: or since the report alone, for work that wakes it with a
        // prompt report (G87).
        assert_eq!(
            quiet_deadline(Some((BackgroundWait, at(10), false)), Some(at(40)), typed(at(20))),
            Some(at(10) + WAIT_QUIET_AFTER)
        );
        assert_eq!(
            quiet_deadline(Some((BackgroundWait, at(10), false)), None, interrupted(at(20))),
            Some(at(23))
        );
    }

    #[test]
    fn test_hooks_arriving_out_of_order() {
        assert!(supersedes(None, Some(5)));
        assert!(supersedes(Some(5), None));
        assert!(supersedes(Some(5), Some(5)));
        assert!(supersedes(Some(5), Some(6)));
        assert!(!supersedes(Some(6), Some(5)));
    }

    #[test]
    fn test_turn_clock() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut clock = TurnClock::default();
        assert_eq!(clock.turn(at(0)), None);
        assert_eq!(clock.session(at(0)), None);
        // Idle before any turn: nothing.
        clock.update(Some(AgentStatus::Idle), at(0), at(0));
        assert_eq!(clock.turn(at(1)), None);

        // Working: counts.
        clock.update(Some(AgentStatus::Working), at(10), at(10));
        assert_eq!(clock.turn(at(25)), Some(Duration::from_secs(15)));
        assert!(clock.is_running());
        // Waiting for you within the turn: paused.
        clock.update(Some(AgentStatus::NeedsInput), at(30), at(30));
        assert!(!clock.is_running());
        assert_eq!(clock.turn(at(100)), Some(Duration::from_secs(20)));
        // Working again, then stopped as reported: 20 s + 30 s.
        clock.update(Some(AgentStatus::Working), at(100), at(100));
        assert_eq!(clock.turn(at(110)), Some(Duration::from_secs(30)));
        clock.update(Some(AgentStatus::Finished), at(130), at(130));
        assert_eq!(clock.turn(at(500)), Some(Duration::from_secs(50)));
        assert_eq!(clock.session(at(500)), Some(Duration::from_secs(50)));
        // Seen: still the last turn's.
        clock.update(Some(AgentStatus::Idle), at(140), at(140));
        assert_eq!(clock.turn(at(500)), Some(Duration::from_secs(50)));

        // A stop only inferred from quiet ends with the last output.
        clock.update(Some(AgentStatus::Working), at(200), at(200));
        clock.update(Some(AgentStatus::Idle), at(213), at(210));
        assert_eq!(clock.turn(at(300)), Some(Duration::from_secs(10)));
        assert_eq!(clock.session(at(300)), Some(Duration::from_secs(60)));
        // A turn under way counts toward the session.
        clock.update(Some(AgentStatus::Working), at(400), at(400));
        assert_eq!(clock.session(at(405)), Some(Duration::from_secs(65)));
        // The agent exits mid-turn.
        clock.update(Some(AgentStatus::Done), at(420), at(420));
        assert_eq!(clock.turn(at(500)), Some(Duration::from_secs(20)));
        assert_eq!(clock.session(at(500)), Some(Duration::from_secs(80)));

        // A new session starts its count again.
        clock.restart_session();
        assert_eq!(clock.session(at(500)), None);
        clock.update(Some(AgentStatus::Working), at(600), at(600));
        assert_eq!(clock.session(at(601)), Some(Duration::from_secs(1)));
        // Waiting for you before any work isn't a turn.
        let mut clock = TurnClock::default();
        clock.update(Some(AgentStatus::NeedsInput), at(0), at(0));
        clock.update(Some(AgentStatus::Idle), at(5), at(5));
        assert_eq!(clock.turn(at(6)), None);
    }

    #[test]
    fn test_agent_name() {
        assert_eq!(agent_name("claude --resume"), "claude");
        assert_eq!(agent_name(r#""C:\tools\codex.exe" exec"#), "codex");
    }

    #[test]
    fn test_a_turn_ended_by_the_screen_is_a_confirmed_stop() {
        let mut activity = AgentActivity {
            hook: Some(HookReport {
                kind: AgentHookKind::PromptSubmitted,
                received_at: Instant::now(),
                sent_at_ms: None,
                wait_counts_output: false,
            }),
            ..Default::default()
        };
        assert!(!activity.stop_confirmed());
        activity.screen_ended_at = Some(Instant::now());
        assert!(activity.stop_confirmed());
    }

    #[test]
    fn test_only_codex_ends_a_turn_from_its_idle_screen() {
        let now = Instant::now();
        let reading = |program: &str| {
            let mut reading = ScreenReading::default();
            reading.visible_idle = true;
            reading.manifest = agent_detection::manifest_for(program);
            reading
        };
        for program in ["claude", "qwen", "copilot", "gemini", "opencode", "cursor-agent"] {
            let reading = reading(program);
            assert!(reading.manifest.is_some(), "{program} has no rules");
            assert_eq!(
                screen_shows_idle(true, &reading, None, now),
                None,
                "{program}"
            );
        }
        assert_eq!(
            screen_shows_idle(true, &reading("codex"), None, now),
            Some(now)
        );
    }

    #[test]
    fn test_the_screen_ends_a_turn_only_when_quiet_too() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert_eq!(screen_quiet_since(None, None, at(10)), None);
        assert_eq!(screen_quiet_since(Some(at(0)), None, at(2)), None);
        assert_eq!(screen_quiet_since(Some(at(0)), None, at(3)), Some(at(0)));
        // Output after the idle prompt appeared starts the wait again.
        assert_eq!(screen_quiet_since(Some(at(0)), Some(at(2)), at(4)), None);
        assert_eq!(
            screen_quiet_since(Some(at(0)), Some(at(2)), at(5)),
            Some(at(2))
        );
    }

    mod screens {
        use super::*;
        use crate::tests::{add_display_only_terminal, init_test_with_window};
        use gpui::{Entity, TestAppContext, VisualTestContext};
        use std::{cell::Cell, rc::Rc};
        use terminal::Terminal;

        const PROMPT: &[u8] = b"\x1b]133;A\x07$ \x1b]133;B\x07";
        const FINISH: &[u8] = b"\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07";
        const RUN_CODEX: &[u8] = b"codex\r\n\x1b]633;E;codex\x07\x1b]133;C\x07";
        const RUN_CLAUDE: &[u8] = b"claude\r\n\x1b]633;E;claude\x07\x1b]133;C\x07";
        const IDLE_TITLE: &[u8] = b"\x1b]0;parser\x07";
        const NO_TITLE: &[u8] = b"\x1b]0;\x07";
        const WORKING_TITLE: &[u8] = "\x1b]0;\u{280b} parser\x07".as_bytes();
        const AFTER_ERROR: &str = include_str!(
            "../../agent_detection/test_screens/codex/idle--after-an-error.txt"
        );
        const STREAMING: &str = include_str!(
            "../../agent_detection/test_screens/codex/idle--streaming-answer-with-idle-title.txt"
        );
        const WORKING: &str =
            include_str!("../../agent_detection/test_screens/codex/working--timer.txt");
        const APPROVAL: &str = include_str!(
            "../../agent_detection/test_screens/codex/blocked--command-approval.txt"
        );

        struct Turn {
            terminal: Entity<Terminal>,
            view: Entity<TerminalView>,
            ends: Rc<Cell<usize>>,
            cx: VisualTestContext,
        }

        fn write(terminal: &Entity<Terminal>, bytes: &[u8], cx: &mut VisualTestContext) {
            terminal.update(cx, |terminal, cx| terminal.write_raw_output(bytes, cx));
            cx.run_until_parked();
        }

        /// The screen text of a test screen file, as the terminal gets it.
        fn screen_of(text: &str) -> Vec<u8> {
            // A checkout with CRLF line endings gives the file CRLFs.
            text.replace("\r\n", "\n")
                .split_once("---\n")
                .expect("no --- line")
                .1
                .replace('\n', "\r\n")
                .into_bytes()
        }

        fn hook(
            view: &Entity<TerminalView>,
            kind: AgentHookKind,
            sent_at_ms: u64,
            cx: &mut VisualTestContext,
        ) {
            view.update_in(cx, |view, window, cx| {
                view.agent_hook(
                    AgentHook {
                        kind,
                        sent_at_ms: Some(sent_at_ms),
                        session_id: None,
                        raw_session_id: None,
                        agent: Some("codex".to_string()),
                        working_directory: None,
                        background_tasks: None,
                    },
                    window,
                    cx,
                )
            });
        }

        /// The status after updating it, with the screen read afresh (it is
        /// read at most every SCREEN_READ_INTERVAL, which a test outruns).
        fn status(view: &Entity<TerminalView>, cx: &mut VisualTestContext) -> Option<AgentStatus> {
            view.update_in(cx, |view, window, cx| {
                view.agent_activity.screen_read_at = None;
                view.update_agent_status(window, cx)
            });
            shown(view, cx)
        }

        /// The status as it is, without updating it.
        fn shown(view: &Entity<TerminalView>, cx: &mut VisualTestContext) -> Option<AgentStatus> {
            view.read_with(cx, |view, _| view.agent_status().map(|(_, status)| status))
        }

        /// The agent printed something of its own: its view is told of that
        /// by an event a display-only terminal doesn't send, and a terminal
        /// just made counts its own first writes as answering input.
        fn printed(view: &Entity<TerminalView>, cx: &mut VisualTestContext) {
            view.update(cx, |view, _| {
                view.agent_activity.output_at = Some(Instant::now())
            });
        }

        fn idle_since(view: &Entity<TerminalView>, cx: &mut VisualTestContext) -> Option<Instant> {
            view.read_with(cx, |view, _| view.agent_activity.screen_idle_since)
        }

        fn ended_at(view: &Entity<TerminalView>, cx: &mut VisualTestContext) -> Option<Instant> {
            view.read_with(cx, |view, _| view.agent_activity.screen_ended_at)
        }

        fn notifications(view: &Entity<TerminalView>, cx: &mut VisualTestContext) -> usize {
            view.read_with(cx, |view, _| view.stop_notifications_for_test())
        }

        fn backdate(view: &Entity<TerminalView>, output_too: bool, cx: &mut VisualTestContext) {
            view.update(cx, |view, _| {
                view.backdate_screen_for_test(QUIET_AFTER, output_too)
            });
        }

        /// A prompt was submitted to the agent, in a terminal nobody looks
        /// at: another terminal has the focus.
        async fn turn_under_way(program: &[u8], cx: &mut TestAppContext) -> Turn {
            let (project, _workspace, window) = init_test_with_window(cx).await;
            let (_, terminal, view) = add_display_only_terminal(&project, window, false, false, cx);
            add_display_only_terminal(&project, window, true, false, cx);
            let mut cx = VisualTestContext::from_window(window.into(), cx);
            let ends = Rc::new(Cell::new(0));
            cx.update(|_, cx| {
                let ends = ends.clone();
                cx.subscribe(&view, move |_, event: &AgentTurnEvent, _| {
                    if *event == AgentTurnEvent::Ended {
                        ends.set(ends.get() + 1);
                    }
                })
                .detach();
            });
            write(&terminal, PROMPT, &mut cx);
            write(&terminal, program, &mut cx);
            hook(&view, AgentHookKind::PromptSubmitted, 1, &mut cx);
            Turn {
                terminal,
                view,
                ends,
                cx,
            }
        }

        /// The error screen has been up for 3 seconds, and the agent printed
        /// nothing since: the turn ended.
        async fn ended_turn(cx: &mut TestAppContext) -> Turn {
            let mut turn = turn_under_way(RUN_CODEX, cx).await;
            let cx = &mut turn.cx;
            write(&turn.terminal, IDLE_TITLE, cx);
            write(&turn.terminal, &screen_of(AFTER_ERROR), cx);
            assert_eq!(status(&turn.view, cx), Some(AgentStatus::Working));
            backdate(&turn.view, true, cx);
            assert_eq!(status(&turn.view, cx), Some(AgentStatus::Finished));
            turn
        }

        #[gpui::test]
        async fn test_idle_screen_ends_a_turn_without_a_stop(cx: &mut TestAppContext) {
            let Turn {
                terminal: _terminal,
                view,
                ends,
                mut cx,
            } = ended_turn(cx).await;
            let cx = &mut cx;
            // Done, not seen, notified once, decided by the screen.
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
            assert!(view.read_with(cx, |view, _| view.has_unseen_finish()));
            let explanation = view.read_with(cx, |view, _| view.agent_status_explanation());
            assert_eq!(
                explanation.and_then(|explanation| explanation.source),
                Some(StatusSource::ScreenOverHook)
            );

            // The stop that comes late doesn't end it or notify again.
            hook(&view, AgentHookKind::Stopped, 2, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
        }

        #[gpui::test]
        async fn test_the_recheck_timer_ends_the_turn(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CODEX, cx).await;
            let cx = &mut cx;
            write(&terminal, IDLE_TITLE, cx);
            write(&terminal, &screen_of(AFTER_ERROR), cx);
            // Nothing asks for the status after this: the timer it set does.
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            backdate(&view, true, cx);
            cx.executor().advance_clock(QUIET_AFTER * 2);
            cx.run_until_parked();
            assert_eq!(shown(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
        }

        #[gpui::test]
        async fn test_work_on_screen_before_three_seconds_keeps_working(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CODEX, cx).await;
            let cx = &mut cx;
            write(&terminal, IDLE_TITLE, cx);
            write(&terminal, &screen_of(AFTER_ERROR), cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert!(idle_since(&view, cx).is_some());
            // It retried: the title spins again, and the wait starts over.
            write(&terminal, WORKING_TITLE, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(idle_since(&view, cx), None);
            assert_eq!(ends.get(), 0);
        }

        #[gpui::test]
        async fn test_an_answer_streaming_under_an_idle_title_is_work(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CODEX, cx).await;
            let cx = &mut cx;
            write(&terminal, IDLE_TITLE, cx);
            write(&terminal, &screen_of(STREAMING), cx);
            printed(&view, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert!(idle_since(&view, cx).is_some());
            assert!(
                view.read_with(cx, |view, _| view.agent_activity.output_at.is_some()),
                "the agent's output wasn't seen"
            );
            // The idle title has lasted, but the agent keeps printing.
            backdate(&view, false, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ends.get(), 0);
            // Once it's quiet too, it's over.
            backdate(&view, true, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
        }

        #[gpui::test]
        async fn test_work_after_the_screen_ended_a_turn_is_working(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = ended_turn(cx).await;
            let cx = &mut cx;
            // It retried and works on.
            write(&terminal, WORKING_TITLE, cx);
            write(&terminal, &screen_of(WORKING), cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ended_at(&view, cx), None);
            assert_eq!(ends.get(), 1);
        }

        #[gpui::test]
        async fn test_a_vaguer_screen_doesnt_restart_an_ended_turn(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = ended_turn(cx).await;
            let cx = &mut cx;
            // The title is cleared: the screen no longer plainly shows the
            // idle prompt, but it shows no work either.
            write(&terminal, NO_TITLE, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert!(ended_at(&view, cx).is_some());
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
            assert!(view.read_with(cx, |view, _| view.has_unseen_finish()));
        }

        #[gpui::test]
        async fn test_a_new_prompt_after_the_screen_ended_a_turn_starts_one(
            cx: &mut TestAppContext,
        ) {
            let Turn {
                terminal: _terminal,
                view,
                ends,
                mut cx,
            } = ended_turn(cx).await;
            let cx = &mut cx;
            hook(&view, AgentHookKind::PromptSubmitted, 3, cx);
            assert_eq!(ended_at(&view, cx), None);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ends.get(), 1);
        }

        #[gpui::test]
        async fn test_a_restarted_agent_starts_afresh(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends: _ends,
                mut cx,
            } = ended_turn(cx).await;
            let cx = &mut cx;
            write(&terminal, FINISH, cx);
            write(&terminal, RUN_CODEX, cx);
            status(&view, cx);
            assert_eq!(ended_at(&view, cx), None);
        }

        #[gpui::test]
        async fn test_a_question_on_screen_is_still_a_question(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CODEX, cx).await;
            let cx = &mut cx;
            write(&terminal, IDLE_TITLE, cx);
            write(&terminal, &screen_of(APPROVAL), cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::NeedsInput));
            assert_eq!(idle_since(&view, cx), None);
            assert_eq!(ends.get(), 0);
        }

        #[gpui::test]
        async fn test_the_screen_counts_after_an_answered_question(
            cx: &mut TestAppContext,
        ) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CODEX, cx).await;
            let cx = &mut cx;
            write(&terminal, IDLE_TITLE, cx);
            write(&terminal, &screen_of(APPROVAL), cx);
            hook(&view, AgentHookKind::NeedsInput, 2, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::NeedsInput));
            // The answer, then the agent's own output a moment later.
            terminal.update(cx, |terminal, _| terminal.input(b"1".to_vec()));
            std::thread::sleep(Duration::from_millis(450));
            write(&terminal, &screen_of(AFTER_ERROR), cx);
            printed(&view, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            // The idle screen counts from here; the end itself needs 3
            // seconds of quiet after the answer, which a test can't skip
            // (the answer's time is the terminal's own).
            assert!(idle_since(&view, cx).is_some());
            assert_eq!(ends.get(), 0);
        }

        #[gpui::test]
        async fn test_claude_code_is_left_to_its_hooks(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CLAUDE, cx).await;
            let cx = &mut cx;
            write(&terminal, IDLE_TITLE, cx);
            write(
                &terminal,
                &screen_of(include_str!(
                    "../../agent_detection/test_screens/claude/idle--prompt.txt"
                )),
                cx,
            );
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(idle_since(&view, cx), None);
            assert_eq!(ends.get(), 0);
        }

        #[gpui::test]
        async fn test_waiting_for_background_tasks_goes_on_with_the_turn(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CLAUDE, cx).await;
            let cx = &mut cx;
            let working_since = |view: &Entity<TerminalView>, cx: &mut VisualTestContext| {
                view.read_with(cx, |view, _| view.agent_activity.working_since)
            };
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            let turn_started = working_since(&view, cx);
            assert!(turn_started.is_some());

            // Claude Code answered and waits at its prompt for a command it
            // runs in the background, quiet, in a terminal nobody looks at.
            write(&terminal, IDLE_TITLE, cx);
            write(
                &terminal,
                &screen_of(include_str!(
                    "../../agent_detection/test_screens/claude/idle--prompt.txt"
                )),
                cx,
            );
            hook(&view, AgentHookKind::BackgroundWait, 2, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            cx.executor().advance_clock(QUIET_AFTER * 10);
            cx.run_until_parked();
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            // A minute on, it says it waits for a prompt: still the turn.
            hook(&view, AgentHookKind::Idle, 3, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ends.get(), 0);
            assert_eq!(notifications(&view, cx), 0);
            assert!(!view.read_with(cx, |view, _| view.has_unseen_finish()));
            // The wait is part of the turn's time.
            assert_eq!(working_since(&view, cx), turn_started);

            // The command finished, which started Claude again; it answered
            // and stopped with nothing left in the background.
            hook(&view, AgentHookKind::Stopped, 4, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
            hook(&view, AgentHookKind::Stopped, 5, cx);
            hook(&view, AgentHookKind::Idle, 6, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
        }

        #[gpui::test]
        async fn test_esc_while_waiting_for_background_tasks_ends_it_once_quiet(
            cx: &mut TestAppContext,
        ) {
            let Turn {
                terminal: _terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CLAUDE, cx).await;
            let cx = &mut cx;
            hook(&view, AgentHookKind::BackgroundWait, 2, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            // Esc at Claude's prompt, which prints nothing after it: the
            // status is looked at again once it's been quiet.
            view.update_in(cx, |view, window, cx| {
                let escape = gpui::Keystroke::parse("escape").expect("a keystroke");
                view.process_keystroke(&escape, window, cx)
            });
            assert!(
                view.read_with(cx, |view, _| view.agent_activity.recheck.is_some()),
                "no recheck after Esc"
            );
            std::thread::sleep(QUIET_AFTER + Duration::from_millis(200));
            cx.executor().advance_clock(QUIET_AFTER * 2);
            cx.run_until_parked();
            assert_ne!(shown(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ends.get(), 1);
            // Only a reported stop is notified.
            assert_eq!(notifications(&view, cx), 0);
        }

        #[gpui::test]
        async fn test_a_wait_quiet_for_long_counts_as_stopped(cx: &mut TestAppContext) {
            let Turn {
                terminal: _terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CLAUDE, cx).await;
            let cx = &mut cx;
            // Claude left a dev server running in the background: it waits,
            // and nothing wakes it.
            hook(&view, AgentHookKind::BackgroundWait, 2, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert!(
                view.read_with(cx, |view, _| view.agent_activity.recheck.is_some()),
                "no recheck for the long quiet"
            );
            view.update(cx, |view, _| {
                view.backdate_hook_for_test(WAIT_QUIET_AFTER + Duration::from_secs(1))
            });
            assert_ne!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ends.get(), 1);
            // Not a stop it reported: no notification.
            assert_eq!(notifications(&view, cx), 0);

            // Started again after all: it prints, answers and stops.
            printed(&view, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            hook(&view, AgentHookKind::Stopped, 3, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 2);
            assert_eq!(notifications(&view, cx), 1);
        }

        #[gpui::test]
        async fn test_a_stop_before_the_long_quiet_ends_a_wait_as_usual(cx: &mut TestAppContext) {
            let Turn {
                terminal: _terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CLAUDE, cx).await;
            let cx = &mut cx;
            hook(&view, AgentHookKind::BackgroundWait, 2, cx);
            view.update(cx, |view, _| {
                view.backdate_hook_for_test(WAIT_QUIET_AFTER - Duration::from_secs(60))
            });
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(notifications(&view, cx), 0);
            hook(&view, AgentHookKind::Stopped, 3, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
        }

        #[gpui::test]
        async fn test_a_new_prompt_while_waiting_for_background_tasks(cx: &mut TestAppContext) {
            let Turn {
                terminal: _terminal,
                view,
                ends,
                mut cx,
            } = turn_under_way(RUN_CLAUDE, cx).await;
            let cx = &mut cx;
            hook(&view, AgentHookKind::BackgroundWait, 2, cx);
            hook(&view, AgentHookKind::PromptSubmitted, 3, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            hook(&view, AgentHookKind::BackgroundWait, 4, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ends.get(), 0);
            assert_eq!(notifications(&view, cx), 0);
            hook(&view, AgentHookKind::Stopped, 5, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
        }

        /// The agent's reports as its hook writes them, with the terminal's
        /// key: the background-tasks report, if any, then the report.
        fn report(terminal: &Entity<Terminal>, reports: &[&str], cx: &mut VisualTestContext) {
            let output: String = reports
                .iter()
                .map(|report| format!("\x1b]6973;agent;nonce=g87;{report}\x07"))
                .collect();
            write(terminal, output.as_bytes(), cx);
        }

        /// Claude Code runs in a terminal Solo set up (its shell has the key
        /// `g87`), nobody looks at, and reported a prompt as its hook does.
        async fn claude_turn_under_way(cx: &mut TestAppContext) -> Turn {
            let (project, _workspace, window) = init_test_with_window(cx).await;
            let (_, terminal, view) = add_display_only_terminal(&project, window, false, false, cx);
            add_display_only_terminal(&project, window, true, false, cx);
            let mut cx = VisualTestContext::from_window(window.into(), cx);
            let ends = Rc::new(Cell::new(0));
            cx.update(|_, cx| {
                let ends = ends.clone();
                cx.subscribe(&view, move |_, event: &AgentTurnEvent, _| {
                    if *event == AgentTurnEvent::Ended {
                        ends.set(ends.get() + 1);
                    }
                })
                .detach();
            });
            terminal.update(&mut cx, |terminal, _| terminal.set_shell_nonce("g87"));
            write(&terminal, PROMPT, &mut cx);
            write(
                &terminal,
                b"claude\r\n\x1b]633;E;claude;g87\x07\x1b]133;C\x07",
                &mut cx,
            );
            report(&terminal, &["prompt;1"], &mut cx);
            assert_eq!(status(&view, &mut cx), Some(AgentStatus::Working));
            Turn {
                terminal,
                view,
                ends,
                cx,
            }
        }

        /// Makes the agent's last hook report count as `by` older, not its
        /// output.
        fn backdate_report(view: &Entity<TerminalView>, by: Duration, cx: &mut VisualTestContext) {
            view.update(cx, |view, _| {
                let hook = view.agent_activity.hook.as_mut().expect("no report");
                hook.received_at = hook.received_at.checked_sub(by).expect("too far back");
            });
        }

        fn why(view: &Entity<TerminalView>, chinese: bool, cx: &mut VisualTestContext) -> String {
            view.read_with(cx, |view, _| {
                view.agent_status_explanation()
                    .expect("no agent")
                    .text(chinese)
            })
        }

        /// SOLO: Claude Code waits for a subagent, which wakes it with a
        /// prompt report: its output meanwhile (the summary it shows when
        /// you come back) doesn't put off the wait's end, 10 minutes after
        /// the report, which isn't notified; waking it starts a turn as
        /// usual, whose stop is notified once (G87).
        #[gpui::test]
        async fn test_output_doesnt_put_off_a_wait_for_subagents(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = claude_turn_under_way(cx).await;
            let cx = &mut cx;
            report(
                &terminal,
                &["tasks;2;;;2;subagent:running,shell:completed", "wait;2"],
                cx,
            );
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            // It prints a while later, and 10 minutes after its report it
            // counts as stopped all the same.
            printed(&view, cx);
            backdate_report(&view, WAIT_QUIET_AFTER - Duration::from_secs(60), cx);
            printed(&view, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            backdate_report(&view, Duration::from_secs(61), cx);
            assert_ne!(status(&view, cx), Some(AgentStatus::Working));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 0);
            // "Why" says what it waits for, and how the wait ends.
            let text = why(&view, true, cx);
            assert!(
                text.contains(
                    "等后台任务：subagent:running,shell:completed（从上报起满 10 分钟算空闲"
                ),
                "{text}"
            );

            // The subagent wakes it: a new turn, whose stop is notified once.
            report(&terminal, &["prompt;3"], cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            report(&terminal, &["stop;4"], cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 2);
            assert_eq!(notifications(&view, cx), 1);
            assert!(!why(&view, false, cx).contains("background tasks"));
        }

        /// SOLO: a wait for a command in the background, which may wake
        /// Claude Code without a prompt report, goes by its output as before
        /// (G87).
        #[gpui::test]
        async fn test_output_puts_off_a_wait_for_commands(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = claude_turn_under_way(cx).await;
            let cx = &mut cx;
            report(
                &terminal,
                &["tasks;2;;;2;subagent:running,shell:running", "wait;2"],
                cx,
            );
            backdate_report(&view, WAIT_QUIET_AFTER + Duration::from_secs(1), cx);
            printed(&view, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            assert!(
                why(&view, false, cx).contains(
                    "Waiting for background tasks: subagent:running,shell:running (idle after 10 minutes without output)"
                ),
                "{}",
                why(&view, false, cx)
            );
            assert_eq!(ends.get(), 0);
        }

        /// SOLO: Claude Code stops with only tasks that ended in its list (a
        /// foreground subagent that finished): the turn ends at once, and
        /// "why" says what it listed (G87).
        #[gpui::test]
        async fn test_a_stop_listing_only_ended_tasks_ends_the_turn(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = claude_turn_under_way(cx).await;
            let cx = &mut cx;
            report(
                &terminal,
                &["tasks;2;;;1;subagent:completed", "stop;2"],
                cx,
            );
            assert_eq!(status(&view, cx), Some(AgentStatus::Finished));
            assert_eq!(ends.get(), 1);
            assert_eq!(notifications(&view, cx), 1);
            let text = why(&view, true, cx);
            assert!(text.contains("停止（本轮结束）"), "{text}");
            assert!(
                text.contains("后台任务都已结束，不算在等：subagent:completed"),
                "{text}"
            );

            // A minute later it says it's idle, listing nothing: "why" still
            // says what the stop listed.
            report(&terminal, &["idle;3"], cx);
            let text = why(&view, true, cx);
            assert!(text.contains("最后一次 hook 上报：空闲"), "{text}");
            assert!(
                text.contains("后台任务都已结束，不算在等：subagent:completed"),
                "{text}"
            );
            assert_eq!(notifications(&view, cx), 1);

            // The next prompt starts a turn: the list is the last turn's.
            report(&terminal, &["prompt;4"], cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            let text = why(&view, true, cx);
            assert!(!text.contains("后台任务"), "{text}");
        }

        /// SOLO: a wait from an older hook, without the list: as before,
        /// and "why" says it wasn't listed (G87).
        #[gpui::test]
        async fn test_a_wait_without_its_list_goes_by_output(cx: &mut TestAppContext) {
            let Turn {
                terminal,
                view,
                ends,
                mut cx,
            } = claude_turn_under_way(cx).await;
            let cx = &mut cx;
            report(&terminal, &["wait;2"], cx);
            backdate_report(&view, WAIT_QUIET_AFTER + Duration::from_secs(1), cx);
            printed(&view, cx);
            assert_eq!(status(&view, cx), Some(AgentStatus::Working));
            let text = why(&view, true, cx);
            assert!(text.contains("等后台任务（本轮未结束）"), "{text}");
            assert!(text.contains("hook 没有列出是哪些"), "{text}");
            assert_eq!(ends.get(), 0);
        }

        #[gpui::test]
        async fn test_commands_that_run_no_session_have_no_agent_status(cx: &mut TestAppContext) {
            let (project, _workspace, window) = init_test_with_window(cx).await;
            for command in ["codex login", "claude doctor", "claude --version"] {
                let (_, terminal, view) =
                    add_display_only_terminal(&project, window, false, false, cx);
                let cx = &mut VisualTestContext::from_window(window.into(), cx);
                write(&terminal, PROMPT, cx);
                write(
                    &terminal,
                    format!("{command}\r\n\x1b]633;E;{command}\x07\x1b]133;C\x07Signing in\r\n")
                        .as_bytes(),
                    cx,
                );
                printed(&view, cx);
                assert_eq!(status(&view, cx), None, "{command}");
                assert!(
                    !view.read_with(cx, |view, cx| view.runs_agent(cx)),
                    "{command}"
                );
            }
        }
    }
}
