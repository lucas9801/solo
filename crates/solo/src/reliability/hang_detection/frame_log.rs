//! Writes the frames that took long enough to notice to the log: how long each
//! took and what the UI thread was doing.
//!
//! SOLO: a line names code locations, actions, views and kinds of input, all of
//! them fixed names from the source code. It never holds file contents,
//! commands or terminal text.

use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fmt::{self, Display, Write as _};
use std::panic::Location;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeDelta};
use collections::{HashMap, HashSet};
use gpui::profiler::hang::{HangIncident, HangMonitorPoll, HangMonitorPollReason};
use gpui::profiler::journal::{ForegroundEvent, IntervalBoundary};
use itertools::Itertools as _;

/// The same place gets at most one line in this time.
const SAME_PLACE_INTERVAL: Duration = Duration::from_secs(60);
const SUMMARY_INTERVAL: Duration = Duration::from_secs(10 * 60);
const SUMMARY_LEVELS: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(500),
];
const SUMMARY_PLACES: usize = 3;
/// A line names at most this many pieces of work that ran one after another.
const MAX_PIECES: usize = 3;
const MAX_COUNTED_SPANS: usize = 256;

/// What the UI thread was doing. The rate limit and the summary group slow
/// frames by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Place {
    Task(&'static Location<'static>),
    ShortTasks,
    Action(&'static str),
    Input(&'static str),
    Drawing,
    View {
        name: &'static str,
        phase: &'static str,
    },
    Presenting,
}

impl Place {
    fn of(event: &ForegroundEvent) -> Self {
        match event {
            ForegroundEvent::TaskPoll(timing) => Self::Task(timing.location),
            ForegroundEvent::Action(timing) => Self::Action(timing.name),
            ForegroundEvent::Input(timing) => Self::Input(timing.kind),
            ForegroundEvent::Draw(_) => Self::Drawing,
            ForegroundEvent::View(timing) => Self::View {
                name: timing.name,
                phase: timing.phase.as_str(),
            },
            ForegroundEvent::Present(_) => Self::Presenting,
            ForegroundEvent::SmallPolls(_) => Self::ShortTasks,
        }
    }
}

impl Display for Place {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Task(location) => write!(formatter, "task {location}"),
            Self::ShortTasks => formatter.write_str("many short tasks"),
            Self::Action(name) => write!(formatter, "action {name}"),
            Self::Input(kind) => write!(formatter, "input {kind}"),
            Self::Drawing => formatter.write_str("drawing"),
            Self::View { name, phase } => write!(formatter, "view {name} {phase}"),
            Self::Presenting => formatter.write_str("presenting"),
        }
    }
}

struct SlowFrame {
    start: Instant,
    end: Instant,
    duration: Duration,
    place: Place,
    pieces: String,
}

/// Collects slow frames and turns them into log lines.
pub struct FrameLog {
    threshold: Duration,
    trace_threshold: Duration,
    counted: CountedSpans,
    lines: HashMap<Place, LastLine>,
    traced: HashSet<Place>,
    summary: Summary,
}

struct LastLine {
    at: Instant,
    skipped_since: usize,
}

#[derive(Default)]
pub struct FrameLogOutput {
    pub lines: Vec<String>,
    /// Whether a place was slow enough for a task trace for the first time.
    pub save_trace: bool,
}

impl FrameLog {
    /// Logs frames that took at least `threshold`, and asks for a task trace the
    /// first time a place takes at least `trace_threshold`.
    pub fn new(threshold: Duration, trace_threshold: Duration, now: Instant) -> Self {
        Self {
            threshold,
            trace_threshold,
            counted: CountedSpans::default(),
            lines: HashMap::default(),
            traced: HashSet::default(),
            summary: Summary::new(now),
        }
    }

    pub fn record(
        &mut self,
        poll: &HangMonitorPoll,
        now: Instant,
        clock: DateTime<Local>,
    ) -> FrameLogOutput {
        let mut output = FrameLogOutput::default();
        for incident in &poll.incidents {
            let frame = self.slow_frame(incident);
            self.record_frame(frame, now, clock, &mut output);
        }

        let is_last = poll.reason == HangMonitorPollReason::Flush;
        output.lines.extend(self.summary.take_if_due(now, is_last));
        output
    }

