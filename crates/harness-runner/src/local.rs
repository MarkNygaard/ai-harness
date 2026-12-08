//! The local node-execution backend.
//!
//! [`LocalRunner`] implements [`harness_dag::NodeRunner`] by running each node
//! body on the local machine: `bash` bodies in a subprocess rooted at the run's
//! workspace, `command` bodies resolved from `.harness/commands/` and dispatched
//! as prompts, and `prompt`/loop bodies dispatched to a [`PromptAgent`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use harness_dag::{
    substitute, LinearAction, NodeBody, NodeOutput, NodeRequest, NodeRunner, RunnerError,
    ScriptRuntime, Usage,
};
use tokio::process::Command;

use crate::{PromptAgent, PromptRequest};

/// How to invoke a shell for `bash` bodies. Defaults to the platform shell
/// (`sh -c` on Unix, `cmd /C` on Windows); override for tests or custom setups.
#[derive(Debug, Clone)]
pub struct Shell {
    pub program: String,
    pub command_flag: String,
}

impl Shell {
    /// The platform default shell. On Unix we use **bash**, not `/bin/sh`: shell
    /// node bodies (and the bundled commands' scripts) use bash-isms like
    /// `set -o pipefail`, which dash — `/bin/sh` on Debian, our runtime image —
    /// rejects. The image ships bash; tests can override via [`Self`] + `with_shell`.
    pub fn platform_default() -> Self {
        if cfg!(windows) {
            Shell {
                program: "cmd".into(),
                command_flag: "/C".into(),
            }
        } else {
            Shell {
                program: "bash".into(),
                command_flag: "-c".into(),
            }
        }
    }
}

/// Executes workflow nodes on the local machine.
pub struct LocalRunner {
    workspace: PathBuf,
    command_dirs: Vec<PathBuf>,
    agent: Arc<dyn PromptAgent>,
    shell: Shell,
    env_vars: HashMap<String, String>,
    /// The Chromium agent steps drive, or `None` for no browser. Chosen by
    /// whoever builds the runner, not found here: a step's prompt must not
    /// depend on what happens to be installed where the runner was built.
    chromium: Option<PathBuf>,
}

