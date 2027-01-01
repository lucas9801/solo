use std::fmt::Display;
use std::panic::Location;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use collections::HashMap;
use itertools::Itertools;
use log::info;

/// How long the UI thread must be busy with one thing before it is logged as
/// stuck.
const STUCK_FOREGROUND_AFTER: Duration = Duration::from_secs(5);

#[derive(Debug, Hash, Eq, PartialEq)]
enum PerfIssue {
    Background(&'static Location<'static>),
}

/// Logs the hangs that the frame log doesn't: those of background workers, and
/// foreground work that is still running, which the frame log only sees once it
/// ends.
pub struct Reporter {
    monitor_interval: Duration,
    forget_after: Duration,
    history: HashMap<PerfIssue, Instant>,
    report_longer_then: Duration,
    foreground_thread: ThreadId,
    stuck_since: Option<Instant>,
}

type ReportMade = bool;
impl Reporter {
    pub fn new(
        monitor_interval: Duration,
        report_longer_then: Duration,
        foreground_thread: ThreadId,
    ) -> Self {
        Self {
            monitor_interval,
            forget_after: Duration::from_mins(5),
            history: HashMap::default(),
            report_longer_then,
            foreground_thread,
            stuck_since: None,
        }
    }

    /// `collected_from` is a time right before the statistics were taken. Work
    /// that ends after it was still running.
    pub fn check_and_report(
        &mut self,
        collected_from: Instant,
        task_stats: &[gpui::ThreadTaskStatistics],
        action_stats: &gpui::ActionStatistics,
    ) -> ReportMade {
        let mut reported_task_hangs = false;
        if let Some(line) = self.stuck_foreground(collected_from, task_stats, action_stats) {
            info!("{line}");
            reported_task_hangs = true;
        }
        reported_task_hangs |= self.report_hanging_background(task_stats);
        reported_task_hangs
    }

    fn hold_report(&self, issue: PerfIssue) -> bool {
        self.history
            .get(&issue)
            .map(Instant::elapsed)
            .is_some_and(|since_report| since_report > self.monitor_interval)
    }
    fn update_reported(&mut self, new: impl Iterator<Item = PerfIssue>) {
        let now = Instant::now();
        for issue in new {
            if self
                .history
                .get(&issue)
                .is_none_or(|s| s.elapsed() > self.forget_after)
            {
                self.history.insert(issue, now);
            }
        }
    }
}

impl Reporter {
    /// Returns a line for the log the first time that the foreground is found
    /// stuck with something.
    fn stuck_foreground(
        &mut self,
        collected_from: Instant,
        task_stats: &[gpui::ThreadTaskStatistics],
        action_stats: &gpui::ActionStatistics,
    ) -> Option<String> {
        let task = task_stats
            .iter()
            .find(|worker| worker.thread_id == self.foreground_thread)
            .into_iter()
            .flat_map(|foreground| foreground.stats.longest_poll_times)
            .filter(|task| task.end.0 >= collected_from)
            .map(|task| {
                (
                    task.start,
                    task.poll_duration(),
                    format!("task {}", task.location),
                )
            });
        let action = action_stats
            .longest_runtimes(true)
            .filter(|action| action.end >= collected_from)
            .map(|action| {
                (
                    action.start,
                    action.runtime(),
                    format!("action {}", action.name),
                )
            });
        let stuck_after = STUCK_FOREGROUND_AFTER.max(self.report_longer_then);
        let Some((since, duration, work)) = task
            .chain(action)
            .filter(|(_, duration, _)| *duration >= stuck_after)
            .max_by_key(|(_, duration, _)| *duration)
        else {
            self.stuck_since = None;
            return None;
        };
        if self.stuck_since.replace(since) == Some(since) {
            return None;
        }

        Some(format!(
            "The UI thread has been busy for {duration:?} and still is: {work}"
        ))
    }

