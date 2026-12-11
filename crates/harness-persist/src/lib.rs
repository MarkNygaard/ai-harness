//! # harness-persist
//!
//! Postgres persistence for workflow runs. Takes a [`harness_dag::RunReport`]
//! (the output of the DAG driver) and records it as one `harness_workflow_runs`
//! row plus one `harness_run_nodes` row per node — including per-node status,
//! provider/model, token usage, iterations, and `started_at`/`ended_at`
//! timestamps (for the UI duration badge + task-overview waterfall).
//!
//! Depends only on `harness-dag` + `sqlx` (not the agent crates) so the control
//! plane / server can reuse it. Schema is created on connect via idempotent
//! `CREATE TABLE IF NOT EXISTS`; a richer migration story can replace this later.

use chrono::{DateTime, Utc};
use harness_dag::{NodeMeta, NodeRun, NodeStatus, RunReport, RunStatus};
use serde::Serialize;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::types::Json;

mod credentials;
pub use credentials::{CredentialStore, ProviderCredential};

mod billing;
pub use billing::{BillingProfile, BillingProfileInput, BillingProfileStore};

mod projects;
pub use projects::{Project, ProjectInput, ProjectRepo, ProjectStore};

mod categories;
pub use categories::{Category, CategoryInput, CategoryStore};
mod linear_sources;
pub use linear_sources::{LinearSource, LinearSourceInput, LinearSourceStore};

mod linear_claims;
pub use linear_claims::{LinearClaim, LinearClaimStore};

mod settings;
pub use settings::SettingsStore;

mod users;
pub use users::{
    LinkOutcome, LinkedIdentity, NewUser, ProfileUpdate, User, UserActivity, UserStore,
};

mod tokens;
pub use tokens::{AccessToken, TokenStore};

mod notifications;
pub use notifications::{
    EventSubject, NewNotification, Notification, NotificationStore, NotificationSubscription,
    SubscriptionInput, CHANNELS, CHANNEL_EMAIL, CHANNEL_IN_APP, CHANNEL_SLACK_CHANNEL,
    CHANNEL_SLACK_DM, EVENTS, EVENT_RUN_CANCELLED, EVENT_RUN_COMPLETED, EVENT_RUN_FAILED,
    EVENT_TRIGGER_FAILED, SCOPES, SCOPE_MINE, SCOPE_PROJECT, SCOPE_TRIGGER, SCOPE_WORKFLOW,
};

mod invites;
pub use invites::{Invite, InviteStore, KIND_INVITE, KIND_RESET};

mod chat;
pub use chat::{ChatMessage, ChatStore, Conversation};

mod schedules;
pub use schedules::{Schedule, ScheduleInput, ScheduleStore};
mod improvements;
mod triggers;
pub use improvements::{
    ImprovementReview, ImprovementStore, ImprovementSuggestion, NewSuggestion, SuggestionFilter,
    REVIEW_DONE, REVIEW_FAILED, REVIEW_RUNNING, SUGGESTION_APPLIED, SUGGESTION_DISMISSED,
    SUGGESTION_NEW,
};
pub use triggers::{RunTrigger, TriggerInput, TriggerStore, KIND_LINEAR, KIND_WEBHOOK};
mod pull_requests;
pub use pull_requests::{PrStore, RunPr, PR_CLOSED, PR_MERGED, PR_OPEN};
mod facts;
pub use facts::{
    FactReview, FactStore, ProjectFact, ACTIVE_AFTER_RUNS, FACT_ACTIVE, FACT_FORMING, FACT_LEARNED,
    FACT_MANUAL, FACT_RETIRED, FACT_REVIEW_DONE, FACT_REVIEW_FAILED, FACT_REVIEW_RUNNING,
};
mod saved_steps;
pub use saved_steps::{SaveStepError, SavedStep, SavedStepStore};

mod mcp_servers;
pub use mcp_servers::{credential_key as mcp_credential_key, McpServer, McpServerStore, McpTool};

mod finding_state;
pub use finding_state::{FindingState, FindingStateInput, FindingStateStore};

mod scorer_results;
pub use scorer_results::{
    ScorerDay, ScorerResult, ScorerResultInput, ScorerResultStore, ScorerSummary,
};

mod installed_workflows;
pub use installed_workflows::{InstallRecord, InstalledWorkflow, InstalledWorkflowStore};

mod workflow_authors;
pub use workflow_authors::{Editor, WorkflowAuthorStore, WorkflowAuthorship};

mod trash;
pub use trash::{RestoreError, TrashEntry, TrashKind, TrashStore, TRASH_RETENTION_DAYS};

/// A run row (matches `harness_workflow_runs`).
#[derive(Debug, Clone, Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct RunSummary {
    pub id: String,
    pub workflow_name: String,
    /// Human task name (the trigger title); `None` for older/CLI runs.
    pub title: Option<String>,
    /// The task spec submitted with the run. Populated by detail reads; redacted
    /// from list reads to avoid repeatedly shipping long or sensitive prompts.
    pub description: Option<String>,
    pub status: String,
    pub project: Option<String>,
    pub node_count: i32,
    pub recorded_at: DateTime<Utc>,
    /// Earliest node start across the run's nodes (`MIN(n.started_at)`); `None`
    /// when no node has timing (e.g. a run with no started nodes).
    pub started_at: Option<DateTime<Utc>>,
    /// Latest node end across the run's nodes (`MAX(n.ended_at)`); `None` when
    /// no node has finished.
    pub ended_at: Option<DateTime<Utc>>,
    /// A/B pairing: shared id linking the two arms of a comparison; `None` for a
    /// normal (non-paired) run.
    pub ab_pair_id: Option<String>,
    /// Which arm of the pair this run is — `"a"` or `"b"`; `None` if not paired.
    pub ab_arm: Option<String>,
    /// Display label for the arm's substituted model (e.g. `"cursor/composer-2.5"`),
    /// so the comparison view can name each arm without re-reading node rows.
    pub ab_label: Option<String>,
    /// Who asked for this run, as a harness user id — `None` when the person
    /// has no account here, or when nothing identified them.
    pub triggered_by: Option<String>,
    /// Where the run came in from: `ui`, `mcp`, `linear-webhook`,
    /// `linear-poller`, or the coarse `linear` on rows predating the split.
    pub trigger_source: Option<String>,
    /// The initiator as a human reads them, when one is known.
    pub trigger_actor: Option<String>,
    /// The trigger (Linear trigger, webhook or schedule) that started the
    /// run, when one did. With no person behind a run, this is who to name.
    #[sqlx(default)]
    pub trigger_id: Option<String>,
    /// The workflow inputs the run was started with, by name, as text.
    /// `None` for a run of a workflow without inputs.
    #[sqlx(default)]
    pub inputs: Option<Json<std::collections::BTreeMap<String, String>>>,
}

/// Who set a run in motion, stamped at start time (borrowed for binding).
///
/// The three travel together because they are one answer: `source` is the door
/// the run came in through, `user_id` the account behind it when there is one,
/// and `actor` what to show a reader. Grouping them keeps `start_run` from
/// growing three more positional arguments that would be trivial to swap.
#[derive(Debug, Clone, Copy, Default)]
pub struct Trigger<'a> {
    pub source: Option<&'a str>,
    pub user_id: Option<&'a str>,
    pub actor: Option<&'a str>,
    /// The trigger or schedule that started the run, by id — what lets someone
    /// follow one trigger's runs. `None` for a run nothing standing started.
    pub trigger_id: Option<&'a str>,
}

/// A/B pairing metadata stamped on a run at start time (borrowed for binding).
#[derive(Debug, Clone, Copy)]
pub struct AbPairing<'a> {
    /// Shared id linking the two arms of a comparison.
    pub pair_id: &'a str,
    /// Which arm this run is — `"a"` or `"b"`.
    pub arm: &'a str,
    /// Display label for the arm's substituted model (e.g. `"cursor/composer-2.5"`).
    pub label: Option<&'a str>,
}

/// A queued run the dispatcher has just taken ownership of.
#[derive(Debug, Clone)]
pub struct ClaimedRun {
    pub run_id: String,
    /// The request as submitted, parked on the row while it waited. `None` only
    /// for a row queued by an older build, which the dispatcher cannot launch
    /// and must fail rather than guess at.
    pub request: Option<serde_json::Value>,
}

/// A run waiting for a slot, with just enough to decide whether it may start.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct QueuedRun {
    pub run_id: String,
    pub project: Option<String>,
    pub workflow_name: String,
}

/// One (project, day, status) tally for the dashboard aggregate.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct RunDailyCount {
    /// Project the runs belong to; `None` for older/CLI runs.
    pub project: Option<String>,
    /// Day bucket (UTC, midnight) the runs were recorded in.
    pub day: DateTime<Utc>,
    /// Terminal run status: "completed" | "failed" | "cancelled".
    pub status: String,
    pub count: i64,
}

/// Summed token usage for one model over a time window — the input to billing
/// calibration (roll per-node usage up to the subscription that pays for it).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ModelTokenSum {
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

/// How much one workflow has been run, by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct WorkflowUsage {
    #[serde(skip)]
    pub workflow_name: String,
    /// Every run of it on record.
    pub runs: i64,
    /// The runs among them since the caller's cutoff.
    pub recent_runs: i64,
    /// When the most recent run started or last changed status.
    pub last_run_at: DateTime<Utc>,
    pub last_run_id: String,
    pub last_status: String,
}

/// One finished run, as the dashboard's metrics read it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DashboardRun {
    pub id: String,
    pub workflow_name: String,
    pub title: Option<String>,
    /// `completed`, `failed` or `cancelled`.
    pub status: String,
    pub recorded_at: DateTime<Utc>,
    /// First step started to last step ended; `None` when no step ran.
    pub secs: Option<f64>,
}

/// One run's token usage on one model, for pricing it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RunModelTokens {
    pub run_id: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

/// A persisted per-node row (matches `harness_run_nodes`).
#[derive(Debug, Clone, Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct PersistedNode {
    pub node_id: String,
    pub ordinal: i32,
    pub status: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub output: String,
    pub iterations: i32,
    pub converged: Option<bool>,
    pub note: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write: Option<i64>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub artifact_content: Option<String>,
    /// Failing tool calls recorded inside this node.
    ///
    /// A node's `status` is the verdict on its *output*, so a node that fought a
    /// broken command a dozen times and still produced the artifact reports
    /// plain `success` — the struggle is only in the activity feed, which nobody
    /// reads for a run that worked. That is how a project ends up repeatedly
    /// paying for the same obstacle without anyone noticing: the signal exists,
    /// but not where a run is actually reviewed. A non-zero count here is not a
    /// failure and must not be read as one; it says the node had to work around
    /// something, and names a run worth opening the feed for.
    #[sqlx(default)]
    pub error_count: i64,
}

/// One raw error line joined to its run — the input to the grouping below.
///
/// `message` is the failure text the query already coalesced: a failing tool
/// result carries an empty `activity` and puts its output in `detail` (see
/// [`harness_dag::Activity::tool_result`]), and since that constructor is the
/// only producer of `is_error` rows, reading `activity` alone would leave every
/// message blank — and blank messages all share one fingerprint, collapsing
/// unrelated failures into a single meaningless group.
#[derive(Debug, sqlx::FromRow)]
struct ActivityErrorRow {
    project: Option<String>,
    workflow_name: String,
    node_id: String,
    message: String,
    run_id: String,
    created_at: DateTime<Utc>,
    /// The tool the failing result answers, and its input (the command), from
    /// the call row with the same `tool_id`. `None` when there is no such row.
    call_tool: Option<String>,
    call_input: Option<String>,
}

/// The suffix of a message built from the call because its result said
/// nothing. [`informative_failure`] reads it as uninformative still: a check
/// that is expected to fail (`grep -q`, `test -f`) is not a lesson.
const SILENT_FAILURE: &str = "failed with no output";

/// What a failing tool result says, and the key it groups under.
///
/// Many failing commands print nothing (`grep -q` without a match, `test -f`
/// on a missing file, `git diff --quiet`), and their result reads `(no
/// output)` or is blank. On its own that is unactionable, and it grouped every
/// such call in a project into one top-ranked group. The call it answers names
/// the command, so the message is built from that instead: ``Bash `grep -q x
/// f.ts` failed with no output``, grouped by the command's shape (see
/// [`command_shape`]). `None` when there is still nothing to say.
fn describe_failure(
    message: &str,
    call_tool: Option<&str>,
    call_input: Option<&str>,
) -> Option<(String, String)> {
    let message = message.trim();
    let says_nothing = message.is_empty() || message.eq_ignore_ascii_case("(no output)");
    let tool = call_tool.map(str::trim).filter(|t| !t.is_empty());
    match (says_nothing, tool) {
        (false, _) => Some((message.to_string(), error_fingerprint(message))),
        (true, None) if message.is_empty() => None,
        (true, None) => Some((message.to_string(), error_fingerprint(message))),
        (true, Some(tool)) => {
            let input: String = call_input
                .unwrap_or_default()
                .trim()
                .chars()
                .take(200)
                .collect();
            let text = if input.is_empty() {
                format!("{tool} {SILENT_FAILURE}")
            } else {
                format!("{tool} `{input}` {SILENT_FAILURE}")
            };
            let key = format!("{tool} `{}` {SILENT_FAILURE}", command_shape(&input));
            Some((text, key))
        }
    }
}