impl LocalRunner {
    /// Create a runner rooted at `workspace`, resolving `command` bodies from
    /// `command_dirs` (searched in order) and dispatching prompts to `agent`.
    pub fn new(
        workspace: impl Into<PathBuf>,
        command_dirs: Vec<PathBuf>,
        agent: Arc<dyn PromptAgent>,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            command_dirs,
            agent,
            shell: Shell::platform_default(),
            env_vars: HashMap::new(),
            chromium: None,
        }
    }

    /// Give agent steps a browser on this Chromium: Claude through Playwright's
    /// MCP server, omp through its own tool, both told when to use it. `None`
    /// (the default) gives them none. The server passes
    /// [`crate::mcp_servers::chromium_path`].
    pub fn with_browser(mut self, chromium: Option<PathBuf>) -> Self {
        self.chromium = chromium;
        self
    }

    /// Add environment variables for every subprocess this runner starts.
    pub fn with_env_vars(mut self, env_vars: HashMap<String, String>) -> Self {
        self.env_vars = env_vars;
        self
    }

    /// Override the shell used for `bash` bodies.
    pub fn with_shell(mut self, shell: Shell) -> Self {
        self.shell = shell;
        self
    }

    /// Spawn `program` with `args` in the workspace and capture its output.
    /// `label` names the node kind for error/timeout messages.
    async fn run_process(
        &self,
        program: &str,
        args: &[&str],
        label: &str,
        timeout: Option<u64>,
        step_env: &StepEnv,
    ) -> Result<NodeOutput, RunnerError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&self.workspace)
            .kill_on_drop(true);
        // `bash`/`script` nodes run task-authored commands — keep the control
        // plane's DB URL / secrets out of their environment.
        harness_agents::strip_inherited_secrets(&mut cmd);
        cmd.envs(&self.env_vars);
        // The run's own values, readable without pasting them into the script.
        cmd.envs(step_env.vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        // A script may write only where a step may, like an agent.
        #[cfg(unix)]
        harness_agents::confine_writes(&mut cmd, &self.workspace, &|key| {
            step_env
                .vars
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into())
                .or_else(|| self.env_vars.get(key).map(Into::into))
        });

        let fut = cmd.output();
        let output = match timeout {
            Some(ms) => match tokio::time::timeout(Duration::from_millis(ms), fut).await {
                Ok(res) => res,
                Err(_) => {
                    // The dropped future kills the child (kill_on_drop).
                    return Err(RunnerError(format!("{label} timed out after {ms}ms")));
                }
            },
            None => fut.await,
        }
        .map_err(|e| RunnerError(format!("failed to spawn {label} (`{program}`): {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let success = output.status.success();

        let mut text = stdout.trim_end().to_string();
        if !success && !stderr.trim().is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str("--- stderr ---\n");
            text.push_str(stderr.trim_end());
        }

        Ok(NodeOutput {
            text,
            session: None,
            success,
            usage: Usage::default(),
        })
    }

    /// The run's way to the server's Grafana and Sentry proxies.
    fn integration_proxy(&self, kind: &str) -> Result<crate::integrations::RunProxy, RunnerError> {
        crate::integrations::RunProxy::from_env(|k| self.env_vars.get(k).cloned())
            .map_err(|e| RunnerError(format!("a {kind} step can't reach the harness: {e}")))
    }

    fn read_output(text: String) -> NodeOutput {
        NodeOutput {
            text,
            session: None,
            success: true,
            usage: Usage::default(),
        }
    }

    /// Perform a `linear:` body against the server's run-scoped Linear API.
    ///
    /// Deliberately not a Linear client of its own: `HARNESS_RUN_URL` and
    /// `HARNESS_RUN_TOKEN` are already in this runner's env for every run, and
    /// `/api/run/linear/*` already resolves the project's connection, the
    /// issue's team, and status/label names. The grant is scoped to one run on
    /// one project and expires with it, so a leaked one buys very little.
    ///
    /// A missing grant means the server has no public URL configured, not a
    /// Linear problem, so it fails rather than pretending to have acted.
    async fn run_linear(
        &self,
        action: &LinearAction,
        issue: &str,
    ) -> Result<NodeOutput, RunnerError> {
        let base = self
            .env_vars
            .get("HARNESS_RUN_URL")
            .map(|s| s.trim_end_matches('/'))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RunnerError(
                    "a linear step needs HARNESS_RUN_URL — the server has no public URL set"
                        .to_string(),
                )
            })?;
        let token = self
            .env_vars
            .get("HARNESS_RUN_TOKEN")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RunnerError("a linear step needs HARNESS_RUN_TOKEN".to_string()))?;

        // Every one of these endpoints names the issue explicitly; the grant
        // scopes the *project*, not which issue may be touched.
        let (path, payload) = match action {
            LinearAction::MoveState(state) => (
                "/api/run/linear/state",
                serde_json::json!({ "issue": issue, "state": state }),
            ),
            LinearAction::Comment(body) => (
                "/api/run/linear/comment",
                serde_json::json!({ "issue": issue, "body": body }),
            ),
            LinearAction::AddLabels(labels) => (
                "/api/run/linear/labels",
                serde_json::json!({ "issue": issue, "add": labels }),
            ),
            LinearAction::RemoveLabels(labels) => (
                "/api/run/linear/labels",
                serde_json::json!({ "issue": issue, "remove": labels }),
            ),
        };

        let res = reqwest::Client::new()
            .post(format!("{base}{path}"))
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| RunnerError(format!("linear step: {e}")))?;

        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() {
            // The endpoint's own `{"error": …}` sentence is better than
            // anything this layer could invent, so surface it when present.
            let detail = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
                .unwrap_or_else(|| body.trim().to_string());
            return Err(RunnerError(format!(
                "could not {}: {status} {detail}",
                action.summary()
            )));
        }
        Ok(NodeOutput {
            text: format!("{} — done", action.summary()),
            session: None,
            success: true,
            usage: Usage::default(),
        })
    }

    /// Run a `bash` body through the platform shell in the workspace.
    ///
    /// The script is the value of `-c`, unless it is too big to be one: Linux
    /// refuses a single argument over 128 KiB ("Argument list too long"), and
    /// a step that writes `$ARGUMENTS` into its script grows with its input
    /// (a report's 274 findings did). A big script runs from a temp file
    /// instead, kept outside the workspace so a step that commits with
    /// `git add -A` can't pick it up.
    async fn run_bash(
        &self,
        script: &str,
        timeout: Option<u64>,
        step_env: &StepEnv,
    ) -> Result<NodeOutput, RunnerError> {
        if !bash_script_needs_file(script, &self.shell) {
            return self
                .run_process(
                    self.shell.program.as_str(),
                    &[self.shell.command_flag.as_str(), script],
                    "bash node",
                    timeout,
                    step_env,
                )
                .await;
        }
        use std::io::Write as _;
        let mut file = tempfile::Builder::new()
            .prefix("harness-bash-")
            .suffix(".sh")
            .tempfile()
            .map_err(|e| RunnerError(format!("failed to create temp bash script: {e}")))?;
        file.write_all(script.as_bytes())
            .map_err(|e| RunnerError(format!("failed to write temp bash script: {e}")))?;
        let path = file.path().to_string_lossy().to_string();
        let result = self
            .run_process(
                self.shell.program.as_str(),
                &[path.as_str()],
                "bash node",
                timeout,
                step_env,
            )
            .await;
        drop(file);
        result
    }

    /// Run a `script` body via its runtime (`bun` for TS/JS, `uv` for Python).
    /// The script text is written to a temp file in the workspace so relative
    /// paths resolve there. `uv` injects each dependency with `--with`; `bun`
    /// dependency auto-install is not yet supported (deps must be resolvable
    /// from the workspace).
    async fn run_script(
        &self,
        script: &str,
        runtime: ScriptRuntime,
        deps: &[String],
        timeout: Option<u64>,
        step_env: &StepEnv,
    ) -> Result<NodeOutput, RunnerError> {
        use std::io::Write as _;

        let suffix = match runtime {
            ScriptRuntime::Bun => ".ts",
            ScriptRuntime::Uv => ".py",
        };
        let mut file = tempfile::Builder::new()
            .prefix("harness-script-")
            .suffix(suffix)
            .tempfile_in(&self.workspace)
            .map_err(|e| RunnerError(format!("failed to create temp script file: {e}")))?;
        file.write_all(script.as_bytes())
            .map_err(|e| RunnerError(format!("failed to write temp script: {e}")))?;
        let path = file.path().to_string_lossy().to_string();

        let result = match runtime {
            ScriptRuntime::Bun => {
                self.run_process("bun", &[path.as_str()], "bun script", timeout, step_env)
                    .await
            }
            ScriptRuntime::Uv => {
                let mut args: Vec<&str> = vec!["run"];
                for dep in deps {
                    args.push("--with");
                    args.push(dep.as_str());
                }
                args.push(path.as_str());
                self.run_process("uv", &args, "uv script", timeout, step_env)
                    .await
            }
        };
        // Keep the temp file alive until execution finishes, then clean up.
        drop(file);
        result
    }

    /// Resolve a `command` name to its prompt body. Names are validated to
    /// prevent path traversal; the first matching `<name>.md` across
    /// `command_dirs` wins. Claude-Code-style YAML frontmatter is stripped — it's
    /// metadata (description / argument-hint / allowed-tools), not prompt text,
    /// and its leading `---` would otherwise be mis-parsed by the agent CLIs as a
    /// command-line option.
    fn resolve_command(&self, name: &str) -> Result<String, RunnerError> {
        validate_command_name(name)?;
        let file = format!("{name}.md");
        for dir in &self.command_dirs {
            let path = dir.join(&file);
            if path.is_file() {
                return std::fs::read_to_string(&path)
                    .map(|s| strip_frontmatter(&s))
                    .map_err(|e| RunnerError(format!("failed to read command `{name}`: {e}")));
            }
        }
        // Fall back to a bundled default command (project dirs shadow these).
        if let Some(body) = crate::defaults::default_command(name) {
            return Ok(strip_frontmatter(body));
        }
        Err(RunnerError(format!(
            "command `{name}` not found in {} command dir(s) or bundled defaults",
            self.command_dirs.len()
        )))
    }

    /// Dispatch a prompt to the agent and map its result to a [`NodeOutput`].
    /// When the node declares an `output_format`, a directive instructing the
    /// agent to reply with conforming JSON is appended — so downstream
    /// `$node.output.field` access and `when:` conditions read a stable shape.
    async fn run_prompt(
        &self,
        prompt: String,
        req: &NodeRequest<'_>,
    ) -> Result<NodeOutput, RunnerError> {
        // The layout goes before the task: it describes the ground the agent is
        // standing on, and an agent that reads it after the instructions has
        // already decided where to run `git`.
        // The project's instruction files, right before the task: an agent CLI
        // only finds them from its working directory, which in a multi-repo
        // run has none. A Claude step in a single repo already loads the
        // root `CLAUDE.md` itself.
        let rules = crate::project_rules::preamble(
            &self.workspace,
            &self.env_vars,
            is_claude(req.provider),
        );
        let prompt = if rules.is_empty() {
            prompt
        } else {
            format!("{rules}\n\n{prompt}")
        };
        let layout = workspace_layout_preamble(&self.env_vars);
        let prompt = if layout.is_empty() {
            prompt
        } else {
            format!("{layout}\n\n{prompt}")
        };
        // What earlier runs here kept tripping over, before the task for the
        // same reason as the layout.
        let facts = project_facts_preamble(&self.env_vars);
        let prompt = if facts.is_empty() {
            prompt
        } else {
            format!("{facts}\n\n{prompt}")
        };
        // MCP servers the step asked for: attached when this run's project has
        // them and the step's agent can take them, otherwise said in the
        // prompt so the agent doesn't hunt for tools that aren't there.
        let mcp_supported = crate::mcp_servers::provider_supports_mcp(req.provider);
        let (mut mcp_config, mcp_missing, mcp_session) = if !mcp_supported {
            (
                None,
                req.mcp.iter().map(|u| u.server.clone()).collect(),
                None,
            )
        } else if req.mcp.is_empty() {
            (None, Vec::new(), None)
        } else {
            let opened = crate::mcp_servers::open(req.mcp, req.node_id, &self.env_vars).await;
            (opened.config, opened.missing, opened.session)
        };
        let prompt = match crate::mcp_servers::unavailable_note(&mcp_missing, mcp_supported) {
            Some(note) => format!("{note}\n\n{prompt}"),
            None => prompt,
        };
        // A browser on every agent step that can drive one, so UI work is
        // looked at and not only typechecked: Claude through Playwright's MCP
        // server, omp through its own browser tool. Not something a step asks
        // for, only something it can turn off with `browser: false`, which
        // takes away both the tool and the instructions: told about a browser,
        // an agent uses it, whatever the step is for.
        let screenshots = req
            .vars
            .get("ARTIFACTS_DIR")
            .filter(|d| req.browser && !d.is_empty())
            .map(|d| PathBuf::from(d).join(SCREENSHOTS_DIR));
        let has_browser = match (&screenshots, &self.chromium) {
            (Some(dir), Some(chromium)) if is_claude(req.provider) => {
                let browser = crate::mcp_servers::browser_config(chromium, dir);
                mcp_config = Some(crate::mcp_servers::with_browser(mcp_config.take(), browser));
                true
            }
            (Some(_), Some(_)) => is_omp(req.provider),
            _ => false,
        };
        let prompt = match screenshots.filter(|_| has_browser) {
            Some(dir) => {
                let _ = std::fs::create_dir_all(&dir);
                format!("{}\n\n{prompt}", browser_preamble(&dir))
            }
            None => prompt,
        };
        // Stays last: a schema directive the agent reads before the task it
        // applies to is one it can forget by the time it answers.
        let prompt = match req.output_format {
            Some(schema) => format!("{prompt}{}", output_format_directive(schema)),
            None => prompt,
        };
        // Attribute commits this node makes to the step + provider/model that
        // produced them, so PR history (and the A/B judge) can tell e.g. a
        // `gpt-review-fix` rescue apart from `implement-tasks` work. Git reads
        // GIT_AUTHOR_*/GIT_COMMITTER_* over config, so this overrides the
        // image's global identity for the node's own commits.
        let mut env_vars = self.env_vars.clone();
        apply_commit_identity(&mut env_vars, req.node_id, req.provider, req.model);
        // Which step this is, for the loop guard's hook to ask about.
        env_vars.insert(
            crate::hooks::NODE_ID_ENV.to_string(),
            req.node_id.to_string(),
        );
        let result = self
            .agent
            .run(PromptRequest {
                provider: req.provider.map(str::to_string),
                model: req.model.map(str::to_string),
                effort: req.effort.map(str::to_string),
                prompt,
                cwd: self.workspace.clone(),
                session: req.session.clone(),
                iteration: req.iteration,
                env_vars,
                hooks: req.hooks.cloned(),
                mcp_config,
                progress: req.progress.clone(),
            })
            .await;
        // The step's gateway token stops working the moment the step ends,
        // whether it succeeded or not.
        if let Some(session) = mcp_session {
            session.close().await;
        }
        let result = result.map_err(|e| RunnerError(e.to_string()))?;
        Ok(NodeOutput {
            text: result.text,
            session: result.session,
            success: result.success,
            usage: result.usage,
        })
    }
}

