//! Async process execution engine for Agent CLI validation.
//!
//! This module owns the boundary between rendered command templates and the
//! operating system. It never invokes a shell: the configured Agent binary is
//! executed directly with the rendered argv. The implementation follows the
//! process-group, timeout, cancellation, isolation and output-capture rules in
//! PLAN.md §§6.1, 6.3 and 6.5.
//!
//! Deliberate layout decisions:
//!
//! - A standalone [`Executor::run_once`] uses
//!   `sandboxes/<run_id>/<turn>/{home,work,tmp,cache}` as requested by the
//!   executor contract. The working directory is named `work`, matching
//!   PLAN.md §6.3; `FileBase::Workdir` refers to that directory.
//! - [`Executor::run_scenario`] uses one shared scenario sandbox for both
//!   turns. This is required by PLAN.md §6.3 ("同一个场景的两轮共用"):
//!   `--continue`/`resume` CLIs keep their session state in the isolated home
//!   directory, so giving turn two a fresh home would make multi-turn testing
//!   impossible. Turn numbers are still recorded in each [`RunOutcome`].
//! - Each captured stream is at most [`STREAM_CAPTURE_LIMIT`] bytes including
//!   the textual truncation marker. The reader keeps draining and discarding
//!   output after that point so the child cannot block on a full pipe.
//!
//! Raw artifacts are private by design: they are byte-for-byte captures and
//! can contain credentials. Public artifacts are separate files whose command
//! line and excerpts have passed through `redact.rs`.

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::models::{Machine, OutputFormat, Scenario};
use crate::runner::parse::{parse_output, ParsedOutput, TokenUsage};
use crate::runner::redact::{redact_text, safe_command_display};
use crate::runner::ssh::{remote_exec_script, run_ssh_script, shell_quote, ssh_script_command};
use crate::runner::template::{CommandTemplates, FileBase, RenderedCommand, TemplateContext};
use crate::util::head_tail_excerpt;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

/// Maximum bytes retained in memory for one output stream.
///
/// When output exceeds this limit, enough tail bytes are replaced with
/// [`TRUNCATION_MARKER`] that the stored representation still fits within the
/// limit. `stdout_total_bytes`/`stderr_total_bytes` record how much was read
/// before end-of-stream.
pub const STREAM_CAPTURE_LIMIT: usize = 2 * 1024 * 1024;

/// Marker embedded at the end of a truncated captured stream.
pub const TRUNCATION_MARKER: &str = "\n[stream truncated after 2 MiB capture limit]\n";

/// Default per-invocation timeout from PLAN.md §6.5.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(180);

/// Grace period between SIGTERM and SIGKILL for timeout/cancellation.
pub const TERMINATE_GRACE: Duration = Duration::from_secs(5);

/// Short grace period used only for post-exit process-group cleanup.
const CLEANUP_GRACE: Duration = Duration::from_millis(100);

/// Maximum time spent waiting for stdout/stderr pipes to close after the
/// process group has been terminated. Normally this is immediate.
const CAPTURE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Fixed minimal PATH required by the executor contract.
const FIXED_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Host environment keys that are safe to pass through when present. Other
/// host variables are never inherited. Proxy pass-through is required by
/// PLAN.md §6.3 for deployments that can only reach upstreams through a proxy.
const INHERITED_ENV_KEYS: &[&str] = &[
    "LANG",
    "TZ",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// Cancellation channel accepted by the executor.
///
/// The channel is expected to start as `false`. Sending `true` requests
/// cancellation; dropping the sender without sending `true` is not a cancel.
/// A receiver can be cloned and shared by all turns of a scenario.
pub type CancellationReceiver = watch::Receiver<bool>;

/// Process executor rooted at the validator data directory.
#[derive(Clone, Debug)]
pub struct Executor {
    data_dir: PathBuf,
}

/// Concrete paths of one isolated sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPaths {
    pub root: PathBuf,
    pub home: PathBuf,
    pub work: PathBuf,
    pub tmp: PathBuf,
    pub cache: PathBuf,
}

impl SandboxPaths {
    pub fn xdg_config_home(&self) -> PathBuf {
        self.home.join(".config")
    }

    pub fn xdg_data_home(&self) -> PathBuf {
        self.home.join(".local").join("share")
    }

    pub fn xdg_state_home(&self) -> PathBuf {
        self.home.join(".local").join("state")
    }
}

/// Input for one direct agent invocation.
///
/// `rendered.argv` is the argv executed by [`Executor::run_once`]. The binary
/// itself is separate because `RenderedCommand` intentionally does not include
/// it (see `template.rs`). `timeout` applies to this one invocation.
#[derive(Clone, Debug)]
pub struct RunOnceRequest {
    /// Database run identifier used in the sandbox path.
    pub run_id: i64,
    /// One-based turn number used in the standalone sandbox path.
    pub turn: u32,
    /// Absolute path to the Agent CLI binary.
    pub binary_path: PathBuf,
    /// Rendered argv/env/files for this invocation.
    pub rendered: RenderedCommand,
    /// Agent stdout format used for normalized parsing.
    pub output_format: OutputFormat,
    /// Timeout for this invocation.
    pub timeout: Duration,
    /// Optional cooperative cancellation channel.
    pub cancel: Option<CancellationReceiver>,
    /// Remote machine on which the binary runs. `None` is the legacy local backend.
    pub machine: Option<Machine>,
}

/// Input for the two-turn scenario orchestration.
///
/// `context.prompt` is the first-turn prompt. `turn2_prompt`, when present, is
/// substituted into a second rendering before using the complete continue argv
/// from `templates.continue_args`. This split is necessary because continue
/// args are a complete argv and their `{{prompt}}` must be the second-turn
/// prompt, not the first-turn prompt.
#[derive(Clone, Debug)]
pub struct ScenarioRunRequest {
    pub attempt_id: uuid::Uuid,
    pub limited_until: std::sync::Arc<std::sync::atomic::AtomicI64>,
    pub tap_turn: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// Database run identifier used in the scenario sandbox path.
    pub run_id: i64,
    /// Scenario being executed. Its stable string is part of the sandbox path.
    pub scenario: Scenario,
    /// Absolute path to the Agent CLI binary.
    pub binary_path: PathBuf,
    /// Agent templates. They are rendered inside this module after the shared
    /// sandbox paths are known, so `{{home}}`, `{{workdir}}` and `{{cache}}`
    /// always match the directories used at runtime.
    pub templates: CommandTemplates,
    /// Context common to both turns; `prompt` must be the first-turn prompt.
    pub context: TemplateContext,
    /// Second-turn prompt. `None` means this is a one-turn scenario.
    pub turn2_prompt: Option<String>,
    /// Agent stdout format used for normalized parsing.
    pub output_format: OutputFormat,
    /// Timeout applied independently to each invocation.
    pub timeout: Duration,
    /// Optional cancellation channel shared by both turns.
    pub cancel: Option<CancellationReceiver>,
    /// Remote machine on which the binary runs. `None` is the legacy local backend.
    pub machine: Option<Machine>,
}

