//! Workflow **authoring** core — the shared logic behind the Phase 4.5 visual
//! editor and the Phase 4.6 MCP server, so both front-ends behave identically.
//!
//! It does four things, all over the same [`harness_dag`] model the executor
//! uses: **list** workflows (bundled + project), **get** one's source, **validate**
//! a candidate YAML (via [`harness_dag::parse_workflow`], surfacing cycle/dep/body
//! errors), **save** it to the project, and expose a **catalog** of building
//! blocks (node kinds, provider/model hints, available commands) so an editor or
//! an AI knows what it may use.
//!
//! Resolution is project-first, matching [`crate::defaults`]: a project's
//! `.harness/workflows/<name>.yaml` shadows a bundled default of the same name.

use std::path::Path;
use std::sync::LazyLock;

use harness_dag::{parse_workflow, NodeKind, Workflow};
use serde::{Deserialize, Serialize};

use crate::defaults;
use crate::models;

/// Where a workflow or command came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Compiled into the binary.
    Bundled,
    /// A file under the project's `.harness/`.
    Project,
}

/// A workflow as it appears in a listing.
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowSummary {
    pub name: String,
    pub source: Source,
    pub description: Option<String>,
    pub node_count: usize,
    /// This project workflow is shadowing a bundled one of the same name.
    ///
    /// Saving an edit to a built-in writes a project file at the same name,
    /// and resolution prefers it — so the bundled entry disappears from the
    /// listing entirely and what remains is indistinguishable from a workflow
    /// somebody wrote from scratch. Without this the list cannot say that a
    /// built-in has been replaced, only that a custom workflow happens to share
    /// its name.
    ///
    /// False on a bundled row: it *is* the default rather than overriding one.
    pub overrides_bundled: bool,
    /// Optional UI surfaces (left-nav entry, report tab) the workflow declares;
    /// lets the web render nav/report generically instead of hard-coding names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui: Option<harness_dag::WorkflowUi>,
    /// Improvement suggestions, when the workflow opts in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub improvements: Option<harness_dag::ImprovementsConfig>,
    /// The values a run of it is started with, by name; what the start form
    /// asks for.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub inputs: std::collections::BTreeMap<String, harness_dag::WorkflowInput>,
}

/// A workflow's editable source.
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowSource {
    pub name: String,
    pub source: Source,
    pub yaml: String,
    /// Whether a bundled default of this name exists — i.e. this workflow can be
    /// "reset to default" (true for bundled workflows and their project
    /// overrides; false for purely custom workflows).
    pub has_bundled_default: bool,
}

/// A node, distilled for quick feedback in the editor (id + kind + edges).
#[derive(Debug, Clone, Serialize)]
pub struct NodeSummary {
    pub id: String,
    pub kind: String,
    pub depends_on: Vec<String>,
}

/// The result of validating a candidate workflow YAML.
#[derive(Debug, Clone, Serialize)]
pub struct ValidationResult {
    pub valid: bool,
    /// The first structural error (cycle, unknown dep, bad/duplicate body, …).
    pub error: Option<String>,
    /// Node summaries when valid (empty otherwise) — drives the canvas preview.
    pub nodes: Vec<NodeSummary>,
    /// Things that will not stop a run but will not do what they say, such as
    /// effort on an agent that ignores it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// A request to validate or save a workflow.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowYaml {
    pub yaml: String,
}

/// A request to save a named workflow.
#[derive(Debug, Clone, Deserialize)]
pub struct SaveWorkflow {
    pub name: String,
    pub yaml: String,
}

/// One palette building block.
#[derive(Debug, Clone, Serialize)]
pub struct NodeKindInfo {
    /// The YAML body key (`prompt`/`bash`/`command`/`loop`/`script`).
    pub kind: &'static str,
    /// Friendly palette label.
    pub label: &'static str,
    pub description: &'static str,
    /// Whether the body is executed by an AI provider (vs deterministic).
    pub ai: bool,
}

/// Provider + suggested models (hints; any model string is accepted).
#[derive(Debug, Clone, Serialize)]
pub struct ProviderInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub models: Vec<&'static str>,
    /// Models the installed CLI is too old for. Listed rather than dropped so
    /// the editor can say which update unlocks them; never in `models`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<UnavailableModel>,
    /// The agent's CLI takes an effort level. The editor hides the Effort
    /// field when it does not, rather than offering a setting that is ignored.
    pub takes_effort: bool,
}

/// A model held back because the installed CLI predates it.
#[derive(Debug, Clone, Serialize)]
pub struct UnavailableModel {
    pub id: &'static str,
    /// The oldest CLI version that knows the model.
    pub min_cli: &'static str,
    /// The version installed now.
    pub installed: String,
}

/// The installed version of each provider's CLI, keyed by provider id (`pi`,
/// not `omp`). A provider missing from the map is not held to any minimum:
/// a model is only held back when its CLI is known to be too old.
pub type InstalledClis = std::collections::HashMap<String, String>;

/// Which agent CLIs have a credential connected right now. Drives the catalog's
/// credential-gated model lists: a CLI's models are only offered once its
/// credential is present, and the omp (`pi`) list reflects which omp backends
/// (ChatGPT / Kimi) are authenticated.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConnectedCreds {
    /// ChatGPT — omp's `openai-codex` backend.
    pub codex: bool,
    /// "Kimi-for-Coding" — omp's `kimi-code`.
    pub kimi: bool,
    /// Claude Code.
    pub claude: bool,
    /// Cursor CLI (`cursor-agent`) — `CURSOR_API_KEY` connected.
    pub cursor: bool,
}

/// The selectable CLIs and their models, gated on which credentials are
/// connected. A subscription CLI is shown only once its credential is present
/// (no point offering a CLI that can't run); Anthropic API stays listed as the
/// always-available direct-key fallback.
fn build_providers(creds: ConnectedCreds, installed: &InstalledClis) -> Vec<ProviderInfo> {
    // Which CLIs to offer, and under what label. The models come from
    // `models::MODELS` — one table, so adding a model is a row there rather
    // than an edit here *and* a matching one in the price table.
    //
    // A subscription CLI is shown only once its credential is present (no point
    // offering one that cannot run); Anthropic API stays listed as the
    // always-available direct-key fallback.
    let offered: &[(&str, &str, bool)] = &[
        ("claude", "Claude Code", creds.claude),
        // omp reaches ChatGPT and Kimi, so it is shown when either is
        // authenticated — and lists only the backends that are.
        ("pi", "Pi", creds.codex || creds.kimi),
        ("cursor", "Cursor", creds.cursor),
        ("anthropic-api", "Anthropic API", true),
    ];

    offered
        .iter()
        .filter(|(_, _, connected)| *connected)
        .map(|(id, label, _)| {
            let mut models = Vec::new();
            let mut unavailable = Vec::new();
            for row in models::model_rows(id) {
                // omp's list depends on which of its backends is connected:
                // offering a Kimi model with no Kimi credential is a node that
                // cannot run.
                if *id == "pi"
                    && !((row.id.starts_with("kimi-code/") && creds.kimi)
                        || (row.id.starts_with("openai-codex/") && creds.codex))
                {
                    continue;
                }
                match (row.min_cli, installed.get(*id)) {
                    (Some(min), Some(have)) if !models::meets_min_cli(have, min) => unavailable
                        .push(UnavailableModel {
                            id: row.id,
                            min_cli: min,
                            installed: have.clone(),
                        }),
                    _ => models.push(row.id),
                }
            }
            ProviderInfo {
                id,
                label,
                models,
                unavailable,
                takes_effort: harness_dag::provider_takes_effort(Some(id)),
            }
        })
        .collect()
}

/// The selectable CLIs and their models for the credentials connected now —
/// the same list the editor offers, for anything else that picks an agent.
/// Holds no model back for its CLI version; see [`providers_with`].
pub fn providers(creds: ConnectedCreds) -> Vec<ProviderInfo> {
    build_providers(creds, &InstalledClis::new())
}

/// [`providers`], with each model whose `min_cli` the installed CLI does not
/// meet moved from `models` to `unavailable`.
pub fn providers_with(creds: ConnectedCreds, installed: &InstalledClis) -> Vec<ProviderInfo> {
    build_providers(creds, installed)
}

/// A command available to `command:` nodes.
#[derive(Debug, Clone, Serialize)]
pub struct CommandInfo {
    pub name: String,
    pub source: Source,
}
/// A curated, ready-to-drop node template for the editor palette. `node` is a
/// complete node spec (the same flat shape `set_node` accepts): a default `id`,
/// exactly one body, plus provider/model/category/output_format where relevant.
#[derive(Debug, Clone, Serialize)]
pub struct PrebuiltStep {
    /// Default node id (the palette key; reassigned to a fresh id on insert).
    pub id: &'static str,
    /// Friendly palette label.
    pub label: &'static str,
    pub description: &'static str,
    /// The full node spec (flat `EditorNode`/`RawNode` shape) to drop onto the canvas.
    pub node: serde_json::Value,
}

