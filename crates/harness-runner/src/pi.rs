//! Pi / Kimi-for-Coding provider — a session-aware [`PromptAgent`] that shells
//! out to the **`omp`** CLI (the `oh-my-pi` fork) in headless JSON mode.
//!
//! Invocation: `omp -p "<prompt>" --mode json --model <provider/model>` (+
//! `--resume <id>` to continue a session). `omp` emits **newline-delimited JSON**
//! events (camelCase keys, discriminated on `type`): a `session` header line
//! (its `id` is what we thread for `context: shared`), `message_end` events whose
//! `message.content[]` carries the assistant text, and a final `agent_end` whose
//! `telemetry.usage` gives full token fidelity incl. cache (PLAN §7.3/§10.1).
//!
//! Models are namespaced `kimi-code/*` (e.g. `kimi-code/kimi-k2.6`) or
//! `openai-codex/*` (e.g. `openai-codex/gpt-5.5` for the
//! ChatGPT-subscription path); auth for the Kimi-for-Coding subscription is the
//! `kimi-coding` provider — `KIMI_API_KEY` or a `~/.pi/agent/auth.json` from
//! `omp /login`. `MOONSHOT_API_KEY` covers the per-token Moonshot API
//! (`moonshotai/*`).
//! The server materializes these from the credential store before a run; we
//! don't manage them here.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_dag::{Activity, ProgressSink, Usage};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::{AgentError, PromptAgent, PromptRequest, PromptResult};

/// Embedded omp hook extension source, materialized to a temp dir at runtime.
const OMP_HOOK_EXTENSION_TS: &str = include_str!("../extensions/harness-hooks/index.ts");
const OMP_HOOK_EXTENSION_PKG: &str = include_str!("../extensions/harness-hooks/package.json");

/// Default model when a `pi` node declares no `model` (or only a bare name).
const DEFAULT_MODEL: &str = "kimi-code/kimi-for-coding";

/// Model-namespace prefix for `omp --model provider/model` (bare model names are
/// prefixed with this). Note: the *auth* provider is `kimi-coding`, but models
/// are addressed under `kimi-code/`.
const KIMI_PREFIX: &str = "kimi-code/";
/// Idle (no-output) watchdog: if `omp` emits no stdout line for this long, the
/// call is treated as stalled (e.g. an LLM connection died with no read timeout
/// on omp's side) and killed. Overridable via `OMP_IDLE_TIMEOUT_SECS`.
///
/// This is **activity-based**, not wall-clock: a step that keeps producing
/// output is never stopped, however long it runs — so big tasks are safe. The
/// default (15 min) sits comfortably above a silent in-tool gap (e.g. a long
/// `cargo build`) while still bounding a true silent hang. There is **no**
/// wall-clock cap by default; set `OMP_TIMEOUT_SECS` to add a hard ceiling.
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 900;

/// Grace period for the stderr reader to reach EOF once we're done with the
/// child. Bounded, and the collected bytes are read from the shared buffer
/// rather than from the reader's result: `omp` spawns tools (`cargo`, `gh`, …)
/// that inherit its stderr, so a surviving grandchild can hold the pipe open
/// indefinitely after `omp` itself is gone. Waiting for EOF would then either
/// hang or throw away the very output we killed it to read.
const STDERR_DRAIN_SECS: u64 = 2;

/// How much of a killed child's stderr to carry into a log line / error.
const STDERR_TAIL_BYTES: usize = 2000;

/// Outcome of one `omp` invocation that didn't error outright.
enum Attempt {
    /// The process closed stdout and exited; carries streamed stdout + stderr.
    Done {
        /// Buffered stdout with the high-volume `message_update` deltas dropped
        /// (see [`PiAgent::run_attempt`]).
        stdout: String,
        stderr: String,
        status: std::process::ExitStatus,
        /// Count of each top-level event `type` seen (incl. dropped deltas), for
        /// diagnosing "completed but empty" failures.
        event_types: BTreeMap<String, u64>,
        /// The most recent `message_update` line (verbatim), kept so the final
        /// assistant text can be recovered if no `message_end`/`agent_end` lands.
        last_update: Option<String>,
    },
    /// No output for the idle window — killed as stalled (retryable once).
    Stalled {
        /// Whatever the killed process wrote to stderr. A stall produces no
        /// stdout by definition, so this is the *only* evidence of why it went
        /// quiet (an auth refusal, a network error, a lock it was waiting on).
        /// Dropping it is how a 30-minute hang ends up with no explanation.
        stderr: String,
    },
}

/// Everything the child has written to stderr so far, without risking a hang.
///
/// Gives the reader [`STDERR_DRAIN_SECS`] to reach EOF, then stops it and
/// returns what landed in `buf` regardless. Decoding happens here, over the
/// whole buffer, so a read that split a multi-byte char can't mangle it.
async fn take_stderr(
    mut task: tokio::task::JoinHandle<()>,
    buf: &Mutex<Vec<u8>>,
    grace: Duration,
) -> String {
    let _ = tokio::time::timeout(grace, &mut task).await;
    task.abort();
    let bytes = buf.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The last [`STDERR_TAIL_BYTES`] of `stderr`, or `None` when it's blank.
///
/// Tailed rather than dumped: a stalled `omp` may have written a great deal
/// before going quiet, and the explanation is almost always the last thing it
/// said. Truncation is marked and respects char boundaries.
fn stderr_tail(stderr: &str) -> Option<String> {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= STDERR_TAIL_BYTES {
        return Some(trimmed.to_string());
    }
    let mut start = trimmed.len() - STDERR_TAIL_BYTES;
    while !trimmed.is_char_boundary(start) {
        start += 1;
    }
    Some(format!("…{}", &trimmed[start..]))
}

/// A [`PromptAgent`] backed by the `omp` CLI. Selected for `provider: pi`.
pub struct PiAgent {
    cli_path: PathBuf,
    default_model: String,
    /// Optional wall-clock hard ceiling on a single call. `None` (default) means
    /// no wall-clock cap — only the activity-based idle watchdog applies, so a
    /// long *active* step is never stopped. Set via `OMP_TIMEOUT_SECS`.
    timeout: Option<Duration>,
    idle_timeout: Duration,
    /// Optional `omp` plugin dirs (e.g. pi-web-access), loaded via `--plugin-dir`.
    plugin_dirs: Vec<String>,
    /// How long to wait before each retry of a run that never reached the
    /// model (see [`never_reached_model`]); one entry per retry.
    empty_retry_delays: Vec<Duration>,
}

/// Waits before retrying a run that never reached the model: two retries,
/// spread out, since what causes it (a provider blip, a dropped connection
/// before the first token) usually passes within a few minutes.
const EMPTY_RETRY_DELAYS_SECS: [u64; 2] = [30, 120];

impl Default for PiAgent {
    fn default() -> Self {
        Self::from_env()
    }
}

impl PiAgent {
    /// Build from the environment: `OMP_CLI`/`OMP_PATH` overrides the binary
    /// (default `omp`). `OMP_IDLE_TIMEOUT_SECS` tunes the idle (stall) watchdog;
    /// `OMP_TIMEOUT_SECS`, if set, adds an optional wall-clock hard ceiling
    /// (default: none — long active steps run uncapped).
    pub fn from_env() -> Self {
        let cli_path = std::env::var_os("OMP_CLI")
            .or_else(|| std::env::var_os("OMP_PATH"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("omp"));
        let secs = |key: &str| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_secs)
        };
        let timeout = secs("OMP_TIMEOUT_SECS"); // None = no wall-clock cap
        let idle_timeout =
            secs("OMP_IDLE_TIMEOUT_SECS").unwrap_or(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS));
        Self {
            cli_path,
            default_model: DEFAULT_MODEL.to_string(),
            timeout,
            idle_timeout,
            plugin_dirs: std::env::var("OMP_PLUGIN_DIRS")
                .ok()
                .map(|d| {
                    d.split(':')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
            empty_retry_delays: EMPTY_RETRY_DELAYS_SECS
                .iter()
                .map(|s| Duration::from_secs(*s))
                .collect(),
        }
    }

    /// Resolve a node's `model` to an `omp --model provider/model` value:
    /// pass through anything already provider-qualified, prefix a bare Kimi
    /// model name, and fall back to the default.
    fn resolve_model(&self, model: Option<&str>) -> String {
        match model.map(str::trim) {
            // An empty model is "not set" (a hand-edited `model: ""`), not a
            // Kimi model named "" — which reached omp as `kimi-code/`.
            None | Some("") => self.default_model.clone(),
            Some(m) if m.contains('/') => m.to_string(),
            Some(m) => format!("{KIMI_PREFIX}{m}"),
        }
    }

    fn build_args(&self, prompt: &str, model: &str, session: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "-p".to_string(),
            prompt.to_string(),
            "--mode".to_string(),
            "json".to_string(),
            "--model".to_string(),
            model.to_string(),
        ];
        for dir in &self.plugin_dirs {
            args.push("--plugin-dir".to_string());
            args.push(dir.clone());
        }
        if let Some(id) = session {
            args.push("--resume".to_string());
            args.push(id.to_string());
        }
        args
    }
}