/// Normalized result of one process invocation.
///
/// `stdout_raw` and `stderr_raw` are private bytes exactly as captured (with
/// the bounded-capture marker when applicable). `argv` is retained so callers
/// can persist a correctly redacted display command later; like the raw output
/// it may contain secrets and must never be stored without redaction.
#[derive(Clone, Debug)]
pub struct RunOutcome {
    /// Portable exit code. `None` when the process was signaled or did not spawn.
    pub exit_code: Option<i32>,
    /// Unix signal that terminated the process, when available.
    pub signal: Option<i32>,
    /// Whether the per-invocation timeout fired.
    pub timed_out: bool,
    /// Whether cancellation requested termination.
    pub cancelled: bool,
    /// Wall-clock duration of spawn/wait/termination in milliseconds.
    pub duration_ms: u64,
    /// Captured stdout bytes, at most [`STREAM_CAPTURE_LIMIT`].
    pub stdout_raw: Vec<u8>,
    /// Captured stderr bytes, at most [`STREAM_CAPTURE_LIMIT`].
    pub stderr_raw: Vec<u8>,
    /// Whether stdout exceeded the capture limit.
    pub stdout_truncated: bool,
    /// Whether stderr exceeded the capture limit.
    pub stderr_truncated: bool,
    /// Total stdout bytes read before EOF, including discarded bytes.
    pub stdout_total_bytes: u64,
    /// Total stderr bytes read before EOF, including discarded bytes.
    pub stderr_total_bytes: u64,
    /// Best-effort session/thread reference extracted from structured stdout.
    /// Absence is recorded but not judged here.
    pub session_ref: Option<String>,
    /// Token usage extracted by the output parser, when the format exposes it.
    pub usage: Option<TokenUsage>,
    /// Full normalized parser result, including parse errors and answer text.
    pub parsed: ParsedOutput,
    /// Spawn/config failure text when the binary could not be started.
    /// Infrastructure failures (for example sandbox I/O errors) remain `Err`.
    pub spawn_error: Option<String>,
    /// Sandbox used by this invocation.
    pub sandbox: SandboxPaths,
    /// One-based turn number.
    pub turn: u32,
    /// Arguments passed to the binary (not including the binary path).
    pub argv: Vec<String>,
}

impl RunOutcome {
    /// Lossy stdout representation for diagnostics and tests.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout_raw).into_owned()
    }

    /// Lossy stderr representation for diagnostics and tests.
    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr_raw).into_owned()
    }

    /// Whether either stream exceeded the capture limit.
    pub fn truncated(&self) -> bool {
        self.stdout_truncated || self.stderr_truncated
    }
}

/// What happened to the optional second turn in a scenario.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn2Disposition {
    /// No second-turn prompt was supplied.
    NotRequested,
    /// A prompt was supplied but the continue template is effectively empty.
    SkippedNoContinueTemplate,
    SkippedFirstTurnFailed,
    /// Cancellation was already requested before turn two could start.
    CancelledBeforeStart,
    /// Turn two was started and its outcome is present.
    Ran,
}

/// Result of scenario orchestration.
///
/// This type deliberately records facts rather than judging multi-turn
/// correctness. In particular, `first_session_ref == None` is not treated as a
/// failure here; reason-code selection belongs to the calling judge layer.
#[derive(Clone, Debug)]
pub struct ScenarioRun {
    pub scenario: Scenario,
    pub turn1: RunOutcome,
    pub turn2: Option<RunOutcome>,
    pub turn2_disposition: Turn2Disposition,
    /// Copy of `turn1.session_ref` for callers that make resume decisions.
    pub first_session_ref: Option<String>,
    /// Wall-clock duration of the whole scenario in milliseconds.
    pub duration_ms: u64,
}

/// One invocation outcome to persist as raw and public artifacts.
#[derive(Clone, Copy, Debug)]
pub struct ArtifactInput<'a> {
    /// Database run identifier used in both artifact directories.
    pub run_id: i64,
    /// Unique file-name stem within the run directory, for example
    /// `<cell>-<scenario>-turn1`. Only ASCII alphanumerics, `.`, `_` and `-`
    /// are accepted; slashes are rejected.
    pub artifact_key: &'a str,
    /// Binary path prepended to `outcome.argv` for the redacted display command.
    pub binary_path: &'a Path,
    /// Outcome whose raw output and argv should be persisted.
    pub outcome: &'a RunOutcome,
}

/// Paths written by [`Executor::persist_artifacts`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistedArtifacts {
    pub raw_dir: PathBuf,
    pub public_dir: PathBuf,
    pub stdout_raw: PathBuf,
    pub stderr_raw: PathBuf,
    pub command_public: PathBuf,
    pub stdout_public_excerpt: PathBuf,
    pub stderr_public_excerpt: PathBuf,
}

impl Executor {
    /// Create an executor rooted at `data_dir`.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Paths used by a standalone one-turn invocation.
    ///
    /// Callers that render templates before invoking [`Executor::run_once`]
    /// can use these paths to fill `TemplateContext::{home,workdir,cache}` so
    /// the rendered content matches the runtime sandbox exactly.
    pub fn turn_sandbox_paths(&self, run_id: i64, turn: u32) -> SandboxPaths {
        self.sandbox_paths_named(run_id, &turn.to_string())
    }

    /// Standalone turn paths for the backend that will execute the cell.
    pub fn turn_sandbox_paths_for(
        &self,
        run_id: i64,
        turn: u32,
        machine: Option<&Machine>,
    ) -> SandboxPaths {
        if machine.is_some() {
            self.remote_sandbox_paths_named(run_id, &turn.to_string())
        } else {
            self.turn_sandbox_paths(run_id, turn)
        }
    }

    /// Shared paths used by both turns of a scenario (PLAN.md §6.3).
    pub fn scenario_sandbox_paths(&self, run_id: i64, scenario: Scenario) -> SandboxPaths {
        self.sandbox_paths_named(run_id, scenario.as_str())
    }

    /// Scenario paths for the backend that will execute the cell. Remote paths
    /// are deliberately outside `/data` because agent installations own that tree.
    pub fn scenario_sandbox_paths_for(
        &self,
        run_id: i64,
        scenario: Scenario,
        attempt_id: uuid::Uuid,
        machine: Option<&Machine>,
    ) -> SandboxPaths {
        let name = format!("{}-{attempt_id}", scenario.as_str());
        if machine.is_some() {
            self.remote_sandbox_paths_named(run_id, &name)
        } else {
            self.sandbox_paths_named(run_id, &name)
        }
    }