/// The building-blocks catalog an editor/AI uses to author a workflow.
#[derive(Debug, Clone, Serialize)]
pub struct Catalog {
    pub node_kinds: Vec<NodeKindInfo>,
    pub providers: Vec<ProviderInfo>,
    pub commands: Vec<CommandInfo>,
    pub context_modes: Vec<&'static str>,
    pub trigger_rules: Vec<&'static str>,
    pub prebuilt_steps: Vec<PrebuiltStep>,
}

/// The YAML body key for a node kind (mirrors the parser's discriminators).
pub fn kind_label(kind: &NodeKind) -> &'static str {
    match kind {
        NodeKind::Prompt(_) => "prompt",
        NodeKind::Bash(_) => "bash",
        NodeKind::Command(_) => "command",
        NodeKind::Script { .. } => "script",
        NodeKind::Loop(_) => "loop",
        NodeKind::Approval(_) => "approval",
        NodeKind::Cancel(_) => "cancel",
        NodeKind::Linear(_) => "linear",
        NodeKind::Route(_) => "route",
        NodeKind::Grafana(_) => "grafana",
        NodeKind::Sentry(_) => "sentry",
    }
}

fn summarize(wf: &Workflow) -> Vec<NodeSummary> {
    wf.nodes
        .iter()
        .map(|n| NodeSummary {
            id: n.id.clone(),
            kind: kind_label(&n.kind).to_string(),
            depends_on: n.depends_on.clone(),
        })
        .collect()
}

/// Parse + validate a candidate workflow YAML, returning structural errors
/// (cycle, unknown dependency, zero/multiple bodies, duplicate id) rather than
/// throwing — the build→validate→fix loop for the editor and MCP server.
pub fn validate_workflow(yaml: &str) -> ValidationResult {
    match parse_workflow(yaml) {
        Ok(wf) => {
            // parse_workflow checks bodies + dependency references; also run the
            // cycle check so the editor catches a bad edge before save/run.
            if let Err(e) = harness_dag::topological_layers(&wf) {
                return ValidationResult {
                    valid: false,
                    error: Some(e.to_string()),
                    nodes: Vec::new(),
                    warnings: Vec::new(),
                };
            }
            if let Err(e) = check_mcp(&wf) {
                return ValidationResult {
                    valid: false,
                    error: Some(e),
                    nodes: Vec::new(),
                    warnings: Vec::new(),
                };
            }
            ValidationResult {
                valid: true,
                error: None,
                nodes: summarize(&wf),
                warnings: ignored_effort_warnings(&wf),
            }
        }
        Err(e) => ValidationResult {
            valid: false,
            error: Some(e.to_string()),
            nodes: Vec::new(),
            warnings: Vec::new(),
        },
    }
}

/// A warning for each step that sets `effort` on an agent that ignores it
/// (cursor-agent, the direct Anthropic API). Not an error: the step runs, at
/// the agent's default — which is the surprise worth saying out loud.
fn ignored_effort_warnings(wf: &Workflow) -> Vec<String> {
    wf.nodes
        .iter()
        .filter(|n| n.effort.is_some() && n.kind.is_ai())
        .filter_map(|n| {
            let provider = match &n.kind {
                NodeKind::Loop(cfg) => cfg.provider.as_deref(),
                _ => None,
            }
            .or(n.provider.as_deref())
            .or(wf.provider.as_deref());
            (!harness_dag::provider_takes_effort(provider)).then(|| {
                format!(
                    "step `{}` sets effort `{}`, but `{}` has no effort setting; it runs at the agent's default",
                    n.id,
                    n.effort.as_deref().unwrap_or_default(),
                    provider.unwrap_or_default()
                )
            })
        })
        .collect()
}

/// List workflows available to a project: bundled defaults plus any under
/// `<project_root>/.harness/workflows/*.yaml`. A project workflow shadows a
/// bundled one of the same name (reported as `Project`).
pub fn list_workflows(project_root: &Path) -> Vec<WorkflowSummary> {
    let mut out: Vec<WorkflowSummary> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let dir = project_root.join(".harness").join("workflows");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(yaml) = std::fs::read_to_string(&path) {
                if let Ok(wf) = parse_workflow(&yaml) {
                    seen.insert(stem.to_string());
                    // The harness's own machinery: never offered to a person.
                    if wf.internal {
                        continue;
                    }
                    out.push(WorkflowSummary {
                        name: stem.to_string(),
                        source: Source::Project,
                        overrides_bundled: defaults::default_workflow(stem).is_some(),
                        description: wf.description.clone(),
                        node_count: wf.nodes.len(),
                        ui: wf.ui.clone(),
                        improvements: wf.improvements.clone(),
                        inputs: wf.inputs.clone(),
                    });
                }
            }
        }
    }

    for name in defaults::list_default_workflows() {
        if seen.contains(name) {
            continue; // shadowed by a project workflow
        }
        if let Some(yaml) = defaults::default_workflow(name) {
            if let Ok(wf) = parse_workflow(yaml) {
                if wf.internal {
                    continue;
                }
                out.push(WorkflowSummary {
                    name: name.to_string(),
                    source: Source::Bundled,
                    overrides_bundled: false,
                    description: wf.description.clone(),
                    node_count: wf.nodes.len(),
                    ui: wf.ui.clone(),
                    improvements: wf.improvements.clone(),
                    inputs: wf.inputs.clone(),
                });
            }
        }
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Fetch a workflow's editable source by name (project shadows bundled).
pub fn get_workflow(project_root: &Path, name: &str) -> Result<WorkflowSource, String> {
    let project_file = project_root
        .join(".harness")
        .join("workflows")
        .join(format!("{name}.yaml"));
    if project_file.is_file() {
        let yaml = std::fs::read_to_string(&project_file)
            .map_err(|e| format!("failed to read workflow {name}: {e}"))?;
        return Ok(WorkflowSource {
            name: name.to_string(),
            source: Source::Project,
            yaml,
            has_bundled_default: defaults::default_workflow(name).is_some(),
        });
    }
    if let Some(yaml) = defaults::default_workflow(name) {
        return Ok(WorkflowSource {
            name: name.to_string(),
            source: Source::Bundled,
            yaml: yaml.to_string(),
            has_bundled_default: true,
        });
    }
    Err(format!("workflow `{name}` not found"))
}

/// Delete a project's workflow override (`.harness/workflows/<name>.yaml`) so a
/// bundled workflow reverts to its built-in default. Never touches bundled
/// defaults; returns whether a project file was actually removed.
///
/// The file is moved to the bin rather than removed (see [`list_trash`]), so a
/// workflow deleted by mistake can be restored for [`TRASH_RETENTION_DAYS`].
/// Workflows live only on the server's disk, so a delete with no bin left
/// nothing to restore from — which is how a team's main pipeline was lost.
pub fn delete_project_workflow(project_root: &Path, name: &str) -> Result<bool, String> {
    delete_project_workflow_at(project_root, name, unix_now())
}

fn delete_project_workflow_at(project_root: &Path, name: &str, now: i64) -> Result<bool, String> {
    if !is_safe_name(name) {
        return Err(format!("invalid workflow name `{name}`"));
    }
    let path = workflows_dir(project_root).join(format!("{name}.yaml"));
    if !path.is_file() {
        return Ok(false);
    }
    let bin = trash_dir(project_root);
    std::fs::create_dir_all(&bin)
        .map_err(|e| format!("failed to create {}: {e}", bin.display()))?;
    // Deleting the same name twice in one second would otherwise overwrite the
    // first copy in the bin; step the stamp forward until the slot is free.
    let mut stamp = now;
    while bin
        .join(format!("{name}{TRASH_SEPARATOR}{stamp}.yaml"))
        .exists()
    {
        stamp += 1;
    }
    let dest = bin.join(format!("{name}{TRASH_SEPARATOR}{stamp}.yaml"));
    std::fs::rename(&path, &dest)
        .map_err(|e| format!("failed to move {} to the bin: {e}", path.display()))?;
    purge_trash_at(project_root, now);
    Ok(true)
}

// ── The bin ──────────────────────────────────────────────────────────────────

/// How long a deleted workflow stays restorable.
pub const TRASH_RETENTION_DAYS: i64 = 14;

/// Between a workflow's name and its deletion time in a bin file name. Not a
/// character [`is_safe_name`] allows, so the split is never ambiguous.
const TRASH_SEPARATOR: char = '~';

/// A deleted workflow waiting in the bin.
#[derive(Debug, Clone, Serialize)]
pub struct TrashedWorkflow {
    /// What [`restore_workflow`] takes. Unique even when one name was deleted
    /// more than once.
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub node_count: usize,
    /// Unix seconds.
    pub deleted_at: i64,
    /// Unix seconds; after this it is cleared out.
    pub expires_at: i64,
}

fn workflows_dir(project_root: &Path) -> std::path::PathBuf {
    project_root.join(".harness").join("workflows")
}

/// Inside the workflows directory, under a name the listing skips: it reads
/// only `*.yaml` files, never directories.
fn trash_dir(project_root: &Path) -> std::path::PathBuf {
    workflows_dir(project_root).join(".trash")
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `(name, deleted_at)` out of a bin file's stem, or `None` for anything that
/// is not one.
fn parse_trash_id(id: &str) -> Option<(&str, i64)> {
    let (name, stamp) = id.rsplit_once(TRASH_SEPARATOR)?;
    let stamp = stamp.parse().ok()?;
    is_safe_name(name).then_some((name, stamp))
}

/// What is in the bin, newest first. Anything past its retention is cleared
/// out first, so what is listed is exactly what can still be restored.
pub fn list_trash(project_root: &Path) -> Vec<TrashedWorkflow> {
    list_trash_at(project_root, unix_now())
}

fn list_trash_at(project_root: &Path, now: i64) -> Vec<TrashedWorkflow> {
    purge_trash_at(project_root, now);
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(trash_dir(project_root)) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some((name, deleted_at)) = parse_trash_id(id) else {
            continue;
        };
        // A file that no longer parses is still listed: restoring it is how
        // somebody gets the text back to fix it.
        let wf = std::fs::read_to_string(&path)
            .ok()
            .and_then(|yaml| parse_workflow(&yaml).ok());
        out.push(TrashedWorkflow {
            id: id.to_string(),
            name: name.to_string(),
            description: wf.as_ref().and_then(|w| w.description.clone()),
            node_count: wf.as_ref().map_or(0, |w| w.nodes.len()),
            deleted_at,
            expires_at: deleted_at + TRASH_RETENTION_DAYS * 86_400,
        });
    }
    out.sort_by_key(|t| std::cmp::Reverse(t.deleted_at));
    out
}

/// Why a restore did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreError {
    /// No such entry: never there, already restored, or cleared out.
    NotInBin(String),
    /// A workflow of that name exists again.
    NameTaken(String),
    /// The move itself failed.
    Io(String),
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInBin(id) => write!(
                f,
                "`{id}` is not in the bin — it may have been restored already, or \
                 cleared out after {TRASH_RETENTION_DAYS} days"
            ),
            Self::NameTaken(name) => write!(
                f,
                "a workflow named `{name}` exists again; rename or delete it first, \
                 then restore this one"
            ),
            Self::Io(e) => f.write_str(e),
        }
    }
}

