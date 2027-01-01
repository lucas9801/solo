use std::thread;
use std::time::{Duration, Instant};

use gpui::profiler::hang::{HangMonitorConfig, HangMonitorPollReason};
use gpui::{AppContext, TasksIncluded, profiler};
use ui::App;
use util::ResultExt as _;

mod frame_log;
mod logging;
mod task_traces;

gpui::actions!(
    dev,
    [
        /// Causes a performance hang to test performance monitoring
        HangAction,
        /// Causes a performance hang to test performance monitoring
        HangBackground,
        /// Causes a performance hang to test performance monitoring
        HangForeground,
    ]
);

/// How long the app must be unresponsive before a hang is logged.
///
/// SOLO: Zed's `hang_telemetry` crate defined this and also sent hang reports
/// to zed.dev; Solo only logs them.
fn hang_threshold() -> Duration {
    if cfg!(debug_assertions) {
        if cfg!(windows) {
            // Windows debug builds are especially slow.
            Duration::from_secs(30)
        } else {
            Duration::from_secs(5)
        }
    } else {
        // Will be lowered over time or turned into a setting.
        Duration::from_millis(100)
    }
}

/// How long a frame, or the work that held it up, must take before it is logged.
fn slow_frame_threshold() -> Duration {
    if cfg!(debug_assertions) {
        // Nearly every frame of a debug build is slow.
        hang_threshold()
    } else {
        Duration::from_millis(50)
    }
}

pub(crate) fn start(cx: &mut App) {
    let hang_time = hang_threshold();

    if cfg!(debug_assertions) {
        log::warn!("debug build, only reporting hangs longer then {hang_time:?}");
    }

    start_hang_detection(slow_frame_threshold(), hang_time, cx);

    cx.on_action(move |_: &HangAction, _| {
        log::warn!(
            "Hanging the foreground for {hang_time:?} by blocking in an action. \
            Zed will be unresponsive for that time. This should trigger a report in the log",
        );
        thread::sleep(hang_time + Duration::from_micros(1));
        log::warn!("Hang ended");
    });
    cx.on_action(move |_: &HangBackground, cx| {
        cx.background_spawn(async move {
            log::warn!(
                "Hanging one background executor for {hang_time:?}. \
                This should trigger a report in the log",
            );
            thread::sleep(hang_time + Duration::from_micros(1));
            log::warn!("Hang ended");
        })
        .detach();
    });
    cx.on_action(move |_: &HangForeground, cx| {
        cx.spawn(async move |_| {
            log::warn!(
                "Hanging the foreground executor for {hang_time:?} seconds to test \
                performance monitoring! Zed will be unresponsive for that time. \
                This should trigger a report in the log"
            );
            thread::sleep(hang_time + Duration::from_micros(1));
            log::warn!("Hang ended");
        })
        .detach();
    });
}

fn start_hang_detection(slow_frame_threshold: Duration, hang_time: Duration, cx: &mut App) {
    let foreground_thread = thread::current().id();
    let monitor_interval = Duration::from_secs(1);

    let mut frame_log = frame_log::FrameLog::new(slow_frame_threshold, hang_time, Instant::now());
    let mut reporter = logging::Reporter::new(monitor_interval, hang_time, foreground_thread);
    // The monitor has its own OS thread, so it keeps logging while the
    // foreground or background executors are hung.
    cx.start_hang_monitor(
        HangMonitorConfig {
            threshold: slow_frame_threshold,
            frame_budget: slow_frame_threshold,
            interval: monitor_interval,
        },
        move |poll| {
            let output = frame_log.record(&poll, Instant::now(), chrono::Local::now());
            for line in &output.lines {
                log::info!("{line}");
            }
            // The app waits for this one before it exits.
            if poll.reason == HangMonitorPollReason::Flush {
                return;
            }

            let collected_from = Instant::now();
            let task_stats = profiler::take_all_stats(TasksIncluded::CompletedAndRunning);
            let action_stats = profiler::take_action_stats();
            let has_hangs = reporter.check_and_report(collected_from, &task_stats, &action_stats);
            if (output.save_trace || has_hangs)
                && let Some(path) = task_traces::save_any(foreground_thread)
            {
                log::info!("Task trace has been saved to: {}", path.display());
            }
        },
    )
    .log_err();
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use gpui::TestAppContext;
    use gpui::profiler::hang::HangMonitorConfig;

    use super::*;

    /// Goes through the real monitor: work that holds up the foreground ends up
    /// in the log, shorter work doesn't.
    #[gpui::test]
    fn test_logs_work_that_holds_up_the_foreground(cx: &mut TestAppContext) {
        // The monitor runs on its own OS thread.
        cx.executor().allow_parking();
        let threshold = Duration::from_millis(50);
        let mut log = frame_log::FrameLog::new(threshold, threshold, Instant::now());
        let (sender, receiver) = mpsc::channel();
        cx.update(|cx| {
            cx.start_hang_monitor(
                HangMonitorConfig {
                    threshold,
                    frame_budget: threshold,
                    // Only shutting down makes it look.
                    interval: Duration::from_secs(3600),
                },
                move |poll| {
                    let output = log.record(&poll, Instant::now(), chrono::Local::now());
                    sender.send(output.lines).ok();
                },
            )
            .expect("start the hang monitor");
        });

        run_foreground_task(Duration::ZERO);
        let slow_task = run_foreground_task(threshold * 2);
        cx.update(|cx| cx.shutdown());

        // Shutting down waits only a moment for the monitor's thread.
        let lines = receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("the monitor looks on shutdown");
        assert_eq!(lines.len(), 2, "one slow task and the summary: {lines:?}");
        assert!(lines[0].starts_with("Slow frame: "), "{lines:?}");
        assert!(lines[0].contains(&format!("task {slow_task}")), "{lines:?}");
        assert!(
            lines[1].starts_with("Slow frames in the last "),
            "{lines:?}"
        );
        assert!(lines[1].contains(": 1 of at least 50 ms, "), "{lines:?}");
    }

    /// The test scheduler doesn't tell the profiler about the tasks it runs, so
    /// call what the platforms' dispatchers call.
    #[track_caller]
    fn run_foreground_task(duration: Duration) -> &'static std::panic::Location<'static> {
        let location = std::panic::Location::caller();
        profiler::update_running_task(profiler::TaskTiming::placeholder().spawned, location);
        thread::sleep(duration);
        profiler::save_task_timing();
        location
    }
}
