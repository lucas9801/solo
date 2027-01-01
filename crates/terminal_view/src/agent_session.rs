//! SOLO: the session of the AI agent running in a terminal, read from the
//! agent's own records (see the `agent_sessions` crate) rather than from the
//! screen.
//!
//! The session is found, surest first, by the session id the agent's hook
//! reported, by the agent process below the terminal's shell, or as the one in
//! the terminal's directory written to since the agent started. When that
//! last guess is ambiguous, "Choose Agent Session" lets the user pick.

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use agent_sessions::{
    AgentAdapter, AgentKind, AgentSession, AgentSessionEvent, MatchedBy, ReportedContext,
    ResponseSummary, ResponseTiming, SessionLaunch, SessionLocation, SessionState, TerminalProbe,
    TranscriptReader,
};
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Stateful, Subscription, Task, WeakEntity, Window, actions,
};
use picker::{Picker, PickerDelegate};
use terminal::shell_integration::{
    AgentContextReport, AgentModelSwitch, AgentResponse, AgentSessionId, CommandBlock,
};
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::ModalView;

use crate::{
    TerminalView,
    agent_tab::{
        context_color, context_hsla, format_first_token, format_speed, format_tokens_short,
        format_work_time, render_context_bar, short_model,
    },
    voice_row::VoiceRow,
};

actions!(
    terminal,
    [
        /// Picks which of its agent's recorded sessions the terminal runs, for
        /// when Solo can't tell.
        ChooseAgentSession,
    ]
);

/// SOLO: how high the usage bar is.
pub(crate) const USAGE_BAR_HEIGHT: Rems = rems(22. / 16.);
/// How long to wait before looking for a session again after not finding one.
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How often Copilot CLI's telemetry file is read.
const COPILOT_TELEMETRY_POLL: Duration = Duration::from_secs(1);
/// A session whose first prompt came this long before the agent's run
/// started was resumed: its earlier turns' time isn't known.
const RESUMED_SLACK: Duration = Duration::from_secs(5);
/// SOLO: how many sessions' reported contexts a terminal keeps.
const MAX_REPORTED_SESSIONS: usize = 16;

/// SOLO: what's shown of how the agent works, besides its tokens: its
/// reasoning effort, how fast its model answers, and how long it worked.
/// Each is `None` when it can't be told for sure.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AgentMetrics {
    pub effort: Option<String>,
    pub responses: ResponseSummary,
    /// The turn under way, or else the last one.
    pub turn_time: Option<Duration>,
    /// All the session's turns.
    pub session_time: Option<Duration>,
}

/// The agent session a terminal runs.
#[derive(Default)]
pub(crate) struct AgentSessionBinding {
    session: Option<Entity<AgentSession>>,
    /// When the agent run the session belongs to started.
    run_started_at: Option<Instant>,
    /// The session id the agent's hook last reported.
    reported: Option<AgentSessionId>,
    /// SOLO: whether the agent's hooks will report one, as Codex's do from
    /// its first turn on.
    hooked: bool,
    /// SOLO: when the command had started that ran when the hooks were last
    /// heard of: the agent.
    hooks_in: Option<Instant>,
    /// SOLO: when the last command started, as of when its session was first
    /// looked for.
    kept_for: Option<Instant>,
    /// The session the user picked for this run.
    chosen: Option<SessionLocation>,
    last_attempt: Option<Instant>,
    finding: bool,
    /// SOLO: what the agent's hooks reported of its sessions' context, the
    /// last reported last. A session's reports can come before it's found.
    reported_contexts: Vec<SessionContext>,
    /// SOLO: when the last command started, as of when the session was told
    /// how its agent was started.
    launched_at: Option<Instant>,
    _subscription: Option<Subscription>,
    /// SOLO: the files the session touched, for the links hovered or
    /// clicked, until the session records another tool call.
    pub(crate) touched_files: std::cell::RefCell<Option<crate::session_files::TouchedFilesCache>>,
}

impl AgentSessionBinding {
    /// SOLO: the session, unless it's a guess, an earlier run reported it, or
    /// the agent has reported another since: one can be reported before it has
    /// a transcript (Claude Code writes it once the first prompt is sent), and
    /// is looked for until it does.
    fn sure_session(&self, cx: &App) -> Option<&Entity<AgentSession>> {
        self.session.as_ref().filter(|session| {
            let location = session.read(cx).location();
            match (&location.matched_by, self.reported) {
                (MatchedBy::Recent { .. }, _) | (MatchedBy::Reported, None) => false,
                (_, None) => true,
                (_, Some(reported)) => reported.to_string() == location.session_id,
            }
        })
    }
}

/// SOLO: what the agent's hooks reported of one session's context.
#[derive(Default)]
struct SessionContext {
    /// In lower case.
    session_id: String,
    /// When the last report was sent, in milliseconds since the epoch.
    sent_at_ms: Option<u64>,
    reported: ReportedContext,
}

/// The agent a terminal runs or last ran, and what's known to find its session.
struct AgentRun {
    adapter: &'static dyn AgentAdapter,
    probe: TerminalProbe,
    started_at: Option<Instant>,
}

/// SOLO: the last command started in `terminal`, running or not.
fn last_started_command(terminal: &terminal::Terminal) -> Option<&CommandBlock> {
    terminal
        .shell_integration()
        .blocks()
        .iter()
        .rev()
        .find(|block| block.started_at.is_some())
}

impl TerminalView {
    /// The session of the agent this terminal runs or last ran, once found.
    /// Look for it with [`Self::find_agent_session`].
    pub fn agent_session(&self) -> Option<&Entity<AgentSession>> {
        self.agent_session.session.as_ref()
    }

    /// SOLO: whether the running agent's usage is to be shown outside the
    /// tooltip (`agent_usage_display`).
    fn shows_agent_usage(&self, cx: &App) -> bool {
        use settings::Settings as _;
        let display =
            terminal::terminal_settings::TerminalSettings::get_global(cx).agent_usage_display;
        display == terminal::terminal_settings::AgentUsageDisplay::Always
            && self
                .agent_status()
                .is_some_and(|(_, status)| status.is_running())
    }

    /// SOLO: the usage of the agent running in this terminal, when it's to
    /// be shown outside the tooltip (`agent_usage_display`).
    fn shown_agent_usage(&self, cx: &App) -> Option<agent_sessions::UsageSummary> {
        if !self.shows_agent_usage(cx) {
            return None;
        }
        Some(self.agent_session()?.read(cx).state().usage.clone())
    }

    /// SOLO: the thin bar at the bottom of an agent's terminal with its
    /// context and token usage, how fast its model answers and how long it
    /// worked (see [`usage_bar`]).
    ///
    /// When it's the one with the voice button (`voice`) it shows without any
    /// usage too, and turns into the recording.
    pub(crate) fn render_agent_usage_bar(
        &self,
        voice: Option<&VoiceRow>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.shows_agent_usage(cx) {
            return None;
        }
        if let Some(recording) = voice.and_then(|voice| voice.recording_bar(window, cx)) {
            return Some(recording);
        }
        let session = self.agent_session().map(|session| session.read(cx));
        let usage = session.map(|session| &session.state().usage);
        let contents = UsageBar::new(usage, &self.agent_metrics(cx));
        let button = voice.and_then(|voice| self.render_voice_button(voice, cx));
        if contents.is_none() && button.is_none() {
            return None;
        }
        Some(usage_bar(contents.as_ref(), button, cx).into_any_element())
    }

    /// SOLO: the agent's effort, how fast its model answers and how long it
    /// worked, from the surest source for the agent: its own records (Claude
    /// Code's transcript, Codex's telemetry, Codex's rollout for the effort),
    /// else what it reported (OpenCode, through Solo's plugin) or Copilot
    /// CLI's telemetry file. The times are from its status.
    pub(crate) fn agent_metrics(&self, cx: &App) -> AgentMetrics {
        let now = Instant::now();
        let activity = &self.agent_activity;
        let session = self.agent_session().map(|session| session.read(cx));
        let state = session.map(|session| session.state());
        let mut responses = state
            .map(|state| state.responses.summary())
            .filter(|summary| !summary.is_empty());
        let mut effort = state.and_then(|state| state.effort.clone());
        if let Some(session) = session
            && session.location().agent == AgentKind::Codex
            && let Some(receiver) = agent_sessions::codex_otel::running_receiver()
        {
            let conversation = &session.location().session_id;
            responses = responses.or_else(|| receiver.summary(conversation));
            effort = effort.or_else(|| receiver.effort(conversation));
        }
        let responses = responses.unwrap_or_else(|| activity.responses.summary());
        let effort = effort.or_else(|| activity.reported_effort.clone());
        // A resumed session's earlier turns weren't timed: no total then.
        let resumed = state
            .and_then(|state| state.first_prompt_at_ms())
            .map(|first_prompt| {
                let run_started = self
                    .agent_run_started_at()
                    .and_then(|started_at| SystemTime::now().checked_sub(started_at.elapsed()))
                    .and_then(|started_at| started_at.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|since_epoch| since_epoch.as_millis() as i64);
                run_started.is_none_or(|run_started| {
                    first_prompt < run_started - RESUMED_SLACK.as_millis() as i64
                })
            });
        AgentMetrics {
            effort,
            responses,
            turn_time: activity.clock.turn(now),
            session_time: activity
                .clock
                .session(now)
                .filter(|_| resumed != Some(true)),
        }
    }