#[async_trait]
impl NodeRunner for LocalRunner {
    async fn execute(&self, req: NodeRequest<'_>) -> Result<NodeOutput, RunnerError> {
        match &req.body {
            NodeBody::Bash(script) => {
                let env = StepEnv::of(req.vars)?;
                self.run_bash(script, req.timeout, &env).await
            }
            NodeBody::Prompt(text) => {
                // Inline prompt text is already substituted by the driver.
                self.run_prompt(text.clone(), &req).await
            }
            NodeBody::Command(name) => {
                let raw = self.resolve_command(name)?;
                let rendered = substitute(&raw, req.vars)
                    .map_err(|e| RunnerError(format!("command `{name}`: {e}")))?;
                self.run_prompt(rendered, &req).await
            }
            NodeBody::Script {
                script,
                runtime,
                deps,
            } => {
                // Script text is already variable-substituted by the driver.
                let env = StepEnv::of(req.vars)?;
                self.run_script(script, *runtime, deps, req.timeout, &env)
                    .await
            }
            // Already substituted by the driver, which has also established
            // that this run has an issue to act on — so a missing `ISSUE_ID`
            // here is a bug in the driver, not a workflow that lacks Linear.
            NodeBody::Linear(action) => {
                let issue = req.vars.get("ISSUE_ID").unwrap_or_default();
                if issue.is_empty() {
                    return Err(RunnerError(
                        "a linear step reached the runner with no ISSUE_ID".to_string(),
                    ));
                }
                self.run_linear(action, issue).await
            }
            // Reads the server makes for the run; the output is the JSON
            // answer, for `$<id>.output.…` downstream.
            NodeBody::Grafana(step) => {
                let proxy = self.integration_proxy("grafana")?;
                let text = proxy
                    .grafana_step(step)
                    .await
                    .map_err(|e| RunnerError(format!("grafana step: {e}")))?;
                Ok(Self::read_output(text))
            }
            NodeBody::Sentry(step) => {
                let proxy = self.integration_proxy("sentry")?;
                let text = proxy
                    .sentry_step(step)
                    .await
                    .map_err(|e| RunnerError(format!("sentry step: {e}")))?;
                Ok(Self::read_output(text))
            }
        }
    }
}

/// Inject a per-node git identity so commits an AI node makes are attributable
/// to the workflow step (and model) that authored them — e.g. distinguishing a
/// `gpt-review-fix` rescue from `implement-tasks` work in an A/B arm. Sets both
/// the author/committer identity (visible in `git log`, blame, and the GitHub
/// PR commit list) and `HARNESS_NODE`/`HARNESS_PROVIDER`/`HARNESS_MODEL` (a
/// machine-readable source for a commit-trailer hook or downstream tooling).
/// These win over the image's global git config because git reads the
/// `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env vars ahead of `user.name`/`user.email`.
fn apply_commit_identity(
    env: &mut HashMap<String, String>,
    node_id: &str,
    provider: Option<&str>,
    model: Option<&str>,
) {
    let provider_model = match (provider, model) {
        (Some(p), Some(m)) => format!("{p}/{m}"),
        (Some(p), None) => p.to_string(),
        (None, Some(m)) => m.to_string(),
        (None, None) => "unknown".to_string(),
    };
    let name = format!("{node_id} ({provider_model})");
    // A configured commit-author email (resolved per-project, else global, from
    // the github credential and passed in as HARNESS_GIT_AUTHOR_EMAIL) wins, so
    // platforms that validate the author against a GitHub account — e.g. Vercel
    // — accept the PR's commits. Node/model provenance stays in the *name*.
    // Falls back to the per-node synthetic address when unset.
    let email = env
        .get("HARNESS_GIT_AUTHOR_EMAIL")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("{node_id}@node.harness"));
    env.insert("GIT_AUTHOR_NAME".into(), name.clone());
    env.insert("GIT_COMMITTER_NAME".into(), name);
    env.insert("GIT_AUTHOR_EMAIL".into(), email.clone());
    env.insert("GIT_COMMITTER_EMAIL".into(), email);
    env.insert("HARNESS_NODE".into(), node_id.to_string());
    env.insert(
        "HARNESS_PROVIDER".into(),
        provider.unwrap_or("").to_string(),
    );
    env.insert("HARNESS_MODEL".into(), model.unwrap_or("").to_string());
}

/// Describe a multi-repo workspace's layout for the agent, or return an empty
/// string for a single-repo run.
///
/// In a multi-repo run the workspace root holds one checkout per repo and is
/// itself **not** a git repository, so a bare `git` or `gh` at the root dies
/// with `fatal: not a git repository (or any parent up to mount point /home)` —
/// a message that names no cause the agent can act on, and one it typically
/// answers by retrying the same command somewhere else.
///
/// It was the most repeated agent-side failure on multi-repo projects, and it
/// kept recurring because the remedy lived only in prose scattered through the
/// bundled workflows: a node whose prompt happened not to repeat it — and every
/// user-authored workflow, which repeats none of it — had nothing to go on.
/// Stating the layout here covers each `prompt`, `command` and loop node of
/// every workflow, bundled or not, since they all funnel through
/// [`LocalRunner::run_prompt`].
///
/// Deliberately silent for single-repo runs, where the root *is* the repository
/// and the whole block would be a warning about a hazard that does not exist.
/// The env var a run's learned project facts arrive in: a JSON array of
/// strings, set by the server for a project that has live facts.
pub const PROJECT_FACTS_ENV: &str = "HARNESS_PROJECT_FACTS";

