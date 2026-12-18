//! `gg run --command "<shell command>"`: run a shell command in every
//! selected repository on disk, in parallel.
//!
//! - `sh -c <command>` (`cmd /C` on Windows), in the repository folder, stdin
//!   closed, with `GG_*` variables describing the repository.
//! - stdout and stderr are captured together (in arrival order) and printed as
//!   one block per repository when it finishes, so outputs never mix.
//! - On Unix each command runs in its own process group: a timeout kills the
//!   whole process tree, and Ctrl-C is forwarded to the running commands (the
//!   terminal only signals gg's own group).

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{io::AsyncReadExt, process::Command};

use crate::{
    cli::OutputFormat,
    config::LoadedConfig,
    engine::{self, Finished, Progress, Report},
    gitlab::Project,
    runlog::{self, RepoLog, RunLogs},
    workspace::{Entry, EntryState, Workspace},
};

/// Captured output kept per repository (the rest is dropped).
const MAX_OUTPUT: usize = 1024 * 1024;
/// After the shell exits, how long to keep reading output still written by
/// background processes.
const LEFTOVER_OUTPUT_WAIT: Duration = Duration::from_millis(200);

/// `gg run` flags.
#[derive(Debug, Clone)]
pub struct RunCommandArgs {
    pub command: String,
    /// Only print the output of failed repositories.
    pub quiet: bool,
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// Non-zero exit code.
    Exit(i32),
    /// Killed by a signal (Unix).
    Signal(i32),
    /// Could not start, or reading its output failed.
    Error(String),
    TimedOut(Duration),
}

impl Outcome {
    pub fn is_failure(&self) -> bool {
        *self != Outcome::Ok
    }

    /// Short reason for summaries: `exit 1`, `killed by signal 9`...
    pub fn reason(&self) -> String {
        match self {
            Outcome::Ok => "ok".into(),
            Outcome::Exit(code) => format!("exit {code}"),
            Outcome::Signal(signal) => format!("killed by signal {signal}"),
            Outcome::Error(message) => message.clone(),
            Outcome::TimedOut(limit) => {
                format!("timed out after {}", engine::format_duration(*limit))
            }
        }
    }
}

/// Result of the command in one repository.
#[derive(Debug, Clone)]
pub struct RepoResult {
    pub relative_path: String,
    pub dir: PathBuf,
    pub outcome: Outcome,
    /// stdout and stderr, in arrival order.
    pub output: Vec<u8>,
    pub truncated: bool,
    pub elapsed: Duration,
    /// Full output, see `runlog.rs`.
    pub log: Option<PathBuf>,
}

pub async fn run(
    loaded: &LoadedConfig,
    args: super::RunArgs<'_>,
    run_args: RunCommandArgs,
) -> anyhow::Result<ExitCode> {
    let (ws, _) = super::open_workspace(loaded, args.refresh, args.filter).await?;
    let options = args.engine_options(loaded);
    let not_cloned = ws
        .entries
        .iter()
        .filter(|e| matches!(e.state, EntryState::NotCloned(_)))
        .count();
    let text = args.output == OutputFormat::Text;
    let width = ws.entries.len().to_string().len();

    let logs = open_logs(loaded.config.run.keep_logs);
    let forwarder = tokio::spawn(forward_interrupts());
    let report = run_all(
        &ws.entries,
        &run_args.command,
        logs.as_ref(),
        options,
        |progress, result| {
            if text && !(run_args.quiet && !result.outcome.is_failure()) {
                print_block(progress, width, result);
            }
        },
    )
    .await;
    forwarder.abort();

    if !text {
        let mut json = json_output(&ws, &report, not_cloned);
        json.log_dir = logs.as_ref().map(|logs| logs.dir().to_path_buf());
        let code = super::exit_code(report.stopped, json.summary.failed > 0);
        super::print_json(&json)?;
        return Ok(code);
    }
    if report.results.is_empty() && report.stopped.is_none() {
        println!(
            "Nothing to run: no repository on disk ({not_cloned} not cloned, see `gg checkout`)."
        );
        super::print_cache_note(&ws);
        return Ok(ExitCode::SUCCESS);
    }
    let reasons: Vec<(String, String)> = report
        .results
        .iter()
        .filter(|r| r.outcome.is_failure())
        .map(|r| (r.relative_path.clone(), r.outcome.reason()))
        .collect();
    let failures: Vec<(&str, &str)> = reasons
        .iter()
        .map(|(path, reason)| (path.as_str(), reason.as_str()))
        .collect();
    let ok = report.results.len() - failures.len();
    let mut counts = format!("{ok} ok, {} failed", failures.len());
    if not_cloned > 0 {
        counts.push_str(&format!(" ({not_cloned} not cloned)"));
    }
    let code = super::print_summary(&report, &counts, &failures);
    if let Some(logs) = &logs {
        println!("Logs: {}", logs.dir().display());
    }
    super::print_cache_note(&ws);
    Ok(code)
}

