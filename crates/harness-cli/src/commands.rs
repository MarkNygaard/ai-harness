use chrono::{DateTime, NaiveDateTime, Utc};
use clap::{ArgAction, Args, Parser, Subcommand};
use harness_server::server::RuntimeLogMetadata;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::writer::MakeWriter;

mod exec;
mod serve;
mod status;

const RUNTIME_LOG_PREFIX: &str = "harness-serve-";
const RUNTIME_LOG_SUFFIX: &str = ".log";

#[derive(Parser)]
#[command(name = "harness", about = "Harness — AI Code Agent Platform")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Config file path
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
}

/// Break-glass account recovery. Cannot turn authentication off — nothing can.
#[derive(Subcommand)]
pub enum AdminAction {
    /// Create an administrator, or promote an existing account and set its password
    Create {
        #[arg(long)]
        email: String,
        /// Display name; defaults to the email
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        password: String,
    },
}

/// What a workflow run may do to Linear.
///
/// No action names a project, a workspace or a token. The run's grant says
/// which project it speaks for, and the server resolves that to a connection
/// exactly as the poller would — so an epic's sub-issues cannot land in a
/// workspace its build runs never watch, and a run cannot name somebody else's.
/// What a workflow run may read from Grafana. Read-only; the server holds the
/// token and forwards the request (see `harness_server::grafana_cli`).
#[derive(Subcommand)]
pub enum GrafanaAction {
    /// Read one Grafana API path, e.g. "api/datasources" or
    /// "api/datasources/proxy/uid/<uid>/loki/api/v1/query". Prints Grafana's JSON
    Get {
        /// The path under the Grafana URL
        path: String,
        /// A query parameter, as key=value; repeatable
        #[arg(short = 'p', long = "param", value_parser = parse_key_value)]
        params: Vec<(String, String)>,
    },
    /// Run a LogQL query against a Loki datasource. Prints Loki's JSON
    Loki(GrafanaQueryArgs),
    /// Run a PromQL query against a Prometheus datasource. Prints its JSON
    Prometheus(GrafanaQueryArgs),
}

/// One query. Without --start/--end it is an instant query.
#[derive(Args)]
pub struct GrafanaQueryArgs {
    /// The LogQL or PromQL expression
    pub query: String,
    /// Instant query time: now, now-1h (s/m/h/d/w), Unix seconds or RFC 3339
    /// (default: now)
    #[arg(long)]
    pub time: Option<String>,
    /// Range query start: now-7d, Unix seconds or RFC 3339
    #[arg(long)]
    pub start: Option<String>,
    /// Range query end (default: now)
    #[arg(long)]
    pub end: Option<String>,
    /// Range query resolution, e.g. "1h" or "3600"
    #[arg(long)]
    pub step: Option<String>,
    /// Loki only: the most log lines to return
    #[arg(long)]
    pub limit: Option<u32>,
    /// The datasource's name or uid (default: the default one of its kind)
    #[arg(long)]
    pub datasource: Option<String>,
}

impl GrafanaQueryArgs {
    fn into_query(self) -> harness_server::grafana_cli::Query {
        harness_server::grafana_cli::Query {
            expr: self.query,
            time: self.time,
            start: self.start,
            end: self.end,
            step: self.step,
            limit: self.limit,
            datasource: self.datasource,
        }
    }
}

/// What a workflow run may read from Sentry: the connected organization,
/// read-only (see `harness_server::sentry_cli`).
#[derive(Subcommand)]
pub enum SentryAction {
    /// Search issues (Sentry search syntax; default "is:unresolved"), limited
    /// to the project's Sentry project when it has one. Prints Sentry's JSON
    Issues {
        /// e.g. "is:unresolved level:error release:1.4.2"
        #[arg(long)]
        query: Option<String>,
        /// date, new, freq or user
        #[arg(long)]
        sort: Option<String>,
        /// How far back, e.g. "24h" or "14d"
        #[arg(long)]
        period: Option<String>,
        /// At most 100 (default 25)
        #[arg(long)]
        limit: Option<u32>,
    },
    /// One issue, or with --latest-event its latest event and stack trace
    Issue {
        /// The issue's id (the number in its URL)
        id: String,
        #[arg(long)]
        latest_event: bool,
    },
    /// Read one Sentry API path; "{org}" is replaced with the organization,
    /// e.g. "api/0/organizations/{org}/events/". Prints Sentry's JSON
    Get {
        path: String,
        /// A query parameter, as key=value; repeatable
        #[arg(short = 'p', long = "param", value_parser = parse_key_value)]
        params: Vec<(String, String)>,
    },
}

fn parse_key_value(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| format!("`{s}` is not key=value"))
}