/// Bounds on the facts block. It is read by every step of every run, so it
/// stays a short list, not a manual.
/// Where, under the run's artifacts, screenshots go. The server keeps this
/// folder after the run and shows it on the run's page.
pub const SCREENSHOTS_DIR: &str = "screenshots";

/// The manifest the agents keep beside their screenshots.
pub const SCREENSHOTS_MANIFEST: &str = "screenshots.json";

/// Claude Code, which is what a step with no provider runs.
fn is_claude(provider: Option<&str>) -> bool {
    provider.is_none_or(|p| p == "claude")
}

/// omp, under any of the names a step can give it.
fn is_omp(provider: Option<&str>) -> bool {
    matches!(provider, Some("pi" | "omp" | "kimi"))
}

/// What a step with a browser is told about it. Conditional on the work: a
/// planning step reads, and a change with nothing visible needs no screenshot.
/// Scripts at or above this size run from a file rather than as `-c`'s
/// value: under Linux's 128 KiB limit for one argument, with room to spare.
const BASH_INLINE_MAX: usize = 100 * 1024;

/// Whether a bash body is too big to pass as one argument. Only a POSIX
/// shell (`-c`) can run a script file this way; `cmd /C` keeps the old path.
fn bash_script_needs_file(script: &str, shell: &Shell) -> bool {
    shell.command_flag == "-c" && script.len() >= BASH_INLINE_MAX
}

/// Largest value passed as an environment variable itself. Linux refuses
/// one environment string over 128 KiB, as it does one argument, and the
/// process would then not start at all.
const ENV_VALUE_MAX: usize = 64 * 1024;
/// What all of a step's values may add up to in its environment, well under
/// the ~2 MiB Linux allows for arguments and environment together. A long
/// workflow carries every earlier step's output.
const ENV_TOTAL_MAX: usize = 512 * 1024;

/// A `bash` or `script` step's view of the run: every value the harness
/// substitutes (see [`harness_dag::VarContext::env`]), as environment
/// variables, so a script can quote them like any other variable.
///
/// A value too big for the environment is written to a file instead, and
/// `<NAME>_FILE` holds its path: `$HARNESS_ARGUMENTS_FILE` when the run's
/// input is a 300 KB report. The files live outside the workspace, so
/// `git add -A` can't commit one, and last as long as this does.
struct StepEnv {
    vars: Vec<(String, String)>,
    _files: Vec<tempfile::NamedTempFile>,
}

impl StepEnv {
    fn of(vars: &harness_dag::VarContext) -> Result<Self, RunnerError> {
        use std::io::Write as _;
        let mut out = Vec::new();
        let mut files = Vec::new();
        let mut total = 0;
        for (name, value) in vars.env() {
            if value.len() <= ENV_VALUE_MAX && total + value.len() <= ENV_TOTAL_MAX {
                total += value.len();
                out.push((name, value));
                continue;
            }
            let mut file = tempfile::Builder::new()
                .prefix("harness-var-")
                .tempfile()
                .map_err(|e| RunnerError(format!("failed to create a file for {name}: {e}")))?;
            file.write_all(value.as_bytes())
                .map_err(|e| RunnerError(format!("failed to write {name} to a file: {e}")))?;
            out.push((
                format!("{name}_FILE"),
                file.path().to_string_lossy().to_string(),
            ));
            files.push(file);
        }
        Ok(Self {
            vars: out,
            _files: files,
        })
    }
}

fn browser_preamble(dir: &std::path::Path) -> String {
    let dir = dir.display();
    format!(
        "## Browser\n\n\
         A headless browser (Chromium) is available in this step. Use it when your \
         work changes or reviews something a user sees: a page, a component, \
         styling or copy.\n\n\
         1. Look at what earlier steps in this run saw: read \
         `{dir}/{SCREENSHOTS_MANIFEST}` and open the images it lists before you \
         start the app. Open each one by its full path, `{dir}/<file name>`, \
         even if its entry gives a shorter path: a relative path is not found \
         from where your tools run. If the manifest is not there, no step has \
         taken a screenshot yet; that is not an error. The screenshots show \
         each view as the last step that changed it \
         left it, so use them: look for what is wrong in them. Start the app \
         only for what they can't tell you: a view nobody has taken, an \
         interaction, a console error, or a view your own step has changed \
         since.\n\
         2. Then, if you need it, start the app's dev server in the background \
         (the command is in CLAUDE.md / AGENTS.md, or package.json) and wait \
         until it answers. Open each page the change affects. Check it at \
         desktop (1440x900) and mobile (390x844) widths, and read the console \
         for errors. Fix what you find, if fixing is your job.\n\
         3. Screenshots are for the person reviewing the pull request: one per \
         view, showing the change.\n\
         \x20  - A *view* is a page in one state at one width: the URL path, \
         what is open or selected that matters to the change (`filter-open`), \
         and desktop or mobile. Its file is `{dir}/<path>[-<state>]-<desktop|mobile>.png`, \
         the path as a slug (`/category/women` is `category-women`): the same \
         view always has the same name. Give the full path; a bare name is \
         saved in the working directory, where it is lost.\n\
         \x20  - If your step changed what a view shows, take it after your \
         change, overwriting the earlier file of that view.\n\
         \x20  - If your step only checks or reviews, take one only of a view \
         nobody has taken yet, or to show a problem you found (put the problem \
         in its `note`). Don't retake a view to show it is unchanged.\n\
         \x20  - Show the change: open the drawer, menu or state it is in. Wait \
         until the page has settled (no animation running, images loaded) \
         before you take it.\n\
         \x20  - For each screenshot, add or replace its entry in the manifest, \
         a JSON array of objects with `file` (the image's full path, \
         `{dir}/<name>.png`, never a relative one), `page` (the URL path only), \
         `view` (the state, or empty), `viewport` (`1440x900` or `390x844`) \
         and `note` (what it shows). One entry per file.\n\
         4. Stop the dev server, if you started one, when you are done.\n\n\
         If the app cannot start here (a missing credential, a service it needs), \
         say so in your output and carry on: that is not a reason to fail the \
         step. Skip all of this for work that changes nothing a user sees."
    )
}

const FACTS_MAX: usize = 12;
const FACT_MAX_CHARS: usize = 300;

