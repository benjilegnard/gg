//! Parallel execution engine: run one task per repository with a concurrency
//! limit and a per-task timeout. A failure never aborts the run, unless
//! `fail_fast` is set.
//!
//! Stopping (`fail_fast` after a failure, or a first Ctrl-C) means no new task
//! is started: running tasks finish, the others are counted as "not run". A
//! second Ctrl-C exits immediately (code 130).
//!
//! A timed out task is dropped: child processes spawned with `kill_on_drop`
//! (see `git.rs`) are killed. Tasks must not leave visible partial state when
//! cancelled (e.g. clone into a hidden temporary folder).

use std::{
    future::Future,
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream};

/// Engine settings.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Maximum number of tasks running at once (at least 1).
    pub jobs: usize,
    /// Per-task time limit, `None` for no limit.
    pub timeout: Option<Duration>,
    /// Stop starting tasks after the first failure.
    pub fail_fast: bool,
}

/// Result of a task that ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finished<T> {
    Done(T),
    /// The task was cancelled after the timeout (counts as a failure).
    TimedOut(Duration),
}

/// Why a run stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    FailFast,
    Interrupted,
}

/// Progress after a task finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Number of finished tasks, including this one.
    pub done: usize,
    pub total: usize,
}

/// Outcome of a run.
#[derive(Debug)]
pub struct Report<R> {
    /// Tasks that ran, in the order of the input items.
    pub results: Vec<R>,
    /// Tasks not started because the run stopped.
    pub not_run: usize,
    /// Tasks that failed after a Ctrl-C (killed by the interrupt, most likely):
    /// not counted as failures.
    pub interrupted: usize,
    pub stopped: Option<Stop>,
    pub elapsed: Duration,
}

impl<R> Report<R> {
    /// Convert the results, keeping the run information.
    pub fn map<S>(self, f: impl Fn(R) -> S) -> Report<S> {
        Report {
            results: self.results.into_iter().map(f).collect(),
            not_run: self.not_run,
            interrupted: self.interrupted,
            stopped: self.stopped,
            elapsed: self.elapsed,
        }
    }
}

enum Outcome<T> {
    Finished(Finished<T>),
    NotRun,
}

/// Run `task` on every item, at most `options.jobs` at once. `is_failure`
/// tells which results are failures (for `fail_fast`; timeouts always are).
/// `on_done` is called as each task finishes (completion order), except for
/// tasks interrupted by Ctrl-C.
///
/// The future returned by `task` cannot borrow the item: clone what it needs.
pub async fn run<I, T, F, Fut>(
    items: Vec<I>,
    options: Options,
    task: F,
    is_failure: impl Fn(&T) -> bool,
    mut on_done: impl FnMut(Progress, &I, &Finished<T>),
) -> Report<(I, Finished<T>)>
where
    F: Fn(&I) -> Fut,
    Fut: Future<Output = T>,
{
    let start = Instant::now();
    let total = items.len();
    let task = &task;
    let stopping = &AtomicBool::new(false);

    let mut running = stream::iter(items.into_iter().enumerate())
        .map(|(index, item)| async move {
            if stopping.load(Ordering::SeqCst) {
                return (index, item, Outcome::NotRun);
            }
            let finished = match options.timeout {
                Some(limit) => match tokio::time::timeout(limit, task(&item)).await {
                    Ok(value) => Finished::Done(value),
                    Err(_) => Finished::TimedOut(limit),
                },
                None => Finished::Done(task(&item).await),
            };
            (index, item, Outcome::Finished(finished))
        })
        .buffer_unordered(options.jobs.max(1));

    let mut results = Vec::with_capacity(total);
    let mut not_run = 0;
    let mut interrupted = 0;
    let mut stopped = None;
    let mut ctrl_c = pin!(tokio::signal::ctrl_c());
    let mut ctrl_c_seen = false;

    loop {
        let next = tokio::select! {
            next = running.next() => next,
            _ = &mut ctrl_c, if !ctrl_c_seen => {
                ctrl_c_seen = true;
                stopping.store(true, Ordering::SeqCst);
                stopped.get_or_insert(Stop::Interrupted);
                eprintln!("\nInterrupted: finishing running tasks (Ctrl-C again to quit now)");
                tokio::spawn(async {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        std::process::exit(130);
                    }
                });
                continue;
            }
        };
        let Some((index, item, outcome)) = next else {
            break;
        };
        let finished = match outcome {
            Outcome::NotRun => {
                not_run += 1;
                continue;
            }
            Outcome::Finished(finished) => finished,
        };
        let failed = match &finished {
            Finished::Done(value) => is_failure(value),
            Finished::TimedOut(_) => true,
        };
        if failed && stopped == Some(Stop::Interrupted) {
            interrupted += 1;
            continue;
        }
        if failed && options.fail_fast && stopped.is_none() {
            stopped = Some(Stop::FailFast);
            stopping.store(true, Ordering::SeqCst);
        }
        let progress = Progress {
            done: results.len() + 1,
            total,
        };
        on_done(progress, &item, &finished);
        results.push((index, item, finished));
    }

    results.sort_by_key(|(index, _, _)| *index);
    Report {
        results: results
            .into_iter()
            .map(|(_, item, finished)| (item, finished))
            .collect(),
        not_run,
        interrupted,
        stopped,
        elapsed: start.elapsed(),
    }
}