    /// SOLO: the agent (OpenCode, through Solo's plugin) reported how fast
    /// its model answered a request.
    pub(crate) fn agent_response_reported(
        &mut self,
        response: &AgentResponse,
        cx: &mut Context<Self>,
    ) {
        let activity = &mut self.agent_activity;
        let timing = ResponseTiming {
            first_token: response.first_token_ms.map(Duration::from_millis),
            output_tokens: response.output_tokens,
            generation: response.generation_ms.map(Duration::from_millis),
        };
        if timing.first_token.is_some() || timing.generation.is_some() {
            let key = activity.responses.len().to_string();
            activity.responses.record(&key, timing, false);
        }
        if let Some(effort) = &response.effort {
            activity.reported_effort = Some(effort.clone());
        }
        cx.notify();
    }

    /// SOLO: the agent's hook reported how much context its session has room
    /// for: it counts for that session only.
    pub(crate) fn agent_context_reported(
        &mut self,
        report: &AgentContextReport,
        cx: &mut Context<Self>,
    ) {
        let session_id = report.raw_session_id.to_lowercase();
        // A report can't make the ones sent from now on late.
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok());
        let sent_at_ms = report
            .sent_at_ms
            .map(|sent_at| now_ms.map_or(sent_at, |now| sent_at.min(now)));

        let contexts = &mut self.agent_session.reported_contexts;
        let mut context = match contexts
            .iter()
            .position(|context| context.session_id == session_id)
        {
            Some(ix) => contexts.remove(ix),
            None => SessionContext {
                session_id: session_id.clone(),
                ..Default::default()
            },
        };
        let is_late = context
            .sent_at_ms
            .zip(sent_at_ms)
            .is_some_and(|(last, sent_at)| sent_at < last);
        if !is_late {
            context.sent_at_ms = sent_at_ms.or(context.sent_at_ms);
            context.reported.add(&report.context);
        }
        contexts.push(context);
        if contexts.len() > MAX_REPORTED_SESSIONS {
            contexts.remove(0);
        }
        if is_late {
            return;
        }