    fn remote_sandbox_paths_named(&self, run_id: i64, name: &str) -> SandboxPaths {
        let root = PathBuf::from("/tmp/tokenswitch-validator-sandboxes")
            .join(run_id.to_string())
            .join(name);
        SandboxPaths {
            home: root.join("home"),
            work: root.join("work"),
            tmp: root.join("tmp"),
            cache: root.join("cache"),
            root,
        }
    }

    fn sandbox_paths_named(&self, run_id: i64, name: &str) -> SandboxPaths {
        let root = self
            .data_dir
            .join("sandboxes")
            .join(run_id.to_string())
            .join(name);
        SandboxPaths {
            home: root.join("home"),
            work: root.join("work"),
            tmp: root.join("tmp"),
            cache: root.join("cache"),
            root,
        }
    }

    /// Execute one rendered command in a fresh per-turn sandbox.
    ///
    /// The binary is spawned directly without a shell. A missing, relative or
    /// non-executable binary is reported in `RunOutcome::spawn_error` because
    /// it is an expected validation outcome (`spawn_failed` in PLAN.md §6.8);
    /// errors in the executor itself (sandbox or pipe I/O) are returned as
    /// `Err`.
    pub async fn run_once(&self, request: RunOnceRequest) -> Result<RunOutcome> {
        let sandbox =
            self.turn_sandbox_paths_for(request.run_id, request.turn, request.machine.as_ref());
        self.execute_rendered(
            request.turn,
            &request.binary_path,
            request.output_format,
            request.timeout,
            request.cancel.clone(),
            &request.rendered,
            &request.rendered.argv,
            sandbox,
            request.machine.as_ref(),
        )
        .await
    }

    /// Run the first turn and, when `turn2_prompt` is present, the continue
    /// turn of a scenario.
    ///
    /// Both turns share one sandbox so CLI session state survives. Templates
    /// are rendered twice: once with `context.prompt` and once with
    /// `turn2_prompt`. For turn two only the complete `continue_argv` is used,
    /// exactly as required by PLAN.md §6.4. A missing session reference in the
    /// first outcome is copied into [`ScenarioRun::first_session_ref`] but not
    /// interpreted here.
    pub async fn run_scenario(&self, request: ScenarioRunRequest) -> Result<ScenarioRun> {
        self.run_recorded(request, None).await
    }
    pub(crate) async fn run_recorded(
        &self,
        request: ScenarioRunRequest,
        recorder: Option<&crate::ops::evidence::Recorder>,
    ) -> Result<ScenarioRun> {
        let started = Instant::now();
        let sandbox = self.scenario_sandbox_paths_for(
            request.run_id,
            request.scenario,
            request.attempt_id,
            request.machine.as_ref(),
        );
        let base_context = request.context.clone();

        let mut first_context = base_context.clone();
        apply_sandbox_to_context(&mut first_context, &sandbox);
        let first_rendered = request.templates.render(&first_context)?;
        if let Some(r) = recorder {
            r.start(1, &first_rendered, &first_rendered.argv)?;
        }
        let turn1 = self
            .execute_rendered(
                1,
                &request.binary_path,
                request.output_format,
                request.timeout,
                request.cancel.clone(),
                &first_rendered,
                &first_rendered.argv,
                sandbox.clone(),
                request.machine.as_ref(),
            )
            .await?;
        if let Some(r) = recorder {
            r.end(&turn1)?;
        }
        let first_session_ref = turn1.session_ref.clone();

        let mut turn2 = None;
        let mut turn2_disposition = Turn2Disposition::NotRequested;
        if let Some(prompt) = request.turn2_prompt.clone() {
            let cancellation_already_requested = request
                .cancel
                .as_ref()
                .map(|receiver| *receiver.borrow())
                .unwrap_or(false);
            if turn1.cancelled || cancellation_already_requested {
                turn2_disposition = Turn2Disposition::CancelledBeforeStart;
            } else if request
                .limited_until
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
                || turn1.spawn_error.is_some()
                || turn1.timed_out
                || turn1.signal.is_some()
                || turn1.parsed.terminal_error.is_some()
                || (turn1.exit_code != Some(0) && turn1.parsed.final_answer().is_empty())
            {
                turn2_disposition = Turn2Disposition::SkippedFirstTurnFailed;
            } else {
                let mut second_context = base_context;
                request
                    .tap_turn
                    .store(2, std::sync::atomic::Ordering::SeqCst);
                apply_sandbox_to_context(&mut second_context, &sandbox);
                second_context.prompt = prompt;
                let second_rendered = request.templates.render(&second_context)?;
                if let Some(continue_argv) = second_rendered.continue_argv.clone() {
                    if let Some(r) = recorder {
                        r.start(2, &second_rendered, &continue_argv)?;
                    }
                    let outcome = self
                        .execute_rendered(
                            2,
                            &request.binary_path,
                            request.output_format,
                            request.timeout,
                            request.cancel.clone(),
                            &second_rendered,
                            &continue_argv,
                            sandbox,
                            request.machine.as_ref(),
                        )
                        .await?;
                    if let Some(r) = recorder {
                        r.end(&outcome)?;
                    }
                    turn2 = Some(outcome);
                    turn2_disposition = Turn2Disposition::Ran;
                } else {
                    turn2_disposition = Turn2Disposition::SkippedNoContinueTemplate;
                }
            }
        }

        Ok(ScenarioRun {
            scenario: request.scenario,
            turn1,
            turn2,
            turn2_disposition,
            first_session_ref,
            duration_ms: elapsed_millis(started),
        })
    }

