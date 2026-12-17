//! Parallel execution engine: run one task per repository with a concurrency
//! limit and a per-task timeout.
//!
//! A timed out task is dropped: child processes spawned with `kill_on_drop`
//! (see `git.rs`) are killed. Tasks needing cleanup on cancellation must not
//! leave visible partial state (e.g. clone into a hidden temporary folder).

use std::{future::Future, time::Duration};

use futures_util::{StreamExt, stream};

/// Engine settings.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Maximum number of tasks running at once (at least 1).
    pub jobs: usize,
    /// Per-task time limit, `None` for no limit.
    pub timeout: Option<Duration>,
}

/// Result of one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome<T> {
    Done(T),
    /// The task was cancelled after the timeout.
    TimedOut(Duration),
}

/// Progress after a task finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Number of finished tasks, including this one.
    pub done: usize,
    pub total: usize,
}

/// Run `task` on every item, at most `options.jobs` at once. `on_done` is
/// called as each task finishes (completion order). Returns the outcomes in
/// the order of `items`.
///
/// The future returned by `task` cannot borrow the item: clone what it needs.
pub async fn run<I, T, F, Fut>(
    items: Vec<I>,
    options: Options,
    task: F,
    mut on_done: impl FnMut(Progress, &I, &TaskOutcome<T>),
) -> Vec<(I, TaskOutcome<T>)>
where
    F: Fn(&I) -> Fut,
    Fut: Future<Output = T>,
{
    let total = items.len();
    let task = &task;
    let mut finished: Vec<(usize, I, TaskOutcome<T>)> = Vec::with_capacity(total);

    let mut running = stream::iter(items.into_iter().enumerate())
        .map(|(index, item)| async move {
            let outcome = match options.timeout {
                Some(limit) => match tokio::time::timeout(limit, task(&item)).await {
                    Ok(value) => TaskOutcome::Done(value),
                    Err(_) => TaskOutcome::TimedOut(limit),
                },
                None => TaskOutcome::Done(task(&item).await),
            };
            (index, item, outcome)
        })
        .buffer_unordered(options.jobs.max(1));

    while let Some((index, item, outcome)) = running.next().await {
        let progress = Progress {
            done: finished.len() + 1,
            total,
        };
        on_done(progress, &item, &outcome);
        finished.push((index, item, outcome));
    }

    finished.sort_by_key(|(index, _, _)| *index);
    finished
        .into_iter()
        .map(|(_, item, outcome)| (item, outcome))
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn options(jobs: usize, timeout: Option<Duration>) -> Options {
        Options { jobs, timeout }
    }

    #[tokio::test]
    async fn respects_concurrency_limit_and_keeps_order() {
        let running = AtomicUsize::new(0);
        let max_seen = AtomicUsize::new(0);
        let items: Vec<u64> = (0..12).collect();

        let mut progress = Vec::new();
        let results = run(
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
            |p, _, _| progress.push(p.done),
        )
        .await;

        assert_eq!(max_seen.load(Ordering::SeqCst), 3);
        assert_eq!(progress, (1..=12).collect::<Vec<_>>());
        let values: Vec<_> = results.iter().map(|(i, o)| (*i, o.clone())).collect();
        let expected: Vec<_> = (0..12).map(|n| (n, TaskOutcome::Done(n * 10))).collect();
        assert_eq!(values, expected);
    }

    #[tokio::test]
    async fn runs_in_parallel() {
        let start = Instant::now();
        run(
            vec![(); 8],
            options(8, None),
            |_| tokio::time::sleep(Duration::from_millis(200)),
            |_, _, _| {},
        )
        .await;
        // Sequential: 1.6 s.
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "{:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn timed_out_tasks_are_cancelled_others_continue() {
        let limit = Duration::from_millis(100);
        let results = run(
            vec![10u64, 1000, 20],
            options(3, Some(limit)),
            |&ms| async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                ms
            },
            |_, _, _| {},
        )
        .await;
        let outcomes: Vec<_> = results.into_iter().map(|(_, o)| o).collect();
        assert_eq!(
            outcomes,
            [
                TaskOutcome::Done(10),
                TaskOutcome::TimedOut(limit),
                TaskOutcome::Done(20)
            ]
        );
    }

    #[tokio::test]
    async fn zero_jobs_means_one() {
        let results = run(
            vec![1, 2],
            options(0, None),
            |&n| async move { n },
            |_, _, _| {},
        )
        .await;
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(Duration::from_secs(600)), "10m");
        assert_eq!(format_duration(Duration::from_secs(5400)), "1h30m");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(format_duration(Duration::from_millis(5)), "5ms");
    }
}