/// The part of a command that says what kind of call it is: the program, its
/// subcommands and its flags, up to the first argument. `grep -q "foo" a.ts`
/// and `grep -q bar b.ts` are both `grep -q`; `git diff --quiet` stays whole.
/// An argument is anything quoted, a path or file, a variable, an assignment,
/// or a plain word after a flag.
fn command_shape(input: &str) -> String {
    let first_line = input.lines().next().unwrap_or_default();
    let mut shape: Vec<&str> = Vec::new();
    let mut seen_flag = false;
    for token in first_line.split_whitespace() {
        let flag = token.starts_with('-') && !token.contains(['/', '"', '\'', '=', '$']);
        // A plain word is a subcommand (`git diff`, `npm run lint`) only
        // before the first flag; after one it is an argument (`grep -q foo`).
        let word = !seen_flag
            && token
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !(flag || word) || shape.len() == 4 {
            break;
        }
        seen_flag |= flag;
        shape.push(token);
    }
    if shape.is_empty() {
        error_fingerprint(first_line)
    } else {
        shape.join(" ")
    }
}

/// Whether a failure message says anything a person or a model could act on.
///
/// Some tool results are flagged as errors while carrying nothing: `(no
/// output)`, `---`, a bare `1`. They still group by fingerprint, so without
/// this a project's most "recurring failure" is an empty one, which starts a
/// fact review with nothing to learn and redirects a step over nothing.
pub fn informative_failure(message: &str) -> bool {
    let m = message.trim();
    if m.eq_ignore_ascii_case("(no output)") || m.ends_with(SILENT_FAILURE) {
        return false;
    }
    m.chars().filter(|c| c.is_alphanumeric()).count() >= 8
}

/// One line the loop guard wrote into a step's activity, for
/// [`RunStore::guard_lines`].
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct GuardLine {
    pub run_id: String,
    pub node_id: String,
    pub project: Option<String>,
    pub text: String,
    pub created_at: DateTime<Utc>,
}

/// One failing tool call in a project, for [`RunStore::project_error_lines`].
/// `id` is the activity row's, so the lines after it in the same node (what
/// the agent did next) can be read with `activity_since`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ErrorLine {
    pub id: i64,
    pub run_id: String,
    pub node_id: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

/// One recurring agent-side failure, aggregated across runs.
///
/// The activity table records every tool result an agent produced, but it could
/// only ever be read one run at a time — enough to render a live feed, useless for
/// answering "what do the agents keep tripping over?". This is that second
/// question: identical failures collapsed into one row with a count, so a
/// repeated obstacle is visible as a pattern rather than as a line in a feed
/// nobody re-reads.
#[derive(Debug, Clone, Serialize)]
pub struct ActivityErrorGroup {
    /// How many times this failure appeared in the window.
    pub count: i64,
    /// How many distinct runs hit it — a high count over one run is one agent
    /// looping; over many runs it is a property of the project.
    pub runs: i64,
    /// The most recent run ids that hit it (capped). Without these a group can
    /// be counted but not traced: "14 times over 10 runs" leaves the reader
    /// unable to answer whether the run in front of them was one of them, which
    /// is the first thing anyone asks of this list.
    pub run_ids: Vec<String>,
    pub project: Option<String>,
    pub workflow: String,
    /// Node ids where it appeared (capped, most frequent first).
    pub nodes: Vec<String>,
    /// A representative message, verbatim.
    pub sample: String,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
}

/// How many run ids an [`ActivityErrorGroup`] carries. Enough to recognise a
/// run you are holding and to open a couple of examples; not so many that a
/// group repeated across a hundred runs prints a wall of ids.
const RECENT_RUN_IDS: usize = 5;

/// Collapse a failure message to a coarse fingerprint so near-identical ones group.
///
/// Only run-specific noise is removed: digits become `N` and long hex runs become
/// `ID`, so "took 1243ms" and "took 87ms" are one pattern and a uuid does not split
/// a group per run. Deliberately crude — it is a grouping key, not a parser, and
/// the group carries a verbatim `sample` so nothing is lost to the normalisation.
pub fn error_fingerprint(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut hex_run = 0usize;
    let mut pending_hex = String::new();
    let flush = |out: &mut String, pending: &mut String, run: usize| {
        if run >= 8 {
            out.push_str("ID");
        } else {
            out.push_str(pending);
        }
        pending.clear();
    };
    for c in message.chars() {
        // A long unbroken hex-ish token is an id; a short one is a word.
        if c.is_ascii_hexdigit() || c == '-' {
            hex_run += 1;
            pending_hex.push(c);
            continue;
        }
        flush(&mut out, &mut pending_hex, hex_run);
        hex_run = 0;
        if c.is_ascii_digit() {
            if !out.ends_with('N') {
                out.push('N');
            }
        } else {
            out.push(c);
        }
    }
    flush(&mut out, &mut pending_hex, hex_run);
    // Digits inside a short hex token still collapse, so the two passes agree.
    let collapsed: String = out
        .chars()
        .scan(false, |prev_digit, c| {
            let is_digit = c.is_ascii_digit();
            let keep = !(is_digit && *prev_digit);
            *prev_digit = is_digit;
            Some((c, keep))
        })
        .filter(|(_, keep)| *keep)
        .map(|(c, _)| if c.is_ascii_digit() { 'N' } else { c })
        .collect();
    collapsed.trim().chars().take(200).collect()
}

/// One persisted activity line (matches `harness_run_activity`). `id` is the
/// cursor the UI pages through to fetch only lines newer than what it has.
/// `kind` is one of `text` / `tool` / `tool_result`; `detail` carries a tool's
/// input summary or a result snippet (`None` for plain text).
#[derive(Debug, Clone, Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct ActivityEvent {
    pub id: i64,
    pub node_id: String,
    pub kind: String,
    /// The primary line (assistant text, or a tool name). Selected as `text`
    /// from the `activity` column so the JSON matches the live `Activity` shape.
    pub text: String,
    pub detail: Option<String>,
    /// Tool-call correlation id (pairs a `tool` with its `tool_result`).
    pub tool_id: Option<String>,
    /// Whether a `tool_result` reported failure (✗ vs ✓ in the UI).
    pub is_error: bool,
    pub created_at: DateTime<Utc>,
}

/// A run plus its node rows, for the run-detail endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct RunDetail {
    #[serde(flatten)]
    pub run: RunSummary,
    pub nodes: Vec<PersistedNode>,
    /// Static DAG topology (edges), so the UI can draw the graph for a
    /// historical run without re-parsing the workflow.
    pub graph: Vec<NodeMeta>,
}

/// Error from a persistence operation.
#[derive(Debug, thiserror::Error)]
pub enum PersistError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("credential encryption error: {0}")]
    Crypto(String),
    #[error("bad secret key: {0}")]
    BadKey(String),
}

const CREATE_RUNS: &str = "
CREATE TABLE IF NOT EXISTS harness_workflow_runs (
    id            text PRIMARY KEY,
    workflow_name text NOT NULL,
    title         text,
    description   text,
    status        text NOT NULL,
    project       text,
    node_count    int  NOT NULL DEFAULT 0,
    graph         jsonb NOT NULL DEFAULT '[]'::jsonb,
    owner         text,
    -- Who asked for this run, as a harness user id. NULL when the person has no
    -- account here (someone working only in Linear) or when nothing identified
    -- them — never a source label; that is `trigger_source`'s job.
    triggered_by  text,
    -- Where the run came in from: ui | mcp | linear-webhook | linear-poller.
    -- NULL on rows written before this column existed.
    trigger_source text,
    -- The initiator as a human reads them (name, then email), filled
    -- whenever a person is known. Kept beside `triggered_by` rather than joined
    -- from it because the two answer different questions: a Linear-only
    -- colleague has a name to show and no account to join to, and a run should
    -- still say who asked for it after that account is deleted.
    trigger_actor text,
    heartbeat_at  timestamptz,
    recorded_at   timestamptz NOT NULL DEFAULT now()
)";

/// Bring older `harness_workflow_runs` tables up to date. Idempotent.
const ALTER_RUNS_GRAPH: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS graph jsonb NOT NULL DEFAULT '[]'::jsonb";
/// Who asked for a run. Idempotent.
const ALTER_RUNS_TRIGGERED_BY: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS triggered_by text";
/// Where a run came in from, split out from `triggered_by`. Idempotent.
const ALTER_RUNS_TRIGGER_SOURCE: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS trigger_source text";
/// The initiator's display label. Idempotent.
const ALTER_RUNS_TRIGGER_ACTOR: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS trigger_actor text";
/// The trigger or schedule that started the run. Idempotent.
const ALTER_RUNS_TRIGGER_ID: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS trigger_id text";
/// The workflow inputs a run was started with, by name, as text.
const ALTER_RUNS_INPUTS: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS inputs jsonb";
/// Move the one source label `triggered_by` ever held into its own column.
///
/// That column used to mean "a user id, or the string `linear`", which made it
/// unreadable without knowing which kind of value you had — and left the two
/// Linear paths indistinguishable from each other and UI runs indistinguishable
/// from MCP ones. New rows record the specific source; these historical ones can
/// only say `linear`, because nothing was written down that could tell the
/// webhook from the poller after the fact.
///
/// Idempotent by construction: after it runs there is no `triggered_by =
/// 'linear'` left to match. Historical UI and MCP rows keep their user id and
/// are left with a NULL source for the same reason — the distinction was never
/// recorded, and guessing one would be worse than admitting it is unknown.
const MIGRATE_RUNS_LINEAR_TRIGGER: &str = "UPDATE harness_workflow_runs
        SET trigger_source = 'linear', triggered_by = NULL
      WHERE triggered_by = 'linear'";
const ALTER_RUNS_TITLE: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS title text";
const ALTER_RUNS_DESCRIPTION: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS description text";
/// Run-lease columns: `owner` stamps the server instance that started a run and
/// `heartbeat_at` is renewed while it executes, so reconcile can reap only runs
/// whose lease has gone stale — never a live run owned by another instance.
const ALTER_RUNS_OWNER: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS owner text";
const ALTER_RUNS_HEARTBEAT: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS heartbeat_at timestamptz";
const ALTER_NODES_ARTIFACT: &str =
    "ALTER TABLE harness_run_nodes ADD COLUMN IF NOT EXISTS artifact_content text";
/// A/B pairing columns: `ab_pair_id` links the two arms, `ab_arm` is 'a'/'b',
/// `ab_label` names the arm's substituted model for display. Idempotent.
const ALTER_RUNS_AB_PAIR_ID: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS ab_pair_id text";
const ALTER_RUNS_AB_ARM: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS ab_arm text";
const ALTER_RUNS_AB_LABEL: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS ab_label text";
/// The submitted request, parked on the row while a run waits for a slot.
///
/// Only ever set on a `queued` row. The dispatcher reads it back and launches
/// the run exactly as it would have launched at submission time — rebuilding it
/// from the row's own columns instead would quietly drop everything the row has
/// no column for (base branch, the A/B swap, `real`), and a queued run that
/// behaves differently from a direct one is worse than no queue.
const ALTER_RUNS_QUEUED_REQUEST: &str =
    "ALTER TABLE harness_workflow_runs ADD COLUMN IF NOT EXISTS queued_request jsonb";
/// The queue is global FIFO, so the dispatcher orders every `queued` row by
/// submission time. Partial: the index carries only what is waiting, which is
/// normally nothing.
const INDEX_RUNS_QUEUED: &str =
    "CREATE INDEX IF NOT EXISTS idx_harness_workflow_runs_queued ON harness_workflow_runs(recorded_at) WHERE status = 'queued'";
const INDEX_RUNS_AB_PAIR: &str =
    "CREATE INDEX IF NOT EXISTS idx_harness_workflow_runs_ab_pair ON harness_workflow_runs(ab_pair_id) WHERE ab_pair_id IS NOT NULL";
const INDEX_RUNS_RECORDED_AT: &str =
    "CREATE INDEX IF NOT EXISTS idx_harness_workflow_runs_recorded_at ON harness_workflow_runs(recorded_at DESC)";
const INDEX_RUNS_PROJECT_RECORDED_AT: &str =
    "CREATE INDEX IF NOT EXISTS idx_harness_workflow_runs_project_recorded_at ON harness_workflow_runs(project, recorded_at DESC)";

/// Links an A/B pair to the run that judged it (`judge-ab`). One judgement per
/// pair; re-judging upserts the row to point at the new judge run.
const CREATE_PAIR_JUDGE: &str = "
CREATE TABLE IF NOT EXISTS harness_ab_pair_judge (
    pair_id      text PRIMARY KEY,
    judge_run_id text NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now()
)";

/// Per-node live "activity" lines (the throttled progress overlay an agent
/// emits as it works). Unlike `harness_run_nodes` this is an append-only log —
/// one row per emitted line — so a late-connecting, refreshed, or cross-process
/// viewer can replay what happened instead of depending on a perfectly-timed
/// live SSE subscription (which 404s the moment it's missed). `id` is a
/// monotonic per-table cursor the UI pages through (`activity_since`). Rows
/// cascade-delete with their run.
const CREATE_ACTIVITY: &str = "
CREATE TABLE IF NOT EXISTS harness_run_activity (
    id          bigserial PRIMARY KEY,
    run_id      text NOT NULL REFERENCES harness_workflow_runs(id) ON DELETE CASCADE,
    node_id     text NOT NULL,
    kind        text NOT NULL DEFAULT 'text',
    activity    text NOT NULL,
    detail      text,
    tool_id     text,
    is_error    boolean NOT NULL DEFAULT false,
    created_at  timestamptz NOT NULL DEFAULT now()
)";
const INDEX_ACTIVITY_RUN_ID: &str =
    "CREATE INDEX IF NOT EXISTS idx_harness_run_activity_run_id ON harness_run_activity(run_id, id)";
