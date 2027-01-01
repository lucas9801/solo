use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{AppContext as _, Context, EventEmitter, Task};

use crate::{
    AgentKind, ContextReport, NewLines, ReportedContext, SessionLaunch, SessionLocation,
    SessionState, TranscriptEntry, TranscriptReader,
    claude_context::{ContextRules, SettingsReader},
};

/// How often the transcript is checked for more, and Claude Code's settings
/// for changes.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// SOLO: A session kept up to date as the agent appends to its transcript.
/// Reading and parsing happen in the background, and only what was added since
/// the last read.
pub struct AgentSession {
    location: SessionLocation,
    state: SessionState,
    loaded: bool,
    /// SOLO: whether the transcript was read to its end since it was last
    /// (re)started: what's read from then on is new.
    caught_up: bool,
    /// SOLO: the model the agent last said it switched to, until an answer
    /// of the main conversation to a request sent after the switch, or one
    /// on the model switched to (even to a request sent before it), is
    /// recorded: the transcript then has the last word (G89).
    switched_model: Option<ModelSwitch>,
    /// SOLO: when the last model switch report was sent, kept after an answer
    /// replaces what it said: a report sent before it is late (G89).
    last_report_ms: Option<u64>,
    /// SOLO: how the agent was started, for the settings it goes by.
    launch: SessionLaunch,
    _poll: Task<()>,
}

/// SOLO: a model switch the agent reported (G89).
struct ModelSwitch {
    model: String,
    /// When it was reported, in milliseconds since the epoch: when the hook
    /// sent the report, or else when it arrived.
    at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSessionEvent {
    /// More was recorded: messages from `messages_from` on and tool calls from
    /// `tool_calls_from` on are new (or, for the last message, longer).
    Updated {
        messages_from: usize,
        tool_calls_from: usize,
    },
    /// The transcript was rewritten; everything was read again.
    Reloaded,
}

impl EventEmitter<AgentSessionEvent> for AgentSession {}

impl AgentSession {
    pub fn new(location: SessionLocation, cx: &mut Context<Self>) -> Self {
        let poll = cx.spawn({
            let path = location.path.clone();
            let adapter = location.agent.adapter();
            let mut settings_reader =
                (location.agent == AgentKind::ClaudeCode).then(|| SettingsReader::new(&path));
            async move |this, cx| {
                let mut reader = TranscriptReader::new(path);
                loop {
                    let Ok((launch, caught_up)) =
                        this.read_with(cx, |this, _| (this.launch.clone(), this.caught_up))
                    else {
                        break;
                    };
                    let (returned_reader, returned_settings_reader, settings, read) = cx
                        .background_spawn(async move {
                            let read = reader.read_new_lines().map(|new_lines| {
                                let NewLines {
                                    restarted,
                                    lines,
                                    more,
                                } = new_lines;
                                let entries: Vec<TranscriptEntry> = lines
                                    .iter()
                                    .flat_map(|line| adapter.parse_line(line))
                                    .collect();
                                (restarted, entries, more)
                            });
                            // A command from before the session was followed
                            // isn't news.
                            let ran_settings_command = caught_up
                                && read.as_ref().is_ok_and(|(restarted, entries, _)| {
                                    !restarted
                                        && entries.iter().any(|entry| {
                                            matches!(entry, TranscriptEntry::SettingsCommand)
                                        })
                                });
                            let settings = settings_reader.as_mut().and_then(|reader| {
                                reader.read_if_changed(&launch, ran_settings_command)
                            });
                            (reader, settings_reader, settings, read)
                        })
                        .await;
                    reader = returned_reader;
                    settings_reader = returned_settings_reader;
                    let more = matches!(read, Ok((_, _, true)));
                    let applied = this.update(cx, |this, cx| {
                        if let Some(settings) = settings {
                            this.update_context_rules(|rules| rules.set_settings(settings), cx);
                        }
                        match read {
                            Ok((restarted, entries, more)) => {
                                this.apply(restarted, entries, more, cx)
                            }
                            Err(error) => {
                                log::debug!(
                                    "failed to read agent transcript {:?}: {error}",
                                    reader.path()
                                );
                            }
                        }
                    });
                    if applied.is_err() {
                        break;
                    }
                    // SOLO: the rest of a long transcript right away, a
                    // piece at a time (R3 L-A1).
                    if !more {
                        cx.background_executor().timer(POLL_INTERVAL).await;
                    }
                }
            }
        });
        Self {
            state: SessionState::new(location.agent),
            location,
            loaded: false,
            caught_up: false,
            switched_model: None,
            last_report_ms: None,
            launch: SessionLaunch::default(),
            _poll: poll,
        }
    }