    fn record_frame(
        &mut self,
        frame: Option<SlowFrame>,
        now: Instant,
        clock: DateTime<Local>,
        output: &mut FrameLogOutput,
    ) {
        let Some(frame) = frame else {
            return;
        };
        self.counted.add(frame.start, frame.end);
        self.summary.add(&frame);
        if frame.duration >= self.trace_threshold {
            output.save_trace |= self.traced.insert(frame.place);
        }

        let skipped = match self.lines.get_mut(&frame.place) {
            Some(last) if now.saturating_duration_since(last.at) < SAME_PLACE_INTERVAL => {
                last.skipped_since += 1;
                return;
            }
            Some(last) => last.skipped_since,
            None => 0,
        };
        self.lines.insert(
            frame.place,
            LastLine {
                at: now,
                skipped_since: 0,
            },
        );

        let started_at = TimeDelta::from_std(now.saturating_duration_since(frame.start))
            .ok()
            .and_then(|ago| clock.checked_sub_signed(ago))
            .unwrap_or(clock);
        let mut line = format!(
            "Slow frame: {} from {}: {}",
            Milliseconds(frame.duration),
            started_at.format("%H:%M:%S%.3f"),
            frame.pieces
        );
        if skipped > 0 {
            write!(
                line,
                " ({skipped} more here since the last line about this place)"
            )
            .ok();
        }
        output.lines.push(line);
    }

    /// The length of a slow frame is that of the longest single piece of work,
    /// or of the whole frame when it was made of many short ones.
    fn slow_frame(&self, incident: &HangIncident) -> Option<SlowFrame> {
        let snapshot = &incident.snapshot;
        let mut contributors = incident.contributors.clone();
        let mut whole_frame = None;
        if let IntervalBoundary::Presented(presented) = &snapshot.boundary {
            contributors.push(ForegroundEvent::Present(presented.presentation));
            whole_frame = presented
                .frame
                .work_start()
                .map(|start| (start, presented.presentation.present_end));
        }

        let mut pieces = outermost(contributors)
            .into_iter()
            .map(|event| {
                let duration = self.counted.uncounted(event.start_time(), event.end_time());
                (duration, event)
            })
            .collect::<Vec<_>>();
        pieces.sort_by_key(|(duration, _)| Reverse(*duration));

        let &(longest, event) = pieces.first()?;
        let (mut start, mut end, mut duration) = (event.start_time(), event.end_time(), longest);
        if let Some((frame_start, frame_end)) = whole_frame {
            let frame_duration = self.counted.uncounted(frame_start, frame_end);
            if frame_duration > duration {
                (start, end, duration) = (frame_start, frame_end, frame_duration);
            }
        }
        if duration < self.threshold {
            return None;
        }

        // Pieces that took less than a tenth of the frame didn't make it slow.
        pieces.retain(|(piece, _)| *piece * 10 >= duration);
        pieces.truncate(MAX_PIECES);
        let mut descriptions = pieces
            .iter()
            .map(|(_, event)| describe(event, &snapshot.events))
            .collect::<Vec<_>>();
        let short_tasks = snapshot.small_poll_summary().total;
        if short_tasks > longest || descriptions.is_empty() {
            let text = format!("{} {}", Place::ShortTasks, Milliseconds(short_tasks));
            descriptions.insert(0, (Place::ShortTasks, text));
        }

        Some(SlowFrame {
            start,
            end,
            duration,
            place: descriptions.first()?.0,
            pieces: descriptions.iter().map(|(_, text)| text).join("; "),
        })
    }
}

/// Drops the events that happened inside another one.
fn outermost(mut events: Vec<ForegroundEvent>) -> Vec<ForegroundEvent> {
    events.sort_by_key(|event| (event.start_time(), Reverse(event.end_time())));
    let mut covered_until = None;
    events.retain(|event| {
        let end = event.end_time();
        let is_outermost = covered_until.is_none_or(|until| end > until);
        if is_outermost {
            covered_until = Some(end);
        }
        is_outermost
    });
    events
}