    fn report_hanging_background(
        &mut self,
        task_stats: &[gpui::ThreadTaskStatistics],
    ) -> ReportMade {
        let foreground = self.foreground_thread;
        let background = task_stats.iter().filter(move |t| t.thread_id != foreground);

        let mut report_made = false;
        for worker in background {
            let hangs: Vec<_> = worker
                .stats
                .longest_poll_times
                .into_iter()
                .filter(|stat| stat.poll_duration() > self.report_longer_then)
                .filter(|task| !self.hold_report(PerfIssue::Background(task.location)))
                .collect();

            if hangs.is_empty() {
                continue;
            }

            self.update_reported(
                hangs
                    .iter()
                    .map(|task| PerfIssue::Background(task.location)),
            );

            info!(
                "Background hang detected on {}:\n{}",
                worker.thread_name.as_deref().unwrap_or_else(|| "Unknown"),
                DisplayTasks(&hangs)
            );
            report_made = true;
        }
        report_made
    }
}

struct DisplayTasks<'a>(&'a [gpui::TaskTiming]);

impl<'a> Display for DisplayTasks<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tasks(s) that ran too long\n")?;
        for task in self
            .0
            .iter()
            .sorted_by_key(|task| task.poll_duration())
            .rev()
        {
            f.write_fmt(format_args!(
                "{:<20} - {}",
                format!("{:?}", task.poll_duration()), // impl debug does not support alignment
                task.location
            ))?;
            writeln!(f)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use gpui::profiler::{TaskStatistics, TaskTiming, YieldTime};
    use gpui::{ActionStatistics, ThreadTaskStatistics};

    use super::*;

    #[test]
    fn test_logs_once_that_the_foreground_is_stuck() {
        let foreground = thread::current().id();
        let other_thread = thread::spawn(|| thread::current().id())
            .join()
            .expect("get the id of another thread");
        let mut reporter = reporter(foreground);
        let place = Location::caller();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let no_actions = ActionStatistics::default();
        // Looks at a task that ran on `thread` during the given seconds.
        let mut look = |thread, task_start, task_end, collected_from| {
            let mut stats = TaskStatistics::default();
            stats.longest_poll_times[2] = TaskTiming {
                location: place,
                start: at(task_start),
                end: YieldTime(at(task_end)),
                ..TaskTiming::placeholder()
            };
            let task_stats = [ThreadTaskStatistics {
                thread_name: None,
                thread_id: thread,
                stats,
            }];
            reporter.stuck_foreground(at(collected_from), &task_stats, &no_actions)
        };

        assert_eq!(look(foreground, 10, 14, 14), None, "not stuck yet");
        assert_eq!(
            look(foreground, 10, 15, 15),
            Some(format!(
                "The UI thread has been busy for 5s and still is: task {place}"
            ))
        );
        assert_eq!(look(foreground, 10, 16, 16), None, "already logged");
        assert_eq!(look(foreground, 10, 17, 18), None, "it has ended");
        assert_eq!(
            look(foreground, 20, 27, 27),
            Some(format!(
                "The UI thread has been busy for 7s and still is: task {place}"
            )),
            "stuck again"
        );
        assert_eq!(look(other_thread, 30, 40, 40), None, "not the UI thread");
    }

    #[test]
    fn test_logs_an_action_that_keeps_the_foreground_stuck() {
        let mut reporter = reporter(thread::current().id());
        let collected_from = Instant::now();
        let start = collected_from
            .checked_sub(STUCK_FOREGROUND_AFTER)
            .expect("the computer has been on for longer");
        let mut actions = ActionStatistics::default();
        actions.update_running_action("editor::Stuck", start);

        let line = reporter
            .stuck_foreground(collected_from, &[], &actions)
            .expect("the action is still running");
        assert!(
            line.ends_with("s and still is: action editor::Stuck"),
            "{line}"
        );
        assert_eq!(
            reporter.stuck_foreground(collected_from, &[], &actions),
            None,
            "already logged"
        );
    }

    fn reporter(foreground: ThreadId) -> Reporter {
        Reporter::new(
            Duration::from_secs(1),
            Duration::from_millis(100),
            foreground,
        )
    }
}