/// A step's effort as omp's `--thinking` level. omp's levels include every
/// one a workflow may set (`low`…`max`, checked at parse time), so the value
/// passes through unchanged — as the chat path already passes it.
fn thinking_args(effort: Option<&str>) -> Vec<String> {
    match effort.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => vec!["--thinking".to_string(), e.to_string()],
        None => Vec::new(),
    }
}

/// Where a repo keeps its skills: `.agents/skills` for most agents, and
/// `.claude/skills` for Claude Code (often symlinks into the first, which omp
/// loads only once).
const REPO_SKILL_DIRS: &[&str] = &[".agents/skills", ".claude/skills"];

/// Each repo's skill folders, for a multi-repo run; empty otherwise.
///
/// omp looks for project skills in its working directory and the folders
/// above it, never below. A multi-repo run starts it in the container that
/// holds one checkout per repo, so every repo's own skills went unseen: a
/// frontend's `verify-web-changes`, written for exactly the browser trouble
/// its pi steps kept hitting, was never offered to them. A single-repo run
/// starts omp in the repo itself, where it finds them unaided.
fn repo_skill_dirs(cwd: &Path, env: &HashMap<String, String>) -> Vec<String> {
    let Some(raw) = env.get("HARNESS_REPOS").filter(|v| !v.trim().is_empty()) else {
        return Vec::new();
    };
    let Ok(repos) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        return Vec::new();
    };
    repos
        .iter()
        .filter_map(|r| r.get("folder").and_then(|f| f.as_str()))
        .flat_map(|folder| {
            REPO_SKILL_DIRS
                .iter()
                .map(move |sub| cwd.join(folder).join(sub))
        })
        .filter(|dir| dir.is_dir())
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect()
}

/// The `--config` overlay every step's omp gets.
///
/// `mcp.shared: false` keeps a step's MCP servers inside its own omp. Shared
/// (omp 19's default), they would run in the omp daemon and outlive the step
/// by `mcp.idleStopMinutes`, holding the daemon open with them. Each repo's
/// skill folders ride along in a multi-repo run ([`repo_skill_dirs`]).
fn omp_config_overlay(cwd: &Path, env: &HashMap<String, String>) -> String {
    let mut overlay = serde_json::json!({ "mcp": { "shared": false } });
    let dirs = repo_skill_dirs(cwd, env);
    if !dirs.is_empty() {
        overlay["skills"] = serde_json::json!({ "customDirectories": dirs });
    }
    serde_yaml::to_string(&overlay).unwrap_or_default()
}

/// Environment variable naming the folder omp 19 keeps its daemon in.
const OMP_DAEMON_DIR_ENV: &str = "OMP_DAEMON_DIR";

/// A private folder for the omp daemon of one step or chat turn.
///
/// From 19.0 omp runs a per-user background daemon (bash services, MCP
/// servers, LSP) that every omp process on the machine shares. It starts
/// detached from whichever process needed it first, so it keeps that
/// process's environment and, under Landlock, its write rules for the whole
/// of its life. Shared across steps, a daemon started by one run's step would
/// carry that run's credentials into another's and refuse writes to the other
/// run's workspace. One folder per process gives each its own daemon, which
/// exits a few seconds after its omp does (`OMP_DAEMON_IDLE_GRACE_MS`, 3 s by
/// default). Temp is writable under the step's confinement, and short enough
/// for a Unix socket path.
pub(crate) fn private_daemon_dir() -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix("omp-d-").tempdir()
}

#[async_trait]
impl PromptAgent for PiAgent {
    async fn run(&self, req: PromptRequest) -> Result<PromptResult, AgentError> {
        let model = self.resolve_model(req.model.as_deref());
        let mut args = self.build_args(&req.prompt, &model, req.session.as_deref());
        args.extend(thinking_args(req.effort.as_deref()));

        // External MCP servers the step asked for: omp reads them from
        // `<cwd>/.omp/mcp.json`, kept out of git and removed after the step.
        let _mcp_file = match req.mcp_config.as_ref() {
            Some(cfg) => match crate::mcp_servers::place_omp_config(&req.cwd, cfg) {
                Ok(Some(file)) => Some(file),
                Ok(None) => {
                    tracing::warn!(
                        "pi: {} already has .omp/mcp.json; running this step without its \
                         requested MCP servers rather than rewriting the project's file",
                        req.cwd.display()
                    );
                    None
                }
                Err(e) => {
                    tracing::warn!("pi: could not attach MCP servers: {e}");
                    None
                }
            },
            None => None,
        };

        // The extension also carries the loop guard, so it is loaded for every
        // step that can reach it, not only one that declares hooks.
        let _hooks_dir = if req.hooks.is_some() || crate::hooks::loop_guard_reachable(&req.env_vars)
        {
            let dir = tempfile::Builder::new()
                .prefix("harness-omp-hooks-")
                .tempdir()
                .map_err(|e| AgentError(e.to_string()))?;
            std::fs::write(dir.path().join("index.ts"), OMP_HOOK_EXTENSION_TS)
                .map_err(|e| AgentError(e.to_string()))?;
            std::fs::write(dir.path().join("package.json"), OMP_HOOK_EXTENSION_PKG)
                .map_err(|e| AgentError(e.to_string()))?;
            args.push("--plugin-dir".to_string());
            args.push(dir.path().to_string_lossy().into_owned());
            Some(dir)
        } else {
            None
        };

        let overlay_dir = tempfile::Builder::new()
            .prefix("harness-omp-config-")
            .tempdir()
            .map_err(|e| AgentError(e.to_string()))?;
        let overlay_file = overlay_dir.path().join("config.yml");
        std::fs::write(&overlay_file, omp_config_overlay(&req.cwd, &req.env_vars))
            .map_err(|e| AgentError(e.to_string()))?;
        args.push("--config".to_string());
        args.push(overlay_file.to_string_lossy().into_owned());

        let daemon_dir = private_daemon_dir().map_err(|e| AgentError(e.to_string()))?;

        let mut env_vars = req.env_vars.clone();
        if let Some(hooks) = req.hooks.as_ref() {
            env_vars.insert("HARNESS_HOOKS".into(), crate::hooks::omp_hooks_env(hooks));
        }
        env_vars.insert(
            OMP_DAEMON_DIR_ENV.into(),
            daemon_dir.path().to_string_lossy().into_owned(),
        );

        // Retries of a run that never reached the model, so far.
        let mut empty_round = 0usize;
        'empty: loop {
            // One automatic retry, but ONLY on a stall (a transient dropped LLM
            // connection that omp doesn't time out). A clean non-zero exit (e.g.
            // tests failed) is deterministic — never retried. Capped at 1 → no loop.
            let mut attempt = 0u32;
            let output = loop {
                match self
                    .run_attempt(&args, &req.cwd, &env_vars, req.progress.as_ref())
                    .await?
                {
                    Attempt::Done {
                        stdout,
                        stderr,
                        status,
                        event_types,
                        last_update,
                    } => break (stdout, stderr, status, event_types, last_update),
                    Attempt::Stalled { stderr } => {
                        let secs = self.idle_timeout.as_secs();
                        let why = stderr_tail(&stderr)
                            .map(|s| format!("; stderr: {s}"))
                            .unwrap_or_default();
                        if attempt == 0 {
                            attempt += 1;
                            tracing::warn!(
                                "omp produced no output for {secs}s — stalled; retrying once{why}"
                            );
                            // Also say so in the live feed. A stalled node is
                            // otherwise indistinguishable from a working one, and
                            // an operator watching a node sit silent for 15 minutes
                            // reasonably concludes the run is wedged and cancels it
                            // — losing the diagnosis along with the run.
                            if let Some(sink) = req.progress.as_ref() {
                                sink.report(Activity::text(format!(
                                    "omp produced no output for {secs}s — restarting it (attempt 2 of 2)"
                                )));
                            }
                            continue;
                        }
                        return Err(AgentError(format!(
                            "omp stalled (no output for {secs}s) and again after one retry{why}"
                        )));
                    }
                }
            };
            let (stdout, stderr, status, event_types, last_update) = output;
            let mut parsed = parse_omp_stream(&stdout);

            // Fallback: some omp endings stream the final assistant message only as
            // `message_update` deltas and exit without a terminal `message_end` /
            // `agent_end`. Those deltas aren't buffered (too voluminous), so recover
            // the text from the last streamed partial rather than discarding a run
            // that actually completed. Only when nothing else was parsed, so a normal
            // run is unaffected.
            if parsed.text.is_empty() {
                if let Some(text) = last_update.as_deref().and_then(parse_update_text) {
                    parsed.text = text;
                }
            }

            let saw_end = parsed.saw_end;
            let success = omp_run_succeeded(status.success(), &parsed);
            // A run that never reached the model (no text, no tokens either way)
            // says nothing about the step: the provider call didn't happen. Try it
            // again a little later rather than failing the run and every step
            // after it. Anything else that failed is reported as before.
            if !success && never_reached_model(&parsed) {
                if let Some(delay) = self.empty_retry_delays.get(empty_round).copied() {
                    empty_round += 1;
                    let total = self.empty_retry_delays.len() + 1;
                    tracing::warn!(
                        "omp ended without reaching the model (no text, 0 tokens); retrying in {}s \
                         (attempt {} of {total})",
                        delay.as_secs(),
                        empty_round + 1
                    );
                    if let Some(sink) = req.progress.as_ref() {
                        sink.report(Activity::text(format!(
                            "The model returned nothing (0 tokens) — trying again in {}s (attempt {} of {total})",
                            delay.as_secs(),
                            empty_round + 1
                        )));
                    }
                    tokio::time::sleep(delay).await;
                    continue 'empty;
                }
            }
            if !success {
                let tail: String = stderr
                    .trim()
                    .chars()
                    .rev()
                    .take(500)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                let events = event_types
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                // stdout is otherwise discarded on this path; log its tail + the
                // event histogram so a "completed but empty" failure is diagnosable.
                let stdout_tail: String = stdout
                    .chars()
                    .rev()
                    .take(800)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                // Tokens are in the message because their absence is diagnostic: a
                // run reporting 0/0 never reached the model, which points at the
                // environment (credentials, quota, the CLI itself) rather than at
                // the prompt or the repo.
                let tokens = format!(
                    "{}/{}",
                    parsed.usage.input.unwrap_or(0),
                    parsed.usage.output.unwrap_or(0)
                );
                tracing::warn!(
                    "omp run did not complete (exit={:?}, saw_end={saw_end}, text={}B, tokens in/out={tokens}); events: [{events}]; stdout tail: {stdout_tail}",
                    status.code(),
                    parsed.text.len()
                );
                return Err(AgentError(format!(
                    "omp run did not complete (exit={:?}, saw_end={saw_end}, text={}B, tokens in/out={tokens}; events: [{events}]): {tail}",
                    status.code(),
                    parsed.text.len()
                )));
            }

            return Ok(PromptResult {
                text: parsed.text,
                session: parsed.session.or(req.session),
                usage: parsed.usage,
                success: true,
            });
        }
    }
}