        self.refresh_agent_launch(cx);
        if let Some(session) = &self.agent_session.session {
            session.update(cx, |session, cx| {
                if session
                    .location()
                    .session_id
                    .eq_ignore_ascii_case(&session_id)
                {
                    session.context_reported(&report.context, cx);
                }
            });
        }
    }

    /// SOLO: tells the session how its agent was started, which decides how
    /// much context it has room for.
    fn refresh_agent_launch(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.agent_session.session.clone() else {
            return;
        };
        let starts_agent = |command: &str| agent_sessions::adapter_for_command(command).is_some();
        let terminal = self.terminal.read(cx);
        let last_command = last_started_command(terminal);
        let mut launch = SessionLaunch {
            working_directory: self
                .agent_reported_directory()
                .cloned()
                .or_else(|| last_command?.working_directory.clone())
                .or_else(|| terminal.working_directory()),
            ..Default::default()
        };
        // A terminal connected again to its host knows what runs from the
        // processes. Else it's the last command, if that names the agent (it
        // can start it otherwise, by an alias, say): what an earlier one
        // started has ended, and its options with it.
        if let Some(program) = terminal
            .reconnected_programs()
            .iter()
            .find(|program| starts_agent(&program.command))
        {
            launch.arguments = program.arguments.clone();
        } else if let Some(block) = last_command {
            launch.started_at = block.started_at;
            launch.arguments = block
                .command
                .as_deref()
                .filter(|command| starts_agent(command))
                .map(agent_sessions::command_arguments)
                .unwrap_or_default();
        }
        self.agent_session.launched_at = last_command.and_then(|block| block.started_at);
        session.update(cx, |session, cx| session.set_launch(launch, cx));
    }

    /// SOLO: the agent's hook reported it switched its model (Claude Code's
    /// `PostModelSwitch`): the session shows it at once, with the same
    /// context, until its transcript records an answer to a request sent
    /// after it, or one on the model switched to (G89). As with the agent's
    /// other hook reports, the session id it names is the session the
    /// terminal follows from then on, once that session's transcript is
    /// found; the switch applies to the session the terminal then follows if
    /// it's the one named, and else is ignored (the named session's
    /// transcript not found).
    pub(crate) fn agent_model_switched(
        &mut self,
        switch: AgentModelSwitch,
        cx: &mut Context<Self>,
    ) {
        if let Some(session_id) = switch.session_id {
            self.agent_session_reported(session_id, cx);
        }
        let find = self.find_agent_session(cx);
        cx.spawn(async move |_, cx| {
            let Some(session) = find.await else {
                log::debug!("agent model switch without a session, ignored");
                return;
            };
            session.update(cx, |session, cx| {
                let same_session = switch.raw_session_id.as_deref().is_none_or(|reported| {
                    reported.eq_ignore_ascii_case(&session.location().session_id)
                });
                if same_session {
                    session.model_switched(switch.model, switch.sent_at_ms, cx);
                } else {
                    log::debug!("agent model switch for another session, ignored");
                }
            });
        })
        .detach();
    }

    /// SOLO: while Copilot CLI runs, reads what it appends to the telemetry
    /// file Solo gave this terminal (see
    /// `terminal::shell_integration::integrate_copilot`).
    pub(crate) fn keep_copilot_telemetry(&mut self, cx: &mut Context<Self>) {
        if self.agent_activity.copilot_telemetry.is_some()
            || self
                .agent_status()
                .is_none_or(|(name, _)| !name.eq_ignore_ascii_case("copilot"))
        {
            return;
        }
        let Some(path) = self
            .terminal
            .read(cx)
            .shell_integration()
            .terminal_id()
            .and_then(terminal::shell_integration::copilot_telemetry_file)
        else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            let mut reader = TranscriptReader::from_end(path);
            let mut spans = 0usize;
            loop {
                cx.background_executor().timer(COPILOT_TELEMETRY_POLL).await;
                let (returned, timings) = cx
                    .background_spawn(async move {
                        let timings = reader
                            .read_new_lines()
                            .map(|new_lines| {
                                new_lines
                                    .lines
                                    .iter()
                                    .flat_map(|line| agent_sessions::copilot_otel::parse_line(line))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        (reader, timings)
                    })
                    .await;
                reader = returned;
                let updated = this.update(cx, |this, cx| {
                    if timings.is_empty() {
                        return;
                    }
                    for (id, timing) in timings {
                        spans += 1;
                        let key = id.unwrap_or_else(|| format!("span-{spans}"));
                        this.agent_activity.responses.record(&key, timing, false);
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });
        self.agent_activity.copilot_telemetry = Some(task);
    }

    /// SOLO: how full the running agent's context is, for its tab.
    pub(crate) fn agent_context_fraction(&self, cx: &App) -> Option<f64> {
        self.shown_agent_usage(cx)?.context_fraction()
    }

    /// Whether an AI agent runs or ran in this terminal, so it may have a
    /// session.
    pub(crate) fn has_run_agent(&self, cx: &App) -> bool {
        self.agent_session.session.is_some() || self.agent_run(cx).is_some()
    }

    fn agent_run(&self, cx: &App) -> Option<AgentRun> {
        let terminal = self.terminal.read(cx);
        let block = terminal
            .shell_integration()
            .blocks()
            .iter()
            .rev()
            .filter(|block| block.started_at.is_some())
            .find(|block| {
                block
                    .command
                    .as_deref()
                    .is_some_and(|command| agent_sessions::adapter_for_command(command).is_some())
            });
        let (command, started_at, working_directory) = match block {
            Some(block) => (
                block.command.clone()?,
                block.started_at,
                block.working_directory.clone(),
            ),
            // Without shell integration, go by the foreground process.
            None => (terminal.foreground_process_command_name()?, None, None),
        };
        let adapter = agent_sessions::adapter_for_command(&command)?;
        let probe = TerminalProbe {
            // SOLO: the agent's own, when it said (a resumed session can work
            // elsewhere), where its sessions are kept.
            working_directory: self
                .agent_reported_directory()
                .cloned()
                .or(working_directory)
                .or_else(|| terminal.working_directory()),
            command: Some(command),
            started_at: started_at
                .and_then(|started_at| SystemTime::now().checked_sub(started_at.elapsed())),
            shell_pid: terminal
                .pid_getter()
                .map(|pid_getter| pid_getter.fallback_pid().as_u32()),
            reported_session_id: self.agent_session.reported.map(|id| id.to_string()),
        };
        Some(AgentRun {
            adapter,
            probe,
            started_at,
        })
    }

    /// Finds the session of the agent this terminal runs or last ran, in the
    /// background. One matched for sure is kept for as long as the agent runs.
    pub fn find_agent_session(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<AgentSession>>> {
        let Some(mut run) = self.agent_run(cx) else {
            return Task::ready(self.agent_session.session.clone());
        };
        let binding = &mut self.agent_session;
        if binding.run_started_at != run.started_at {
            binding.run_started_at = run.started_at;
            binding.chosen = None;
            // SOLO: what the hooks of an earlier run said.
            if binding.hooks_in < run.started_at {
                binding.reported = None;
                binding.hooked = false;
                run.probe.reported_session_id = None;
            }
            // SOLO: nor is another agent's session this one's.
            if binding.session.as_ref().is_some_and(|session| {
                let location = session.read(cx).location();
                location.matched_by != MatchedBy::Reported || location.agent != run.adapter.kind()
            }) {
                binding.session = None;
                binding._subscription = None;
            }
        }
        if let Some(session) = binding.sure_session(cx) {
            return Task::ready(Some(session.clone()));
        }
        if let Some(chosen) = binding.chosen.clone() {
            return Task::ready(Some(self.set_agent_session(chosen, cx)));
        }
        binding.last_attempt = Some(Instant::now());
        binding.finding = true;
        let AgentRun { adapter, probe, .. } = run;
        let find = cx.background_spawn(async move { adapter.find_session(&probe) });
        cx.spawn(async move |this, cx| {
            let location = find.await;
            this.update(cx, |this, cx| {
                this.agent_session.finding = false;
                this.agent_session_found(location, cx)
            })
            .ok()
            .flatten()
        })
    }

    /// SOLO: a guess isn't the session the agent reported, which isn't
    /// recorded yet: it would be that of another terminal, as it is while the
    /// agent starts. The last run's isn't replaced by one either, when the
    /// hooks will tell.
    fn agent_session_found(
        &mut self,
        location: Option<SessionLocation>,
        cx: &mut Context<Self>,
    ) -> Option<Entity<AgentSession>> {
        let is_guess =
            |location: &SessionLocation| matches!(location.matched_by, MatchedBy::Recent { .. });
        let binding = &self.agent_session;
        let is_starting = binding
            .run_started_at
            .is_some_and(|started_at| started_at.elapsed() < RETRY_AFTER);
        let keeps_last = binding.hooked
            && binding
                .session
                .as_ref()
                .is_some_and(|session| !is_guess(session.read(cx).location()));
        let takes_guesses = binding.reported.is_none() && !is_starting && !keeps_last;
        match location {
            Some(location) if takes_guesses || !is_guess(&location) => {
                Some(self.set_agent_session(location, cx))
            }
            _ => self.agent_session.session.clone(),
        }
    }

    pub(crate) fn set_agent_session(
        &mut self,
        location: SessionLocation,
        cx: &mut Context<Self>,
    ) -> Entity<AgentSession> {
        if let Some(session) = &self.agent_session.session
            && session.read(cx).location().path == location.path
            && session.read(cx).location().matched_by == location.matched_by
        {
            return session.clone();
        }
        log::debug!(
            "terminal agent session: {} ({:?})",
            location.session_id,
            location.matched_by
        );
        // SOLO: another session in the same run (`/clear`, say) counts its
        // time afresh.
        if let Some(previous) = &self.agent_session.session
            && previous.read(cx).location().session_id != location.session_id
        {
            self.agent_activity.clock.restart_session();
        }
        let session = cx.new(|cx| AgentSession::new(location, cx));
        self.agent_session._subscription = Some(cx.subscribe(&session, Self::agent_session_event));
        self.agent_session.session = Some(session.clone());
        self.refresh_agent_launch(cx);
        session.update(cx, |session, cx| {
            let session_id = session.location().session_id.to_lowercase();
            if let Some(context) = self
                .agent_session
                .reported_contexts
                .iter()
                .find(|context| context.session_id == session_id)
            {
                session.set_reported_context(context.reported.clone(), cx);
            }
        });
        session
    }

    /// The session changed: its usage shows on the tab and the usage bar.
    fn agent_session_event(
        &mut self,
        _: Entity<AgentSession>,
        _: &AgentSessionEvent,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
    }

    /// The agent's hook reported its session id.
    pub(crate) fn agent_session_reported(
        &mut self,
        session_id: AgentSessionId,
        cx: &mut Context<Self>,
    ) {
        let run = last_started_command(self.terminal.read(cx)).and_then(|block| block.started_at);
        let binding = &mut self.agent_session;
        if binding.reported == Some(session_id) && binding.hooks_in == run {
            return;
        }
        binding.reported = Some(session_id);
        binding.hooks_in = run;
        // A guess made before it said so.
        if binding.session.as_ref().is_some_and(|session| {
            let location = session.read(cx).location();
            matches!(location.matched_by, MatchedBy::Recent { .. })
                && location.session_id != session_id.to_string()
        }) {
            binding.session = None;
            binding._subscription = None;
        }
        self.find_agent_session(cx).detach();
    }

    /// SOLO: the shell started the agent with Solo's hooks, or without.
    pub(crate) fn agent_session_hooks_known(&mut self, hooked: bool, cx: &mut Context<Self>) {
        let run = last_started_command(self.terminal.read(cx)).and_then(|block| block.started_at);
        let binding = &mut self.agent_session;
        if binding.hooks_in != run {
            binding.reported = None;
        }
        binding.hooked = hooked;
        binding.hooks_in = run;
    }

    /// SOLO: the agent's turn ended, so its session is recorded by now: it's
    /// looked for at once if it wasn't found, as nothing may follow.
    pub(crate) fn agent_turn_recorded(&mut self, cx: &mut Context<Self>) {
        if !self.agent_session.finding && self.agent_session.sure_session(cx).is_none() {
            self.find_agent_session(cx).detach();
        }
    }

    /// Keeps looking for the session of a running agent until one is found
    /// for sure.
    pub(crate) fn keep_agent_session(&mut self, cx: &mut Context<Self>) {
        // SOLO: started again in the same session: with other options.
        let started_at =
            last_started_command(self.terminal.read(cx)).and_then(|block| block.started_at);
        if started_at != self.agent_session.launched_at {
            self.refresh_agent_launch(cx);
        }
        let binding = &mut self.agent_session;
        if binding.finding {
            return;
        }
        // SOLO: another run, whose session may be another.
        let is_new_run = binding.kept_for != started_at;
        binding.kept_for = started_at;
        if !is_new_run
            && binding
                .last_attempt
                .is_some_and(|attempt| attempt.elapsed() < RETRY_AFTER)
        {
            return;
        }
        if is_new_run || binding.sure_session(cx).is_none() {
            self.find_agent_session(cx).detach();
        }
    }

    /// The text of the latest answer of the agent this terminal runs, as the
    /// agent recorded it.
    pub fn latest_agent_answer(&mut self, cx: &mut Context<Self>) -> Task<Option<String>> {
        let find = self.find_agent_session(cx);
        cx.spawn(async move |_, cx| {
            let session = find.await?;
            agent_answers(&session, 1, cx).await?.into_iter().next()
        })
    }

    pub(crate) fn choose_agent_session(
        &mut self,
        _: &ChooseAgentSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.agent_run(cx) else {
            self.show_agent_session_toast(
                util::i18n::tr(
                    "No AI agent has run in this terminal",
                    "这个终端里没有运行过 AI agent",
                ),
                cx,
            );
            return;
        };
        let Some(working_directory) = run.probe.working_directory.clone() else {
            return;
        };
        let adapter = run.adapter;
        let current = self
            .agent_session
            .session
            .as_ref()
            .map(|session| session.read(cx).location().path.clone());
        let list = cx.background_spawn(async move {
            adapter
                .sessions_in(&working_directory)
                .into_iter()
                .map(|location| {
                    let description = adapter.describe_session(&location);
                    (location, description)
                })
                .collect::<Vec<_>>()
        });
        let terminal_view = cx.weak_entity();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let sessions = list.await;
            if sessions.is_empty() {
                this.update(cx, |this, cx| {
                    this.show_agent_session_toast(
                        util::i18n::tr(
                            "The agent has no recorded sessions for this directory",
                            "这个目录下没有 agent 的会话记录",
                        ),
                        cx,
                    )
                })
                .ok();
                return;
            }
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        AgentSessionPicker::new(terminal_view, sessions, current, window, cx)
                    })
                })
                .ok();
        })
        .detach();
    }

    fn show_agent_session_toast(&self, message: &'static str, cx: &mut Context<Self>) {
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                workspace.show_toast(
                    workspace::Toast::new(
                        workspace::notifications::NotificationId::unique::<ChooseAgentSession>(),
                        message,
                    )
                    .autohide(),
                    cx,
                )
            });
        }
    }

    pub(crate) fn agent_session_chosen(
        &mut self,
        location: SessionLocation,
        cx: &mut Context<Self>,
    ) {
        let location = SessionLocation {
            matched_by: MatchedBy::Chosen,
            ..location
        };
        self.agent_session.chosen = Some(location.clone());
        self.set_agent_session(location, cx);
        cx.emit(workspace::item::ItemEvent::UpdateTab);
        cx.notify();
    }
}

