//! Control-plane API for workflow **runs** (the `harness-dag` execution model),
//! distinct from the legacy `tasks` surface.
//!
//! - `POST /runs` — submit a workflow file; executes it in a background task and
//!   returns a `run_id`.
//! - `GET /runs` — list recent runs (from `harness-persist`).
//! - `GET /runs/{id}` — run detail + per-node rows.
//! - `GET /runs/{id}/stream` — SSE stream of live `RunEvent`s while it runs.
//!
//! State is attached as an axum `Extension` (a self-contained `RunsState`) so it
//! doesn't entangle the large shared `AppState`.

use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Extension, Path as AxumPath, Query};
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::StreamExt;
use harness_agents::registry::AgentRegistry;
use harness_dag::{parse_workflow, run_workflow_streaming, RunEvent, VarContext};
use harness_persist::{ProjectStore, RunStore};
use harness_runner::{
    sanitize_branch_component, CodeAgentRunner, CursorAgent, DispatchAgent, EchoAgent, LocalRunner,
    PiAgent, PromptAgent,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex, OnceCell};
use tokio_stream::wrappers::BroadcastStream;

/// How often a running executor renews its run lease (`heartbeat_at`).
const HEARTBEAT_SECS: u64 = 30;
/// A run whose lease is older than this — i.e. no executor is heartbeating it —
/// is treated as orphaned and reaped. Comfortably larger than `HEARTBEAT_SECS`
/// so a live, actively-heartbeating run is never mistaken for stale.
const RECONCILE_STALE_SECS: u64 = 180;
/// How often the server sweeps for stale-lease runs (the periodic reaper).
const RECONCILE_EVERY_SECS: u64 = 60;
const ARTIFACT_MAX_BYTES: usize = 65_536;

/// Read a node's declared artifact (relative to the run's artifacts dir),
/// rejecting traversal/absolute paths and truncating on a char boundary.
/// `None` when undeclared, escaping, or not produced (graceful).
/// Project env keys we never let a project override — they'd break the
/// toolchain (`PATH`/`HOME`) or the control plane (`HARNESS_*`).
fn is_reserved_env_key(k: &str) -> bool {
    k == "PATH" || k == "HOME" || k.to_ascii_uppercase().starts_with("HARNESS_")
}

fn read_declared_artifact(artifacts_dir: &Path, rel: &str) -> Option<String> {
    if rel.is_empty() {
        return None;
    }
    let p = Path::new(rel);
    if p.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None; // reject `..`, absolute, prefix
    }
    let path = artifacts_dir.join(p);
    let bytes = std::fs::metadata(&path).ok()?.len();
    if bytes <= ARTIFACT_MAX_BYTES as u64 {
        return std::fs::read_to_string(path).ok();
    }

    let mut file = File::open(path).ok()?;
    let mut buf = vec![0; ARTIFACT_MAX_BYTES];
    let mut read = 0;
    while read < buf.len() {
        let n = file.read(&mut buf[read..]).ok()?;
        if n == 0 {
            break;
        }
        read += n;
    }
    buf.truncate(read);

    match std::str::from_utf8(&buf) {
        Ok(content) => Some(format!("{content}\n[truncated: {bytes} bytes total]")),
        Err(e) if e.error_len().is_none() => {
            let b = e.valid_up_to();
            let content = std::str::from_utf8(&buf[..b]).ok()?;
            Some(format!("{content}\n[truncated: {bytes} bytes total]"))
        }
        Err(_) => None,
    }
}

/// Self-contained state for the runs API.
pub struct RunsState {
    db_url: Option<String>,
    store: OnceCell<RunStore>,
    agent_registry: Arc<AgentRegistry>,
    /// AES key for the credential store (from `HARNESS_SECRET_KEY`), if set.
    secret_key: Option<[u8; 32]>,
    cred_store: OnceCell<harness_persist::CredentialStore>,
    project_store: OnceCell<ProjectStore>,
    category_store: OnceCell<harness_persist::CategoryStore>,
    billing_store: OnceCell<harness_persist::BillingProfileStore>,
    linear_source_store: OnceCell<harness_persist::LinearSourceStore>,
    linear_claim_store: OnceCell<harness_persist::LinearClaimStore>,
    finding_store: OnceCell<harness_persist::FindingStateStore>,
    scorer_store: OnceCell<harness_persist::ScorerResultStore>,
    chat_store: OnceCell<harness_persist::ChatStore>,
    schedule_store: OnceCell<harness_persist::ScheduleStore>,
    trigger_store: OnceCell<harness_persist::TriggerStore>,
    notification_store: OnceCell<harness_persist::NotificationStore>,
    /// Runs the first store connection cancelled as orphans. That happens
    /// inside [`Self::store`], which has no `Arc` to start notifying with, so
    /// the reaper loop picks them up on its next tick.
    reaped_on_connect: std::sync::Mutex<Vec<String>>,
    pr_store: OnceCell<harness_persist::PrStore>,
    improvement_store: OnceCell<harness_persist::ImprovementStore>,
    fact_store: OnceCell<harness_persist::FactStore>,
    /// Running steps that keep hitting the same failure (see `loop_guard`).
    pub(crate) loop_guard: super::loop_guard::LoopGuard,
    saved_step_store: OnceCell<harness_persist::SavedStepStore>,
    mcp_server_store: OnceCell<harness_persist::McpServerStore>,
    workflow_author_store: OnceCell<harness_persist::WorkflowAuthorStore>,
    trash_store: OnceCell<harness_persist::TrashStore>,
    installed_workflow_store: OnceCell<harness_persist::InstalledWorkflowStore>,
    /// Where the workflow library lives; `None` when it is switched off.
    registry_url: Option<String>,
    user_store: OnceCell<harness_persist::UserStore>,
    settings_store: OnceCell<harness_persist::SettingsStore>,
    token_store: OnceCell<harness_persist::TokenStore>,
    invite_store: OnceCell<harness_persist::InviteStore>,
    /// Where project repos are cloned (one checkout dir per project).
    pub(crate) projects_dir: PathBuf,
    /// The server's global project root. Custom workflows are global (like
    /// bundled): the editor authors them here, and runs/MCP resolve them here so
    /// they apply to every project.
    pub(crate) project_root: PathBuf,
    /// External base URL of this instance, trailing slash trimmed. `None` =>
    /// run-link features no-op.
    ///
    /// Seeded from `HARNESS_PUBLIC_URL` / `server.public_url` and then
    /// overridden by the stored setting, so changing it is a form field rather
    /// than a redeploy. Behind a lock and read through [`Self::public_url`],
    /// which stays synchronous — the OAuth redirect builder is not async, and
    /// making it so would cascade through every caller for no benefit.
    public_url: std::sync::RwLock<Option<String>>,
    /// Resolved legacy shared token (`HARNESS_API_TOKEN` / `server.api_token`).
    /// Held here because several auth decisions happen outside the global
    /// middleware and still need it: `/mcp` authenticates itself and must accept
    /// it, the initial auth mode is derived from whether it is set, and claiming
    /// an install accepts it as a setup token.
    api_token: Option<String>,
    /// This server instance's identity, stamped as the `owner` of every run it
    /// starts (lease attribution). Unique per process so a restart/replica is
    /// distinguishable.
    instance_id: String,
    /// Live runs → their event broadcast + task abort handle (present only while
    /// executing). Used by `/stream` to subscribe and by `cancel` to stop the task.
    live: Mutex<HashMap<String, LiveRun>>,
}

/// A currently-executing run's handles.
struct LiveRun {
    tx: broadcast::Sender<RunEvent>,
    abort: tokio::task::AbortHandle,
    /// The project this run belongs to (for per-project idle guards).
    project: String,
}

impl RunsState {
    /// Attach the resolved legacy API token.
    ///
    /// `/mcp` does its own authentication (it is exempt from the global
    /// middleware, so that an MCP key alone is enough) and still has to accept
    /// the shared token, for editors configured before MCP keys existed.
    ///
    /// A builder rather than another constructor argument: only the router
    /// knows this, and the tests that build a bare state do not care.
    pub fn with_api_token(mut self, token: Option<String>) -> Self {
        self.api_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        self
    }

    /// The legacy shared token, if this deployment sets one.
    pub(crate) fn api_token(&self) -> Option<String> {
        self.api_token.clone()
    }