/// Bring a Phase-1 activity table (text-only) up to the typed schema. Idempotent.
const ALTER_ACTIVITY_KIND: &str =
    "ALTER TABLE harness_run_activity ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'text'";
const ALTER_ACTIVITY_DETAIL: &str =
    "ALTER TABLE harness_run_activity ADD COLUMN IF NOT EXISTS detail text";
const ALTER_ACTIVITY_TOOL_ID: &str =
    "ALTER TABLE harness_run_activity ADD COLUMN IF NOT EXISTS tool_id text";
const ALTER_ACTIVITY_IS_ERROR: &str =
    "ALTER TABLE harness_run_activity ADD COLUMN IF NOT EXISTS is_error boolean NOT NULL DEFAULT false";

const CREATE_NODES: &str = "
CREATE TABLE IF NOT EXISTS harness_run_nodes (
    run_id        text NOT NULL REFERENCES harness_workflow_runs(id) ON DELETE CASCADE,
    ordinal       int  NOT NULL,
    node_id       text NOT NULL,
    status        text NOT NULL,
    provider      text,
    model         text,
    output        text NOT NULL DEFAULT '',
    iterations    int  NOT NULL DEFAULT 0,
    converged     boolean,
    note          text,
    input_tokens  bigint,
    output_tokens bigint,
    cache_read    bigint,
    cache_write   bigint,
    started_at    timestamptz,
    ended_at      timestamptz,
    artifact_content text,
    PRIMARY KEY (run_id, node_id)
)";
/// A Postgres-backed store for workflow runs.
pub struct RunStore {
    pool: PgPool,
}