/// `90s`, `10m`, `1h30m`...
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let mut out = String::new();
    for (value, unit) in [(h, "h"), (m, "m"), (s, "s")] {
        if value > 0 {
            out.push_str(&format!("{value}{unit}"));
        }
    }
    if out.is_empty() {
        out = format!("{}ms", duration.as_millis());
    }
    out
}

/// Run time for summaries: `0.4s`, `12.3s`, then `2m05s`, `1h02m`.
pub fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    match secs {
        0..60 => format!("{:.1}s", duration.as_secs_f64()),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn options(jobs: usize, timeout: Option<Duration>) -> Options {
        Options {
            jobs,
            timeout,
            fail_fast: false,
        }
    }

    fn never_fails<T>(_: &T) -> bool {
        false
    }

    #[tokio::test]
    async fn respects_concurrency_limit_and_keeps_order() {
        let running = AtomicUsize::new(0);
        let max_seen = AtomicUsize::new(0);
        let items: Vec<u64> = (0..12).collect();

        let mut progress = Vec::new();
        let report = run(
            items,
            options(3, None),
            |&n| {
                let running = &running;
                let max_seen = &max_seen;
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(now, Ordering::SeqCst);
                    // Later items finish first, to check the result order.
                    tokio::time::sleep(Duration::from_millis(60 - 4 * n)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    n * 10
                }
            },
            never_fails,
            |p, _, _| progress.push(p.done),
        )
        .await;

        assert_eq!(max_seen.load(Ordering::SeqCst), 3);
        assert_eq!(progress, (1..=12).collect::<Vec<_>>());
        let expected: Vec<_> = (0..12).map(|n| (n, Finished::Done(n * 10))).collect();
        assert_eq!(report.results, expected);
        assert_eq!(report.stopped, None);
        assert_eq!(report.not_run, 0);
    }

    #[tokio::test]
    async fn runs_in_parallel() {
        let report = run(
            vec![(); 8],
            options(8, None),
            |_| tokio::time::sleep(Duration::from_millis(200)),
            never_fails,
            |_, _, _| {},
        )
        .await;
        // Sequential: 1.6 s.
        assert!(
            report.elapsed < Duration::from_millis(800),
            "{:?}",
            report.elapsed
        );
    }

    #[tokio::test]
    async fn failures_do_not_stop_the_run_by_default() {
        let report = run(
            (0..10).collect(),
            options(2, None),
            |&n| async move { n % 3 == 0 },
            |&failed| failed,
            |_, _, _| {},
        )
        .await;
        assert_eq!(report.results.len(), 10);
        assert_eq!(report.stopped, None);
    }

    #[tokio::test]
    async fn fail_fast_stops_starting_tasks() {
        let started = AtomicUsize::new(0);
        let report = run(
            (0..20).collect::<Vec<u32>>(),
            Options {
                jobs: 2,
                timeout: None,
                fail_fast: true,
            },
            |&n| {
                let started = &started;
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    n == 3
                }
            },
            |&failed| failed,
            |_, _, _| {},
        )
        .await;
        assert_eq!(report.stopped, Some(Stop::FailFast));
        let started = started.load(Ordering::SeqCst);
        // Items 0..=3 at least, plus at most one already running.
        assert!((4..=5).contains(&started), "{started}");
        assert_eq!(report.results.len(), started);
        assert_eq!(report.not_run, 20 - started);
    }

    #[tokio::test]
    async fn timed_out_tasks_are_cancelled_others_continue() {
        let limit = Duration::from_millis(100);
        let report = run(
            vec![10u64, 1000, 20],
            options(3, Some(limit)),
            |&ms| async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                ms
            },
            never_fails,
            |_, _, _| {},
        )
        .await;
        let outcomes: Vec<_> = report.results.into_iter().map(|(_, o)| o).collect();
        assert_eq!(
            outcomes,
            [
                Finished::Done(10),
                Finished::TimedOut(limit),
                Finished::Done(20)
            ]
        );
    }

    #[tokio::test]
    async fn timeout_counts_as_failure_for_fail_fast() {
        let report = run(
            vec![1000u64, 10, 10, 10],
            Options {
                jobs: 1,
                timeout: Some(Duration::from_millis(50)),
                fail_fast: true,
            },
            |&ms| tokio::time::sleep(Duration::from_millis(ms)),
            never_fails,
            |_, _, _| {},
        )
        .await;
        assert_eq!(report.stopped, Some(Stop::FailFast));
        assert_eq!(report.not_run, 3);
    }

    #[tokio::test]
    async fn zero_jobs_means_one() {
        let report = run(
            vec![1, 2],
            options(0, None),
            |&n| async move { n },
            never_fails,
            |_, _, _| {},
        )
        .await;
        assert_eq!(report.results.len(), 2);
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::from_secs(600)), "10m");
        assert_eq!(format_duration(Duration::from_secs(5400)), "1h30m");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(format_duration(Duration::from_millis(5)), "5ms");
    }

    #[test]
    fn formats_elapsed() {
        assert_eq!(format_elapsed(Duration::from_millis(420)), "0.4s");
        assert_eq!(format_elapsed(Duration::from_secs(125)), "2m05s");
        assert_eq!(format_elapsed(Duration::from_secs(3720)), "1h02m");
    }
}