/// What a workflow run may do with S3: put a file in its project's folder.
#[derive(Subcommand)]
pub enum S3Action {
    /// Upload a file. Prints the object as JSON
    Upload {
        /// The file to upload, e.g. "$ARTIFACTS_DIR/production.tar.gz"
        file: PathBuf,
        /// Object name under the project's folder; default: <date>/<file name>
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum LinearAction {
    /// File a sub-issue under an epic, in the epic's own team
    CreateSubIssue {
        /// The epic's Linear id (not its `AIH-12` identifier)
        #[arg(long)]
        parent: String,
        #[arg(long)]
        title: String,
        /// Body markdown; use --description-file for anything with newlines
        #[arg(long, conflicts_with = "description_file")]
        description: Option<String>,
        /// Read the body from a file — the usual case, since acceptance
        /// criteria are written by a planning step into an artifact
        #[arg(long)]
        description_file: Option<PathBuf>,
        /// Workflow state to file it into; omitted = the team's default
        #[arg(long)]
        state: Option<String>,
        /// Label id to attach; repeatable
        #[arg(long = "label")]
        labels: Vec<String>,
    },
    /// File a standalone issue in a team of the project's workspace — how a
    /// workflow hands a result such as a report to people. Prints the issue
    CreateIssue {
        /// The team's key (e.g. ECOM), name or id
        #[arg(long)]
        team: String,
        #[arg(long)]
        title: String,
        /// Body markdown; use --description-file for anything with newlines
        #[arg(long, conflicts_with = "description_file")]
        description: Option<String>,
        /// Read the body from a file, such as a report an earlier step wrote
        #[arg(long)]
        description_file: Option<PathBuf>,
        /// Status to file it in, by name; omitted = the team's default
        #[arg(long)]
        state: Option<String>,
        /// Label name; repeatable
        #[arg(long = "label")]
        labels: Vec<String>,
    },
    /// Move an issue to a workflow state
    MoveState {
        #[arg(long)]
        issue: String,
        #[arg(long)]
        state: String,
        /// Set the cycle in the same update: `current`, `next` (the team's
        /// upcoming cycle), `none`, or a cycle number. Omitted = unchanged
        #[arg(long)]
        cycle: Option<String>,
    },
    /// Replace an issue's description, set its cycle, or both. Nothing else
    /// about the issue changes
    Update {
        /// The issue's id or identifier, e.g. ECOM-12
        #[arg(long)]
        issue: String,
        /// The new description in full; use --description-file for anything
        /// with newlines
        #[arg(long, conflicts_with = "description_file")]
        description: Option<String>,
        /// Read the new description from a file
        #[arg(long)]
        description_file: Option<PathBuf>,
        /// `current`, `next` (the team's upcoming cycle), `none`, or a cycle
        /// number
        #[arg(long)]
        cycle: Option<String>,
    },
    /// Set who an issue is assigned to, by their Linear email, or clear it
    /// with `none`. Prints the issue and its new assignee as JSON
    Assign {
        /// The issue's id or identifier, e.g. ECOM-12
        #[arg(long)]
        issue: String,
        /// A workspace member's email, or `none`
        #[arg(long)]
        assignee: String,
    },
    /// Comment on an issue — the epic ledger
    Comment {
        #[arg(long)]
        issue: String,
        #[arg(long, conflicts_with = "body_file")]
        body: Option<String>,
        #[arg(long)]
        body_file: Option<PathBuf>,
    },
    /// Print one issue's team, state, parent, labels, cycle and blocking
    /// relations (`blocked_by`, `blocks`) as JSON
    Issue {
        #[arg(long)]
        issue: String,
    },
    /// Print a team's issues as JSON, newest first — for a step that triages
    /// them. Read-only
    Issues {
        /// The team's key (e.g. ECOM), name or id
        #[arg(long)]
        team: String,
        /// Only issues in this status, by name
        #[arg(long)]
        state: Option<String>,
        /// `none` for unassigned issues, or an email address
        #[arg(long)]
        assignee: Option<String>,
        /// Only issues with this label; repeatable (all must match). A
        /// trailing `*` matches a prefix, and a group's name matches its labels
        #[arg(long = "label")]
        labels: Vec<String>,
        /// Only issues without this label; repeatable, same patterns
        #[arg(long = "without-label")]
        without_labels: Vec<String>,
        /// Only issues in this cycle: `current`, `next`, a cycle number, or
        /// `none` for issues in no cycle
        #[arg(long)]
        cycle: Option<String>,
        /// At most this many issues (default 25, at most 100)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Add or remove an issue's labels by name. Never creates a label
    Label {
        /// The issue's id or identifier, e.g. ECOM-12
        #[arg(long)]
        issue: String,
        /// Label to add; repeatable
        #[arg(long)]
        add: Vec<String>,
        /// Label to remove; repeatable
        #[arg(long)]
        remove: Vec<String>,
    },
    /// Print every comment on an issue as JSON, oldest first: `id`, `author`,
    /// `is_harness`, `created_at`, `parent_id`, `body`. Read-only
    Comments {
        /// The issue's id or identifier, e.g. ECOM-12
        #[arg(long)]
        issue: String,
    },
    /// Print an epic's sub-issues as JSON, in board order
    Children {
        #[arg(long)]
        issue: String,
    },
    /// Give up an issue — clear its delegate so the poller stops offering it
    Release {
        #[arg(long)]
        issue: String,
    },
    /// Print the state id a finished epic moves to, per its binding
    EpicReviewState,
    /// Print the state id a piece must be moved to in order to be built
    ReadyState {
        /// The piece whose build column to read; omit to use this run's own
        #[arg(long)]
        issue: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum Command {
    /// Start the App Server
    Serve {
        /// Transport mode (overrides config file; defaults to config value or "http")
        #[arg(long)]
        transport: Option<String>,
        /// HTTP port (only for http/websocket transport)
        #[arg(long)]
        port: Option<u16>,
        /// Project root used by server-side scans (GC/health)
        #[arg(long)]
        project_root: Option<PathBuf>,
        /// Register a named project at startup (repeatable, format: name=path)
        #[arg(long = "project", value_name = "NAME=PATH")]
        projects: Vec<String>,
        /// Default project name when --project flags are used
        #[arg(long)]
        default_project: Option<String>,
    },

    /// Start MCP Server mode (JSON-RPC over stdio)
    McpServer,

    /// Recover administrator access to a harness that has accounts
    ///
    /// Signing in can be turned on but never off, so this exists to make that
    /// one-way door a safeguard rather than a trap. It needs a shell on the
    /// server, which is the correct bar.
    Admin {
        #[command(subcommand)]
        action: AdminAction,
    },
    /// Read and write Linear as the harness app (used by workflow steps)
    Linear {
        #[command(subcommand)]
        action: LinearAction,
    },
    /// Ask the harness's loop guard whether this step has a redirect waiting
    /// (used by the agents' tool hooks inside a run; prints nothing otherwise)
    Guard {
        /// `claude` prints a Claude Code PostToolUse hook answer; `plain`
        /// prints the note itself.
        #[arg(long, default_value = "plain")]
        format: String,
    },
    /// Read the connected Grafana: queries and lookups (used by workflow steps)
    Grafana {
        #[command(subcommand)]
        action: GrafanaAction,
    },
    /// Read the connected Sentry: issues, events and traces (used by workflow steps)
    Sentry {
        #[command(subcommand)]
        action: SentryAction,
    },
    /// Upload to the project's S3 folder (used by workflow steps)
    S3 {
        #[command(subcommand)]
        action: S3Action,
    },
    /// Rename the run this step belongs to, once it knows what it is working on
    /// (used by workflow steps)
    Title {
        /// The new title: one line, at most 200 characters
        title: String,
    },
    /// Print the failed steps of the run this step belongs to, as JSON: each
    /// step's id, the runner's note, the end of its output and a likely cause
    /// (used by workflow steps that report a failure)
    Failures,
    /// Run untrusted code from the target with no network, a clean
    /// environment, resource limits, and writes only to a scratch folder.
    /// Refuses to run where the kernel can't enforce all of that.
    Sandbox(SandboxArgs),

    /// Execute a prompt non-interactively
    Exec {
        /// The prompt to execute
        prompt: String,
        /// Project directory
        #[arg(long)]
        project: Option<PathBuf>,
        /// Agent to use
        #[arg(long, default_value = "auto")]
        agent: String,
        /// Optional model override
        #[arg(long)]
        model: Option<String>,
        /// Sandbox mode hint injected into the exec prompt
        #[arg(long, default_value = "workspace-write")]
        sandbox_mode: String,
        /// Optional output file for final response
        #[arg(long)]
        output_file: Option<PathBuf>,
        /// Refuse execution from sudo/root context by default
        #[arg(long, default_value_t = true, action = ArgAction::Set)]
        drop_sudo: bool,
        /// Require this local OS user for execution
        #[arg(long)]
        unprivileged_user: Option<String>,
        /// Allowed human GitHub actors (comma-separated)
        #[arg(long, value_delimiter = ',')]
        allow_users: Vec<String>,
        /// Allowed bot GitHub actors (comma-separated)
        #[arg(long, value_delimiter = ',')]
        allow_bots: Vec<String>,
        /// GitHub actor identity used with allow lists
        #[arg(long)]
        actor: Option<String>,
    },

    /// Run a workflow DAG locally and print a per-node summary. The workflow may
    /// be a path to a YAML file or a bundled/project workflow name; omit it to run
    /// the default pipeline.
    Run {
        /// Workflow: a `.yaml` path, or a bundled/project workflow name
        /// (defaults to the bundled standard pipeline)
        workflow: Option<PathBuf>,
        /// Workspace directory (defaults to the current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Base branch exposed as `$BASE_BRANCH` and used for worktree isolation
        #[arg(long, default_value = "main")]
        base_branch: String,
        /// Free-form text exposed as `$ARGUMENTS` / `$USER_MESSAGE`
        #[arg(long, default_value = "")]
        args: String,
        /// Use real agents (Claude) instead of the built-in echo agent
        #[arg(long)]
        real: bool,
        /// Sandbox mode for real CLI agents
        #[arg(long, default_value = "danger-full-access")]
        sandbox: String,
        /// Run inside an isolated git worktree of the workspace (removed after)
        #[arg(long)]
        worktree: bool,
        /// Postgres URL to persist the run (else `$HARNESS_DATABASE_URL`)
        #[arg(long)]
        database_url: Option<String>,
    },

    /// Rule engine commands
    Rule {
        #[command(subcommand)]
        cmd: RuleCommand,
    },

    /// Starlark execpolicy commands
    #[command(name = "execpolicy")]
    ExecPolicy {
        #[command(subcommand)]
        cmd: ExecPolicyCommand,
    },

    /// PR orchestration — implement issue and manage PR review loop
    Pr {
        #[command(subcommand)]
        cmd: PrCommand,
    },

    /// Display the current version
    Version,

    /// Show live server health, queue, and workflow runtime status
    Status {
        /// Server base URL. Defaults to server.http_addr from config.
        #[arg(long)]
        url: Option<String>,
        /// Filter runtime workflow tree to one project_id.
        #[arg(long)]
        project_id: Option<String>,
        /// Maximum workflow rows requested from the runtime tree endpoint.
        #[arg(long, default_value_t = 20)]
        runtime_limit: i64,
        /// Print raw combined JSON instead of a compact text summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum RuleCommand {
    /// Load rules for a project
    Load {
        /// Project directory
        #[arg(default_value = ".")]
        project: PathBuf,
    },
    /// Check project for violations
    Check {
        /// Project directory
        #[arg(default_value = ".")]
        project: PathBuf,
        /// Automatically apply fix_pattern replacements for violations that have one
        #[arg(long)]
        auto_fix: bool,
    },
}

#[derive(Subcommand)]
pub enum ExecPolicyCommand {
    /// Check a command against Starlark policy rules
    Check {
        /// Paths to policy files (repeatable). Falls back to `rules.exec_policy_paths`.
        #[arg(short = 'r', long = "rules", value_name = "PATH")]
        rules: Vec<PathBuf>,
        /// Optional requirements.toml path. Falls back to `rules.requirements_path` when omitted.
        #[arg(long, value_name = "PATH")]
        requirements: Option<PathBuf>,
        /// Resolve absolute executables against basename rules.
        #[arg(long)]
        resolve_host_executables: bool,
        /// Pretty-print JSON output.
        #[arg(long)]
        pretty: bool,
        /// Command tokens to evaluate.
        #[arg(
            value_name = "COMMAND",
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        command: Vec<String>,
    },
}

#[derive(Args)]
pub struct LoopArgs {
    /// Seconds to wait between review rounds (for CI and review bots)
    #[arg(long, default_value = "120")]
    pub wait: u64,
    /// Maximum number of review rounds
    #[arg(long, default_value = "8")]
    pub max_rounds: u32,
    /// Project directory
    #[arg(long, default_value = ".")]
    pub project: std::path::PathBuf,
}

#[derive(Subcommand)]
pub enum PrCommand {
    /// Implement a GitHub issue, create a PR, then run the review loop
    Fix {
        /// GitHub issue number
        issue: u64,
        #[command(flatten)]
        args: LoopArgs,
    },
    /// Run the review loop for an existing PR
    Loop {
        /// GitHub PR number
        pr: u64,
        #[command(flatten)]
        args: LoopArgs,
    },
}

fn configured_rule_engine(
    config: &harness_core::config::HarnessConfig,
) -> harness_rules::engine::RuleEngine {
    let mut engine = harness_rules::engine::RuleEngine::new();
    engine.configure_sources(
        config.rules.discovery_paths.clone(),
        config.rules.builtin_path.clone(),
        config.rules.requirements_path.clone(),
    );
    engine
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigSource {
    Flag(PathBuf),
    Discovered(PathBuf),
    BuiltInDefaults,
}

#[derive(Clone)]
struct TeeMakeWriter {
    runtime_log_file: Option<Arc<Mutex<File>>>,
}

struct TeeWriter {
    stderr: io::Stderr,
    runtime_log_file: Option<Arc<Mutex<File>>>,
}

impl<'a> MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            stderr: io::stderr(),
            runtime_log_file: self.runtime_log_file.clone(),
        }
    }
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stderr.write_all(buf)?;
        if let Some(file) = &self.runtime_log_file {
            let mut guard = match file.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.write_all(buf)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stderr.flush()?;
        if let Some(file) = &self.runtime_log_file {
            let mut guard = match file.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.flush()?;
        }
        Ok(())
    }
}

struct LoggingBootstrap {
    runtime_logs: RuntimeLogMetadata,
    runtime_log_file: Option<Arc<Mutex<File>>>,
    setup_warning: Option<String>,
    retention_warnings: Vec<String>,
}

fn load_config(
    config_path: Option<&Path>,
) -> anyhow::Result<(harness_core::config::HarnessConfig, ConfigSource)> {
    if let Some(config_path) = config_path {
        let content = fs::read_to_string(config_path)?;
        let mut config: harness_core::config::HarnessConfig = toml::from_str(&content)?;
        if let Some(dir) = config_path.parent() {
            config.rebase_relative_paths(dir);
        }
        return Ok((config, ConfigSource::Flag(config_path.to_path_buf())));
    }

    if let Some(discovered) = harness_core::config::dirs::find_config_file() {
        let content = fs::read_to_string(&discovered)?;
        let mut config: harness_core::config::HarnessConfig = toml::from_str(&content)?;
        if let Some(dir) = discovered.parent() {
            config.rebase_relative_paths(dir);
        }
        return Ok((config, ConfigSource::Discovered(discovered)));
    }

    Ok((
        harness_core::config::HarnessConfig::default(),
        ConfigSource::BuiltInDefaults,
    ))
}

fn init_tracing(bootstrap: &LoggingBootstrap) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_timer(tracing_subscriber::fmt::time::ChronoLocal::new(
            "%Y-%m-%dT%H:%M:%S%.3f%:z".to_string(),
        ))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "harness=info,warn".into()),
        )
        .with_writer(TeeMakeWriter {
            runtime_log_file: bootstrap.runtime_log_file.clone(),
        })
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to initialize tracing subscriber: {error}"))
}

fn log_config_source(source: &ConfigSource) {
    match source {
        ConfigSource::Flag(path) => {
            tracing::info!("config loaded from --config flag: {}", path.display());
        }
        ConfigSource::Discovered(path) => {
            tracing::info!("config loaded from {}", path.display());
        }
        ConfigSource::BuiltInDefaults => {
            tracing::warn!("no config file found, using built-in defaults");
        }
    }
}

fn log_runtime_log_status(bootstrap: &LoggingBootstrap) {
    match bootstrap.runtime_logs.state {
        harness_server::server::RuntimeLogState::Enabled => {
            if let Some(path) = bootstrap.runtime_logs.active_path.as_ref() {
                tracing::info!(
                    path = %path.display(),
                    retention_days = bootstrap.runtime_logs.retention_days,
                    "runtime logs persisted to file"
                );
            }
            for warning in &bootstrap.retention_warnings {
                tracing::warn!(warning = %warning, "runtime log retention cleanup skipped an entry");
            }
        }
        harness_server::server::RuntimeLogState::Degraded => {
            tracing::warn!(
                path_hint = bootstrap
                    .runtime_logs
                    .path_hint
                    .as_deref()
                    .unwrap_or("logs"),
                retention_days = bootstrap.runtime_logs.retention_days,
                error = bootstrap
                    .setup_warning
                    .as_deref()
                    .unwrap_or("unknown setup error"),
                "runtime log persistence unavailable; continuing with console logging only"
            );
        }
        harness_server::server::RuntimeLogState::Disabled => {}
    }
}

fn prepare_logging(
    command: &Command,
    config: &harness_core::config::HarnessConfig,
) -> LoggingBootstrap {
    match command {
        Command::Serve { .. } => prepare_runtime_logs(config, Utc::now()),
        _ => LoggingBootstrap {
            runtime_logs: RuntimeLogMetadata::disabled(config.observe.log_retention_days),
            runtime_log_file: None,
            setup_warning: None,
            retention_warnings: Vec::new(),
        },
    }
}

fn prepare_runtime_logs(
    config: &harness_core::config::HarnessConfig,
    started_at: DateTime<Utc>,
) -> LoggingBootstrap {
    let retention_days = config.observe.log_retention_days;
    let log_path = runtime_log_path(&config.server.data_dir, started_at, std::process::id());
    let path_hint = RuntimeLogMetadata::public_path_hint(&log_path);

    match open_runtime_log_file(&log_path, retention_days, started_at) {
        Ok((file, retention_warnings)) => LoggingBootstrap {
            runtime_logs: RuntimeLogMetadata::enabled(log_path, retention_days),
            runtime_log_file: Some(Arc::new(Mutex::new(file))),
            setup_warning: None,
            retention_warnings,
        },
        Err(error) => LoggingBootstrap {
            runtime_logs: RuntimeLogMetadata::degraded(Some(path_hint), retention_days),
            runtime_log_file: None,
            setup_warning: Some(error.to_string()),
            retention_warnings: Vec::new(),
        },
    }
}

fn runtime_log_path(data_dir: &Path, started_at: DateTime<Utc>, pid: u32) -> PathBuf {
    data_dir.join("logs").join(format!(
        "{RUNTIME_LOG_PREFIX}{}-pid{pid}{RUNTIME_LOG_SUFFIX}",
        started_at.format("%Y%m%dT%H%M%SZ")
    ))
}

fn open_runtime_log_file(
    log_path: &Path,
    retention_days: u32,
    started_at: DateTime<Utc>,
) -> io::Result<(File, Vec<String>)> {
    let logs_dir = log_path
        .parent()
        .ok_or_else(|| io::Error::other("runtime log path missing parent directory"))?;
    fs::create_dir_all(logs_dir)?;
    let retention_warnings = purge_stale_runtime_logs(logs_dir, retention_days, started_at);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    Ok((file, retention_warnings))
}

fn purge_stale_runtime_logs(
    logs_dir: &Path,
    retention_days: u32,
    now: DateTime<Utc>,
) -> Vec<String> {
    purge_stale_runtime_logs_with(logs_dir, retention_days, now, |path| fs::remove_file(path))
}

fn purge_stale_runtime_logs_with(
    logs_dir: &Path,
    retention_days: u32,
    now: DateTime<Utc>,
    mut remove_file: impl FnMut(&Path) -> io::Result<()>,
) -> Vec<String> {
    if !logs_dir.exists() {
        return Vec::new();
    }

    let mut warnings = Vec::new();
    let cutoff = now - chrono::Duration::days(i64::from(retention_days));
    let entries = match fs::read_dir(logs_dir) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!(
                "failed to scan runtime log directory {}: {error}",
                logs_dir.display()
            ));
            return warnings;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!(
                    "failed to read runtime log directory entry in {}: {error}",
                    logs_dir.display()
                ));
                continue;
            }
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(started_at) = parse_runtime_log_started_at(file_name) else {
            continue;
        };
        if started_at < cutoff {
            if let Err(error) = remove_file(&path) {
                warnings.push(format!(
                    "failed to delete stale runtime log {}: {error}",
                    path.display()
                ));
            }
        }
    }

    warnings
}