/// Put a deleted workflow back under its own name, and return that name.
///
/// Refuses when a workflow of that name exists again, rather than overwriting
/// it: whoever made the new one meant it, and the bin entry stays put for them
/// to decide.
pub fn restore_workflow(project_root: &Path, id: &str) -> Result<String, RestoreError> {
    let Some((name, _)) = parse_trash_id(id) else {
        return Err(RestoreError::NotInBin(id.to_string()));
    };
    let from = trash_dir(project_root).join(format!("{id}.yaml"));
    if !from.is_file() {
        return Err(RestoreError::NotInBin(id.to_string()));
    }
    let to = workflows_dir(project_root).join(format!("{name}.yaml"));
    if to.exists() {
        return Err(RestoreError::NameTaken(name.to_string()));
    }
    std::fs::rename(&from, &to)
        .map_err(|e| RestoreError::Io(format!("failed to restore `{name}`: {e}")))?;
    Ok(name.to_string())
}

/// Clear out bin entries older than [`TRASH_RETENTION_DAYS`]; returns how many
/// went. Best-effort: a file that cannot be removed now is tried again next
/// time, and never blocks the delete or listing that triggered this.
fn purge_trash_at(project_root: &Path, now: i64) -> usize {
    let cutoff = now - TRASH_RETENTION_DAYS * 86_400;
    let Ok(entries) = std::fs::read_dir(trash_dir(project_root)) else {
        return 0;
    };
    let mut cleared = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some((name, deleted_at)) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(parse_trash_id)
        else {
            continue;
        };
        if deleted_at < cutoff && std::fs::remove_file(&path).is_ok() {
            cleared.push(name.to_string());
        }
    }
    // A workflow cleared out of the bin takes its versions with it — unless
    // the name is in use again, or another deletion of it is still waiting.
    for name in &cleared {
        let live = workflows_dir(project_root)
            .join(format!("{name}.yaml"))
            .exists();
        let waiting = list_trash_ids(project_root).any(|(n, _)| n == *name);
        if !live && !waiting {
            let _ = std::fs::remove_dir_all(versions_dir(project_root, name));
        }
    }
    cleared.len()
}

/// `(name, deleted_at)` for every entry in the bin, without clearing anything.
fn list_trash_ids(project_root: &Path) -> impl Iterator<Item = (String, i64)> {
    std::fs::read_dir(trash_dir(project_root))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let stem = entry.path().file_stem()?.to_str()?.to_string();
            let (name, at) = parse_trash_id(&stem)?;
            Some((name.to_string(), at))
        })
}

/// A workflow/command name safe to use as a file stem (no traversal).
fn is_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && name != "."
        && name != ".."
}

/// Validate then save a workflow to `<project_root>/.harness/workflows/<name>.yaml`.
/// Rejects an invalid workflow (so the editor can never persist a broken DAG) and
/// unsafe names.
///
/// Saving over an existing workflow keeps what it replaces as a version (see
/// [`list_versions`]), so an edit can be rolled back.
pub fn save_workflow(project_root: &Path, name: &str, yaml: &str) -> Result<(), String> {
    save_workflow_at(project_root, name, yaml, unix_now(), false)
}

/// [`save_workflow`] with the clock passed in. `keep_current` keeps the file
/// being replaced as a version even when it was written moments ago, which a
/// restore needs: otherwise restoring right after an edit would lose that edit
/// with no way back.
fn save_workflow_at(
    project_root: &Path,
    name: &str,
    yaml: &str,
    now: i64,
    keep_current: bool,
) -> Result<(), String> {
    if !is_safe_name(name) {
        return Err(format!(
            "invalid workflow name `{name}` (use letters, digits, `-`, `_`, `.`)"
        ));
    }
    let result = validate_workflow(yaml);
    if !result.valid {
        return Err(format!(
            "refusing to save invalid workflow: {}",
            result.error.unwrap_or_else(|| "unknown error".into())
        ));
    }
    let dir = workflows_dir(project_root);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    let path = dir.join(format!("{name}.yaml"));
    keep_version(project_root, name, &path, yaml, now, keep_current)?;
    std::fs::write(&path, yaml).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok(())
}

// ── Versions ─────────────────────────────────────────────────────────────────

/// How many earlier versions are kept per workflow; the oldest go first.
pub const MAX_VERSIONS: usize = 20;

/// A file written less than this long ago is an edit in progress, not a
/// version. The MCP tools change a workflow one node per call, so without this
/// one session of building would push every real version out in minutes. What
/// is kept is the workflow as it stood before the burst of edits began.
const VERSION_SETTLE_SECS: i64 = 300;

/// An earlier version of a workflow.
#[derive(Debug, Clone, Serialize)]
pub struct WorkflowVersion {
    /// What [`get_version`] and [`restore_version`] take.
    pub id: String,
    /// When this content was saved, in unix seconds.
    pub saved_at: i64,
    pub node_count: usize,
}

/// `.harness/workflows/.versions/<name>/`, one `<saved_at>.yaml` per version.
/// A hidden directory, so the workflow listing skips it like the bin.
fn versions_dir(project_root: &Path, name: &str) -> std::path::PathBuf {
    workflows_dir(project_root).join(".versions").join(name)
}

fn modified_secs(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(secs as i64)
}

/// Copy the file at `path`, about to be replaced by `incoming`, into the
/// workflow's versions — unless there is nothing to keep (no file, or no
/// change) or it is an edit still in progress.
fn keep_version(
    project_root: &Path,
    name: &str,
    path: &Path,
    incoming: &str,
    now: i64,
    keep_current: bool,
) -> Result<(), String> {
    let Ok(current) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    if current == incoming {
        return Ok(());
    }
    let saved_at = modified_secs(path).unwrap_or(now);
    if !keep_current && now - saved_at < VERSION_SETTLE_SECS {
        return Ok(());
    }
    let dir = versions_dir(project_root, name);
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    let mut stamp = saved_at;
    while dir.join(format!("{stamp}.yaml")).exists() {
        stamp += 1;
    }
    std::fs::write(dir.join(format!("{stamp}.yaml")), current)
        .map_err(|e| format!("failed to keep the previous version of `{name}`: {e}"))?;
    // Only the newest are kept. Best-effort: a version that cannot be removed
    // now is removed on a later save, and never blocks this one.
    for old in list_versions(project_root, name)
        .unwrap_or_default()
        .into_iter()
        .skip(MAX_VERSIONS)
    {
        let _ = std::fs::remove_file(dir.join(format!("{}.yaml", old.id)));
    }
    Ok(())
}