/// `── [2/40] backend/api: exit 1 (1.2s)` then the output.
fn print_block(progress: Progress, width: usize, result: &RepoResult) {
    use std::io::Write;
    let marker = if result.outcome.is_failure() {
        "✗"
    } else {
        "✓"
    };
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "── [{:>width$}/{}] {marker} {}: {} ({})",
        progress.done,
        progress.total,
        result.relative_path,
        result.outcome.reason(),
        engine::format_elapsed(result.elapsed),
    );
    let _ = out.write_all(&result.output);
    if !result.output.is_empty() && !result.output.ends_with(b"\n") {
        let _ = writeln!(out);
    }
    if result.truncated {
        let _ = writeln!(out, "[output truncated after {} KiB]", MAX_OUTPUT / 1024);
    }
}

/// Log folder of this run, `None` when disabled (`keep_logs = 0`) or not
/// available (a warning is logged).
fn open_logs(keep: usize) -> Option<RunLogs> {
    if keep == 0 {
        return None;
    }
    let Some(root) = runlog::default_root() else {
        tracing::warn!("no log folder (XDG_STATE_HOME and HOME are not set): running without logs");
        return None;
    };
    match RunLogs::create(&root, keep, &jiff::ZonedDateTime::now()) {
        Ok(logs) => Some(logs),
        Err(err) => {
            tracing::warn!("cannot create the log folder in {}: {err}", root.display());
            None
        }
    }
}

/// A command to run.
struct Job {
    relative_path: String,
    dir: PathBuf,
    env: Vec<(&'static str, String)>,
    log: Option<PathBuf>,
}

/// Run `command` in every entry on disk (cloned and local-only). Results are
/// in the order of `entries`.
pub async fn run_all(
    entries: &[Entry],
    command: &str,
    logs: Option<&RunLogs>,
    options: engine::Options,
    mut on_result: impl FnMut(Progress, &RepoResult),
) -> Report<RepoResult> {
    let jobs: Vec<Job> = entries
        .iter()
        .filter_map(|entry| {
            let project = match &entry.state {
                EntryState::Cloned(project) => Some(&**project),
                EntryState::LocalOnly => None,
                EntryState::NotCloned(_) => return None,
            };
            Some(Job {
                relative_path: entry.relative_path.clone(),
                dir: entry.path.clone(),
                env: repo_env(entry, project),
                log: logs.map(|logs| logs.path(&entry.relative_path)),
            })
        })
        .collect();

    engine::run(
        jobs,
        options,
        |job| {
            let (dir, env, command) = (job.dir.clone(), job.env.clone(), command.to_string());
            let (log, relative_path) = (job.log.clone(), job.relative_path.clone());
            async move { run_one(&dir, &command, &env, log.as_deref(), &relative_path).await }
        },
        |(outcome, ..)| outcome.is_failure(),
        |progress, job, finished| on_result(progress, &repo_result(job, finished)),
    )
    .await
    .map(|(job, finished)| {
        let result = repo_result(&job, &finished);
        // A timed out task was dropped before writing the end of its log.
        if let (Finished::TimedOut(_), Some(log)) = (&finished, &job.log)
            && let Err(err) = runlog::append_line(log, &result.outcome.reason())
        {
            tracing::warn!("cannot write {}: {err}", log.display());
        }
        result
    })
}

/// Variables describing the repository, for the command.
fn repo_env(entry: &Entry, project: Option<&Project>) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("GG_REPO_PATH", entry.relative_path.clone()),
        ("GG_REPO_DIR", entry.path.display().to_string()),
    ];
    if let Some(project) = project {
        env.extend([
            ("GG_PROJECT_ID", project.id.to_string()),
            ("GG_PROJECT_NAME", project.name.clone()),
            ("GG_PROJECT_PATH", project.path_with_namespace.clone()),
            ("GG_WEB_URL", project.web_url.clone()),
        ]);
        if let Some(branch) = &project.default_branch {
            env.push(("GG_DEFAULT_BRANCH", branch.clone()));
        }
    }
    env
}