/// The learned-facts block every prompt in a project starts with: what earlier
/// runs there kept failing on, and what works instead. Empty when the project
/// has none, so a prompt without facts is byte-identical to before.
fn project_facts_preamble(env: &HashMap<String, String>) -> String {
    let Some(raw) = env.get(PROJECT_FACTS_ENV).filter(|v| !v.trim().is_empty()) else {
        return String::new();
    };
    let Ok(facts) = serde_json::from_str::<Vec<String>>(raw) else {
        return String::new();
    };
    let lines: Vec<String> = facts
        .iter()
        .map(|f| f.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|f| !f.is_empty())
        .take(FACTS_MAX)
        .map(|f| {
            if f.chars().count() > FACT_MAX_CHARS {
                let cut: String = f.chars().take(FACT_MAX_CHARS).collect();
                format!("- {cut}…")
            } else {
                format!("- {f}")
            }
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "## What earlier runs in this repository learned\n\n\
         Earlier runs here kept failing on these, so they were written down. \
         Follow them unless what you see now says otherwise.\n\n{}",
        lines.join("\n")
    )
}

fn workspace_layout_preamble(env: &HashMap<String, String>) -> String {
    let Some(raw) = env.get("HARNESS_REPOS").filter(|v| !v.trim().is_empty()) else {
        return String::new();
    };
    let Ok(repos) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        // Malformed JSON is the server's bug, not the agent's: saying nothing
        // leaves the run exactly as it was before this block existed, whereas a
        // half-rendered layout would send it to a folder that may not be there.
        return String::new();
    };
    let mut rows = Vec::with_capacity(repos.len());
    for repo in &repos {
        let Some(folder) = repo.get("folder").and_then(|v| v.as_str()) else {
            continue;
        };
        let base = repo
            .get("base_branch")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let role = repo.get("role").and_then(|v| v.as_str()).unwrap_or("");
        let mut row = format!("- `{folder}/`");
        if !base.is_empty() {
            row.push_str(&format!(" — base branch `{base}`"));
        }
        if !role.is_empty() {
            row.push_str(&format!(" ({role})"));
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return String::new();
    }
    let list = rows.join("\n");
    format!(
        "## Workspace layout (read before running any command)\n\n\
         This run's working directory is a **multi-repo container**: it holds one \
         checkout per repository and is **not** itself a git repository. `git` and \
         `gh` fail there with \"fatal: not a git repository\" — that error means you \
         are at the root, not that the checkout is broken.\n\n\
         Repositories, relative to the working directory:\n\
         {list}\n\n\
         Run every `git` and `gh` command from inside one of those folders \
         (`cd <folder>` first), and use that repository's own base branch. \
         Build and test commands likewise belong inside the repo that owns them. \
         The full layout, including each remote URL, is the JSON in `$HARNESS_REPOS`."
    )
}

/// Build the instruction appended to a prompt when a node declares an
/// `output_format`. Kept terse and unambiguous so any agent CLI honors it.
fn output_format_directive(schema: &serde_json::Value) -> String {
    let pretty = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    format!(
        "\n\nIMPORTANT: Respond with ONLY a single JSON value that conforms to \
         this JSON schema. No prose, no markdown fences.\n\nSchema:\n{pretty}"
    )
}

/// Strip a leading YAML frontmatter block (`---` … `---`) from a command body,
/// returning the prompt text after it. Tolerates a UTF-8 BOM and CRLF. If there
/// is no well-formed leading frontmatter, the body is returned unchanged.
fn strip_frontmatter(body: &str) -> String {
    let s = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut lines = s.lines();
    // Frontmatter must open with `---` on the very first line.
    if lines.next().map(str::trim_end) != Some("---") {
        return body.to_string();
    }
    let mut rest: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in lines {
        if !closed {
            if line.trim_end() == "---" {
                closed = true;
            }
            continue;
        }
        rest.push(line);
    }
    // No closing delimiter → it wasn't frontmatter; keep the original.
    if !closed {
        return body.to_string();
    }
    rest.join("\n").trim_start().to_string()
}

/// Reject command names that could escape the command directories.
fn validate_command_name(name: &str) -> Result<(), RunnerError> {
    let invalid = name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..");
    if invalid {
        return Err(RunnerError(format!("invalid command name: `{name}`")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use harness_dag::{ContextMode, VarContext};
    use std::path::Path;
    use tempfile::TempDir;

    use super::*;

    /// The browser instruction says when to use it, where screenshots go, and
    /// that an app which will not start is not a failure.
    #[test]
    fn the_browser_instruction_is_conditional_and_names_the_folder() {
        let text = browser_preamble(Path::new("/w/.harness/artifacts/screenshots"));
        assert!(text.contains("when your work changes or reviews something a user sees"));
        assert!(text.contains("`/w/.harness/artifacts/screenshots/screenshots.json`"));
        // Playwright saves a bare file name relative to its working directory,
        // not to --output-dir, so the instruction must ask for the full path.
        assert!(text
            .contains("`/w/.harness/artifacts/screenshots/<path>[-<state>]-<desktop|mobile>.png`"));
        // One screenshot per view: the same view always gets the same name, and
        // a step that only reviews doesn't retake what is already there.
        assert!(text.contains("the same view always has the same name"));
        assert!(text.contains("Don't retake a view to show it is unchanged"));
        assert!(text.contains("Wait until the page has settled"));
        // A later step looks at what earlier ones saw before starting the app.
        assert!(text.contains("open the images it lists before you"));
        // Relative screenshot paths did not resolve for the steps reading them
        // (ecom-task: every review pass failed `Path '.harness/artifacts/…'
        // not found`), so both reading and writing go by the full path.
        assert!(text.contains("by its full path, `/w/.harness/artifacts/screenshots/<file name>`"));
        assert!(text.contains(
            "`file` (the image's full path, `/w/.harness/artifacts/screenshots/<name>.png`, never a relative one)"
        ));
        assert!(text.contains("If the manifest is not there, no step has taken a screenshot yet"));
        assert!(text.contains("Start the app only for what they can't tell you"));
        assert!(text.contains("not a reason to fail the step"));
        assert!(text.contains("Skip all of this for work that changes nothing a user sees"));

        assert!(is_claude(None) && is_claude(Some("claude")));
        assert!(!is_claude(Some("pi")) && !is_claude(Some("codex")));
        assert!(is_omp(Some("pi")) && is_omp(Some("kimi")) && !is_omp(None));
    }

    /// Records the last prompt it received and returns a canned result.
    #[derive(Default)]
    struct MockAgent {
        last_prompt: Mutex<Option<String>>,
        last_hooks: Mutex<Option<harness_dag::NodeHooks>>,
        reply: Mutex<PromptResultSpec>,
    }

    #[derive(Clone)]
    struct PromptResultSpec {
        text: String,
        session: Option<String>,
        success: bool,
    }

    impl Default for PromptResultSpec {
        fn default() -> Self {
            Self {
                text: "agent-reply".into(),
                session: Some("sess-1".into()),
                success: true,
            }
        }
    }

    use crate::{AgentError, PromptResult};

    #[async_trait]
    impl PromptAgent for MockAgent {
        async fn run(&self, req: PromptRequest) -> Result<PromptResult, AgentError> {
            *self.last_prompt.lock().unwrap() = Some(req.prompt.clone());
            *self.last_hooks.lock().unwrap() = req.hooks.clone();
            let spec = self.reply.lock().unwrap().clone();
            Ok(PromptResult {
                text: spec.text,
                session: spec.session,
                usage: Usage {
                    input: Some(10),
                    output: Some(2),
                    ..Usage::default()
                },
                success: spec.success,
            })
        }
    }

    fn request<'a>(body: NodeBody, vars: &'a VarContext) -> NodeRequest<'a> {
        NodeRequest {
            node_id: "n",
            provider: Some("claude"),
            model: Some("sonnet"),
            effort: None,
            context: ContextMode::Shared,
            session: None,
            iteration: 1,
            body,
            timeout: None,
            vars,
            output_format: None,
            hooks: None,
            mcp: &[],
            browser: true,
            progress: None,
        }
    }

    fn runner_at(workspace: &Path, command_dirs: Vec<PathBuf>) -> (LocalRunner, Arc<MockAgent>) {
        let agent = Arc::new(MockAgent::default());
        let runner = LocalRunner::new(workspace.to_path_buf(), command_dirs, agent.clone());
        (runner, agent)
    }

    #[tokio::test]
    async fn bash_captures_stdout_and_succeeds() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        let out = runner
            .execute(request(NodeBody::Bash("echo hello".into()), &vars))
            .await
            .unwrap();
        assert!(out.success);
        assert!(out.text.contains("hello"), "got: {:?}", out.text);
    }

    /// resolve-conflicts-1794902366359: a push's commit message, quotes and
    /// backticks included, pasted into `case "$ARGUMENTS" in` broke the script
    /// before it ran. Read from the environment it is only data.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bash_step_reads_the_run_input_from_its_environment() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![]);
        let input = "feat(web): a market's \"multiple\" answer type\n`optionKeys` → $(rm -rf /)\n";
        let vars = VarContext::new()
            .set("ARGUMENTS", input)
            .set_node_output("epic-start", "{\"found\":true}");
        let script = r#"case "$HARNESS_ARGUMENTS" in
  *dry-run*) echo dry ;;
  *) echo "real: ${#HARNESS_ARGUMENTS} chars" ;;