/// Names a piece of work and what took most of its time inside it.
fn describe(event: &ForegroundEvent, events: &[ForegroundEvent]) -> (Place, String) {
    let mut chain = vec![*event];
    let mut current = *event;
    while let Some(inner) = events
        .iter()
        .filter(|inner| {
            inner.start_time() >= current.start_time()
                && inner.end_time() <= current.end_time()
                && inner.duration() < current.duration()
                && inner.duration() * 2 >= current.duration()
        })
        .max_by_key(|inner| inner.duration())
    {
        current = *inner;
        // Views nest many levels deep, only the innermost one says where the
        // time went.
        if let (Some(ForegroundEvent::View(_)), ForegroundEvent::View(_)) = (chain.last(), inner) {
            chain.pop();
        }
        chain.push(current);
    }

    let text = chain
        .iter()
        .map(|event| {
            let mut text = format!("{} {}", Place::of(event), Milliseconds(event.duration()));
            if let ForegroundEvent::Draw(timing) = event {
                write!(
                    text,
                    " (layout {}, prepaint {}, paint {})",
                    Milliseconds(timing.phases.request_layout),
                    Milliseconds(timing.phases.prepaint),
                    Milliseconds(timing.phases.paint),
                )
                .ok();
            }
            text
        })
        .join(" > ");
    (Place::of(&current), text)
}

/// The times that are already part of a recorded slow frame.
///
/// Work that was still running when a frame inside it was presented is only
/// known once it ends, after that frame was recorded. Its line then covers only
/// the time that no other line did.
#[derive(Default)]
struct CountedSpans(VecDeque<(Instant, Instant)>);

impl CountedSpans {
    fn add(&mut self, mut start: Instant, mut end: Instant) {
        self.0.retain(|(other_start, other_end)| {
            let is_apart = *other_end < start || *other_start > end;
            if !is_apart {
                start = start.min(*other_start);
                end = end.max(*other_end);
            }
            is_apart
        });
        if self.0.len() == MAX_COUNTED_SPANS {
            self.0.pop_front();
        }
        self.0.push_back((start, end));
    }

    fn uncounted(&self, start: Instant, end: Instant) -> Duration {
        let counted = self
            .0
            .iter()
            .map(|(other_start, other_end)| {
                (*other_end)
                    .min(end)
                    .saturating_duration_since((*other_start).max(start))
            })
            .sum();
        end.saturating_duration_since(start).saturating_sub(counted)
    }
}

struct Summary {
    since: Instant,
    counts: [usize; SUMMARY_LEVELS.len()],
    longest: HashMap<Place, Duration>,
}

impl Summary {
    fn new(since: Instant) -> Self {
        Self {
            since,
            counts: Default::default(),
            longest: HashMap::default(),
        }
    }

    fn add(&mut self, frame: &SlowFrame) {
        for (count, level) in self.counts.iter_mut().zip(SUMMARY_LEVELS) {
            *count += usize::from(frame.duration >= level);
        }
        let longest = self.longest.entry(frame.place).or_default();
        *longest = (*longest).max(frame.duration);
    }

    fn take_if_due(&mut self, now: Instant, is_last: bool) -> Option<String> {
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed < SUMMARY_INTERVAL && !is_last {
            return None;
        }
        let finished = std::mem::replace(self, Self::new(now));
        if finished.longest.is_empty() {
            return None;
        }

        let counts = finished
            .counts
            .iter()
            .zip(SUMMARY_LEVELS)
            .map(|(count, level)| format!("{count} of at least {}", Milliseconds(level)))
            .join(", ");
        let longest = finished
            .longest
            .iter()
            .sorted_by_key(|(_, duration)| Reverse(**duration))
            .take(SUMMARY_PLACES)
            .map(|(place, duration)| format!("{} in {place}", Milliseconds(*duration)))
            .join("; ");
        Some(format!(
            "Slow frames in the last {} seconds: {counts}. Longest: {longest}",
            elapsed.as_secs()
        ))
    }
}

struct Milliseconds(Duration);

impl Display for Milliseconds {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ms", self.0.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use gpui::WindowId;
    use gpui::profiler::journal::{
        ForegroundJournalEntry, FrameSnapshot, InputTiming, IntervalSealer, PollSummary,
        PresentedFrame, SmallPollFlush,
    };
    use gpui::profiler::{
        ActionTiming, DrawPhases, FrameTiming, PresentTiming, TaskTiming, ViewPhase, ViewTiming,
        YieldTime,
    };

    use super::*;

    const THRESHOLD: Duration = Duration::from_millis(50);
    const TRACE_THRESHOLD: Duration = Duration::from_millis(100);