type TaskResult = (Outcome, Vec<u8>, bool, Duration);

fn repo_result(job: &Job, finished: &Finished<TaskResult>) -> RepoResult {
    let (outcome, output, truncated, elapsed) = match finished {
        Finished::Done((outcome, output, truncated, elapsed)) => {
            (outcome.clone(), output.clone(), *truncated, *elapsed)
        }
        Finished::TimedOut(limit) => (Outcome::TimedOut(*limit), Vec::new(), false, *limit),
    };
    RepoResult {
        relative_path: job.relative_path.clone(),
        dir: job.dir.clone(),
        outcome,
        output,
        truncated,
        elapsed,
        log: job.log.clone(),
    }
}

fn shell(command: &str) -> Command {
    #[cfg(unix)]
    {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(command);
        shell
    }
    #[cfg(not(unix))]
    {
        let mut shell = Command::new("cmd");
        shell.arg("/C").arg(command);
        shell
    }
}

/// Run `command` in `dir`. Dropping the future (timeout) kills the command
/// and, on Unix, its whole process group.
async fn run_one(
    dir: &Path,
    command: &str,
    env: &[(&str, String)],
    log_path: Option<&Path>,
    relative_path: &str,
) -> TaskResult {
    let start = Instant::now();
    let mut log = log_path.and_then(|path| {
        let started = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M:%S %:z")
            .to_string();
        let folder = dir.display().to_string();
        let header = [
            ("command", command),
            ("repository", relative_path),
            ("folder", folder.as_str()),
            ("started", started.as_str()),
        ];
        RepoLog::create(path, &header)
            .inspect_err(|err| tracing::warn!("cannot create {}: {err}", path.display()))
            .ok()
    });
    let finish_log = |log: Option<RepoLog>, outcome: &Outcome| {
        if let (Some(log), Some(path)) = (log, log_path) {
            let line = format!(
                "{} after {}",
                outcome.reason(),
                engine::format_elapsed(start.elapsed())
            );
            if let Err(err) = log.finish(&line) {
                tracing::warn!("cannot write {}: {err}", path.display());
            }
        }
    };
    let failed = |log: Option<RepoLog>, message: String| {
        let outcome = Outcome::Error(message);
        finish_log(log, &outcome);
        (outcome, Vec::new(), false, start.elapsed())
    };
    let mut shell = shell(command);
    shell
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    shell.process_group(0);
    let mut output = match Output::attach(&mut shell) {
        Ok(output) => output,
        Err(err) => return failed(log, format!("cannot capture the output: {err}")),
    };
    let child = shell.spawn();
    // The command keeps copies of the pipe's write end: drop them, or the
    // output would never end.
    drop(shell);
    let mut child = match child {
        Ok(child) => child,
        Err(err) => return failed(log, format!("cannot start the command: {err}")),
    };
    let _group = child.id().map(ProcessGroup::new);

    output.take_pipes(&mut child);

    let mut captured = Vec::new();
    let mut truncated = false;
    let sink = |chunk: &[u8]| {
        if let Some(log) = log.as_mut() {
            log.write(chunk);
        }
        let room = MAX_OUTPUT.saturating_sub(captured.len());
        if chunk.len() > room {
            truncated = true;
        }
        captured.extend_from_slice(&chunk[..chunk.len().min(room)]);
    };
    let (read, status) = {
        let reading = output.read_all(sink);
        tokio::pin!(reading);
        tokio::select! {
            read = &mut reading => (read, child.wait().await),
            status = child.wait() => {
                // The shell ended, but a background process (`cmd &`, a daemon)
                // may keep the output open: read what is left for a short time
                // only. The process group guard kills what is left.
                let read = tokio::time::timeout(LEFTOVER_OUTPUT_WAIT, &mut reading)
                    .await
                    .unwrap_or(Ok(()));
                (read, status)
            }
        }
    };
    let outcome = match (read, status) {
        (Err(err), _) | (_, Err(err)) => Outcome::Error(format!("command failed: {err}")),
        (Ok(()), Ok(status)) => exit_outcome(status),
    };
    finish_log(log, &outcome);
    (outcome, captured, truncated, start.elapsed())
}