/// The texts of the main conversation's last `limit` assistant messages,
/// latest first: from the live session once it has read its transcript, or
/// else read here and now in the background.
pub(crate) async fn agent_answers(
    session: &Entity<AgentSession>,
    limit: usize,
    cx: &mut gpui::AsyncApp,
) -> Option<Vec<String>> {
    let answers = move |state: &SessionState| {
        state
            .assistant_messages_latest_first()
            .take(limit)
            .map(|message| message.text.clone())
            .collect::<Vec<_>>()
    };
    let (loaded, location) = session.read_with(cx, |session, _| {
        (
            session.is_loaded().then(|| answers(session.state())),
            session.location().clone(),
        )
    });
    if let Some(loaded) = loaded {
        return Some(loaded);
    }
    cx.background_spawn(async move { SessionState::load(&location).map(|state| answers(&state)) })
        .await
        .map_err(|error| log::debug!("failed to read the agent transcript: {error}"))
        .ok()
}

/// SOLO: what an agent's usage bar shows, its numbers to three significant
/// digits; the exact ones are on the tab's card.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UsageBar {
    /// The context's tokens out of the window ("542k / 1M"), and how full
    /// it is.
    context: Option<(String, Option<f64>)>,
    /// The model and its reasoning effort: "opus-5-5 · xhigh".
    model: Option<String>,
    /// The latest request's first token and speed: "5.1 s", "128 token/s".
    response: Option<(Option<String>, Option<String>)>,
    /// How long the turn has taken: "2:14".
    turn_time: Option<String>,
    /// The turn's and the session's tokens, in and out.
    turn: Option<(String, String)>,
    session: Option<(String, String)>,
}

impl UsageBar {
    fn new(usage: Option<&agent_sessions::UsageSummary>, metrics: &AgentMetrics) -> Option<Self> {
        let default_usage = agent_sessions::UsageSummary::default();
        let usage = usage.unwrap_or(&default_usage);
        let context = usage.context_tokens.map(|tokens| {
            let text = match usage.context_window {
                Some(window) => format!(
                    "{} / {}",
                    format_tokens_short(tokens),
                    format_tokens_short(window)
                ),
                None => format_tokens_short(tokens),
            };
            (text, usage.context_fraction())
        });
        let tokens = |usage: &agent_sessions::TokenUsage| {
            (
                format_tokens_short(usage.total_input()),
                format_tokens_short(usage.output),
            )
        };
        let (turn, session) = if usage.session.is_empty() {
            (None, None)
        } else {
            (Some(tokens(&usage.turn)), Some(tokens(&usage.session)))
        };
        let model = usage
            .model
            .as_deref()
            .filter(|model| !model.is_empty())
            .map(|model| short_model(model).to_string());
        let model = match (model, metrics.effort.clone()) {
            (Some(model), Some(effort)) => Some(format!("{model} · {effort}")),
            (model, effort) => model.or(effort),
        };
        let first_token = metrics.responses.latest_first_token.map(format_first_token);
        let speed = metrics.responses.latest_speed.map(format_speed);
        let bar = Self {
            context,
            model,
            response: (first_token.is_some() || speed.is_some()).then_some((first_token, speed)),
            turn_time: metrics.turn_time.map(format_work_time),
            turn,
            session,
        };
        (bar.context.is_some()
            || bar.model.is_some()
            || bar.session.is_some()
            || bar.response.is_some()
            || bar.turn_time.is_some())
        .then_some(bar)
    }
}

/// SOLO: the usage bar: the context (a short bar, its percentage and
/// tokens), the model and its effort, the latest request's first token and
/// speed, the turn's time and tokens and the session's tokens. When narrow,
/// whole parts go: the session's tokens first, then the turn's, then the
/// first token and speed, then the model; last, only the context's bar and
/// percentage stay.
///
/// Parts that don't fit wrap to a second line, which is cut off. They come
/// after an empty first part, so even the context can wrap away; then the
/// short context drawn below them shows.
///
/// The voice `button` is at the right and always fits: the parts go first.
fn usage_bar(contents: Option<&UsageBar>, button: Option<AnyElement>, cx: &App) -> Stateful<Div> {
    let line_height = USAGE_BAR_HEIGHT;
    let background = cx.theme().colors().terminal_background;
    let muted = |text: &str| {
        Label::new(text.to_string())
            .untranslated()
            .single_line()
            .size(LabelSize::Small)
            .color(Color::Muted)
    };
    let number = |text: String| {
        Label::new(text)
            .untranslated()
            .single_line()
            .size(LabelSize::Small)
            .buffer_font(cx)
    };
    let part = |name: &'static str| {
        h_flex()
            .debug_selector(move || format!("agent-usage-{name}"))
            .flex_none()
            .h(line_height)
            .gap_2()
            .bg(background)
    };
    let meter = |fraction: f64| {
        let color = match context_color(fraction) {
            Color::Muted => Color::Default,
            _ => Color::Custom(context_hsla(fraction, background, cx)),
        };
        h_flex()
            .flex_none()
            .gap_2()
            .child(render_context_bar(
                fraction,
                px(72.),
                px(5.),
                background,
                cx,
            ))
            .child(number(format!("{:.0}%", fraction * 100.)).color(color))
    };
    let separated = |name: &'static str| {
        part(name).ml_3().child(
            div()
                .flex_none()
                .w(px(1.))
                .h(rems_from_px(14_f32))
                .mr_1()
                .bg(cx.theme().colors().border),
        )
    };
    let tokens =
        |name: &'static str, what: &str, time: Option<String>, tokens: Option<(String, String)>| {
            let has_time = time.is_some();
            separated(name)
                .child(muted(what))
                .when_some(time, |this, time| this.child(number(time)))
                .when_some(tokens, |this, (input, output)| {
                    this.when(has_time, |this| this.child(muted("·")))
                        .child(muted(util::i18n::tr("in", "输入")))
                        .child(number(input))
                        .child(muted(util::i18n::tr("out", "输出")))
                        .child(number(output))
                })
        };

    let minimal = contents
        .and_then(|contents| contents.context.as_ref())
        .and_then(|(_, fraction)| *fraction)
        .map(|fraction| part("minimal").child(meter(fraction)));
    let mut parts = div()
        .debug_selector(|| "agent-usage-parts".into())
        .flex()
        .flex_row()
        .flex_wrap()
        .w_full()
        .h(line_height)
        .overflow_hidden()
        .child(div().flex_none().w_0().h(line_height));
    if let Some((text, fraction)) = contents.and_then(|contents| contents.context.clone()) {
        parts = parts.child(
            part("context")
                .child(muted(util::i18n::tr("Context", "上下文")))
                .when_some(fraction, |this, fraction| this.child(meter(fraction)))
                .child(number(text).color(Color::Muted)),
        );
    }
    if let Some(model) = contents.and_then(|contents| contents.model.clone()) {
        parts = parts.child(
            part("model").ml_3().child(
                div()
                    .px_1p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .child(number(model)),
            ),
        );
    }
    if let Some((first_token, speed)) = contents.and_then(|contents| contents.response.clone()) {
        let both = first_token.is_some() && speed.is_some();
        parts = parts.child(
            separated("response")
                .when_some(first_token, |this, first_token| {
                    this.child(muted(util::i18n::tr("First token", "首字")))
                        .child(number(first_token))
                })
                .when(both, |this| this.child(muted("·")))
                .when_some(speed, |this, speed| this.child(number(speed))),
        );
    }
    if let Some(contents) = contents
        && (contents.turn.is_some() || contents.turn_time.is_some())
    {
        parts = parts.child(tokens(
            "turn",
            util::i18n::tr("Turn", "本轮"),
            contents.turn_time.clone(),
            contents.turn.clone(),
        ));
    }
    if let Some(session) = contents.and_then(|contents| contents.session.clone()) {
        parts = parts.child(tokens(
            "session",
            util::i18n::tr("Session", "本会话"),
            None,
            Some(session),
        ));
    }
    div()
        .id("agent-usage-bar")
        .debug_selector(|| "agent-usage-bar".into())
        .w_full()
        .px_3()
        .border_t_1()
        .border_color(cx.theme().colors().border_variant)
        .bg(background)
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .h(line_height)
                        .overflow_hidden()
                        .when_some(minimal, |this, minimal| {
                            this.child(div().absolute().top_0().left_0().child(minimal))
                        })
                        .child(parts),
                )
                .children(button),
        )
}