/// A workflow's earlier versions, newest first. Empty for a workflow nobody
/// has saved over yet, and still there after the workflow is deleted, so a
/// restore from the bin brings its history back with it.
pub fn list_versions(project_root: &Path, name: &str) -> Result<Vec<WorkflowVersion>, String> {
    if !is_safe_name(name) {
        return Err(format!("invalid workflow name `{name}`"));
    }
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(versions_dir(project_root, name)) else {
        return Ok(out);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(saved_at) = id.parse::<i64>() else {
            continue;
        };
        let node_count = std::fs::read_to_string(&path)
            .ok()
            .and_then(|yaml| parse_workflow(&yaml).ok())
            .map_or(0, |w| w.nodes.len());
        out.push(WorkflowVersion {
            id: id.to_string(),
            saved_at,
            node_count,
        });
    }
    out.sort_by_key(|v| std::cmp::Reverse(v.saved_at));
    Ok(out)
}

/// One earlier version's YAML.
pub fn get_version(project_root: &Path, name: &str, id: &str) -> Result<String, String> {
    if !is_safe_name(name) || id.parse::<i64>().is_err() {
        return Err(format!("no version `{id}` of `{name}`"));
    }
    std::fs::read_to_string(versions_dir(project_root, name).join(format!("{id}.yaml")))
        .map_err(|_| format!("no version `{id}` of `{name}`"))
}

/// Make an earlier version the current one. A restore is a save, so what it
/// replaces is kept as a version first: restoring the wrong one is undone by
/// restoring again. A version that no longer validates is refused, as any
/// save would be.
pub fn restore_version(project_root: &Path, name: &str, id: &str) -> Result<(), String> {
    let yaml = get_version(project_root, name, id)?;
    save_workflow_at(project_root, name, &yaml, unix_now(), true)
}

// ── Structured (node-level) authoring ────────────────────────────────────────
//
// These let an MCP client build a workflow incrementally — one targeted change
// per call — instead of authoring raw YAML. Each operation loads the workflow,
// applies one mutation, then routes through `save_workflow` (which validates and
// rejects a broken DAG), so a bad call fails atomically without corrupting the
// file. Mutations happen on the YAML document (`serde_yaml::Value`) so the flat
// node shape the parser expects is preserved exactly.

/// Serialize a YAML document and save it (validates first via `save_workflow`).
fn save_doc(project_root: &Path, name: &str, doc: &serde_yaml::Value) -> Result<(), String> {
    let yaml = serde_yaml::to_string(doc).map_err(|e| format!("serialize workflow: {e}"))?;
    save_workflow(project_root, name, &yaml)
}

/// Parse a workflow's current YAML into a mutable document. Bundled defaults are
/// editable too — the save lands in the project, shadowing the default.
fn load_doc(project_root: &Path, name: &str) -> Result<serde_yaml::Value, String> {
    let src = get_workflow(project_root, name)?;
    serde_yaml::from_str(&src.yaml).map_err(|e| format!("parse workflow `{name}`: {e}"))
}

/// Borrow the document's `nodes:` sequence, creating it if absent.
fn nodes_mut(doc: &mut serde_yaml::Value) -> Result<&mut Vec<serde_yaml::Value>, String> {
    let map = doc
        .as_mapping_mut()
        .ok_or_else(|| "workflow is not a mapping".to_string())?;
    let key = serde_yaml::Value::from("nodes");
    if !map.contains_key(&key) {
        map.insert(key.clone(), serde_yaml::Value::Sequence(Vec::new()));
    }
    map.get_mut(&key)
        .and_then(|v| v.as_sequence_mut())
        .ok_or_else(|| "`nodes` is not a sequence".to_string())
}

fn node_id(node: &serde_yaml::Value) -> Option<&str> {
    node.get("id").and_then(|v| v.as_str())
}

/// Create a new, empty workflow in the project. Errors if one already exists
/// there (so it never clobbers — edit existing ones with the node ops).
pub fn create_workflow(
    project_root: &Path,
    name: &str,
    description: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<(), String> {
    if !is_safe_name(name) {
        return Err(format!("invalid workflow name `{name}`"));
    }
    let project_file = project_root
        .join(".harness")
        .join("workflows")
        .join(format!("{name}.yaml"));
    if project_file.is_file() {
        return Err(format!("workflow `{name}` already exists in this project"));
    }
    let mut map = serde_yaml::Mapping::new();
    map.insert("name".into(), name.into());
    for (k, v) in [
        ("description", description),
        ("provider", provider),
        ("model", model),
    ] {
        if let Some(val) = v.filter(|s| !s.is_empty()) {
            map.insert(k.into(), val.into());
        }
    }
    map.insert("nodes".into(), serde_yaml::Value::Sequence(Vec::new()));
    save_doc(project_root, name, &serde_yaml::Value::Mapping(map))
}

/// Add or replace a node (matched by `id`) from a JSON object describing it —
/// the same fields the YAML node accepts (`prompt`/`bash`/`command`/`script`/
/// `loop`/`approval`/`cancel` body, plus `depends_on`/`when`/`category`/…). The
/// save validates exactly-one-body, resolvable refs, and no cycles.
pub fn set_node(project_root: &Path, name: &str, node: serde_json::Value) -> Result<(), String> {
    let id = node
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "node must have a non-empty `id`".to_string())?
        .to_string();
    let node_yaml: serde_yaml::Value =
        serde_yaml::to_value(&node).map_err(|e| format!("convert node: {e}"))?;

    let mut doc = load_doc(project_root, name)?;
    let nodes = nodes_mut(&mut doc)?;
    match nodes.iter_mut().find(|n| node_id(n) == Some(id.as_str())) {
        Some(existing) => *existing = node_yaml,
        None => nodes.push(node_yaml),
    }
    save_doc(project_root, name, &doc)
}

/// Check a node saved as a reusable step, and return it ready to store.
///
/// Its wiring is dropped (`depends_on`, `when`, `group`): those name nodes and
/// a group of the workflow it came from, and are set again wherever it is
/// inserted. The rest
/// must be a valid node — exactly one body, a script's runtime, known `mcp:`
/// servers. A `$other.output` reference in its body is allowed: it is how a
/// step reads its input, and is resolved once the step is wired up.
pub fn validate_step(node: serde_json::Value) -> Result<serde_json::Value, String> {
    let mut node = node;
    let obj = node
        .as_object_mut()
        .ok_or_else(|| "a step must be a node object".to_string())?;
    obj.remove("depends_on");
    obj.remove("when");
    // A group is the workflow's too: its name means nothing elsewhere.
    obj.remove("group");
    let id_ok = obj
        .get("id")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !id_ok {
        return Err("node must have a non-empty `id`".to_string());
    }
    let doc = serde_json::json!({ "name": "saved-step", "nodes": [node.clone()] });
    let yaml = serde_yaml::to_string(&doc).map_err(|e| format!("convert node: {e}"))?;
    match parse_workflow(&yaml) {
        Ok(wf) => {
            check_mcp(&wf)?;
            Ok(node)
        }
        Err(harness_dag::DagError::UnknownNodeReference { .. }) => Ok(node),
        Err(e) => Err(e.to_string()),
    }
}

/// Every AI step's `mcp:` against the install's MCP registry — see
/// [`crate::mcp_servers::check_uses`]. Deterministic steps never get servers,
/// so what they list is ignored rather than refused.
fn check_mcp(wf: &Workflow) -> Result<(), String> {
    for node in wf.nodes.iter().filter(|n| n.kind.is_ai()) {
        crate::mcp_servers::check_uses(&node.id, node.provider.as_deref(), &node.mcp)?;
    }
    Ok(())
}

/// Set (or clear) the workflow-level `ui:` block — the declarative left-nav
/// entry + findings/report tab. Pass the `ui` object (`{ nav?, report? }`);
/// pass `null` to remove it. The save validates the whole workflow (e.g.
/// `report.verdict_node` must name a real node), so a bad shape fails atomically.
pub fn set_ui(project_root: &Path, name: &str, ui: serde_json::Value) -> Result<(), String> {
    let mut doc = load_doc(project_root, name)?;
    let map = doc
        .as_mapping_mut()
        .ok_or_else(|| "workflow is not a mapping".to_string())?;
    let key = serde_yaml::Value::from("ui");
    if ui.is_null() {
        map.remove(&key);
    } else {
        let ui_yaml = serde_yaml::to_value(&ui).map_err(|e| format!("convert ui: {e}"))?;
        map.insert(key, ui_yaml);
    }
    save_doc(project_root, name, &doc)
}

/// Remove a node by id and strip it from every other node's `depends_on`.
pub fn remove_node(project_root: &Path, name: &str, id: &str) -> Result<(), String> {
    let mut doc = load_doc(project_root, name)?;
    let nodes = nodes_mut(&mut doc)?;
    let before = nodes.len();
    nodes.retain(|n| node_id(n) != Some(id));
    if nodes.len() == before {
        return Err(format!("no node `{id}` in workflow `{name}`"));
    }
    for n in nodes.iter_mut() {
        if let Some(deps) = n.get_mut("depends_on").and_then(|d| d.as_sequence_mut()) {
            deps.retain(|d| d.as_str() != Some(id));
        }
    }
    save_doc(project_root, name, &doc)
}