    /// Persist raw captures plus redacted public command/excerpt artifacts.
    ///
    /// Files are created or rewritten with mode 0600 (and their directories
    /// with mode 0700 on Unix). `secrets` are the literal configured keys and
    /// tokens supplied by the caller; they are not inferred from the process
    /// environment here.
    pub async fn persist_artifacts<S: AsRef<str>>(
        &self,
        input: ArtifactInput<'_>,
        secrets: &[S],
    ) -> Result<PersistedArtifacts> {
        validate_artifact_key(input.artifact_key)?;
        let run_dir = input.run_id.to_string();
        let raw_dir = self.data_dir.join("artifacts").join("raw").join(&run_dir);
        let public_dir = self
            .data_dir
            .join("artifacts")
            .join("public")
            .join(&run_dir);
        ensure_private_dir(&raw_dir).await?;
        ensure_private_dir(&public_dir).await?;

        let key = input.artifact_key;
        let stdout_raw = raw_dir.join(format!("{key}.stdout"));
        let stderr_raw = raw_dir.join(format!("{key}.stderr"));
        let command_public = public_dir.join(format!("{key}.command.txt"));
        let stdout_public = public_dir.join(format!("{key}.stdout.excerpt.txt"));
        let stderr_public = public_dir.join(format!("{key}.stderr.excerpt.txt"));

        write_private_file(&stdout_raw, &input.outcome.stdout_raw).await?;
        write_private_file(&stderr_raw, &input.outcome.stderr_raw).await?;

        let mut display_argv = Vec::with_capacity(input.outcome.argv.len() + 1);
        display_argv.push(input.binary_path.to_string_lossy().into_owned());
        display_argv.extend(input.outcome.argv.iter().cloned());
        let command = format!("{}\n", safe_command_display(&display_argv, secrets));
        write_private_file(&command_public, command.as_bytes()).await?;

        let stdout_excerpt = public_excerpt(&input.outcome.stdout_raw, secrets);
        write_private_file(&stdout_public, stdout_excerpt.as_bytes()).await?;
        let stderr_excerpt = public_excerpt(&input.outcome.stderr_raw, secrets);
        write_private_file(&stderr_public, stderr_excerpt.as_bytes()).await?;

        Ok(PersistedArtifacts {
            raw_dir,
            public_dir,
            stdout_raw,
            stderr_raw,
            command_public,
            stdout_public_excerpt: stdout_public,
            stderr_public_excerpt: stderr_public,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_rendered(
        &self,
        turn: u32,
        binary_path: &Path,
        output_format: OutputFormat,
        timeout: Duration,
        cancel: Option<CancellationReceiver>,
        rendered: &RenderedCommand,
        argv: &[String],
        sandbox: SandboxPaths,
        machine: Option<&Machine>,
    ) -> Result<RunOutcome> {
        if let Some(machine) = machine {
            prepare_remote_sandbox(machine, &sandbox).await?;
            write_remote_rendered_files(machine, &sandbox, &rendered.files).await?;
        } else {
            prepare_sandbox(&sandbox).await?;
            write_rendered_files(&sandbox, &rendered.files).await?;
        }

        let started = Instant::now();
        let environment = child_environment(&sandbox, &rendered.env);
        let pgid = sandbox.root.join(format!("turn-{turn}.pgid"));
        let mut remote_script = None;
        let mut command = if let Some(machine) = machine {
            let script = remote_exec_script(
                &binary_path.to_string_lossy(),
                argv,
                &environment,
                &sandbox.work.to_string_lossy(),
                timeout.as_secs(),
                &pgid.to_string_lossy(),
            );
            remote_script = Some(script);
            ssh_script_command(machine)
        } else {
            let mut command = Command::new(binary_path);
            command
                .args(argv)
                .env_clear()
                .envs(&environment)
                .current_dir(&sandbox.work)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command
        };
        #[cfg(unix)]
        command.process_group(0);

        let spawn_result = if binary_path.is_absolute() {
            command.spawn()
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("binary path must be absolute: {}", binary_path.display()),
            ))
        };

        let mut child = match spawn_result {
            Ok(child) => child,
            Err(error) => {
                return Ok(spawn_failure_outcome(
                    turn,
                    output_format,
                    argv,
                    sandbox,
                    started,
                    error,
                ));
            }
        };

        if let Some(script) = remote_script {
            child
                .stdin
                .as_mut()
                .context("spawned ssh child is missing stdin pipe")?
                .write_all(script.as_bytes())
                .await
                .context("write remote execution script to ssh")?;
            drop(child.stdin.take());
        }
        let pid = child.id().context("spawned child has no process id")?;
        let stdout_pipe = child
            .stdout
            .take()
            .context("spawned child is missing stdout pipe")?;
        let stderr_pipe = child
            .stderr
            .take()
            .context("spawned child is missing stderr pipe")?;
        let stdout_task = tokio::spawn(capture_stream(stdout_pipe));
        let stderr_task = tokio::spawn(capture_stream(stderr_pipe));

        let mut termination_unknown = false;
        let finished = wait_for_child(&mut child, pid, timeout, cancel).await?;
        if let Some(machine) = machine {
            if finished.timed_out || finished.cancelled || finished.status.code() == Some(255) {
                if let Err(error) =
                    super::ssh::kill_remote_process_group(machine, &pgid.to_string_lossy()).await
                {
                    termination_unknown = true;
                    tracing::warn!(%error,"remote termination unconfirmed");
                }
            }
        }
        let duration_ms = elapsed_millis(started);

        // Reap helpers that inherited the process group (MCP servers, language
        // servers, shell children in tests). This is best-effort because the
        // group may already be empty; ESRCH is normal and ignored.
        cleanup_process_group(pid).await;

        let stdout_capture = join_capture(stdout_task, "stdout").await?;
        let stderr_capture = join_capture(stderr_task, "stderr").await?;

        anyhow::ensure!(
            !termination_unknown,
            "SSH 远端停止未确认，请在执行机复核进程后再运行"
        );
        Ok(finished_outcome(
            turn,
            output_format,
            argv,
            sandbox,
            finished,
            duration_ms,
            stdout_capture,
            stderr_capture,
        ))
    }
}

fn apply_sandbox_to_context(context: &mut TemplateContext, sandbox: &SandboxPaths) {
    context.home = sandbox.home.to_string_lossy().into_owned();
    context.workdir = sandbox.work.to_string_lossy().into_owned();
    context.cache = sandbox.cache.to_string_lossy().into_owned();
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn spawn_failure_outcome(
    turn: u32,
    output_format: OutputFormat,
    argv: &[String],
    sandbox: SandboxPaths,
    started: Instant,
    error: io::Error,
) -> RunOutcome {
    let empty = "";
    let parsed = parse_output(output_format.as_str(), empty);
    RunOutcome {
        exit_code: None,
        signal: None,
        timed_out: false,
        cancelled: false,
        duration_ms: elapsed_millis(started),
        stdout_raw: Vec::new(),
        stderr_raw: Vec::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        stdout_total_bytes: 0,
        stderr_total_bytes: 0,
        session_ref: None,
        usage: parsed.usage,
        parsed,
        spawn_error: Some(error.to_string()),
        sandbox,
        turn,
        argv: argv.to_vec(),
    }
}

#[allow(clippy::too_many_arguments)]
fn finished_outcome(
    turn: u32,
    output_format: OutputFormat,
    argv: &[String],
    sandbox: SandboxPaths,
    finished: FinishedChild,
    duration_ms: u64,
    stdout_capture: Capture,
    stderr_capture: Capture,
) -> RunOutcome {
    let stdout_text = String::from_utf8_lossy(&stdout_capture.bytes);
    let parsed = parse_output(output_format.as_str(), &stdout_text);
    let usage = parsed.usage;
    let session_ref = detect_session_ref(&stdout_text);
    RunOutcome {
        exit_code: finished.status.code(),
        signal: status_signal(&finished.status),
        timed_out: finished.timed_out,
        cancelled: finished.cancelled,
        duration_ms,
        stdout_raw: stdout_capture.bytes,
        stderr_raw: stderr_capture.bytes,
        stdout_truncated: stdout_capture.truncated,
        stderr_truncated: stderr_capture.truncated,
        stdout_total_bytes: stdout_capture.total_bytes,
        stderr_total_bytes: stderr_capture.total_bytes,
        session_ref,
        usage,
        parsed,
        spawn_error: None,
        sandbox,
        turn,
        argv: argv.to_vec(),
    }
}

fn status_signal(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

async fn run_remote_script(machine: &Machine, script: &str) -> Result<()> {
    let output = run_ssh_script(machine, script)
        .await
        .with_context(|| format!("run remote command on {}", machine.ip))?;
    ensure!(
        output.status.success(),
        "remote command on {} failed: {}",
        machine.ip,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

async fn prepare_remote_sandbox(machine: &Machine, sandbox: &SandboxPaths) -> Result<()> {
    let dirs = [
        &sandbox.root,
        &sandbox.home,
        &sandbox.work,
        &sandbox.tmp,
        &sandbox.cache,
        &sandbox.xdg_config_home(),
        &sandbox.xdg_data_home(),
        &sandbox.xdg_state_home(),
    ];
    let mut script = String::from("set -e\n");
    for dir in dirs {
        script.push_str("mkdir -p ");
        script.push_str(&shell_quote(&dir.to_string_lossy()));
        script.push_str(" && chmod 700 ");
        script.push_str(&shell_quote(&dir.to_string_lossy()));
        script.push('\n');
    }
    run_remote_script(machine, &script).await
}

async fn write_remote_rendered_files(
    machine: &Machine,
    sandbox: &SandboxPaths,
    files: &[crate::runner::template::RenderedFile],
) -> Result<()> {
    for file in files {
        validate_safe_relative_path(&file.path)?;
        let base = match file.base {
            FileBase::Home => &sandbox.home,
            FileBase::Workdir => &sandbox.work,
        };
        let target = base.join(&file.path);
        let parent = target.parent().ok_or_else(|| {
            anyhow::anyhow!("remote sandbox file {} has no parent", target.display())
        })?;
        let encoded = B64.encode(file.content.as_bytes());
        let script = format!(
            "set -e\nmkdir -p {parent}\nprintf %s {encoded} | base64 -d > {target}\nchmod 600 {target}\n",
            parent = shell_quote(&parent.to_string_lossy()),
            encoded = shell_quote(&encoded),
            target = shell_quote(&target.to_string_lossy()),
        );
        run_remote_script(machine, &script).await?;
    }
    Ok(())
}

async fn prepare_sandbox(sandbox: &SandboxPaths) -> Result<()> {
    for dir in [
        &sandbox.root,
        &sandbox.home,
        &sandbox.work,
        &sandbox.tmp,
        &sandbox.cache,
    ] {
        ensure_private_dir(dir).await?;
    }
    ensure_private_dir(&sandbox.xdg_config_home()).await?;
    ensure_private_dir(&sandbox.xdg_data_home()).await?;
    ensure_private_dir(&sandbox.xdg_state_home()).await?;
    Ok(())
}

async fn ensure_private_dir(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path)
        .await
        .with_context(|| format!("create directory {}", path.display()))?;
    set_mode(path, 0o700)
        .await
        .with_context(|| format!("chmod directory {}", path.display()))?;
    Ok(())
}

async fn write_rendered_files(
    sandbox: &SandboxPaths,
    files: &[crate::runner::template::RenderedFile],
) -> Result<()> {
    for file in files {
        let base = match file.base {
            FileBase::Home => &sandbox.home,
            FileBase::Workdir => &sandbox.work,
        };
        write_sandbox_file(base, &file.path, file.content.as_bytes()).await?;
    }
    Ok(())
}

async fn write_sandbox_file(base: &Path, relative: &Path, bytes: &[u8]) -> Result<()> {
    validate_safe_relative_path(relative)?;
    let target = base.join(relative);
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("sandbox file {} has no parent", target.display()))?;
    ensure_private_dir(parent).await?;

    // Defense in depth for the shared two-turn sandbox: if the first process
    // replaced a rendered parent directory with a symlink, do not follow it
    // outside the intended base. This is not a security sandbox (PLAN §6.3),
    // but writing outside the intended tree is never valid.
    let canonical_base = tokio::fs::canonicalize(base)
        .await
        .with_context(|| format!("canonicalize sandbox base {}", base.display()))?;
    let canonical_parent = tokio::fs::canonicalize(parent)
        .await
        .with_context(|| format!("canonicalize sandbox parent {}", parent.display()))?;
    ensure!(
        canonical_parent.starts_with(&canonical_base),
        "rendered file parent {} escapes sandbox base {}",
        parent.display(),
        base.display()
    );

    write_private_file(&target, bytes).await
}

fn validate_safe_relative_path(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty(),
        "rendered file path must not be empty"
    );
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => bail!("rendered file path must not contain `..`"),
            Component::RootDir | Component::Prefix(_) => {
                bail!("rendered file path must be relative")
            }
        }
    }
    Ok(())
}