struct AgentSessionPicker {
    picker: Entity<Picker<AgentSessionPickerDelegate>>,
}

impl AgentSessionPicker {
    fn new(
        terminal_view: WeakEntity<TerminalView>,
        sessions: Vec<(SessionLocation, Option<String>)>,
        current: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected_index = sessions
            .iter()
            .position(|(location, _)| Some(&location.path) == current.as_ref())
            .unwrap_or(0);
        let delegate = AgentSessionPickerDelegate {
            picker: cx.entity().downgrade(),
            terminal_view,
            sessions,
            current,
            selected_index,
        };
        let picker = cx.new(|cx| Picker::nonsearchable_uniform_list(delegate, window, cx));
        Self { picker }
    }
}

impl Render for AgentSessionPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34.)).child(self.picker.clone())
    }
}

impl Focusable for AgentSessionPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for AgentSessionPicker {}
impl ModalView for AgentSessionPicker {}

struct AgentSessionPickerDelegate {
    picker: WeakEntity<AgentSessionPicker>,
    terminal_view: WeakEntity<TerminalView>,
    sessions: Vec<(SessionLocation, Option<String>)>,
    current: Option<std::path::PathBuf>,
    selected_index: usize,
}

/// How long ago `time` was, briefly.
fn time_ago(time: Option<SystemTime>) -> String {
    let Some(elapsed) = time.and_then(|time| time.elapsed().ok()) else {
        return String::new();
    };
    let minutes = elapsed.as_secs() / 60;
    let chinese = util::i18n::is_chinese();
    match (minutes, chinese) {
        (0, false) => "just now".to_string(),
        (0, true) => "刚刚".to_string(),
        (1..60, false) => format!("{minutes} min ago"),
        (1..60, true) => format!("{minutes} 分钟前"),
        (60..1440, false) => format!("{} h ago", minutes / 60),
        (60..1440, true) => format!("{} 小时前", minutes / 60),
        (_, false) => format!("{} d ago", minutes / 1440),
        (_, true) => format!("{} 天前", minutes / 1440),
    }
}