    pub fn new(
        db_url: Option<String>,
        agent_registry: Arc<AgentRegistry>,
        project_root: PathBuf,
        secret_key: Option<[u8; 32]>,
        public_url: Option<String>,
    ) -> Self {
        // Project checkouts live next to the default project root (sibling
        // `projects/` dir), overridable via HARNESS_PROJECTS_DIR.
        let projects_dir = std::env::var_os("HARNESS_PROJECTS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                project_root
                    .parent()
                    .map(|p| p.join("projects"))
                    .unwrap_or_else(|| project_root.join("projects"))
            });
        let project_root_global = project_root.clone();
        let public_url = public_url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        // Identity for run-lease attribution: the pod name (k8s sets HOSTNAME)
        // plus a start stamp, so two pods — and a restart of the same pod — get
        // distinct owners.
        let host =
            std::env::var("HOSTNAME").unwrap_or_else(|_| format!("pid{}", std::process::id()));
        let instance_id = format!("{host}-{}", now_millis());
        Self {
            db_url,
            store: OnceCell::new(),
            agent_registry,
            secret_key,
            cred_store: OnceCell::new(),
            project_store: OnceCell::new(),
            category_store: OnceCell::new(),
            billing_store: OnceCell::new(),
            linear_source_store: OnceCell::new(),
            linear_claim_store: OnceCell::new(),
            finding_store: OnceCell::new(),
            scorer_store: OnceCell::new(),
            chat_store: OnceCell::new(),
            schedule_store: OnceCell::new(),
            trigger_store: OnceCell::new(),
            notification_store: OnceCell::new(),
            reaped_on_connect: std::sync::Mutex::new(Vec::new()),
            pr_store: OnceCell::new(),
            improvement_store: OnceCell::new(),
            fact_store: OnceCell::new(),
            loop_guard: Default::default(),
            saved_step_store: OnceCell::new(),
            mcp_server_store: OnceCell::new(),
            workflow_author_store: OnceCell::new(),
            trash_store: OnceCell::new(),
            installed_workflow_store: OnceCell::new(),
            registry_url: None,
            user_store: OnceCell::new(),
            settings_store: OnceCell::new(),
            token_store: OnceCell::new(),
            invite_store: OnceCell::new(),
            projects_dir,
            project_root: project_root_global,
            public_url: std::sync::RwLock::new(public_url),
            api_token: None,
            instance_id,
            live: Mutex::new(HashMap::new()),
        }
    }

    /// Lazily connect the accounts + sessions store.
    pub(crate) async fn user_store(&self) -> Result<&harness_persist::UserStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.user_store
            .get_or_try_init(|| async {
                harness_persist::UserStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// The external base URL this instance advertises.
    pub(crate) fn public_url(&self) -> Option<String> {
        self.public_url.read().ok().and_then(|v| v.clone())
    }

    /// Replace it. Called once at startup with the stored value, and again
    /// whenever an administrator saves a new one.
    pub(crate) fn set_public_url(&self, url: Option<String>) {
        let normalized = url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        if let Ok(mut guard) = self.public_url.write() {
            *guard = normalized;
        }
    }

    /// Lazily connect the invitation store.
    pub(crate) async fn invite_store(&self) -> Result<&harness_persist::InviteStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.invite_store
            .get_or_try_init(|| async {
                harness_persist::InviteStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the personal-access-token store.
    pub(crate) async fn token_store(&self) -> Result<&harness_persist::TokenStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.token_store
            .get_or_try_init(|| async {
                harness_persist::TokenStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the instance-settings store.
    pub(crate) async fn settings_store(&self) -> Result<&harness_persist::SettingsStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.settings_store
            .get_or_try_init(|| async {
                harness_persist::SettingsStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the project registry store.
    pub(crate) async fn project_store(&self) -> Result<&ProjectStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.project_store
            .get_or_try_init(|| async {
                ProjectStore::connect(url).await.map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the category registry store (seeds defaults on first use).
    pub(crate) async fn category_store(&self) -> Result<&harness_persist::CategoryStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.category_store
            .get_or_try_init(|| async {
                harness_persist::CategoryStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the billing-profile store.
    pub(crate) async fn billing_store(
        &self,
    ) -> Result<&harness_persist::BillingProfileStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.billing_store
            .get_or_try_init(|| async {
                harness_persist::BillingProfileStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the Linear source binding store.
    pub(crate) async fn linear_source_store(
        &self,
    ) -> Result<&harness_persist::LinearSourceStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.linear_source_store
            .get_or_try_init(|| async {
                harness_persist::LinearSourceStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the Linear claim-linkage store (live poller).
    pub(crate) async fn linear_claim_store(
        &self,
    ) -> Result<&harness_persist::LinearClaimStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.linear_claim_store
            .get_or_try_init(|| async {
                harness_persist::LinearClaimStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the unified finding triage-state store (all reports).
    /// Point this harness at a workflow library.
    ///
    /// A builder method rather than a sixth argument to `new`, which already
    /// takes three `Option`s in a row — one more would be a swapped-argument
    /// bug waiting to happen, and would touch eight test call sites that do not
    /// care about the library.
    pub fn with_registry_url(mut self, url: Option<String>) -> Self {
        self.registry_url = url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());
        self
    }

    /// A client for the workflow library, or `None` when there is no library —
    /// an install that switched it off, which is a supported state and not an
    /// error.
    pub(crate) fn registry(&self) -> Option<crate::registry::RegistryClient> {
        crate::registry::RegistryClient::new(self.registry_url.as_deref())
    }

    /// This harness's opaque id at the registry, minted on first use.
    ///
    /// `set_if_absent` rather than read-then-write: two replicas starting
    /// together must not each mint one and each believe theirs is the id, or
    /// the same harness would be counted twice.
    pub(crate) async fn installation_id(&self) -> Result<String, String> {
        let settings = self.settings_store().await?;
        let key = crate::registry::INSTALLATION_ID_KEY;
        if let Ok(Some(existing)) = settings.get(key).await {
            if !existing.trim().is_empty() {
                return Ok(existing);
            }
        }
        let minted = uuid::Uuid::new_v4().to_string();
        settings
            .set_if_absent(key, &minted)
            .await
            .map_err(|e| e.to_string())?;
        // Whoever won the race owns the id, which may not be this process.
        settings
            .get(key)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "could not mint an installation id".to_string())
    }

    pub(crate) async fn installed_workflow_store(
        &self,
    ) -> Result<&harness_persist::InstalledWorkflowStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.installed_workflow_store
            .get_or_try_init(|| async {
                harness_persist::InstalledWorkflowStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// The bin for deleted projects and Linear bindings.
    pub(crate) async fn trash_store(&self) -> Result<&harness_persist::TrashStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.trash_store
            .get_or_try_init(|| async {
                harness_persist::TrashStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    pub(crate) async fn workflow_author_store(
        &self,
    ) -> Result<&harness_persist::WorkflowAuthorStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.workflow_author_store
            .get_or_try_init(|| async {
                harness_persist::WorkflowAuthorStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the scheduled-runs store.
    pub(crate) async fn schedule_store(&self) -> Result<&harness_persist::ScheduleStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.schedule_store
            .get_or_try_init(|| async {
                harness_persist::ScheduleStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the improvements store (reviews and their suggestions).
    pub(crate) async fn improvement_store(
        &self,
    ) -> Result<&harness_persist::ImprovementStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.improvement_store
            .get_or_try_init(|| async {
                harness_persist::ImprovementStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the store of learned project facts.
    pub(crate) async fn fact_store(&self) -> Result<&harness_persist::FactStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.fact_store
            .get_or_try_init(|| async {
                harness_persist::FactStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the store of pull requests the runs opened.
    pub(crate) async fn pr_store(&self) -> Result<&harness_persist::PrStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.pr_store
            .get_or_try_init(|| async {
                harness_persist::PrStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the triggers store (the Triggers page's own model).
    pub(crate) async fn trigger_store(&self) -> Result<&harness_persist::TriggerStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.trigger_store
            .get_or_try_init(|| async {
                harness_persist::TriggerStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the notification store: subscriptions and the inbox.
    pub(crate) async fn notification_store(
        &self,
    ) -> Result<&harness_persist::NotificationStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.notification_store
            .get_or_try_init(|| async {
                harness_persist::NotificationStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the store of steps saved from the workflow builder.
    pub(crate) async fn saved_step_store(
        &self,
    ) -> Result<&harness_persist::SavedStepStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.saved_step_store
            .get_or_try_init(|| async {
                harness_persist::SavedStepStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the MCP server registry (Settings → MCP servers).
    pub(crate) async fn mcp_server_store(
        &self,
    ) -> Result<&harness_persist::McpServerStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.mcp_server_store
            .get_or_try_init(|| async {
                harness_persist::McpServerStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Lazily connect the built-in chat store.
    pub(crate) async fn chat_store(&self) -> Result<&harness_persist::ChatStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.chat_store
            .get_or_try_init(|| async {
                harness_persist::ChatStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    pub(crate) async fn finding_store(
        &self,
    ) -> Result<&harness_persist::FindingStateStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.finding_store
            .get_or_try_init(|| async {
                harness_persist::FindingStateStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// Grades recorded by scorer nodes.
    pub(crate) async fn scorer_store(&self) -> Result<&harness_persist::ScorerResultStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.scorer_store
            .get_or_try_init(|| async {
                harness_persist::ScorerResultStore::connect(url)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// The global GitHub token from the credential store, if configured — used
    /// to clone/fetch private project repos. Best-effort: any error → `None`.
    pub(crate) async fn github_token(&self) -> Option<String> {
        let store = self.cred_store().await.ok()?;
        let fields = store.get("github").await.ok()??;
        fields.get("token").filter(|v| !v.is_empty()).cloned()
    }

    /// GitHub token for `project`: the project-scoped credential if set, else the
    /// global one. Lets a project that lives in a different GitHub account use
    /// its own token for clone/fetch.
    pub(crate) async fn github_token_for_project(&self, project: &str) -> Option<String> {
        let store = self.cred_store().await.ok()?;
        let fields = store.get_for_project(project, "github").await.ok()??;
        fields.get("token").filter(|v| !v.is_empty()).cloned()
    }

    /// The connected Grafana (Settings → Integrations), install-wide. `None`
    /// when it isn't connected.
    pub(crate) async fn grafana(&self) -> Option<crate::http::integrations::Grafana> {
        let store = self.cred_store().await.ok()?;
        let fields = store.get("grafana").await.ok().flatten()?;
        let field = |k: &str| {
            fields
                .get(k)
                .map(|v| v.trim().trim_end_matches('/').to_string())
                .filter(|v| !v.is_empty())
        };
        Some(crate::http::integrations::Grafana {
            url: field("url")?,
            token: field("token")?,
        })
    }

    /// The connected Sentry: the global token and organization, plus
    /// `project`'s own Sentry project when it names one. `None` when Sentry
    /// isn't connected.
    pub(crate) async fn sentry(
        &self,
        project: Option<&str>,
    ) -> Option<crate::http::integrations::Sentry> {
        let store = self.cred_store().await.ok()?;
        let global = store.get("sentry").await.ok().flatten()?;
        let field = |m: &std::collections::BTreeMap<String, String>, k: &str| {
            m.get(k)
                .map(|v| v.trim().trim_end_matches('/').to_string())
                .filter(|v| !v.is_empty())
        };
        let mut sentry = crate::http::integrations::Sentry {
            url: field(&global, "url").unwrap_or_else(|| "https://sentry.io".to_string()),
            token: field(&global, "token")?,
            org: field(&global, "org")?,
            project: None,
        };
        if let Some(project) = project {
            if let Ok(Some(own)) = store.get_project(project, "sentry").await {
                sentry.project = field(&own, "sentry_project");
            }
        }
        Some(sentry)
    }

    /// Where `project`'s uploads go: the global S3 connection, with the
    /// project's own bucket and folder when it sets them.
    ///
    /// The folder is the project's folder when it names one; otherwise the
    /// global folder with the project's name under it, so two projects sharing
    /// a bucket never write over each other's objects.
    pub(crate) async fn s3_target(&self, project: &str) -> Result<crate::s3::S3Target, String> {
        let store = self.cred_store().await?;
        let global = store
            .get("s3")
            .await
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let own = store
            .get_project(project, "s3")
            .await
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let field = |m: &std::collections::BTreeMap<String, String>, k: &str| {
            m.get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let (Some(access_key_id), Some(secret_access_key)) = (
            field(&global, "access_key_id"),
            field(&global, "secret_access_key"),
        ) else {
            return Err("S3 is not connected — add it under Settings → Integrations".to_string());
        };
        let bucket = field(&own, "s3_bucket")
            .or_else(|| field(&global, "bucket"))
            .ok_or(format!(
                "no S3 bucket for `{project}` — set one under Settings → Integrations, \
                 or for the project under Settings → Projects"
            ))?;
        let folder = match field(&own, "s3_folder") {
            Some(own) => crate::s3::normalize_folder(&own),
            None => crate::s3::normalize_folder(&format!(
                "{}/{project}",
                field(&global, "folder").unwrap_or_default()
            )),
        };
        Ok(crate::s3::S3Target {
            access_key_id,
            secret_access_key,
            region: field(&global, "region").unwrap_or_else(|| "us-east-1".to_string()),
            bucket,
            folder,
            endpoint: field(&global, "endpoint"),
        })
    }

    /// The configured commit-author email for `project` (project github
    /// credential overrides global). Authors PR commits with a
    /// GitHub-recognized address so platforms that validate the commit author
    /// against a GitHub account (e.g. Vercel) accept them.
    pub(crate) async fn github_author_email_for_project(&self, project: &str) -> Option<String> {
        let store = self.cred_store().await.ok()?;
        let fields = store.get_for_project(project, "github").await.ok()??;
        fields
            .get("git_author_email")
            .filter(|v| !v.is_empty())
            .cloned()
    }

    /// The agent registry, for a one-off agent call outside a workflow run (see
    /// [`super::linear_agent`], which uses it to answer a question in a session).
    pub(crate) fn agent_registry(&self) -> &Arc<AgentRegistry> {
        &self.agent_registry
    }

    /// Lazily connect (and migrate) the persistence store.
    pub(crate) async fn store(&self) -> Result<&RunStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        self.store
            .get_or_try_init(|| async {
                let store = RunStore::connect(url).await.map_err(|e| e.to_string())?;
                // First connect after (re)start: reap runs whose lease has gone
                // stale (no executor heartbeating them). Lease-scoped — never
                // touches a run another live instance is actively heartbeating.
                match store
                    .reconcile_orphaned_runs(std::time::Duration::from_secs(RECONCILE_STALE_SECS))
                    .await
                {
                    Ok(ids) if !ids.is_empty() => {
                        tracing::info!("reconciled {} orphaned run(s) → cancelled", ids.len());
                        if let Ok(mut pending) = self.reaped_on_connect.lock() {
                            pending.extend(ids);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("orphaned-run reconcile failed: {e}"),
                }
                Ok(store)
            })
            .await
    }

    /// Lazily connect the encrypted credential store. Requires both a database
    /// and `HARNESS_SECRET_KEY`.
    pub(crate) async fn cred_store(&self) -> Result<&harness_persist::CredentialStore, String> {
        let url = self
            .db_url
            .as_deref()
            .ok_or("no database configured (set server.database_url)")?;
        let key = self
            .secret_key
            .ok_or("credentials disabled (set HARNESS_SECRET_KEY)")?;
        self.cred_store
            .get_or_try_init(|| async {
                harness_persist::CredentialStore::connect(url, key)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await
    }

    /// True if this instance currently has an in-memory live run for `project`.
    pub(crate) async fn has_live_run_for_project(&self, project: &str) -> bool {
        self.live
            .lock()
            .await
            .values()
            .any(|r| r.project == project)
    }

    /// The runs this instance is executing right now.
    ///
    /// Registered synchronously by [`start_run`], so unlike the `running` rows
    /// in the database this sees a run that started a moment ago. The agent-CLI
    /// update interlock needs both views to be sure nothing is in flight.
    pub(crate) async fn live_run_ids(&self) -> Vec<String> {
        self.live.lock().await.keys().cloned().collect()
    }

    /// This process's identity, as stamped on run leases. Also identifies the
    /// replica holding a cluster-wide lease.
    pub(crate) fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// How many runs this instance will execute at once.
    ///
    /// `HARNESS_MAX_CONCURRENT_RUNS` wins when set: a deployment that cannot
    /// reach the UI — a docker-compose host, a restart in the middle of an
    /// incident — needs a lever that does not go through Postgres. Otherwise
    /// the stored setting, otherwise [`DEFAULT_MAX_CONCURRENT_RUNS`].
    pub(crate) async fn max_concurrent_runs(&self) -> usize {
        if let Ok(raw) = std::env::var(ENV_MAX_CONCURRENT_RUNS) {
            if let Some(n) = parse_run_limit(&raw) {
                return n;
            }
        }
        if let Ok(settings) = self.settings_store().await {
            if let Ok(Some(raw)) = settings.get(SETTING_MAX_CONCURRENT_RUNS).await {
                if let Some(n) = parse_run_limit(&raw) {
                    return n;
                }
            }
        }
        DEFAULT_MAX_CONCURRENT_RUNS
    }
}

/// Whether one more run of `workflow` in `project` may execute now, on top of
/// the instance-wide limit.
///
/// This is the **Max simultaneous tasks** of the Linear trigger (or, on the
/// classic system, the binding) that starts the workflow. It is checked where a
/// run starts *and* where the queue dispatches, and a run over it is parked as
/// queued rather than refused. Refusing at submission is what made issues
/// waiting for a slot look dropped: three issues delegated together produced
/// one run and nothing else, and an issue moved into a busy status never showed
/// up anywhere until the slot freed.
///
/// No trigger or binding — a UI or MCP run, or a workflow Linear does not
/// drive — means no per-workflow cap, and the global limit is the only gate.
pub(crate) async fn workflow_has_room(
    state: &Arc<RunsState>,
    project: Option<&str>,
    workflow: &str,
) -> bool {
    let Some(project) = project else {
        return true;
    };
    let Some(limit) = workflow_run_limit(state, project, workflow).await else {
        return true;
    };
    let Ok(store) = state.store().await else {
        return true;
    };
    match store.count_running_for(project, workflow).await {
        Ok(running) => !super::linear_agent::at_capacity(running, limit),
        Err(_) => true,
    }
}

/// The most runs of `workflow` in `project` its triggers allow at once, or
/// `None` when nothing limits it. Under the trigger system that is the largest
/// limit among the enabled Linear triggers that start it; on the classic
/// system, the binding's. An enabled webhook trigger with a limit of its own
/// counts too, under either system, and the largest limit wins: each trigger
/// allows that many.
///
/// A missing row or a database hiccup is `None`: work is not held back over
/// it, and the global limit still applies.
async fn workflow_run_limit(state: &Arc<RunsState>, project: &str, workflow: &str) -> Option<i32> {
    let linear = if super::triggers_routes::uses_triggers(state).await {
        let triggers: Vec<harness_persist::LinearSource> =
            super::triggers_routes::linear_bindings(state)
                .await
                .into_iter()
                .map(|(_, b)| b)
                .collect();
        trigger_limit(&triggers, project, workflow)
    } else {
        match state.linear_source_store().await {
            Ok(sources) => match sources.get(project, workflow).await {
                Ok(Some(binding)) => Some(binding.max_concurrent_runs),
                _ => None,
            },
            Err(_) => None,
        }
    };
    let webhook = match state.trigger_store().await {
        Ok(store) => super::triggers_routes::webhook_limit(
            &store.list().await.unwrap_or_default(),
            project,
            workflow,
        ),
        Err(_) => None,
    };
    linear.max(webhook)
}

/// The limit the enabled Linear triggers starting `workflow` in `project` put
/// on it: the largest, when several do, since each allows that many. `None`
/// when no enabled trigger starts it.
fn trigger_limit(
    triggers: &[harness_persist::LinearSource],
    project: &str,
    workflow: &str,
) -> Option<i32> {
    triggers
        .iter()
        .filter(|t| t.enabled && t.project == project && t.workflow == workflow)
        .map(|t| t.max_concurrent_runs)
        .max()
}

impl RunsState {
    /// Whether `wanted` more runs fit alongside what is executing right now.
    ///
    /// Approximate by construction: the count is read a moment before a caller
    /// registers its run, so two submissions in the same instant can both see
    /// room. That is fine here — over-admitting by one is a slower host, and
    /// the dispatcher's claim is atomic where it actually matters.
    pub(crate) async fn has_capacity_for(&self, wanted: usize) -> bool {
        let limit = self.max_concurrent_runs().await;
        let live = self.live.lock().await.len();
        fits_under_limit(live, wanted, limit)
    }
}

/// Runs executed at once when nothing says otherwise.
///
/// Two, because a run is near-idle while waiting on a model and then spikes
/// hard through dependency install, build, typecheck and tests. Three
/// concurrent multi-repo runs saturated a 12-core host and had to be CPU-capped
/// from outside; one would leave most of that host idle for most of a run.
///
/// Deliberately not derived from the core count: under a CPU *quota* — which is
/// how Docker's `--cpus` works — `nproc` still reports every core on the
/// machine, so auto-sizing would over-provision exactly where it matters.
const DEFAULT_MAX_CONCURRENT_RUNS: usize = 2;
const ENV_MAX_CONCURRENT_RUNS: &str = "HARNESS_MAX_CONCURRENT_RUNS";
pub(crate) const SETTING_MAX_CONCURRENT_RUNS: &str = "max_concurrent_runs";

/// A run limit from configuration. Zero and unparseable both mean "not
/// configured" and fall through to the next source: a limit of zero would stop
/// the harness doing anything at all, which nobody types on purpose.
fn parse_run_limit(raw: &str) -> Option<usize> {
    raw.trim().parse::<usize>().ok().filter(|n| *n > 0)
}

/// Whether `wanted` more runs fit alongside `live` already in flight.
fn fits_under_limit(live: usize, wanted: usize, limit: usize) -> bool {
    live + wanted <= limit
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ModelRef {
    /// Agent provider (e.g. `pi`, `claude`, `cursor`).
    pub provider: String,
    /// Model id, as written in the workflow (e.g. `kimi-code/kimi-for-coding`).
    pub model: String,
}

impl ModelRef {
    /// `"provider/model"` — the display label used for an A/B arm.
    fn label(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// The doors a run can arrive through.
///
/// Named rather than free text because these are compared, and a run recorded
/// as `linear_poller` in one place and `linear-poller` in another is a bug
/// nobody sees until a filter silently returns nothing.
pub(crate) const SOURCE_UI: &str = "ui";
pub(crate) const SOURCE_MCP: &str = "mcp";
pub(crate) const SOURCE_CHAT: &str = "chat";
pub(crate) const SOURCE_SCHEDULE: &str = "schedule";
pub(crate) const SOURCE_LINEAR_WEBHOOK: &str = "linear-webhook";
pub(crate) const SOURCE_LINEAR_POLLER: &str = "linear-poller";

/// Who set a run in motion, owned.
///
/// [`harness_persist::Trigger`] borrows, which suits a call that writes a row
/// and returns; this one is carried into a spawned task that outlives the
/// request, so it has to own its strings.
#[derive(Debug, Clone, Default)]
pub struct TriggerInfo {
    pub source: Option<String>,
    pub user_id: Option<String>,
    pub actor: Option<String>,
    /// The trigger or schedule that started the run, by id.
    pub trigger_id: Option<String>,
}

impl TriggerInfo {
    /// The signed-in caller of an HTTP request, arriving through `source`.
    pub(crate) async fn from_caller(
        state: &Arc<RunsState>,
        headers: &axum::http::HeaderMap,
        source: &str,
    ) -> Self {
        let (user_id, actor) = super::accounts::caller_trigger(state, headers).await;
        Self {
            source: Some(source.to_string()),
            user_id,
            actor,
            trigger_id: None,
        }
    }

    fn as_trigger(&self) -> harness_persist::Trigger<'_> {
        harness_persist::Trigger {
            source: self.source.as_deref(),
            user_id: self.user_id.as_deref(),
            actor: self.actor.as_deref(),
            trigger_id: self.trigger_id.as_deref(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct CreateRunRequest {
    /// Who asked for this run, stamped on the row so it can later be said.
    ///
    /// `skip_deserializing`, so it is **never** read from a request body: the
    /// entry point fills it from whoever authenticated, and a caller cannot
    /// attribute their run to somebody else.
    #[serde(skip_deserializing)]
    pub triggered_by: Option<String>,
    /// Which door the run came in through: `ui`, `mcp`, `linear-webhook`,
    /// `linear-poller`. Server-set for the same reason as `triggered_by`.
    #[serde(skip_deserializing)]
    pub trigger_source: Option<String>,
    /// The initiator as a human reads them. Server-set; may be present when
    /// `triggered_by` is not, for a person with no account here.
    #[serde(skip_deserializing)]
    pub trigger_actor: Option<String>,
    /// The trigger or schedule that started the run, by id. Server-set like
    /// the rest of the trigger fields.
    #[serde(default, skip_deserializing)]
    pub trigger_id: Option<String>,
    /// Workflow path or bundled/project name.
    pub workflow: String,
    /// Human task title — names the run; exposed to nodes as `$TASK_TITLE`.
    #[serde(default)]
    pub title: Option<String>,
    /// The task spec — the substantive input. Fed to nodes as `$ARGUMENTS` /
    /// `$USER_MESSAGE` / `$TASK_DESCRIPTION`. May be long.
    #[serde(default)]
    pub description: String,
    /// Deprecated alias for `description` (back-compat).
    #[serde(default)]
    pub args: String,
    /// The Linear issue this run was triggered by, exposed as `$ISSUE_ID`.
    ///
    /// Set by the poller and the agent-session path; absent for a run started
    /// from the UI or MCP. The epic orchestrator needs it because filing a
    /// sub-issue means naming a parent, and the issue is otherwise only present
    /// as prose inside `$ARGUMENTS`.
    #[serde(default)]
    pub issue_id: Option<String>,
    #[serde(default)]
    pub real: bool,
    #[serde(default)]
    pub base_branch: Option<String>,
    /// Project to run within (**required**). Its repo checkout is the workspace;
    /// a per-run worktree is cut off its `base_branch`. Missing → 400.
    #[serde(default)]
    pub project: Option<String>,
    /// A/B model substitution: replace every node — plus the workflow default and
    /// loop bodies — whose `(provider, model)` equals `swap_from` with `swap_to`,
    /// leaving every other step untouched. Both must be set to take effect.
    #[serde(default)]
    pub swap_from: Option<ModelRef>,
    #[serde(default)]
    pub swap_to: Option<ModelRef>,
    /// A/B pairing stamp, set by the paired-trigger endpoint; absent for a normal
    /// run. `ab_arm` is `"a"`/`"b"`, `ab_label` names the arm's substituted model.
    #[serde(default)]
    pub ab_pair_id: Option<String>,
    #[serde(default)]
    pub ab_arm: Option<String>,
    #[serde(default)]
    pub ab_label: Option<String>,
    /// Values for the workflow's declared inputs, by name. Checked against
    /// the declaration before the run starts; unset ones take their default.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub inputs: serde_json::Map<String, serde_json::Value>,
}

/// Owned A/B pairing info carried from trigger → `execute_run_task` → persistence.
#[derive(Debug, Clone)]
struct AbInfo {
    pair_id: String,
    arm: String,
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListRunsQuery {
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub unassigned: bool,
    /// Include the harness's own runs (improvements reviews), which the
    /// Runs list otherwise leaves to the Improvements page.
    #[serde(default)]
    pub internal: bool,
}

#[derive(Debug, Deserialize)]
pub struct SummaryQuery {
    /// Trailing window in days (default 14, clamped 1..=90).
    #[serde(default)]
    pub days: Option<i64>,
}

fn summary_window_start(now: DateTime<Utc>, days: i64) -> DateTime<Utc> {
    let days = days.clamp(1, 90);
    let today_start = now.date_naive().and_time(chrono::NaiveTime::MIN).and_utc();
    today_start - Duration::days(days - 1)
}

/// Replace every place a workflow pins `from`'s `(provider, model)` with `to`:
/// the workflow-level default, each node's pin, and each loop body's pin. This is
/// the A/B substitution primitive — it swaps one integration model for another
/// wherever it appears while leaving every other step (e.g. specialist review
/// nodes pinned to a different model) untouched.
fn apply_model_swap(workflow: &mut harness_dag::Workflow, from: &ModelRef, to: &ModelRef) {
    let hits = |provider: &Option<String>, model: &Option<String>| {
        provider.as_deref() == Some(from.provider.as_str())
            && model.as_deref() == Some(from.model.as_str())
    };
    if hits(&workflow.provider, &workflow.model) {
        workflow.provider = Some(to.provider.clone());
        workflow.model = Some(to.model.clone());
    }
    for node in &mut workflow.nodes {
        if hits(&node.provider, &node.model) {
            node.provider = Some(to.provider.clone());
            node.model = Some(to.model.clone());
        }
        if let harness_dag::NodeKind::Loop(cfg) = &mut node.kind {
            if hits(&cfg.provider, &cfg.model) {
                cfg.provider = Some(to.provider.clone());
                cfg.model = Some(to.model.clone());
            }
        }
    }
}

/// The distinct `(provider, model)` pairs a workflow uses — across the
/// workflow-level default, node pins, and loop-body pins. Drives the A/B UI:
/// "which step do you want to swap out?" A pair is only included when both
/// provider and model are concretely set (an unresolved half can't be swapped).
fn workflow_model_pairs(workflow: &harness_dag::Workflow) -> Vec<ModelRef> {
    let mut pairs: Vec<ModelRef> = Vec::new();
    let mut push = |provider: &Option<String>, model: &Option<String>| {
        if let (Some(p), Some(m)) = (provider.as_deref(), model.as_deref()) {
            let r = ModelRef {
                provider: p.to_string(),
                model: m.to_string(),
            };
            if !pairs.contains(&r) {
                pairs.push(r);
            }
        }
    };
    push(&workflow.provider, &workflow.model);
    for node in &workflow.nodes {
        push(&node.provider, &node.model);
        if let harness_dag::NodeKind::Loop(cfg) = &node.kind {
            push(&cfg.provider, &cfg.model);
        }
    }
    pairs
}

#[derive(Debug, Serialize)]
pub struct CreateRunResponse {
    pub run_id: String,
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Spawn the periodic stale-lease reaper: every `RECONCILE_EVERY_SECS` it cancels
/// runs whose lease is older than `RECONCILE_STALE_SECS` (no executor renewing
/// them) — so a run orphaned by a task panic or a lost pod doesn't linger as
/// `running` forever. Best-effort; a no-op when called outside a Tokio runtime
/// (e.g. a synchronous router-build test).
pub(crate) fn spawn_reaper(state: Arc<RunsState>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(RECONCILE_EVERY_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if let Ok(store) = state.store().await {
                let mut reaped = state
                    .reaped_on_connect
                    .lock()
                    .map(|mut pending| std::mem::take(&mut *pending))
                    .unwrap_or_default();
                match store
                    .reconcile_orphaned_runs(std::time::Duration::from_secs(RECONCILE_STALE_SECS))
                    .await
                {
                    Ok(ids) => {
                        if !ids.is_empty() {
                            tracing::info!("reaper: cancelled {} stale-lease run(s)", ids.len());
                        }
                        reaped.extend(ids);
                    }
                    Err(e) => tracing::warn!("reaper: reconcile failed: {e}"),
                }
                for run_id in &reaped {
                    super::notifications::run_ended(&state, run_id, None);
                }
            }
        }
    });
}

/// How often the orphan-worktree sweeper reclaims abandoned run worktrees.
pub(crate) const WORKTREE_SWEEP_EVERY_SECS: u64 = 6 * 60 * 60;

/// Reclaim run-worktree directories under `.worktrees/` whose run is no longer
/// `running` in the DB. Normal completion (success/failure/cancel) removes a
/// worktree via RAII ([`harness_runner::Worktree`]'s `Drop`); this is the
/// backstop for hard process/pod kills that skip `Drop` and would otherwise
/// leave checkouts on disk forever. Best-effort, and it never touches a dir
/// whose run is still `running`, so a live run is safe even mid-sweep.
pub(crate) async fn sweep_orphan_worktrees(state: &Arc<RunsState>) {
    let worktrees_dir = state.projects_dir.join(".worktrees");
    let Ok(entries) = std::fs::read_dir(&worktrees_dir) else {
        return; // no worktrees dir yet — nothing to sweep
    };
    let live = match state.store().await {
        Ok(store) => match store.running_run_ids().await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!("worktree sweeper: running_run_ids failed: {e}");
                return;
            }
        },
        Err(_) => return,
    };
    let mut removed = 0u32;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if live.contains(name) {
            continue; // a running run owns this worktree — leave it
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => {
                removed += 1;
                tracing::info!("worktree sweeper: reclaimed orphan worktree {name}");
            }
            Err(e) => {
                tracing::warn!("worktree sweeper: failed to remove {}: {e}", path.display())
            }
        }
    }
    if removed == 0 {
        return;
    }
    // Drop the now-dangling `.git/worktrees/<id>` admin entries from each project
    // checkout (immediate non-dot subdirs of projects_dir that are git repos).
    let projects_dir = state.projects_dir.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let Ok(entries) = std::fs::read_dir(&projects_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let is_dot = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'));
            if is_dot || !p.join(".git").exists() {
                continue;
            }
            let _ = harness_runner::prune_worktrees(&p);
        }
    })
    .await;
    tracing::info!("worktree sweeper: reclaimed {removed} orphan worktree(s)");
}

/// Spawn the periodic orphan-worktree sweeper (also runs one sweep at startup).
/// No-op outside a Tokio runtime (e.g. a synchronous router-build test).
pub(crate) fn spawn_worktree_sweeper(state: Arc<RunsState>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut tick =
            tokio::time::interval(std::time::Duration::from_secs(WORKTREE_SWEEP_EVERY_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            sweep_orphan_worktrees(&state).await;
        }
    });
}

/// How often the dispatcher looks for queued work on its own.
///
/// The primary trigger is a run finishing, which is immediate. This is the
/// backstop: it catches a queue left behind by a restart, and anything queued
/// while the instance happened to be idle — so a run waits at worst this long
/// past its slot becoming free, rather than forever.
pub(crate) const QUEUE_SWEEP_EVERY_SECS: u64 = 30;

/// How far down the queue the dispatcher looks for something it may start.
///
/// Not the whole queue: one run is started per dispatch, and a deep scan costs
/// a binding lookup per candidate. Far enough that a handful of runs blocked on
/// one busy binding cannot hide the rest.
const QUEUE_SCAN_DEPTH: i64 = 25;

/// Spawn the periodic queue dispatcher (also dispatches once at startup, which
/// is what picks up runs left queued by a restart).
/// No-op outside a Tokio runtime (e.g. a synchronous router-build test).
pub(crate) fn spawn_queue_dispatcher(state: Arc<RunsState>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut tick =
            tokio::time::interval(std::time::Duration::from_secs(QUEUE_SWEEP_EVERY_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            // One per tick, not a drain: each dispatch re-checks capacity, and
            // a finishing run dispatches its own successor anyway.
            dispatch_next_queued(state.clone()).await;
        }
    });
}

/// How often the cargo-cache sweeper checks the shared build cache.
pub(crate) const CACHE_SWEEP_EVERY_SECS: u64 = 6 * 60 * 60;
/// Don't evict artifacts modified within this window — protects an in-progress
/// build's fresh outputs (even one driven by another replica) from deletion.
pub(crate) const CACHE_SWEEP_SAFETY_FLOOR_SECS: u64 = 2 * 60 * 60;
/// Default size cap **per project** cache dir (each immediate subdirectory of
/// `.cargo-target/`), in GiB. Override with `HARNESS_CARGO_TARGET_CAP_GB`; `0`
/// disables the sweeper. Per-project, so total disk scales with the number of
/// projects but no single project's cache can balloon.
pub(crate) const CACHE_CAP_GB_DEFAULT: u64 = 50;
/// Total size in bytes of all regular files under `root` (recursive, skipping
/// symlinks). Returns 0 if `root` is absent/unreadable. Best-effort.
pub(crate) fn dir_size(root: &std::path::Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

/// Resolve a project's effective cache cap (GiB): per-project setting (when
/// > 0) → `HARNESS_CARGO_TARGET_CAP_GB` env → [`CACHE_CAP_GB_DEFAULT`].
pub(crate) fn resolve_cap_gb(project_cap: Option<i32>) -> u64 {
    resolve_cap_gb_with_env(
        project_cap,
        std::env::var("HARNESS_CARGO_TARGET_CAP_GB").ok().as_deref(),
    )
}

fn resolve_cap_gb_with_env(project_cap: Option<i32>, env_cap: Option<&str>) -> u64 {
    if let Some(v) = project_cap.filter(|&v| v > 0) {
        return v as u64;
    }
    match env_cap.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(v) => v,
        None => CACHE_CAP_GB_DEFAULT,
    }
}

/// Periodically bound each project's cargo build cache so none can fill the disk.
///
/// **Per-project + size-gated**: every immediate subdirectory of `.cargo-target/`
/// (one per project) is capped independently. A project's cache under its cap is
/// never touched, so an idle project stays fully warm; pruning only kicks in for
/// a project that grows past the cap, evicting *that project's* oldest artifacts
/// first down to 80% of the cap. Projects never evict each other. Skips files
/// modified within [`CACHE_SWEEP_SAFETY_FLOOR_SECS`] and skips entirely while a
/// run is live on this instance — so it never deletes a build's in-flight
/// outputs. Deleting a stale artifact only forces a rebuild; it can't corrupt
/// the cache. Best-effort; a no-op outside a Tokio runtime.
pub(crate) fn spawn_cache_sweeper(state: Arc<RunsState>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let env_cap_gb = std::env::var("HARNESS_CARGO_TARGET_CAP_GB")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(CACHE_CAP_GB_DEFAULT);
    // Each cache has its own switch; only all of them off means nothing to do.
    // A project with an explicit cap is still swept when the env default is 0.
    if env_cap_gb == 0
        && super::caches::deps_cap_gb() == 0
        && super::caches::git_mirror_ttl_days() == 0
        && super::caches::project_cap_gb() == 0
    {
        tracing::info!("cache sweeper: disabled (all caps 0)");
        return;
    }
    let root = state.projects_dir.join(".cargo-target");
    let projects_dir = state.projects_dir.clone();
    tokio::spawn(async move {
        let mut tick =
            tokio::time::interval(std::time::Duration::from_secs(CACHE_SWEEP_EVERY_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            // Cheap early-out: never sweep while this instance has a live run.
            if !state.live.lock().await.is_empty() {
                continue;
            }
            let caps: std::collections::HashMap<String, i32> = match state.project_store().await {
                Ok(store) => match store.list().await {
                    Ok(ps) => ps
                        .into_iter()
                        .filter_map(|p| p.cargo_target_cap_gb.map(|c| (p.name, c)))
                        .collect(),
                    Err(e) => {
                        tracing::warn!("cache sweeper: list projects: {e}");
                        Default::default()
                    }
                },
                Err(_) => Default::default(),
            };
            let root = root.clone();
            let caps = caps.clone();
            let deps = super::caches::deps_root(&projects_dir);
            let mirrors = super::caches::git_mirror_root(&projects_dir);
            let project_caches = super::caches::project_cache_all(&projects_dir);
            if let Err(e) = tokio::task::spawn_blocking(move || {
                sweep_project_caches(&root, CACHE_SWEEP_SAFETY_FLOOR_SECS, &caps);
                // The shared caches are bounded as a whole, not per project:
                // pnpm's store and NuGet's packages folder are content-addressed,
                // so no project owns an entry in them.
                let cap_gb = super::caches::deps_cap_gb();
                let cap = cap_gb.saturating_mul(1024 * 1024 * 1024);
                if let Some((before, after)) = super::caches::sweep_whole_subdirs(
                    &deps,
                    cap,
                    cap / 5 * 4,
                    CACHE_SWEEP_SAFETY_FLOOR_SECS,
                ) {
                    tracing::info!(
                        "cache sweeper: deps {:.1} GB -> {:.1} GB (cap {cap_gb} GB)",
                        before as f64 / 1.073_741_824e9,
                        after as f64 / 1.073_741_824e9,
                    );
                }
                // Each project's workflow cache is capped on its own, by cache
                // key (a workflow names its keys at the top level for exactly
                // this reason).
                let proj_cap_gb = super::caches::project_cap_gb();
                let proj_cap = proj_cap_gb.saturating_mul(1024 * 1024 * 1024);
                if let Ok(rd) = std::fs::read_dir(&project_caches) {
                    for entry in rd.flatten() {
                        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                            continue;
                        }
                        if let Some((before, after)) = super::caches::sweep_whole_subdirs(
                            &entry.path(),
                            proj_cap,
                            proj_cap / 5 * 4,
                            CACHE_SWEEP_SAFETY_FLOOR_SECS,
                        ) {
                            tracing::info!(
                                "cache sweeper: {} workflow cache {:.1} GB -> {:.1} GB (cap {proj_cap_gb} GB)",
                                entry.file_name().to_string_lossy(),
                                before as f64 / 1.073_741_824e9,
                                after as f64 / 1.073_741_824e9,
                            );
                        }
                    }
                }
                let ttl = super::caches::git_mirror_ttl_days();
                let dropped = super::caches::sweep_git_mirrors(&mirrors, ttl);
                if dropped > 0 {
                    tracing::info!("cache sweeper: dropped {dropped} git mirror(s) idle >{ttl}d");
                }
            })
            .await
            {
                tracing::warn!("cache sweeper: join error: {e}");
            }
        }
    });
}

/// Sweep each project cache dir (an immediate subdirectory of `root`)
fn sweep_project_caches(
    root: &std::path::Path,
    floor_secs: u64,
    caps: &std::collections::HashMap<String, i32>,
) {
    let rd = match std::fs::read_dir(root) {
        Ok(r) => r,
        Err(_) => return, // no cache root yet
    };
    for entry in rd.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let cap_gb = resolve_cap_gb(caps.get(&name).copied());
        if cap_gb == 0 {
            continue;
        }
        let cap = cap_gb.saturating_mul(1024 * 1024 * 1024);
        let target = cap / 5 * 4; // 80% — hysteresis so we don't churn at the edge
        match sweep_cargo_cache(&entry.path(), cap, target, floor_secs) {
            Ok(Some((before, after))) => tracing::info!(
                "cache sweeper: {name} {:.1} GB -> {:.1} GB (cap {cap_gb} GB/project)",
                before as f64 / 1.073_741_824e9,
                after as f64 / 1.073_741_824e9,
            ),
            Ok(None) => {}
            Err(e) => tracing::warn!("cache sweeper: {name}: {e}"),
        }
    }
}

/// Evict oldest files under `root` until total size ≤ `target`, but only when it
/// currently exceeds `cap`, and never touching files modified within
/// `floor_secs`. Returns `(before, after)` bytes when it acted, else `None`.
pub(crate) fn sweep_cargo_cache(
    root: &std::path::Path,
    cap: u64,
    target: u64,
    floor_secs: u64,
) -> std::io::Result<Option<(u64, u64)>> {
    if !root.exists() {
        return Ok(None);
    }
    let now = std::time::SystemTime::now();
    let floor = std::time::Duration::from_secs(floor_secs);
    let mut files: Vec<(std::path::PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let ft = match entry.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    files.push((entry.path(), meta.len(), mtime));
                }
            }
        }
    }
    if total <= cap {
        return Ok(None);
    }
    files.sort_by_key(|(_, _, mtime)| *mtime); // oldest first
    let mut remaining = total;
    for (path, size, mtime) in files {
        if remaining <= target {
            break;
        }
        // Protect fresh artifacts — a (possibly cross-replica) active build.
        if now
            .duration_since(mtime)
            .map(|age| age < floor)
            .unwrap_or(false)
        {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining = remaining.saturating_sub(size);
        }
    }
    Ok(Some((total, remaining)))
}

/// `GET /runs` — list recent runs, optionally filtered by project.
pub async fn list_runs(
    Extension(state): Extension<Arc<RunsState>>,
    Query(q): Query<ListRunsQuery>,
) -> Response {
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let project = q
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let result = if q.unassigned {
        store.list_unassigned_runs(100).await
    } else if let Some(project) = project {
        store.list_runs_for_project(project, 100).await
    } else {
        store.list_runs(100).await
    };
    match result {
        Ok(mut runs) => {
            if !q.internal {
                runs.retain(|r| {
                    !harness_runner::INTERNAL_WORKFLOWS.contains(&r.workflow_name.as_str())
                });
            }
            Json(runs).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `GET /runs/summary?days=N` — per-project, per-day finished-run counts.
pub async fn runs_daily_summary(
    Extension(state): Extension<Arc<RunsState>>,
    Query(q): Query<SummaryQuery>,
) -> Response {
    let days = q.days.unwrap_or(14).clamp(1, 90);
    let since = summary_window_start(Utc::now(), days);
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    match store.runs_daily_summary(since).await {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `GET /runs/{id}` — run detail + node rows.
pub async fn get_run(
    Extension(state): Extension<Arc<RunsState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    match store.get_run(&id).await {
        Ok(Some(detail)) => Json(detail).into_response(),
        Ok(None) => err(StatusCode::NOT_FOUND, format!("run `{id}` not found")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub struct ActivityQuery {
    /// Highest activity `id` the caller already has; only newer lines are
    /// returned. Defaults to 0 (the first poll fetches everything).
    #[serde(default)]
    pub after: i64,
}

/// `GET /runs/{id}/activity?after=<cursor>` — durable replay of a run's live
/// activity log (the per-node progress overlay), oldest first, ids ascending.
/// The frontend polls this while the run is `running`, passing the highest `id`
/// it has seen as `after`, so each poll returns only what's new. Unlike the SSE
/// stream this works regardless of *when* the page connects or which process
/// owns the run — it reads from Postgres, not an in-memory broadcast.
pub async fn get_run_activity(
    Extension(state): Extension<Arc<RunsState>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ActivityQuery>,
) -> Response {
    // Bound the page so a long-running step's backlog can't return unbounded
    // rows in a single poll; the cursor lets the client page through the rest.
    const ACTIVITY_PAGE: i64 = 1000;
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    match store.activity_since(&id, q.after, ACTIVITY_PAGE).await {
        Ok(events) => {
            // `last` is the new cursor: the max id returned, or echo `after`
            // when nothing is new so the client's cursor never goes backwards.
            let last = events.last().map(|e| e.id).unwrap_or(q.after);
            Json(serde_json::json!({ "events": events, "last": last })).into_response()
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `GET /runs/pair/{pair_id}` — both arms of an A/B pair, with full per-node
/// detail, for the side-by-side comparison view. Arms come back ordered a → b.
pub async fn get_run_pair(
    Extension(state): Extension<Arc<RunsState>>,
    AxumPath(pair_id): AxumPath<String>,
) -> Response {
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let summaries = match store.list_runs_for_pair(&pair_id).await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if summaries.is_empty() {
        return err(
            StatusCode::NOT_FOUND,
            format!("no runs for pair `{pair_id}`"),
        );
    }
    // Hydrate each arm with its node rows + graph (the comparison needs per-node
    // tokens/time/cost). Two short reads — a pair is two runs.
    let mut runs = Vec::with_capacity(summaries.len());
    for s in &summaries {
        match store.get_run(&s.id).await {
            Ok(Some(detail)) => runs.push(detail),
            Ok(None) => {}
            Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    }
    // If this pair has been judged, surface the judge run's status + parsed
    // verdict so the comparison can show it inline (null verdict while running).
    let judge = match store.get_pair_judge(&pair_id).await {
        Ok(Some(judge_run_id)) => {
            let (status, verdict) = match store.get_run(&judge_run_id).await {
                Ok(Some(jd)) => (
                    jd.run.status.clone(),
                    jd.nodes
                        .iter()
                        .find(|n| n.node_id == "judge")
                        .and_then(|n| serde_json::from_str::<serde_json::Value>(&n.output).ok()),
                ),
                _ => ("unknown".to_string(), None),
            };
            Some(serde_json::json!({
                "run_id": judge_run_id,
                "status": status,
                "verdict": verdict,
            }))
        }
        _ => None,
    };
    Json(serde_json::json!({ "pair_id": pair_id, "runs": runs, "judge": judge })).into_response()
}

/// Find a GitHub pull-request URL in a run's node outputs, preferring later
/// nodes (the finalize/summary step that opens the PR). Pure text scan — the
/// harness never shells out to `gh`/`git` itself (that lives in agent prompts);
/// the judge agent fetches the diff from this URL.
pub(crate) fn extract_pr_url(detail: &harness_persist::RunDetail) -> Option<String> {
    detail
        .nodes
        .iter()
        .rev()
        .find_map(|n| find_pr_url_in(&n.output))
}

/// First GitHub PR URL in a blob of text, with surrounding punctuation trimmed.
fn find_pr_url_in(text: &str) -> Option<String> {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '"' | '\'' | '<' | '>' | ',' | '`')
    })
    .find(|raw| raw.contains("github.com") && raw.contains("/pull/"))
    .map(|raw| {
        raw.trim_end_matches(|c: char| matches!(c, '.' | ';' | ':' | ']'))
            .to_string()
    })
}

/// Build the evidence packet a judge run reasons over: the shared task, then for
/// each arm its model, final status, per-step outcomes, PR link, and final
/// output. The judge uses the PR link to read the actual diff.
fn assemble_ab_evidence(runs: &[harness_persist::RunDetail]) -> String {
    let mut s = String::new();
    if let Some(desc) = runs.first().and_then(|r| r.run.description.as_deref()) {
        s.push_str("# Task (identical for both arms)\n");
        s.push_str(desc.trim());
        s.push_str("\n\n");
    }
    for r in runs {
        let arm = r.run.ab_arm.as_deref().unwrap_or("?").to_uppercase();
        let label = r.run.ab_label.as_deref().unwrap_or("(unknown model)");
        s.push_str(&format!("# Arm {arm} — model: {label}\n"));
        s.push_str(&format!("Final status: {}\n", r.run.status));
        match extract_pr_url(r) {
            Some(pr) => s.push_str(&format!("PR: {pr}\n")),
            None => s.push_str("PR: (none — arm produced no pull request)\n"),
        }
        // Include the plan the arm was built against (the `create-plan`
        // artifact) so the judge can score how completely/correctly the
        // implementer fulfilled it — the fair test of the swapped step,
        // separate from absolute quality. Truncated to bound context.
        if let Some(plan) = r
            .nodes
            .iter()
            .find(|n| n.node_id == "create-plan")
            .and_then(|n| n.artifact_content.as_deref())
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let truncated: String = plan.chars().take(4000).collect();
            s.push_str(&format!("\nPlan it was built against:\n{truncated}\n"));
        }
        // Include each step's provider/model so the judge can see which steps
        // (e.g. the late `gpt-review-fix` / `anthropic-review-fix` reviewers) ran
        // on which model — needed to weigh how much the shared reviewers shaped
        // each arm versus the swapped implementer.
        s.push_str("\nSteps (id [status] — provider/model):\n");
        for n in &r.nodes {
            let model = match (n.provider.as_deref(), n.model.as_deref()) {
                (Some(p), Some(m)) => format!(" — {p}/{m}"),
                (Some(p), None) => format!(" — {p}"),
                (None, Some(m)) => format!(" — {m}"),
                (None, None) => String::new(),
            };
            s.push_str(&format!("- {} [{}]{}\n", n.node_id, n.status, model));
        }
        // The final node is usually the summary describing the result. Truncate
        // so a long output can't blow the judge's context.
        if let Some(last) = r.nodes.last() {
            let out = last.output.trim();
            if !out.is_empty() {
                let truncated: String = out.chars().take(4000).collect();
                s.push_str(&format!(
                    "\nFinal output ({}):\n{}\n",
                    last.node_id, truncated
                ));
            }
        }
        s.push('\n');
    }
    s
}

/// `POST /runs/pair/{pair_id}/judge` — score both arms with the `judge-ab`
/// workflow. Optional `judge_model` overrides the workflow's default judge.
#[derive(Debug, Deserialize)]
pub struct JudgePairRequest {
    #[serde(default)]
    pub judge_model: Option<ModelRef>,
}

#[derive(Debug, Serialize)]
pub struct JudgePairResponse {
    pub judge_run_id: String,
}

pub async fn judge_run_pair(
    Extension(state): Extension<Arc<RunsState>>,
    headers: axum::http::HeaderMap,
    AxumPath(pair_id): AxumPath<String>,
    Json(req): Json<JudgePairRequest>,
) -> Response {
    let trigger = TriggerInfo::from_caller(&state, &headers, SOURCE_UI).await;
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let summaries = match store.list_runs_for_pair(&pair_id).await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if summaries.len() < 2 {
        return err(
            StatusCode::BAD_REQUEST,
            format!("pair `{pair_id}` needs two arms to judge"),
        );
    }
    let mut runs = Vec::with_capacity(summaries.len());
    for s in &summaries {
        if let Ok(Some(detail)) = store.get_run(&s.id).await {
            runs.push(detail);
        }
    }
    let project = summaries[0].project.clone();
    let evidence = assemble_ab_evidence(&runs);
    // The judge is the workflow's default model unless overridden. We retarget it
    // by swapping the default pair → the chosen model (a no-op when equal).
    let default_pair = resolve_workflow_models(&state, "judge-ab", project.as_deref())
        .ok()
        .and_then(|v| v.into_iter().next());
    let swap_to = req.judge_model.or_else(|| default_pair.clone());
    let title = format!(
        "Judge: {}",
        summaries[0].title.as_deref().unwrap_or(pair_id.as_str())
    );
    let run_req = CreateRunRequest {
        inputs: Default::default(),
        triggered_by: trigger.user_id.clone(),
        trigger_source: trigger.source.clone(),
        trigger_actor: trigger.actor.clone(),
        trigger_id: None,
        workflow: "judge-ab".to_string(),
        // The judge grades two runs; it is not itself about an issue.
        issue_id: None,
        title: Some(title),
        description: evidence,
        args: String::new(),
        real: true,
        base_branch: None,
        project,
        swap_from: default_pair,
        swap_to,
        ab_pair_id: None,
        ab_arm: None,
        ab_label: None,
    };
    match start_run(&state, run_req).await {
        Ok(judge_run_id) => {
            if let Err(e) = store.set_pair_judge(&pair_id, &judge_run_id).await {
                return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            (
                StatusCode::ACCEPTED,
                Json(JudgePairResponse { judge_run_id }),
            )
                .into_response()
        }
        Err((status, msg)) => err(status, msg),
    }
}

/// `POST /runs` — submit a workflow; execute it in a background task.
pub async fn create_run(
    Extension(state): Extension<Arc<RunsState>>,
    headers: axum::http::HeaderMap,
    Json(mut req): Json<CreateRunRequest>,
) -> Response {
    let trigger = TriggerInfo::from_caller(&state, &headers, SOURCE_UI).await;
    req.triggered_by = trigger.user_id;
    req.trigger_source = trigger.source;
    req.trigger_actor = trigger.actor;
    match start_run(&state, req).await {
        Ok(run_id) => (StatusCode::ACCEPTED, Json(CreateRunResponse { run_id })).into_response(),
        Err((status, msg)) => err(status, msg),
    }
}

/// `POST /runs/{id}/rerun` — start a fresh run of the same workflow + inputs as
/// run `{id}`. The original run is untouched; this returns a **new** run id.
/// Inputs (workflow, title, description, project) are read from the stored run;
/// `base_branch` is intentionally re-resolved from the project (as a fresh
/// trigger would), so a rerun always targets the project's current base branch.
/// Always a real run.
pub async fn rerun_run(
    Extension(state): Extension<Arc<RunsState>>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    // A rerun belongs to whoever asked for it, not to whoever started the
    // original — they are different decisions, often by different people.
    let trigger = TriggerInfo::from_caller(&state, &headers, SOURCE_UI).await;
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    let detail = match store.get_run(&id).await {
        Ok(Some(d)) => d,
        Ok(None) => return err(StatusCode::NOT_FOUND, format!("run `{id}` not found")),
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let Some(project) = detail
        .run
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            format!("run `{id}` has no project — cannot rerun"),
        );
    };
    // The Linear issue the original worked on. It isn't on the run row, but
    // the claim that started the run names it — the same record
    // `rearm_linear_claim` re-arms below. Without it the rerun has no
    // `$ISSUE_ID`, and every `linear:` step quietly does nothing: the issue is
    // never moved or commented on, though the run is plainly about it.
    let issue_id = match state.linear_claim_store().await {
        Ok(claims) => claims
            .claim_for_run(&id)
            .await
            .ok()
            .flatten()
            .map(|c| c.issue_id)
            .filter(|i| !i.trim().is_empty()),
        Err(_) => None,
    };
    let req = CreateRunRequest {
        // The same inputs as the original, so a re-run is the same run again.
        inputs: detail
            .run
            .inputs
            .as_ref()
            .map(|m| {
                m.0.iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect()
            })
            .unwrap_or_default(),
        triggered_by: trigger.user_id.clone(),
        trigger_source: trigger.source.clone(),
        trigger_actor: trigger.actor.clone(),
        trigger_id: None,
        workflow: detail.run.workflow_name.clone(),
        title: detail.run.title.clone(),
        issue_id,
        description: detail.run.description.clone().unwrap_or_default(),
        args: String::new(),
        real: true,
        base_branch: None,
        project: Some(project),
        swap_from: None,
        swap_to: None,
        ab_pair_id: None,
        ab_arm: None,
        ab_label: None,
    };
    match start_run(&state, req).await {
        Ok(run_id) => {
            // If the original run was Linear-triggered, re-arm its issue: clear
            // the failed label + prior claims and link the issue to this new run
            // so it stays in sync (best-effort — never fails the rerun).
            super::linear_poller::rearm_linear_claim(&state, &id, &run_id).await;
            (StatusCode::ACCEPTED, Json(CreateRunResponse { run_id })).into_response()
        }
        Err((status, msg)) => err(status, msg),
    }
}

/// Trigger an A/B pair: two runs of the same task that differ only by which model
/// the `swap_from` steps use. Arm A applies `swap_from → variant_a`, arm B applies
/// `swap_from → variant_b`; both share an `ab_pair_id` so the comparison view can
/// pull them together. Picking `variant_a == swap_from` makes arm A the unchanged
/// baseline.
#[derive(Debug, Deserialize)]
pub struct CreateRunPairRequest {
    /// Who asked. Server-set; see [`CreateRunRequest::triggered_by`].
    #[serde(skip_deserializing)]
    pub triggered_by: Option<String>,
    /// Server-set; see [`CreateRunRequest::trigger_source`].
    #[serde(skip_deserializing)]
    pub trigger_source: Option<String>,
    /// Server-set; see [`CreateRunRequest::trigger_actor`].
    #[serde(skip_deserializing)]
    pub trigger_actor: Option<String>,
    pub workflow: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub real: bool,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    /// The step(s) under test, named by the `(provider, model)` they currently use.
    pub swap_from: ModelRef,
    /// Arm A's model for those steps (often equal to `swap_from` — the baseline).
    pub variant_a: ModelRef,
    /// Arm B's model for those steps — the challenger.
    pub variant_b: ModelRef,
}

#[derive(Debug, Serialize)]
pub struct CreateRunPairResponse {
    pub pair_id: String,
    pub run_id_a: String,
    pub run_id_b: String,
}

/// `POST /runs/pair` — start both arms of an A/B comparison.
pub async fn create_run_pair(
    Extension(state): Extension<Arc<RunsState>>,
    headers: axum::http::HeaderMap,
    Json(mut req): Json<CreateRunPairRequest>,
) -> Response {
    let trigger = TriggerInfo::from_caller(&state, &headers, SOURCE_UI).await;
    req.triggered_by = trigger.user_id;
    req.trigger_source = trigger.source;
    req.trigger_actor = trigger.actor;
    match start_run_pair(&state, req).await {
        Ok(resp) => (StatusCode::ACCEPTED, Json(resp)).into_response(),
        Err((status, msg)) => err(status, msg),
    }
}

/// Start both arms of an A/B pair — the shared core behind `POST /api/runs/pair`
/// and the MCP `run_trigger_pair` tool. Both arms share a generated `pair_id`.
pub(crate) async fn start_run_pair(
    state: &Arc<RunsState>,
    req: CreateRunPairRequest,
) -> Result<CreateRunPairResponse, (StatusCode, String)> {
    let pair_id = format!("ab-{}", now_millis());
    // One arm = the base request with the swap and pairing stamp filled in.
    let arm = |arm: &str, variant: &ModelRef| CreateRunRequest {
        inputs: Default::default(),
        triggered_by: req.triggered_by.clone(),
        trigger_source: req.trigger_source.clone(),
        trigger_actor: req.trigger_actor.clone(),
        trigger_id: None,
        workflow: req.workflow.clone(),
        title: req.title.clone(),
        // An A/B pair compares models on a task; neither arm should write to an
        // issue, and both would write the same thing twice if they did.
        issue_id: None,
        description: req.description.clone(),
        args: req.args.clone(),
        real: req.real,
        base_branch: req.base_branch.clone(),
        project: req.project.clone(),
        swap_from: Some(req.swap_from.clone()),
        swap_to: Some(variant.clone()),
        ab_pair_id: Some(pair_id.clone()),
        ab_arm: Some(arm.to_string()),
        ab_label: Some(variant.label()),
    };
    // No capacity check for the pair: both arms are accepted either way, and an
    // arm that has to wait queues like anything else. Running them in sequence
    // is if anything a fairer comparison than running them alongside each other
    // on a host with no headroom.
    let run_id_a = start_run(state, arm("a", &req.variant_a)).await?;
    let run_id_b = start_run(state, arm("b", &req.variant_b)).await?;
    Ok(CreateRunPairResponse {
        pair_id,
        run_id_a,
        run_id_b,
    })
}

/// `GET /runs/workflow-models?workflow=NAME&project=P` — the distinct
/// `(provider, model)` pairs a workflow uses, so the A/B UI can offer them as
/// swap targets. Resolves the workflow project-first, exactly like a run trigger.
#[derive(Debug, Deserialize)]
pub struct WorkflowModelsQuery {
    pub workflow: String,
    #[serde(default)]
    pub project: Option<String>,
}

pub async fn list_workflow_models(
    Extension(state): Extension<Arc<RunsState>>,
    Query(q): Query<WorkflowModelsQuery>,
) -> Response {
    match resolve_workflow_models(&state, &q.workflow, q.project.as_deref()) {
        Ok(pairs) => Json(pairs).into_response(),
        Err((status, msg)) => err(status, msg),
    }
}

/// Resolve a workflow (global, same precedence as `start_run`) and return the
/// distinct `(provider, model)` pairs it uses. Shared by `GET
/// /api/runs/workflow-models` and the MCP `workflow_models` tool.
pub(crate) fn resolve_workflow_models(
    state: &Arc<RunsState>,
    workflow: &str,
    project: Option<&str>,
) -> Result<Vec<ModelRef>, (StatusCode, String)> {
    // Workflows are global; `project` is accepted for API compatibility but no
    // longer affects resolution (there is no per-project workflow storage).
    let _ = project;
    let (yaml, _label) = harness_runner::resolve_workflow_source(workflow, &state.project_root)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let workflow = parse_workflow(&yaml)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid workflow: {e}")))?;
    Ok(workflow_model_pairs(&workflow))
}

/// Validate, resolve, and spawn a run in the background — the shared core behind
/// both `POST /api/runs` and the MCP `run_trigger` tool. Returns the `run_id` or
/// a `(status, message)` pair the caller renders however it likes.
/// Block while an agent CLI is being reinstalled, and fail the start if it is
/// still going after [`CLI_UPDATE_WAIT`].
///
/// A missing settings store means no interlock is possible; that is the
/// pre-existing behaviour and starting the run is the right call — the update
/// route refuses to install without one, so there is nothing to collide with.
async fn wait_out_cli_update(state: &Arc<RunsState>) -> Result<(), (StatusCode, String)> {
    let deadline = tokio::time::Instant::now() + CLI_UPDATE_WAIT;
    let mut announced = false;
    loop {
        let Some(holder) = super::system_routes::update_install_lease_holder(state).await else {
            return Ok(());
        };
        if tokio::time::Instant::now() >= deadline {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "an agent CLI is being updated on {holder}; runs are paused until it \
                     finishes — retry shortly"
                ),
            ));
        }
        if !announced {
            tracing::info!("run start: waiting for the agent CLI update on {holder} to finish");
            announced = true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// How long a run start will wait out an agent-CLI install before giving up.
///
/// An install is seconds, so waiting is nearly always invisible and strictly
/// better than an error — but it happens inside an HTTP request, so it cannot
/// wait indefinitely for one that has hung.
const CLI_UPDATE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// Take the oldest queued run, if there is one and there is room for it.
///
/// Called when a run finishes and from a periodic sweep, so the queue never
/// depends on a single notification arriving — a panic or a restart between
/// "queued" and "dispatched" costs a sweep interval, not the run.
///
/// The claim is atomic in the database (`FOR UPDATE SKIP LOCKED`), which is
/// what lets the capacity check above it be approximate: two dispatchers racing
/// take different rows, or one takes none.
/// Returns a **boxed** future, and that is load-bearing rather than style. A
/// finishing run dispatches the next one, which launches a run, which finishes
/// and dispatches again — a cycle the compiler cannot prove `Send` by
/// inference, because each link's auto-traits depend on the next one's. Boxing
/// asserts it at one point and breaks the cycle.
pub(crate) fn dispatch_next_queued(
    state: Arc<RunsState>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(dispatch_next_queued_inner(state))
}

async fn dispatch_next_queued_inner(state: Arc<RunsState>) {
    let state = &state;
    if !state.has_capacity_for(1).await {
        return;
    }
    let Ok(store) = state.store().await else {
        return;
    };
    // Oldest first, but not blindly: a run's binding may be at its own limit
    // while the instance has room, and the head of the queue must not hold up
    // everything behind it. Look, then claim the first one that may start.
    let waiting = match store.list_queued(QUEUE_SCAN_DEPTH).await {
        Ok(w) if !w.is_empty() => w,
        Ok(_) => return,
        Err(e) => {
            tracing::warn!("dispatcher: could not list queued runs: {e}");
            return;
        }
    };
    let mut claimed = None;
    for candidate in &waiting {
        if !workflow_has_room(
            state,
            candidate.project.as_deref(),
            &candidate.workflow_name,
        )
        .await
        {
            continue;
        }
        // `None` means someone else took it between the list and the claim.
        match store
            .claim_queued(&candidate.run_id, state.instance_id())
            .await
        {
            Ok(Some(c)) => {
                claimed = Some(c);
                break;
            }
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(run_id = %candidate.run_id, "dispatcher: claim failed: {e}");
                continue;
            }
        }
    }
    let Some(claimed) = claimed else {
        return;
    };
    // Claimed but unlaunchable: a row from an older build, or one whose request
    // no longer parses. It must not sit marked `running` with nothing running,
    // so fail it where someone can see it.
    let failed = |reason: &str| {
        tracing::error!(run_id = %claimed.run_id, "queued run cannot be launched: {reason}");
    };
    let req: Option<CreateRunRequest> =
        claimed
            .request
            .clone()
            .and_then(|v| match parked_request(v) {
                Ok(r) => Some(r),
                Err(e) => {
                    failed(&format!("its parked request no longer parses: {e}"));
                    None
                }
            });
    let launched = match req {
        Some(req) => match start_run_inner(state, req, Some(claimed.run_id.clone())).await {
            Ok(_) => true,
            Err((_, msg)) => {
                failed(&msg);
                false
            }
        },
        None => {
            if claimed.request.is_none() {
                failed("no request was parked with it");
            }
            false
        }
    };
    if launched {
        return;
    }
    let _ = store
        .finish_run(&claimed.run_id, harness_dag::RunStatus::Failed)
        .await;
    // Ended like any other run, so what waits on it hears: a facts or
    // improvements review closes now, with the run's status, instead of
    // blocking the next review until it goes stale.
    tokio::spawn(super::improvements_routes::on_run_finished(
        state.clone(),
        claimed.run_id.clone(),
    ));
    // The slot it claimed is free again.
    dispatch_next_queued(state.clone()).await;
}

/// Starts at once even with every slot taken: the harness's own runs.
fn skips_queue(workflow: &harness_dag::Workflow) -> bool {
    workflow.internal
}

/// A queued run's request, read back from the row it was parked on.
///
/// The trigger fields are `skip_deserializing` so that an API caller cannot
/// set them, which also drops them here. This JSON was written by the server
/// itself, so they are restored from it. Without them a queued run lost who
/// started it and how, and a queued `learn-facts` or `improvements-analysis`
/// run was refused as an internal workflow started by hand.
fn parked_request(v: serde_json::Value) -> Result<CreateRunRequest, serde_json::Error> {
    let field = |name: &str| v.get(name).and_then(|x| x.as_str()).map(str::to_string);
    let (triggered_by, trigger_source, trigger_actor, trigger_id) = (
        field("triggered_by"),
        field("trigger_source"),
        field("trigger_actor"),
        field("trigger_id"),
    );
    let mut req: CreateRunRequest = serde_json::from_value(v)?;
    req.triggered_by = triggered_by;
    req.trigger_source = trigger_source;
    req.trigger_actor = trigger_actor;
    req.trigger_id = trigger_id;
    Ok(req)
}

pub(crate) async fn start_run(
    state: &Arc<RunsState>,
    req: CreateRunRequest,
) -> Result<String, (StatusCode, String)> {
    start_run_inner(state, req, None).await
}

/// `start_run`, plus the one thing only the dispatcher may do: launch a run
/// under an id that already exists as a `queued` row, whose slot it has already
/// claimed in the database. `Some(id)` therefore also means "skip admission" —
/// checking again would send a dispatched run back to the queue it just left.
async fn start_run_inner(
    state: &Arc<RunsState>,
    req: CreateRunRequest,
    dispatched_id: Option<String>,
) -> Result<String, (StatusCode, String)> {
    // Captured before anything moves out of `req`, so a queued run is launched
    // later from exactly what was submitted rather than from a reconstruction.
    let parked = serde_json::to_value(&req).ok();
    // The other half of the agent-CLI update interlock (see
    // `system_routes::cli_update`): an install deletes and re-extracts the
    // package tree, so a CLI spawned into the middle of one can fail to exec at
    // all. Runs only ever wait here for the length of an install, and only when
    // an administrator asked for one.
    wait_out_cli_update(state).await?;
    // A run must live in a project — the project's checkout is the workspace
    // (there is no global project root). Reject a missing/unknown project.
    let trigger = TriggerInfo {
        source: req.trigger_source.clone(),
        user_id: req.triggered_by.clone(),
        actor: req.trigger_actor.clone(),
        trigger_id: req.trigger_id.clone(),
    };
    let project = match req
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        Some(p) => p.to_string(),
        None => return Err((StatusCode::BAD_REQUEST, "project is required".to_string())),
    };
    let store = state
        .project_store()
        .await
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e))?;
    let project_row = match store.get(&project).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("unknown project `{project}`"),
            ))
        }
        Err(e) => return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    };
    // The project's deployed site URL, exposed to nodes as `$EXTERNAL_URL`
    // (empty when unset). Used by flows that analyze the running site (GEO audit).
    let external_url = project_row.external_url.clone();

    // Empty `workflow` → the project's default; base branch → request or project.
    let workflow_name = {
        let w = req.workflow.trim();
        if w.is_empty() {
            project_row.default_workflow.clone().unwrap_or_default()
        } else {
            w.to_string()
        }
    };
    let base_branch = req
        .base_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .unwrap_or(project_row.base_branch);

    // Resolve `workflow`: a global custom workflow (where the editor/MCP author
    // them, under the cluster's project_root) shadows a bundled default of the
    // same name. Custom workflows are global — there is no per-project storage.
    let (yaml, _label) =
        harness_runner::resolve_workflow_source(&workflow_name, &state.project_root)
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let mut workflow = parse_workflow(&yaml)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid workflow: {e}")))?;
    // The harness's own machinery is started by the harness, never by a
    // person, an editor or a trigger.
    if workflow.internal
        && !matches!(
            req.trigger_source.as_deref(),
            Some(super::improvements_routes::SOURCE_IMPROVEMENTS)
                | Some(super::facts_routes::SOURCE_FACTS)
        )
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("`{workflow_name}` is part of the harness itself and isn't started by hand"),
        ));
    }

    // The workflow's inputs, checked against its declaration: a wrong or
    // missing value is refused here, before a queue slot or a worktree, rather
    // than found by the step that reads it.
    let inputs = harness_dag::resolve_inputs(&workflow.inputs, &req.inputs)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    // A run on a Linear issue whose team lacks a status the workflow moves it
    // to would fail at that step — for "In Review", after the pull request is
    // open. Refuse it now, before a worktree, a queue slot or a token, and say
    // which status is missing. Whoever started it hears the reason: the issue's
    // agent thread, the trigger's last error, or the caller of this API.
    if let Some(issue) = req
        .issue_id
        .as_deref()
        .map(str::trim)
        .filter(|i| !i.is_empty())
    {
        if let Some(problem) =
            super::linear_status_check::for_issue(state, &project, issue, &workflow).await
        {
            return Err((StatusCode::BAD_REQUEST, problem));
        }
    }

    // A/B substitution: swap one integration model for another wherever the
    // workflow pins it, leaving every other step constant. Both halves required.
    if let (Some(from), Some(to)) = (req.swap_from.as_ref(), req.swap_to.as_ref()) {
        apply_model_swap(&mut workflow, from, to);
    }

    // A/B pairing stamp (set by the paired-trigger endpoint; None for normal runs).
    let ab = match (req.ab_pair_id, req.ab_arm) {
        (Some(pair_id), Some(arm)) => Some(AbInfo {
            pair_id,
            arm,
            label: req.ab_label,
        }),
        _ => None,
    };

    let run_id = dispatched_id.clone().unwrap_or_else(|| {
        format!(
            "{}-{}",
            sanitize_branch_component(&workflow.name),
            now_millis()
        )
    });

    // At capacity — the instance's, or the starting trigger's own limit: park
    // the run rather than refuse it. It gets a row, an id and a place in the
    // list immediately, so "why hasn't this started?" has an answer on the page
    // — and the dispatcher launches it when a slot frees.
    //
    // The row goes in with no graph: the node list arrives with the executor's
    // `RunStarted`, which has not happened yet. `start_run`'s upsert fills it in
    // on dispatch.
    //
    // The harness's own runs (a facts or improvements review) never wait. They
    // are two short steps, at most one at a time per project and workflow, and
    // queued behind an hour-long task they only arrive late. They still count
    // against capacity while they run.
    if dispatched_id.is_none()
        && !skips_queue(&workflow)
        && (!state.has_capacity_for(1).await
            || !workflow_has_room(state, Some(&project), &workflow.name).await)
    {
        let description = if req.description.is_empty() {
            req.args.as_str()
        } else {
            req.description.as_str()
        };
        let ab_ref = ab.as_ref().map(|a| harness_persist::AbPairing {
            pair_id: &a.pair_id,
            arm: &a.arm,
            label: a.label.as_deref(),
        });
        let store = state
            .store()
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e))?;
        store
            .enqueue_run(
                &run_id,
                &workflow.name,
                req.title.as_deref(),
                Some(description),
                Some(&project),
                0,
                &[],
                ab_ref.as_ref(),
                Some(&trigger.as_trigger()),
                parked.as_ref().unwrap_or(&serde_json::Value::Null),
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        tracing::info!(run_id = %run_id, "queued: no free slot");
        return Ok(run_id);
    }

    // Register a broadcast channel so /stream subscribers see live events.
    let (btx, _) = broadcast::channel::<RunEvent>(256);
    let live_tx = btx.clone();

    let task_state = state.clone();
    let task_run_id = run_id.clone();
    let toolchains = project_row.toolchains.clone();
    let git_url = project_row.git_url.clone();
    let repos = project_row.repos.clone();
    let real = req.real;
    // `description` is the task spec; fall back to the deprecated `args` alias.
    let description = if req.description.is_empty() {
        req.args
    } else {
        req.description
    };
    let title = req.title.filter(|t| !t.trim().is_empty());
    let issue_id = req.issue_id.clone();
    let live_project = project.clone();
    let handle = tokio::spawn(async move {
        execute_run_task(
            task_state,
            task_run_id,
            workflow,
            real,
            title,
            description,
            issue_id,
            base_branch,
            external_url,
            project,
            git_url,
            repos,
            toolchains,
            ab,
            trigger,
            inputs,
            btx,
        )
        .await;
    });
    state.live.lock().await.insert(
        run_id.clone(),
        LiveRun {
            tx: live_tx,
            abort: handle.abort_handle(),
            project: live_project,
        },
    );

    Ok(run_id)
}

#[allow(clippy::too_many_arguments)]
async fn execute_run_task(
    state: Arc<RunsState>,
    run_id: String,
    workflow: harness_dag::Workflow,
    real: bool,
    title: Option<String>,
    description: String,
    // The Linear issue this run came from, or None. Becomes $ISSUE_ID.
    issue_id: Option<String>,
    base_branch: String,
    external_url: Option<String>,
    project: String,
    git_url: String,
    repos: Vec<harness_persist::ProjectRepo>,
    toolchains: Vec<String>,
    ab: Option<AbInfo>,
    trigger: TriggerInfo,
    // The workflow's inputs, already checked: `INPUT_<NAME>` for every step.
    inputs: std::collections::BTreeMap<String, String>,
    btx: broadcast::Sender<RunEvent>,
) {
    // The workspace is an isolated per-run worktree off the project checkout's
    // `origin/<base_branch>` (so concurrent runs in the same project don't
    // collide). For a multi-repo project it's instead a container dir with each
    // repo freshly cloned into its folder. `_workspace_guard` is held for the
    // run's lifetime and cleans up on drop. A setup failure fails the run
    // visibly rather than running anywhere else.
    let (workspace, _workspace_guard, repo_layout) = match resolve_workspace(
        &state,
        &project,
        &run_id,
        &base_branch,
        &git_url,
        &repos,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(run_id = %run_id, project = %project, "workspace setup failed: {e}");
            if let Ok(store) = state.store().await {
                let ab_ref = ab.as_ref().map(|a| harness_persist::AbPairing {
                    pair_id: &a.pair_id,
                    arm: &a.arm,
                    label: a.label.as_deref(),
                });
                let _ = store
                    .start_run(
                        &run_id,
                        &workflow.name,
                        title.as_deref(),
                        Some(description.as_str()),
                        Some(&project),
                        0,
                        &[],
                        Some(&state.instance_id),
                        ab_ref.as_ref(),
                        Some(&trigger.as_trigger()),
                    )
                    .await;
                if !inputs.is_empty() {
                    let _ = store.set_run_inputs(&run_id, &inputs).await;
                }
                let _ = store
                    .finish_run(&run_id, harness_dag::RunStatus::Failed)
                    .await;
            }
            let _ = btx.send(RunEvent::RunFinished {
                status: harness_dag::RunStatus::Failed,
            });
            state.live.lock().await.remove(&run_id);
            tokio::spawn(super::improvements_routes::on_run_finished(
                state.clone(),
                run_id.clone(),
            ));
            dispatch_next_queued(state.clone()).await;
            return;
        }
    };
    let artifacts = workspace.join(".harness").join("artifacts");
    let _ = std::fs::create_dir_all(&artifacts);
    let command_dirs = vec![workspace.join(".harness").join("commands")];

    // Warm Rust build cache: point CARGO_TARGET_DIR at a per-project dir on the
    // persistent volume (NOT the per-run worktree, whose `target/` is cold every
    // run). Cargo invoked by any node (bash `install-deps`, agent verify chains)
    // inherits this, so the first run compiles and later runs reuse artifacts.
    let cargo_target = state.projects_dir.join(".cargo-target").join(&project);
    let _ = std::fs::create_dir_all(&cargo_target);
    let mut run_env = std::collections::HashMap::from([
        (
            "CARGO_TARGET_DIR".to_string(),
            cargo_target.display().to_string(),
        ),
        ("CARGO_INCREMENTAL".to_string(), "0".to_string()),
        ("CARGO_PROFILE_DEV_DEBUG".to_string(), "1".to_string()),
        ("CARGO_PROFILE_TEST_DEBUG".to_string(), "1".to_string()),
    ]);

    // Warm the other ecosystems the same way: point pnpm/npm/bun/NuGet/Go/pip at
    // a shared cache on the persistent volume, so a fresh worktree's
    // `pnpm install` hardlinks from a warm store and `dotnet restore` reads
    // packages it already has instead of re-downloading both every run. See
    // `caches` for what is deliberately left uncached (task caches — they would
    // let a run skip codegen whose remote input changed).
    run_env.extend(super::caches::deps_env(&super::caches::deps_root(
        &state.projects_dir,
    )));

    // A durable directory this project's workflows can cache into themselves —
    // for what only the author knows is reusable (BC symbol packages keyed by
    // `app.json`, a downloaded SDK). Nothing else survives a run: the worktree is
    // thrown away and `ARTIFACTS_DIR` with it.
    let project_cache = super::caches::project_cache(&state.projects_dir, &project);
    if std::fs::create_dir_all(&project_cache).is_ok() {
        run_env.insert(
            "HARNESS_CACHE_DIR".to_string(),
            project_cache.display().to_string(),
        );
    }

    // What this run may ask the server to do on its behalf — a capability
    // scoped to this run and this project, never a credential.
    //
    // `strip_inherited_secrets` removes the database URL and the encryption key
    // at every spawn point on purpose: an agent's environment reaches its
    // context, so a secret placed here would reach a model provider and a run
    // log by accident. A grant is safe there because a leaked one buys a
    // handful of Linear operations on one project until it expires.
    //
    // Addressed by the public URL rather than a loopback port: it is what the
    // server already knows about itself, and a run that cannot reach it has a
    // problem worth failing on rather than working around.
    if let Some(base) = state.public_url() {
        run_env.insert("HARNESS_RUN_URL".to_string(), base);
        run_env.insert(
            "HARNESS_RUN_TOKEN".to_string(),
            super::run_grants::mint(&run_id, &project),
        );
    }

    // Multi-repo project: tell the run where each repo is checked out (folder +
    // url + branch + role) so a repo-aware workflow can enumerate them. Empty
    // for single-repo runs (the variable is simply absent).
    if !repo_layout.is_empty() {
        if let Ok(json) = serde_json::to_string(&repo_layout) {
            run_env.insert("HARNESS_REPOS".to_string(), json);
        }
    }

    // What earlier runs here kept failing on: the runner puts these at the top
    // of every prompt. Absent when the project has no live facts.
    if let Some(facts) = super::facts_routes::facts_env(&state, &project).await {
        run_env.insert(harness_runner::PROJECT_FACTS_ENV.to_string(), facts);
    }

    // Keep that shared cache from ballooning (it grew to ~128 GB on the cluster).
    // The two dominant size drivers of debug builds are full debuginfo and
    // incremental-compilation state, and cargo never prunes either across runs.
    // Trim debuginfo to line tables only (`debug = 1` — still enough for
    // backtraces; the numeric form is accepted by every cargo version) and
    // disable incremental compilation. Set via env so it applies to every cargo
    // invocation a run spawns, for any project, without editing the project's
    // `Cargo.toml` and without affecting developers' local builds.
    // Provision the project's toolchains via mise (cached on the PV — no image
    // rebuild), then put mise's shims on PATH so cargo/pnpm/etc. resolve for every
    // node. Best-effort: a failure is logged; the dependent build step will then
    // surface the missing tool clearly.
    if !toolchains.is_empty() {
        let specs = toolchains.clone();
        match tokio::task::spawn_blocking(move || harness_runner::provision_toolchains(&specs))
            .await
        {
            Ok(Ok(())) => {
                if let Some(shims) = harness_runner::mise_shims_dir() {
                    let shims_s = shims.display().to_string();
                    let path = std::env::var("PATH").unwrap_or_default();
                    if !path.split(':').any(|p| p == shims_s) {
                        let path = format!("{shims_s}:{path}");
                        std::env::set_var("PATH", &path);
                        run_env.insert("PATH".to_string(), path);
                    }
                }
                // A mise-provisioned .NET lives outside the default runtime search
                // locations, so a standalone .NET apphost (e.g. the `al` AL
                // compiler from `dotnet tool install`) can't find it via PATH —
                // it needs DOTNET_ROOT. Point it at the mise install so every node
                // (bash + agent) can run such tools. Only when dotnet is requested.
                let wants_dotnet = toolchains
                    .iter()
                    .any(|t| t == "dotnet" || t.starts_with("dotnet@"));
                if wants_dotnet && std::env::var_os("DOTNET_ROOT").is_none() {
                    if let Some(root) = harness_runner::mise_tool_path("dotnet") {
                        let root_s = root.display().to_string();
                        std::env::set_var("DOTNET_ROOT", &root_s);
                        run_env.insert("DOTNET_ROOT".to_string(), root_s);
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::warn!(run_id = %run_id, "toolchain provisioning failed: {e}")
            }
            Err(e) => tracing::warn!(run_id = %run_id, "toolchain task panicked: {e}"),
        }
    }

    let agent: Arc<dyn PromptAgent> = if real {
        // Load UI-entered provider credentials before the CLIs run: files in
        // $HOME for claude, keys returned. Best-effort: a missing
        // store/key just means no creds injected.
        let secrets = match state.cred_store().await {
            Ok(store) => crate::http::credentials_routes::materialize(store).await,
            Err(e) => {
                tracing::info!("credentials not materialized: {e}");
                Default::default()
            }
        };
        // The GitHub token goes to every step (a bash step often opens the PR);
        // agent keys go only to their own agent's steps, via the dispatcher.
        run_env.extend(secrets.github_env());
        // Author this run's commits with the configured GitHub-recognized email
        // (project github credential overrides global), so platforms that
        // validate the commit author against a GitHub account — e.g. Vercel —
        // accept the PR. Provenance stays in the per-node author name.
        if let Some(email) = state.github_author_email_for_project(&project).await {
            run_env.insert("HARNESS_GIT_AUTHOR_EMAIL".to_string(), email);
        }
        // No Sentry or Grafana credentials: a step reads them through the
        // harness (`harness sentry`, `harness grafana`), which holds them.
        // The workflow's inputs, one variable each (`max` → `INPUT_MAX`).
        for (name, value) in &inputs {
            run_env.insert(harness_dag::input_env_name(name), value.clone());
        }
        // Inject the project's build env vars into the agent's process env
        // (skipping reserved keys that would break the toolchain/control plane).
        // Process env is the universal delivery — .NET, Node servers, and
        // Next.js builds all read it — so we write no per-stack dotenv file.
        if let Ok(store) = state.cred_store().await {
            let env_vars = crate::http::credentials_routes::project_env_vars(store, &project).await;
            for (k, v) in env_vars {
                if is_reserved_env_key(&k) {
                    tracing::warn!(run_id = %run_id, "skipping reserved project env var `{k}`");
                } else {
                    run_env.insert(k, v);
                }
            }
        }
        // `provider: pi` → omp; `cursor` → cursor-agent; others → CodeAgent registry.
        let code = Arc::new(CodeAgentRunner::new(state.agent_registry.clone()));
        let mut dispatch = DispatchAgent::new(
            Arc::new(PiAgent::from_env()),
            Arc::new(CursorAgent::from_env()),
            code,
        )
        .with_provider_env(secrets.agent_env());
        // Several Claude subscriptions: the run takes the one with the most
        // room, and moves on when it hits a limit.
        if let Some(pool) = super::claude_accounts::pool_for_run(&state).await {
            dispatch = dispatch.with_claude_pool(pool);
        }
        Arc::new(dispatch)
    } else {
        Arc::new(EchoAgent)
    };
    // A browser for every agent step, on the image's Chromium when it has one.
    let runner = LocalRunner::new(workspace, command_dirs, agent)
        .with_env_vars(run_env)
        .with_browser(harness_runner::mcp_servers::chromium_path());

    // The task spec feeds `$ARGUMENTS`/`$USER_MESSAGE`/`$TASK_DESCRIPTION`; the
    // title is exposed separately as `$TASK_TITLE` (option 1).
    let vars = VarContext::new()
        .set("WORKFLOW_ID", run_id.clone())
        .set("ARTIFACTS_DIR", artifacts.display().to_string())
        .set("BASE_BRANCH", base_branch)
        .set("EXTERNAL_URL", external_url.clone().unwrap_or_default())
        .set("DOCS_DIR", "docs")
        .set("TASK_TITLE", title.clone().unwrap_or_default())
        .set("TASK_DESCRIPTION", description.clone())
        .set("PROJECT", project.clone())
        .set("ISSUE_ID", issue_id.clone().unwrap_or_default())
        .set("ARGUMENTS", description.clone())
        .set("USER_MESSAGE", description.clone());
    // Bridge the driver's futures-channel events → the tokio broadcast, and
    // persist incrementally (run row on start, each node as it finishes, status
    // on finish) so the run is durable: visible in the list and refresh-safe
    // *before* it completes, not just after.
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<RunEvent>();
    let persist_state = state.clone();
    let persist_run_id = run_id.clone();
    let persist_title = title.clone();
    let persist_description = description.clone();
    let persist_project = Some(project.clone());
    let persist_owner = state.instance_id.clone();
    let persist_trigger = trigger.clone();
    let persist_inputs = inputs.clone();
    let persist_ab = ab;
    // Map node id → declared artifact path so the forwarder can read each
    // artifact the moment its node finishes (the worktree still exists) and
    // surface it in the UI mid-run, instead of only in the final snapshot.
    let node_artifacts: HashMap<String, String> = workflow
        .nodes
        .iter()
        .filter_map(|n| n.artifact.as_ref().map(|a| (n.id.clone(), a.clone())))
        .collect();
    let forwarder_artifacts = artifacts.clone();
    // Scorer nodes, whose grades are recorded as they finish.
    let node_scorers: HashMap<String, harness_dag::ScorerConfig> = workflow
        .nodes
        .iter()
        .filter_map(|n| n.scorer.clone().map(|s| (n.id.clone(), s)))
        .collect();
    let scorer_workflow = workflow.name.clone();
    let forwarder = tokio::spawn(async move {
        let mut ordinals: HashMap<String, i32> = HashMap::new();
        let mut node_started: HashMap<String, std::time::Instant> = HashMap::new();
        while let Some(mut ev) = rx.next().await {
            match &ev {
                RunEvent::NodeStarted { node_id, .. } if node_scorers.contains_key(node_id) => {
                    node_started.insert(node_id.clone(), std::time::Instant::now());
                }
                RunEvent::NodeFinished { node } => {
                    if let Some(scorer) = node_scorers.get(&node.id) {
                        let ms = node_started
                            .remove(&node.id)
                            .map(|t| t.elapsed().as_millis() as i64);
                        let run = super::scorer_routes::GradedRun {
                            run_id: &persist_run_id,
                            workflow: &scorer_workflow,
                            project: persist_project.as_deref(),
                            title: persist_title.as_deref(),
                        };
                        super::scorer_routes::record_grade(&persist_state, &run, scorer, node, ms)
                            .await;
                    }
                }
                _ => {}
            }
            // Read a node's declared artifact as soon as it finishes (the
            // worktree is still live) so both the persisted row and the SSE
            // broadcast carry its content while the run is still in progress.
            if let RunEvent::NodeFinished { node } = &mut ev {
                if node.status == harness_dag::NodeStatus::Success
                    && node.artifact_content.is_none()
                {
                    if let Some(rel) = node_artifacts.get(&node.id) {
                        node.artifact_content = read_declared_artifact(&forwarder_artifacts, rel);
                    }
                }
            }
            if let Ok(store) = persist_state.store().await {
                match &ev {
                    RunEvent::RunStarted {
                        workflow,
                        total_nodes,
                        nodes,
                    } => {
                        for (i, n) in nodes.iter().enumerate() {
                            ordinals.insert(n.id.clone(), i as i32);
                        }
                        let ab_ref = persist_ab.as_ref().map(|a| harness_persist::AbPairing {
                            pair_id: &a.pair_id,
                            arm: &a.arm,
                            label: a.label.as_deref(),
                        });
                        let _ = store
                            .start_run(
                                &persist_run_id,
                                workflow,
                                persist_title.as_deref(),
                                Some(persist_description.as_str()),
                                persist_project.as_deref(),
                                *total_nodes,
                                nodes,
                                Some(&persist_owner),
                                ab_ref.as_ref(),
                                Some(&persist_trigger.as_trigger()),
                            )
                            .await;
                        if !persist_inputs.is_empty() {
                            let _ = store.set_run_inputs(&persist_run_id, &persist_inputs).await;
                        }
                    }
                    RunEvent::NodeStarted {
                        node_id,
                        provider,
                        model,
                    } => {
                        let ord = ordinals.get(node_id).copied().unwrap_or(0);
                        let _ = store
                            .start_node(
                                &persist_run_id,
                                ord,
                                node_id,
                                provider.as_deref(),
                                model.as_deref(),
                            )
                            .await;
                    }
                    RunEvent::NodeFinished { node } => {
                        let ord = ordinals.get(&node.id).copied().unwrap_or(0);
                        let _ = store.record_node(&persist_run_id, ord, node).await;
                        persist_state
                            .loop_guard
                            .forget_node(&persist_run_id, &node.id);
                    }
                    RunEvent::RunFinished { status } => {
                        let _ = store.finish_run(&persist_run_id, *status).await;
                        persist_state.loop_guard.forget_run(&persist_run_id);
                    }
                    // Append to the durable activity log so a late/refreshed/
                    // cross-process viewer can replay it (the frontend polls
                    // `GET /runs/{id}/activity`), not just whoever was subscribed
                    // to the live SSE broadcast at the instant it fired.
                    RunEvent::NodeProgress { node_id, activity } => {
                        let _ = store
                            .record_activity(&persist_run_id, node_id, activity)
                            .await;
                        // A step failing the same way again and again gets a
                        // redirect at its next tool call (see `loop_guard`).
                        if let Some(super::loop_guard::Noticed::StillStuck(line)) = persist_state
                            .loop_guard
                            .observe(&persist_run_id, node_id, activity)
                        {
                            let _ = store
                                .record_activity(
                                    &persist_run_id,
                                    node_id,
                                    &harness_dag::Activity::text(line),
                                )
                                .await;
                        }
                    }
                }
            }
            let _ = btx.send(ev);
        }
    });

    // Renew this run's lease while it executes, so the reaper (which only
    // cancels runs whose lease has gone stale) never reaps it mid-flight.
    // A failed renewal is retried on the next tick rather than ending the
    // loop: giving up on one transient DB error let the reaper mark a healthy
    // run cancelled while it carried on to completion. The loop ends only when
    // the run does (`heartbeat.abort()` below).
    let hb_state = state.clone();
    let hb_run_id = run_id.clone();
    let heartbeat = tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(HEARTBEAT_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let renewed = match hb_state.store().await {
                Ok(store) => store
                    .heartbeat_run(&hb_run_id)
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = renewed {
                tracing::warn!("run {hb_run_id}: lease renewal failed, retrying next tick: {e}");
            }
        }
    });

    let mut report = run_workflow_streaming(&workflow, &runner, &vars, Some(&tx)).await;
    drop(tx); // end the forwarder
    let _ = forwarder.await;
    heartbeat.abort();
    // The run is over, so its capability should be too. The grant's TTL is a
    // backstop for a crash, not the mechanism: a token that outlives the run it
    // was minted for is a capability nobody is watching.
    super::run_grants::revoke_for_run(&run_id);
    // Capture declared artifact contents while the worktree still exists.
    if let Ok(report) = &mut report {
        for node in &mut report.nodes {
            if node.status != harness_dag::NodeStatus::Success {
                continue;
            }
            let Some(rel) = workflow
                .nodes
                .iter()
                .find(|n| n.id == node.id)
                .and_then(|n| n.artifact.as_deref())
            else {
                continue;
            };
            node.artifact_content = read_declared_artifact(&artifacts, rel);
        }
    }
    // Screenshots the agents took, out of the worktree before it goes. Kept
    // whatever the outcome: a failed run's screenshots show what it got to.
    {
        let artifacts = artifacts.clone();
        let root = super::run_screenshots::root(&state.projects_dir);
        let id = run_id.clone();
        match tokio::task::spawn_blocking(move || {
            super::run_screenshots::keep(&artifacts, &root, &id)
        })
        .await
        {
            Ok(0) => {}
            Ok(n) => tracing::info!(run_id = %run_id, "kept {n} screenshot(s)"),
            Err(e) => tracing::warn!(run_id = %run_id, "keeping screenshots: {e}"),
        }
    }
    // Final authoritative snapshot (reconciles nodes + sets terminal status).
    if let Ok(report) = &report {
        if let Ok(store) = state.store().await {
            if let Err(e) = store
                .record_run(
                    &run_id,
                    title.as_deref(),
                    Some(description.as_str()),
                    Some(project.as_str()),
                    report,
                )
                .await
            {
                tracing::warn!(run_id = %run_id, "failed to persist run: {e}");
            }
        }
    } else if let Err(e) = &report {
        tracing::warn!(run_id = %run_id, "run failed to execute: {e}");
    }

    state.live.lock().await.remove(&run_id);
    // Counts towards its workflow's next improvements review — or, for a
    // review's own run, stores what it found. In the background: it reads
    // the run back and may start another.
    tokio::spawn(super::improvements_routes::on_run_finished(
        state.clone(),
        run_id.clone(),
    ));
    // A slot just freed. Hand it to whatever has been waiting longest.
    dispatch_next_queued(state.clone()).await;
}

/// Cleans up a run's workspace on drop. Single-repo runs use a git worktree
/// (its own `Drop` removes it); multi-repo runs use a container dir of fresh
/// clones, removed wholesale.
enum WorkspaceGuard {
    Worktree(#[allow(dead_code)] harness_runner::Worktree),
    Dir(PathBuf),
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        match self {
            // The inner Worktree's own Drop removes it.
            WorkspaceGuard::Worktree(_) => {}
            WorkspaceGuard::Dir(dir) => {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// One repo's checkout in a multi-repo run, surfaced to the workflow as
/// `HARNESS_REPOS` (JSON). Empty list = single-repo run.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RunRepo {
    pub(crate) folder: String,
    pub(crate) url: String,
    pub(crate) base_branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
}

/// Derive a checkout folder name from a git URL (its repo basename, sans `.git`),
/// e.g. `https://github.com/me/storefront.git` → `storefront`.
fn repo_basename(git_url: &str) -> String {
    let trimmed = git_url.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next().unwrap_or(trimmed);
    let name = last.strip_suffix(".git").unwrap_or(last);
    if name.is_empty() {
        "repo".to_string()
    } else {
        name.to_string()
    }
}

/// A folder must be a single, safe path segment (no separators, no traversal).
pub(crate) fn valid_folder(folder: &str) -> bool {
    !folder.is_empty()
        && folder != "."
        && folder != ".."
        && folder
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// The repo layout for a multi-repo run: which repo lands in which folder, on
/// which base branch. The primary repo is always first.
///
/// The primary repo (the project's Git URL) is always one of the checkouts, but
/// its folder name is the project's to choose: **if one of the configured repos
/// names the same remote, that row IS the primary** — its folder and role are
/// used, and no second checkout is made. Listing it is how you get a folder
/// called `frontend` instead of `frontend-monorepo`.
///
/// Not listing it still works, with the folder falling back to the repo's
/// basename, so a config that names only the other repos behaves as it always
/// did. The alternative — checking out only what is listed — silently drops the
/// project's own repo whenever someone forgets to list it, which is a worse
/// failure than an unlovely folder name.
///
/// The run's `base_branch` wins over the row's for the primary, and that is not
/// a detail: an epic run is triggered with `epic/<ID>` as its base, and taking
/// the row's configured branch instead would build every piece off `main` and
/// quietly unpick the whole epic.
pub(crate) fn plan_layout(
    git_url: &str,
    base_branch: &str,
    repos: &[harness_persist::ProjectRepo],
) -> Vec<RunRepo> {
    let listed_primary = repos
        .iter()
        .position(|r| harness_runner::same_remote(&r.url, git_url));
    let mut layout = vec![match listed_primary {
        Some(i) => RunRepo {
            folder: repos[i].folder.clone(),
            url: git_url.to_string(),
            base_branch: base_branch.to_string(),
            role: repos[i]
                .role
                .clone()
                .or_else(|| Some("primary".to_string())),
        },
        None => RunRepo {
            folder: repo_basename(git_url),
            url: git_url.to_string(),
            base_branch: base_branch.to_string(),
            role: Some("primary".to_string()),
        },
    }];
    for (i, r) in repos.iter().enumerate() {
        if Some(i) == listed_primary {
            continue;
        }
        layout.push(RunRepo {
            folder: r.folder.clone(),
            url: r.url.clone(),
            base_branch: r.base_branch.clone(),
            role: r.role.clone(),
        });
    }
    layout
}

/// Resolve a run's workspace.
///
/// **Single-repo** (`repos` empty): fetch the project's checkout and cut an
/// isolated worktree off `origin/<base_branch>` — the original behavior.
///
/// **Multi-repo**: lay out a container dir with the primary repo (`git_url`, in
/// a folder derived from its name) plus each linked repo cloned into its
/// `folder`, every repo on a fresh `run/<id>` branch off its own base. Returns
/// the workspace dir, a cleanup guard, and the repo layout (empty for
/// single-repo). Errors fail the run — there is no global-root fallback.
async fn resolve_workspace(
    state: &Arc<RunsState>,
    project: &str,
    run_id: &str,
    base_branch: &str,
    git_url: &str,
    repos: &[harness_persist::ProjectRepo],
) -> Result<(PathBuf, WorkspaceGuard, Vec<RunRepo>), String> {
    if repos.is_empty() {
        let checkout = state.projects_dir.join(project);
        if !checkout.exists() {
            return Err(format!(
                "project `{project}` has no checkout at {} — re-register it",
                checkout.display()
            ));
        }
        let token = state.github_token_for_project(project).await;
        let base = base_branch.to_string();
        let branch = format!("run/{run_id}");
        let dest = state.projects_dir.join(".worktrees").join(run_id);
        let made = tokio::task::spawn_blocking(move || {
            // Best-effort fetch so the worktree is cut off the latest remote tip.
            let _ = harness_runner::fetch_repo(&checkout, token.as_deref());
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            harness_runner::Worktree::create(&checkout, &format!("origin/{base}"), &branch, &dest)
        })
        .await;
        return match made {
            Ok(Ok(wt)) => Ok((wt.path.clone(), WorkspaceGuard::Worktree(wt), Vec::new())),
            Ok(Err(e)) => Err(format!("worktree create failed: {e}")),
            Err(e) => Err(format!("worktree task panicked: {e}")),
        };
    }

    let layout = plan_layout(git_url, base_branch, repos);
    // Validate folders: safe segments, no duplicates.
    let mut seen = std::collections::HashSet::new();
    for repo in &layout {
        if !valid_folder(&repo.folder) {
            return Err(format!(
                "invalid repo folder `{}` (use a simple name like `frontend`)",
                repo.folder
            ));
        }
        if !seen.insert(repo.folder.clone()) {
            return Err(format!("duplicate repo folder `{}`", repo.folder));
        }
    }

    let token = state.github_token_for_project(project).await;
    let run_branch = format!("run/{run_id}");
    let container = state.projects_dir.join(".worktrees").join(run_id);
    let clones = layout.clone();
    let container_for_task = container.clone();
    // Unlike the single-repo path (which worktrees a checkout that already
    // exists), every repo here would otherwise be cloned from scratch on every
    // run. Source them from persistent bare mirrors instead: the mirror fetches
    // only what is new, and the run's clone hardlinks its objects.
    let mirror_root = super::caches::git_mirror_root(&state.projects_dir);
    let made = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&container_for_task)
            .map_err(|e| format!("create workspace dir: {e}"))?;
        for repo in &clones {
            let dest = container_for_task.join(&repo.folder);
            harness_runner::clone_run_branch_cached(
                &repo.url,
                &dest,
                &repo.base_branch,
                &run_branch,
                token.as_deref(),
                Some(&mirror_root),
            )
            .map_err(|e| format!("clone `{}` into `{}` failed: {e}", repo.url, repo.folder))?;
        }
        Ok::<(), String>(())
    })
    .await;
    match made {
        Ok(Ok(())) => Ok((container.clone(), WorkspaceGuard::Dir(container), layout)),
        Ok(Err(e)) => {
            let _ = std::fs::remove_dir_all(&container);
            Err(e)
        }
        Err(e) => Err(format!("workspace task panicked: {e}")),
    }
}

/// `GET /runs/{id}/stream` — SSE of live events for a currently-executing run.
pub async fn stream_run(
    Extension(state): Extension<Arc<RunsState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let rx = {
        let live = state.live.lock().await;
        match live.get(&id) {
            Some(run) => run.tx.subscribe(),
            None => {
                return err(
                    StatusCode::NOT_FOUND,
                    format!("run `{id}` is not streaming (finished or unknown — GET /runs/{id})"),
                )
            }
        }
    };

    let stream = BroadcastStream::new(rx).filter_map(|item| async move {
        match item {
            // `json_data` returns Result<Event, axum::Error>, which Sse accepts.
            Ok(event) => Some(Event::default().json_data(&event)),
            // Lagged: skip dropped events rather than terminate the stream.
            Err(_) => None,
        }
    });

    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    // SSE must not be buffered by intermediaries, or the live feed/badges never
    // flush until the run ends (events pile up at the proxy). nginx / nginx-ingress
    // buffers proxied responses by default and honors `X-Accel-Buffering: no` to
    // disable it per-response; `no-transform` stops Cloudflare (the work
    // deployment) from compressing — and thus buffering — the stream, and
    // `no-cache` keeps it fresh.
    let headers = resp.headers_mut();
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    resp
}

/// `POST /runs/{id}/cancel` — stop a run: abort its in-flight task (if this
/// process owns it) and mark the run + its in-flight nodes cancelled.
///
/// Works on a queued run too, which owns no task — the `live` lookup simply
/// misses and the row flips straight to cancelled.
pub async fn cancel_run(
    Extension(state): Extension<Arc<RunsState>>,
    headers: axum::http::HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    // Abort the live task and drop its broadcast channel, if we own it. Aborting
    // unwinds the task — its worktree guard is dropped and cleaned up.
    if let Some(run) = state.live.lock().await.remove(&id) {
        run.abort.abort();
    }
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    match store.cancel_run(&id).await {
        Ok(true) => {
            // Whoever cancelled it knows; everyone else following it is told.
            let (canceller, _) = super::accounts::caller_trigger(&state, &headers).await;
            super::notifications::run_ended(&state, &id, canceller);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => err(
            StatusCode::CONFLICT,
            format!("run `{id}` is neither running nor queued (already finished or unknown)"),
        ),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// `DELETE /runs/{id}` — remove a run and its node rows from the list. Aborts a
/// live task first so deleting a still-running run leaves nothing orphaned.
pub async fn delete_run(
    Extension(state): Extension<Arc<RunsState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Some(run) = state.live.lock().await.remove(&id) {
        run.abort.abort();
    }
    let store = match state.store().await {
        Ok(s) => s,
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, e),
    };
    match store.delete_run(&id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => err(StatusCode::NOT_FOUND, format!("run `{id}` not found")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A facts or improvements review is the harness's own two-step run. It
    /// starts at once rather than queueing behind an hour-long task; anything
    /// a person starts still waits its turn.
    #[test]
    fn only_the_harness_own_runs_skip_the_queue() {
        for name in harness_runner::INTERNAL_WORKFLOWS {
            let wf = parse_workflow(harness_runner::default_workflow(name).unwrap()).unwrap();
            assert!(skips_queue(&wf), "{name} should skip the queue");
        }
        let task = parse_workflow(
            harness_runner::default_workflow(harness_runner::DEFAULT_WORKFLOW).unwrap(),
        )
        .unwrap();
        assert!(!skips_queue(&task));
    }

    fn request(source: Option<&str>) -> CreateRunRequest {
        CreateRunRequest {
            inputs: Default::default(),
            triggered_by: source.map(|_| "user-1".to_string()),
            trigger_source: source.map(str::to_string),
            trigger_actor: source.map(|_| "Learned facts".to_string()),
            trigger_id: None,
            workflow: "learn-facts".into(),
            title: Some("Learn facts".into()),
            description: "review".into(),
            args: String::new(),
            issue_id: None,
            real: true,
            base_branch: None,
            project: Some("p".into()),
            swap_from: None,
            swap_to: None,
            ab_pair_id: None,
            ab_arm: None,
            ab_label: None,
        }
    }

    /// The facts review stalled on exactly this: parked, then read back with
    /// no `trigger_source`, then refused as an internal workflow started by
    /// hand. What the server parked comes back whole.
    #[test]
    fn a_queued_request_keeps_who_started_it_and_how() {
        let parked = serde_json::to_value(request(Some("facts"))).unwrap();
        let back = parked_request(parked).unwrap();
        assert_eq!(back.trigger_source.as_deref(), Some("facts"));
        assert_eq!(back.trigger_actor.as_deref(), Some("Learned facts"));
        assert_eq!(back.triggered_by.as_deref(), Some("user-1"));
        assert_eq!(back.workflow, "learn-facts");
        assert_eq!(back.project.as_deref(), Some("p"));
    }

    /// The restore is for the parked row only: a request body from a caller
    /// still cannot say it came from the facts machinery.
    #[test]
    fn a_request_body_still_cannot_set_its_trigger() {
        let body = serde_json::to_value(request(Some("facts"))).unwrap();
        let from_caller: CreateRunRequest = serde_json::from_value(body).unwrap();
        assert_eq!(from_caller.trigger_source, None);
        assert_eq!(from_caller.triggered_by, None);
        let unset = parked_request(serde_json::to_value(request(None)).unwrap()).unwrap();
        assert_eq!(unset.trigger_source, None);
    }

    /// Under the trigger system a trigger's **Max simultaneous tasks** is what
    /// holds a run back: ECOM-854 waited in Changes requested behind a running
    /// revision, and nothing showed it. The limit comes from the enabled
    /// triggers that start that workflow in that project, and nothing else.
    #[test]
    fn a_workflows_limit_is_its_enabled_triggers() {
        let trigger = |project: &str, workflow: &str, max: i32, enabled: bool| {
            harness_persist::LinearSource {
                project: project.into(),
                workflow: workflow.into(),
                team_id: "t".into(),
                team_name: "Team".into(),
                source_state_id: "s".into(),
                failed_label: None,
                in_progress_state_id: None,
                review_state_id: None,
                ready_state_id: None,
                piece_ready_state_id: None,
                epic_review_state_id: None,
                base_branch: None,
                poll_interval_secs: 60,
                max_concurrent_runs: max,
                max_attempts: 1,
                enabled,
                live: true,
                linear_project_id: None,
                linear_project_name: None,
                trigger_label: None,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }
        };
        let triggers = [
            trigger("ecom", "revise-task", 1, true),
            trigger("ecom", "ecom-task", 1, true),
            trigger("erp", "revise-task", 3, true),
            trigger("ecom", "revise-task", 5, false),
        ];
        assert_eq!(trigger_limit(&triggers, "ecom", "revise-task"), Some(1));
        assert_eq!(trigger_limit(&triggers, "erp", "revise-task"), Some(3));
        assert_eq!(trigger_limit(&triggers, "ecom", "review-pr"), None);

        // Two enabled triggers on one workflow: each allows its own, so the
        // larger one decides.
        let two = [
            trigger("ecom", "revise-task", 1, true),
            trigger("ecom", "revise-task", 2, true),
        ];
        assert_eq!(trigger_limit(&two, "ecom", "revise-task"), Some(2));

        // At the limit, the next one waits; a stored 0 still allows one.
        assert!(super::super::linear_agent::at_capacity(1, 1));
        assert!(!super::super::linear_agent::at_capacity(0, 0));
    }

    #[test]
    fn the_run_limit_counts_what_is_about_to_start_too() {
        // One slot left, one run wanted: fits exactly.
        assert!(fits_under_limit(1, 1, 2));
        // One slot left, an A/B pair wanted: both arms or neither.
        assert!(!fits_under_limit(1, 2, 2));
        assert!(fits_under_limit(0, 2, 2));
        // At the limit, nothing more starts. This is the case that had three
        // multi-repo runs saturating a 12-core host.
        assert!(!fits_under_limit(2, 1, 2));
        assert!(!fits_under_limit(3, 1, 2));
        // An idle instance always admits.
        assert!(fits_under_limit(0, 1, 1));
    }

    #[test]
    fn a_zero_or_junk_run_limit_is_not_configured() {
        assert_eq!(parse_run_limit("4"), Some(4));
        assert_eq!(parse_run_limit("  3 "), Some(3));
        // Zero would stop the harness doing anything at all; treat it as unset
        // and fall through to the next source rather than bricking the install.
        assert_eq!(parse_run_limit("0"), None);
        assert_eq!(parse_run_limit(""), None);
        assert_eq!(parse_run_limit("lots"), None);
        assert_eq!(parse_run_limit("-1"), None);
    }

    #[test]
    fn find_pr_url_extracts_and_trims() {
        // Plain URL in a sentence — trailing punctuation stripped.
        assert_eq!(
            find_pr_url_in("Opened https://github.com/o/r/pull/42 for review."),
            Some("https://github.com/o/r/pull/42".to_string())
        );
        // Markdown-wrapped link.
        assert_eq!(
            find_pr_url_in("PR: (https://github.com/acme/app/pull/7)"),
            Some("https://github.com/acme/app/pull/7".to_string())
        );
        // No PR link → None.
        assert_eq!(find_pr_url_in("validation passed; no PR yet"), None);
        // A plain repo/commit URL is not a PR.
        assert_eq!(
            find_pr_url_in("see https://github.com/o/r/commit/abc"),
            None
        );
    }

    #[test]
    fn ab_swap_replaces_every_kimi_occurrence_and_leaves_others() {
        // Real bundled workflow: kimi as the default + many node pins + a loop
        // body, with gpt-6.3-astra and sonnet pinned on specialist review steps.
        let yaml = harness_runner::default_workflow("revise-task").expect("bundled revise-task");
        let mut wf = parse_workflow(yaml).expect("revise-task parses");

        let before = workflow_model_pairs(&wf);
        let has =
            |ps: &[ModelRef], p: &str, m: &str| ps.iter().any(|r| r.provider == p && r.model == m);
        assert!(
            has(&before, "pi", "kimi-code/kimi-for-coding"),
            "kimi present"
        );
        assert!(
            has(&before, "pi", "openai-codex/gpt-6.3-astra"),
            "gpt-6.3-astra present"
        );
        assert!(has(&before, "claude", "sonnet"), "sonnet present");

        apply_model_swap(
            &mut wf,
            &ModelRef {
                provider: "pi".into(),
                model: "kimi-code/kimi-for-coding".into(),
            },
            &ModelRef {
                provider: "cursor".into(),
                model: "composer-2.5".into(),
            },
        );

        let after = workflow_model_pairs(&wf);
        // Every kimi occurrence — default, node pins, AND the loop body — is gone.
        assert!(
            !has(&after, "pi", "kimi-code/kimi-for-coding"),
            "all kimi (incl. loop body) swapped out"
        );
        assert!(
            has(&after, "cursor", "composer-2.5"),
            "challenger swapped in"
        );
        // Specialist review steps pinned to other models are untouched.
        assert!(
            has(&after, "pi", "openai-codex/gpt-6.3-astra"),
            "gpt-6.3-astra unchanged"
        );
        assert!(has(&after, "claude", "sonnet"), "sonnet unchanged");
    }

    #[test]
    fn summary_window_start_uses_visible_utc_calendar_days() {
        let now = DateTime::parse_from_rfc3339("2026-06-08T15:30:00Z")
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(
            summary_window_start(now, 14),
            DateTime::parse_from_rfc3339("2026-05-26T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            summary_window_start(now, 1),
            DateTime::parse_from_rfc3339("2026-06-08T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            summary_window_start(now, 0),
            DateTime::parse_from_rfc3339("2026-06-08T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
    }

    #[test]
    fn dir_size_sums_regular_files_skips_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(&a, "hello").unwrap();
        std::fs::write(sub.join("b.txt"), "world").unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&a, &link).unwrap();
        }
        assert_eq!(dir_size(dir.path()), 10);
    }

    #[test]
    fn dir_size_missing_path_is_zero() {
        assert_eq!(
            dir_size(std::path::Path::new("/does/not/exist/for/sure")),
            0
        );
    }

    #[test]
    fn resolve_cap_gb_prefers_project_setting() {
        // When a positive per-project cap is set, it wins over everything.
        assert_eq!(resolve_cap_gb(Some(42)), 42);
    }

    #[test]
    fn resolve_cap_gb_falls_back_to_env_then_default() {
        assert_eq!(resolve_cap_gb_with_env(None, Some("25")), 25);
        assert_eq!(resolve_cap_gb_with_env(Some(0), Some("25")), 25);
        assert_eq!(resolve_cap_gb_with_env(Some(-5), Some("25")), 25);
        assert_eq!(resolve_cap_gb_with_env(None, None), CACHE_CAP_GB_DEFAULT);
        assert_eq!(
            resolve_cap_gb_with_env(None, Some("invalid")),
            CACHE_CAP_GB_DEFAULT
        );
    }

    #[test]
    fn resolve_cap_gb_allows_env_zero_to_disable_sweeping() {
        assert_eq!(resolve_cap_gb_with_env(None, Some("0")), 0);
    }

    #[test]
    fn read_declared_artifact_reads_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-artifact.txt");
        std::fs::write(&path, "hello artifact").unwrap();
        assert_eq!(
            read_declared_artifact(dir.path(), "test-artifact.txt"),
            Some("hello artifact".into())
        );
    }
    #[test]
    fn read_declared_artifact_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_declared_artifact(dir.path(), "../etc/passwd"), None);
        assert_eq!(read_declared_artifact(dir.path(), "/etc/passwd"), None);
    }
    #[test]
    fn read_declared_artifact_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_declared_artifact(dir.path(), "does-not-exist.md"),
            None
        );
    }
    #[test]
    fn read_declared_artifact_rejects_empty_string() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_declared_artifact(dir.path(), ""), None);
    }
    #[test]
    fn read_declared_artifact_truncates_on_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        // 3-byte UTF-8 character repeated; truncating at ARTIFACT_MAX_BYTES
        // lands inside a character and must snap to the previous boundary.
        let content = "€".repeat(ARTIFACT_MAX_BYTES / 2 + 1);
        let path = dir.path().join("big-artifact.txt");
        std::fs::write(&path, &content).unwrap();
        let result = read_declared_artifact(dir.path(), "big-artifact.txt").unwrap();
        assert!(result.starts_with("€"));
        assert!(result.contains("[truncated: "));
        assert!(result.contains(" bytes total]"));
    }

    #[test]
    fn sweep_cargo_cache_noop_under_cap() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), vec![0u8; 1024]).unwrap();
        // Cap far above contents → no action, file intact.
        assert!(
            sweep_cargo_cache(dir.path(), 10 * 1024 * 1024, 8 * 1024 * 1024, 0)
                .unwrap()
                .is_none()
        );
        assert!(dir.path().join("a").exists());
    }

    #[test]
    fn sweep_cargo_cache_evicts_down_to_target() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(dir.path().join(format!("f{i}")), vec![0u8; 1024 * 1024]).unwrap();
        }
        // 10 MiB total; cap 5 MiB, target 4 MiB, floor 0 (protect nothing).
        let (before, after) = sweep_cargo_cache(dir.path(), 5 * 1024 * 1024, 4 * 1024 * 1024, 0)
            .unwrap()
            .expect("acts when over cap");
        assert!(before >= 10 * 1024 * 1024);
        assert!(after <= 4 * 1024 * 1024, "after={after}");
    }

    #[test]
    fn sweep_cargo_cache_safety_floor_protects_fresh() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..10 {
            std::fs::write(dir.path().join(format!("f{i}")), vec![0u8; 1024 * 1024]).unwrap();
        }
        // Over cap, but a 1h floor protects the just-written (fresh) files →
        // nothing is deleted.
        let (_before, after) =
            sweep_cargo_cache(dir.path(), 5 * 1024 * 1024, 4 * 1024 * 1024, 3600)
                .unwrap()
                .expect("acts (over cap) but protects fresh files");
        assert!(
            after >= 10 * 1024 * 1024,
            "fresh files must be protected, after={after}"
        );
    }
    #[test]
    fn public_url_trims_trailing_slashes() {
        let reg = Arc::new(AgentRegistry::new("claude"));
        let state = RunsState::new(
            None,
            reg,
            std::path::PathBuf::from("/tmp"),
            None,
            Some("https://example.com/".to_string()),
        );
        assert_eq!(state.public_url(), Some("https://example.com".to_string()));
    }

    #[test]
    fn public_url_trims_all_trailing_slashes() {
        let reg = Arc::new(AgentRegistry::new("claude"));
        let state = RunsState::new(
            None,
            reg,
            std::path::PathBuf::from("/tmp"),
            None,
            Some("https://example.com///".to_string()),
        );
        assert_eq!(state.public_url(), Some("https://example.com".to_string()));
    }

    #[test]
    fn public_url_rejects_whitespace_only() {
        let reg = Arc::new(AgentRegistry::new("claude"));
        let state = RunsState::new(
            None,
            reg,
            std::path::PathBuf::from("/tmp"),
            None,
            Some("   ".to_string()),
        );
        assert_eq!(state.public_url(), None);
    }

    #[test]
    fn public_url_rejects_empty_string() {
        let reg = Arc::new(AgentRegistry::new("claude"));
        let state = RunsState::new(
            None,
            reg,
            std::path::PathBuf::from("/tmp"),
            None,
            Some("".to_string()),
        );
        assert_eq!(state.public_url(), None);
    }

    #[test]
    fn public_url_none_when_input_none() {
        let reg = Arc::new(AgentRegistry::new("claude"));
        let state = RunsState::new(None, reg, std::path::PathBuf::from("/tmp"), None, None);
        assert_eq!(state.public_url(), None);
    }

    fn repo(
        folder: &str,
        url: &str,
        base: &str,
        role: Option<&str>,
    ) -> harness_persist::ProjectRepo {
        harness_persist::ProjectRepo {
            folder: folder.to_string(),
            url: url.to_string(),
            base_branch: base.to_string(),
            role: role.map(str::to_string),
        }
    }

    /// Listing the project's own Git URL names the primary's folder rather than
    /// adding a second checkout of it — which is what produced three checkouts
    /// of two repos, a doubled `pnpm install`, and two folders racing to push
    /// the same `run/<id>` branch.
    #[test]
    fn listing_the_primary_repo_names_its_folder_instead_of_duplicating_it() {
        let layout = super::plan_layout(
            "https://github.com/me/frontend-monorepo.git",
            "main",
            &[
                repo(
                    "frontend",
                    "https://github.com/me/frontend-monorepo.git",
                    "main",
                    Some("frontend"),
                ),
                repo(
                    "backend",
                    "https://github.com/me/webapi-dotnet.git",
                    "develop",
                    Some("backend"),
                ),
            ],
        );
        let folders: Vec<&str> = layout.iter().map(|r| r.folder.as_str()).collect();
        assert_eq!(folders, ["frontend", "backend"], "no third checkout");
        assert_eq!(layout[0].role.as_deref(), Some("frontend"));
        assert_eq!(
            layout[1].base_branch, "develop",
            "a linked repo keeps its base"
        );
    }

    /// The URL forms differ all the time — the UI stores what was pasted.
    #[test]
    fn the_primary_is_recognised_across_url_forms() {
        for listed in [
            "git@github.com:me/frontend-monorepo.git",
            "https://github.com/me/frontend-monorepo",
            "https://github.com/me/Frontend-Monorepo.git/",
        ] {
            let layout = super::plan_layout(
                "https://github.com/me/frontend-monorepo.git",
                "main",
                &[repo("frontend", listed, "main", None)],
            );
            assert_eq!(layout.len(), 1, "`{listed}` should be the primary");
            assert_eq!(layout[0].folder, "frontend");
            // The canonical URL is kept, not whatever form the row used.
            assert_eq!(layout[0].url, "https://github.com/me/frontend-monorepo.git");
            assert_eq!(layout[0].role.as_deref(), Some("primary"));
        }
    }

    /// An epic run is triggered with `epic/<ID>` as its base. If the listed row's
    /// configured branch won, every piece would build off `main` and the epic
    /// would come apart with nothing to show why.
    #[test]
    fn the_runs_base_branch_wins_for_the_primary() {
        let layout = super::plan_layout(
            "https://github.com/me/frontend-monorepo.git",
            "epic/ECOM-42",
            &[repo(
                "frontend",
                "https://github.com/me/frontend-monorepo.git",
                "main",
                None,
            )],
        );
        assert_eq!(layout[0].base_branch, "epic/ECOM-42");
    }

    /// Unchanged behaviour for a config that names only the other repos.
    #[test]
    fn an_unlisted_primary_still_gets_a_folder_from_its_url() {
        let layout = super::plan_layout(
            "https://github.com/me/frontend-monorepo.git",
            "main",
            &[repo(
                "backend",
                "https://github.com/me/webapi-dotnet.git",
                "develop",
                None,
            )],
        );
        let folders: Vec<&str> = layout.iter().map(|r| r.folder.as_str()).collect();
        assert_eq!(folders, ["frontend-monorepo", "backend"]);
        assert_eq!(layout[0].role.as_deref(), Some("primary"));
    }

    #[test]
    fn repo_basename_strips_git_and_path() {
        assert_eq!(
            super::repo_basename("https://github.com/me/storefront.git"),
            "storefront"
        );
        assert_eq!(
            super::repo_basename("https://github.com/me/orders-api"),
            "orders-api"
        );
        assert_eq!(super::repo_basename("git@github.com:me/app.git"), "app");
        assert_eq!(super::repo_basename("https://x/y/"), "y");
    }

    #[test]
    fn valid_folder_accepts_simple_names_only() {
        assert!(super::valid_folder("frontend"));
        assert!(super::valid_folder("orders-api"));
        assert!(super::valid_folder("app_2"));
        assert!(!super::valid_folder(""));
        assert!(!super::valid_folder("."));
        assert!(!super::valid_folder(".."));
        assert!(!super::valid_folder("a/b"));
        assert!(!super::valid_folder("../escape"));
    }
}