fn child_environment(
    sandbox: &SandboxPaths,
    template_env: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("PATH".to_string(), FIXED_PATH.to_string());
    env.insert("TERM".to_string(), "dumb".to_string());
    env.insert("NO_COLOR".to_string(), "1".to_string());
    env.insert("CI".to_string(), "1".to_string());

    for key in INHERITED_ENV_KEYS {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                env.insert((*key).to_string(), value);
            }
        }
    }
    env.entry("LANG".to_string())
        .or_insert_with(|| "C.UTF-8".to_string());

    env.insert(
        "HOME".to_string(),
        sandbox.home.to_string_lossy().into_owned(),
    );
    env.insert(
        "TMPDIR".to_string(),
        sandbox.tmp.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CACHE_HOME".to_string(),
        sandbox.cache.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".to_string(),
        sandbox.xdg_config_home().to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_DATA_HOME".to_string(),
        sandbox.xdg_data_home().to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_STATE_HOME".to_string(),
        sandbox.xdg_state_home().to_string_lossy().into_owned(),
    );

    // Template variables are trusted operator configuration and come last in
    // principle, but the isolation locations and fixed PATH are re-asserted
    // below so a template cannot accidentally move HOME/TMPDIR/XDG outside
    // the sandbox.
    for (key, value) in template_env {
        env.insert(key.clone(), value.clone());
    }
    env.insert("PATH".to_string(), FIXED_PATH.to_string());
    env.insert(
        "HOME".to_string(),
        sandbox.home.to_string_lossy().into_owned(),
    );
    env.insert(
        "TMPDIR".to_string(),
        sandbox.tmp.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CACHE_HOME".to_string(),
        sandbox.cache.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".to_string(),
        sandbox.xdg_config_home().to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_DATA_HOME".to_string(),
        sandbox.xdg_data_home().to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_STATE_HOME".to_string(),
        sandbox.xdg_state_home().to_string_lossy().into_owned(),
    );
    env
}

#[derive(Debug)]
struct Capture {
    bytes: Vec<u8>,
    total_bytes: u64,
    truncated: bool,
}