esac
printf '%s' "$HARNESS_ARGUMENTS" > input.txt
echo "out=$HARNESS_OUTPUT_EPIC_START""#;
        let out = runner
            .execute(request(NodeBody::Bash(script.into()), &vars))
            .await
            .unwrap();
        assert!(out.success, "{}", out.text);
        assert!(out.text.contains("real: "), "{}", out.text);
        assert!(out.text.contains("out={\"found\":true}"), "{}", out.text);
        let written = std::fs::read_to_string(dir.path().join("input.txt")).unwrap();
        assert_eq!(written, input, "the value arrives byte for byte");
    }

    /// A value too big for the environment comes as a file, so the step still
    /// starts and can still read all of it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_value_too_big_for_the_environment_comes_as_a_file() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![]);
        let big = "y".repeat(ENV_VALUE_MAX + 1);
        let vars = VarContext::new().set("ARGUMENTS", big.as_str());
        let script =
            r#"echo "inline=${HARNESS_ARGUMENTS:-unset}"; wc -c < "$HARNESS_ARGUMENTS_FILE""#;
        let out = runner
            .execute(request(NodeBody::Bash(script.into()), &vars))
            .await
            .unwrap();
        assert!(out.success, "{}", out.text);
        assert!(out.text.contains("inline=unset"), "{}", out.text);
        assert!(out.text.contains(&big.len().to_string()), "{}", out.text);
    }

    /// Each value stays under the one-string limit, and all of them under a
    /// total, whatever a run carries; the rest go to files.
    #[test]
    fn the_step_environment_stays_within_what_a_process_accepts() {
        let mut vars = VarContext::new().set("ARGUMENTS", "small");
        // 20 outputs of 40 KiB: each fits, together they don't.
        for i in 0..20 {
            vars = vars.set_node_output(format!("step-{i:02}"), "z".repeat(40 * 1024));
        }
        let env = StepEnv::of(&vars).unwrap();
        let inline: usize = env
            .vars
            .iter()
            .filter(|(k, _)| !k.ends_with("_FILE"))
            .map(|(_, v)| v.len())
            .sum();
        assert!(inline <= ENV_TOTAL_MAX, "{inline} bytes inline");
        assert!(env
            .vars
            .iter()
            .any(|(k, v)| k == "HARNESS_ARGUMENTS" && v == "small"));
        let files: Vec<&String> = env
            .vars
            .iter()
            .filter(|(k, _)| k.ends_with("_FILE"))
            .map(|(_, v)| v)
            .collect();
        assert!(!files.is_empty(), "the overflow goes to files");
        for path in files {
            assert_eq!(std::fs::read_to_string(path).unwrap().len(), 40 * 1024);
        }
    }

    /// A script bigger than one argument may be (a step that writes a large
    /// `$ARGUMENTS` into its body) still runs, in the workspace, and leaves no
    /// file there.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_bash_script_too_big_for_one_argument_still_runs() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        let payload = "x".repeat(300 * 1024);
        let script = format!("cat > input.txt <<'EOF'\n{payload}\nEOF\nwc -c < input.txt; pwd");
        assert!(bash_script_needs_file(&script, &Shell::platform_default()));
        let out = runner
            .execute(request(NodeBody::Bash(script), &vars))
            .await
            .unwrap();
        assert!(out.success, "{}", out.text);
        assert!(
            out.text.contains(&(300 * 1024 + 1).to_string()),
            "{}",
            out.text
        );
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            names.contains(&"input.txt".to_string()),
            "ran in the workspace: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("harness-bash-")),
            "{names:?}"
        );
    }

    #[test]
    fn only_a_big_script_on_a_posix_shell_goes_to_a_file() {
        let bash = Shell {
            program: "bash".into(),
            command_flag: "-c".into(),
        };
        let cmd = Shell {
            program: "cmd".into(),
            command_flag: "/C".into(),
        };
        assert!(!bash_script_needs_file("echo hi", &bash));
        let big = "x".repeat(BASH_INLINE_MAX);
        assert!(bash_script_needs_file(&big, &bash));
        assert!(!bash_script_needs_file(&big, &cmd));
    }

    #[tokio::test]
    async fn bash_nonzero_exit_reports_failure() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        let out = runner
            .execute(request(NodeBody::Bash("exit 3".into()), &vars))
            .await
            .unwrap();
        assert!(!out.success);
    }

    #[test]
    fn commit_identity_attributes_node_and_model() {
        let mut env = std::collections::HashMap::new();
        super::apply_commit_identity(
            &mut env,
            "gpt-review-fix",
            Some("openai-codex"),
            Some("gpt-5.5"),
        );
        assert_eq!(
            env.get("GIT_AUTHOR_NAME").unwrap(),
            "gpt-review-fix (openai-codex/gpt-5.5)"
        );
        assert_eq!(
            env.get("GIT_COMMITTER_NAME").unwrap(),
            env.get("GIT_AUTHOR_NAME").unwrap()
        );
        assert_eq!(
            env.get("GIT_AUTHOR_EMAIL").unwrap(),
            "gpt-review-fix@node.harness"
        );
        assert_eq!(env.get("HARNESS_NODE").unwrap(), "gpt-review-fix");
        assert_eq!(env.get("HARNESS_PROVIDER").unwrap(), "openai-codex");
        assert_eq!(env.get("HARNESS_MODEL").unwrap(), "gpt-5.5");
    }

    #[test]
    fn commit_identity_uses_configured_author_email_keeping_name() {
        let mut env = std::collections::HashMap::new();
        env.insert(
            "HARNESS_GIT_AUTHOR_EMAIL".to_string(),
            "1234+me@users.noreply.github.com".to_string(),
        );
        super::apply_commit_identity(&mut env, "implement-tasks", Some("claude"), Some("opus"));
        // Configured email is used for author + committer…
        assert_eq!(
            env.get("GIT_AUTHOR_EMAIL").unwrap(),
            "1234+me@users.noreply.github.com"
        );
        assert_eq!(
            env.get("GIT_COMMITTER_EMAIL").unwrap(),
            "1234+me@users.noreply.github.com"
        );
        // …but node/model provenance stays in the name.
        assert_eq!(
            env.get("GIT_AUTHOR_NAME").unwrap(),
            "implement-tasks (claude/opus)"
        );
    }

    #[test]
    fn commit_identity_ignores_empty_author_email() {
        let mut env = std::collections::HashMap::new();
        env.insert("HARNESS_GIT_AUTHOR_EMAIL".to_string(), String::new());
        super::apply_commit_identity(&mut env, "implement-tasks", Some("claude"), Some("opus"));
        assert_eq!(
            env.get("GIT_AUTHOR_EMAIL").unwrap(),
            "implement-tasks@node.harness"
        );
    }

    #[test]
    fn commit_identity_handles_missing_model() {
        let mut env = std::collections::HashMap::new();
        super::apply_commit_identity(&mut env, "implement-tasks", Some("cursor"), None);
        assert_eq!(
            env.get("GIT_AUTHOR_NAME").unwrap(),
            "implement-tasks (cursor)"
        );
        assert_eq!(env.get("HARNESS_MODEL").unwrap(), "");
    }

    #[tokio::test]
    async fn prompt_is_dispatched_to_agent() {
        let dir = TempDir::new().unwrap();
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        let out = runner
            .execute(request(NodeBody::Prompt("do the thing".into()), &vars))
            .await
            .unwrap();
        assert!(out.success);
        assert_eq!(out.text, "agent-reply");
        assert_eq!(out.session.as_deref(), Some("sess-1"));
        assert_eq!(out.usage.input, Some(10));
        assert_eq!(
            agent.last_prompt.lock().unwrap().as_deref(),
            Some("do the thing")
        );
    }

    /// The layout block exists to stop `fatal: not a git repository` at the
    /// workspace root, so the test pins what an agent has to be told to avoid
    /// it: which folders exist, and that git belongs inside one.
    #[tokio::test]
    async fn multi_repo_prompt_is_prefixed_with_the_workspace_layout() {
        let dir = TempDir::new().unwrap();
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let repos = serde_json::json!([
            { "folder": "frontend", "url": "https://x/f.git", "base_branch": "main", "role": "primary" },
            { "folder": "backend", "url": "https://x/b.git", "base_branch": "develop" },
        ]);
        let runner = runner.with_env_vars(HashMap::from([(
            "HARNESS_REPOS".to_string(),
            repos.to_string(),
        )]));
        let vars = VarContext::new();

        runner
            .execute(request(NodeBody::Prompt("do the thing".into()), &vars))
            .await
            .unwrap();

        let sent = agent.last_prompt.lock().unwrap().clone().unwrap();
        assert!(
            sent.starts_with("## Workspace layout"),
            "layout must precede the task: {sent:?}"
        );
        assert!(sent.contains("`frontend/`"), "got: {sent:?}");
        assert!(sent.contains("`backend/`"), "got: {sent:?}");
        assert!(sent.contains("base branch `develop`"), "got: {sent:?}");
        assert!(sent.contains("(primary)"), "got: {sent:?}");
        assert!(sent.contains("itself a git repository"), "got: {sent:?}");
        assert!(
            sent.contains("fatal: not a git repository"),
            "got: {sent:?}"
        );
        // The task itself still arrives intact, after the block.
        assert!(sent.ends_with("do the thing"), "got: {sent:?}");
    }

    /// A single-repo run's root *is* the repository, so the warning would be
    /// false. Absent `HARNESS_REPOS` must leave the prompt byte-identical.
    #[tokio::test]
    async fn single_repo_prompt_is_left_alone() {
        let dir = TempDir::new().unwrap();
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        runner
            .execute(request(NodeBody::Prompt("do the thing".into()), &vars))
            .await
            .unwrap();
        assert_eq!(
            agent.last_prompt.lock().unwrap().as_deref(),
            Some("do the thing")
        );
    }

    /// Malformed or empty layout JSON is a server-side bug; the run should
    /// proceed exactly as it did before the block existed rather than be sent
    /// to a folder that might not be there.
    #[test]
    fn unusable_repo_layouts_produce_no_block() {
        for raw in [
            "",
            "   ",
            "not json",
            "[]",
            r#"[{"url":"https://x/f.git"}]"#,
        ] {
            let env = HashMap::from([("HARNESS_REPOS".to_string(), raw.to_string())]);
            assert_eq!(
                super::workspace_layout_preamble(&env),
                "",
                "expected no block for {raw:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_projects_learned_facts_lead_every_prompt() {
        let dir = TempDir::new().unwrap();
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let facts = serde_json::json!(["Run tests with `bun run test`, not `bun test`."]);
        let runner = runner.with_env_vars(HashMap::from([(
            super::PROJECT_FACTS_ENV.to_string(),
            facts.to_string(),
        )]));
        let vars = VarContext::new();
        runner
            .execute(request(NodeBody::Prompt("do the thing".into()), &vars))
            .await
            .unwrap();
        let sent = agent.last_prompt.lock().unwrap().clone().unwrap();
        let block = sent
            .find("## What earlier runs in this repository learned")
            .unwrap();
        let fact = sent.find("- Run tests with `bun run test`").unwrap();
        let task = sent.find("do the thing").unwrap();
        assert!(block < fact && fact < task, "got: {sent:?}");
    }

    #[test]
    fn facts_are_bounded_and_unusable_ones_produce_no_block() {
        for raw in ["", "not json", "[]", r#"["  ", ""]"#, r#"{"a":1}"#] {
            let env = HashMap::from([(super::PROJECT_FACTS_ENV.to_string(), raw.to_string())]);
            assert_eq!(super::project_facts_preamble(&env), "", "{raw:?}");
        }
        let many: Vec<String> = (0..20).map(|i| format!("fact {i}\nwrapped")).collect();
        let long = "x".repeat(400);
        let mut all = many.clone();
        all.insert(0, long);
        let env = HashMap::from([(
            super::PROJECT_FACTS_ENV.to_string(),
            serde_json::to_string(&all).unwrap(),
        )]);
        let block = super::project_facts_preamble(&env);
        assert_eq!(block.lines().filter(|l| l.starts_with("- ")).count(), 12);
        assert!(
            block.contains("- fact 0 wrapped"),
            "whitespace folds into one line"
        );
        assert!(block.contains('…'), "a long fact is cut");
    }

    /// The layout is context, the schema directive is an instruction about the
    /// reply — the reply rule has to stay last, with the task between them.
    #[tokio::test]
    async fn layout_leads_and_output_format_directive_still_trails() {
        let dir = TempDir::new().unwrap();
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let repos = serde_json::json!([{ "folder": "frontend", "base_branch": "main" }]);
        let runner = runner.with_env_vars(HashMap::from([(
            "HARNESS_REPOS".to_string(),
            repos.to_string(),
        )]));
        let schema = serde_json::json!({ "type": "object" });
        let vars = VarContext::new();
        let mut req = request(NodeBody::Prompt("classify this".into()), &vars);
        req.output_format = Some(&schema);

        runner.execute(req).await.unwrap();

        let sent = agent.last_prompt.lock().unwrap().clone().unwrap();
        let layout = sent.find("## Workspace layout").unwrap();
        let task = sent.find("classify this").unwrap();
        let schema_at = sent.find("JSON schema").unwrap();
        assert!(layout < task && task < schema_at, "got: {sent:?}");
    }

    #[tokio::test]
    async fn output_format_directive_is_appended_to_prompt() {
        let dir = TempDir::new().unwrap();
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        let schema = serde_json::json!({ "type": "object" });
        let mut req = request(NodeBody::Prompt("classify this".into()), &vars);
        req.output_format = Some(&schema);

        runner.execute(req).await.unwrap();
        let sent = agent.last_prompt.lock().unwrap().clone().unwrap();
        assert!(sent.starts_with("classify this"));
        assert!(sent.contains("JSON schema"), "got: {sent:?}");
        assert!(sent.contains("\"type\""), "schema not embedded: {sent:?}");
    }

    #[tokio::test]
    async fn command_is_resolved_substituted_and_dispatched() {
        let dir = TempDir::new().unwrap();
        let cmd_dir = dir.path().join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(cmd_dir.join("plan.md"), "plan in $ARTIFACTS_DIR now").unwrap();

        let (runner, agent) = runner_at(dir.path(), vec![cmd_dir]);
        let vars = VarContext::new().set("ARTIFACTS_DIR", "/run/9");
        let out = runner
            .execute(request(NodeBody::Command("plan".into()), &vars))
            .await
            .unwrap();
        assert!(out.success);
        assert_eq!(
            agent.last_prompt.lock().unwrap().as_deref(),
            Some("plan in /run/9 now")
        );
    }

    /// The browser is the builder's choice, not the machine's: a runner given a
    /// Chromium tells a Claude step about it and makes its screenshots folder;
    /// one without (every test runner above, on CI too) adds nothing.
    #[tokio::test]
    async fn a_step_gets_a_browser_only_from_a_runner_given_one() {
        let dir = TempDir::new().unwrap();
        let artifacts = dir.path().join("artifacts");
        let vars = VarContext::new().set("ARTIFACTS_DIR", artifacts.to_string_lossy());
        let body = || NodeBody::Prompt("change the header".into());

        let (runner, agent) = runner_at(dir.path(), vec![]);
        runner.execute(request(body(), &vars)).await.unwrap();
        assert_eq!(
            agent.last_prompt.lock().unwrap().as_deref(),
            Some("change the header")
        );

        let (runner, agent) = runner_at(dir.path(), vec![]);
        let runner = runner.with_browser(Some(PathBuf::from("/usr/bin/chromium")));
        runner.execute(request(body(), &vars)).await.unwrap();
        let prompt = agent.last_prompt.lock().unwrap().clone().unwrap();
        assert!(prompt.starts_with("## Browser"), "{prompt}");
        assert!(prompt.ends_with("change the header"), "{prompt}");
        assert!(artifacts.join(SCREENSHOTS_DIR).is_dir());
    }

    /// `browser: false`: a step that checks a PR title, given a browser and
    /// told to screenshot UI changes, started a dev server and drove pages
    /// for 100 tool calls. Off means no instructions and no tool.
    #[tokio::test]
    async fn a_step_that_turns_the_browser_off_is_not_told_about_one() {
        let dir = TempDir::new().unwrap();
        let artifacts = dir.path().join("artifacts");
        let vars = VarContext::new().set("ARTIFACTS_DIR", artifacts.to_string_lossy());
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let runner = runner.with_browser(Some(PathBuf::from("/usr/bin/chromium")));
        let req = NodeRequest {
            browser: false,
            ..request(NodeBody::Prompt("check the title".into()), &vars)
        };
        runner.execute(req).await.unwrap();
        assert_eq!(
            agent.last_prompt.lock().unwrap().as_deref(),
            Some("check the title")
        );
        assert!(!artifacts.join(SCREENSHOTS_DIR).exists());
    }

    #[tokio::test]
    async fn command_frontmatter_is_stripped_before_dispatch() {
        let dir = TempDir::new().unwrap();
        let cmd_dir = dir.path().join("commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        // Claude-Code-style command: YAML frontmatter then the actual prompt.
        std::fs::write(
            cmd_dir.join("plan-setup.md"),
            "---\ndescription: Setup\nargument-hint: <path>\n---\n\n# Plan Setup\nDo $ARGUMENTS",
        )
        .unwrap();

        let (runner, agent) = runner_at(dir.path(), vec![cmd_dir]);
        let vars = VarContext::new().set("ARGUMENTS", "the thing");
        let out = runner
            .execute(request(NodeBody::Command("plan-setup".into()), &vars))
            .await
            .unwrap();
        assert!(out.success);
        // The dispatched prompt must NOT contain the frontmatter / its `---`.
        assert_eq!(
            agent.last_prompt.lock().unwrap().as_deref(),
            Some("# Plan Setup\nDo the thing")
        );
    }

    #[test]
    fn unix_default_shell_is_bash() {
        let s = Shell::platform_default();
        if cfg!(windows) {
            assert_eq!(s.program, "cmd");
        } else {
            // bash, not /bin/sh (dash) — scripts use `set -o pipefail` etc.
            assert_eq!(s.program, "bash");
        }
    }

    #[test]
    fn strip_frontmatter_handles_present_absent_and_unterminated() {
        assert_eq!(strip_frontmatter("---\na: 1\n---\nbody here"), "body here");
        // No frontmatter → unchanged.
        assert_eq!(strip_frontmatter("# Title\ntext"), "# Title\ntext");
        // Unterminated block → not treated as frontmatter (kept as-is).
        assert_eq!(strip_frontmatter("---\nstill going"), "---\nstill going");
    }

    #[tokio::test]
    async fn command_not_found_errors() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![dir.path().join("commands")]);
        let vars = VarContext::new();
        let err = runner
            .execute(request(NodeBody::Command("missing".into()), &vars))
            .await
            .unwrap_err();
        assert!(err.0.contains("not found"), "got: {}", err.0);
    }

    #[tokio::test]
    async fn command_name_rejects_traversal() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![dir.path().join("commands")]);
        let vars = VarContext::new();
        let err = runner
            .execute(request(NodeBody::Command("../secret".into()), &vars))
            .await
            .unwrap_err();
        assert!(err.0.contains("invalid command name"), "got: {}", err.0);
    }

    #[tokio::test]
    async fn prompt_node_with_hooks_reaches_agent() {
        let dir = TempDir::new().unwrap();
        let (runner, agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        let mut req = request(NodeBody::Prompt("do the thing".into()), &vars);
        let hooks = harness_dag::NodeHooks {
            pre_tool_use: vec![harness_dag::HookRule {
                matcher: Some("Write".into()),
                decision: Some(harness_dag::HookDecision::Deny),
                reason: Some("blocked".into()),
                additional_context: None,
                system_message: None,
            }],
            post_tool_use: vec![],
        };
        req.hooks = Some(&hooks);
        runner.execute(req).await.unwrap();
        assert!(agent.last_hooks.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn drives_a_real_workflow_end_to_end() {
        // The DAG driver + LocalRunner composed: a bash node feeding a prompt node.
        let dir = TempDir::new().unwrap();
        let agent = Arc::new(MockAgent::default());
        let runner = LocalRunner::new(dir.path().to_path_buf(), vec![], agent.clone());

        let yaml = r#"
name: e2e
nodes:
  - id: build
    bash: "echo built"
  - id: summarize
    depends_on: [build]
    prompt: "summarize the build in $ARTIFACTS_DIR"
"#;
        let wf = harness_dag::parse_workflow(yaml).unwrap();
        let vars = VarContext::new().set("ARTIFACTS_DIR", "/run/1");
        let report = harness_dag::run_workflow(&wf, &runner, &vars)
            .await
            .unwrap();

        assert_eq!(report.status, harness_dag::RunStatus::Completed);
        assert!(report.node("build").unwrap().output.contains("built"));
        assert_eq!(report.node("summarize").unwrap().output, "agent-reply");
        // The prompt was rendered before dispatch.
        assert_eq!(
            agent.last_prompt.lock().unwrap().as_deref(),
            Some("summarize the build in /run/1")
        );
    }

    #[tokio::test]
    async fn script_runs_via_bun() {
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![]);
        let vars = VarContext::new();
        let out = runner
            .execute(request(
                NodeBody::Script {
                    script: "console.log('hi from bun script')".into(),
                    runtime: ScriptRuntime::Bun,
                    deps: vec![],
                },
                &vars,
            ))
            .await
            .unwrap();
        assert!(out.success, "got: {:?}", out.text);
        assert!(
            out.text.contains("hi from bun script"),
            "got: {:?}",
            out.text
        );
    }

    #[tokio::test]
    async fn loop_until_bash_converges() {
        // The agent never emits the signal, but `until_bash: exit 0` ends the
        // loop on the first iteration.
        let dir = TempDir::new().unwrap();
        let (runner, _agent) = runner_at(dir.path(), vec![]);
        let yaml = r#"
name: ub
nodes:
  - id: poll
    loop:
      prompt: "keep polling"
      until: NEVER_EMITTED
      max_iterations: 5
      until_bash: "exit 0"
"#;
        let wf = harness_dag::parse_workflow(yaml).unwrap();
        let report = harness_dag::run_workflow(&wf, &runner, &VarContext::new())
            .await
            .unwrap();
        let poll = report.node("poll").unwrap();
        assert_eq!(poll.converged, Some(true));
        assert_eq!(poll.iterations, 1);
    }
}