/// Add a dependency edge: `to` now `depends_on` `from` (deduped). Unknown ids
/// are caught by the validating save.
pub fn connect_nodes(project_root: &Path, name: &str, from: &str, to: &str) -> Result<(), String> {
    let mut doc = load_doc(project_root, name)?;
    let nodes = nodes_mut(&mut doc)?;
    let target = nodes
        .iter_mut()
        .find(|n| node_id(n) == Some(to))
        .ok_or_else(|| format!("no node `{to}` in workflow `{name}`"))?;
    let map = target
        .as_mapping_mut()
        .ok_or_else(|| "node is not a mapping".to_string())?;
    let deps = map
        .entry("depends_on".into())
        .or_insert_with(|| serde_yaml::Value::Sequence(Vec::new()))
        .as_sequence_mut()
        .ok_or_else(|| "`depends_on` is not a sequence".to_string())?;
    if !deps.iter().any(|d| d.as_str() == Some(from)) {
        deps.push(from.into());
    }
    save_doc(project_root, name, &doc)
}

/// List commands available to `command:` nodes: bundled defaults plus project
/// `.harness/commands/*.md` (project shadows bundled).
pub fn list_commands(project_root: &Path) -> Vec<CommandInfo> {
    let mut out: Vec<CommandInfo> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    let dir = project_root.join(".harness").join("commands");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                seen.insert(stem.to_string());
                out.push(CommandInfo {
                    name: stem.to_string(),
                    source: Source::Project,
                });
            }
        }
    }
    for name in defaults::default_command_names() {
        if !seen.contains(name) {
            out.push(CommandInfo {
                name: name.to_string(),
                source: Source::Bundled,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Curated node templates for the editor's "Prebuilt steps" palette section,
/// distilled from the bundled default (`task`) pipeline so the prompts/configs stay
/// a single source of truth.
static PREBUILT_CURATED: &[(&str, &str, &str)] = &[
    (
        "explore",
        "Explore codebase",
        "Read-only Sonnet pass that maps the code a task touches and writes exploration notes.",
    ),
    (
        "create-plan",
        "Create plan",
        "Opus planner that turns the task + exploration into a concrete implementation plan.",
    ),
    (
        "install-deps",
        "Install dependencies",
        "Auto-detects the project's package manager and installs locked dependencies.",
    ),
    (
        "implement-tasks",
        "Implement tasks",
        "Runs the bundled implement-tasks command to write the code for the plan.",
    ),
    (
        "validate",
        "Validate",
        "Runs the validate command and emits a {passed, summary} verdict downstream nodes gate on.",
    ),
    (
        "pi-review-fix-loop",
        "Review & fix loop",
        "Self-review-and-fix loop (up to 5 passes) that commits fixes until the PR is clean.",
    ),
    (
        "finalize-pr",
        "Open PR",
        "Runs the finalize-pr command to push the branch and open the pull request.",
    ),
    (
        "final-verify-loop",
        "Final verify gate",
        "Final build gate (up to 3 passes) that re-runs the verify chain scoped to the PR's diff before merge.",
    ),
];

static PREBUILT_STEPS_CACHE: LazyLock<Vec<PrebuiltStep>> = LazyLock::new(|| {
    let Some(yaml) = defaults::default_workflow(defaults::DEFAULT_WORKFLOW) else {
        tracing::warn!("bundled default workflow not found; prebuilt steps unavailable");
        return Vec::new();
    };
    let doc: serde_yaml::Value = match serde_yaml::from_str(yaml) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("failed to parse the bundled default workflow: {e}");
            return Vec::new();
        }
    };
    let empty = Vec::new();
    let nodes = doc
        .get("nodes")
        .and_then(|n| n.as_sequence())
        .unwrap_or(&empty);

    PREBUILT_CURATED
        .iter()
        .filter_map(|&(id, label, description)| {
            let node_yaml = nodes.iter().find(|n| node_id(n) == Some(id))?;
            // Convert the (already flat) YAML node to JSON, then drop the
            // pipeline-only wiring so a freshly dropped node is unconnected.
            let mut node = serde_json::to_value(node_yaml).ok()?;
            if let Some(obj) = node.as_object_mut() {
                obj.remove("depends_on");
                obj.remove("when");
            }
            Some(PrebuiltStep {
                id,
                label,
                description,
                node,
            })
        })
        .collect()
});

fn prebuilt_steps() -> Vec<PrebuiltStep> {
    PREBUILT_STEPS_CACHE.clone()
}

/// The building-blocks catalog: the editor palette + the drawer's option lists.
/// `creds` gates the per-CLI model lists to what's actually connected.
/// Holds no model back for its CLI version; see [`catalog_with`].
pub fn catalog(project_root: &Path, creds: ConnectedCreds) -> Catalog {
    catalog_with(project_root, creds, &InstalledClis::new())
}

/// [`catalog`], with each model whose `min_cli` the installed CLI does not
/// meet listed under its provider's `unavailable` rather than its `models`.
pub fn catalog_with(
    project_root: &Path,
    creds: ConnectedCreds,
    installed: &InstalledClis,
) -> Catalog {
    Catalog {
        node_kinds: vec![
            NodeKindInfo {
                kind: "prompt",
                label: "Agent step",
                description: "An inline AI prompt run by the node's provider/model.",
                ai: true,
            },
            NodeKindInfo {
                kind: "command",
                label: "Command",
                description: "Run a bundled or project command (.harness/commands/<name>.md).",
                ai: true,
            },
            NodeKindInfo {
                kind: "bash",
                label: "Shell",
                description: "A deterministic bash script (supports a timeout).",
                ai: false,
            },
            NodeKindInfo {
                kind: "loop",
                label: "Loop",
                description: "Re-run a prompt until a convergence signal or max iterations.",
                ai: true,
            },
            NodeKindInfo {
                kind: "script",
                label: "Script",
                description: "An inline script run via bun (TS/JS) or uv (Python).",
                ai: false,
            },
            NodeKindInfo {
                kind: "approval",
                label: "Approval",
                description: "Pause for human approval (requires interactive delivery).",
                ai: false,
            },
            NodeKindInfo {
                kind: "cancel",
                label: "Cancel",
                description: "Terminate the run with a reason (usually gated with when:).",
                ai: false,
            },
            NodeKindInfo {
                kind: "linear",
                label: "Linear",
                description: "Move the issue's status, comment on it, or change its labels. \
                              Does nothing (and the run continues) when the run did not come \
                              from a Linear issue.",
                ai: false,
            },
            NodeKindInfo {
                kind: "route",
                label: "Route",
                description: "Send the run down one of several routes. Rules are checked first, \
                              then a prompt (if set) asks a model to pick by the routes' \
                              descriptions, then the default.",
                // Only with a prompt; a rules-only route runs no agent.
                ai: true,
            },
            NodeKindInfo {
                kind: "grafana",
                label: "Grafana",
                description: "Run one LogQL or PromQL query against the connected Grafana. \
                              The output is the JSON answer, for later steps. Read-only; \
                              needs Grafana under Settings → Integrations.",
                ai: false,
            },
            NodeKindInfo {
                kind: "sentry",
                label: "Sentry",
                description: "Search Sentry issues, or read one issue or its latest event. \
                              The output is Sentry's JSON, for later steps. Read-only; needs \
                              Sentry under Settings → Integrations.",
                ai: false,
            },
        ],
        providers: build_providers(creds, installed),
        commands: list_commands(project_root),
        context_modes: vec!["fresh", "shared"],
        trigger_rules: vec![
            "all_success",
            "one_success",
            "none_failed_min_one_success",
            "all_done",
            "one_failed",
        ],
        prebuilt_steps: prebuilt_steps(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_step_loses_its_wiring_but_keeps_its_input_references() {
        let step = validate_step(serde_json::json!({
            "id": "file-issue",
            "depends_on": ["report"],
            "when": "$report.output != ''",
            "bash": "harness linear create-issue --description \"$report.output\"",
        }))
        .unwrap();
        assert!(step.get("depends_on").is_none());
        assert!(step.get("when").is_none());
        assert!(step["bash"].as_str().unwrap().contains("$report.output"));
    }

    #[test]
    fn a_saved_step_must_be_a_valid_node() {
        let two_bodies =
            validate_step(serde_json::json!({ "id": "x", "bash": "a", "prompt": "b" }));
        assert!(two_bodies.is_err());
        let no_runtime = validate_step(serde_json::json!({ "id": "x", "script": "print(1)" }));
        assert!(no_runtime.is_err());
        let unknown_mcp =
            validate_step(serde_json::json!({ "id": "x", "prompt": "p", "mcp": ["nope"] }));
        assert!(unknown_mcp.is_err());
        assert!(
            validate_step(serde_json::json!({ "bash": "a" })).is_err(),
            "no id"
        );
        assert!(validate_step(serde_json::json!("bash")).is_err());
    }

    #[test]
    fn validates_a_good_workflow_and_summarizes_nodes() {
        let yaml = r#"
name: demo
nodes:
  - id: a
    bash: "echo hi"
  - id: b
    depends_on: [a]
    prompt: "do it"
"#;
        let r = validate_workflow(yaml);
        assert!(r.valid, "{:?}", r.error);
        assert_eq!(r.nodes.len(), 2);
        assert_eq!(r.nodes[0].kind, "bash");
        assert_eq!(r.nodes[1].kind, "prompt");
        assert_eq!(r.nodes[1].depends_on, vec!["a".to_string()]);
    }

    #[test]
    fn the_documented_triage_workflow_validates() {
        // The "Triaging issues" example in site/content/docs/workflows/authoring.mdx.
        let yaml = r#"
name: triage-todo
nodes:
  - id: waiting
    bash: |
      harness linear issues \
        --team ECOM \
        --state Todo \
        --assignee none \
        --without-label 'wayfinder:*' \
        --without-label 'harness:*' \
        --limit 10
  - id: triage
    depends_on: [waiting]
    model: sonnet
    prompt: |
      These Linear issues are waiting in Todo, as JSON:

      $waiting.output

      For each one, decide whether it is ready to build. Then, from the shell:
      - post your reasoning with
        `harness linear comment --issue <identifier> --body-file <file>`
      - label it with
        `harness linear label --issue <identifier> --add harness:ready`
        or `--add harness:skip`.
"#;
        let r = validate_workflow(yaml);
        assert!(r.valid, "{:?}", r.error);
        assert_eq!(r.nodes.len(), 2);
    }

    #[test]
    fn flags_unknown_dependency() {
        let yaml = r#"
name: demo
nodes:
  - id: a
    depends_on: [ghost]
    bash: "echo hi"
"#;
        let r = validate_workflow(yaml);
        assert!(!r.valid);
        assert!(r.error.unwrap().to_lowercase().contains("ghost"));
    }

    #[test]
    fn flags_cycle() {
        let yaml = r#"
name: demo
nodes:
  - id: a
    depends_on: [b]
    bash: "echo a"
  - id: b
    depends_on: [a]
    bash: "echo b"
"#;
        let r = validate_workflow(yaml);
        assert!(!r.valid);
    }

    #[test]
    fn flags_missing_body() {
        let yaml = r#"
name: demo
nodes:
  - id: a
"#;
        let r = validate_workflow(yaml);
        assert!(!r.valid);
    }

    /// Overriding a built-in makes it vanish from the listing — the project
    /// file wins and the bundled row is skipped — so the only thing that can
    /// say a built-in has been replaced is this flag. Without it an override
    /// reads as an ordinary custom workflow and the substitution is invisible.
    #[test]
    fn an_override_is_marked_and_a_plain_custom_workflow_is_not() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let yaml = "name: x\nnodes:\n  - id: a\n    bash: echo hi\n";

        // Shadowing a bundled name.
        save_workflow(root, "task", yaml).unwrap();
        // Not shadowing anything.
        save_workflow(root, "something-of-my-own", yaml).unwrap();

        let listed = list_workflows(root);
        let by = |n: &str| listed.iter().find(|w| w.name == n).expect(n).clone();

        let override_row = by("task");
        assert_eq!(override_row.source, Source::Project);
        assert!(
            override_row.overrides_bundled,
            "a project file at a bundled name is standing in front of it"
        );

        let mine = by("something-of-my-own");
        assert!(!mine.overrides_bundled);

        // The bundled row is gone rather than listed twice — which is exactly
        // why the flag has to carry the information.
        assert_eq!(
            listed.iter().filter(|w| w.name == "task").count(),
            1,
            "the shadowed built-in must not also be listed"
        );

        // A bundled workflow does not override anything; it *is* the default.
        let bundled = by("task-merge");
        assert_eq!(bundled.source, Source::Bundled);
        assert!(!bundled.overrides_bundled);
    }

    #[test]
    fn save_round_trips_and_rejects_invalid_and_unsafe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let good = "name: t\nnodes:\n  - id: a\n    bash: \"echo hi\"\n";
        save_workflow(root, "my-flow", good).expect("save good");
        let got = get_workflow(root, "my-flow").expect("get");
        assert_eq!(got.name, "my-flow");
        assert!(matches!(got.source, Source::Project));
        assert!(got.yaml.contains("echo hi"));

        // Invalid YAML is refused.
        assert!(save_workflow(root, "bad", "name: t\nnodes:\n  - id: x\n").is_err());
        // Unsafe names are refused.
        assert!(save_workflow(root, "../escape", good).is_err());
        assert!(save_workflow(root, "a/b", good).is_err());
    }

    #[test]
    fn reset_reverts_a_bundled_override_and_flags_resettability() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let good = "name: t\nnodes:\n  - id: a\n    bash: \"echo hi\"\n";

        // A purely custom workflow has no bundled default → the UI hides reset.
        save_workflow(root, "my-custom", good).unwrap();
        assert!(!get_workflow(root, "my-custom").unwrap().has_bundled_default);

        // Override a bundled workflow: resettable, and shadows the bundled one.
        save_workflow(root, "task", good).unwrap();
        let overridden = get_workflow(root, "task").unwrap();
        assert!(overridden.has_bundled_default);
        assert!(matches!(overridden.source, Source::Project));

        // Reset removes the override and reverts to the bundled default.
        assert!(delete_project_workflow(root, "task").unwrap());
        assert!(matches!(
            get_workflow(root, "task").unwrap().source,
            Source::Bundled
        ));
        // A second reset is a harmless no-op (nothing left to remove).
        assert!(!delete_project_workflow(root, "task").unwrap());
        // Unsafe names are refused.
        assert!(delete_project_workflow(root, "../escape").is_err());
    }

    #[test]
    fn a_deleted_workflow_waits_in_the_bin_and_can_be_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let good = "name: t\ndescription: kept\nnodes:\n  - id: a\n    bash: \"echo hi\"\n";
        save_workflow(root, "my-custom", good).unwrap();

        assert!(delete_project_workflow_at(root, "my-custom", 1_000).unwrap());
        // Gone from the listing and from resolution...
        assert!(!list_workflows(root).iter().any(|w| w.name == "my-custom"));
        assert!(get_workflow(root, "my-custom").is_err());
        // ...but in the bin, with its description and when it expires.
        let bin = list_trash_at(root, 1_000);
        assert_eq!(bin.len(), 1);
        assert_eq!(bin[0].name, "my-custom");
        assert_eq!(bin[0].description.as_deref(), Some("kept"));
        assert_eq!(bin[0].expires_at, 1_000 + TRASH_RETENTION_DAYS * 86_400);

        let restored = restore_workflow(root, &bin[0].id).unwrap();
        assert_eq!(restored, "my-custom");
        assert_eq!(get_workflow(root, "my-custom").unwrap().yaml, good);
        assert!(list_trash_at(root, 1_000).is_empty());
        // Restoring twice finds nothing to restore.
        assert!(restore_workflow(root, &bin[0].id).is_err());
    }

    #[test]
    fn restore_never_overwrites_a_workflow_made_since() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let first = "name: t\nnodes:\n  - id: a\n    bash: \"echo first\"\n";
        let second = "name: t\nnodes:\n  - id: a\n    bash: \"echo second\"\n";
        save_workflow(root, "wf", first).unwrap();
        delete_project_workflow_at(root, "wf", 1_000).unwrap();
        save_workflow(root, "wf", second).unwrap();

        let id = list_trash_at(root, 1_000)[0].id.clone();
        assert_eq!(
            restore_workflow(root, &id),
            Err(RestoreError::NameTaken("wf".into()))
        );
        assert_eq!(get_workflow(root, "wf").unwrap().yaml, second);
        // The bin entry is still there to restore once the name is free.
        assert_eq!(list_trash_at(root, 1_000).len(), 1);

        // The same name deleted twice in one second keeps both copies.
        delete_project_workflow_at(root, "wf", 1_000).unwrap();
        assert_eq!(list_trash_at(root, 1_000).len(), 2);
    }

    #[test]
    fn the_bin_clears_out_after_its_retention() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let good = "name: t\nnodes:\n  - id: a\n    bash: \"echo hi\"\n";
        save_workflow(root, "old", good).unwrap();
        save_workflow(root, "new", good).unwrap();
        let day = 86_400;
        delete_project_workflow_at(root, "old", 0).unwrap();
        delete_project_workflow_at(root, "new", 10 * day).unwrap();

        // Day 14 exactly: both still restorable.
        let names: Vec<_> = list_trash_at(root, TRASH_RETENTION_DAYS * day)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["new", "old"], "newest first");

        // A second later the oldest is cleared out, and only it.
        let names: Vec<_> = list_trash_at(root, TRASH_RETENTION_DAYS * day + 1)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["new"]);

        // Nothing that is not a bin entry is ever touched or restored.
        assert!(restore_workflow(root, "../escape~1").is_err());
        assert!(restore_workflow(root, "no-stamp").is_err());
    }

    /// Backdate a workflow file, as if it had been saved `secs_ago` before `now`.
    fn backdate(root: &Path, name: &str, now: i64, secs_ago: i64) {
        let path = workflows_dir(root).join(format!("{name}.yaml"));
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs((now - secs_ago) as u64);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn wf(tag: &str) -> String {
        format!("name: t\nnodes:\n  - id: a\n    bash: \"echo {tag}\"\n")
    }

    #[test]
    fn saving_over_a_workflow_keeps_the_previous_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = 1_000_000;
        save_workflow_at(root, "w", &wf("one"), now, false).unwrap();
        // Nothing replaced yet, so nothing kept.
        assert!(list_versions(root, "w").unwrap().is_empty());

        backdate(root, "w", now, 3_600);
        save_workflow_at(root, "w", &wf("two"), now, false).unwrap();
        let versions = list_versions(root, "w").unwrap();
        assert_eq!(versions.len(), 1);
        // Labelled with when that content was saved, not when it was replaced.
        assert_eq!(versions[0].saved_at, now - 3_600);
        assert_eq!(get_version(root, "w", &versions[0].id).unwrap(), wf("one"));

        // Saving identical content keeps nothing.
        backdate(root, "w", now, 3_600);
        save_workflow_at(root, "w", &wf("two"), now, false).unwrap();
        assert_eq!(list_versions(root, "w").unwrap().len(), 1);
    }

    #[test]
    fn a_burst_of_edits_is_one_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = 1_000_000;
        save_workflow_at(root, "w", &wf("before"), now, false).unwrap();
        backdate(root, "w", now, 3_600);

        // Ten node edits a few seconds apart, as the MCP tools make them.
        for i in 0..10 {
            save_workflow_at(root, "w", &wf(&format!("edit-{i}")), now, false).unwrap();
            backdate(root, "w", now, 5);
        }
        let versions = list_versions(root, "w").unwrap();
        assert_eq!(versions.len(), 1, "the edits in progress are not versions");
        assert_eq!(
            get_version(root, "w", &versions[0].id).unwrap(),
            wf("before")
        );
    }

    #[test]
    fn restoring_a_version_can_itself_be_undone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = unix_now();
        save_workflow_at(root, "w", &wf("good"), now, false).unwrap();
        backdate(root, "w", now, 3_600);
        save_workflow_at(root, "w", &wf("bad"), now, false).unwrap();

        // Restoring straight after the bad edit still keeps the bad edit.
        let good = list_versions(root, "w").unwrap()[0].id.clone();
        restore_version(root, "w", &good).unwrap();
        assert_eq!(get_workflow(root, "w").unwrap().yaml, wf("good"));
        let kept: Vec<_> = list_versions(root, "w")
            .unwrap()
            .iter()
            .map(|v| get_version(root, "w", &v.id).unwrap())
            .collect();
        assert!(
            kept.contains(&wf("bad")),
            "the replaced edit is a version too"
        );

        assert!(get_version(root, "w", "../../escape").is_err());
        assert!(list_versions(root, "../escape").is_err());
    }

    #[test]
    fn only_the_newest_versions_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut now = 1_000_000;
        save_workflow_at(root, "w", &wf("v0"), now, false).unwrap();
        for i in 1..=(MAX_VERSIONS + 5) {
            backdate(root, "w", now, 3_600);
            now += 7_200;
            save_workflow_at(root, "w", &wf(&format!("v{i}")), now, false).unwrap();
        }
        let versions = list_versions(root, "w").unwrap();
        assert_eq!(versions.len(), MAX_VERSIONS);
        // The newest kept version is the one just replaced.
        let newest = get_version(root, "w", &versions[0].id).unwrap();
        assert_eq!(newest, wf(&format!("v{}", MAX_VERSIONS + 4)));
    }

    #[test]
    fn versions_survive_the_bin_and_go_when_it_clears_out() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = 1_000_000;
        save_workflow_at(root, "w", &wf("one"), now, false).unwrap();
        backdate(root, "w", now, 3_600);
        save_workflow_at(root, "w", &wf("two"), now, false).unwrap();

        delete_project_workflow_at(root, "w", now).unwrap();
        // Restored from the bin, it has its history back.
        let id = list_trash_at(root, now)[0].id.clone();
        restore_workflow(root, &id).unwrap();
        assert_eq!(list_versions(root, "w").unwrap().len(), 1);

        // Deleted again and left past its retention: the history goes too.
        delete_project_workflow_at(root, "w", now).unwrap();
        list_trash_at(root, now + TRASH_RETENTION_DAYS * 86_400 + 1);
        assert!(list_versions(root, "w").unwrap().is_empty());
    }

    #[test]
    fn lists_bundled_and_project_with_project_shadowing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Bundled default is present.
        let listed = list_workflows(root);
        assert!(listed
            .iter()
            .any(|w| w.name == defaults::DEFAULT_WORKFLOW && matches!(w.source, Source::Bundled)));

        // A project workflow with the same name shadows the bundled one.
        save_workflow(
            root,
            defaults::DEFAULT_WORKFLOW,
            "name: x\nnodes:\n  - id: a\n    bash: \"echo hi\"\n",
        )
        .unwrap();
        let listed = list_workflows(root);
        let entry = listed
            .iter()
            .find(|w| w.name == defaults::DEFAULT_WORKFLOW)
            .unwrap();
        assert!(matches!(entry.source, Source::Project));
        assert_eq!(
            listed
                .iter()
                .filter(|w| w.name == defaults::DEFAULT_WORKFLOW)
                .count(),
            1
        );
    }

    #[test]
    fn catalog_exposes_kinds_providers_and_bundled_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let cat = catalog(
            tmp.path(),
            ConnectedCreds {
                codex: true,
                kimi: true,
                claude: true,
                cursor: false,
            },
        );
        assert_eq!(cat.node_kinds.len(), 11);
        // Reads the harness makes through its run proxies; no agent.
        assert!(cat.node_kinds.iter().any(|k| k.kind == "grafana" && !k.ai));
        assert!(cat.node_kinds.iter().any(|k| k.kind == "sentry" && !k.ai));
        assert!(cat.node_kinds.iter().any(|k| k.kind == "loop" && k.ai));
        assert!(cat.node_kinds.iter().any(|k| k.kind == "cancel"));
        assert!(cat.node_kinds.iter().any(|k| k.kind == "approval"));
        // Deterministic: it calls the run-scoped Linear API, not a provider.
        assert!(cat.node_kinds.iter().any(|k| k.kind == "linear" && !k.ai));
        assert!(cat.providers.iter().any(|p| p.id == "pi"));
        // Bundled commands surface in the catalog.
        assert!(cat.commands.iter().any(|c| c.name == "implement-tasks"));
    }

    #[test]
    fn effort_on_an_agent_that_ignores_it_is_a_warning_not_an_error() {
        let yaml = r#"
name: e
provider: claude
nodes:
  - id: plan
    prompt: "plan"
    effort: max
  - id: build
    depends_on: [plan]
    provider: cursor
    prompt: "build"
    effort: high
  - id: review
    depends_on: [build]
    provider: pi
    prompt: "review"
    effort: high
  - id: plain
    depends_on: [review]
    provider: cursor
    prompt: "no effort here"
"#;
        let v = validate_workflow(yaml);
        assert!(v.valid, "{:?}", v.error);
        assert_eq!(v.warnings.len(), 1, "{:?}", v.warnings);
        assert!(v.warnings[0].contains("`build`"), "{:?}", v.warnings);
        assert!(v.warnings[0].contains("`cursor`"), "{:?}", v.warnings);
    }

    #[test]
    fn a_misspelt_effort_is_rejected() {
        let v = validate_workflow("name: e\nnodes:\n  - id: a\n    prompt: x\n    effort: hgih\n");
        assert!(!v.valid);
        assert!(v.error.unwrap().contains("hgih"));
    }

    #[test]
    fn a_model_the_installed_cli_is_too_old_for_is_listed_as_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let creds = ConnectedCreds {
            codex: true,
            ..Default::default()
        };
        let pi = |installed: &InstalledClis| {
            catalog_with(tmp.path(), creds, installed)
                .providers
                .into_iter()
                .find(|p| p.id == "pi")
                .expect("pi offered with codex connected")
        };
        let astra = "openai-codex/gpt-6.3-astra";

        // omp 18.1.15 predates GPT-6.3 Astra (19.6.0): held back, with both
        // versions, while the older Astra it does know stays offered.
        let old = pi(&InstalledClis::from([("pi".into(), "18.1.15".into())]));
        assert!(!old.models.contains(&astra));
        let held = old
            .unavailable
            .iter()
            .find(|u| u.id == astra)
            .expect("listed");
        assert_eq!(
            (held.min_cli, held.installed.as_str()),
            ("19.6.0", "18.1.15")
        );
        assert!(old.models.contains(&"openai-codex/gpt-6-astra"));
        // Models with no minimum are unaffected.
        assert!(old.models.contains(&"openai-codex/gpt-5.6-sol"));

        // New enough, or not known: offered as usual.
        let new = pi(&InstalledClis::from([("pi".into(), "19.6.0".into())]));
        assert!(new.models.contains(&astra));
        assert!(new.unavailable.is_empty());
        assert!(pi(&InstalledClis::new()).models.contains(&astra));
        // Another provider's version does not apply to omp.
        let other = pi(&InstalledClis::from([("cursor".into(), "0.1.0".into())]));
        assert!(other.models.contains(&astra));
    }

    #[test]
    fn catalog_model_lists_are_credential_gated() {
        let tmp = tempfile::tempdir().unwrap();
        let models = |cat: &Catalog, id: &str| {
            cat.providers
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.models.clone())
                .unwrap_or_default()
        };

        let has = |cat: &Catalog, id: &str| cat.providers.iter().any(|p| p.id == id);

        // Nothing connected: subscription CLIs are hidden entirely; the direct
        // Anthropic API fallback remains.
        let none = catalog(tmp.path(), ConnectedCreds::default());
        assert!(!has(&none, "claude"));
        assert!(!has(&none, "pi"));
        assert!(has(&none, "anthropic-api"));

        // ChatGPT only: omp's openai-codex/* models; no kimi, and no
        // separate Codex CLI provider.
        let codex = catalog(
            tmp.path(),
            ConnectedCreds {
                codex: true,
                ..Default::default()
            },
        );
        assert!(!has(&codex, "codex"));
        // The id the bundled workflows pin is offerable, and so are the
        // newest Sol and Luna and the three 5.6 tiers.
        for id in ["gpt-6.3-astra", "gpt-6.2-sol", "gpt-6-luna"] {
            assert!(models(&codex, "pi")
                .iter()
                .any(|m| *m == format!("openai-codex/{id}")));
        }
        for tier in ["sol", "terra", "luna"] {
            assert!(models(&codex, "pi")
                .iter()
                .any(|m| *m == format!("openai-codex/gpt-5.6-{tier}")));
        }
        // On `pi` an OpenAI id must be namespace-qualified — Astra included.
        assert!(models(&codex, "pi").contains(&"openai-codex/gpt-6-astra"));
        assert!(!models(&codex, "pi")
            .iter()
            .any(|m| m.starts_with("kimi-code/")));

        // Kimi only: omp offers kimi-code/* and no openai-codex/*.
        let kimi = catalog(
            tmp.path(),
            ConnectedCreds {
                kimi: true,
                ..Default::default()
            },
        );
        assert!(models(&kimi, "pi").contains(&"kimi-code/kimi-for-coding"));
        assert!(!models(&kimi, "pi")
            .iter()
            .any(|m| m.starts_with("openai-codex/")));

        // Claude only: the Claude Code models.
        let claude = catalog(
            tmp.path(),
            ConnectedCreds {
                claude: true,
                ..Default::default()
            },
        );
        assert!(models(&claude, "claude").contains(&"sonnet"));
        assert!(models(&claude, "claude").contains(&"haiku"));
        assert!(models(&claude, "claude").contains(&"fable"));

        // Cursor only: shown with its bare Cursor model ids.
        let cursor = catalog(
            tmp.path(),
            ConnectedCreds {
                cursor: true,
                ..Default::default()
            },
        );
        assert!(has(&cursor, "cursor"));
        // The subscription-included model, and the one the agent defaults to.
        assert!(models(&cursor, "cursor").contains(&"composer-2.5"));
        // Cursor renamed its Anthropic ids; `sonnet-4` is not one of them any
        // more, and listing an id the CLI does not know is a suggestion that
        // fails at run time rather than in the editor.
        assert!(models(&cursor, "cursor").contains(&"claude-sonnet-5"));
        assert!(!models(&cursor, "cursor").contains(&"sonnet-4"));
        assert!(!has(&none, "cursor"));
    }
    #[test]
    fn catalog_exposes_valid_prebuilt_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let cat = catalog(tmp.path(), ConnectedCreds::default());

        // Every curated step must be present (if one is renamed in the bundled
        // YAML and the list isn't updated, this fails loud and clear).
        assert_eq!(cat.prebuilt_steps.len(), PREBUILT_CURATED.len());
        for want in [
            "explore",
            "create-plan",
            "implement-tasks",
            "validate",
            "finalize-pr",
        ] {
            assert!(
                cat.prebuilt_steps.iter().any(|s| s.id == want),
                "missing prebuilt step `{want}`"
            );
        }

        // Pipeline-only wiring is stripped from every template.
        for step in &cat.prebuilt_steps {
            let obj = step.node.as_object().expect("node is an object");
            assert!(
                !obj.contains_key("depends_on"),
                "{} kept depends_on",
                step.id
            );
            assert!(!obj.contains_key("when"), "{} kept when", step.id);
        }

        // Each template, dropped as a single-node workflow, passes validation.
        for step in &cat.prebuilt_steps {
            let doc = serde_json::json!({
                "name": "t",
                "provider": "claude",
                "model": "sonnet",
                "nodes": [step.node],
            });
            let yaml = serde_yaml::to_string(&doc).unwrap();
            let r = validate_workflow(&yaml);
            assert!(r.valid, "prebuilt `{}` invalid: {:?}", step.id, r.error);
            assert_eq!(r.nodes.len(), 1);
        }
    }

    #[test]
    fn structured_authoring_create_set_connect_remove() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        create_workflow(root, "built", Some("via tools"), Some("pi"), None).unwrap();
        // Can't create twice.
        assert!(create_workflow(root, "built", None, None, None).is_err());

        // Add two nodes, then connect them.
        set_node(root, "built", json!({ "id": "explore", "prompt": "look" })).unwrap();
        set_node(
            root,
            "built",
            json!({ "id": "plan", "prompt": "plan it", "category": "planning" }),
        )
        .unwrap();
        connect_nodes(root, "built", "explore", "plan").unwrap();

        let wf = parse_workflow(&get_workflow(root, "built").unwrap().yaml).unwrap();
        assert_eq!(wf.nodes.len(), 2);
        assert_eq!(
            wf.node("plan").unwrap().depends_on,
            vec!["explore".to_string()]
        );

        // set_node replaces by id (here: swap plan's body to a command).
        set_node(
            root,
            "built",
            json!({ "id": "plan", "command": "create-plan", "depends_on": ["explore"] }),
        )
        .unwrap();
        let wf = parse_workflow(&get_workflow(root, "built").unwrap().yaml).unwrap();
        assert!(matches!(
            wf.node("plan").unwrap().kind,
            NodeKind::Command(_)
        ));

        // A node whose body is invalid (two bodies) is rejected atomically.
        assert!(set_node(
            root,
            "built",
            json!({ "id": "bad", "prompt": "x", "bash": "y" }),
        )
        .is_err());

        // Removing a node also strips it from dependents' depends_on.
        remove_node(root, "built", "explore").unwrap();
        let wf = parse_workflow(&get_workflow(root, "built").unwrap().yaml).unwrap();
        assert_eq!(wf.nodes.len(), 1);
        assert!(wf.node("plan").unwrap().depends_on.is_empty());
        assert!(remove_node(root, "built", "explore").is_err());
    }

    #[test]
    fn set_ui_sets_validates_and_clears() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        create_workflow(root, "audit", None, Some("claude"), None).unwrap();
        set_node(root, "audit", json!({ "id": "review", "prompt": "look" })).unwrap();

        // Set a valid ui block.
        set_ui(
            root,
            "audit",
            json!({
                "nav": { "label": "Audit", "icon": "shield" },
                "report": { "label": "Findings", "verdict_node": "review" }
            }),
        )
        .unwrap();
        let wf = parse_workflow(&get_workflow(root, "audit").unwrap().yaml).unwrap();
        let ui = wf.ui.clone().expect("ui set");
        assert_eq!(ui.nav.unwrap().label, "Audit");
        assert_eq!(ui.report.unwrap().verdict_node.as_deref(), Some("review"));

        // A report pointing at a missing node is rejected atomically (ui unchanged).
        assert!(set_ui(
            root,
            "audit",
            json!({ "report": { "label": "X", "verdict_node": "ghost" } }),
        )
        .is_err());
        let wf = parse_workflow(&get_workflow(root, "audit").unwrap().yaml).unwrap();
        assert!(wf.ui.is_some(), "rejected set_ui must not have mutated");

        // Null clears it.
        set_ui(root, "audit", serde_json::Value::Null).unwrap();
        let wf = parse_workflow(&get_workflow(root, "audit").unwrap().yaml).unwrap();
        assert!(wf.ui.is_none());
    }
}