async fn capture_stream<R>(mut reader: R) -> io::Result<Capture>
where
    R: AsyncRead + Unpin,
{
    let mut capture = Capture {
        bytes: Vec::new(),
        total_bytes: 0,
        truncated: false,
    };
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        capture.total_bytes = capture.total_bytes.saturating_add(read as u64);
        if capture.truncated {
            // Keep draining so the writer is never back-pressured by our cap.
            continue;
        }
        let remaining = STREAM_CAPTURE_LIMIT.saturating_sub(capture.bytes.len());
        if read <= remaining {
            capture.bytes.extend_from_slice(&chunk[..read]);
        } else {
            capture.bytes.extend_from_slice(&chunk[..remaining]);
            apply_truncation_marker(&mut capture.bytes);
            capture.truncated = true;
        }
    }
    Ok(capture)
}

fn apply_truncation_marker(bytes: &mut Vec<u8>) {
    let marker = TRUNCATION_MARKER.as_bytes();
    let keep = STREAM_CAPTURE_LIMIT.saturating_sub(marker.len());
    bytes.truncate(keep);
    bytes.extend_from_slice(marker);
    debug_assert!(bytes.len() <= STREAM_CAPTURE_LIMIT);
}

async fn join_capture(
    mut task: JoinHandle<io::Result<Capture>>,
    stream_name: &'static str,
) -> Result<Capture> {
    match tokio::time::timeout(CAPTURE_DRAIN_TIMEOUT, &mut task).await {
        Ok(joined) => {
            let read_result = joined.with_context(|| format!("join {stream_name} capture task"))?;
            read_result.with_context(|| format!("read child {stream_name}"))
        }
        Err(_) => {
            task.abort();
            bail!("timed out draining child {stream_name} after process-group cleanup")
        }
    }
}

struct FinishedChild {
    status: std::process::ExitStatus,
    timed_out: bool,
    cancelled: bool,
}

enum WaitTrigger {
    Exited(io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

async fn wait_for_child(
    child: &mut Child,
    pid: u32,
    timeout_duration: Duration,
    cancel: Option<CancellationReceiver>,
) -> Result<FinishedChild> {
    let trigger = {
        let wait = child.wait();
        tokio::pin!(wait);
        if let Some(mut receiver) = cancel {
            tokio::select! {
                result = &mut wait => WaitTrigger::Exited(result),
                _ = tokio::time::sleep(timeout_duration) => WaitTrigger::TimedOut,
                _ = cancellation_signalled(&mut receiver) => WaitTrigger::Cancelled,
            }
        } else {
            tokio::select! {
                result = &mut wait => WaitTrigger::Exited(result),
                _ = tokio::time::sleep(timeout_duration) => WaitTrigger::TimedOut,
            }
        }
    };

    match trigger {
        WaitTrigger::Exited(result) => Ok(FinishedChild {
            status: result.context("wait for child process")?,
            timed_out: false,
            cancelled: false,
        }),
        WaitTrigger::TimedOut => {
            let status = terminate_child_process_group(child, pid).await?;
            Ok(FinishedChild {
                status,
                timed_out: true,
                cancelled: false,
            })
        }
        WaitTrigger::Cancelled => {
            let status = terminate_child_process_group(child, pid).await?;
            Ok(FinishedChild {
                status,
                timed_out: false,
                cancelled: true,
            })
        }
    }
}

pub(super) async fn cancellation_signalled(receiver: &mut CancellationReceiver) {
    if *receiver.borrow() {
        return;
    }
    loop {
        if receiver.changed().await.is_err() {
            // A dropped sender is not cancellation. Park forever; the timeout
            // and child-exit branches in the enclosing select remain active.
            std::future::pending::<()>().await;
            unreachable!("pending cancellation future cannot resolve");
        }
        if *receiver.borrow() {
            return;
        }
    }
}

async fn terminate_child_process_group(
    child: &mut Child,
    pid: u32,
) -> Result<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        let _ = signal_process_group(pid, libc::SIGTERM);
    }

    match tokio::time::timeout(TERMINATE_GRACE, child.wait()).await {
        Ok(status) => status.context("wait for child after SIGTERM"),
        Err(_) => {
            #[cfg(unix)]
            {
                let _ = signal_process_group(pid, libc::SIGKILL);
            }
            // Fallback for non-Unix or a process-group edge case. If the
            // child is already gone this error is harmless; `wait` reaps it.
            let _ = child.start_kill();
            child.wait().await.context("wait for child after SIGKILL")
        }
    }
}

async fn cleanup_process_group(pid: u32) {
    #[cfg(unix)]
    {
        if matches!(signal_process_group(pid, libc::SIGTERM), Ok(true)) {
            tokio::time::sleep(CLEANUP_GRACE).await;
            let _ = signal_process_group(pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) -> io::Result<bool> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(false);
    }
    let result = unsafe { libc::kill(-(pid as libc::pid_t), signal) };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn public_excerpt<S: AsRef<str>>(raw: &[u8], secrets: &[S]) -> String {
    let lossy = String::from_utf8_lossy(raw);
    let redacted = redact_text(&lossy, secrets);
    // PLAN §6.5 stores head/tail excerpts of 32 KiB per side. Redact before
    // excerpting so a secret cannot survive split across the excerpt boundary.
    head_tail_excerpt(&redacted, 32)
}

fn validate_artifact_key(key: &str) -> Result<()> {
    ensure!(!key.is_empty(), "artifact key must not be empty");
    ensure!(key.len() <= 160, "artifact key is too long");
    ensure!(
        key != "." && key != "..",
        "artifact key must not be a dot directory"
    );
    ensure!(
        key.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
        "artifact key may only contain ASCII alphanumerics, `.`, `_` and `-`"
    );
    Ok(())
}

async fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent).await?;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options
        .open(path)
        .await
        .with_context(|| format!("open private file {}", path.display()))?;
    file.write_all(bytes)
        .await
        .with_context(|| format!("write private file {}", path.display()))?;
    file.flush()
        .await
        .with_context(|| format!("flush private file {}", path.display()))?;
    drop(file);
    set_mode(path, 0o600)
        .await
        .with_context(|| format!("chmod private file {}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
async fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = tokio::fs::metadata(path).await?.permissions();
    permissions.set_mode(mode);
    tokio::fs::set_permissions(path, permissions).await
}

#[cfg(not(unix))]
async fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Best-effort extraction of a CLI session/thread reference from structured
/// stdout.
///
/// The current parse module intentionally normalizes answers and usage but
/// does not expose session identifiers. This scanner therefore looks only for
/// stable identifier spellings (`session_id`, `sessionID`, `thread_id`, etc.)
/// or an `id` on an event whose type mentions `session`. It never treats a
/// generic item/tool id as a session reference.
pub fn detect_session_ref(stdout: &str) -> Option<String> {
    let values = json_values_from_stdout(stdout);
    for value in &values {
        if let Some(found) = find_known_session_key(value, 0) {
            return Some(found);
        }
    }
    for value in &values {
        if let Some(found) = find_contextual_session_id(value, 0) {
            return Some(found);
        }
    }
    None
}

fn json_values_from_stdout(stdout: &str) -> Vec<Value> {
    let mut values = Vec::new();
    let mut non_empty_lines = 0usize;
    for raw_line in stdout.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        non_empty_lines += 1;
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            if value.is_object() || value.is_array() {
                values.push(value);
            }
        }
    }
    if values.is_empty() && non_empty_lines > 0 {
        if let Ok(value) = serde_json::from_str::<Value>(stdout) {
            if value.is_object() || value.is_array() {
                values.push(value);
            }
        }
    }
    values
}