impl RunStore {
    /// Connect to `database_url` and ensure the schema exists.
    pub async fn connect(database_url: &str) -> Result<Self, PersistError> {
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(database_url)
            .await?;
        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    /// Wrap an existing pool (schema must already exist or call [`Self::migrate`]).
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Create the tables if they don't exist.
    pub async fn migrate(&self) -> Result<(), PersistError> {
        sqlx::query(CREATE_RUNS).execute(&self.pool).await?;
        sqlx::query(ALTER_RUNS_GRAPH).execute(&self.pool).await?;
        sqlx::query(ALTER_RUNS_TRIGGERED_BY)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_TRIGGER_SOURCE)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_TRIGGER_ACTOR)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_TRIGGER_ID)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_INPUTS).execute(&self.pool).await?;
        // After the columns exist, never before.
        sqlx::query(MIGRATE_RUNS_LINEAR_TRIGGER)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_TITLE).execute(&self.pool).await?;
        sqlx::query(ALTER_RUNS_DESCRIPTION)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_OWNER).execute(&self.pool).await?;
        sqlx::query(ALTER_RUNS_HEARTBEAT)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_AB_PAIR_ID)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_RUNS_AB_ARM).execute(&self.pool).await?;
        sqlx::query(ALTER_RUNS_AB_LABEL).execute(&self.pool).await?;
        sqlx::query(ALTER_RUNS_QUEUED_REQUEST)
            .execute(&self.pool)
            .await?;
        sqlx::query(INDEX_RUNS_QUEUED).execute(&self.pool).await?;
        sqlx::query(CREATE_NODES).execute(&self.pool).await?;
        sqlx::query(ALTER_NODES_ARTIFACT)
            .execute(&self.pool)
            .await?;
        sqlx::query(CREATE_ACTIVITY).execute(&self.pool).await?;
        sqlx::query(ALTER_ACTIVITY_KIND).execute(&self.pool).await?;
        sqlx::query(ALTER_ACTIVITY_DETAIL)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_ACTIVITY_TOOL_ID)
            .execute(&self.pool)
            .await?;
        sqlx::query(ALTER_ACTIVITY_IS_ERROR)
            .execute(&self.pool)
            .await?;
        sqlx::query(INDEX_ACTIVITY_RUN_ID)
            .execute(&self.pool)
            .await?;
        sqlx::query(INDEX_RUNS_AB_PAIR).execute(&self.pool).await?;
        sqlx::query(CREATE_PAIR_JUDGE).execute(&self.pool).await?;
        sqlx::query(INDEX_RUNS_RECORDED_AT)
            .execute(&self.pool)
            .await?;
        sqlx::query(INDEX_RUNS_PROJECT_RECORDED_AT)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    /// Persist a run and its per-node records. Idempotent on `run_id`: the run
    /// row is upserted and its node rows are replaced.
    pub async fn record_run(
        &self,
        run_id: &str,
        title: Option<&str>,
        description: Option<&str>,
        project: Option<&str>,
        report: &RunReport,
    ) -> Result<(), PersistError> {
        let mut tx = self.pool.begin().await?;

        // COALESCE keeps a description set at start time if this final write
        // passes None. The title is the other way round: the stored one wins,
        // because a run may have renamed itself (`set_run_title`) once it knew
        // what it was working on, and this final write only carries the name it
        // started with.
        sqlx::query(
            "INSERT INTO harness_workflow_runs (id, workflow_name, title, description, status, project, node_count, graph, recorded_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now())
             ON CONFLICT (id) DO UPDATE SET
                workflow_name = excluded.workflow_name,
                title         = COALESCE(harness_workflow_runs.title, excluded.title),
                description   = COALESCE(excluded.description, harness_workflow_runs.description),
                status        = CASE
                                  WHEN harness_workflow_runs.status = 'cancelled'
                                  THEN harness_workflow_runs.status
                                  ELSE excluded.status
                                END,
                project       = excluded.project,
                node_count    = excluded.node_count,
                graph         = excluded.graph,
                recorded_at   = now()",
        )
        .bind(run_id)
        .bind(&report.workflow)
        .bind(title)
        .bind(description)
        .bind(run_status_str(report.status))
        .bind(project)
        .bind(report.nodes.len() as i32)
        .bind(Json(&report.graph))
        .execute(&mut *tx)
        .await?;

        // Replace node rows so re-recording a run id is clean.
        sqlx::query("DELETE FROM harness_run_nodes WHERE run_id = $1")
            .bind(run_id)
            .execute(&mut *tx)
            .await?;

        for (ordinal, node) in report.nodes.iter().enumerate() {
            sqlx::query(
                "INSERT INTO harness_run_nodes
                   (run_id, ordinal, node_id, status, provider, model, output, iterations,
                    converged, note, input_tokens, output_tokens, cache_read, cache_write,
                    started_at, ended_at, artifact_content)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
            )
            .bind(run_id)
            .bind(ordinal as i32)
            .bind(&node.id)
            .bind(node_status_str(node.status))
            .bind(node.provider.as_deref())
            .bind(node.model.as_deref())
            .bind(&node.output)
            .bind(node.iterations as i32)
            .bind(node.converged)
            .bind(node.note.as_deref())
            .bind(node.usage.input.map(|v| v as i64))
            .bind(node.usage.output.map(|v| v as i64))
            .bind(node.usage.cache_read.map(|v| v as i64))
            .bind(node.usage.cache_write.map(|v| v as i64))
            .bind(node.started_at)
            .bind(node.ended_at)
            .bind(node.artifact_content.as_deref())
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    /// Record a run as **running** at submission time, so it shows in the list
    /// and its detail endpoint resolves (instead of 404ing) before it finishes.
    /// Idempotent: a re-submit of the same id refreshes the topology but never
    /// clobbers an already-terminal status.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_run(
        &self,
        run_id: &str,
        workflow: &str,
        title: Option<&str>,
        description: Option<&str>,
        project: Option<&str>,
        total_nodes: usize,
        graph: &[NodeMeta],
        owner: Option<&str>,
        ab: Option<&AbPairing<'_>>,
        trigger: Option<&Trigger<'_>>,
    ) -> Result<(), PersistError> {
        // Stamp the lease (`owner` + fresh `heartbeat_at`) so this run is
        // claimed by the current instance and protected from reconcile until its
        // heartbeat goes stale. A/B fields are stamped once at start and preserved
        // on conflict (COALESCE) so a re-`start_run` never drops the pairing.
        sqlx::query(
            "INSERT INTO harness_workflow_runs (id, workflow_name, title, description, status, project, node_count, graph, owner, ab_pair_id, ab_arm, ab_label, triggered_by, trigger_source, trigger_actor, trigger_id, heartbeat_at, recorded_at)
             VALUES ($1, $2, $3, $4, 'running', $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, now(), now())
             ON CONFLICT (id) DO UPDATE SET
                workflow_name = excluded.workflow_name,
                title         = COALESCE(excluded.title, harness_workflow_runs.title),
                description   = COALESCE(excluded.description, harness_workflow_runs.description),
                node_count    = excluded.node_count,
                graph         = excluded.graph,
                owner         = excluded.owner,
                ab_pair_id    = COALESCE(harness_workflow_runs.ab_pair_id, excluded.ab_pair_id),
                ab_arm        = COALESCE(harness_workflow_runs.ab_arm, excluded.ab_arm),
                ab_label      = COALESCE(harness_workflow_runs.ab_label, excluded.ab_label),
                -- Preserve-first, like the A/B fields: a re-`start_run` must not
                -- reattribute a run to whoever restarted it.
                triggered_by   = COALESCE(harness_workflow_runs.triggered_by, excluded.triggered_by),
                trigger_source = COALESCE(harness_workflow_runs.trigger_source, excluded.trigger_source),
                trigger_actor  = COALESCE(harness_workflow_runs.trigger_actor, excluded.trigger_actor),
                trigger_id     = COALESCE(harness_workflow_runs.trigger_id, excluded.trigger_id),
                heartbeat_at  = now()",
        )
        .bind(run_id)
        .bind(workflow)
        .bind(title)
        .bind(description)
        .bind(project)
        .bind(total_nodes as i32)
        .bind(Json(graph))
        .bind(owner)
        .bind(ab.map(|a| a.pair_id))
        .bind(ab.map(|a| a.arm))
        .bind(ab.and_then(|a| a.label))
        .bind(trigger.and_then(|t| t.user_id))
        .bind(trigger.and_then(|t| t.source))
        .bind(trigger.and_then(|t| t.actor))
        .bind(trigger.and_then(|t| t.trigger_id))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record a run as **queued**: submitted, visible in the list, but waiting
    /// for a concurrency slot. No `owner` and no heartbeat, because nothing is
    /// executing it — which is also why the stale-lease reaper leaves it alone
    /// (it only reaps `running`).
    ///
    /// The row carries its graph and node count like any other, so a waiting
    /// run shows what it is going to do; and `request`, so the dispatcher can
    /// launch it later without guessing.
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_run(
        &self,
        run_id: &str,
        workflow: &str,
        title: Option<&str>,
        description: Option<&str>,
        project: Option<&str>,
        total_nodes: usize,
        graph: &[NodeMeta],
        ab: Option<&AbPairing<'_>>,
        trigger: Option<&Trigger<'_>>,
        request: &serde_json::Value,
    ) -> Result<(), PersistError> {
        sqlx::query(
            "INSERT INTO harness_workflow_runs (id, workflow_name, title, description, status, project, node_count, graph, ab_pair_id, ab_arm, ab_label, triggered_by, trigger_source, trigger_actor, trigger_id, queued_request, recorded_at)
             VALUES ($1, $2, $3, $4, 'queued', $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, now())
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(run_id)
        .bind(workflow)
        .bind(title)
        .bind(description)
        .bind(project)
        .bind(total_nodes as i32)
        .bind(Json(graph))
        .bind(ab.map(|a| a.pair_id))
        .bind(ab.map(|a| a.arm))
        .bind(ab.and_then(|a| a.label))
        .bind(trigger.and_then(|t| t.user_id))
        .bind(trigger.and_then(|t| t.source))
        .bind(trigger.and_then(|t| t.actor))
        .bind(trigger.and_then(|t| t.trigger_id))
        .bind(Json(request))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// How many runs are waiting for a slot.
    pub async fn count_queued(&self) -> Result<i64, PersistError> {
        let row: (i64,) =
            sqlx::query_as("SELECT count(*) FROM harness_workflow_runs WHERE status = 'queued'")
                .fetch_one(&self.pool)
                .await?;
        Ok(row.0)
    }

    /// The runs waiting for a slot, oldest first.
    ///
    /// The dispatcher needs to *look* before it claims, because whether a run
    /// may start depends on its own `(project, workflow)` and not only on the
    /// global limit — so "take the oldest" is not always the right answer, and
    /// the head of the queue must not block the rest of it.
    pub async fn list_queued(&self, limit: i64) -> Result<Vec<QueuedRun>, PersistError> {
        let rows = sqlx::query_as::<_, QueuedRun>(
            "SELECT id AS run_id, project, workflow_name
             FROM harness_workflow_runs
             WHERE status = 'queued'
             ORDER BY recorded_at
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Take one specific queued run and mark it running for `owner`.
    ///
    /// Returns `None` when the row is no longer queued — someone else claimed
    /// it, or it was cancelled while the dispatcher was deciding. That is the
    /// race check: the `WHERE status = 'queued'` is what makes it safe to call
    /// from several dispatchers at once, so a caller that gets `None` should
    /// simply move on to the next candidate.
    pub async fn claim_queued(
        &self,
        run_id: &str,
        owner: &str,
    ) -> Result<Option<ClaimedRun>, PersistError> {
        let row: Option<(String, Option<serde_json::Value>)> = sqlx::query_as(
            "UPDATE harness_workflow_runs SET status = 'running', owner = $2, heartbeat_at = now()
             WHERE id = $1 AND status = 'queued'
             RETURNING id, queued_request",
        )
        .bind(run_id)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(run_id, request)| ClaimedRun { run_id, request }))
    }

    /// How many runs are executing right now for one `(project, workflow)`.
    ///
    /// This is what a Linear binding's **Max simultaneous tasks** now limits.
    /// Counting *running* rows rather than active claims is the difference that
    /// lets the cap coexist with a queue: a queued run holds a claim but is not
    /// consuming the binding's slot, so counting claims would have the queue
    /// block itself.
    pub async fn count_running_for(
        &self,
        project: &str,
        workflow: &str,
    ) -> Result<i64, PersistError> {
        let row: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM harness_workflow_runs
             WHERE status = 'running' AND project = $1 AND workflow_name = $2",
        )
        .bind(project)
        .bind(workflow)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Renew a running run's lease (`heartbeat_at = now()`). Called periodically
    /// by the owning executor; a no-op once the run is terminal.
    pub async fn heartbeat_run(&self, run_id: &str) -> Result<(), PersistError> {
        sqlx::query(
            "UPDATE harness_workflow_runs SET heartbeat_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Mark a node **running** (on `NodeStarted`) so a reloaded or late-subscribed
    /// run view shows in-flight steps as running rather than pending. Never
    /// downgrades a node that already reached a terminal state.
    pub async fn start_node(
        &self,
        run_id: &str,
        ordinal: i32,
        node_id: &str,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Result<(), PersistError> {
        sqlx::query(
            "INSERT INTO harness_run_nodes (run_id, ordinal, node_id, status, provider, model, started_at)
             VALUES ($1, $2, $3, 'running', $4, $5, now())
             ON CONFLICT (run_id, node_id) DO UPDATE SET
                status = CASE
                    WHEN harness_run_nodes.status IN ('success','failed','skipped','cancelled')
                    THEN harness_run_nodes.status ELSE 'running' END,
                provider = excluded.provider,
                model = excluded.model,
                started_at = COALESCE(harness_run_nodes.started_at, excluded.started_at)",
        )
        .bind(run_id)
        .bind(ordinal)
        .bind(node_id)
        .bind(provider)
        .bind(model)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Upsert a single node row as it reaches a terminal state — so a run's
    /// detail reflects progress live and survives a page refresh.
    pub async fn record_node(
        &self,
        run_id: &str,
        ordinal: i32,
        node: &NodeRun,
    ) -> Result<(), PersistError> {
        sqlx::query(
            "INSERT INTO harness_run_nodes
               (run_id, ordinal, node_id, status, provider, model, output, iterations,
                converged, note, input_tokens, output_tokens, cache_read, cache_write,
                started_at, ended_at, artifact_content)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)
             ON CONFLICT (run_id, node_id) DO UPDATE SET
                ordinal=excluded.ordinal, status=excluded.status, provider=excluded.provider,
                model=excluded.model, output=excluded.output, iterations=excluded.iterations,
                converged=excluded.converged, note=excluded.note,
                input_tokens=excluded.input_tokens, output_tokens=excluded.output_tokens,
                cache_read=excluded.cache_read, cache_write=excluded.cache_write,
                started_at=excluded.started_at, ended_at=excluded.ended_at,
                artifact_content=excluded.artifact_content",
        )
        .bind(run_id)
        .bind(ordinal)
        .bind(&node.id)
        .bind(node_status_str(node.status))
        .bind(node.provider.as_deref())
        .bind(node.model.as_deref())
        .bind(&node.output)
        .bind(node.iterations as i32)
        .bind(node.converged)
        .bind(node.note.as_deref())
        .bind(node.usage.input.map(|v| v as i64))
        .bind(node.usage.output.map(|v| v as i64))
        .bind(node.usage.cache_read.map(|v| v as i64))
        .bind(node.usage.cache_write.map(|v| v as i64))
        .bind(node.started_at)
        .bind(node.ended_at)
        .bind(node.artifact_content.as_deref())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Append one live activity for a node (the durable backing for the progress
    /// feed): its `kind` (text / tool / tool_result), primary line, and optional
    /// detail. Best-effort and append-only: a dropped write just loses one line.
    /// Skips persisting if the run row is gone (the FK would reject it) — e.g. a
    /// late event after a delete.
    pub async fn record_activity(
        &self,
        run_id: &str,
        node_id: &str,
        activity: &harness_dag::Activity,
    ) -> Result<(), PersistError> {
        sqlx::query(
            "INSERT INTO harness_run_activity (run_id, node_id, kind, activity, detail, tool_id, is_error)
             SELECT $1, $2, $3, $4, $5, $6, $7
             WHERE EXISTS (SELECT 1 FROM harness_workflow_runs WHERE id = $1)",
        )
        .bind(run_id)
        .bind(node_id)
        .bind(activity_kind_str(&activity.kind))
        .bind(&activity.text)
        .bind(activity.detail.as_deref())
        .bind(activity.tool_id.as_deref())
        .bind(activity.is_error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Activity lines for a run with `id > after`, oldest first, capped at
    /// `limit`. The UI polls this with the highest `id` it has seen as `after`
    /// (`0` for the first fetch) so each poll returns only what's new.
    pub async fn activity_since(
        &self,
        run_id: &str,
        after: i64,
        limit: i64,
    ) -> Result<Vec<ActivityEvent>, PersistError> {
        let rows = sqlx::query_as::<_, ActivityEvent>(
            "SELECT id, node_id, kind, activity AS text, detail, tool_id, is_error, created_at
             FROM harness_run_activity
             WHERE run_id = $1 AND id > $2
             ORDER BY id ASC
             LIMIT $3",
        )
        .bind(run_id)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Recurring agent-side failures across runs, newest window first.
    ///
    /// Reads the same rows the live feed shows, but across every run instead of
    /// one, and collapses them by [`error_fingerprint`] so a repeated obstacle
    /// reads as a count rather than as scattered lines. `project` narrows to one
    /// project; `days` bounds the window; `scan_limit` bounds how many raw rows
    /// are considered (newest first) so a noisy month cannot pull an unbounded
    /// result set into memory.
    pub async fn activity_error_groups(
        &self,
        project: Option<&str>,
        days: i32,
        scan_limit: i64,
    ) -> Result<Vec<ActivityErrorGroup>, PersistError> {
        let rows: Vec<ActivityErrorRow> = sqlx::query_as(
            // A failing tool result keeps its text in `detail` and leaves
            // `activity` empty, so coalesce. A row with neither carries no
            // failure to report: dropping it beats grouping every one of them
            // under the single fingerprint that a blank message shares.
            "SELECT r.project, r.workflow_name, a.node_id, a.run_id, a.created_at,
                    btrim(COALESCE(NULLIF(a.activity, ''), a.detail, '')) AS message,
                    c.call_tool, c.call_input
                 FROM harness_run_activity a
                 JOIN harness_workflow_runs r ON r.id = a.run_id
                 LEFT JOIN LATERAL (
                     SELECT c.activity AS call_tool, c.detail AS call_input
                       FROM harness_run_activity c
                      WHERE c.run_id = a.run_id AND c.node_id = a.node_id
                        AND c.tool_id = a.tool_id AND c.kind = 'tool' AND c.id < a.id
                      ORDER BY c.id DESC
                      LIMIT 1
                 ) c ON a.tool_id IS NOT NULL
                 WHERE a.is_error
                   AND (NULLIF(btrim(COALESCE(NULLIF(a.activity, ''), a.detail, '')), '') IS NOT NULL
                        OR c.call_tool IS NOT NULL)
                   AND a.created_at >= now() - make_interval(days => $1)
                   AND ($2::text IS NULL OR r.project = $2)
                 ORDER BY a.created_at DESC
                 LIMIT $3",
        )
        .bind(days.max(1))
        .bind(project)
        .bind(scan_limit.max(1))
        .fetch_all(&self.pool)
        .await?;

        // Group in Rust rather than SQL: the fingerprint is the grouping key and
        // it is a plain function, so it stays testable without a database.
        use std::collections::HashMap;
        struct Acc {
            count: i64,
            runs: std::collections::HashSet<String>,
            /// Distinct run ids in first-seen order. Rows arrive newest-first,
            /// so this is newest-first too and the head is the useful end.
            recent_runs: Vec<String>,
            nodes: HashMap<String, i64>,
            sample: String,
            first_seen: DateTime<Utc>,
            last_seen: DateTime<Utc>,
        }
        let mut acc: HashMap<(Option<String>, String, String), Acc> = HashMap::new();
        for row in rows {
            let ActivityErrorRow {
                project,
                workflow_name: workflow,
                node_id,
                message,
                run_id,
                created_at: at,
                call_tool,
                call_input,
            } = row;
            let Some((message, fingerprint)) =
                describe_failure(&message, call_tool.as_deref(), call_input.as_deref())
            else {
                continue;
            };
            let key = (project.clone(), workflow.clone(), fingerprint);
            let e = acc.entry(key).or_insert_with(|| Acc {
                count: 0,
                runs: std::collections::HashSet::new(),
                recent_runs: Vec::new(),
                nodes: HashMap::new(),
                sample: message.clone(),
                first_seen: at,
                last_seen: at,
            });
            e.count += 1;
            if e.runs.insert(run_id.clone()) && e.recent_runs.len() < RECENT_RUN_IDS {
                e.recent_runs.push(run_id);
            }
            *e.nodes.entry(node_id).or_insert(0) += 1;
            if at < e.first_seen {
                e.first_seen = at;
            }
            if at > e.last_seen {
                e.last_seen = at;
                e.sample = message;
            }
        }
        let mut out: Vec<ActivityErrorGroup> = acc
            .into_iter()
            .map(|((project, workflow, _), a)| {
                let mut nodes: Vec<(String, i64)> = a.nodes.into_iter().collect();
                nodes.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
                ActivityErrorGroup {
                    count: a.count,
                    runs: a.runs.len() as i64,
                    run_ids: a.recent_runs,
                    project,
                    workflow,
                    nodes: nodes.into_iter().take(6).map(|(n, _)| n).collect(),
                    sample: a.sample,
                    first_seen: a.first_seen,
                    last_seen: a.last_seen,
                }
            })
            .collect();
        // Most-repeated first, then most recent — the reading order for "what
        // should I write down in CLAUDE.md?".
        out.sort_by(|x, y| {
            y.count
                .cmp(&x.count)
                .then_with(|| y.last_seen.cmp(&x.last_seen))
        });
        Ok(out)
    }

    /// The lines the loop guard wrote (activity text starting `Loop guard:`),
    /// newest first: what `guard_report` counts.
    pub async fn guard_lines(
        &self,
        project: Option<&str>,
        days: i32,
    ) -> Result<Vec<GuardLine>, PersistError> {
        Ok(sqlx::query_as::<_, GuardLine>(
            "SELECT a.run_id, a.node_id, r.project, a.activity AS text, a.created_at
                 FROM harness_run_activity a
                 JOIN harness_workflow_runs r ON r.id = a.run_id
                 WHERE a.kind = 'text'
                   AND a.activity LIKE 'Loop guard:%'
                   AND a.created_at >= now() - make_interval(days => $1)
                   AND ($2::text IS NULL OR r.project = $2)
                 ORDER BY a.created_at DESC
                 LIMIT 2000",
        )
        .bind(days.max(1))
        .bind(project)
        .fetch_all(&self.pool)
        .await?)
    }

    /// A project's failing tool calls, one per line, newest first: what
    /// learned facts are judged by. The same rows as
    /// [`Self::activity_error_groups`], ungrouped, because a fact needs to know
    /// *when* each run hit a failure (before or after the fact went live), not
    /// only how often.
    pub async fn project_error_lines(
        &self,
        project: &str,
        days: i32,
        scan_limit: i64,
    ) -> Result<Vec<ErrorLine>, PersistError> {
        #[derive(sqlx::FromRow)]
        struct Row {
            id: i64,
            run_id: String,
            node_id: String,
            message: String,
            created_at: DateTime<Utc>,
            call_tool: Option<String>,
            call_input: Option<String>,
        }
        let rows = sqlx::query_as::<_, Row>(
            "SELECT a.id, a.run_id, a.node_id, a.created_at,
                    btrim(COALESCE(NULLIF(a.activity, ''), a.detail, '')) AS message,
                    c.call_tool, c.call_input
                 FROM harness_run_activity a
                 JOIN harness_workflow_runs r ON r.id = a.run_id
                 LEFT JOIN LATERAL (
                     SELECT c.activity AS call_tool, c.detail AS call_input
                       FROM harness_run_activity c
                      WHERE c.run_id = a.run_id AND c.node_id = a.node_id
                        AND c.tool_id = a.tool_id AND c.kind = 'tool' AND c.id < a.id
                      ORDER BY c.id DESC
                      LIMIT 1
                 ) c ON a.tool_id IS NOT NULL
                 WHERE a.is_error
                   AND (NULLIF(btrim(COALESCE(NULLIF(a.activity, ''), a.detail, '')), '') IS NOT NULL
                        OR c.call_tool IS NOT NULL)
                   AND a.created_at >= now() - make_interval(days => $1)
                   AND r.project = $2
                 ORDER BY a.created_at DESC
                 LIMIT $3",
        )
        .bind(days.max(1))
        .bind(project)
        .bind(scan_limit.max(1))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let (message, _) =
                    describe_failure(&r.message, r.call_tool.as_deref(), r.call_input.as_deref())?;
                Some(ErrorLine {
                    id: r.id,
                    run_id: r.run_id,
                    node_id: r.node_id,
                    message,
                    created_at: r.created_at,
                })
            })
            .collect())
    }

    /// Record the workflow inputs a run was started with, so the run shows
    /// them and a re-run repeats them.
    pub async fn set_run_inputs(
        &self,
        run_id: &str,
        inputs: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), PersistError> {
        sqlx::query("UPDATE harness_workflow_runs SET inputs = $2 WHERE id = $1")
            .bind(run_id)
            .bind(Json(inputs))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Rename a run, from inside it: a webhook or schedule names its run before
    /// the run has found out what it will work on. Returns whether the run
    /// exists.
    pub async fn set_run_title(&self, run_id: &str, title: &str) -> Result<bool, PersistError> {
        let res = sqlx::query("UPDATE harness_workflow_runs SET title = $2 WHERE id = $1")
            .bind(run_id)
            .bind(title)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Mark a run's terminal status (run finished). Only updates a run that is
    /// still `running` — so a run cancelled out from under the executor (via
    /// [`Self::cancel_run`] or [`Self::reconcile_orphaned_runs`]) stays cancelled
    /// even if the in-flight task later completes.
    pub async fn finish_run(&self, run_id: &str, status: RunStatus) -> Result<(), PersistError> {
        sqlx::query(
            "UPDATE harness_workflow_runs SET status = $2, recorded_at = now()
             WHERE id = $1 AND status = 'running'",
        )
        .bind(run_id)
        .bind(run_status_str(status))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Cancel a still-running run: flip the run and any in-flight (`running`)
    /// node rows to `cancelled`. No-op (returns `false`) if the run is absent or
    /// already terminal, so a finished run can't be "un-finished".
    ///
    /// `queued` counts as cancellable. A run waiting for a slot is exactly the
    /// one an operator is most likely to change their mind about, and leaving it
    /// uncancellable would also strand its Linear claim until it ran.
    pub async fn cancel_run(&self, run_id: &str) -> Result<bool, PersistError> {
        let res = sqlx::query(
            "UPDATE harness_workflow_runs SET status = 'cancelled', recorded_at = now()
             WHERE id = $1 AND status IN ('running', 'queued')",
        )
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE harness_run_nodes SET status = 'cancelled', ended_at = now()
             WHERE run_id = $1 AND status = 'running'",
        )
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(true)
    }

    /// Delete a run and its node rows entirely (for clearing old runs from the
    /// list). Returns `false` if no such run existed.
    pub async fn delete_run(&self, run_id: &str) -> Result<bool, PersistError> {
        sqlx::query("DELETE FROM harness_run_nodes WHERE run_id = $1")
            .bind(run_id)
            .execute(&self.pool)
            .await?;
        let res = sqlx::query("DELETE FROM harness_workflow_runs WHERE id = $1")
            .bind(run_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Reap runs whose **lease has gone stale**: a run still marked `running`
    /// whose `heartbeat_at` is older than `stale_after` (or never set) has no
    /// live executor renewing it — flip it (and its in-flight node rows) to
    /// `cancelled`. Returns the ids of the runs it cancelled, so the caller
    /// can tell whoever follows them.
    ///
    /// Crucially this is **scoped by liveness**, not "all running": a run a
    /// different instance is actively heartbeating is left alone, so a second
    /// replica's startup — or any stray connection (a test, a manual `psql`)
    /// running this — can no longer cancel live runs. Pass `Duration::ZERO` to
    /// reap every running run regardless of heartbeat (the old behaviour).
    pub async fn reconcile_orphaned_runs(
        &self,
        stale_after: std::time::Duration,
    ) -> Result<Vec<String>, PersistError> {
        let secs = stale_after.as_secs_f64();
        let mut tx = self.pool.begin().await?;
        // Node rows first (while their runs are still `running` so the subquery
        // matches), scoped to exactly the stale runs we're about to cancel.
        sqlx::query(
            "UPDATE harness_run_nodes SET status = 'cancelled', ended_at = now()
             WHERE status = 'running' AND run_id IN (
                 SELECT id FROM harness_workflow_runs
                 WHERE status = 'running'
                   AND (heartbeat_at IS NULL OR heartbeat_at < now() - ($1 * interval '1 second')))",
        )
        .bind(secs)
        .execute(&mut *tx)
        .await?;
        let reaped: Vec<(String,)> = sqlx::query_as(
            "UPDATE harness_workflow_runs SET status = 'cancelled', recorded_at = now()
             WHERE status = 'running'
               AND (heartbeat_at IS NULL OR heartbeat_at < now() - ($1 * interval '1 second'))
             RETURNING id",
        )
        .bind(secs)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(reaped.into_iter().map(|r| r.0).collect())
    }

    /// The trigger or schedule that started a run, if one did.
    pub async fn run_trigger_id(&self, run_id: &str) -> Result<Option<String>, PersistError> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT trigger_id FROM harness_workflow_runs WHERE id = $1")
                .bind(run_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|r| r.0))
    }

    /// Fetch a run's status string, if present (for read-back / tests).
    pub async fn run_status(&self, run_id: &str) -> Result<Option<String>, PersistError> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT status FROM harness_workflow_runs WHERE id = $1")
                .bind(run_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| r.0))
    }

    /// IDs of every run currently in `running` status (cross-instance). The
    /// orphan-worktree sweeper keeps these and reclaims all other worktree dirs:
    /// the stale-lease reaper flips hard-killed runs to `cancelled` first, so a
    /// run still `running` here is genuinely live (or about to be reaped) and its
    /// worktree must not be deleted.
    pub async fn running_run_ids(&self) -> Result<std::collections::HashSet<String>, PersistError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM harness_workflow_runs WHERE status = 'running'")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Count of runs for `project` currently in `running` status (cross-instance:
    /// reads persisted state, not just this process's live map).
    pub async fn count_active_runs(&self, project: &str) -> Result<i64, PersistError> {
        let row: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM harness_workflow_runs
             WHERE project = $1 AND status = 'running'",
        )
        .bind(project)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.0)
    }

    /// Count persisted node rows for a run.
    pub async fn node_count(&self, run_id: &str) -> Result<i64, PersistError> {
        let row: (i64,) =
            sqlx::query_as("SELECT count(*) FROM harness_run_nodes WHERE run_id = $1")
                .bind(run_id)
                .fetch_one(&self.pool)
                .await?;
        Ok(row.0)
    }

    /// List the most recently recorded runs (newest first).
    pub async fn list_runs(&self, limit: i64) -> Result<Vec<RunSummary>, PersistError> {
        let rows = sqlx::query_as::<_, RunSummary>(
            "SELECT r.id, r.workflow_name, r.title, NULL::text AS description, r.status, r.project,
                    r.node_count, r.recorded_at,
                    MIN(n.started_at) AS started_at, MAX(n.ended_at) AS ended_at,
                    r.ab_pair_id, r.ab_arm, r.ab_label, r.triggered_by,
                    r.trigger_source, r.trigger_actor, r.trigger_id, r.inputs
             FROM harness_workflow_runs r
             LEFT JOIN harness_run_nodes n ON n.run_id = r.id
             GROUP BY r.id
             ORDER BY r.recorded_at DESC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// List the most recently recorded runs for a project (newest first).
    pub async fn list_runs_for_project(
        &self,
        project: &str,
        limit: i64,
    ) -> Result<Vec<RunSummary>, PersistError> {
        let rows = sqlx::query_as::<_, RunSummary>(
            "SELECT r.id, r.workflow_name, r.title, NULL::text AS description, r.status, r.project,
                    r.node_count, r.recorded_at,
                    MIN(n.started_at) AS started_at, MAX(n.ended_at) AS ended_at,
                    r.ab_pair_id, r.ab_arm, r.ab_label, r.triggered_by,
                    r.trigger_source, r.trigger_actor, r.trigger_id, r.inputs
             FROM harness_workflow_runs r
             LEFT JOIN harness_run_nodes n ON n.run_id = r.id
             WHERE r.project = $1
             GROUP BY r.id
             ORDER BY r.recorded_at DESC
             LIMIT $2",
        )
        .bind(project)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// The runs an improvement review of `workflow` in `project` would read:
    /// newest first, at most `limit`, finished after `since` when given.
    ///
    /// Only runs worth learning from: finished (completed or failed — a
    /// failure teaches the most; a cancelled run says nothing about the
    /// workflow), not an arm of an A/B comparison (two models on one task is
    /// an experiment, not the workflow's normal work), and one whose agents
    /// actually used a model. A dry run (the echo agent) or a workflow of
    /// shell steps only has no agent session to learn from — and dry runs
    /// aren't recorded as such, so token usage is how they are told apart.
    pub async fn improvement_candidates(
        &self,
        workflow: &str,
        project: &str,
        since: Option<chrono::DateTime<chrono::Utc>>,
        limit: i64,
    ) -> Result<Vec<String>, PersistError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT r.id
             FROM harness_workflow_runs r
             WHERE r.workflow_name = $1
               AND r.project = $2
               AND r.status IN ('completed', 'failed')
               AND r.ab_pair_id IS NULL
               AND ($3::timestamptz IS NULL OR r.recorded_at > $3)
               AND EXISTS (
                   SELECT 1 FROM harness_run_nodes n
                   WHERE n.run_id = r.id
                     AND COALESCE(n.input_tokens, 0) + COALESCE(n.output_tokens, 0) > 0
               )
             ORDER BY r.recorded_at DESC
             LIMIT $4",
        )
        .bind(workflow)
        .bind(project)
        .bind(since)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    /// Runs fired for a Linear issue, newest first, found by its identifier
    /// (e.g. `ECOM-44`) at the start of the run title.
    ///
    /// The title, not the claim table: both Linear entry points title a run
    /// `"<identifier> <issue title>"`, a Rerun copies the title, and the Rerun
    /// button *deletes* the earlier claims — so the run whose PR is being asked
    /// about is often the one with no claim left. Matching is case-insensitive;
    /// `identifier` is used literally (LIKE wildcards in it are escaped).
    pub async fn list_runs_for_issue(
        &self,
        identifier: &str,
        limit: i64,
    ) -> Result<Vec<RunSummary>, PersistError> {
        let escaped = identifier
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let rows = sqlx::query_as::<_, RunSummary>(
            "SELECT r.id, r.workflow_name, r.title, NULL::text AS description, r.status, r.project,
                    r.node_count, r.recorded_at,
                    MIN(n.started_at) AS started_at, MAX(n.ended_at) AS ended_at,
                    r.ab_pair_id, r.ab_arm, r.ab_label, r.triggered_by,
                    r.trigger_source, r.trigger_actor, r.trigger_id, r.inputs
             FROM harness_workflow_runs r
             LEFT JOIN harness_run_nodes n ON n.run_id = r.id
             WHERE lower(r.title) = lower($1) OR r.title ILIKE $2 || ' %'
             GROUP BY r.id
             ORDER BY r.recorded_at DESC
             LIMIT $3",
        )
        .bind(identifier)
        .bind(escaped)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// The runs of one A/B pair, ordered by arm (`a` then `b`). Usually two.
    pub async fn list_runs_for_pair(&self, pair_id: &str) -> Result<Vec<RunSummary>, PersistError> {
        let rows = sqlx::query_as::<_, RunSummary>(
            "SELECT r.id, r.workflow_name, r.title, r.description, r.status, r.project,
                    r.node_count, r.recorded_at,
                    MIN(n.started_at) AS started_at, MAX(n.ended_at) AS ended_at,
                    r.ab_pair_id, r.ab_arm, r.ab_label, r.triggered_by,
                    r.trigger_source, r.trigger_actor, r.trigger_id, r.inputs
             FROM harness_workflow_runs r
             LEFT JOIN harness_run_nodes n ON n.run_id = r.id
             WHERE r.ab_pair_id = $1
             GROUP BY r.id
             ORDER BY r.ab_arm ASC, r.recorded_at ASC",
        )
        .bind(pair_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Record (upsert) which run judged an A/B pair. Re-judging replaces it.
    pub async fn set_pair_judge(
        &self,
        pair_id: &str,
        judge_run_id: &str,
    ) -> Result<(), PersistError> {
        sqlx::query(
            "INSERT INTO harness_ab_pair_judge (pair_id, judge_run_id, created_at)
             VALUES ($1, $2, now())
             ON CONFLICT (pair_id) DO UPDATE SET
                judge_run_id = excluded.judge_run_id,
                created_at   = now()",
        )
        .bind(pair_id)
        .bind(judge_run_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The run id that judged a pair, if any.
    pub async fn get_pair_judge(&self, pair_id: &str) -> Result<Option<String>, PersistError> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT judge_run_id FROM harness_ab_pair_judge WHERE pair_id = $1")
                .bind(pair_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(id,)| id))
    }

    /// List the most recently recorded runs without a project (newest first).
    pub async fn list_unassigned_runs(&self, limit: i64) -> Result<Vec<RunSummary>, PersistError> {
        let rows = sqlx::query_as::<_, RunSummary>(
            "SELECT r.id, r.workflow_name, r.title, NULL::text AS description, r.status, r.project,
                    r.node_count, r.recorded_at,
                    MIN(n.started_at) AS started_at, MAX(n.ended_at) AS ended_at,
                    r.ab_pair_id, r.ab_arm, r.ab_label, r.triggered_by,
                    r.trigger_source, r.trigger_actor, r.trigger_id, r.inputs
             FROM harness_workflow_runs r
             LEFT JOIN harness_run_nodes n ON n.run_id = r.id
             WHERE r.project IS NULL OR btrim(r.project) = ''
             GROUP BY r.id
             ORDER BY r.recorded_at DESC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Per-project, per-day counts of **finished** runs since `since`, for the
    /// dashboard. Buckets on `recorded_at` (this table has no `ended_at`; on a
    /// terminal transition `recorded_at` is set to `now()`), in UTC, and counts
    /// only terminal statuses so in-flight runs don't inflate "what got done".
    pub async fn runs_daily_summary(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<RunDailyCount>, PersistError> {
        let rows = sqlx::query_as::<_, RunDailyCount>(
            "SELECT project, date_trunc('day', recorded_at AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS day, status, count(*) AS count
             FROM harness_workflow_runs
             WHERE recorded_at >= $1
               AND status IN ('completed', 'failed', 'cancelled')
             GROUP BY project, day, status
             ORDER BY day DESC",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Run counts and the latest run for every workflow that has ever run,
    /// with `recent_runs` counting those recorded since `since`.
    ///
    /// Keyed on the name a run was started under: a renamed workflow starts
    /// from nothing, and one recreated under an old name inherits its runs.
    pub async fn workflow_usage(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<WorkflowUsage>, PersistError> {
        let rows = sqlx::query_as::<_, WorkflowUsage>(
            "SELECT workflow_name,
                    COUNT(*)::BIGINT AS runs,
                    COUNT(*) FILTER (WHERE recorded_at >= $1)::BIGINT AS recent_runs,
                    MAX(recorded_at) AS last_run_at,
                    (ARRAY_AGG(id ORDER BY recorded_at DESC, id))[1] AS last_run_id,
                    (ARRAY_AGG(status ORDER BY recorded_at DESC, id))[1] AS last_status
             FROM harness_workflow_runs
             GROUP BY workflow_name",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Finished runs recorded since `since`, for the dashboard's metrics:
    /// optionally one project's, never the harness's own `excluded` workflows.
    pub async fn dashboard_runs(
        &self,
        since: DateTime<Utc>,
        project: Option<&str>,
        excluded: &[String],
    ) -> Result<Vec<DashboardRun>, PersistError> {
        let rows = sqlx::query_as::<_, DashboardRun>(
            "SELECT r.id, r.workflow_name, r.title, r.status, r.recorded_at,
                    EXTRACT(EPOCH FROM (MAX(n.ended_at) - MIN(n.started_at)))::float8 AS secs
             FROM harness_workflow_runs r
             LEFT JOIN harness_run_nodes n ON n.run_id = r.id
             WHERE r.recorded_at >= $1
               AND r.status IN ('completed', 'failed', 'cancelled')
               AND ($2::text IS NULL OR r.project = $2)
               AND NOT (r.workflow_name = ANY($3))
             GROUP BY r.id",
        )
        .bind(since)
        .bind(project)
        .bind(excluded)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Token usage per (run, model) for the runs [`Self::dashboard_runs`]
    /// returns with the same arguments.
    pub async fn dashboard_tokens(
        &self,
        since: DateTime<Utc>,
        project: Option<&str>,
        excluded: &[String],
    ) -> Result<Vec<RunModelTokens>, PersistError> {
        let rows = sqlx::query_as::<_, RunModelTokens>(
            "SELECT n.run_id, n.model,
                    COALESCE(SUM(n.input_tokens), 0)::BIGINT  AS input_tokens,
                    COALESCE(SUM(n.output_tokens), 0)::BIGINT AS output_tokens,
                    COALESCE(SUM(n.cache_read), 0)::BIGINT    AS cache_read,
                    COALESCE(SUM(n.cache_write), 0)::BIGINT   AS cache_write
             FROM harness_run_nodes n
             JOIN harness_workflow_runs r ON r.id = n.run_id
             WHERE r.recorded_at >= $1
               AND r.status IN ('completed', 'failed', 'cancelled')
               AND ($2::text IS NULL OR r.project = $2)
               AND NOT (r.workflow_name = ANY($3))
               AND n.model IS NOT NULL
             GROUP BY n.run_id, n.model",
        )
        .bind(since)
        .bind(project)
        .bind(excluded)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Summed token usage per model across all nodes finished since `since`.
    /// Feeds billing calibration: roll usage up by model lane, price it, and
    /// compare against how much of a subscription window it consumed.
    pub async fn token_sums_by_model_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<ModelTokenSum>, PersistError> {
        let rows = sqlx::query_as::<_, ModelTokenSum>(
            // SUM() over a BIGINT column yields NUMERIC in Postgres; cast back
            // to BIGINT so it decodes into the i64 fields of ModelTokenSum.
            "SELECT model,
                    COALESCE(SUM(input_tokens), 0)::BIGINT  AS input_tokens,
                    COALESCE(SUM(output_tokens), 0)::BIGINT AS output_tokens,
                    COALESCE(SUM(cache_read), 0)::BIGINT    AS cache_read,
                    COALESCE(SUM(cache_write), 0)::BIGINT   AS cache_write
             FROM harness_run_nodes
             WHERE model IS NOT NULL AND ended_at >= $1
             GROUP BY model",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Fetch a run plus its node rows (ordered by declaration order).
    pub async fn get_run(&self, run_id: &str) -> Result<Option<RunDetail>, PersistError> {
        let run = sqlx::query_as::<_, RunSummary>(
            "SELECT r.id, r.workflow_name, r.title, r.description, r.status, r.project,
                    r.node_count, r.recorded_at,
                    MIN(n.started_at) AS started_at, MAX(n.ended_at) AS ended_at,
                    r.ab_pair_id, r.ab_arm, r.ab_label, r.triggered_by,
                    r.trigger_source, r.trigger_actor, r.trigger_id, r.inputs
             FROM harness_workflow_runs r
             LEFT JOIN harness_run_nodes n ON n.run_id = r.id
             WHERE r.id = $1
             GROUP BY r.id",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(run) = run else {
            return Ok(None);
        };
        let graph: (Json<Vec<NodeMeta>>,) =
            sqlx::query_as("SELECT graph FROM harness_workflow_runs WHERE id = $1")
                .bind(run_id)
                .fetch_one(&self.pool)
                .await?;
        // The error count is joined in rather than stored on the node row: it is
        // derived from the activity feed, which keeps arriving after a node's
        // own row is written, so a stored copy would be a snapshot taken too
        // early. Aggregating in the subquery (not a `GROUP BY` over the join)
        // keeps one row per node whatever the feed holds.
        let nodes = sqlx::query_as::<_, PersistedNode>(
            "SELECT n.node_id, n.ordinal, n.status, n.provider, n.model, n.output, n.iterations,
                    n.converged, n.note, n.input_tokens, n.output_tokens, n.cache_read,
                    n.cache_write, n.started_at, n.ended_at, n.artifact_content,
                    COALESCE(e.errors, 0) AS error_count
             FROM harness_run_nodes n
             LEFT JOIN (
                 SELECT node_id, COUNT(*) AS errors
                 FROM harness_run_activity
                 WHERE run_id = $1 AND is_error
                 GROUP BY node_id
             ) e ON e.node_id = n.node_id
             WHERE n.run_id = $1 ORDER BY n.ordinal",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(Some(RunDetail {
            run,
            nodes,
            graph: graph.0 .0,
        }))
    }
}

fn run_status_str(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

fn activity_kind_str(k: &harness_dag::ActivityKind) -> &'static str {
    match k {
        harness_dag::ActivityKind::Text => "text",
        harness_dag::ActivityKind::Tool => "tool",
        harness_dag::ActivityKind::ToolResult => "tool_result",
    }
}

fn node_status_str(s: NodeStatus) -> &'static str {
    match s {
        NodeStatus::Success => "success",
        NodeStatus::Failed => "failed",
        NodeStatus::Skipped => "skipped",
        NodeStatus::Cancelled => "cancelled",
    }
}

/// Guard for Postgres-dependent tests: only treat a URL as a test database when
/// its name clearly says so (CI uses `harness_test`). A production DB name like
/// `harness` returns false, so pointing `HARNESS_DATABASE_URL` at the cluster can
/// never let a test create rows or run a destructive statement against it. Used
/// by every persist crate's test `db_url()` gate.
#[cfg(test)]
pub(crate) fn is_test_db(url: &str) -> bool {
    let db = url.rsplit('/').next().unwrap_or(url);
    let db = db.split(['?', '#']).next().unwrap_or(db);
    db.to_ascii_lowercase().contains("test")
}

#[cfg(test)]
mod fingerprint_tests {
    use super::error_fingerprint as fp;

    /// The point of the fingerprint is that the *same obstacle* groups even when
    /// the message carries per-run noise. These pairs must land in one group.
    #[test]
    fn run_specific_noise_does_not_split_a_group() {
        assert_eq!(fp("timed out after 1243ms"), fp("timed out after 87ms"));
        assert_eq!(
            fp("run 4f3a9c2e1b7d8a05 failed to start"),
            fp("run 91bc0de4a2f36587 failed to start")
        );
        assert_eq!(fp("retry 1 of 3"), fp("retry 2 of 3"));
    }

    /// And genuinely different obstacles must not collapse into one, or the count
    /// stops meaning anything.
    #[test]
    fn different_failures_stay_apart() {
        assert_ne!(fp("permission denied"), fp("path not found"));
        assert_ne!(
            fp("cannot find module ./stores"),
            fp("cannot find module ./sanity")
        );
    }

    #[test]
    fn the_shape_is_still_readable_and_bounded() {
        // A fingerprint is a key, but it should not be gibberish when logged.
        assert!(fp("typecheck failed with 42 errors").contains("typecheck failed with"));
        assert!(fp(&"x".repeat(500)).chars().count() <= 200);
        assert_eq!(
            fp("   trailing and leading   ").trim(),
            fp("trailing and leading")
        );
    }

    /// The empty "failures" seen in real runs say nothing to learn from or
    /// redirect over; real ones, however short, do.
    #[test]
    fn a_failure_that_says_nothing_is_not_informative() {
        use super::informative_failure as info;
        for empty in ["(no output)", "  (No Output) ", "---", "1", "", "ok."] {
            assert!(!info(empty), "{empty:?}");
        }
        for real in [
            "error: command not found: bunx",
            "permission denied: .env",
            "exploration.md",
        ] {
            assert!(info(real), "{real:?}");
        }
        // Built from the call, but still an expected-to-fail check, not a lesson.
        assert!(!info("Bash `grep -q x f.ts` failed with no output"));
    }

    /// A result that says nothing is described by the call it answers, and
    /// grouped by the kind of command rather than all together.
    #[test]
    fn a_silent_failure_is_named_by_its_command() {
        use super::describe_failure as describe;
        let (text, key) =
            describe("(no output)", Some("Bash"), Some(r#"grep -q "foo" a.ts"#)).unwrap();
        assert_eq!(text, r#"Bash `grep -q "foo" a.ts` failed with no output"#);
        assert_eq!(key, "Bash `grep -q` failed with no output");
        // Another grep with other arguments groups with it; another command doesn't.
        let (_, same) = describe("", Some("Bash"), Some("grep -q bar b.ts")).unwrap();
        assert_eq!(same, key);
        let (_, other) =
            describe("(no output)", Some("Bash"), Some("test -f apps/web/.env")).unwrap();
        assert_eq!(other, "Bash `test -f` failed with no output");
        let (_, git) = describe("(no output)", Some("Bash"), Some("git diff --quiet")).unwrap();
        assert_eq!(git, "Bash `git diff --quiet` failed with no output");

        // A result that says something keeps its own words and fingerprint.
        let (text, key) =
            describe("permission denied: .env", Some("Bash"), Some("cat .env")).unwrap();
        assert_eq!(text, "permission denied: .env");
        assert_eq!(key, super::error_fingerprint("permission denied: .env"));
        // Nothing to say and no call: dropped, as before. `(no output)` without
        // a call is still reported as it was.
        assert_eq!(describe("  ", None, None), None);
        assert_eq!(
            describe("(no output)", None, None).unwrap().0,
            "(no output)"
        );
        // A call with no recorded input still names the tool.
        assert_eq!(
            describe("", Some("Read"), None).unwrap().0,
            "Read failed with no output"
        );
    }

    #[test]
    fn a_commands_shape_stops_at_its_first_argument() {
        use super::command_shape as shape;
        assert_eq!(shape("cmp -s a.txt b.txt"), "cmp -s");
        assert_eq!(shape("git diff --quiet origin/main"), "git diff --quiet");
        assert_eq!(shape("npm run lint -- --max-warnings=0"), "npm run lint --");
        assert_eq!(shape("FOO=1 make"), super::error_fingerprint("FOO=1 make"));
        assert_eq!(shape("grep -q x f.ts\necho done"), "grep -q");
        assert_eq!(shape("npm run lint"), "npm run lint");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_dag::{NodeRun, Usage};

    /// Postgres-dependent tests run only when HARNESS_DATABASE_URL is set to a
    /// **test** database (CI provides `harness_test`; locally `docker compose up
    /// -d postgres` + export it). A non-test URL is ignored so these tests can
    /// never touch a production DB.
    fn db_url() -> Option<String> {
        let url = std::env::var("HARNESS_DATABASE_URL").ok()?;
        is_test_db(&url).then_some(url)
    }

    fn sample_report() -> RunReport {
        RunReport {
            workflow: "demo".into(),
            status: RunStatus::Completed,
            graph: vec![
                harness_dag::NodeMeta {
                    id: "build".into(),
                    depends_on: vec![],
                    category: Some("implementation".into()),
                    group: None,
                    artifact: None,
                    linear_comment: false,
                    routes: vec![],
                    when: None,
                },
                harness_dag::NodeMeta {
                    id: "review".into(),
                    depends_on: vec!["build".into()],
                    category: None,
                    group: None,
                    artifact: None,
                    linear_comment: false,
                    routes: vec![],
                    when: None,
                },
            ],
            nodes: vec![
                NodeRun {
                    id: "build".into(),
                    status: NodeStatus::Success,
                    provider: Some("claude".into()),
                    model: Some("sonnet".into()),
                    output: "built".into(),
                    usage: Usage {
                        input: Some(100),
                        output: Some(20),
                        cache_read: None,
                        cache_write: None,
                    },
                    iterations: 1,
                    converged: None,
                    note: None,
                    started_at: Some(chrono::Utc::now()),
                    ended_at: Some(chrono::Utc::now()),
                    artifact_content: Some("# explore\nsample".into()),
                },
                NodeRun {
                    id: "review".into(),
                    status: NodeStatus::Skipped,
                    provider: None,
                    model: None,
                    output: String::new(),
                    usage: Usage::default(),
                    iterations: 0,
                    converged: None,
                    note: Some("dependency failed".into()),
                    started_at: None,
                    ended_at: None,
                    artifact_content: None,
                },
            ],
        }
    }

    /// A rerun copies the title, so the issue's runs are every title that starts
    /// with its identifier as a whole word: `ECOM-4` must not pick up `ECOM-44`.
    #[tokio::test]
    #[serial_test::serial]
    async fn lists_runs_for_an_issue_by_title_prefix() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let ts = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let ident = format!("ZQ{ts}-4");
        let report = sample_report();
        let runs = [
            (format!("iss-a-{ts}"), format!("{ident} Add wishlist")),
            (format!("iss-b-{ts}"), format!("{ident} Add wishlist")),
            (format!("iss-c-{ts}"), ident.clone()),
            (format!("iss-d-{ts}"), format!("{ident}4 Something else")),
            (format!("iss-e-{ts}"), format!("Fix {ident} later")),
        ];
        for (id, title) in &runs {
            store
                .record_run(id, Some(title), None, Some("proj-a"), &report)
                .await
                .expect("record");
        }

        let found: Vec<String> = store
            .list_runs_for_issue(&ident.to_lowercase(), 50)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(found.len(), 3, "{found:?}");
        for id in [&runs[0].0, &runs[1].0, &runs[2].0] {
            assert!(found.contains(id), "{id} missing from {found:?}");
        }
        // A LIKE wildcard in the argument is literal, not a match-anything.
        assert!(store
            .list_runs_for_issue(&format!("ZQ{ts}-%"), 50)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn workflow_usage_counts_runs_and_names_the_latest() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let ts = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let mut report = sample_report();
        report.workflow = format!("usage-{ts}");
        let (first, second) = (format!("use-a-{ts}"), format!("use-b-{ts}"));
        for id in [&first, &second] {
            store
                .record_run(id, None, None, Some("proj-a"), &report)
                .await
                .expect("record");
        }

        let find = |rows: Vec<WorkflowUsage>| {
            rows.into_iter()
                .find(|u| u.workflow_name == report.workflow)
                .expect("the workflow has usage")
        };
        let hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
        let usage = find(store.workflow_usage(hour_ago).await.unwrap());
        assert_eq!((usage.runs, usage.recent_runs), (2, 2));
        assert_eq!(usage.last_run_id, second);
        assert_eq!(usage.last_status, "completed");

        // A cutoff after both runs: still counted, no longer recent.
        let later = chrono::Utc::now() + chrono::Duration::hours(1);
        let usage = find(store.workflow_usage(later).await.unwrap());
        assert_eq!((usage.runs, usage.recent_runs), (2, 0));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn records_run_and_reads_back() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let run_id = format!(
            "test-run-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        let report = sample_report();

        store
            .record_run(
                &run_id,
                Some("My task"),
                Some("Implement X end to end"),
                Some("proj-a"),
                &report,
            )
            .await
            .expect("record");

        assert_eq!(
            store.run_status(&run_id).await.unwrap().as_deref(),
            Some("completed")
        );
        assert_eq!(store.node_count(&run_id).await.unwrap(), 2);

        // Idempotent re-record keeps node count stable.
        store
            .record_run(
                &run_id,
                Some("My task"),
                Some("Implement X end to end"),
                Some("proj-a"),
                &report,
            )
            .await
            .unwrap();
        assert_eq!(store.node_count(&run_id).await.unwrap(), 2);

        // list_runs includes metadata only; get_run returns ordered node detail and description.
        let listed = store.list_runs(50).await.unwrap();
        let listed_run = listed
            .iter()
            .find(|r| r.id == run_id && r.node_count == 2)
            .expect("listed run");
        assert!(
            listed_run.description.is_none(),
            "list_runs must redact long task descriptions"
        );
        // The "build" node carries start/end timestamps, so the run's derived
        // timing (MIN start / MAX end across nodes) must be populated.
        assert!(
            listed_run.started_at.is_some(),
            "list_runs must derive started_at from node timings"
        );
        assert!(
            listed_run.ended_at.is_some(),
            "list_runs must derive ended_at from node timings"
        );
        let detail = store.get_run(&run_id).await.unwrap().expect("detail");
        assert_eq!(detail.run.status, "completed");
        assert_eq!(detail.nodes.len(), 2);
        assert_eq!(detail.nodes[0].node_id, "build");
        assert_eq!(detail.nodes[0].input_tokens, Some(100));
        assert_eq!(
            detail.nodes[0].artifact_content.as_deref(),
            Some("# explore\nsample")
        );
        assert_eq!(detail.nodes[1].artifact_content, None);
        assert_eq!(detail.nodes[1].node_id, "review");
        assert_eq!(detail.nodes[1].status, "skipped");
        // Topology round-trips: review depends on build.
        assert_eq!(detail.graph.len(), 2);
        assert_eq!(detail.graph[1].id, "review");
        assert_eq!(detail.graph[1].depends_on, vec!["build".to_string()]);
        assert_eq!(
            detail.run.description.as_deref(),
            Some("Implement X end to end")
        );
        assert!(store.get_run("does-not-exist").await.unwrap().is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runs_daily_summary_groups_by_project_day_and_status() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");

        let uid = |prefix: &str| {
            format!(
                "{prefix}-{}",
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            )
        };
        // Unique project names: `runs_daily_summary` buckets by project over a
        // 1-day window of the SHARED test DB, so fixed names would also count
        // rows other runs left behind (the "left: 3, right: 2" flake).
        let proj_a = uid("proj-a");
        let proj_b = uid("proj-b");

        // Two completed runs in proj-a.
        let mut report_a = sample_report();
        report_a.status = RunStatus::Completed;
        for i in 0..2 {
            let run_id = uid(&format!("test-dash-a-{i}"));
            store
                .record_run(
                    &run_id,
                    Some("task-a"),
                    None,
                    Some(proj_a.as_str()),
                    &report_a,
                )
                .await
                .unwrap();
        }

        // One failed run in proj-b.
        let mut report_b = sample_report();
        report_b.status = RunStatus::Failed;
        let run_id_b = uid("test-dash-b");
        store
            .record_run(
                &run_id_b,
                Some("task-b"),
                None,
                Some(proj_b.as_str()),
                &report_b,
            )
            .await
            .unwrap();

        // One running run (should be excluded from the aggregate).
        let run_id_c = uid("test-dash-c");
        store
            .start_run(
                &run_id_c,
                &report_a.workflow,
                Some("task-c"),
                None,
                Some(proj_a.as_str()),
                2,
                &report_a.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        let rows = store
            .runs_daily_summary(chrono::Utc::now() - chrono::Duration::days(1))
            .await
            .unwrap();

        let proj_a_completed: i64 = rows
            .iter()
            .filter(|r| r.project.as_deref() == Some(proj_a.as_str()) && r.status == "completed")
            .map(|r| r.count)
            .sum();
        let proj_b_failed: i64 = rows
            .iter()
            .filter(|r| r.project.as_deref() == Some(proj_b.as_str()) && r.status == "failed")
            .map(|r| r.count)
            .sum();
        let any_running = rows.iter().any(|r| r.status == "running");

        assert_eq!(proj_a_completed, 2, "proj-a should have 2 completed runs");
        assert_eq!(proj_b_failed, 1, "proj-b should have 1 failed run");
        assert!(!any_running, "running runs must be excluded from aggregate");
        for r in &rows {
            assert_eq!(
                r.day.time(),
                chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                "day bucket must be at UTC midnight"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runs_daily_summary_excludes_runs_outside_window() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");

        let uid = |prefix: &str| {
            format!(
                "{prefix}-{}",
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            )
        };

        let mut report = sample_report();
        report.status = RunStatus::Completed;
        let run_id = uid("test-dash-window");
        store
            .record_run(&run_id, Some("task"), None, Some("proj"), &report)
            .await
            .unwrap();

        // Backdate the run so it falls outside a 1-hour window.
        sqlx::query(
            "UPDATE harness_workflow_runs SET recorded_at = now() - interval '2 hours' WHERE id = $1",
        )
        .bind(&run_id)
        .execute(&store.pool)
        .await
        .unwrap();

        let rows = store
            .runs_daily_summary(chrono::Utc::now() - chrono::Duration::hours(1))
            .await
            .unwrap();

        assert!(
            rows.iter().all(|r| r.project.as_deref() != Some("proj")),
            "runs older than the since window must be excluded"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn incremental_start_node_finish_round_trip() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let run_id = format!(
            "test-incr-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        let report = sample_report();

        // start_run → visible as `running` with the topology, before any node.
        store
            .start_run(
                &run_id,
                &report.workflow,
                Some("Incremental task"),
                Some("Incremental description"),
                None,
                report.nodes.len(),
                &report.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let detail = store
            .get_run(&run_id)
            .await
            .unwrap()
            .expect("running detail");
        assert_eq!(detail.run.status, "running");
        assert_eq!(detail.run.title.as_deref(), Some("Incremental task"));
        assert_eq!(
            detail.run.description.as_deref(),
            Some("Incremental description")
        );
        assert_eq!(detail.run.node_count, 2);
        assert_eq!(detail.graph.len(), 2);
        assert!(detail.nodes.is_empty(), "no nodes finished yet");

        // record_node → the node appears immediately.
        store
            .record_node(&run_id, 0, &report.nodes[0])
            .await
            .unwrap();
        let detail = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(detail.nodes.len(), 1);
        assert_eq!(detail.nodes[0].node_id, "build");

        // record_run with None description must NOT clobber the start-time value (COALESCE).
        store
            .record_run(&run_id, None, None, None, &report)
            .await
            .unwrap();
        let detail = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(
            detail.run.description.as_deref(),
            Some("Incremental description"),
            "COALESCE must preserve start-time description"
        );

        // A run that renamed itself keeps the name through its final write,
        // which carries only the name it started with.
        assert!(store
            .set_run_title(&run_id, "Resolve conflicts: #12")
            .await
            .unwrap());
        store
            .record_run(&run_id, Some("Incremental task"), None, None, &report)
            .await
            .unwrap();
        let detail = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(detail.run.title.as_deref(), Some("Resolve conflicts: #12"));
        assert!(!store.set_run_title("no-such-run", "x").await.unwrap());

        // finish_run → terminal status.
        store
            .finish_run(&run_id, RunStatus::Completed)
            .await
            .unwrap();
        assert_eq!(
            store.run_status(&run_id).await.unwrap().as_deref(),
            Some("completed")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn activity_log_appends_and_pages_by_cursor() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let run_id = format!(
            "test-activity-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        let report = sample_report();
        store
            .start_run(
                &run_id,
                &report.workflow,
                None,
                None,
                None,
                2,
                &report.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Append a typed feed for the "build" node: a tool call, its result
        // (same tool_id, for pairing), then text.
        let acts = [
            harness_dag::Activity::tool("bash", Some("cargo test".into()), Some("toolu_1".into())),
            harness_dag::Activity::tool_result("test result: ok", Some("toolu_1".into()), false),
            harness_dag::Activity::text("📋 1/3 first task"),
        ];
        for a in &acts {
            store.record_activity(&run_id, "build", a).await.unwrap();
        }

        // First fetch (after=0) returns all three, oldest first, with kind/detail/tool_id.
        let all = store.activity_since(&run_id, 0, 100).await.unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].kind, "tool");
        assert_eq!(all[0].text, "bash");
        assert_eq!(all[0].detail.as_deref(), Some("cargo test"));
        assert_eq!(all[0].tool_id.as_deref(), Some("toolu_1"));
        assert_eq!(all[1].kind, "tool_result");
        assert_eq!(all[1].detail.as_deref(), Some("test result: ok"));
        assert_eq!(all[1].tool_id.as_deref(), Some("toolu_1")); // pairs with the call
        assert!(!all[1].is_error);
        assert_eq!(all[2].kind, "text");
        assert_eq!(all[2].text, "📋 1/3 first task");
        assert!(all[0].id < all[1].id && all[1].id < all[2].id, "ids ascend");

        // Paging by cursor returns only newer lines.
        let after = all[1].id;
        let tail = store.activity_since(&run_id, after, 100).await.unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].text, "📋 1/3 first task");

        // A write for an unknown run is a no-op (FK guard), not an error.
        store
            .record_activity("no-such-run", "n", &harness_dag::Activity::text("x"))
            .await
            .unwrap();
        assert!(store
            .activity_since("no-such-run", 0, 100)
            .await
            .unwrap()
            .is_empty());

        // Deleting the run cascades its activity away.
        store.delete_run(&run_id).await.unwrap();
        assert!(store
            .activity_since(&run_id, 0, 100)
            .await
            .unwrap()
            .is_empty());
    }

    /// A failing result that printed nothing is reported by the command it
    /// answers, grouped by the kind of command (#543).
    #[tokio::test]
    #[serial_test::serial]
    async fn a_silent_failure_is_reported_by_the_command_it_answers() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let run_id = format!("test-silent-{stamp}");
        let project = format!("silent-{stamp}");
        let report = sample_report();
        store
            .start_run(
                &run_id,
                &report.workflow,
                None,
                None,
                Some(&project),
                2,
                &report.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        use harness_dag::Activity;
        let call =
            |input: &str, id: &str| Activity::tool("Bash", Some(input.into()), Some(id.into()));
        let acts = [
            call(r#"grep -q "cacheComponents" next.config.ts"#, "g1"),
            Activity::tool_result("(no output)", Some("g1".into()), true),
            call("grep -q useCache page.tsx", "g2"),
            Activity::tool_result("", Some("g2".into()), true),
            call("test -f apps/web/.env", "t1"),
            Activity::tool_result("(no output)", Some("t1".into()), true),
            // In another step: the same tool id there is another call.
            Activity::tool_result("(no output)", Some("g1".into()), true),
        ];
        for (i, a) in acts.iter().enumerate() {
            let node = if i == acts.len() - 1 {
                "other"
            } else {
                "review"
            };
            store.record_activity(&run_id, node, a).await.unwrap();
        }

        let groups = store
            .activity_error_groups(Some(&project), 1, 1000)
            .await
            .unwrap();
        let samples: Vec<&str> = groups.iter().map(|g| g.sample.as_str()).collect();
        assert_eq!(groups.len(), 3, "{samples:?}");
        let grep = groups
            .iter()
            .find(|g| g.sample.contains("grep -q"))
            .expect("grep group");
        assert_eq!(grep.count, 2, "both greps, whatever they looked for");
        assert!(grep.sample.ends_with("failed with no output"), "{grep:?}");
        assert!(
            samples.contains(&"Bash `test -f apps/web/.env` failed with no output"),
            "{samples:?}"
        );
        // No call in its own step: reported as it was, not matched to another step's.
        assert!(samples.contains(&"(no output)"), "{samples:?}");

        // Facts read the same lines, named, and still treat them as nothing to learn.
        let lines = store.project_error_lines(&project, 1, 1000).await.unwrap();
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines.iter().all(|l| !informative_failure(&l.message)));

        store.delete_run(&run_id).await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn activity_error_groups_read_the_message_a_failing_tool_actually_wrote() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let run_id = format!("test-errgroup-{stamp}");
        // A project of this run's own, so the window filter isolates it from
        // whatever else the suite left in the table.
        let project = format!("errgroup-{stamp}");
        let report = sample_report();
        store
            .start_run(
                &run_id,
                &report.workflow,
                None,
                None,
                Some(&project),
                2,
                &report.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // `Activity::tool_result` is the only producer of `is_error` rows and it
        // leaves `activity` empty, putting the message in `detail` — so a reader
        // that consults `activity` alone sees nothing but blanks.
        let acts = [
            harness_dag::Activity::tool_result(
                "module not found: @/i18n/stores",
                Some("t1".into()),
                true,
            ),
            harness_dag::Activity::tool_result(
                "module not found: @/i18n/stores",
                Some("t2".into()),
                true,
            ),
            harness_dag::Activity::tool_result("permission denied: .env", Some("t3".into()), true),
            // Not a failure: must not be counted.
            harness_dag::Activity::tool_result("tests: 930 passed", Some("t4".into()), false),
            // A failure with nothing to say: dropped, not grouped as blank.
            harness_dag::Activity::tool_result("   ", Some("t5".into()), true),
        ];
        for a in &acts {
            store.record_activity(&run_id, "build", a).await.unwrap();
        }

        // The loop guard's own lines, and only those, are what it reports on.
        store
            .record_activity(
                &run_id,
                "build",
                &harness_dag::Activity::text("Loop guard: redirected this step"),
            )
            .await
            .unwrap();
        store
            .record_activity(&run_id, "build", &harness_dag::Activity::text("thinking"))
            .await
            .unwrap();
        let guard = store.guard_lines(Some(&project), 1).await.unwrap();
        assert_eq!(guard.len(), 1, "{guard:?}");
        assert_eq!(guard[0].project.as_deref(), Some(project.as_str()));

        // Ungrouped, for learned facts: every failure line with its message,
        // newest first, the blank and the passing ones left out.
        let lines = store.project_error_lines(&project, 1, 1000).await.unwrap();
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].message.contains("permission denied"), "{lines:?}");
        assert!(lines
            .iter()
            .all(|l| l.run_id == run_id && l.node_id == "build"));
        assert!(lines[0].id > lines[2].id, "newest first");

        let groups = store
            .activity_error_groups(Some(&project), 1, 1000)
            .await
            .unwrap();

        assert_eq!(groups.len(), 2, "two distinct failures: {groups:?}");
        for g in &groups {
            assert!(
                !g.sample.trim().is_empty(),
                "a group with no sample tells nobody what to fix: {g:?}"
            );
            assert_eq!(g.runs, 1);
            assert_eq!(g.nodes, vec!["build".to_string()]);
            // A count nobody can trace back to a run is a dead end: the group
            // has to name the run it came from, once, not once per occurrence.
            assert_eq!(g.run_ids, vec![run_id.clone()], "{g:?}");
        }
        // Most-repeated first, and the repeat is collapsed rather than listed twice.
        assert_eq!(groups[0].count, 2);
        assert!(groups[0].sample.contains("@/i18n/stores"), "{groups:?}");
        assert_eq!(groups[1].count, 1);
        assert!(groups[1].sample.contains("permission denied"), "{groups:?}");

        // The same failures must also be visible on the run itself — the whole
        // point is that a node reporting `success` still declares what it fought.
        store
            .record_node(&run_id, 0, &report.nodes[0])
            .await
            .unwrap();
        let detail = store.get_run(&run_id).await.unwrap().expect("run");
        let build = detail
            .nodes
            .iter()
            .find(|n| n.node_id == "build")
            .expect("build node");
        assert_eq!(build.status, "success");
        // Four of the five activities failed. The blank one counts here even
        // though the grouping above drops it: there it would be a fingerprint
        // collapsing unrelated failures into one meaningless group, whereas a
        // count loses nothing to a failure that had nothing to say.
        assert_eq!(
            build.error_count, 4,
            "every failing tool result, and only those: {build:?}"
        );

        store.delete_run(&run_id).await.unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cancel_run_marks_running_run_and_node() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let run_id = format!(
            "test-cancel-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        let report = sample_report();
        store
            .start_run(
                &run_id,
                &report.workflow,
                None,
                None,
                None,
                2,
                &report.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        store
            .start_node(&run_id, 0, "build", Some("claude"), Some("sonnet"))
            .await
            .unwrap();

        assert!(store.cancel_run(&run_id).await.unwrap(), "first cancel");
        let detail = store.get_run(&run_id).await.unwrap().unwrap();
        assert_eq!(detail.run.status, "cancelled");
        assert_eq!(detail.nodes[0].status, "cancelled");

        // Cancelling an already-terminal run is a no-op.
        assert!(!store.cancel_run(&run_id).await.unwrap(), "second cancel");

        // finish_run must NOT resurrect a cancelled run.
        store
            .finish_run(&run_id, RunStatus::Completed)
            .await
            .unwrap();
        assert_eq!(
            store.run_status(&run_id).await.unwrap().as_deref(),
            Some("cancelled")
        );

        // A late final snapshot must not resurrect a run cancelled by the API
        // or stale-lease reaper.
        store
            .record_run(&run_id, None, None, None, &report)
            .await
            .unwrap();
        assert_eq!(
            store.run_status(&run_id).await.unwrap().as_deref(),
            Some("cancelled")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn delete_run_removes_run_and_nodes() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let run_id = format!(
            "test-delete-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        store
            .record_run(&run_id, None, None, None, &sample_report())
            .await
            .unwrap();
        assert!(store.delete_run(&run_id).await.unwrap(), "deleted");
        assert!(store.get_run(&run_id).await.unwrap().is_none());
        assert_eq!(store.node_count(&run_id).await.unwrap(), 0);
        // Deleting again is a no-op.
        assert!(!store.delete_run(&run_id).await.unwrap());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn reconcile_reaps_only_stale_leases() {
        // `db_url()` already refuses a non-test DB, so this destructive test
        // (`reconcile_orphaned_runs(ZERO)` cancels every running run) can only
        // ever run against an obvious test database.
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set to a test database");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let run_id = format!(
            "test-orphan-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        let report = sample_report();
        store
            .start_run(
                &run_id,
                &report.workflow,
                None,
                None,
                None,
                2,
                &report.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // A fresh lease survives reconcile with a generous staleness window —
        // this is what protects a live run from a stray reconcile call.
        let reaped = store
            .reconcile_orphaned_runs(std::time::Duration::from_secs(3600))
            .await
            .unwrap();
        assert!(
            !reaped.contains(&run_id),
            "fresh-heartbeat run must NOT be reaped"
        );
        assert_eq!(
            store.run_status(&run_id).await.unwrap().as_deref(),
            Some("running"),
        );

        // With a zero window every running run is stale → reaped.
        let reaped = store
            .reconcile_orphaned_runs(std::time::Duration::ZERO)
            .await
            .unwrap();
        assert!(reaped.contains(&run_id), "reaped our orphan, by id");
        assert_eq!(
            store.run_status(&run_id).await.unwrap().as_deref(),
            Some("cancelled")
        );
    }

    /// A queued run is visible, claimable exactly once, and counts against its
    /// own `(project, workflow)` only after it starts — which is what lets a
    /// binding's cap coexist with the queue instead of blocking it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_queued_run_is_claimable_once_and_counts_only_when_running() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set to a test database");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let project = format!("proj-{stamp}");
        let report = sample_report();
        let ids = [format!("q-{stamp}-a"), format!("q-{stamp}-b")];

        for id in &ids {
            store
                .enqueue_run(
                    id,
                    &report.workflow,
                    None,
                    None,
                    Some(&project),
                    0,
                    &[],
                    None,
                    None,
                    &serde_json::json!({ "workflow": report.workflow }),
                )
                .await
                .expect("enqueue");
        }

        // Queued, so nothing is running for the binding yet.
        assert_eq!(
            store
                .count_running_for(&project, &report.workflow)
                .await
                .unwrap(),
            0
        );

        let waiting: Vec<String> = store
            .list_queued(50)
            .await
            .unwrap()
            .into_iter()
            .filter(|q| q.project.as_deref() == Some(project.as_str()))
            .map(|q| q.run_id)
            .collect();
        assert_eq!(waiting, ids, "oldest first");

        // Claiming flips it to running, and a second claim of the same row
        // finds nothing — that is the race check the dispatcher relies on.
        let first = store.claim_queued(&ids[0], "owner-1").await.unwrap();
        assert!(first.is_some());
        assert!(store
            .claim_queued(&ids[0], "owner-2")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            store.run_status(&ids[0]).await.unwrap().as_deref(),
            Some("running")
        );
        assert_eq!(
            store
                .count_running_for(&project, &report.workflow)
                .await
                .unwrap(),
            1,
            "only the claimed one counts against the binding"
        );

        // A queued run can be cancelled; `cancel_run` used to accept `running` only.
        assert!(store.cancel_run(&ids[1]).await.unwrap());
        assert_eq!(
            store.run_status(&ids[1]).await.unwrap().as_deref(),
            Some("cancelled")
        );

        for id in &ids {
            let _ = store.delete_run(id).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn running_run_ids_tracks_running_runs() {
        let Some(url) = db_url() else {
            eprintln!("skipping: HARNESS_DATABASE_URL not set to a test database");
            return;
        };
        let store = RunStore::connect(&url).await.expect("connect");
        let run_id = format!(
            "test-running-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        );
        let report = sample_report();
        store
            .start_run(
                &run_id,
                &report.workflow,
                None,
                None,
                None,
                2,
                &report.graph,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // A freshly-started run is `running` → present (its worktree is protected).
        assert!(store.running_run_ids().await.unwrap().contains(&run_id));

        // Once cancelled it drops out → the sweeper may reclaim its worktree.
        store
            .reconcile_orphaned_runs(std::time::Duration::ZERO)
            .await
            .unwrap();
        assert!(!store.running_run_ids().await.unwrap().contains(&run_id));
    }
}