impl PiAgent {
    /// Run `omp` once, streaming stdout so an **idle watchdog** can kill a
    /// *stalled* call (no output for `idle_timeout`) without ever stopping a
    /// long but actively-producing step. Spawn failures / the optional
    /// wall-clock cap / read errors are returned as `Err` (not retried); a stall
    /// returns `Attempt::Stalled` (retried once by `run`).
    async fn run_attempt(
        &self,
        args: &[String],
        cwd: &Path,
        env_vars: &HashMap<String, String>,
        progress: Option<&ProgressSink>,
    ) -> Result<Attempt, AgentError> {
        let mut cmd = Command::new(&self.cli_path);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Never let the agent (or any tool it spawns, e.g. `cargo test`) inherit
        // the control plane's DB URL / secrets.
        harness_agents::strip_inherited_secrets(&mut cmd);
        harness_agents::restore_own_keys(&mut cmd, &["MOONSHOT_API_KEY"]);
        cmd.envs(env_vars);
        // Its own process group, so the guard below can stop the tools omp
        // starts (`cargo`, `gh`, …) along with omp itself.
        #[cfg(unix)]
        harness_agents::set_process_group(&mut cmd);

        // It and its tools may write only where a step may: not over a shared
        // toolchain, which is how an agent once started a fork bomb.
        #[cfg(unix)]
        harness_agents::confine_writes_with(&mut cmd, cwd, env_vars);

        let mut child = cmd.spawn().map_err(|e| {
            AgentError(format!(
                "failed to spawn `{}` (is the omp CLI installed / on PATH?): {e}",
                self.cli_path.display()
            ))
        })?;
        // Every way out of this attempt, a cancel, the idle watchdog and the
        // wall-clock cap included, takes omp's tools down with omp.
        let _group = harness_agents::ProcessGroupGuard::new(&child);

        // Drain stderr concurrently so a full stderr pipe can't deadlock stdout,
        // accumulating into a buffer the other paths can read *without* waiting
        // for EOF (see [`take_stderr`]). Raw bytes: decoding is deferred so a
        // read landing mid-character can't corrupt it.
        let stderr_pipe = child.stderr.take();
        let stderr_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_sink = Arc::clone(&stderr_buf);
        let stderr_task = tokio::spawn(async move {
            let Some(mut pipe) = stderr_pipe else { return };
            let mut chunk = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut chunk).await {
                if n == 0 {
                    break; // EOF: every writer has closed the pipe
                }
                stderr_sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(&chunk[..n]);
            }
        });

        let stdout = child.stdout.take().expect("stdout piped");
        let mut lines = BufReader::new(stdout).lines();
        let mut acc = String::new();
        // Live activity feed: emit structured activities (tool calls, results,
        // text) to the progress sink. Deduped against the immediately-preceding
        // activity (omp re-emits the same line as it ticks); no time throttle,
        // since these come from completed messages (`message_end`), not per-token
        // deltas, so they're sparse enough to forward each. No-op when `progress`
        // is None.
        let mut last_emitted: Option<Activity> = None;
        // Per-type event counts (incl. dropped deltas) + the latest streaming
        // delta, for diagnostics and the empty-result fallback in `run`.
        let mut event_types: BTreeMap<String, u64> = BTreeMap::new();
        let mut last_update: Option<String> = None;

        // Optional wall-clock ceiling. When unset, this future is `pending` —
        // it never fires, so only the idle watchdog can stop the call.
        let cap = self.timeout;
        let overall = async move {
            match cap {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(overall);
        loop {
            let idle = tokio::time::sleep(self.idle_timeout);
            tokio::select! {
                read = lines.next_line() => match read {
                    Ok(Some(line)) => {
                        // Live activity feed: derive structured activities from
                        // completed messages only — the high-volume
                        // `message_update` deltas are partial and would spam the
                        // feed. Dedup consecutive identical activities.
                        if let Some(sink) = progress {
                            if event_type(&line) != Some("message_update") {
                                for activity in activities_from_line(&line) {
                                    if last_emitted.as_ref() != Some(&activity) {
                                        sink.report(activity.clone());
                                        last_emitted = Some(activity);
                                    }
                                }
                            }
                        }
                        // Count the event type, then buffer everything EXCEPT the
                        // high-volume `message_update` deltas (each re-embeds the
                        // full partial message + an ~8KB signature per token). The
                        // parser only needs `message_end`/`agent_end`; keep just
                        // the latest delta for the empty-result fallback in `run`.
                        let is_update = {
                            let ty = event_type(&line);
                            if let Some(t) = ty {
                                *event_types.entry(t.to_string()).or_insert(0) += 1;
                            }
                            ty == Some("message_update")
                        };
                        if is_update {
                            last_update = Some(line);
                        } else {
                            acc.push_str(&line);
                            acc.push('\n');
                        }
                    }
                    Ok(None) => break, // stdout closed → process is finishing
                    Err(e) => {
                        let _ = child.start_kill();
                        return Err(AgentError(format!("omp stdout read error: {e}")));
                    }
                },
                _ = &mut overall => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    let secs = self.timeout.map(|d| d.as_secs()).unwrap_or(0);
                    let tail = take_stderr(
                        stderr_task,
                        &stderr_buf,
                        Duration::from_secs(STDERR_DRAIN_SECS),
                    )
                    .await;
                    let why = stderr_tail(&tail)
                        .map(|s| format!("; stderr: {s}"))
                        .unwrap_or_default();
                    return Err(AgentError(format!(
                        "omp exceeded the wall-clock cap ({secs}s, OMP_TIMEOUT_SECS){why}"
                    )));
                }
                _ = idle => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    // Keep stderr: the process wrote no stdout (that's what a
                    // stall *is*), so this is the only account of what it was
                    // stuck on.
                    let stderr = take_stderr(
                        stderr_task,
                        &stderr_buf,
                        Duration::from_secs(STDERR_DRAIN_SECS),
                    )
                    .await;
                    return Ok(Attempt::Stalled { stderr });
                }
            }
        }

        let status = child
            .wait()
            .await
            .map_err(|e| AgentError(format!("omp wait failed: {e}")))?;
        let stderr = take_stderr(
            stderr_task,
            &stderr_buf,
            Duration::from_secs(STDERR_DRAIN_SECS),
        )
        .await;
        Ok(Attempt::Done {
            stdout: acc,
            stderr,
            status,
            event_types,
            last_update,
        })
    }
}