const SESSION_ID_KEYS: &[&str] = &[
    "session_id",
    "sessionId",
    "sessionID",
    "conversation_id",
    "conversationId",
    "conversationID",
    "thread_id",
    "threadId",
    "threadID",
];

fn find_known_session_key(value: &Value, depth: usize) -> Option<String> {
    if depth > 8 {
        return None;
    }
    match value {
        Value::Object(object) => {
            for key in SESSION_ID_KEYS {
                if let Some(found) = object.get(*key).and_then(non_empty_json_string) {
                    return Some(found);
                }
            }
            object
                .values()
                .find_map(|nested| find_known_session_key(nested, depth + 1))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|nested| find_known_session_key(nested, depth + 1)),
        _ => None,
    }
}

fn find_contextual_session_id(value: &Value, depth: usize) -> Option<String> {
    if depth > 8 {
        return None;
    }
    match value {
        Value::Object(object) => {
            let type_mentions_session = ["type", "kind", "event"].iter().any(|key| {
                object
                    .get(*key)
                    .and_then(Value::as_str)
                    .map(|kind| kind.to_ascii_lowercase().contains("session"))
                    .unwrap_or(false)
            });
            if type_mentions_session {
                for key in ["id", "uuid"] {
                    if let Some(found) = object.get(key).and_then(non_empty_json_string) {
                        return Some(found);
                    }
                }
            }
            for container_key in ["session", "conversation", "thread"] {
                if let Some(container) = object.get(container_key).and_then(Value::as_object) {
                    for key in ["id", "uuid"] {
                        if let Some(found) = container.get(key).and_then(non_empty_json_string) {
                            return Some(found);
                        }
                    }
                }
            }
            object
                .values()
                .find_map(|nested| find_contextual_session_id(nested, depth + 1))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|nested| find_contextual_session_id(nested, depth + 1)),
        _ => None,
    }
}