    fn apply(
        &mut self,
        restarted: bool,
        entries: Vec<TranscriptEntry>,
        more: bool,
        cx: &mut Context<Self>,
    ) {
        let first_read = !self.loaded;
        self.loaded = true;
        if restarted {
            let context_rules = std::mem::take(&mut self.state.context_rules);
            self.state = SessionState::new(self.location.agent);
            self.state.context_rules = context_rules;
            self.caught_up = false;
        }
        let caught_up = self.caught_up;
        self.caught_up = caught_up || !more;
        if entries.is_empty() && !restarted && !first_read && caught_up {
            return;
        }
        // SOLO: the main conversation's answers, read once the transcript
        // caught up (the earlier ones aren't new), may say what model it runs
        // since the switch (G89).
        let answers: Vec<(String, Option<String>, Option<i64>)> = if caught_up {
            entries
                .iter()
                .filter_map(|entry| match entry {
                    TranscriptEntry::Usage {
                        model: Some(model),
                        sidechain: false,
                        request_id,
                        written_at_ms,
                        ..
                    } => Some((model.clone(), request_id.clone(), *written_at_ms)),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        // The last message may grow with more of the same response.
        let messages_from = self.state.messages.len().saturating_sub(1);
        let tool_calls_from = self.state.tool_calls.len();
        self.state.apply_all(entries);
        if let Some(switch) = &self.switched_model
            && answers.iter().any(|(model, request_id, written_at_ms)| {
                answers_after(
                    &self.state,
                    switch,
                    model,
                    request_id.as_deref(),
                    *written_at_ms,
                )
            })
        {
            self.switched_model = None;
        }
        if self.caught_up
            && let Some(switch) = &self.switched_model
        {
            self.state.switch_model(switch.model.clone());
        }
        cx.emit(if restarted {
            AgentSessionEvent::Reloaded
        } else {
            AgentSessionEvent::Updated {
                messages_from,
                tool_calls_from,
            }
        });
        cx.notify();
    }

    pub fn location(&self) -> &SessionLocation {
        &self.location
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// SOLO: the agent's hook said it switched the main conversation to
    /// `model` (Claude Code's `PostModelSwitch`), in a report sent at
    /// `sent_at_ms`: it shows at once, with the same context, until an
    /// answer to a request sent after it, or one on the model switched to
    /// (even to a request sent before it), is recorded: the transcript then
    /// has the last word (G89). A report sent before the last one is late and
    /// changes nothing, also once an answer replaced what the last one said.
    pub fn model_switched(
        &mut self,
        model: String,
        sent_at_ms: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let (Some(last), Some(sent_at)) = (self.last_report_ms, sent_at_ms)
            && sent_at < last
        {
            return;
        }
        if sent_at_ms.is_some() {
            self.last_report_ms = sent_at_ms;
        }
        let at_ms = sent_at_ms
            .and_then(|sent_at| i64::try_from(sent_at).ok())
            .unwrap_or_else(now_ms);
        self.switched_model = Some(ModelSwitch {
            model: model.clone(),
            at_ms,
        });
        if !self.caught_up {
            return;
        }
        self.state.switch_model(model);
        self.usage_updated(cx);
    }

    /// SOLO: the usage changed without anything new in the transcript.
    fn usage_updated(&self, cx: &mut Context<Self>) {
        cx.emit(AgentSessionEvent::Updated {
            messages_from: self.state.messages.len().saturating_sub(1),
            tool_calls_from: self.state.tool_calls.len(),
        });
        cx.notify();
    }

    /// SOLO: how the agent was started: Claude Code's `--autocompact` and
    /// `--settings`, and whose project's settings it reads.
    pub fn set_launch(&mut self, launch: SessionLaunch, cx: &mut Context<Self>) {
        if launch == self.launch {
            return;
        }
        self.update_context_rules(|rules| rules.set_launch(&launch), cx);
        self.launch = launch;
    }

    /// SOLO: a hook of the agent reported this of this session's context.
    pub fn context_reported(&mut self, report: &ContextReport, cx: &mut Context<Self>) {
        self.update_context_rules(|rules| rules.add_report(report), cx);
    }

    /// SOLO: what the agent's hooks have reported of this session's context.
    pub fn set_reported_context(&mut self, reported: ReportedContext, cx: &mut Context<Self>) {
        self.update_context_rules(|rules| rules.set_reported(reported), cx);
    }

    fn update_context_rules(
        &mut self,
        update: impl FnOnce(&mut ContextRules),
        cx: &mut Context<Self>,
    ) {
        let window = self.state.usage.context_window;
        update(&mut self.state.context_rules);
        self.state.refresh_context_window();
        if self.state.usage.context_window != window {
            self.usage_updated(cx);
        }
    }

    /// Whether the transcript has been read at least once.
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// The text of the main conversation's last assistant message.
    pub fn latest_assistant_text(&self) -> Option<&str> {
        self.state
            .last_assistant_message()
            .map(|message| message.text.as_str())
    }
}

/// SOLO: whether an answer of the main conversation on `model` says what
/// model runs since `switch` (G89): it's on the model switched to, or it
/// answers a request sent after the switch: when Claude Code recorded the
/// request (`api-request`), or else when it wrote the answer. An answer
/// written before the switch, or still streaming to a request sent before
/// it, was made on the earlier model and is read up to a second late; it
/// doesn't. An answer with no time, as older transcripts have, does.
fn answers_after(
    state: &SessionState,
    switch: &ModelSwitch,
    model: &str,
    request_id: Option<&str>,
    written_at_ms: Option<i64>,
) -> bool {
    if model == switch.model {
        return true;
    }
    let sent_at_ms = request_id
        .and_then(|request_id| state.request_sent_at_ms(request_id))
        .or(written_at_ms);
    sent_at_ms.is_none_or(|sent_at| sent_at >= switch.at_ms)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentKind, MatchedBy};
    use gpui::TestAppContext;
    use std::io::Write as _;

    #[gpui::test]
    async fn test_follows_the_transcript(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(
            br#"{"type":"assistant","message":{"model":"claude-opus-5-5","id":"m1","content":[{"type":"text","text":"one"}]}}
"#,
        )
        .unwrap();
        file.flush().unwrap();
        let location = SessionLocation {
            agent: AgentKind::ClaudeCode,
            session_id: "s".into(),
            path,
            modified: None,
            matched_by: MatchedBy::Chosen,
        };
        let session = cx.new(|cx| AgentSession::new(location, cx));
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&session, move |_, event: &AgentSessionEvent, _| {
                events.borrow_mut().push(event.clone())
            })
            .detach();
        });
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert!(session.is_loaded());
            assert_eq!(session.latest_assistant_text(), Some("one"));
        });