impl PickerDelegate for AgentSessionPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "agent session picker"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        util::i18n::tr(
            "Choose the agent session this terminal runs…",
            "选择这个终端运行的 agent 会话…",
        )
        .into()
    }

    fn match_count(&self) -> usize {
        self.sessions.len()
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some((location, _)) = self.sessions.get(self.selected_index) {
            let location = location.clone();
            self.terminal_view
                .update(cx, |terminal_view, cx| {
                    terminal_view.agent_session_chosen(location, cx)
                })
                .ok();
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.picker.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        _query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        Task::ready(())
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let (location, description) = self.sessions.get(ix)?;
        let label = description
            .clone()
            .unwrap_or_else(|| location.session_id.clone());
        let mut item = ListItem::new(ix)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .justify_between()
                    .child(Label::new(label).truncate())
                    .child(
                        Label::new(time_ago(location.modified))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
            );
        if self.current.as_ref() == Some(&location.path) {
            item = item.end_slot(Icon::new(IconName::Check).color(Color::Muted));
        }
        Some(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage() -> agent_sessions::UsageSummary {
        use agent_sessions::{TokenUsage, UsageSummary};
        UsageSummary {
            session: TokenUsage {
                input: 1_000,
                output: 30_000,
                cache_read: 211_400_000,
                cache_creation: 0,
            },
            turn: TokenUsage {
                input: 500,
                output: 482,
                cache_read: 541_500,
                cache_creation: 0,
            },
            context_tokens: Some(850_000),
            model: Some("claude-opus-5-5".into()),
            context_window: Some(1_000_000),
        }
    }

    fn metrics() -> AgentMetrics {
        AgentMetrics {
            effort: Some("xhigh".to_string()),
            responses: ResponseSummary {
                latest_first_token: Some(Duration::from_millis(5_100)),
                latest_speed: Some(128.),
                mean_first_token: Some(Duration::from_millis(5_300)),
                mean_speed: Some(96.),
            },
            turn_time: Some(Duration::from_secs(134)),
            session_time: Some(Duration::from_secs(4325)),
        }
    }

    #[test]
    fn test_usage_bar_contents() {
        // Nothing known: no bar.
        assert_eq!(UsageBar::new(None, &AgentMetrics::default()), None);
        assert_eq!(
            UsageBar::new(Some(&Default::default()), &AgentMetrics::default()),
            None
        );
        assert_eq!(
            UsageBar::new(Some(&usage()), &AgentMetrics::default()),
            Some(UsageBar {
                context: Some(("850k / 1M".to_string(), Some(0.85))),
                model: Some("opus-5-5".to_string()),
                response: None,
                turn_time: None,
                turn: Some(("542k".to_string(), "482".to_string())),
                session: Some(("211M".to_string(), "30k".to_string())),
            })
        );
        assert_eq!(
            UsageBar::new(Some(&usage()), &metrics()),
            Some(UsageBar {
                context: Some(("850k / 1M".to_string(), Some(0.85))),
                model: Some("opus-5-5 · xhigh".to_string()),
                response: Some((Some("5.1 s".to_string()), Some("128 token/s".to_string()))),
                turn_time: Some("2:14".to_string()),
                turn: Some(("542k".to_string(), "482".to_string())),
                session: Some(("211M".to_string(), "30k".to_string())),
            })
        );
        // An agent whose screen only is read: its turn's time alone.
        let screen_only = AgentMetrics {
            turn_time: Some(Duration::from_secs(42)),
            ..Default::default()
        };
        assert_eq!(
            UsageBar::new(None, &screen_only),
            Some(UsageBar {
                context: None,
                model: None,
                response: None,
                turn_time: Some("0:42".to_string()),
                turn: None,
                session: None,
            })
        );
        // Only what's known of the response.
        let speed_only = AgentMetrics {
            responses: ResponseSummary {
                latest_speed: Some(64.4),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            UsageBar::new(None, &speed_only).unwrap().response,
            Some((None, Some("64 token/s".to_string())))
        );
    }

    /// The times come from the agent's status and the speeds from what it
    /// reported.
    #[gpui::test]
    async fn test_agent_metrics(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let (project, workspace) = crate::tests::init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                Default::default(),
                settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });
        view.update(cx, |view, cx| {
            assert_eq!(view.agent_metrics(cx), AgentMetrics::default());
            let start = Instant::now() - Duration::from_secs(10);
            view.agent_activity.clock.update(
                Some(crate::agent_status::AgentStatus::Working),
                start,
                start,
            );
            view.agent_response_reported(
                &AgentResponse {
                    raw_session_id: None,
                    first_token_ms: Some(1500),
                    output_tokens: Some(2000),
                    generation_ms: Some(10_000),
                    effort: Some("high".to_string()),
                },
                cx,
            );
            // Nothing measured: not counted.
            view.agent_response_reported(
                &AgentResponse {
                    output_tokens: Some(10),
                    ..Default::default()
                },
                cx,
            );
            let metrics = view.agent_metrics(cx);
            assert_eq!(metrics.effort.as_deref(), Some("high"));
            assert_eq!(
                metrics.responses.latest_first_token,
                Some(Duration::from_millis(1500))
            );
            assert_eq!(metrics.responses.latest_speed, Some(200.));
            assert_eq!(metrics.responses.mean_speed, Some(200.));
            assert!(metrics.turn_time.unwrap() >= Duration::from_secs(10));
            assert!(metrics.session_time.unwrap() >= Duration::from_secs(10));
        });
    }

    /// SOLO: Claude Code's model switch, as its hook writes it to the
    /// terminal, and the effort `/effort` set show in the usage bar at once,
    /// with the same context; the next answer recorded (here with no time,
    /// as older transcripts have) says what runs (G89).
    #[gpui::test]
    async fn test_model_and_effort_switch_show_at_once(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        use std::io::Write as _;

        let (project, workspace) = crate::tests::init_test(cx).await;
        let terminal = cx.new(|cx| {
            let mut terminal = terminal::TerminalBuilder::new_display_only(
                Default::default(),
                settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx);
            terminal.set_shell_nonce("n");
            terminal
        });
        let (view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });
        let session_id = "0b6f2c1e-8a8e-4c1a-9a51-3c3f2a0d9e11";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{session_id}.jsonl"));
        let mut transcript = std::fs::File::create(&path).unwrap();
        let mut record = |line: String, cx: &mut gpui::VisualTestContext| {
            transcript.write_all(format!("{line}\n").as_bytes()).unwrap();
            transcript.flush().unwrap();
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        };
        let answer = |id: &str, model: &str, context: u64, effort: &str| {
            format!(
                r#"{{"type":"assistant","perTurnEffort":"{effort}","message":{{"model":"{model}","id":"{id}","content":[{{"type":"text","text":"{id}"}}],"usage":{{"input_tokens":{context},"output_tokens":10}}}}}}"#
            )
        };
        let write = |bytes: String, cx: &mut gpui::VisualTestContext| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_raw_output(bytes.as_bytes(), cx)
            });
            cx.run_until_parked();
        };
        let shown = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, cx| {
                let session = view.agent_session().expect("a session").read(cx);
                let bar = UsageBar::new(Some(&session.state().usage), &view.agent_metrics(cx))
                    .expect("a usage bar");
                (bar.context.expect("the context"), bar.model.expect("a model"))
            })
        };
        let context = |text: &str, fraction: f64| (text.to_string(), Some(fraction));

        record(answer("m1", "claude-opus-5-5", 150_000, "high"), cx);
        view.update(cx, |view, cx| {
            view.set_agent_session(
                SessionLocation {
                    agent: AgentKind::ClaudeCode,
                    session_id: session_id.to_string(),
                    path: path.clone(),
                    modified: None,
                    matched_by: MatchedBy::Reported,
                },
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            shown(cx),
            (context("150k / 400k", 0.375), "opus-5-5 · high".to_string())
        );

        // `/model` to a model of 200K tokens.
        write(
            format!("\x1b]6973;agent;nonce=n;model;2;{session_id};;claude-sonnet-4-5\x07"),
            cx,
        );
        assert_eq!(
            shown(cx),
            (context("150k / 200k", 0.75), "sonnet-4-5 · high".to_string())
        );

        // `/effort`, recorded right away.
        record(
            r#"{"type":"user","message":{"role":"user","content":"<command-name>/effort</command-name>"}}"#
                .to_string(),
            cx,
        );
        record(
            r#"{"type":"user","message":{"role":"user","content":"<local-command-stdout>Set effort level to max (saved as your default for new sessions): Deepest reasoning</local-command-stdout>"}}"#
                .to_string(),
            cx,
        );
        assert_eq!(
            shown(cx),
            (context("150k / 200k", 0.75), "sonnet-4-5 · max".to_string())
        );

        // Back to a model compacted at 400K tokens.
        write(
            format!("\x1b]6973;agent;nonce=n;model;3;{session_id};;claude-opus-5-6\x07"),
            cx,
        );
        let switched = (context("150k / 400k", 0.375), "opus-5-6 · max".to_string());
        assert_eq!(shown(cx), switched);

        // A report for a session whose transcript isn't found (the terminal
        // keeps following its session), without the terminal's nonce, sent
        // before the last one or without a model changes nothing.
        for report in [
            "\x1b]6973;agent;nonce=n;model;4;11111111-2222-3333-4444-555555555555;;claude-haiku-4-5\x07"
                .to_string(),
            format!("\x1b]6973;agent;nonce=x;model;5;{session_id};;claude-haiku-4-5\x07"),
            format!("\x1b]6973;agent;nonce=n;model;1;{session_id};;claude-haiku-4-5\x07"),
            format!("\x1b]6973;agent;nonce=n;model;6;{session_id};;\x07"),
        ] {
            write(report, cx);
            assert_eq!(shown(cx), switched);
        }
        // An effort that isn't one changes nothing.
        record(
            r#"{"type":"user","message":{"role":"user","content":"<local-command-stdout>Set effort level to a;b</local-command-stdout>"}}"#
                .to_string(),
            cx,
        );
        assert_eq!(shown(cx), switched);

        // The next answer, as recorded, is what shows.
        record(answer("m2", "claude-opus-5-6", 160_000, "medium"), cx);
        assert_eq!(
            shown(cx),
            (context("160k / 400k", 0.4), "opus-5-6 · medium".to_string())
        );
    }

    const CLAUDE_SESSION: &str = "0b6f2c1e-8a8e-4c1a-9a51-3c3f2a0d9e11";

    /// SOLO: a terminal (nonce `n`) that follows the Claude Code session
    /// recorded in `transcript`.
    async fn claude_terminal<'a>(
        transcript: &std::path::Path,
        cx: &'a mut gpui::TestAppContext,
    ) -> (
        Entity<terminal::Terminal>,
        Entity<TerminalView>,
        &'a mut gpui::VisualTestContext,
    ) {
        let (project, workspace) = crate::tests::init_test(cx).await;
        let terminal = cx.new(|cx| {
            let mut terminal = terminal::TerminalBuilder::new_display_only(
                Default::default(),
                settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx);
            terminal.set_shell_nonce("n");
            terminal
        });
        let (view, cx) = cx.add_window_view(|window, cx| {
            TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            )
        });
        view.update(cx, |view, cx| {
            view.set_agent_session(
                SessionLocation {
                    agent: AgentKind::ClaudeCode,
                    session_id: CLAUDE_SESSION.to_string(),
                    path: transcript.to_path_buf(),
                    modified: None,
                    matched_by: MatchedBy::Reported,
                },
                cx,
            );
        });
        cx.run_until_parked();
        (terminal, view, cx)
    }

    /// SOLO: the context as the usage bar, the tab's ring and its card show
    /// it.
    fn shown_context(
        view: &Entity<TerminalView>,
        cx: &mut gpui::VisualTestContext,
    ) -> (String, Option<f64>, String) {
        view.update(cx, |view, cx| {
            view.set_agent_status_for_test("claude", crate::agent_status::AgentStatus::Working);
            let metrics = view.agent_metrics(cx);
            let state = view.agent_session().expect("a session").read(cx).state();
            let bar = UsageBar::new(Some(&state.usage), &metrics).expect("a usage bar");
            let card = crate::agent_tab::AgentCard::new(
                "claude",
                None,
                Some((state, MatchedBy::Reported)),
                &metrics,
            );
            let (text, fraction) = bar.context.expect("the context");
            assert_eq!(view.agent_context_fraction(cx), fraction);
            let card = card.context.expect("the card's context");
            assert_eq!(card.fraction, fraction);
            (text, fraction, card.text)
        })
    }

    fn claude_answer(id: &str, model: &str, context: u64) -> String {
        format!(
            r#"{{"type":"assistant","message":{{"model":"{model}","id":"{id}","content":[{{"type":"text","text":"{id}"}}],"usage":{{"input_tokens":{context},"output_tokens":10}}}}}}
"#
        )
    }

    /// SOLO: the usage bar, the tab's ring and its card count the context to
    /// where Claude Code compacts it.
    #[gpui::test]
    async fn test_context_counts_to_the_auto_compact_window(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{CLAUDE_SESSION}.jsonl"));
        std::fs::write(&path, claude_answer("m1", "claude-opus-5-6", 169_000)).unwrap();
        let (_, view, cx) = claude_terminal(&path, cx).await;
        assert_eq!(
            shown_context(&view, cx),
            (
                "169k / 400k".to_string(),
                Some(0.4225),
                "169.0k / 400.0k · 42%".to_string()
            )
        );
    }

    /// SOLO: a model Solo doesn't know has the limit Claude Code's hook
    /// reports for it, as the hook writes it to the terminal.
    #[gpui::test]
    async fn test_reported_limit_of_an_unknown_model(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{CLAUDE_SESSION}.jsonl"));
        std::fs::write(&path, claude_answer("m1", "some-new-model", 169_000)).unwrap();
        let (terminal, view, cx) = claude_terminal(&path, cx).await;
        assert_eq!(
            shown_context(&view, cx),
            ("169k".to_string(), None, "169.0k".to_string())
        );
        terminal.update(cx, |terminal, cx| {
            terminal.write_raw_output(
                format!(
                    "\x1b]6973;agent;nonce=n;context;2;{CLAUDE_SESSION};;model=some-new-model,context_window_size=1000000\x07"
                )
                .as_bytes(),
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(
            shown_context(&view, cx),
            (
                "169k / 1M".to_string(),
                Some(0.169),
                "169.0k / 1.0M · 17%".to_string()
            )
        );
    }

    /// SOLO: what a hook reports of the context counts for the session it
    /// names and the model it was on, and only with the terminal's nonce.
    #[gpui::test]
    async fn test_context_reports_count_for_their_session_and_model(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("{CLAUDE_SESSION}.jsonl"));
        std::fs::write(&path, claude_answer("m1", "claude-opus-5-6", 169_000)).unwrap();
        let (terminal, view, cx) = claude_terminal(&path, cx).await;
        let report = |parameters: String, cx: &mut gpui::VisualTestContext| {
            terminal.update(cx, |terminal, cx| {
                terminal
                    .write_raw_output(format!("\x1b]6973;agent;{parameters}\x07").as_bytes(), cx)
            });
            cx.run_until_parked();
            shown_context(&view, cx).0
        };
        let opus = "model=claude-opus-5-6,context_window_size";
        let other = "11111111-2222-3333-4444-555555555555";
        assert_eq!(
            report(
                format!("nonce=n;context;1;{CLAUDE_SESSION};;{opus}=250000"),
                cx
            ),
            "169k / 250k"
        );
        // Each would change that, if it counted.
        for ignored in [
            format!("nonce=x;context;2;{CLAUDE_SESSION};;{opus}=300000"),
            format!("nonce=n;context;2;{other};;{opus}=300000"),
            format!("nonce=n;context;2;;;{opus}=300000"),
            format!("nonce=n;context;2;{CLAUDE_SESSION};;{opus}=0"),
            format!("nonce=n;context;2;{CLAUDE_SESSION};;{opus}=999999999999"),
            format!("nonce=n;context;2;{CLAUDE_SESSION};;{opus}=lots"),
        ] {
            assert_eq!(report(ignored.clone(), cx), "169k / 250k", "{ignored}");
        }
        // With nothing set in the environment any more, the limit is back; a
        // report cut short doesn't say that.
        for (parameters, shown) in [
            (";;auto_compact_window=200000", "169k / 200k"),
            ("", "169k / 200k"),
            (";;", "169k / 250k"),
        ] {
            assert_eq!(
                report(
                    format!("nonce=n;context;5;{CLAUDE_SESSION}{parameters}"),
                    cx
                ),
                shown,
                "{parameters:?}"
            );
        }
        // Sent before that one, so it came late.
        assert_eq!(
            report(
                format!("nonce=n;context;4;{CLAUDE_SESSION};;{opus}=300000"),
                cx
            ),
            "169k / 250k"
        );
        // From a clock far ahead: the ones after it still count.
        let ahead = u64::MAX;
        assert_eq!(
            report(
                format!("nonce=n;context;{ahead};{CLAUDE_SESSION};;{opus}=350000"),
                cx
            ),
            "169k / 350k"
        );
        let now_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            + 1_000;
        assert_eq!(
            report(
                format!("nonce=n;context;{now_ms};{CLAUDE_SESSION};;{opus}=250000"),
                cx
            ),
            "169k / 250k"
        );
        // Switched to another model: that one's limit, until it's reported.
        assert_eq!(
            report(
                format!("nonce=n;model;6;{CLAUDE_SESSION};;claude-sonnet-5-6"),
                cx
            ),
            "169k / 400k"
        );
        assert_eq!(
            report(
                format!("nonce=n;model;7;{CLAUDE_SESSION};;claude-opus-5-6"),
                cx
            ),
            "169k / 250k"
        );
        // And the environment Claude Code runs in.
        assert_eq!(
            report(
                format!("nonce=n;context;;{CLAUDE_SESSION};;auto_compact_window=200000"),
                cx
            ),
            "169k / 200k"
        );
        // Of the sessions reported, only so many are kept, the last ones.
        for ix in 0..MAX_REPORTED_SESSIONS * 2 {
            report(format!("nonce=n;context;1;other-{ix};;{opus}=300000"), cx);
        }
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.agent_session.reported_contexts.len(),
                MAX_REPORTED_SESSIONS
            )
        });
        assert_eq!(
            report(
                format!("nonce=n;context;;{CLAUDE_SESSION};;auto_compact_window=200000"),
                cx
            ),
            "169k / 200k"
        );

        // The session followed again from the start still has them.
        let session = view.update(cx, |view, cx| {
            view.agent_session.session = None;
            view.set_agent_session(
                SessionLocation {
                    agent: AgentKind::ClaudeCode,
                    session_id: CLAUDE_SESSION.to_uppercase(),
                    path,
                    modified: None,
                    matched_by: MatchedBy::Reported,
                },
                cx,
            )
        });
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert_eq!(session.state().usage.context_window, Some(200_000))
        });
    }

    /// A command run at the prompt, as the shell reports it with the nonce `n`.
    fn run_command(command: &str) -> String {
        format!(
            "\x1b]133;A\x07$ \x1b]133;B\x07{command}\r\n\x1b]633;E;{command};n\x07\x1b]133;C\x07"
        )
    }

    /// Writes `output` to the terminal, and waits until the session's settings
    /// were looked at again.
    fn write_output(
        terminal: &Entity<terminal::Terminal>,
        output: &str,
        cx: &mut gpui::VisualTestContext,
    ) {
        terminal.update(cx, |terminal, cx| {
            terminal.write_raw_output(output.as_bytes(), cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    }

    /// The transcript of a session in the config folder `config`, whose
    /// settings it goes by.
    fn transcript_in(config: &std::path::Path) -> std::path::PathBuf {
        let project = config.join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{CLAUDE_SESSION}.jsonl"));
        std::fs::write(&path, claude_answer("m1", "claude-opus-5-6", 169_000)).unwrap();
        path
    }

    /// SOLO: the settings of the project the agent runs in count: of where its
    /// shell was, or else of where its hook says it works.
    #[gpui::test]
    async fn test_context_window_from_the_projects_settings(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let project = |name: &str, file: &str, window: u64| {
            let directory = dir.path().join(name);
            let settings = directory.join(".claude");
            std::fs::create_dir_all(&settings).unwrap();
            std::fs::write(
                settings.join(file),
                format!(r#"{{ "autoCompactWindow": {window} }}"#),
            )
            .unwrap();
            directory.to_string_lossy().into_owned()
        };
        let shell_directory = project("one", "settings.json", 300_000);
        let hook_directory = project("other", "settings.local.json", 350_000);
        let path = transcript_in(&dir.path().join("config"));
        let (terminal, view, cx) = claude_terminal(&path, cx).await;
        assert_eq!(shown_context(&view, cx).0, "169k / 400k");

        let uri = shell_directory.replace('\\', "/");
        let uri = uri.trim_start_matches('/');
        write_output(
            &terminal,
            &format!("\x1b]7;file:///{uri}\x07{}", run_command("claude")),
            cx,
        );
        assert_eq!(shown_context(&view, cx).0, "169k / 300k");

        // As the hook writes them when the session starts.
        write_output(
            &terminal,
            &format!(
                "\x1b]6973;agent;nonce=n;start;1;{CLAUDE_SESSION};;{hook_directory}\x07\x1b]6973;agent;nonce=n;context;1;{CLAUDE_SESSION};;\x07"
            ),
            cx,
        );
        assert_eq!(shown_context(&view, cx).0, "169k / 350k");
    }

    /// SOLO: an agent started again reports its session before that has a
    /// transcript (Claude Code writes it once the first prompt is sent): it's
    /// looked for until it's found, rather than the last one followed on.
    #[gpui::test]
    async fn test_a_session_reported_before_its_transcript(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript_in(&dir.path().join("config"));
        let (terminal, view, cx) = claude_terminal(&path, cx).await;
        let looks_for_it = |cx: &mut gpui::VisualTestContext| {
            let looks = view.update(cx, |view, cx| {
                view.agent_session.last_attempt = None;
                view.keep_agent_session(cx);
                view.agent_session.last_attempt.is_some()
            });
            cx.run_until_parked();
            looks
        };
        // What's found once the agent has run for so long.
        let found_after = |ran_for: Duration,
                           agent: AgentKind,
                           session: &str,
                           matched_by,
                           cx: &mut gpui::VisualTestContext| {
            let location = SessionLocation {
                agent,
                session_id: session.to_string(),
                path: path.with_file_name(format!("{session}.jsonl")),
                modified: None,
                matched_by,
            };
            view.update(cx, |view, cx| {
                let started_at = view.agent_session.run_started_at.expect("a run");
                view.agent_session.run_started_at = started_at.checked_sub(ran_for);
                let session = view.agent_session_found(Some(location), cx);
                view.agent_session.run_started_at = Some(started_at);
                Some(session?.read(cx).location().session_id.clone())
            })
        };
        // The session of another terminal, in the same folder.
        let guessed_after = |ran_for, agent, cx: &mut gpui::VisualTestContext| {
            let guess = MatchedBy::Recent { ambiguous: false };
            found_after(ran_for, agent, "other", guess, cx)
        };
        let reported = |agent, session: &str, cx: &mut gpui::VisualTestContext| {
            let found = found_after(Duration::ZERO, agent, session, MatchedBy::Reported, cx);
            assert_eq!(found.as_deref(), Some(session));
        };
        let claude = AgentKind::ClaudeCode;
        let codex = AgentKind::Codex;
        let report =
            |kind: &str, session: &str| format!("\x1b]6973;agent;nonce=n;{kind};1;{session};\x07");
        let ended = "\x1b]133;D;0\x07";
        write_output(
            &terminal,
            &(run_command("claude") + &report("start", CLAUDE_SESSION)),
            cx,
        );
        assert!(!looks_for_it(cx));

        let next = "7d1e5a90-3b7c-4f0e-8a55-91c2d4e6f708";
        let again = format!("{ended}{}{}", run_command("claude"), report("start", next));
        write_output(&terminal, &again, cx);
        assert!(looks_for_it(cx));
        assert!(looks_for_it(cx));
        assert_eq!(
            guessed_after(RETRY_AFTER, claude, cx).as_deref(),
            Some(CLAUDE_SESSION)
        );
        assert!(looks_for_it(cx));

        // Its turn ends right after it was looked for in vain.
        let attempt = view.read_with(cx, |view, _| view.agent_session.last_attempt);
        assert!(attempt.is_some());
        write_output(&terminal, &report("stop", next), cx);
        view.read_with(cx, |view, _| {
            assert!(view.agent_session.last_attempt > attempt)
        });
        reported(claude, next, cx);
        assert!(!looks_for_it(cx));

        // Without Solo's hooks: a guess is all there is, once it has started.
        let without_hooks = format!("{ended}{}", run_command("claude --settings s.json"));
        write_output(&terminal, &without_hooks, cx);
        assert!(looks_for_it(cx));
        assert_eq!(
            guessed_after(Duration::ZERO, claude, cx).as_deref(),
            Some(next)
        );
        assert_eq!(
            guessed_after(RETRY_AFTER, claude, cx).as_deref(),
            Some("other")
        );
        write_output(&terminal, &again, cx);
        reported(claude, next, cx);

        // Codex's hooks report its session with its first turn, or never, if
        // they aren't trusted. Claude Code's session isn't Codex's.
        let hooked = "\x1b]6973;agent;nonce=n;hooked;codex\x07";
        let run_codex = format!("{ended}{}{hooked}", run_command("codex"));
        write_output(&terminal, &run_codex, cx);
        assert!(looks_for_it(cx));
        assert_eq!(guessed_after(Duration::ZERO, codex, cx), None);
        assert_eq!(
            guessed_after(RETRY_AFTER, codex, cx).as_deref(),
            Some("other")
        );
        reported(codex, "codex-1", cx);
        write_output(&terminal, &run_codex, cx);
        assert!(looks_for_it(cx));
        assert_eq!(
            guessed_after(RETRY_AFTER, codex, cx).as_deref(),
            Some("codex-1")
        );

        // The first session of a terminal, reported after a guess.
        view.update(cx, |view, _| view.agent_session = Default::default());
        write_output(&terminal, ended, cx);
        write_output(&terminal, &run_command("claude"), cx);
        assert!(looks_for_it(cx));
        assert_eq!(
            guessed_after(RETRY_AFTER, claude, cx).as_deref(),
            Some("other")
        );
        write_output(&terminal, &report("start", next), cx);
        assert_eq!(guessed_after(RETRY_AFTER, claude, cx), None);
        reported(claude, next, cx);

        // Started by a command that doesn't name it, after one that did.
        view.update(cx, |view, _| view.agent_session = Default::default());
        let unnamed = format!(
            "{ended}{}{}",
            run_command("cd x && claude"),
            report("start", next)
        );
        write_output(&terminal, &unnamed, cx);
        assert!(looks_for_it(cx));
        assert_eq!(guessed_after(RETRY_AFTER, claude, cx), None);
    }

    /// SOLO: `--autocompact` in the command that started the agent, as typed
    /// at the prompt, or as its process has it in a terminal connected again
    /// to its host; not in the command of an earlier run.
    #[gpui::test]
    async fn test_context_window_from_the_command_line(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = transcript_in(&dir.path().join("config"));
        let (terminal, view, cx) = claude_terminal(&path, cx).await;
        let shown_after = |output: &str, cx: &mut gpui::VisualTestContext| {
            write_output(&terminal, output, cx);
            shown_context(&view, cx).0
        };
        // What the hook reports when the session starts: nothing's set.
        let started = format!("\x1b]6973;agent;nonce=n;context;1;{CLAUDE_SESSION};;\x07");
        let ended = "\x1b]133;D;0\x07";
        let with_flag = run_command("claude --autocompact 500k") + &started;
        assert_eq!(shown_after(&with_flag, cx), "169k / 500k");

        // Run again without it: seen from the command alone, when it's the
        // agent's.
        shown_after(ended, cx);
        assert_eq!(
            shown_after(&run_command("claude --continue"), cx),
            "169k / 400k"
        );

        // Or from the hook, when the command doesn't name the agent.
        shown_after(ended, cx);
        assert_eq!(shown_after(&with_flag, cx), "169k / 500k");
        shown_after(ended, cx);
        assert_eq!(
            shown_after(&(run_command("cd x && claude") + &started), cx),
            "169k / 400k"
        );

        // A path with a space, which the joined command line doesn't tell
        // from two arguments.
        let given = dir.path().join("my settings");
        std::fs::create_dir_all(&given).unwrap();
        let given = given.join("s.json");
        std::fs::write(&given, r#"{ "autoCompactWindow": 600000 }"#).unwrap();
        let given = given.to_string_lossy().into_owned();
        let command = format!("claude --settings {given}");
        terminal.update(cx, |terminal, _| {
            terminal.set_reconnected_programs_for_test(vec![terminal::ShellProgram {
                pid: 1,
                start_time: 1,
                command: command.clone(),
                arguments: vec!["--settings".to_string(), given],
                command_line: command,
            }])
        });
        assert_eq!(shown_after(&started, cx), "169k / 600k");
    }

    #[gpui::test]
    async fn test_usage_bar_drops_whole_parts(cx: &mut gpui::TestAppContext) {
        use gpui::Bounds;
        struct Bar {
            width: Pixels,
        }
        impl Render for Bar {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let contents = UsageBar::new(Some(&usage()), &metrics()).unwrap();
                div()
                    .w(self.width)
                    .child(usage_bar(Some(&contents), None, cx))
            }
        }
        crate::tests::init_test(cx).await;
        let (bar, cx) = cx.add_window_view(|_, _| Bar { width: px(2000.) });
        // Which parts show at `width`: those on the first line.
        let mut shown_at = |width: Pixels| {
            bar.update(cx, |bar, cx| {
                bar.width = width;
                cx.notify();
            });
            cx.run_until_parked();
            let line = cx.debug_bounds("agent-usage-parts").expect("the bar");
            [
                "agent-usage-context",
                "agent-usage-model",
                "agent-usage-response",
                "agent-usage-turn",
                "agent-usage-session",
            ]
            .into_iter()
            .map(|part| {
                let bounds = cx.debug_bounds(part).expect("a part");
                (bounds.top() < line.bottom(), bounds)
            })
            .collect::<Vec<_>>()
        };
        let shown = |parts: &[(bool, Bounds<Pixels>)]| {
            parts.iter().map(|(shown, _)| *shown).collect::<Vec<_>>()
        };
        let wide = shown_at(px(2000.));
        assert_eq!(shown(&wide), [true, true, true, true, true]);
        let padding = wide[0].1.left();
        let end_of = |ix: usize| wide[ix].1.right() + padding;

        // One pixel short of the session's tokens: they go, the rest stays.
        assert_eq!(
            shown(&shown_at(end_of(4) - px(1.))),
            [true, true, true, true, false]
        );
        // Then the turn's, then the first token and speed, then the model.
        assert_eq!(
            shown(&shown_at(end_of(3) - px(1.))),
            [true, true, true, false, false]
        );
        assert_eq!(
            shown(&shown_at(end_of(2) - px(1.))),
            [true, true, false, false, false]
        );
        assert_eq!(
            shown(&shown_at(end_of(1) - px(1.))),
            [true, false, false, false, false]
        );
        // Then the context with its label and tokens goes too, and only its
        // bar and percentage, drawn below, show.
        let narrow = shown_at(end_of(0) - px(1.));
        assert_eq!(shown(&narrow), [false, false, false, false, false]);
        let minimal = cx
            .debug_bounds("agent-usage-minimal")
            .expect("the short context");
        assert!(minimal.right() <= end_of(0) - px(1.), "{minimal:?}");
    }
}