/// Whether an `omp` invocation counts as a completed run.
///
/// An assistant message is the primary signal. `agent_end` alone still excuses
/// an empty final message — omp's terminal-event schema drifts by version, and
/// hard-requiring text once failed runs that had genuinely completed — but only
/// when the usage counters show a model was actually invoked.
///
/// That last clause is the whole point. In production every `pi` node started
/// returning in about four seconds with no text, no `agent_end`-worthy content
/// and **zero tokens in either direction**: omp was exiting 0 without ever
/// reaching the model. `agent_end || !text.is_empty()` called that a success, so
/// the stderr tail — the only record of what omp had objected to — was thrown
/// away, and the empty output flowed downstream, where a validation gate read it
/// as "not a pass" and cancelled a run whose work was sound. A run that spent no
/// tokens did nothing, whatever events it emitted on the way out.
/// Whether an omp run ended without the model ever answering: no text and no
/// tokens spent either way. That is the provider call not happening (a blip,
/// a connection dropped before the first token), not the step failing, so it
/// is worth trying again.
fn never_reached_model(parsed: &ParsedOmp) -> bool {
    parsed.text.is_empty()
        && parsed.usage.input.unwrap_or(0) == 0
        && parsed.usage.output.unwrap_or(0) == 0
}

fn omp_run_succeeded(exited_cleanly: bool, parsed: &ParsedOmp) -> bool {
    let spent_tokens = parsed.usage.input.unwrap_or(0) > 0 || parsed.usage.output.unwrap_or(0) > 0;
    exited_cleanly && (!parsed.text.is_empty() || (parsed.saw_end && spent_tokens))
}

/// The distilled result of an `omp --mode json` stream.
#[derive(Debug, Default, PartialEq)]
pub struct ParsedOmp {
    pub text: String,
    pub session: Option<String>,
    pub usage: Usage,
    pub cost_usd: Option<f64>,
    /// Whether an `agent_end` event was seen (the run completed).
    pub saw_end: bool,
}

/// Parse `omp`'s newline-delimited JSON event stream into a [`ParsedOmp`].
/// Tolerant by design: unknown event types and malformed lines are skipped, so
/// a new `omp` event variant never breaks a run. Pure — unit-tested.
pub fn parse_omp_stream(stdout: &str) -> ParsedOmp {
    use serde_json::Value;
    let mut out = ParsedOmp::default();
    // omp reports tokens per assistant `message_end` (`message.usage`, fields
    // input/output/cacheRead/cacheWrite). The headless `agent_end` has NO
    // telemetry, so accumulate the per-message usage; if a future omp version
    // *does* emit an `agent_end` telemetry summary, that overrides the sum.
    let mut msg_usage = Usage::default();
    let mut summary: Option<Usage> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Parse leniently as a generic Value: a single field-shape quirk inside a
        // message (tool_use/thinking content, or `content` as a bare string) must
        // never drop the whole event. Strict struct deserialization previously
        // failed `agent_end` that way — losing both the completion signal and the
        // token usage that rides on it.
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("session") => {
                if let Some(id) = v.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        out.session = Some(id.to_string());
                    }
                }
            }
            Some("message_end") => {
                if let Some(text) = assistant_text(v.get("message")) {
                    out.text = text; // last assistant message wins
                }
                if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                    add_usage(&mut msg_usage, &usage_from_value(u));
                }
            }
            Some("agent_end") => {
                out.saw_end = true;
                // Prefer the final assistant text from the completed conversation.
                if let Some(text) = v
                    .get("messages")
                    .and_then(Value::as_array)
                    .and_then(|msgs| msgs.iter().rev().find_map(|m| assistant_text(Some(m))))
                {
                    out.text = text;
                }
                if let Some(usage) = v.get("telemetry").and_then(|t| t.get("usage")) {
                    summary = Some(usage_from_value(usage));
                }
                if let Some(cost) = v
                    .get("telemetry")
                    .and_then(|t| t.get("cost"))
                    .and_then(|c| c.get("estimatedUsd").or_else(|| c.get("estimated_usd")))
                    .and_then(Value::as_f64)
                {
                    out.cost_usd = Some(cost);
                }
            }
            _ => {}
        }
    }
    // A summary total (if any) is authoritative; otherwise use the per-message sum.
    out.usage = summary.unwrap_or(msg_usage);
    out
}

/// Add token counts from `b` into `a` (summing per-message usage across turns).
fn add_usage(a: &mut Usage, b: &Usage) {
    fn add(x: &mut Option<u64>, y: Option<u64>) {
        if let Some(v) = y {
            *x = Some(x.unwrap_or(0) + v);
        }
    }
    add(&mut a.input, b.input);
    add(&mut a.output, b.output);
    add(&mut a.cache_read, b.cache_read);
    add(&mut a.cache_write, b.cache_write);
}