fn non_empty_json_string(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.len() > 512 {
        None
    } else {
        Some(text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::template::RenderedFile;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn temp_executor() -> (Executor, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let executor = Executor::new(dir.path().join("data"));
        (executor, dir)
    }

    fn rendered(argv: &[&str]) -> RenderedCommand {
        RenderedCommand {
            argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
            ..RenderedCommand::default()
        }
    }

    fn once_request(binary: &str, rendered: RenderedCommand) -> RunOnceRequest {
        RunOnceRequest {
            run_id: 77,
            turn: 1,
            binary_path: PathBuf::from(binary),
            rendered,
            output_format: OutputFormat::PlainText,
            timeout: Duration::from_secs(5),
            cancel: None,
            machine: None,
        }
    }

    fn first_existing(paths: &[&str]) -> PathBuf {
        paths
            .iter()
            .map(PathBuf::from)
            .find(|path| path.exists())
            .unwrap_or_else(|| panic!("none of these test binaries exists: {paths:?}"))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolates_environment_and_writes_rendered_files() {
        let (executor, _dir) = temp_executor();
        let host_key = "TSV_EXECUTOR_HOST_MARKER";
        std::env::set_var(host_key, "host-marker-value");

        let script = r#"printf 'home=%s\n' "$HOME"
printf 'tmp=%s\n' "$TMPDIR"
printf 'cache=%s\n' "$XDG_CACHE_HOME"
printf 'config=%s\n' "$XDG_CONFIG_HOME"
printf 'path=%s\n' "$PATH"
printf 'marker=%s\n' "${TSV_EXECUTOR_HOST_MARKER:-unset}"
printf 'custom=%s\n' "${CUSTOM_TEMPLATE:-unset}"
printf 'pwd='; pwd
printf 'file='; cat ./validator-secret.txt
"#;
        let mut command = rendered(&["-c", script]);
        command
            .env
            .push(("CUSTOM_TEMPLATE".to_string(), "injected".to_string()));
        command
            .env
            .push(("HOME".to_string(), "/must/not/win".to_string()));
        command.files = vec![
            RenderedFile {
                base: FileBase::Home,
                path: PathBuf::from(".config/example/config.toml"),
                content: "home-config".to_string(),
            },
            RenderedFile {
                base: FileBase::Workdir,
                path: PathBuf::from("validator-secret.txt"),
                content: "TSV-test-file".to_string(),
            },
        ];

        let outcome = executor
            .run_once(once_request("/bin/sh", command))
            .await
            .unwrap();
        std::env::remove_var(host_key);

        assert_eq!(
            outcome.exit_code,
            Some(0),
            "stderr: {}",
            outcome.stderr_text()
        );
        let stdout = outcome.stdout_text();
        assert!(stdout.contains(&format!("home={}\n", outcome.sandbox.home.display())));
        assert!(stdout.contains(&format!("tmp={}\n", outcome.sandbox.tmp.display())));
        assert!(stdout.contains(&format!("cache={}\n", outcome.sandbox.cache.display())));
        assert!(stdout.contains(&format!(
            "config={}\n",
            outcome.sandbox.xdg_config_home().display()
        )));
        assert!(stdout.contains(&format!("path={FIXED_PATH}\n")));
        assert!(stdout.contains("marker=unset\n"), "stdout: {stdout:?}");
        assert!(!stdout.contains("host-marker-value"));
        assert!(stdout.contains("custom=injected\n"));
        assert!(stdout.contains(&format!("pwd={}\n", outcome.sandbox.work.display())));
        assert!(stdout.ends_with("file=TSV-test-file\n") || stdout.ends_with("file=TSV-test-file"));
        assert!(outcome
            .sandbox
            .home
            .join(".config/example/config.toml")
            .is_file());

        let root_mode = std::fs::metadata(&outcome.sandbox.root)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(root_mode, 0o700);
        let file_mode = std::fs::metadata(outcome.sandbox.work.join("validator-secret.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let (executor, _dir) = temp_executor();
        let script = "sleep 30 & echo $! > \"$TMPDIR/child.pid\"; wait";
        let mut request = once_request("/bin/sh", rendered(&["-c", script]));
        request.run_id = 78;
        request.timeout = Duration::from_millis(300);

        let outcome = executor.run_once(request).await.unwrap();
        assert!(outcome.timed_out);
        assert!(!outcome.cancelled);
        assert!(outcome.duration_ms < 10_000);

        let pid_text = std::fs::read_to_string(outcome.sandbox.tmp.join("child.pid")).unwrap();
        let child_pid: u32 = pid_text.trim().parse().unwrap();
        for _ in 0..30 {
            if !process_exists(child_pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !process_exists(child_pid),
            "sleep child survived process-group kill"
        );
    }

    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if result == 0 {
            return true;
        }
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_uses_the_same_process_group_termination_path() {
        let (executor, _dir) = temp_executor();
        let (tx, rx) = watch::channel(false);
        let mut request = once_request("/bin/sh", rendered(&["-c", "sleep 30"]));
        request.run_id = 79;
        request.cancel = Some(rx);

        let runner = executor.clone();
        let handle = tokio::spawn(async move { runner.run_once(request).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(120)).await;
        tx.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();

        assert!(outcome.cancelled);
        assert!(!outcome.timed_out);
        assert!(outcome.duration_ms < 5_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdout_capture_is_bounded_and_marked() {
        let (executor, _dir) = temp_executor();
        let head = first_existing(&["/usr/bin/head", "/bin/head"]);
        let mut request = once_request(
            head.to_str().unwrap(),
            rendered(&["-c", "3145728", "/dev/zero"]),
        );
        request.run_id = 80;
        request.output_format = OutputFormat::GenericJson;

        let outcome = executor.run_once(request).await.unwrap();
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.stdout_truncated);
        assert!(!outcome.stderr_truncated);
        assert!(outcome.stdout_raw.len() <= STREAM_CAPTURE_LIMIT);
        assert!(outcome.stdout_raw.ends_with(TRUNCATION_MARKER.as_bytes()));
        assert!(outcome.stdout_total_bytes >= 3 * 1024 * 1024);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parses_usage_and_extracts_session_reference() {
        let (executor, _dir) = temp_executor();
        let jsonl = concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"session-abc\"}\n",
            "{\"type\":\"step_finish\",\"part\":{\"type\":\"step-finish\",\"reason\":\"stop\",\"tokens\":{\"input\":11,\"output\":4}}}\n"
        );
        let mut command = rendered(&["output.jsonl"]);
        command.files = vec![RenderedFile {
            base: FileBase::Workdir,
            path: PathBuf::from("output.jsonl"),
            content: jsonl.to_string(),
        }];
        let mut request = once_request("/bin/cat", command);
        request.run_id = 81;
        request.output_format = OutputFormat::GenericJson;

        let outcome = executor.run_once(request).await.unwrap();
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.session_ref.as_deref(), Some("session-abc"));
        assert_eq!(outcome.usage.and_then(|usage| usage.input_tokens), Some(11));
        assert_eq!(outcome.usage.and_then(|usage| usage.output_tokens), Some(4));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scenario_runs_continue_template_in_the_shared_sandbox() {
        let (executor, _dir) = temp_executor();
        let templates = CommandTemplates {
            args: "-c\n\"printf first >> $HOME/turns\"\n".to_string(),
            continue_args: "-c\n\"printf second >> $HOME/turns\"\n".to_string(),
            env: String::new(),
            files: String::new(),
        };
        let request = ScenarioRunRequest {
            attempt_id: uuid::Uuid::new_v4(),
            limited_until: Default::default(),
            tap_turn: std::sync::Arc::new(1.into()),
            run_id: 82,
            scenario: Scenario::MultiTurn,
            binary_path: PathBuf::from("/bin/sh"),
            templates,
            context: TemplateContext {
                prompt: "first prompt".to_string(),
                ..TemplateContext::default()
            },
            turn2_prompt: Some("second prompt".to_string()),
            output_format: OutputFormat::PlainText,
            timeout: Duration::from_secs(5),
            cancel: None,
            machine: None,
        };

        let run = executor.run_scenario(request).await.unwrap();
        assert_eq!(run.turn2_disposition, Turn2Disposition::Ran);
        assert_eq!(run.turn1.turn, 1);
        assert_eq!(run.turn2.as_ref().unwrap().turn, 2);
        assert_eq!(run.turn1.sandbox, run.turn2.as_ref().unwrap().sandbox);
        assert!(run.turn1.argv[1].contains("first"));
        assert!(run.turn2.as_ref().unwrap().argv[1].contains("second"));
        let turns = std::fs::read_to_string(run.turn1.sandbox.home.join("turns")).unwrap();
        assert_eq!(turns, "firstsecond");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn artifacts_keep_raw_private_and_redact_public_output() {
        let (executor, _dir) = temp_executor();
        let secret = "tsv-test-secret-abcdef";
        let script = format!("printf '%s' '{secret}'; printf '%s' '{secret}' >&2");
        let mut request = once_request("/bin/sh", rendered(&["-c", &script]));
        request.run_id = 83;
        let outcome = executor.run_once(request).await.unwrap();
        assert_eq!(outcome.exit_code, Some(0));

        let persisted = executor
            .persist_artifacts(
                ArtifactInput {
                    run_id: 83,
                    artifact_key: "multi-turn1",
                    binary_path: Path::new("/bin/sh"),
                    outcome: &outcome,
                },
                &[secret],
            )
            .await
            .unwrap();

        let raw_stdout = std::fs::read_to_string(&persisted.stdout_raw).unwrap();
        assert!(raw_stdout.contains(secret));
        let public_stdout = std::fs::read_to_string(&persisted.stdout_public_excerpt).unwrap();
        let public_stderr = std::fs::read_to_string(&persisted.stderr_public_excerpt).unwrap();
        let public_command = std::fs::read_to_string(&persisted.command_public).unwrap();
        assert_eq!(public_stdout, "***");
        assert_eq!(public_stderr, "***");
        assert!(!public_command.contains(secret));
        assert!(public_command.contains("/bin/sh"));
        assert!(public_command.contains("***"));

        for path in [
            &persisted.stdout_raw,
            &persisted.stderr_raw,
            &persisted.command_public,
            &persisted.stdout_public_excerpt,
            &persisted.stderr_public_excerpt,
        ] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} mode", path.display());
        }
    }

    #[test]
    fn session_reference_detection_covers_common_agent_shapes() {
        assert_eq!(
            detect_session_ref(
                "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"claude-session\"}\n"
            ),
            Some("claude-session".to_string())
        );
        assert_eq!(
            detect_session_ref("{\"type\":\"thread.started\",\"thread_id\":\"codex-thread\"}\n"),
            Some("codex-thread".to_string())
        );
        assert_eq!(
            detect_session_ref("{\"type\":\"session\",\"version\":3,\"id\":\"pi-session\"}\n"),
            Some("pi-session".to_string())
        );
        assert_eq!(
            detect_session_ref("{\"type\":\"item.completed\",\"item\":{\"id\":\"toolu_1\"}}\n"),
            None
        );
    }
}