/// Captured stdout + stderr. On Unix both go to one pipe, so the order is
/// exactly the order of the writes (as in a terminal). Elsewhere two pipes
/// are read concurrently (order between them is approximate).
enum Output {
    #[cfg(unix)]
    Pipe(tokio::net::unix::pipe::Receiver),
    #[cfg_attr(unix, allow(dead_code))]
    Separate {
        stdout: Option<tokio::process::ChildStdout>,
        stderr: Option<tokio::process::ChildStderr>,
    },
}

impl Output {
    fn attach(shell: &mut Command) -> std::io::Result<Output> {
        #[cfg(unix)]
        {
            let (reader, writer) = std::io::pipe()?;
            shell.stdout(writer.try_clone()?).stderr(writer);
            let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())?;
            Ok(Output::Pipe(reader))
        }
        #[cfg(not(unix))]
        {
            shell.stdout(Stdio::piped()).stderr(Stdio::piped());
            Ok(Output::Separate {
                stdout: None,
                stderr: None,
            })
        }
    }

    /// After spawning: take the child's pipes (two-pipe mode).
    fn take_pipes(&mut self, child: &mut tokio::process::Child) {
        if let Output::Separate { stdout, stderr } = self {
            *stdout = child.stdout.take();
            *stderr = child.stderr.take();
        }
    }

    /// Read until the end of the output, passing each chunk to `sink`.
    async fn read_all(&mut self, mut sink: impl FnMut(&[u8])) -> std::io::Result<()> {
        let mut buf = [0u8; 8192];
        match self {
            #[cfg(unix)]
            Output::Pipe(reader) => loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                sink(&buf[..n]);
            },
            Output::Separate { stdout, stderr } => {
                let mut err_buf = [0u8; 8192];
                while stdout.is_some() || stderr.is_some() {
                    tokio::select! {
                        biased;
                        read = async { stdout.as_mut().unwrap().read(&mut buf).await }, if stdout.is_some() => {
                            match read? {
                                0 => *stdout = None,
                                n => sink(&buf[..n]),
                            }
                        }
                        read = async { stderr.as_mut().unwrap().read(&mut err_buf).await }, if stderr.is_some() => {
                            match read? {
                                0 => *stderr = None,
                                n => sink(&err_buf[..n]),
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

fn exit_outcome(status: std::process::ExitStatus) -> Outcome {
    if status.success() {
        return Outcome::Ok;
    }
    if let Some(code) = status.code() {
        return Outcome::Exit(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Outcome::Signal(signal);
        }
    }
    Outcome::Error("command ended without exit code".into())
}

/// Process groups of the running commands (Unix: group id = shell pid).
static RUNNING: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

/// Registers a running command's process group; on drop (command finished,
/// timed out or cancelled) kills what is left of the group.
struct ProcessGroup(u32);

impl ProcessGroup {
    fn new(pid: u32) -> ProcessGroup {
        if let Ok(mut running) = RUNNING.lock() {
            running.get_or_insert_with(HashSet::new).insert(pid);
        }
        ProcessGroup(pid)
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Ok(mut running) = RUNNING.lock()
            && let Some(running) = running.as_mut()
        {
            running.remove(&self.0);
        }
        // Background processes left by the command (`cmd &`) or the whole
        // tree after a timeout.
        signal_group(self.0, Signal::Kill);
    }
}

enum Signal {
    Interrupt,
    Kill,
}

#[cfg(unix)]
fn signal_group(pgid: u32, signal: Signal) {
    let signal = match signal {
        Signal::Interrupt => libc::SIGINT,
        Signal::Kill => libc::SIGKILL,
    };
    if let Ok(pgid) = i32::try_from(pgid) {
        // SAFETY: plain syscall; a negative pid targets the process group.
        unsafe {
            libc::kill(-pgid, signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_pgid: u32, _signal: Signal) {}

/// Forward Ctrl-C to the running commands: they are in their own process
/// groups, so the terminal does not signal them. The engine handles the rest
/// (no new command after the first Ctrl-C, exit on the second).
async fn forward_interrupts() {
    while tokio::signal::ctrl_c().await.is_ok() {
        let groups: Vec<u32> = RUNNING
            .lock()
            .ok()
            .and_then(|running| running.as_ref().map(|r| r.iter().copied().collect()))
            .unwrap_or_default();
        for pgid in groups {
            signal_group(pgid, Signal::Interrupt);
        }
    }
}

/// `gg run --output json`.
#[derive(Serialize)]
struct RunJsonOutput<'a> {
    workspace: super::WorkspaceJson,
    /// Folder of this run's logs, `null` when logs are disabled.
    log_dir: Option<PathBuf>,
    results: Vec<ResultJson<'a>>,
    summary: SummaryJson,
    run: super::RunJson,
}

#[derive(Serialize)]
struct ResultJson<'a> {
    path: &'a str,
    dir: &'a Path,
    /// `ok` or `failed`.
    outcome: &'static str,
    /// `null` when killed by a signal, timed out or not started.
    exit_code: Option<i32>,
    signal: Option<i32>,
    /// Why it failed: `exit 1`, `timed out after 10m`...
    message: Option<String>,
    /// stdout and stderr, in arrival order (invalid UTF-8 replaced).
    output: String,
    output_truncated: bool,
    elapsed_seconds: f64,
    /// Log file with the full output.
    log: Option<&'a Path>,
}

#[derive(Serialize)]
struct SummaryJson {
    ok: usize,
    failed: usize,
    not_cloned: usize,
}

fn json_output<'a>(
    ws: &'a Workspace,
    report: &'a Report<RepoResult>,
    not_cloned: usize,
) -> RunJsonOutput<'a> {
    let workspace = super::WorkspaceJson::new(ws);
    let results: Vec<ResultJson> = report
        .results
        .iter()
        .map(|r| ResultJson {
            path: workspace.relative(ws, &r.relative_path),
            dir: &r.dir,
            outcome: if r.outcome.is_failure() {
                "failed"
            } else {
                "ok"
            },
            exit_code: match r.outcome {
                Outcome::Ok => Some(0),
                Outcome::Exit(code) => Some(code),
                _ => None,
            },
            signal: match r.outcome {
                Outcome::Signal(signal) => Some(signal),
                _ => None,
            },
            message: r.outcome.is_failure().then(|| r.outcome.reason()),
            output: String::from_utf8_lossy(&r.output).into_owned(),
            output_truncated: r.truncated,
            log: r.log.as_deref(),
            elapsed_seconds: (r.elapsed.as_secs_f64() * 1000.0).round() / 1000.0,
        })
        .collect();
    let failed = results.iter().filter(|r| r.outcome == "failed").count();
    RunJsonOutput {
        summary: SummaryJson {
            ok: results.len() - failed,
            failed,
            not_cloned,
        },
        run: super::RunJson::new(report),
        log_dir: None,
        workspace,
        results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_support;
    use tempfile::TempDir;

    const PARALLEL: engine::Options = engine::Options {
        jobs: 4,
        timeout: None,
        fail_fast: false,
    };

    fn entries(tmp: &Path, names: &[&str]) -> Vec<Entry> {
        names
            .iter()
            .map(|name| {
                let path = tmp.join(name);
                std::fs::create_dir_all(&path).unwrap();
                Entry {
                    relative_path: format!("g/{name}"),
                    path,
                    state: EntryState::Cloned(test_support::project(
                        &format!("acme/g/{name}"),
                        &[],
                    )),
                }
            })
            .collect()
    }

    async fn run_in(
        tmp: &Path,
        names: &[&str],
        command: &str,
        options: engine::Options,
    ) -> Report<RepoResult> {
        run_all(&entries(tmp, names), command, None, options, |_, _| {}).await
    }

    fn output(result: &RepoResult) -> String {
        String::from_utf8_lossy(&result.output).into_owned()
    }

    #[tokio::test]
    async fn runs_in_each_repo_with_env_and_merged_output() {
        let tmp = TempDir::new().unwrap();
        let report = run_in(
            tmp.path(),
            &["a", "b"],
            "echo out:$GG_REPO_PATH:$GG_PROJECT_PATH:$(basename \"$PWD\"); echo err >&2",
            PARALLEL,
        )
        .await;
        assert_eq!(report.results.len(), 2);
        let a = &report.results[0];
        assert_eq!(a.outcome, Outcome::Ok);
        assert_eq!(output(a), "out:g/a:acme/g/a:a\nerr\n");
        assert_eq!(output(&report.results[1]), "out:g/b:acme/g/b:b\nerr\n");
    }

    #[tokio::test]
    async fn failures_and_stdin_closed() {
        let tmp = TempDir::new().unwrap();
        let report = run_in(tmp.path(), &["a"], "exit 3", PARALLEL).await;
        assert_eq!(report.results[0].outcome, Outcome::Exit(3));
        assert_eq!(report.results[0].outcome.reason(), "exit 3");
        // stdin is closed: `cat` ends at once instead of waiting.
        let report = run_in(tmp.path(), &["a"], "cat", PARALLEL).await;
        assert_eq!(report.results[0].outcome, Outcome::Ok);
        let report = run_in(tmp.path(), &["a"], "kill -9 $$", PARALLEL).await;
        assert_eq!(report.results[0].outcome, Outcome::Signal(9));
    }

    #[tokio::test]
    async fn skips_not_cloned_and_runs_local_only() {
        let tmp = TempDir::new().unwrap();
        let mut list = entries(tmp.path(), &["a"]);
        list.push(Entry {
            relative_path: "g/missing".into(),
            path: tmp.path().join("missing"),
            state: EntryState::NotCloned(test_support::project("acme/g/missing", &[])),
        });
        std::fs::create_dir_all(tmp.path().join("local")).unwrap();
        list.push(Entry {
            relative_path: "g/local".into(),
            path: tmp.path().join("local"),
            state: EntryState::LocalOnly,
        });
        let report = run_all(
            &list,
            "echo ${GG_PROJECT_ID:-none}",
            None,
            PARALLEL,
            |_, _| {},
        )
        .await;
        let ran: Vec<_> = report
            .results
            .iter()
            .map(|r| (r.relative_path.as_str(), output(r)))
            .collect();
        assert_eq!(
            ran,
            [
                ("g/a", "7\n".to_string()),
                ("g/local", "none\n".to_string())
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let tmp = TempDir::new().unwrap();
        let marker = tmp.path().join("still-running");
        let options = engine::Options {
            timeout: Some(Duration::from_millis(300)),
            ..PARALLEL
        };
        // The child of the shell would write the marker after 1 s if not killed.
        let command = format!("(sleep 1; touch {}) & wait", marker.display());
        let report = run_in(tmp.path(), &["a"], &command, options).await;
        assert!(matches!(report.results[0].outcome, Outcome::TimedOut(_)));
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !marker.exists(),
            "the background child survived the timeout"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_process_does_not_block_the_end() {
        let tmp = TempDir::new().unwrap();
        let options = engine::Options {
            timeout: Some(Duration::from_secs(20)),
            ..PARALLEL
        };
        let start = Instant::now();
        let report = run_in(tmp.path(), &["a"], "echo started; sleep 30 &", options).await;
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        let result = &report.results[0];
        assert_eq!(result.outcome, Outcome::Ok);
        assert_eq!(output(result), "started\n");
    }

    #[tokio::test]
    async fn logs_keep_the_full_output() {
        let tmp = TempDir::new().unwrap();
        let logs = RunLogs::create(
            &tmp.path().join("logs"),
            5,
            &"2026-12-18T10:00:00[UTC]".parse().unwrap(),
        )
        .unwrap();
        let command = format!(
            "echo first; head -c {} /dev/zero | tr '\\0' x; echo; echo last >&2; exit 3",
            MAX_OUTPUT + 1000
        );
        let list = entries(&tmp.path().join("ws"), &["a"]);
        let report = run_all(&list, &command, Some(&logs), PARALLEL, |_, _| {}).await;
        let result = &report.results[0];
        assert!(result.truncated, "memory copy is capped");
        let log = result.log.as_ref().unwrap();
        assert_eq!(log, &logs.dir().join("g/a.log"));
        let content = std::fs::read_to_string(log).unwrap();
        assert!(
            content.starts_with("# command: echo first;"),
            "{}",
            &content[..200]
        );
        assert!(content.contains("# repository: g/a\n"));
        assert!(content.contains("\nfirst\n"));
        let end = &content[content.len() - 100..];
        assert!(end.contains("\nlast\n# exit 3 after "), "{end}");
        assert!(content.len() > MAX_OUTPUT + 1000, "the log is not capped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timed_out_log_gets_an_end_line() {
        let tmp = TempDir::new().unwrap();
        let logs = RunLogs::create(
            &tmp.path().join("logs"),
            5,
            &"2026-12-18T10:00:00[UTC]".parse().unwrap(),
        )
        .unwrap();
        let options = engine::Options {
            timeout: Some(Duration::from_millis(300)),
            ..PARALLEL
        };
        let list = entries(&tmp.path().join("ws"), &["a"]);
        let report = run_all(
            &list,
            "echo before; sleep 5",
            Some(&logs),
            options,
            |_, _| {},
        )
        .await;
        let content = std::fs::read_to_string(report.results[0].log.as_ref().unwrap()).unwrap();
        assert!(content.contains("before\n"), "{content}");
        assert!(content.ends_with("# timed out after 300ms\n"), "{content}");
    }

    #[tokio::test]
    async fn output_is_capped() {
        let tmp = TempDir::new().unwrap();
        let command = format!("head -c {} /dev/zero | tr '\\0' x", MAX_OUTPUT + 1000);
        let report = run_in(tmp.path(), &["a"], &command, PARALLEL).await;
        let result = &report.results[0];
        assert_eq!(result.outcome, Outcome::Ok);
        assert_eq!(result.output.len(), MAX_OUTPUT);
        assert!(result.truncated);
    }

    #[tokio::test]
    async fn fail_fast_stops_after_first_failure() {
        let tmp = TempDir::new().unwrap();
        let options = engine::Options {
            jobs: 1,
            fail_fast: true,
            ..PARALLEL
        };
        let report = run_in(
            tmp.path(),
            &["a", "b", "c"],
            "test \"$GG_REPO_PATH\" != g/a",
            options,
        )
        .await;
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.not_run, 2);
    }

    #[test]
    fn json_output_schema() {
        let ws = test_support::workspace(vec![]);
        let report = Report {
            results: vec![
                RepoResult {
                    relative_path: "platform/a".into(),
                    dir: PathBuf::from("/ws/platform/a"),
                    outcome: Outcome::Ok,
                    output: b"hello\n".to_vec(),
                    truncated: false,
                    elapsed: Duration::from_millis(1500),
                    log: Some(PathBuf::from("/logs/run/platform/a.log")),
                },
                RepoResult {
                    relative_path: "platform/b".into(),
                    dir: PathBuf::from("/ws/platform/b"),
                    outcome: Outcome::Exit(2),
                    output: vec![],
                    truncated: false,
                    elapsed: Duration::from_millis(10),
                    log: None,
                },
            ],
            not_run: 0,
            interrupted: 0,
            stopped: None,
            elapsed: Duration::from_secs(2),
        };
        let json = serde_json::to_value(json_output(&ws, &report, 4)).unwrap();
        assert_eq!(
            json["results"],
            serde_json::json!([
                {"path": "a", "dir": "/ws/platform/a", "outcome": "ok", "exit_code": 0, "signal": null,
                 "message": null, "output": "hello\n", "output_truncated": false, "elapsed_seconds": 1.5,
                 "log": "/logs/run/platform/a.log"},
                {"path": "b", "dir": "/ws/platform/b", "outcome": "failed", "exit_code": 2, "signal": null,
                 "message": "exit 2", "output": "", "output_truncated": false, "elapsed_seconds": 0.01,
                 "log": null}
            ])
        );
        assert_eq!(
            json["summary"],
            serde_json::json!({"ok": 1, "failed": 1, "not_cloned": 4})
        );
    }
}