/// Assistant text from a message `Value`. `content` may be a plain string or an
/// array of `{type:"text", text}` parts; non-assistant roles yield `None`.
fn assistant_text(msg: Option<&serde_json::Value>) -> Option<String> {
    use serde_json::Value;
    let msg = msg?;
    if let Some(role) = msg.get("role").and_then(Value::as_str) {
        if role != "assistant" {
            return None;
        }
    }
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return (!s.is_empty()).then(|| s.to_string());
    }
    let text: String = content
        .as_array()?
        .iter()
        .filter_map(|c| {
            if c.get("type").and_then(Value::as_str) == Some("text") {
                c.get("text").and_then(Value::as_str)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("");
    (!text.is_empty()).then_some(text)
}

/// Derive the live activities from one omp stream event (one line of its
/// newline-delimited JSON), for the activity feed. omp/kimi emits **discrete,
/// top-level tool-execution events** — `tool_execution_start` (the call: name +
/// args + intent) and `tool_execution_end` (the result), correlated by
/// `toolCallId` — which is the reliable signal: tool calls otherwise stream only
/// as `toolCall` blocks buried in high-volume `message_update` partials. A
/// completed message contributes its assistant text (or a `📋 n/N` task marker).
/// Returns an empty vec for events with nothing to show (thinking deltas,
/// non-JSON, telemetry, empty messages).
pub(crate) fn activities_from_line(line: &str) -> Vec<Activity> {
    use serde_json::Value;
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };

    match v.get("type").and_then(Value::as_str) {
        // A tool call started: surface the tool name + what it's doing, tagged
        // with its id so the UI pairs it with the result (and times it).
        Some("tool_execution_start") => {
            let Some(name) = v.get("toolName").and_then(Value::as_str) else {
                return Vec::new();
            };
            let id = v
                .get("toolCallId")
                .and_then(Value::as_str)
                .map(str::to_string);
            return vec![Activity::tool(name, omp_tool_detail(&v), id)];
        }
        // A tool finished: surface a snippet of its output, paired by id.
        Some("tool_execution_end") => {
            let id = v
                .get("toolCallId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let reported_error = v
                .get("isError")
                .and_then(Value::as_bool)
                .or_else(|| v.get("result").and_then(|r| r.get("isError"))?.as_bool())
                .unwrap_or(false);
            let tool = v.get("toolName").and_then(Value::as_str).unwrap_or("");
            return match omp_tool_result_snippet(&v) {
                Some(snippet) => {
                    let failed = reported_error && !is_empty_lookup(tool, &snippet);
                    vec![Activity::tool_result(snippet, id, failed)]
                }
                None => Vec::new(),
            };
        }
        _ => {}
    }

    // Otherwise a completed message: surface the assistant's prose — a task
    // marker wins (so the `📋 n/N` badge parses), else the last non-empty line.
    let mut out = Vec::new();
    if let Some(text) = assistant_text(v.get("message")) {
        if let Some(marker) = task_progress_activity(&text) {
            out.push(Activity::text(marker));
        } else if let Some(last) = text.lines().map(str::trim).rfind(|l| !l.is_empty()) {
            out.push(Activity::text(truncate_activity(last)));
        }
    }
    out
}

/// Detail line for a `tool_execution_start`: prefer the human-readable `intent`
/// (e.g. "List current directory"), else a summary of the first useful `args`
/// field (path/command/…).
fn omp_tool_detail(v: &serde_json::Value) -> Option<String> {
    if let Some(intent) = v.get("intent").and_then(|i| i.as_str()) {
        if !intent.trim().is_empty() {
            return Some(truncate_activity(intent));
        }
    }
    tool_input_detail(v.get("args"))
}

/// First non-empty line of a `tool_execution_end` result
/// (`result.content[].text`).
/// Tools whose purpose is to answer "is this here?".
///
/// Deliberately excludes `read`, `bash` and the edit tools: a read of a path that
/// isn't there, or a command that doesn't exist, is the tool failing to do what it
/// was asked. Searching and finding nothing is the tool succeeding.
const LOOKUP_TOOLS: &[&str] = &["glob", "grep", "search", "find", "ls", "list_dir"];

/// Phrases a lookup tool uses to say "nothing matched".
const NO_MATCH: &[&str] = &[
    "path not found",
    "no files found",
    "no files matched",
    "no matches found",
    "no matches for",
    "no results",
    "did not match any",
    "found 0 ",
];

/// Whether a tool result flagged as an error is really just an empty search.
///
/// Providers mark a no-match lookup `isError`, which is how a run that probed for
/// four generated files and correctly found none showed up as four red failures.
/// That is not cosmetic: it inflates any error signal built on this data with the
/// most common *successful* pattern an agent has — checking whether something
/// exists before acting.
///
/// Keyed on the tool, not the text alone, because a genuine failure can easily say
/// "not found" — `bash` reporting `command not found` is a real error and must
/// stay one.
pub(crate) fn is_empty_lookup(tool: &str, snippet: &str) -> bool {
    let tool = tool.trim().to_ascii_lowercase();
    if !LOOKUP_TOOLS.iter().any(|t| tool == *t) {
        return false;
    }
    let lower = snippet.to_ascii_lowercase();
    NO_MATCH.iter().any(|p| lower.contains(p))
}

fn omp_tool_result_snippet(v: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    let content = v.get("result")?.get("content")?.as_array()?;
    let text = content
        .iter()
        .filter_map(|c| {
            if c.get("type").and_then(Value::as_str) == Some("text") {
                c.get("text").and_then(Value::as_str)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("");
    let first = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(truncate_activity(first))
}

/// A short summary of a tool's input for the activity card — the command, path,
/// pattern, etc. Prefers a known single-field summary, else compact JSON.
/// `None` when there's nothing useful to show. Shared with the Claude streaming
/// path ([`crate::code_agent`]).
pub(crate) fn tool_input_detail(input: Option<&serde_json::Value>) -> Option<String> {
    use serde_json::Value;
    let input = input?;
    for key in [
        "command",
        "cmd",
        "path",
        "file_path",
        "file",
        "pattern",
        "query",
        "url",
        "description",
    ] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(truncate_activity(s));
            }
        }
    }
    if input.as_object().is_some_and(|o| !o.is_empty()) {
        return Some(truncate_activity(&input.to_string()));
    }
    None
}

/// Detect a `[[TASK n/N]] <desc>` progress marker (emitted by the implement
/// agent at the start of each plan task) anywhere in `text`, and render it as a
/// canonical `📋 n/N <desc>` line. The leading 📋 lets the UI parse the count
/// without false-matching other "n/m" text. `None` when no well-formed marker.
fn task_progress_activity(text: &str) -> Option<String> {
    let start = text.find("[[TASK ")?;
    let rest = &text[start + "[[TASK ".len()..];
    let end = rest.find("]]")?;
    let (n, m) = rest[..end].trim().split_once('/')?;
    let (n, m) = (n.trim(), m.trim());
    let is_num = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    if !is_num(n) || !is_num(m) {
        return None;
    }
    let desc = rest[end + 2..].trim();
    let out = if desc.is_empty() {
        format!("📋 {n}/{m}")
    } else {
        format!("📋 {n}/{m} {desc}")
    };
    Some(truncate_activity(&out))
}

/// Trim and cap an activity string to a sensible single-line length, on a char
/// boundary, appending an ellipsis when truncated. Shared with the Claude
/// streaming path ([`crate::code_agent`]).
pub(crate) fn truncate_activity(s: &str) -> String {
    const MAX: usize = 120;
    let s = s.trim();
    if s.chars().count() <= MAX {
        return s.to_string();
    }
    let truncated: String = s.chars().take(MAX).collect();
    format!("{truncated}…")
}

/// Cheap extraction of an omp event's top-level `type` WITHOUT fully parsing the
/// line as JSON. The streaming `message_update` lines are large (each re-embeds
/// the full partial message + an ~8KB signature), so JSON-parsing every one just
/// to classify it is wasteful. Relies on omp emitting `type` as the first key:
/// `{"type":"...",...}`. Returns `None` if the line isn't in that shape.
fn event_type(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("{\"type\":\"")?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// Recover assistant text from a `message_update` line's embedded partial
/// `message` — the fallback when a run ends without a `message_end`/`agent_end`
/// and the streamed deltas (the only carrier of the final text) weren't buffered.
fn parse_update_text(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    assistant_text(v.get("message"))
}

/// Token usage from a telemetry `usage` object, tolerating camelCase or
/// snake_case key spellings across omp versions.
fn usage_from_value(u: &serde_json::Value) -> Usage {
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| u.get(*k).and_then(serde_json::Value::as_u64))
    };
    Usage {
        input: pick(&[
            "inputTokens",
            "input_tokens",
            "input",
            "promptTokens",
            "prompt_tokens",
        ]),
        output: pick(&[
            "outputTokens",
            "output_tokens",
            "output",
            "completionTokens",
            "completion_tokens",
        ]),
        cache_read: pick(&[
            "cachedInputTokens",
            "cached_input_tokens",
            "cacheRead",
            "cache_read",
        ]),
        cache_write: pick(&[
            "cacheWriteTokens",
            "cache_write_tokens",
            "cacheWrite",
            "cache_write",
        ]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_type_extracts_leading_type_key() {
        assert_eq!(
            event_type(r#"{"type":"message_update","x":1}"#),
            Some("message_update")
        );
        assert_eq!(event_type(r#"  {"type":"agent_end"}"#), Some("agent_end"));
        // Not the omp shape (type not first / not JSON) → None, never panics.
        assert_eq!(event_type(r#"{"id":"x","type":"session"}"#), None);
        assert_eq!(event_type("not json"), None);
        assert_eq!(event_type(r#"{"type":"#), None);
    }

    #[test]
    fn parse_update_text_recovers_final_partial() {
        // A message_update whose embedded partial carries assistant text.
        let line = r#"{"type":"message_update","assistantMessageEvent":{},"message":{"role":"assistant","content":[{"type":"thinking","thinking":"…"},{"type":"text","text":"done."}]}}"#;
        assert_eq!(parse_update_text(line).as_deref(), Some("done."));
        // Thinking-only partial → no recoverable text.
        let thinking = r#"{"type":"message_update","message":{"role":"assistant","content":[{"type":"thinking","thinking":"…"}]}}"#;
        assert_eq!(parse_update_text(thinking), None);
    }

    #[test]
    fn an_agent_end_that_spent_no_tokens_is_not_a_completed_run() {
        // The production signature: omp exits 0 in a few seconds having emitted
        // `agent_end`, with no assistant text and no usage at all. It never
        // reached the model, so it must fail and surface omp's stderr — not
        // return an empty output that a downstream gate reads as "not a pass".
        let empty = ParsedOmp {
            saw_end: true,
            ..Default::default()
        };
        assert!(!omp_run_succeeded(true, &empty));
    }

    #[test]
    fn an_agent_end_with_usage_but_no_text_still_completes() {
        // omp's terminal-event schema drifts by version, so an empty final
        // message is tolerated — the tokens prove a model actually ran.
        let quiet = ParsedOmp {
            saw_end: true,
            usage: Usage {
                input: Some(1200),
                output: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(omp_run_succeeded(true, &quiet));
    }

    #[test]
    fn text_alone_completes_and_a_dirty_exit_never_does() {
        let spoke = ParsedOmp {
            text: "done.".to_string(),
            ..Default::default()
        };
        assert!(omp_run_succeeded(true, &spoke));
        assert!(!omp_run_succeeded(false, &spoke));
    }

    #[test]
    fn parses_session_text_and_usage() {
        let stream = r#"
{"type":"session","id":"sess-123","cwd":"/tmp"}
{"type":"agent_start"}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"hello world"}]}}
{"type":"agent_end","messages":[{"role":"assistant","content":[{"type":"text","text":"final answer"}]}],"telemetry":{"usage":{"inputTokens":120,"outputTokens":45,"cachedInputTokens":10,"cacheWriteTokens":3,"totalTokens":178},"cost":{"estimatedUsd":0.0021}}}
"#;
        let parsed = parse_omp_stream(stream);
        assert_eq!(parsed.session.as_deref(), Some("sess-123"));
        assert_eq!(parsed.text, "final answer");
        assert!(parsed.saw_end);
        assert_eq!(parsed.usage.input, Some(120));
        assert_eq!(parsed.usage.output, Some(45));
        assert_eq!(parsed.usage.cache_read, Some(10));
        assert_eq!(parsed.usage.cache_write, Some(3));
        assert_eq!(parsed.cost_usd, Some(0.0021));
    }

    #[test]
    fn falls_back_to_message_end_when_agent_end_has_no_messages() {
        let stream = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"only message\"}]}}\n",
            "{\"type\":\"agent_end\",\"telemetry\":{\"usage\":{\"inputTokens\":5,\"outputTokens\":2}}}\n"
        );
        let parsed = parse_omp_stream(stream);
        assert_eq!(parsed.text, "only message");
        assert!(parsed.saw_end);
        assert_eq!(parsed.usage.input, Some(5));
        assert_eq!(parsed.usage.cache_read, None);
    }

    #[test]
    fn activities_from_omp_tool_execution_and_message_events() {
        use harness_dag::ActivityKind;

        // tool_execution_start → a Tool activity: name + detail + id (for pairing).
        // The human-readable `intent` is preferred for the detail.
        let start = r#"{"type":"tool_execution_start","toolCallId":"tool_1","toolName":"read","args":{"path":"src/main.rs"},"intent":"Read the entrypoint"}"#;
        let acts = activities_from_line(start);
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].kind, ActivityKind::Tool);
        assert_eq!(acts[0].text, "read");
        assert_eq!(acts[0].detail.as_deref(), Some("Read the entrypoint"));
        assert_eq!(acts[0].tool_id.as_deref(), Some("tool_1"));

        // No `intent` → fall back to a summary of `args` (the path).
        let no_intent = r#"{"type":"tool_execution_start","toolCallId":"t2","toolName":"read","args":{"path":"."}}"#;
        assert_eq!(
            activities_from_line(no_intent)[0].detail.as_deref(),
            Some(".")
        );

        // tool_execution_end → a ToolResult: first result line + same id (pairs).
        let end = r#"{"type":"tool_execution_end","toolCallId":"tool_1","toolName":"read","result":{"content":[{"type":"text","text":"fn main() {}\nmore"}]}}"#;
        let acts = activities_from_line(end);
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].kind, ActivityKind::ToolResult);
        assert_eq!(acts[0].detail.as_deref(), Some("fn main() {}"));
        assert_eq!(acts[0].tool_id.as_deref(), Some("tool_1"));
        assert!(!acts[0].is_error);

        // A failed tool surfaces is_error (from either `isError` location). Note
        // this one says "not found" and must stay an error: `bash` could not run
        // what it was given, which is a failure however the message reads.
        let errored = r#"{"type":"tool_execution_end","toolCallId":"t3","toolName":"bash","isError":true,"result":{"content":[{"type":"text","text":"command not found"}]}}"#;
        let acts = activities_from_line(errored);
        assert!(acts[0].is_error);
        assert_eq!(acts[0].detail.as_deref(), Some("command not found"));

        // A lookup that matched nothing is a negative answer, not a failure. The
        // provider flags it `isError`, which turned a run's four probes for
        // generated files into four red errors in the activity feed.
        let empty = r#"{"type":"tool_execution_end","toolCallId":"t4","toolName":"glob","isError":true,"result":{"content":[{"type":"text","text":"Path not found: apps/web/i18n/stores.ts"}]}}"#;
        let acts = activities_from_line(empty);
        assert!(!acts[0].is_error, "an empty glob is not a failure");
        assert_eq!(
            acts[0].detail.as_deref(),
            Some("Path not found: apps/web/i18n/stores.ts"),
            "the line is still shown — only its severity changes"
        );

        // A lookup that failed for a real reason keeps its error flag.
        let denied = r#"{"type":"tool_execution_end","toolCallId":"t5","toolName":"grep","isError":true,"result":{"content":[{"type":"text","text":"permission denied"}]}}"#;
        assert!(activities_from_line(denied)[0].is_error);

        // A completed assistant message → its text; a task marker wins.
        let marked = r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"[[TASK 2/5]] wiring it"}]}}"#;
        assert_eq!(
            activities_from_line(marked),
            vec![Activity::text("📋 2/5 wiring it")]
        );
        let prose = r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"first\n\nsecond line"}]}}"#;
        assert_eq!(
            activities_from_line(prose),
            vec![Activity::text("second line")]
        );

        // Noise → nothing (thinking deltas, telemetry, non-JSON, the giant
        // `message_update` partials we no longer parse for activity).
        assert!(activities_from_line(r#"{"type":"thinking_delta","delta":"…"}"#).is_empty());
        assert!(activities_from_line(r#"{"type":"agent_end","telemetry":{}}"#).is_empty());
        assert!(activities_from_line("not json").is_empty());
    }

    #[test]
    fn task_progress_marker_parsing() {
        assert_eq!(
            task_progress_activity("[[TASK 3/8]] do the thing").as_deref(),
            Some("📋 3/8 do the thing")
        );
        // Marker with no description still yields the count.
        assert_eq!(
            task_progress_activity("blah [[TASK 1/2]]").as_deref(),
            Some("📋 1/2")
        );
        // Malformed markers → None (so we fall back to normal activity).
        assert_eq!(task_progress_activity("[[TASK 5]] nope"), None);
        assert_eq!(task_progress_activity("[[TASK a/b]] nope"), None);
        assert_eq!(task_progress_activity("no marker here 4/5 tests"), None);
    }

    #[test]
    fn truncate_activity_caps_on_char_boundary() {
        let short = "edit Source/Foo.al";
        assert_eq!(truncate_activity(short), short);
        let long = "x".repeat(200);
        let out = truncate_activity(&long);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), 121); // 120 + ellipsis
    }

    #[test]
    fn agent_end_with_tool_and_string_content_still_yields_usage() {
        // Regression: a real agent_end carries the whole conversation in
        // `messages[]` — tool_use/tool_result/thinking parts and sometimes a
        // string `content`. Strict struct parsing dropped the event (losing
        // saw_end + usage). The Value-based parser must tolerate it.
        let stream = concat!(
            "{\"type\":\"agent_end\",\"messages\":[",
            "{\"role\":\"user\",\"content\":\"do the thing\"},",
            "{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"name\":\"bash\",\"input\":{}}]},",
            "{\"role\":\"tool\",\"content\":[{\"type\":\"tool_result\",\"output\":\"ok\"}]},",
            "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}",
            "],\"telemetry\":{\"usage\":{\"input_tokens\":900,\"output_tokens\":120,\"cache_read\":40}}}\n"
        );
        let parsed = parse_omp_stream(stream);
        assert!(
            parsed.saw_end,
            "agent_end must register despite tool/string content"
        );
        assert_eq!(parsed.text, "done");
        // snake_case usage keys are tolerated.
        assert_eq!(parsed.usage.input, Some(900));
        assert_eq!(parsed.usage.output, Some(120));
        assert_eq!(parsed.usage.cache_read, Some(40));
    }

    #[test]
    fn sums_per_message_usage_when_agent_end_has_no_telemetry() {
        // Real omp --mode json shape: usage is on each message_end's message
        // (input/output/cacheRead/cacheWrite), and agent_end has NO telemetry.
        // Sum the per-message usage; don't double-count agent_end.messages.
        let stream = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"a\"}],\"usage\":{\"input\":22893,\"output\":10,\"cacheRead\":100,\"cacheWrite\":0}}}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"usage\":{\"input\":5485,\"output\":26,\"cacheRead\":17408,\"cacheWrite\":0}}}\n",
            "{\"type\":\"agent_end\",\"messages\":[{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"usage\":{\"input\":5485,\"output\":26}}]}\n"
        );
        let parsed = parse_omp_stream(stream);
        assert!(parsed.saw_end);
        assert_eq!(parsed.text, "hi");
        assert_eq!(parsed.usage.input, Some(22893 + 5485));
        assert_eq!(parsed.usage.output, Some(10 + 26));
        assert_eq!(parsed.usage.cache_read, Some(100 + 17408));
        assert_eq!(parsed.usage.cache_write, Some(0));
    }

    #[test]
    fn skips_malformed_and_unknown_events() {
        let stream = concat!(
            "not json at all\n",
            "{\"type\":\"some_future_event\",\"foo\":1}\n",
            "{\"type\":\"tool_execution_start\",\"toolName\":\"bash\"}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n"
        );
        let parsed = parse_omp_stream(stream);
        assert_eq!(parsed.text, "ok");
        assert!(!parsed.saw_end);
    }

    #[test]
    fn ignores_text_from_non_assistant_roles() {
        let stream = "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"the prompt\"}]}}\n";
        let parsed = parse_omp_stream(stream);
        assert_eq!(parsed.text, "");
    }

    #[test]
    fn empty_stream_is_empty_result() {
        let parsed = parse_omp_stream("\n\n  \n");
        assert_eq!(parsed, ParsedOmp::default());
    }

    #[test]
    fn resolve_model_qualifies_bare_names() {
        let agent = PiAgent::from_env();
        // Already provider-qualified → passed through unchanged.
        assert_eq!(
            agent.resolve_model(Some("kimi-code/kimi-for-coding")),
            "kimi-code/kimi-for-coding"
        );
        // Bare name → prefixed with the Kimi model namespace.
        assert_eq!(
            agent.resolve_model(Some("kimi-k2.5")),
            "kimi-code/kimi-k2.5"
        );
        assert_eq!(agent.resolve_model(None), DEFAULT_MODEL);
    }

    #[test]
    fn resolve_model_passes_through_openai_codex_namespace() {
        let agent = PiAgent::from_env();
        // Namespace-qualified OpenAI Codex model → passed through unchanged
        // (ChatGPT subscription via omp). This is why the workflow uses
        // `openai-codex/gpt-5.5`, not a bare `gpt-5.5` (which would be
        // mis-prefixed to kimi-code/).
        assert_eq!(
            agent.resolve_model(Some("openai-codex/gpt-5.5")),
            "openai-codex/gpt-5.5"
        );
        assert_eq!(agent.resolve_model(Some("gpt-5.5")), "kimi-code/gpt-5.5");
    }

    #[test]
    fn effort_reaches_omp_as_its_thinking_level() {
        assert_eq!(thinking_args(Some("high")), ["--thinking", "high"]);
        assert_eq!(thinking_args(Some("max")), ["--thinking", "max"]);
        assert!(thinking_args(None).is_empty());
        assert!(thinking_args(Some("")).is_empty());
        // Every level a workflow may set is one omp knows.
        let omp_levels = [
            "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
        ];
        for level in harness_dag::EFFORT_LEVELS {
            assert!(
                omp_levels.contains(level),
                "omp has no thinking level `{level}`"
            );
        }
    }

    /// A multi-repo run hands omp each repo's skill folders, since omp
    /// started at the container root never looks inside the repos for them.
    #[test]
    fn a_multi_repo_run_names_each_repos_skill_folders() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("frontend/.agents/skills/verify")).unwrap();
        std::fs::create_dir_all(root.path().join("frontend/.claude/skills")).unwrap();
        // A repo without skills, and one listed but not checked out.
        std::fs::create_dir_all(root.path().join("backend/src")).unwrap();
        let env = HashMap::from([(
            "HARNESS_REPOS".to_string(),
            r#"[{"folder":"frontend"},{"folder":"backend"},{"folder":"gone"}]"#.to_string(),
        )]);

        let yaml = omp_config_overlay(root.path(), &env);
        let parsed: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();
        let dirs: Vec<PathBuf> = parsed["skills"]["customDirectories"]
            .as_sequence()
            .unwrap()
            .iter()
            .map(|d| PathBuf::from(d.as_str().unwrap()))
            .collect();
        assert_eq!(
            dirs,
            [
                root.path().join("frontend/.agents/skills"),
                root.path().join("frontend/.claude/skills"),
            ]
        );
        assert_eq!(parsed["mcp"]["shared"], serde_yaml::Value::Bool(false));
    }

    /// A single-repo run starts omp in the repo, where it finds the skills
    /// itself, and a multi-repo run with none has none to name; both still
    /// keep their MCP servers out of the shared daemon.
    #[test]
    fn overlay_without_repo_skills_only_unshares_mcp() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("backend")).unwrap();
        let multi = HashMap::from([(
            "HARNESS_REPOS".to_string(),
            r#"[{"folder":"backend"}]"#.to_string(),
        )]);
        let broken = HashMap::from([("HARNESS_REPOS".to_string(), "not json".to_string())]);
        for env in [HashMap::new(), multi, broken] {
            let parsed: serde_yaml::Value =
                serde_yaml::from_str(&omp_config_overlay(root.path(), &env)).unwrap();
            assert_eq!(parsed["mcp"]["shared"], serde_yaml::Value::Bool(false));
            assert!(parsed.get("skills").is_none(), "{parsed:?}");
        }
    }

    #[test]
    fn build_args_adds_resume_when_session_present() {
        let agent = PiAgent {
            cli_path: PathBuf::from("omp"),
            default_model: DEFAULT_MODEL.to_string(),
            timeout: None,
            idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
            plugin_dirs: vec![],
            empty_retry_delays: vec![],
        };
        let base = agent.build_args("do it", "kimi-code/kimi-k2.5", None);
        assert_eq!(
            base,
            vec![
                "-p",
                "do it",
                "--mode",
                "json",
                "--model",
                "kimi-code/kimi-k2.5"
            ]
        );
        let resumed = agent.build_args("again", "kimi-code/kimi-k2.5", Some("sess-9"));
        assert!(resumed.windows(2).any(|w| w == ["--resume", "sess-9"]));
    }

    #[test]
    fn an_empty_model_means_the_default_not_a_bare_kimi_prefix() {
        let agent = PiAgent {
            cli_path: PathBuf::from("omp"),
            default_model: DEFAULT_MODEL.to_string(),
            timeout: None,
            idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
            plugin_dirs: vec![],
            empty_retry_delays: vec![],
        };
        assert_eq!(agent.resolve_model(Some("")), DEFAULT_MODEL);
        assert_eq!(agent.resolve_model(Some("  ")), DEFAULT_MODEL);
        assert_eq!(agent.resolve_model(None), DEFAULT_MODEL);
        assert_eq!(
            agent.resolve_model(Some("kimi-k2.5")),
            "kimi-code/kimi-k2.5"
        );
        assert_eq!(
            agent.resolve_model(Some("openai-codex/gpt-5.5")),
            "openai-codex/gpt-5.5"
        );
    }

    // The idle watchdog is exercised against a real `sh` process (unix only; CI
    // is Linux). It must NOT depend on a wall-clock cap — only on output silence.
    #[cfg(unix)]
    fn agent_with(cli: &str, idle: Duration) -> PiAgent {
        PiAgent {
            cli_path: PathBuf::from(cli),
            default_model: DEFAULT_MODEL.to_string(),
            timeout: None, // no wall-clock cap — prove the idle watchdog alone works
            idle_timeout: idle,
            plugin_dirs: vec![],
            empty_retry_delays: vec![Duration::ZERO; 2],
        }
    }

    #[test]
    fn a_run_with_no_text_and_no_tokens_never_reached_the_model() {
        let empty = ParsedOmp {
            saw_end: true,
            ..ParsedOmp::default()
        };
        assert!(never_reached_model(&empty));
        let answered = ParsedOmp {
            text: "tests failed".into(),
            ..ParsedOmp::default()
        };
        assert!(!never_reached_model(&answered));
        let spent = ParsedOmp {
            usage: Usage {
                input: Some(120),
                ..Usage::default()
            },
            ..ParsedOmp::default()
        };
        assert!(!never_reached_model(&spent));
    }

    /// A stand-in `omp` that ends without reaching the model `fails` times,
    /// then answers; `exit` is its exit code when it answers. Counts its
    /// calls in `<dir>/calls`.
    #[cfg(unix)]
    fn flaky_omp(dir: &Path, fails: u32, exit: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("omp");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 c={calls}; n=$(cat \"$c\" 2>/dev/null || echo 0); n=$((n+1)); echo $n > \"$c\"\n\
                 if [ $n -le {fails} ]; then echo '{{\"type\":\"agent_end\"}}'; exit 0; fi\n\
                 echo '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"done\"}}]}}}}'\n\
                 exit {exit}\n",
                calls = dir.join("calls").display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    fn prompt_in(dir: &Path) -> PromptRequest {
        PromptRequest {
            provider: Some("pi".into()),
            model: None,
            effort: None,
            prompt: "x".into(),
            cwd: dir.to_path_buf(),
            session: None,
            iteration: 1,
            env_vars: HashMap::new(),
            hooks: None,
            mcp_config: None,
            progress: None,
        }
    }

    #[cfg(unix)]
    fn calls(dir: &Path) -> u32 {
        std::fs::read_to_string(dir.join("calls"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_that_never_reached_the_model_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let cli = flaky_omp(dir.path(), 2, 0);
        let agent = agent_with(cli.to_str().unwrap(), Duration::from_secs(10));
        let out = agent.run(prompt_in(dir.path())).await.unwrap();
        assert_eq!(out.text, "done");
        assert_eq!(calls(dir.path()), 3, "two empty runs, then the answer");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn it_gives_up_after_the_retries() {
        let dir = tempfile::tempdir().unwrap();
        let cli = flaky_omp(dir.path(), 5, 0);
        let agent = agent_with(cli.to_str().unwrap(), Duration::from_secs(10));
        let err = agent.run(prompt_in(dir.path())).await.unwrap_err();
        assert!(err.0.contains("tokens in/out=0/0"), "{}", err.0);
        assert_eq!(calls(dir.path()), 3, "one try and two retries");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_the_model_answered_is_not_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        // Answers at once, then exits non-zero: a real failure.
        let cli = flaky_omp(dir.path(), 0, 1);
        let agent = agent_with(cli.to_str().unwrap(), Duration::from_secs(10));
        assert!(agent.run(prompt_in(dir.path())).await.is_err());
        assert_eq!(calls(dir.path()), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn idle_watchdog_kills_a_stalled_process() {
        let agent = agent_with("sh", Duration::from_millis(300));
        // Prints one line, then goes silent for 30s — the watchdog must fire fast.
        let args = vec!["-c".to_string(), "printf 'a\\n'; sleep 30".to_string()];
        let started = std::time::Instant::now();
        let out = agent
            .run_attempt(&args, Path::new("."), &Default::default(), None)
            .await
            .unwrap();
        assert!(matches!(out, Attempt::Stalled { .. }));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "killed promptly"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stall_keeps_what_the_process_said_on_stderr() {
        // The whole point of the stall path: no stdout, so stderr is the only
        // evidence of why it went quiet. It must survive the kill.
        let agent = agent_with("sh", Duration::from_millis(300));
        let args = vec![
            "-c".to_string(),
            "printf 'not logged in\\n' >&2; sleep 30".to_string(),
        ];
        let out = agent
            .run_attempt(&args, Path::new("."), &Default::default(), None)
            .await
            .unwrap();
        match out {
            Attempt::Stalled { stderr } => {
                assert!(stderr.contains("not logged in"), "kept stderr: {stderr:?}")
            }
            Attempt::Done { .. } => panic!("silent process should have stalled"),
        }
    }

    /// Whether `pid` is a live process. A killed child that nobody has reaped
    /// yet still answers `kill(pid, 0)`, so this reads its state instead.
    #[cfg(target_os = "linux")]
    fn running(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|stat| {
                stat.rsplit_once(") ")
                    .is_some_and(|(_, rest)| !rest.starts_with('Z'))
            })
            .unwrap_or(false)
    }

    /// A fake omp that starts a long-running tool in the background, writes
    /// the tool's pid to a file, then works on in the foreground.
    #[cfg(target_os = "linux")]
    fn starts_a_tool(pidfile: &Path, then: &str) -> Vec<String> {
        vec![
            "-c".to_string(),
            format!("sleep 60 & echo $! > {}; {then}", pidfile.display()),
        ]
    }

    #[cfg(target_os = "linux")]
    async fn tool_pid(pidfile: &Path) -> u32 {
        for _ in 0..250 {
            if let Some(pid) = std::fs::read_to_string(pidfile)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the fake agent never started its tool");
    }

    #[cfg(target_os = "linux")]
    async fn gone(pid: u32) -> bool {
        for _ in 0..250 {
            if !running(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_a_step_stops_the_tools_omp_started() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("tool.pid");
        let args = starts_a_tool(&pidfile, "sleep 60");
        let agent = agent_with("sh", Duration::from_secs(60));
        // A cancel aborts the run's task, which drops this future mid-attempt.
        let attempt = tokio::spawn(async move {
            agent
                .run_attempt(&args, Path::new("."), &Default::default(), None)
                .await
        });
        let tool = tool_pid(&pidfile).await;
        assert!(
            running(tool),
            "the tool should be running before the cancel"
        );

        attempt.abort();
        let _ = attempt.await;
        assert!(gone(tool).await, "the tool omp started outlived the cancel");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_idle_watchdog_stops_the_tools_too() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("tool.pid");
        let args = starts_a_tool(&pidfile, "sleep 30");
        let agent = agent_with("sh", Duration::from_millis(500));
        let out = agent
            .run_attempt(&args, Path::new("."), &Default::default(), None)
            .await
            .unwrap();
        assert!(matches!(out, Attempt::Stalled { .. }));
        let tool = tool_pid(&pidfile).await;
        assert!(gone(tool).await, "the tool outlived the stalled attempt");
    }

    /// Grace period for the drain tests — short, so they don't idle for the
    /// production [`STDERR_DRAIN_SECS`]. Mirrors how the idle watchdog is
    /// exercised with a 300ms window rather than its real 15 minutes.
    const TEST_GRACE: Duration = Duration::from_millis(200);

    #[tokio::test]
    async fn take_stderr_keeps_the_bytes_when_the_pipe_never_closes() {
        // The grandchild case: `omp` is dead but a tool it spawned still holds
        // the stderr pipe, so the reader never reaches EOF. Waiting on the
        // reader would hang (or yield nothing) — we must still get the bytes,
        // because they are the only account of why `omp` went quiet.
        let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(b"not logged in\n".to_vec()));
        let never = tokio::spawn(std::future::pending::<()>());
        let started = std::time::Instant::now();
        assert_eq!(
            take_stderr(never, &buf, TEST_GRACE).await,
            "not logged in\n"
        );
        assert!(
            started.elapsed() >= TEST_GRACE,
            "gave the reader its grace period first"
        );
    }

    #[tokio::test]
    async fn take_stderr_returns_as_soon_as_the_reader_hits_eof() {
        // The ordinary case must not pay the grace period.
        let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(b"done".to_vec()));
        let finished = tokio::spawn(async {});
        let started = std::time::Instant::now();
        assert_eq!(take_stderr(finished, &buf, TEST_GRACE).await, "done");
        assert!(started.elapsed() < TEST_GRACE);
    }

    #[tokio::test]
    async fn take_stderr_decodes_over_the_whole_buffer() {
        // Bytes are accumulated raw precisely so a read that landed mid-char
        // doesn't corrupt it; decoding the assembled buffer recovers the char.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&"é".as_bytes()[..1]); // first half of a read
        bytes.extend_from_slice(&"é".as_bytes()[1..]); // second half
        let buf = Arc::new(Mutex::new(bytes));
        let finished = tokio::spawn(async {});
        assert_eq!(take_stderr(finished, &buf, TEST_GRACE).await, "é");
    }

    #[test]
    fn stderr_tail_trims_blank_and_marks_truncation() {
        assert_eq!(stderr_tail("   \n "), None);
        assert_eq!(stderr_tail(" boom \n"), Some("boom".to_string()));
        let long = "x".repeat(STDERR_TAIL_BYTES + 50);
        let tail = stderr_tail(&long).unwrap();
        assert!(tail.starts_with('…'), "truncation is marked: {tail:.20}");
        // The mark is 3 bytes on top of the retained tail.
        assert_eq!(tail.len(), STDERR_TAIL_BYTES + '…'.len_utf8());
    }

    #[test]
    fn stderr_tail_truncates_on_a_char_boundary() {
        // A multi-byte char straddling the cut must not panic or split.
        let long = "é".repeat(STDERR_TAIL_BYTES);
        let tail = stderr_tail(&long).expect("non-empty");
        assert!(tail.starts_with('…'));
        assert!(tail.trim_start_matches('…').chars().all(|c| c == 'é'));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn active_process_completes_without_being_killed() {
        // Emits a line every ~100ms for ~1s — never silent past the 300ms idle
        // window, so it must run to completion (proving active work isn't killed).
        let agent = agent_with("sh", Duration::from_millis(300));
        let args = vec![
            "-c".to_string(),
            "for i in 1 2 3 4 5 6 7 8 9 10; do printf 'line %s\\n' \"$i\"; sleep 0.1; done"
                .to_string(),
        ];
        let out = agent
            .run_attempt(&args, Path::new("."), &Default::default(), None)
            .await
            .unwrap();
        match out {
            Attempt::Done { stdout, status, .. } => {
                assert!(status.success());
                assert!(stdout.contains("line 10"), "ran to completion: {stdout:?}");
            }
            Attempt::Stalled { .. } => panic!("active process was wrongly killed as stalled"),
        }
    }
}

/// Real omp output, recorded by `scripts/record-cli-fixture.mjs` and replayed
/// through the parser. See `testdata/cli/README.md`.
#[cfg(test)]
mod recorded_fixtures {
    use super::*;
    use harness_dag::ActivityKind;

    const SIMPLE: &str = include_str!("../../../testdata/cli/omp/simple.jsonl");
    const TOOL_CALL: &str = include_str!("../../../testdata/cli/omp/tool-call.jsonl");

    fn activities(recording: &str) -> Vec<Activity> {
        recording.lines().flat_map(activities_from_line).collect()
    }

    #[test]
    fn simple_turn_yields_the_reply_session_and_usage() {
        let parsed = parse_omp_stream(SIMPLE);
        assert_eq!(parsed.text.trim(), "pong");
        assert!(parsed.saw_end);
        assert!(parsed.session.is_some());
        assert!(parsed.usage.input.unwrap_or(0) > 0, "{:?}", parsed.usage);
        assert!(parsed.usage.output.unwrap_or(0) > 0, "{:?}", parsed.usage);
        assert!(omp_run_succeeded(true, &parsed));
    }

    #[test]
    fn tool_call_yields_the_answer_that_used_the_tool() {
        let parsed = parse_omp_stream(TOOL_CALL);
        assert_eq!(parsed.text.trim(), "fixture-marker-7f3a");
        assert!(parsed.saw_end);
        assert!(omp_run_succeeded(true, &parsed));
    }

    #[test]
    fn tool_call_shows_the_call_and_its_result_paired_by_id() {
        let acts = activities(TOOL_CALL);
        let calls: Vec<&Activity> = acts
            .iter()
            .filter(|a| a.kind == ActivityKind::Tool)
            .collect();
        let results: Vec<&Activity> = acts
            .iter()
            .filter(|a| a.kind == ActivityKind::ToolResult)
            .collect();
        assert_eq!(calls.len(), 1, "{acts:?}");
        assert_eq!(results.len(), 1, "{acts:?}");

        assert_eq!(calls[0].text, "read");
        assert!(calls[0].tool_id.is_some());
        assert_eq!(calls[0].tool_id, results[0].tool_id);
        assert!(
            results[0]
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("fixture-marker-7f3a"),
            "{:?}",
            results[0]
        );
        assert!(!results[0].is_error);
    }

    #[test]
    fn the_simple_turn_shows_its_reply_and_no_tools() {
        let acts = activities(SIMPLE);
        assert!(
            acts.iter().all(|a| a.kind == ActivityKind::Text),
            "{acts:?}"
        );
        assert!(acts.iter().any(|a| a.text.trim() == "pong"), "{acts:?}");
    }
}