    #[test]
    fn test_logs_only_frames_that_reach_the_threshold() {
        let mut test = Test::new();
        let place = Location::caller();

        assert!(test.record(0, vec![]).is_empty());
        assert!(test.record(0, vec![task(place, 0, 49)]).is_empty());
        let lines = test.record(100, vec![task(place, 0, 50)]);
        assert_eq!(
            lines,
            [format!(
                "Slow frame: 50 ms from {}: task {place} 50 ms",
                test.time_of(0)
            )]
        );
    }

    #[test]
    fn test_writes_nothing_without_slow_frames() {
        let mut test = Test::new();
        for minute in 1..60 {
            let now = minute * 60_000;
            let lines = test.record(now, vec![task(Location::caller(), now - 49, now)]);
            assert!(lines.is_empty(), "{lines:?}");
        }
        assert!(test.flush(60 * 60_000).is_empty());
    }

    #[test]
    fn test_logs_a_place_at_most_once_a_minute() {
        let mut test = Test::new();
        let (first, second) = (Location::caller(), other_place());

        assert_eq!(test.record(1_000, vec![task(first, 0, 60)]).len(), 1);
        assert_eq!(
            test.record(
                2_000,
                vec![task(first, 1_000, 1_080), task(second, 1_100, 1_170)]
            )
            .len(),
            1,
            "only the other place gets a line"
        );
        assert!(
            test.record(60_999, vec![task(first, 60_000, 60_070)])
                .is_empty()
        );
        let lines = test.record(61_000, vec![task(first, 60_900, 60_990)]);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!(
                "task {first} 90 ms (2 more here since the last line about this place)"
            )),
            "{lines:?}"
        );
        let lines = test.record(121_000, vec![task(first, 120_900, 120_990)]);
        assert!(
            lines[0].ends_with(&format!("task {first} 90 ms")),
            "{lines:?}"
        );
    }

    #[test]
    fn test_sums_up_every_ten_minutes() {
        let mut test = Test::new();
        let action = |name, start, end| {
            ForegroundEvent::Action(ActionTiming {
                name,
                start: at(start),
                end: at(end),
            })
        };
        test.record(
            10_000,
            vec![
                action("a::Short", 0, 60),
                action("a::Long", 1_000, 1_700),
                action("a::Middle", 2_000, 2_150),
                action("a::Middle", 3_000, 3_120),
                action("a::Shorter", 4_000, 4_055),
            ],
        );
        assert!(test.record(599_999, vec![]).is_empty());
        assert_eq!(
            test.record(600_000, vec![]),
            [
                "Slow frames in the last 600 seconds: 5 of at least 50 ms, 3 of at least 100 ms, \
                 1 of at least 500 ms. Longest: 700 ms in action a::Long; 150 ms in action \
                 a::Middle; 60 ms in action a::Short"
            ]
        );
        assert!(test.record(1_200_000, vec![]).is_empty());

        test.record(1_300_000, vec![action("a::Long", 1_250_000, 1_250_080)]);
        assert_eq!(
            test.flush(1_320_000),
            [
                "Slow frames in the last 120 seconds: 1 of at least 50 ms, 0 of at least 100 ms, \
                 0 of at least 500 ms. Longest: 80 ms in action a::Long"
            ],
            "quitting writes what there is so far"
        );
    }

    #[test]
    fn test_names_what_took_the_time() {
        let mut test = Test::new();
        let view = |name, phase, start, end| {
            ForegroundEvent::View(ViewTiming {
                name,
                phase,
                start: at(start),
                end: at(end),
                self_duration: Duration::from_millis(end - start),
            })
        };
        let events = vec![
            view("Panel", ViewPhase::RequestLayout, 21, 30),
            view("Editor", ViewPhase::Prepaint, 42, 180),
            view("Workspace", ViewPhase::Prepaint, 41, 190),
            ForegroundEvent::Draw(FrameTiming {
                phases: DrawPhases {
                    request_layout: Duration::from_millis(20),
                    prepaint: Duration::from_millis(150),
                    paint: Duration::from_millis(9),
                },
                ..frame(20, 200)
            }),
            ForegroundEvent::Action(ActionTiming {
                name: "workspace::Open",
                start: at(5),
                end: at(210),
            }),
            ForegroundEvent::Input(InputTiming {
                kind: "key_down",
                start: at(0),
                end: at(212),
                caused_invalidation: true,
            }),
        ];
        let lines = test.record(1_000, events);
        assert_eq!(
            lines,
            [format!(
                "Slow frame: 212 ms from {}: input key_down 212 ms > action workspace::Open 205 ms \
                 > drawing 180 ms (layout 20 ms, prepaint 150 ms, paint 9 ms) > view Editor \
                 prepaint 138 ms",
                test.time_of(0)
            )]
        );
    }

    #[test]
    fn test_adds_up_the_pieces_of_one_frame() {
        let mut test = Test::new();
        let (first, second) = (Location::caller(), other_place());
        let presented = |start: u64, length: u64| PresentedFrame {
            frame: FrameTiming {
                signal_at: Some(at(start)),
                dirty_at: Some(at(start)),
                ..frame(start + length - 10, start + length - 2)
            },
            presentation: presentation(start + length - 2, start + length),
        };

        // Neither task is slow alone, the frame is.
        let lines = test.record_presented(
            1_000,
            vec![task(first, 0, 20), task(second, 20, 49)],
            presented(0, 60),
        );
        assert_eq!(
            lines,
            [format!(
                "Slow frame: 60 ms from {}: task {second} 29 ms; task {first} 20 ms",
                test.time_of(0)
            )]
        );
        assert!(
            test.record_presented(
                2_000,
                vec![task(other_place(), 1_000, 1_030)],
                presented(1_000, 40)
            )
            .is_empty(),
            "a frame over the display's budget isn't slow yet"
        );
    }

    #[test]
    fn test_names_many_short_tasks() {
        let mut test = Test::new();
        let presented = PresentedFrame {
            frame: FrameTiming {
                signal_at: Some(at(0)),
                dirty_at: Some(at(0)),
                ..frame(75, 78)
            },
            presentation: presentation(78, 80),
        };
        let mut snapshot = snapshot(
            vec![task(Location::caller(), 0, 5)],
            IntervalBoundary::Presented(presented),
        );
        snapshot.small_polls.push(SmallPollFlush {
            summary: PollSummary {
                count: 900,
                total: Duration::from_millis(65),
            },
            since: at(5),
            until: at(75),
        });
        let lines = test.record_snapshot(1_000, snapshot);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(": many short tasks 65 ms"), "{lines:?}");
    }

    #[test]
    fn test_counts_a_frame_inside_other_work_once() {
        let mut test = Test::new();
        let place = Location::caller();
        let drawn = ForegroundEvent::Draw(frame(10, 200));
        let presented = PresentedFrame {
            frame: frame(10, 200),
            presentation: presentation(200, 205),
        };

        // The task that drew the frame is only known once it ends.
        assert_eq!(
            test.record_presented(1_000, vec![drawn], presented).len(),
            1
        );
        assert!(
            test.record(2_000, vec![task(place, 0, 210)]).is_empty(),
            "nearly all of the task was the frame"
        );
        let lines = test.record(3_000, vec![task(place, 0, 300)]);
        assert_eq!(
            lines,
            [format!(
                "Slow frame: 110 ms from {}: task {place} 300 ms",
                test.time_of(0)
            )],
            "only the time outside the frame counts"
        );
    }

    #[test]
    fn test_logs_slow_submissions() {
        let mut test = Test::new();
        let presented = PresentedFrame {
            frame: frame(0, 1),
            presentation: presentation(1, 71),
        };
        let mut snapshots =
            IntervalSealer::new(at(0)).push_entries([ForegroundJournalEntry::Boundary(
                IntervalBoundary::Presented(presented),
            )]);
        let snapshot = snapshots.pop().expect("the frame should end an interval");
        assert_eq!(
            test.record_snapshot(1_000, snapshot),
            [format!(
                "Slow frame: 70 ms from {}: presenting 70 ms",
                test.time_of(1)
            )]
        );
    }

    #[test]
    fn test_asks_for_one_task_trace_per_place() {
        let mut test = Test::new();
        let place = Location::caller();
        let mut save_trace = |now, start, end| {
            let snapshot = snapshot(
                vec![task(place, start, end)],
                IntervalBoundary::Idle { ended_at: at(end) },
            );
            let poll = HangMonitorPoll {
                incidents: detect(snapshot).into_iter().collect(),
                ..empty_poll()
            };
            test.poll(now, poll).save_trace
        };
        assert!(!save_trace(1_000, 0, 99));
        // The place already has its line for this minute.
        assert!(save_trace(2_000, 1_000, 1_100));
        assert!(!save_trace(90_000, 80_000, 80_200));
    }

    struct Test {
        log: FrameLog,
        clock: DateTime<Local>,
    }

    impl Test {
        fn new() -> Self {
            Self {
                log: FrameLog::new(THRESHOLD, TRACE_THRESHOLD, at(0)),
                clock: Local::now(),
            }
        }

        fn time_of(&self, milliseconds: u64) -> String {
            let time = self.clock + Duration::from_millis(milliseconds);
            time.format("%H:%M:%S%.3f").to_string()
        }

        fn poll(&mut self, now: u64, poll: HangMonitorPoll) -> FrameLogOutput {
            self.log
                .record(&poll, at(now), self.clock + Duration::from_millis(now))
        }

        /// Every outermost event is an interval of its own, like when the UI
        /// thread goes idle in between.
        fn record(&mut self, now: u64, events: Vec<ForegroundEvent>) -> Vec<String> {
            let incidents = outermost(events.clone())
                .into_iter()
                .filter_map(|outer| {
                    let events = events
                        .iter()
                        .filter(|event| {
                            event.start_time() >= outer.start_time()
                                && event.end_time() <= outer.end_time()
                        })
                        .copied()
                        .collect();
                    detect(snapshot(
                        events,
                        IntervalBoundary::Idle {
                            ended_at: outer.end_time(),
                        },
                    ))
                })
                .collect();
            let poll = HangMonitorPoll {
                incidents,
                ..empty_poll()
            };
            self.poll(now, poll).lines
        }

        fn record_presented(
            &mut self,
            now: u64,
            events: Vec<ForegroundEvent>,
            presented: PresentedFrame,
        ) -> Vec<String> {
            self.record_snapshot(
                now,
                snapshot(events, IntervalBoundary::Presented(presented)),
            )
        }

        fn record_snapshot(&mut self, now: u64, snapshot: FrameSnapshot) -> Vec<String> {
            let poll = HangMonitorPoll {
                incidents: detect(snapshot).into_iter().collect(),
                ..empty_poll()
            };
            self.poll(now, poll).lines
        }

        fn flush(&mut self, now: u64) -> Vec<String> {
            let poll = HangMonitorPoll {
                reason: HangMonitorPollReason::Flush,
                ..empty_poll()
            };
            self.poll(now, poll).lines
        }
    }

    fn at(milliseconds: u64) -> Instant {
        static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        *START + Duration::from_millis(milliseconds)
    }

    fn other_place() -> &'static Location<'static> {
        Location::caller()
    }

    fn task(location: &'static Location<'static>, start: u64, end: u64) -> ForegroundEvent {
        ForegroundEvent::TaskPoll(TaskTiming {
            location,
            start: at(start),
            end: YieldTime(at(end)),
            ..TaskTiming::placeholder()
        })
    }

    fn frame(draw_start: u64, draw_end: u64) -> FrameTiming {
        FrameTiming {
            window_id: WindowId::from(1),
            dirty_at: Some(at(draw_start)),
            invalidations: 1,
            draw_start: at(draw_start),
            draw_end: at(draw_end),
            refresh_interval: None,
            signal_at: None,
            phases: DrawPhases::default(),
        }
    }

    fn presentation(start: u64, end: u64) -> PresentTiming {
        PresentTiming {
            window_id: WindowId::from(1),
            present_start: at(start),
            present_end: at(end),
            animation_interval: None,
        }
    }

    fn snapshot(events: Vec<ForegroundEvent>, boundary: IntervalBoundary) -> FrameSnapshot {
        FrameSnapshot {
            interval_start: at(0),
            boundary,
            events,
            small_polls: Vec::new(),
            dropped_events: 0,
            journal_discontinuous: false,
        }
    }

    fn detect(snapshot: FrameSnapshot) -> Option<HangIncident> {
        HangIncident::detect(snapshot, THRESHOLD, THRESHOLD)
    }

    fn empty_poll() -> HangMonitorPoll {
        HangMonitorPoll {
            incidents: Vec::new(),
            first_present_at: None,
            active_time: Duration::ZERO,
            reason: HangMonitorPollReason::Interval,
        }
    }
}