fn parse_runtime_log_started_at(file_name: &str) -> Option<DateTime<Utc>> {
    let trimmed = file_name
        .strip_prefix(RUNTIME_LOG_PREFIX)?
        .strip_suffix(RUNTIME_LOG_SUFFIX)?;
    let (timestamp, _) = trimmed.rsplit_once("-pid")?;
    let naive = NaiveDateTime::parse_from_str(timestamp, "%Y%m%dT%H%M%SZ").ok()?;
    Some(DateTime::from_naive_utc_and_offset(naive, Utc))
}

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    // The sandbox reads no config and logs nothing of its own: its output
    // is the sandboxed command's.
    if let Command::Sandbox(args) = cli.command {
        std::process::exit(run_sandbox(args));
    }
    let (mut config, config_source) = load_config(cli.config.as_deref())?;
    // Apply env var overrides for all subcommands so that HARNESS_DATA_DIR,
    // HARNESS_PROJECT_ROOT, etc. are respected by gc, rule check, and skill
    // commands — not just `serve`.
    config.apply_env_overrides()?;
    harness_core::db::configure_pg_pool_from_server(&config.server);
    let logging = prepare_logging(&cli.command, &config);
    init_tracing(&logging)?;
    log_config_source(&config_source);
    log_runtime_log_status(&logging);

    match cli.command {
        Command::Admin { action } => {
            let AdminAction::Create {
                email,
                name,
                password,
            } = action;
            let Some(db) = config.server.database_url.clone() else {
                anyhow::bail!(
                    "no database configured — set server.database_url or HARNESS_DATABASE_URL"
                );
            };
            let message = harness_server::admin::create_or_promote_admin(
                &db,
                &email,
                name.as_deref(),
                &password,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
            println!("{message}");
        }
        Command::Linear { action } => {
            // No database, no key: the run's grant is the authentication, and
            // the server holds the credentials. See `harness_server::linear_cli`.
            let message = run_linear_action(action).await?;
            println!("{message}");
        }
        Command::Guard { format } => {
            // A hook must never break the step it runs in: no note, no
            // output, and every failure is silent. See `harness_server::guard_cli`.
            if let Some(out) = harness_server::guard_cli::answer(&format).await {
                println!("{out}");
            }
        }
        Command::Sandbox(_) => unreachable!("handled before the config loads"),
        Command::Grafana { action } => {
            // Same grant as `harness linear`; the server adds the token and
            // allows only reads. See `harness_server::grafana_cli`.
            use harness_server::grafana_cli::{self, QueryKind};
            let answer = match action {
                GrafanaAction::Get { path, params } => grafana_cli::get(&path, &params).await,
                GrafanaAction::Loki(args) => {
                    grafana_cli::query(QueryKind::Loki, &args.into_query()).await
                }
                GrafanaAction::Prometheus(args) => {
                    grafana_cli::query(QueryKind::Prometheus, &args.into_query()).await
                }
            }
            .map_err(|e| anyhow::anyhow!(e))?;
            println!("{answer}");
        }
        Command::Sentry { action } => {
            // Same grant as `harness grafana`; the server adds the token and
            // allows only reads of the connected organization.
            use harness_server::sentry_cli;
            let answer = match action {
                SentryAction::Issues {
                    query,
                    sort,
                    period,
                    limit,
                } => {
                    sentry_cli::issues(&sentry_cli::IssueSearch {
                        query,
                        sort,
                        period,
                        limit,
                    })
                    .await
                }
                SentryAction::Issue { id, latest_event } => {
                    sentry_cli::issue(&id, latest_event).await
                }
                SentryAction::Get { path, params } => sentry_cli::get(&path, &params).await,
            }
            .map_err(|e| anyhow::anyhow!(e))?;
            println!("{answer}");
        }
        Command::S3 {
            action: S3Action::Upload { file, name },
        } => {
            // Same grant as `harness linear`; the server signs, the key stays
            // there. See `harness_server::s3`.
            let message = harness_server::s3_cli::upload(&file, name.as_deref())
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("{message}");
        }
        Command::Failures => {
            // Same grant as `harness linear`: a step only ever reads its own
            // run. See `harness_server::failures_cli`.
            let failed = harness_server::failures_cli::list()
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("{failed}");
        }
        Command::Title { title } => {
            // Same grant as `harness linear`, which names the run: a step can
            // only ever rename its own. See `harness_server::title_cli`.
            let message = harness_server::title_cli::set(&title)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("{message}");
        }
        Command::Serve {
            transport,
            port,
            project_root,
            projects,
            default_project,
        } => {
            serve::run(
                config,
                transport,
                port,
                project_root,
                projects,
                default_project,
                logging.runtime_logs.clone(),
            )
            .await?;
        }

        Command::McpServer => {
            crate::cmd::mcp_server::run(config.clone()).await?;
        }

        Command::Exec {
            prompt,
            project,
            agent,
            model,
            sandbox_mode,
            output_file,
            drop_sudo,
            unprivileged_user,
            allow_users,
            allow_bots,
            actor,
        } => {
            exec::run(
                config,
                prompt,
                project,
                agent,
                model,
                sandbox_mode,
                output_file,
                drop_sudo,
                unprivileged_user,
                allow_users,
                allow_bots,
                actor,
            )
            .await?;
        }

        Command::Run {
            workflow,
            workspace,
            base_branch,
            args,
            real,
            sandbox,
            worktree,
            database_url,
        } => {
            let sandbox =
                harness_runner::parse_sandbox(&sandbox).map_err(|e| anyhow::anyhow!(e))?;
            let workspace = workspace
                .or_else(|| std::env::current_dir().ok())
                .ok_or_else(|| anyhow::anyhow!("could not determine workspace directory"))?;
            let opts = harness_runner::RunOptions {
                workflow: workflow
                    .unwrap_or_else(|| PathBuf::from(harness_runner::DEFAULT_WORKFLOW)),
                workspace,
                base_branch,
                arguments: args,
                real,
                sandbox,
                config: cli.config.clone(),
                worktree,
                database_url,
            };
            let report = harness_runner::execute_run(opts)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            if !matches!(report.status, harness_dag::RunStatus::Completed) {
                anyhow::bail!("run finished with status {:?}", report.status);
            }
        }

        Command::Rule { cmd } => {
            match cmd {
                RuleCommand::Load { project } => {
                    let mut engine = configured_rule_engine(&config);
                    engine.load(&project)?;
                    println!("Loaded {} rules", engine.rules().len());
                }
                RuleCommand::Check { project, auto_fix } => {
                    let mut engine = configured_rule_engine(&config);
                    engine.load(&project)?;
                    let violations = engine.scan(&project).await?;
                    // Persist rule scan results for observability/GC even when running via CLI.
                    match harness_observe::event_store::EventStore::with_policies_and_otel_with_database_url(
                        &config.server.data_dir,
                        config.server.database_url.as_deref(),
                        config.observe.session_renewal_secs,
                        config.observe.log_retention_days,
                        &config.otel,
                    )
                    .await
                    {
                        Ok(store) => {
                            store.persist_rule_scan(&project, &violations).await;
                            store.shutdown().await;
                        }
                        Err(e) => tracing::warn!(
                            "Failed to initialize event store, rule scan not persisted: {e}"
                        ),
                    }
                    if violations.is_empty() {
                        println!("No violations found");
                    } else {
                        for v in &violations {
                            println!(
                                "{:?} {}:{} [{}] {}",
                                v.severity,
                                v.file.display(),
                                v.line.unwrap_or(0),
                                v.rule_id,
                                v.message
                            );
                        }
                        if auto_fix {
                            let fixed = engine.apply_fixes(&violations, &project)?;
                            println!("Auto-fixed {fixed} file(s)");
                        }
                    }
                }
            }
        }

        Command::ExecPolicy { cmd } => match cmd {
            ExecPolicyCommand::Check {
                rules,
                requirements,
                resolve_host_executables,
                pretty,
                command,
            } => {
                let mut engine = configured_rule_engine(&config);
                let policy_paths = if rules.is_empty() {
                    config.rules.exec_policy_paths.clone()
                } else {
                    rules
                };
                if policy_paths.is_empty() {
                    anyhow::bail!(
                        "no execpolicy rules supplied; pass --rules or set rules.exec_policy_paths"
                    );
                }

                engine.load_exec_policy_files(&policy_paths)?;
                if let Some(path) = requirements {
                    engine.load_requirements_toml(&path)?;
                } else {
                    engine.load_configured_requirements()?;
                }

                let result = engine.check_command_policy(
                    &command,
                    &harness_rules::exec_policy::MatchOptions {
                        resolve_host_executables,
                    },
                );
                let rendered = if pretty {
                    serde_json::to_string_pretty(&result)?
                } else {
                    serde_json::to_string(&result)?
                };
                println!("{rendered}");
            }
        },

        Command::Pr { cmd } => match cmd {
            PrCommand::Fix { issue, args } => {
                crate::cmd::pr::fix(&config, issue, args.wait, args.max_rounds, args.project)
                    .await?;
            }
            PrCommand::Loop { pr, args } => {
                crate::cmd::pr::loop_pr(&config, pr, args.wait, args.max_rounds, args.project)
                    .await?;
            }
        },

        Command::Version => {
            let cargo_toml_path = std::env::current_dir()?.join("Cargo.toml");
            if !cargo_toml_path.exists() {
                anyhow::bail!("Cargo.toml not found in current directory");
            }
            let content = std::fs::read_to_string(&cargo_toml_path)?;
            let parsed: toml::Value = toml::from_str(&content)?;

            if let Some(version) = parsed
                .get("workspace")
                .and_then(|w| w.get("package"))
                .and_then(|p| p.get("version"))
                .and_then(|v| v.as_str())
            {
                println!("Current version: {}", version);
            } else if let Some(version) = parsed
                .get("package")
                .and_then(|p| p.get("version"))
                .and_then(|v| v.as_str())
            {
                println!("Current version: {}", version);
            } else {
                anyhow::bail!("Version field not found in Cargo.toml");
            }
        }

        Command::Status {
            url,
            project_id,
            runtime_limit,
            json,
        } => {
            status::run(&config, url, project_id, runtime_limit, json).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::exec::{
        apply_sandbox_hint, current_username, enforce_exec_actor_filters,
        enforce_exec_privilege_policy_with, normalize_allow_list, resolve_exec_output_path,
        ExecSandboxMode,
    };
    use chrono::TimeZone;
    use std::path::Path;

    #[test]
    fn sandbox_mode_parse_accepts_supported_values() {
        assert_eq!(
            ExecSandboxMode::parse("read-only").expect("read-only should parse"),
            ExecSandboxMode::ReadOnly
        );
        assert_eq!(
            ExecSandboxMode::parse("workspace-write").expect("workspace-write should parse"),
            ExecSandboxMode::WorkspaceWrite
        );
        assert_eq!(
            ExecSandboxMode::parse("read-only-with-network")
                .expect("read-only-with-network should parse"),
            ExecSandboxMode::ReadOnlyWithNetwork
        );
        assert_eq!(
            ExecSandboxMode::parse("danger-full-access").expect("danger-full-access should parse"),
            ExecSandboxMode::DangerFullAccess
        );
    }

    #[test]
    fn sandbox_mode_parse_rejects_unknown_value() {
        let error = ExecSandboxMode::parse("unsafe").expect_err("unsupported mode should fail");
        assert!(error
            .to_string()
            .contains("unsupported sandbox mode `unsafe`"));
    }

    #[test]
    fn normalize_allow_list_trims_and_drops_empty_entries() {
        let values = vec![
            "alice".to_string(),
            "  bob  ".to_string(),
            "".to_string(),
            "   ".to_string(),
        ];
        assert_eq!(normalize_allow_list(values), vec!["alice", "bob"]);
    }

    #[test]
    fn exec_actor_filters_allow_matching_user_or_bot() {
        let users = vec!["alice".to_string()];
        let bots = vec!["dependabot[bot]".to_string()];

        enforce_exec_actor_filters(Some("alice".to_string()), &users, &bots)
            .expect("listed human user should pass");
        enforce_exec_actor_filters(Some("dependabot[bot]".to_string()), &users, &bots)
            .expect("listed bot should pass");
    }

    #[test]
    fn exec_actor_filters_block_unlisted_actor() {
        let users = vec!["alice".to_string()];
        let bots = vec!["dependabot[bot]".to_string()];
        let error = enforce_exec_actor_filters(Some("mallory".to_string()), &users, &bots)
            .expect_err("unlisted actor should be rejected when allow lists are configured");

        assert!(error
            .to_string()
            .contains("actor `mallory` is not allowed to run `harness exec`"));
    }

    #[test]
    fn apply_sandbox_hint_prefixes_prompt() {
        let prompt = "review this PR".to_string();
        let hinted = apply_sandbox_hint(prompt.clone(), ExecSandboxMode::WorkspaceWrite);
        assert!(hinted.contains("Sandbox mode requirement for this run: `workspace-write`."));
        assert!(hinted.ends_with(&prompt));
    }

    #[test]
    fn resolve_exec_output_path_accepts_nested_relative_path() {
        let root = std::env::temp_dir().join("harness-cli-output-path-accept");
        std::fs::create_dir_all(&root).expect("temp test root should be creatable");

        let output = resolve_exec_output_path(&root, Path::new(".harness/final.txt"))
            .expect("relative output file should resolve inside project root");

        assert!(output.starts_with(root.canonicalize().expect("root should canonicalize")));
        assert!(output.ends_with(Path::new(".harness/final.txt")));
    }

    #[test]
    fn resolve_exec_output_path_rejects_parent_escape() {
        let root = std::env::temp_dir().join("harness-cli-output-path-reject");
        std::fs::create_dir_all(&root).expect("temp test root should be creatable");

        let error = resolve_exec_output_path(&root, Path::new("../escape.txt"))
            .expect_err("path traversal outside project root should fail");

        assert!(error
            .to_string()
            .contains("`--output-file` must stay within project root"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_exec_output_path_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let suffix = std::process::id();
        let root =
            std::env::temp_dir().join(format!("harness-cli-output-path-symlink-root-{suffix}"));
        let outside =
            std::env::temp_dir().join(format!("harness-cli-output-path-symlink-outside-{suffix}"));
        let link = root.join("escape-link");

        std::fs::create_dir_all(&root).expect("temp root should be creatable");
        std::fs::create_dir_all(&outside).expect("outside dir should be creatable");
        if link.exists() {
            std::fs::remove_file(&link).expect("pre-existing symlink should be removable");
        }
        symlink(&outside, &link).expect("symlink should be creatable");

        let error = resolve_exec_output_path(&root, Path::new("escape-link/evil.txt"))
            .expect_err("symlink-based escape should be rejected");

        assert!(error
            .to_string()
            .contains("`--output-file` must stay within project root"));

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn enforce_exec_privilege_policy_blocks_root_when_drop_sudo_enabled() {
        let error = enforce_exec_privilege_policy_with(true, None, || true, || false, || None)
            .expect_err("drop-sudo should reject execution when real UID indicates root");

        assert!(error
            .to_string()
            .contains("refusing to run `harness exec` with elevated privileges"));
    }

    #[test]
    fn enforce_exec_privilege_policy_allows_root_when_drop_sudo_disabled() {
        enforce_exec_privilege_policy_with(false, None, || true, || false, || None)
            .expect("drop-sudo=false should allow root execution when explicitly requested");
    }

    #[test]
    fn enforce_exec_privilege_policy_blocks_sudo_environment() {
        let error = enforce_exec_privilege_policy_with(true, None, || false, || true, || None)
            .expect_err(
                "drop-sudo should reject execution when sudo environment markers are present",
            );

        assert!(error
            .to_string()
            .contains("refusing to run `harness exec` with elevated privileges"));
    }

    #[test]
    fn enforce_exec_privilege_policy_blocks_unexpected_user() {
        let error = enforce_exec_privilege_policy_with(
            false,
            Some("runner"),
            || false,
            || false,
            || Some("root".to_string()),
        )
        .expect_err("mismatched --unprivileged-user should fail");

        assert!(error
            .to_string()
            .contains("`harness exec` must run as `runner`, current user is `root`"));
    }

    #[test]
    fn enforce_exec_privilege_policy_allows_expected_user() {
        enforce_exec_privilege_policy_with(
            false,
            Some("runner"),
            || false,
            || false,
            || Some("runner".to_string()),
        )
        .expect("matching --unprivileged-user should pass");
    }

    #[cfg(unix)]
    #[test]
    fn current_username_uses_real_uid_lookup() {
        use std::ffi::CStr;

        let uid = unsafe { libc::getuid() };
        let passwd = unsafe { libc::getpwuid(uid) };
        assert!(
            !passwd.is_null(),
            "getpwuid(getuid()) should resolve current user"
        );

        let username_ptr = unsafe { (*passwd).pw_name };
        assert!(
            !username_ptr.is_null(),
            "passwd record should contain pw_name"
        );

        let expected = unsafe { CStr::from_ptr(username_ptr) }
            .to_str()
            .expect("pw_name should be valid UTF-8")
            .trim()
            .to_string();

        let actual = current_username().expect("current_username should resolve via UID lookup");
        assert_eq!(actual, expected);
    }

    #[test]
    fn cli_parses_serve_with_defaults() {
        let cli =
            Cli::try_parse_from(["harness", "serve"]).expect("serve with defaults should parse");
        match cli.command {
            Command::Serve {
                transport,
                port,
                project_root,
                ..
            } => {
                assert!(transport.is_none());
                assert!(port.is_none());
                assert!(project_root.is_none());
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn cli_parses_serve_with_http_and_port() {
        let cli =
            Cli::try_parse_from(["harness", "serve", "--transport", "http", "--port", "8080"])
                .expect("serve with http+port should parse");
        match cli.command {
            Command::Serve {
                transport, port, ..
            } => {
                assert_eq!(transport.as_deref(), Some("http"));
                assert_eq!(port, Some(8080));
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn cli_parses_status_with_filters() {
        let cli = Cli::try_parse_from([
            "harness",
            "status",
            "--url",
            "127.0.0.1:9800",
            "--project-id",
            "/project-a",
            "--runtime-limit",
            "5",
            "--json",
        ])
        .expect("status with filters should parse");
        match cli.command {
            Command::Status {
                url,
                project_id,
                runtime_limit,
                json,
            } => {
                assert_eq!(url.as_deref(), Some("127.0.0.1:9800"));
                assert_eq!(project_id.as_deref(), Some("/project-a"));
                assert_eq!(runtime_limit, 5);
                assert!(json);
            }
            _ => panic!("expected Status command"),
        }
    }

    #[test]
    fn cli_parses_exec_with_defaults() {
        let cli = Cli::try_parse_from(["harness", "exec", "fix the bug"])
            .expect("exec with defaults should parse");
        match cli.command {
            Command::Exec {
                prompt,
                agent,
                sandbox_mode,
                drop_sudo,
                ..
            } => {
                assert_eq!(prompt, "fix the bug");
                assert_eq!(agent, "auto");
                assert_eq!(sandbox_mode, "workspace-write");
                assert!(drop_sudo);
            }
            _ => panic!("expected Exec command"),
        }
    }

    #[test]
    fn cli_parses_exec_with_all_options() {
        let cli = Cli::try_parse_from([
            "harness",
            "exec",
            "review PR",
            "--project",
            "/tmp/repo",
            "--agent",
            "anthropic-api",
            "--model",
            "gpt-4",
            "--sandbox-mode",
            "read-only",
            "--output-file",
            "out.txt",
            "--drop-sudo",
            "false",
            "--unprivileged-user",
            "runner",
            "--allow-users",
            "alice,bob",
            "--allow-bots",
            "dependabot[bot]",
            "--actor",
            "alice",
        ])
        .expect("exec with all options should parse");
        match cli.command {
            Command::Exec {
                prompt,
                agent,
                model,
                sandbox_mode,
                drop_sudo,
                unprivileged_user,
                allow_users,
                allow_bots,
                actor,
                ..
            } => {
                assert_eq!(prompt, "review PR");
                assert_eq!(agent, "anthropic-api");
                assert_eq!(model.as_deref(), Some("gpt-4"));
                assert_eq!(sandbox_mode, "read-only");
                assert!(!drop_sudo);
                assert_eq!(unprivileged_user.as_deref(), Some("runner"));
                assert_eq!(allow_users, vec!["alice", "bob"]);
                assert_eq!(allow_bots, vec!["dependabot[bot]"]);
                assert_eq!(actor.as_deref(), Some("alice"));
            }
            _ => panic!("expected Exec command"),
        }
    }

    #[test]
    fn cli_parses_pr_fix_subcommand() {
        let cli = Cli::try_parse_from(["harness", "pr", "fix", "42"]).expect("pr fix should parse");
        match cli.command {
            Command::Pr {
                cmd: PrCommand::Fix { issue, args },
            } => {
                assert_eq!(issue, 42);
                assert_eq!(args.wait, 120);
                assert_eq!(args.max_rounds, 8);
            }
            _ => panic!("expected Pr Fix command"),
        }
    }

    #[test]
    fn cli_parses_pr_loop_with_custom_args() {
        let cli = Cli::try_parse_from([
            "harness",
            "pr",
            "loop",
            "99",
            "--wait",
            "30",
            "--max-rounds",
            "3",
        ])
        .expect("pr loop with custom args should parse");
        match cli.command {
            Command::Pr {
                cmd: PrCommand::Loop { pr, args },
            } => {
                assert_eq!(pr, 99);
                assert_eq!(args.wait, 30);
                assert_eq!(args.max_rounds, 3);
            }
            _ => panic!("expected Pr Loop command"),
        }
    }

    /// `harness grafana loki '<logql>' --start … --end …` and `get` with params.
    #[test]
    fn cli_parses_grafana() {
        let cli = Cli::try_parse_from([
            "harness",
            "grafana",
            "loki",
            "{job=\"web-vitals\"}",
            "--start",
            "1795000000",
            "--end",
            "1795600000",
            "--step",
            "1d",
        ])
        .expect("grafana loki should parse");
        match cli.command {
            Command::Grafana {
                action: GrafanaAction::Loki(args),
            } => {
                assert_eq!(args.query, "{job=\"web-vitals\"}");
                assert_eq!(args.step.as_deref(), Some("1d"));
            }
            _ => panic!("expected grafana loki"),
        }
        let cli = Cli::try_parse_from([
            "harness",
            "grafana",
            "get",
            "api/datasources/proxy/uid/x/loki/api/v1/query",
            "-p",
            "query=sum(count_over_time({job=\"a\"}[1d]))",
            "-p",
            "time=1795600000",
        ])
        .expect("grafana get should parse");
        match cli.command {
            Command::Grafana {
                action: GrafanaAction::Get { params, .. },
            } => {
                assert_eq!(params.len(), 2);
                assert_eq!(params[0].1, "sum(count_over_time({job=\"a\"}[1d]))");
            }
            _ => panic!("expected grafana get"),
        }
        assert!(Cli::try_parse_from(["harness", "grafana", "get", "x", "-p", "novalue"]).is_err());
    }

    /// `harness sentry issues|issue|get`.
    #[test]
    fn cli_parses_sentry() {
        let cli = Cli::try_parse_from([
            "harness",
            "sentry",
            "issues",
            "--query",
            "level:error",
            "--period",
            "24h",
        ])
        .expect("sentry issues should parse");
        assert!(matches!(
            cli.command,
            Command::Sentry {
                action: SentryAction::Issues { query: Some(ref q), period: Some(_), .. }
            } if q == "level:error"
        ));
        let cli = Cli::try_parse_from(["harness", "sentry", "issue", "4512", "--latest-event"])
            .expect("sentry issue should parse");
        assert!(matches!(
            cli.command,
            Command::Sentry {
                action: SentryAction::Issue {
                    latest_event: true,
                    ..
                }
            }
        ));
        assert!(Cli::try_parse_from([
            "harness",
            "sentry",
            "get",
            "api/0/organizations/{org}/events/",
            "-p",
            "field=title",
        ])
        .is_ok());
    }

    /// `harness linear assign --issue ECOM-12 --assignee <email|none>`.
    #[test]
    fn cli_parses_linear_assign() {
        let cli = Cli::try_parse_from([
            "harness",
            "linear",
            "assign",
            "--issue",
            "ECOM-12",
            "--assignee",
            "ana@example.com",
        ])
        .expect("linear assign should parse");
        assert!(matches!(
            cli.command,
            Command::Linear {
                action: LinearAction::Assign { ref issue, ref assignee }
            } if issue == "ECOM-12" && assignee == "ana@example.com"
        ));
        assert!(
            Cli::try_parse_from(["harness", "linear", "assign", "--issue", "ECOM-12"]).is_err(),
            "the assignee is required; `none` clears it"
        );
    }

    /// `harness title "<text>"` renames the run a step belongs to.
    #[test]
    fn cli_parses_title() {
        let cli = Cli::try_parse_from(["harness", "title", "Resolve conflicts: #1182"])
            .expect("title should parse");
        match cli.command {
            Command::Title { title } => assert_eq!(title, "Resolve conflicts: #1182"),
            _ => panic!("expected title"),
        }
        assert!(Cli::try_parse_from(["harness", "title"]).is_err());
    }

    /// `harness failures` takes no arguments.
    #[test]
    fn cli_parses_failures() {
        let cli = Cli::try_parse_from(["harness", "failures"]).expect("failures should parse");
        assert!(matches!(cli.command, Command::Failures));
        assert!(Cli::try_parse_from(["harness", "failures", "extra"]).is_err());
    }

    /// `harness linear comments --issue ECOM-12`, the read #505 asked for.
    #[test]
    fn cli_parses_linear_comments() {
        let cli = Cli::try_parse_from(["harness", "linear", "comments", "--issue", "ECOM-12"])
            .expect("linear comments should parse");
        match cli.command {
            Command::Linear {
                action: LinearAction::Comments { issue },
            } => assert_eq!(issue, "ECOM-12"),
            _ => panic!("expected linear comments"),
        }
        assert!(Cli::try_parse_from(["harness", "linear", "comments"]).is_err());
    }

    /// The three commands #509 asked for: rewrite a description, and read and
    /// set a cycle.
    #[test]
    fn cli_parses_linear_update_and_cycles() {
        let cli = Cli::try_parse_from([
            "harness",
            "linear",
            "update",
            "--issue",
            "ECOM-12",
            "--description-file",
            "refined.md",
            "--cycle",
            "next",
        ])
        .expect("linear update should parse");
        match cli.command {
            Command::Linear {
                action:
                    LinearAction::Update {
                        issue,
                        description,
                        description_file,
                        cycle,
                    },
            } => {
                assert_eq!(issue, "ECOM-12");
                assert!(description.is_none());
                assert_eq!(description_file, Some(PathBuf::from("refined.md")));
                assert_eq!(cycle.as_deref(), Some("next"));
            }
            _ => panic!("expected linear update"),
        }
        // Inline and from a file at once is ambiguous.
        assert!(Cli::try_parse_from([
            "harness",
            "linear",
            "update",
            "--issue",
            "ECOM-12",
            "--description",
            "x",
            "--description-file",
            "y.md",
        ])
        .is_err());

        let cli = Cli::try_parse_from([
            "harness",
            "linear",
            "move-state",
            "--issue",
            "ECOM-12",
            "--state",
            "Todo",
            "--cycle",
            "next",
        ])
        .expect("move-state with a cycle should parse");
        match cli.command {
            Command::Linear {
                action: LinearAction::MoveState { state, cycle, .. },
            } => {
                assert_eq!(state, "Todo");
                assert_eq!(cycle.as_deref(), Some("next"));
            }
            _ => panic!("expected linear move-state"),
        }

        let cli = Cli::try_parse_from([
            "harness", "linear", "issues", "--team", "ECOM", "--cycle", "current",
        ])
        .expect("issues with a cycle should parse");
        match cli.command {
            Command::Linear {
                action: LinearAction::Issues { cycle, .. },
            } => assert_eq!(cycle.as_deref(), Some("current")),
            _ => panic!("expected linear issues"),
        }
    }

    #[test]
    fn cli_rejects_exec_without_prompt() {
        let result = Cli::try_parse_from(["harness", "exec"]);
        assert!(result.is_err());
    }

    #[test]
    fn cli_global_config_flag() {
        let cli = Cli::try_parse_from(["harness", "--config", "/etc/harness.toml", "serve"])
            .expect("global config flag should parse");
        assert_eq!(cli.config, Some(PathBuf::from("/etc/harness.toml")));
    }

    #[test]
    fn cli_parses_execpolicy_check_subcommand() {
        let cli = Cli::try_parse_from([
            "harness",
            "execpolicy",
            "check",
            "--rules",
            "policy.star",
            "--pretty",
            "git",
            "status",
        ])
        .expect("execpolicy command should parse");

        match cli.command {
            Command::ExecPolicy { cmd } => match cmd {
                ExecPolicyCommand::Check {
                    rules,
                    requirements,
                    resolve_host_executables,
                    pretty,
                    command,
                } => {
                    assert_eq!(rules, vec![PathBuf::from("policy.star")]);
                    assert_eq!(requirements, None);
                    assert!(!resolve_host_executables);
                    assert!(pretty);
                    assert_eq!(command, vec!["git".to_string(), "status".to_string()]);
                }
            },
            _ => panic!("unexpected command variant parsed"),
        }
    }

    #[test]
    fn cli_parses_serve_with_single_project_flag() {
        let cli =
            Cli::try_parse_from(["harness", "serve", "--project", "harness=/path/to/harness"])
                .expect("serve with --project should parse");
        match cli.command {
            Command::Serve { projects, .. } => {
                assert_eq!(projects, vec!["harness=/path/to/harness"]);
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn cli_parses_serve_with_multiple_project_flags() {
        let cli = Cli::try_parse_from([
            "harness",
            "serve",
            "--project",
            "harness=/path/to/harness",
            "--project",
            "litellm=/path/to/litellm-rs",
        ])
        .expect("serve with multiple --project flags should parse");
        match cli.command {
            Command::Serve { projects, .. } => {
                assert_eq!(
                    projects,
                    vec!["harness=/path/to/harness", "litellm=/path/to/litellm-rs"]
                );
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn cli_parses_serve_with_default_project_flag() {
        let cli = Cli::try_parse_from([
            "harness",
            "serve",
            "--project",
            "harness=/path/to/harness",
            "--project",
            "litellm=/path/to/litellm-rs",
            "--default-project",
            "litellm",
        ])
        .expect("serve with --default-project should parse");
        match cli.command {
            Command::Serve {
                projects,
                default_project,
                ..
            } => {
                assert_eq!(projects.len(), 2);
                assert_eq!(default_project.as_deref(), Some("litellm"));
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn cli_parses_serve_project_root_still_works() {
        let cli = Cli::try_parse_from(["harness", "serve", "--project-root", "/tmp/repo"])
            .expect("--project-root backward compat should parse");
        match cli.command {
            Command::Serve { project_root, .. } => {
                assert_eq!(project_root, Some(PathBuf::from("/tmp/repo")));
            }
            _ => panic!("expected Serve command"),
        }
    }

    #[test]
    fn prepare_logging_creates_runtime_log_for_serve() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let mut config = harness_core::config::HarnessConfig::default();
        config.server.data_dir = tempdir.path().to_path_buf();

        let bootstrap = prepare_logging(
            &Command::Serve {
                transport: None,
                port: None,
                project_root: None,
                projects: vec![],
                default_project: None,
            },
            &config,
        );

        assert_eq!(bootstrap.runtime_logs.state.as_str(), "enabled");
        let active_path = bootstrap
            .runtime_logs
            .active_path
            .as_ref()
            .expect("active path");
        assert!(active_path.starts_with(tempdir.path().join("logs")));
        assert!(active_path.exists(), "runtime log file should be created");
        assert_eq!(
            bootstrap.runtime_logs.path_hint.as_deref(),
            active_path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| format!("logs/{name}"))
                .as_deref()
        );
    }

    #[test]
    fn purge_stale_runtime_logs_keeps_current_and_non_matching_files() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let logs_dir = tempdir.path().join("logs");
        fs::create_dir_all(&logs_dir).expect("create logs dir");
        let now = Utc
            .with_ymd_and_hms(2026, 4, 30, 12, 0, 0)
            .single()
            .expect("timestamp");
        let stale = runtime_log_path(
            tempdir.path(),
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("stale timestamp"),
            10,
        );
        let fresh = runtime_log_path(
            tempdir.path(),
            Utc.with_ymd_and_hms(2026, 4, 29, 12, 0, 0)
                .single()
                .expect("fresh timestamp"),
            11,
        );
        let unrelated = logs_dir.join("notes.txt");
        fs::write(&stale, "stale").expect("write stale");
        fs::write(&fresh, "fresh").expect("write fresh");
        fs::write(&unrelated, "keep").expect("write unrelated");

        let warnings = purge_stale_runtime_logs(&logs_dir, 30, now);

        assert!(warnings.is_empty(), "purge should not warn: {warnings:?}");
        assert!(!stale.exists(), "stale runtime log should be deleted");
        assert!(fresh.exists(), "fresh runtime log should be kept");
        assert!(unrelated.exists(), "non-matching files should be kept");
    }

    #[test]
    fn purge_stale_runtime_logs_reports_delete_errors_without_stopping() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let logs_dir = tempdir.path().join("logs");
        fs::create_dir_all(&logs_dir).expect("create logs dir");
        let now = Utc
            .with_ymd_and_hms(2026, 4, 30, 12, 0, 0)
            .single()
            .expect("timestamp");
        let stale = runtime_log_path(
            tempdir.path(),
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
                .single()
                .expect("stale timestamp"),
            10,
        );
        let fresh = runtime_log_path(
            tempdir.path(),
            Utc.with_ymd_and_hms(2026, 4, 29, 12, 0, 0)
                .single()
                .expect("fresh timestamp"),
            11,
        );
        fs::write(&stale, "stale").expect("write stale");
        fs::write(&fresh, "fresh").expect("write fresh");

        let warnings = purge_stale_runtime_logs_with(&logs_dir, 30, now, |path| {
            if path == stale.as_path() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated delete failure",
                ));
            }
            fs::remove_file(path)
        });

        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("failed to delete stale runtime log"),
            "warning should identify delete failure: {warnings:?}"
        );
        assert!(stale.exists(), "failed delete should leave stale file");
        assert!(fresh.exists(), "fresh runtime log should be kept");
    }

    #[test]
    fn prepare_logging_disables_file_persistence_for_non_serve_commands() {
        let config = harness_core::config::HarnessConfig::default();
        let bootstrap = prepare_logging(&Command::Version, &config);

        assert_eq!(bootstrap.runtime_logs.state.as_str(), "disabled");
        assert!(bootstrap.runtime_logs.active_path.is_none());
        assert!(bootstrap.runtime_log_file.is_none());
    }
}

/// Run one `harness linear` action.
///
/// Split out so the dispatch above stays a single line and the body-vs-file
/// resolution is in one place: every write here takes its markdown either
/// inline or from a file, because a planning step writes acceptance criteria to
/// an artifact and passing that through a shell argument would be an escaping
/// bug waiting to happen.
/// `harness sandbox` options.
#[derive(Debug, clap::Args)]
pub struct SandboxArgs {
    /// Only report what this machine can enforce, and exit 1 if not enough
    #[arg(long)]
    check: bool,
    /// The checkout to work on: the working directory, readable
    /// (defaults to the current directory)
    #[arg(long)]
    target: Option<PathBuf>,
    /// The command's own writable folder; HOME, TMPDIR and
    /// CARGO_TARGET_DIR point here (defaults to a new temporary folder)
    #[arg(long)]
    scratch: Option<PathBuf>,
    /// Copy the target into the scratch folder and run in the copy, for a
    /// build that writes into its checkout (lockfiles, node_modules)
    #[arg(long)]
    copy: bool,
    /// Another folder it may read (repeatable)
    #[arg(long = "read", value_name = "DIR")]
    read: Vec<PathBuf>,
    /// Another folder it may write, such as a copy of the checkout (repeatable)
    #[arg(long = "write", value_name = "DIR")]
    write: Vec<PathBuf>,
    /// Leave the network on, for installing dependencies: everything else
    /// (reads, writes, environment, limits) stays enforced. Never for
    /// running code you are checking.
    #[arg(long)]
    network: bool,
    /// Pass NAME from this environment, or set NAME=VALUE (repeatable)
    #[arg(long = "env", value_name = "NAME[=VALUE]")]
    env: Vec<String>,
    /// Kill it and everything it started after this many seconds
    #[arg(long, default_value_t = 600)]
    timeout: u64,
    /// CPU seconds per process
    #[arg(long, default_value_t = 600)]
    cpu: u64,
    /// Data size per process, in MiB
    #[arg(long, default_value_t = 4096)]
    memory_mb: u64,
    /// The command and its arguments, after `--`
    #[arg(last = true)]
    command: Vec<std::ffi::OsString>,
}

/// `harness sandbox`: the command's exit code, or 125 when the sandbox
/// couldn't be set up (as `env` and `timeout` use for their own failures).
/// The refusal names the reason, so an agent can say why it kept a finding
/// unconfirmed. See `harness_sandbox::exec_sandbox`.
fn run_sandbox(args: SandboxArgs) -> i32 {
    use harness_sandbox::exec_sandbox::{self as sb, Limits, Request};
    const SETUP_FAILED: i32 = 125;
    let caps = sb::capabilities();
    if args.check {
        return match caps.problem() {
            None => {
                println!("enforced: {}", caps.describe(args.network));
                0
            }
            Some(problem) => {
                println!("not available: {problem}");
                1
            }
        };
    }
    let refuse = |why: &str| {
        eprintln!("harness sandbox: refusing to run: {why}");
        SETUP_FAILED
    };
    let Some((program, rest)) = args.command.split_first() else {
        return refuse("no command given; put it after `--`");
    };
    let target = match args.target.map_or_else(std::env::current_dir, Ok) {
        Ok(t) => t,
        Err(e) => return refuse(&format!("no working directory: {e}")),
    };
    let target = match target.canonicalize() {
        Ok(t) => t,
        Err(e) => return refuse(&format!("{}: {e}", target.display())),
    };
    let scratch = match args.scratch {
        Some(dir) => dir,
        None => {
            let base = std::env::var_os("TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let dir = base.join(format!(
                "harness-sandbox-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_millis()
            ));
            eprintln!("harness sandbox: scratch folder {}", dir.display());
            dir
        }
    };
    // Absolute, so HOME and TMPDIR mean the same in every directory: gcc,
    // for one, ignores a relative TMPDIR.
    if let Err(e) = std::fs::create_dir_all(&scratch) {
        return refuse(&format!("creating {}: {e}", scratch.display()));
    }
    let scratch = match scratch.canonicalize() {
        Ok(s) => s,
        Err(e) => return refuse(&format!("{}: {e}", scratch.display())),
    };
    // The original stays readable, so a path into it still resolves.
    let mut read = args.read;
    let target = if args.copy {
        let copy = scratch.join("target");
        let copied = std::process::Command::new("cp")
            .arg("-a")
            .arg(&target)
            .arg(&copy)
            .status();
        if !copied.is_ok_and(|s| s.success()) {
            return refuse(&format!(
                "copying {} into the scratch folder failed",
                target.display()
            ));
        }
        read.push(target);
        copy
    } else {
        target
    };
    if args.network {
        eprintln!(
            "harness sandbox: NETWORK ON (--network): the command can reach the internet; \
             reads, writes, environment and limits are still enforced"
        );
    }
    let req = Request {
        program: program.clone(),
        args: rest.to_vec(),
        target,
        scratch,
        read,
        write: args.write,
        env: args.env,
        timeout: std::time::Duration::from_secs(args.timeout),
        limits: Limits {
            cpu_secs: args.cpu,
            data_bytes: args.memory_mb.saturating_mul(1 << 20),
            ..Limits::default()
        },
        network: args.network,
    };
    match sb::run(&req) {
        Ok(outcome) => {
            if outcome == sb::Outcome::TimedOut {
                eprintln!(
                    "harness sandbox: killed after {}s (--timeout)",
                    args.timeout
                );
            }
            outcome.code()
        }
        Err(why) => refuse(&why),
    }
}

async fn run_linear_action(action: LinearAction) -> anyhow::Result<String> {
    let out = match action {
        LinearAction::CreateSubIssue {
            parent,
            title,
            description,
            description_file,
            state,
            labels,
        } => {
            let body = markdown_arg(description, description_file, "description")?;
            harness_server::linear_cli::create_sub_issue(
                &parent,
                &title,
                &body,
                state.as_deref(),
                &labels,
            )
            .await
        }
        LinearAction::CreateIssue {
            team,
            title,
            description,
            description_file,
            state,
            labels,
        } => {
            let body = markdown_arg(description, description_file, "description")?;
            harness_server::linear_cli::create_issue(
                &team,
                &title,
                &body,
                state.as_deref(),
                &labels,
            )
            .await
        }
        LinearAction::MoveState {
            issue,
            state,
            cycle,
        } => harness_server::linear_cli::move_state(&issue, &state, cycle.as_deref()).await,
        LinearAction::Update {
            issue,
            description,
            description_file,
            cycle,
        } => {
            let body = match (description, description_file) {
                (None, None) => None,
                (inline, file) => Some(markdown_arg(inline, file, "description")?),
            };
            harness_server::linear_cli::update(&issue, body.as_deref(), cycle.as_deref()).await
        }
        LinearAction::Assign { issue, assignee } => {
            harness_server::linear_cli::assign(&issue, &assignee).await
        }
        LinearAction::Comment {
            issue,
            body,
            body_file,
        } => {
            let md = markdown_arg(body, body_file, "body")?;
            harness_server::linear_cli::comment(&issue, &md).await
        }
        LinearAction::Issue { issue } => harness_server::linear_cli::issue(&issue).await,
        LinearAction::Comments { issue } => harness_server::linear_cli::comments(&issue).await,
        LinearAction::Children { issue } => harness_server::linear_cli::children(&issue).await,
        LinearAction::Issues {
            team,
            state,
            assignee,
            labels,
            without_labels,
            cycle,
            limit,
        } => {
            harness_server::linear_cli::issues(&harness_server::linear_cli::IssueFilter {
                team,
                state,
                assignee,
                labels,
                without_labels,
                cycle,
                limit,
            })
            .await
        }
        LinearAction::Label { issue, add, remove } => {
            harness_server::linear_cli::labels(&issue, &add, &remove).await
        }
        LinearAction::Release { issue } => harness_server::linear_cli::release(&issue).await,
        LinearAction::EpicReviewState => harness_server::linear_cli::epic_review_state().await,
        LinearAction::ReadyState { issue } => {
            harness_server::linear_cli::ready_state(issue.as_deref()).await
        }
    };
    out.map_err(|e| anyhow::anyhow!(e))
}

/// Markdown for a Linear write, taken inline or from a file.
///
/// Both forms exist because a planning step writes acceptance criteria into an
/// artifact, and pushing a multi-line markdown body through a shell argument is
/// an escaping bug waiting to happen. Clap rejects passing both; this covers
/// the rest.
fn markdown_arg(
    inline: Option<String>,
    file: Option<PathBuf>,
    what: &str,
) -> anyhow::Result<String> {
    match (inline, file) {
        (Some(s), _) => Ok(s),
        (None, Some(p)) => std::fs::read_to_string(&p)
            .map_err(|e| anyhow::anyhow!("could not read {}: {e}", p.display())),
        (None, None) => anyhow::bail!("provide --{what} or --{what}-file"),
    }
}

#[cfg(test)]
mod linear_cli_args {
    use super::*;

    #[test]
    fn inline_markdown_is_used_as_given() {
        let out = markdown_arg(Some("## Plan".into()), None, "description").unwrap();
        assert_eq!(out, "## Plan");
    }

    #[test]
    fn a_file_is_read_whole() {
        // The usual path: a planning node wrote this and the shell never sees
        // its newlines.
        let dir = std::env::temp_dir().join(format!("harness-md-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("task.md");
        std::fs::write(&path, "line one\nline two\n").unwrap();
        let out = markdown_arg(None, Some(path.clone()), "description").unwrap();
        assert_eq!(out, "line one\nline two\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn neither_form_names_both_flags() {
        // This lands in a run log, so it has to say what to pass.
        let err = markdown_arg(None, None, "description")
            .unwrap_err()
            .to_string();
        assert!(err.contains("--description"), "{err}");
        assert!(err.contains("--description-file"), "{err}");
    }

    #[test]
    fn a_missing_file_names_the_path() {
        let err = markdown_arg(None, Some(PathBuf::from("no/such/plan.md")), "body")
            .unwrap_err()
            .to_string();
        assert!(err.contains("plan.md"), "{err}");
    }
}