        // Half a line, then the rest.
        file.write_all(br#"{"type":"assistant","message":{"model":"claude-opus-5-5","id":"m2","#)
            .unwrap();
        file.flush().unwrap();
        cx.executor().advance_clock(POLL_INTERVAL);
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert_eq!(session.latest_assistant_text(), Some("one"))
        });
        file.write_all(
            br#""content":[{"type":"text","text":"two"}]}}
"#,
        )
        .unwrap();
        file.flush().unwrap();
        cx.executor().advance_clock(POLL_INTERVAL);
        cx.run_until_parked();
        session.read_with(cx, |session, _| {
            assert_eq!(session.latest_assistant_text(), Some("two"));
            assert_eq!(session.state().messages.len(), 2);
        });
        assert_eq!(
            events.borrow().last(),
            Some(&AgentSessionEvent::Updated {
                messages_from: 0,
                tool_calls_from: 0
            })
        );
    }

    /// SOLO: the model the hook said Claude Code switched to shows at once,
    /// with the same context in its window, until an answer recorded after
    /// the switch (G89).
    #[gpui::test]
    async fn test_model_switch_shows_until_the_next_answer(cx: &mut TestAppContext) {
        let answer = |id: &str, model: &str, context: u64| {
            format!(
                "{{\"type\":\"assistant\",\"message\":{{\"model\":\"{model}\",\"id\":\"{id}\",\"content\":[{{\"type\":\"text\",\"text\":\"{id}\"}}],\"usage\":{{\"input_tokens\":{context},\"output_tokens\":10}}}}}}\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(answer("m1", "claude-opus-5-5", 150_000).as_bytes())
            .unwrap();
        file.flush().unwrap();
        let location = SessionLocation {
            agent: AgentKind::ClaudeCode,
            session_id: "s".into(),
            path,
            modified: None,
            matched_by: MatchedBy::Chosen,
        };
        let session = cx.new(|cx| AgentSession::new(location, cx));
        let shown = |cx: &mut TestAppContext| {
            session.read_with(cx, |session, _| {
                let usage = &session.state().usage;
                (
                    usage.model.clone(),
                    usage.context_tokens,
                    usage.context_window,
                    usage.context_fraction(),
                )
            })
        };

        // Reported before the transcript was read: it shows once it is, the
        // transcript's earlier answer notwithstanding.
        session.update(cx, |session, cx| {
            session.model_switched("claude-sonnet-4-5".into(), Some(10), cx)
        });
        cx.run_until_parked();
        assert_eq!(
            shown(cx),
            (
                Some("claude-sonnet-4-5".into()),
                Some(150_000),
                Some(200_000),
                Some(0.75)
            )
        );

        // To a model of 1M tokens.
        session.update(cx, |session, cx| {
            session.model_switched("claude-opus-5-6".into(), Some(20), cx)
        });
        assert_eq!(
            shown(cx),
            (
                Some("claude-opus-5-6".into()),
                Some(150_000),
                Some(400_000),
                Some(0.375)
            )
        );
        // A report sent before that one comes late: nothing changes.
        session.update(cx, |session, cx| {
            session.model_switched("claude-haiku-4-5".into(), Some(15), cx)
        });
        assert_eq!(shown(cx).0.as_deref(), Some("claude-opus-5-6"));

        // What `/model` itself recorded isn't an answer.
        file.write_all(
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"<command-name>/model</command-name>\"}}\n",
        )
        .unwrap();
        file.flush().unwrap();
        cx.executor().advance_clock(POLL_INTERVAL);
        cx.run_until_parked();
        assert_eq!(shown(cx).0.as_deref(), Some("claude-opus-5-6"));

        // An answer recorded after the switch, with no time (as older
        // transcripts have), says what runs: the transcript wins, also over
        // the lines after it.
        file.write_all(answer("m2", "claude-haiku-4-5", 120_000).as_bytes())
            .unwrap();
        file.flush().unwrap();
        cx.executor().advance_clock(POLL_INTERVAL);
        cx.run_until_parked();
        assert_eq!(
            shown(cx),
            (
                Some("claude-haiku-4-5".into()),
                Some(120_000),
                Some(200_000),
                Some(0.6)
            )
        );
        file.write_all(b"{\"type\":\"mode\",\"mode\":\"normal\"}\n")
            .unwrap();
        file.flush().unwrap();
        cx.executor().advance_clock(POLL_INTERVAL);
        cx.run_until_parked();
        assert_eq!(shown(cx).0.as_deref(), Some("claude-haiku-4-5"));
    }

    /// SOLO: an answer to a request sent before the switch, read after the
    /// report (the transcript is read every second; the report comes at
    /// once), doesn't take the switch back; one sent after it does (G89).
    #[gpui::test]
    async fn test_an_answer_from_before_the_switch_keeps_it(cx: &mut TestAppContext) {
        let at = |seconds: u32| format!("2026-12-23T12:00:{seconds:02}.000Z");
        let ms = |seconds: u32| {
            crate::response_timing::parse_timestamp_ms(&at(seconds)).unwrap() as u64
        };
        let request = |id: &str, seconds: u32| {
            format!(
                "{{\"type\":\"api-request\",\"id\":\"{id}\",\"timestamp\":\"{}\"}}\n",
                at(seconds)
            )
        };
        let answer = |id: &str, request: Option<&str>, model: &str, context: u64, seconds: u32| {
            let request = request
                .map(|request| format!("\"requestRef\":\"{request}\",\"apiBlockIndex\":0,"))
                .unwrap_or_default();
            format!(
                "{{\"type\":\"assistant\",{request}\"timestamp\":\"{}\",\"message\":{{\"model\":\"{model}\",\"id\":\"{id}\",\"content\":[{{\"type\":\"text\",\"text\":\"{id}\"}}],\"usage\":{{\"input_tokens\":{context},\"output_tokens\":10}}}}}}\n",
                at(seconds)
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(answer("m1", None, "claude-opus-5-5", 100_000, 1).as_bytes())
            .unwrap();
        file.flush().unwrap();
        let location = SessionLocation {
            agent: AgentKind::ClaudeCode,
            session_id: "s".into(),
            path,
            modified: None,
            matched_by: MatchedBy::Chosen,
        };
        let session = cx.new(|cx| AgentSession::new(location, cx));
        cx.run_until_parked();
        let mut append = |text: String, cx: &mut TestAppContext| {
            file.write_all(text.as_bytes()).unwrap();
            file.flush().unwrap();
            cx.executor().advance_clock(POLL_INTERVAL);
            cx.run_until_parked();
        };
        let shown = |cx: &mut TestAppContext| {
            session.read_with(cx, |session, _| {
                let usage = &session.state().usage;
                (usage.model.clone(), usage.context_tokens, usage.context_window)
            })
        };

        // Switched at 0:10, while a request sent at 0:05 is answered.
        append(request("r2", 5), cx);
        session.update(cx, |session, cx| {
            session.model_switched("claude-sonnet-4-5".into(), Some(ms(10)), cx)
        });
        assert_eq!(shown(cx).0.as_deref(), Some("claude-sonnet-4-5"));
        // Its answer, written before the switch but read after the report.
        append(answer("m2", Some("r2"), "claude-opus-5-5", 120_000, 9), cx);
        assert_eq!(
            shown(cx),
            (Some("claude-sonnet-4-5".into()), Some(120_000), Some(200_000))
        );
        // More of it, still streaming after the switch.
        append(answer("m2", Some("r2"), "claude-opus-5-5", 130_000, 12), cx);
        assert_eq!(
            shown(cx),
            (Some("claude-sonnet-4-5".into()), Some(130_000), Some(200_000))
        );
        // With no request recorded, the time it was written tells.
        append(answer("m3", None, "claude-opus-5-5", 140_000, 9), cx);
        assert_eq!(shown(cx).0.as_deref(), Some("claude-sonnet-4-5"));

        // The answer to a request sent after the switch: the transcript wins,
        // also on a model other than the one switched to.
        append(request("r4", 20), cx);
        append(answer("m4", Some("r4"), "claude-haiku-4-5", 150_000, 21), cx);
        assert_eq!(
            shown(cx),
            (Some("claude-haiku-4-5".into()), Some(150_000), Some(200_000))
        );

        // A report sent before the last one, coming after the answer: late,
        // nothing changes.
        session.update(cx, |session, cx| {
            session.model_switched("claude-opus-5-6".into(), Some(ms(8)), cx)
        });
        assert_eq!(shown(cx).0.as_deref(), Some("claude-haiku-4-5"));
        append(answer("m5", Some("r4"), "claude-haiku-4-5", 150_000, 22), cx);
        assert_eq!(shown(cx).0.as_deref(), Some("claude-haiku-4-5"));
        // A later one shows.
        session.update(cx, |session, cx| {
            session.model_switched("claude-opus-5-6".into(), Some(ms(30)), cx)
        });
        assert_eq!(
            shown(cx),
            (Some("claude-opus-5-6".into()), Some(150_000), Some(400_000))
        );
    }

    /// An answer of `model` with 150K tokens of context, as recorded.
    fn answer(id: &str, model: &str) -> String {
        format!(
            r#"{{"type":"assistant","version":"2.1.358","message":{{"model":"{model}","id":"{id}","content":[],"usage":{{"input_tokens":150000,"output_tokens":1}}}}}}
"#
        )
    }

    /// The session `id` of `agent`, whose transcript, in the config folder
    /// `config`, starts with `text`.
    fn session_in(
        config: &std::path::Path,
        agent: AgentKind,
        id: &str,
        text: &str,
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<AgentSession>, std::path::PathBuf) {
        let project = config.join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        let path = project.join(format!("{id}.jsonl"));
        std::fs::write(&path, text).unwrap();
        let location = SessionLocation {
            agent,
            session_id: id.into(),
            path: path.clone(),
            modified: None,
            matched_by: MatchedBy::Reported,
        };
        (cx.new(|cx| AgentSession::new(location, cx)), path)
    }

    /// The context window of `session` after the next poll.
    fn window(session: &gpui::Entity<AgentSession>, cx: &mut TestAppContext) -> Option<u64> {
        cx.executor().advance_clock(POLL_INTERVAL);
        cx.run_until_parked();
        session.read_with(cx, |session, _| session.state().usage.context_window)
    }

    fn append(path: &std::path::Path, line: &str) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn launched(command: &str) -> SessionLaunch {
        SessionLaunch {
            arguments: crate::command_arguments(command),
            ..Default::default()
        }
    }

    /// SOLO: Claude Code's settings, how it was started and what its hooks
    /// reported decide the context window; a change shows without a new
    /// answer, and stays when the transcript is read again from its start.
    #[gpui::test]
    async fn test_context_window_follows_its_sources(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (session, path) = session_in(
            dir.path(),
            AgentKind::ClaudeCode,
            "s",
            &answer("m1", "claude-opus-5-6"),
            cx,
        );
        let updates = std::rc::Rc::new(std::cell::Cell::new(0));
        cx.update(|cx| {
            let updates = updates.clone();
            cx.subscribe(&session, move |_, _: &AgentSessionEvent, _| {
                updates.set(updates.get() + 1)
            })
            .detach();
        });
        assert_eq!(window(&session, cx), Some(400_000));

        // The size for every model, edited while it runs.
        let settings = dir.path().join("settings.json");
        let before = updates.get();
        std::fs::write(&settings, r#"{ "autoCompactWindow": 300000 }"#).unwrap();
        assert_eq!(window(&session, cx), Some(300_000));
        assert_eq!(updates.get(), before + 1);
        assert_eq!(window(&session, cx), Some(300_000));
        assert_eq!(updates.get(), before + 1);

        // `/model`.
        let switch = |model: &str, sent_at_ms: u64, cx: &mut TestAppContext| {
            session.update(cx, |session, cx| {
                session.model_switched(model.into(), Some(sent_at_ms), cx)
            })
        };
        switch("claude-sonnet-4-5", 1, cx);
        assert_eq!(window(&session, cx), Some(200_000));
        switch("claude-opus-5-6", 2, cx);
        assert_eq!(window(&session, cx), Some(300_000));

        // Started with a size of its own.
        session.update(cx, |session, cx| {
            session.set_launch(launched("claude --autocompact 500k"), cx)
        });
        assert_eq!(window(&session, cx), Some(500_000));
        // What a hook reported of its environment.
        let report = ContextReport::parse("auto_compact_window=200000");
        session.update(cx, |session, cx| session.context_reported(&report, cx));
        assert_eq!(window(&session, cx), Some(200_000));

        // Rewritten shorter: read again from its start.
        std::fs::write(&path, answer("m", "claude-opus-5-6")).unwrap();
        assert_eq!(window(&session, cx), Some(200_000));
        session.read_with(cx, |session, _| {
            assert_eq!(session.state().usage.context_tokens, Some(150_000))
        });
    }

    /// SOLO: `/autocompact` in one session is for it and later ones, not for
    /// another that runs, whether its settings are written before or after
    /// the command is recorded.
    #[gpui::test]
    async fn test_autocompact_changes_only_its_own_session(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let first_answer = answer("m1", "claude-opus-5-6");
        let new_session = |id: &str, cx: &mut TestAppContext| {
            session_in(dir.path(), AgentKind::ClaudeCode, id, &first_answer, cx)
        };
        let save = |size: u64| {
            std::fs::write(
                dir.path().join("settings.json"),
                // Each size has a length of its own, so that a write is seen
                // even within the clock's resolution.
                format!(
                    r#"{{"modelSettings":{{"claude-opus-5-6":{{"autoCompactWindow":{size}}}}}}}{}"#,
                    " ".repeat((size / 100_000) as usize)
                ),
            )
            .unwrap()
        };
        let command = r#"{"type":"user","message":{"role":"user","content":"<command-name>/autocompact</command-name>"}}"#;
        let (one, one_path) = new_session("one", cx);
        let (other, _) = new_session("other", cx);
        assert_eq!(window(&one, cx), Some(400_000));
        assert_eq!(window(&other, cx), Some(400_000));

        // Saved, then recorded.
        save(300_000);
        assert_eq!(window(&one, cx), Some(400_000));
        append(&one_path, command);
        assert_eq!(window(&one, cx), Some(300_000));
        assert_eq!(window(&other, cx), Some(400_000));

        // Recorded, then saved.
        append(&one_path, command);
        assert_eq!(window(&one, cx), Some(300_000));
        save(500_000);
        assert_eq!(window(&one, cx), Some(500_000));
        assert_eq!(window(&other, cx), Some(400_000));

        // One seen from now on has what's saved.
        let (later, _) = new_session("later", cx);
        assert_eq!(window(&later, cx), Some(500_000));
    }

    /// SOLO: a Codex session's window is the one it records, whatever Claude
    /// Code's settings, flags and hooks say.
    #[gpui::test]
    async fn test_codex_keeps_its_recorded_window(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{ "autoCompactWindow": 100000, "autoCompactEnabled": false }"#,
        )
        .unwrap();
        let (session, _) = session_in(
            dir.path(),
            AgentKind::Codex,
            "s",
            r#"{"timestamp":"2026-11-09T10:00:05.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":12000,"cached_input_tokens":8000,"cache_write_input_tokens":0,"output_tokens":300,"total_tokens":12300},"last_token_usage":{"input_tokens":12000,"cached_input_tokens":8000,"cache_write_input_tokens":0,"output_tokens":300,"total_tokens":12300},"model_context_window":258400}}}
"#,
            cx,
        );
        assert_eq!(window(&session, cx), Some(258_400));
        let report = ContextReport::parse(
            "model=gpt-5,context_window_size=1000000,auto_compact_window=100000",
        );
        session.update(cx, |session, cx| {
            session.set_launch(launched("codex --autocompact 150k"), cx);
            session.context_reported(&report, cx);
        });
        assert_eq!(window(&session, cx), Some(258_400));
        session.update(cx, |session, cx| {
            let mut reported = ReportedContext::default();
            reported.add(&report);
            session.set_reported_context(reported, cx)
        });
        assert_eq!(window(&session, cx), Some(258_400));
    }
}
