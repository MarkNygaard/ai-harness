/**
 * Types for the workflow **authoring** API (`/api/authoring/*`), mirroring the
 * Rust DTOs in `harness-runner::authoring`.
 */

export type AuthoringSource = "bundled" | "project";

/** A left-nav entry a workflow declares (shown once it has ≥1 run). */
export interface WorkflowNav {
  label: string;
  /** Icon key from the curated allow-list (see ICONS in AppSidebar); falls back
   * to a default when unset/unknown. */
  icon: string | null;
}

/** An opt-in per-finding action a report offers. */
export type ReportAction = "build" | "issue" | "ignore" | "approve";

/** The workflow a report's Apply button starts with the approved findings. */
export interface ReportApply {
  workflow: string;
  /** The button's label; default "Apply". */
  label?: string | null;
  /** The finding categories it acts on; only those can be approved. */
  categories?: string[];
}

/** The per-item status control shown on each finding. */
export type ReportStatus = "none" | "check" | "pass_fail";

/** A findings/report tab a workflow declares on its runs. */
export interface WorkflowReport {
  label: string;
  /** Node id whose JSON output holds the verdict; when null the UI scans nodes. */
  verdict_node: string | null;
  /** Show a score gauge + history sparkline (GEO-style) vs. findings-only. */
  scored: boolean;
  /** Opt-in per-finding buttons; absent/empty → a clean read-only list. */
  actions?: ReportAction[];
  /** Per-item status control; absent → `none`. */
  status?: ReportStatus;
  /** Cards (default) or a table with totals and filters, for many findings. */
  layout?: ReportLayout;
  /** What acts on the approved findings; pairs with the `approve` action. */
  apply?: ReportApply | null;
}

/** A node that grades its run (mirrors `harness_dag::ScorerConfig`). */
export interface ScorerConfig {
  name: string;
  /** The lowest passing score, 0–1; default 0.5. */
  pass_at?: number;
  description?: string;
}

/** How a report lays out its findings. */
export type ReportLayout = "list" | "table";

/** Optional UI surfaces a workflow opts into (mirrors `harness_dag::WorkflowUi`). */
export interface WorkflowUi {
  nav: WorkflowNav | null;
  report: WorkflowReport | null;
}

/**
 * Who wrote a custom workflow and who last changed it.
 *
 * Absent — not empty — when unknown: a bundled workflow has no author, and one
 * added to the directory by hand has none anybody recorded.
 */
export interface WorkflowAuthorship {
  name: string;
  /** Harness account id; null when the person has no account here. */
  created_by: string | null;
  /** The creator as a reader sees them (`Name <email>`). */
  created_actor: string | null;
  /** Which door it came through: "ui", "mcp", "chat" or "library". */
  created_source: string | null;
  created_at: string;
  updated_by: string | null;
  updated_actor: string | null;
  updated_source: string | null;
  updated_at: string;
}

/** A workflow installed from the library, as this harness recorded it. */
export interface InstalledWorkflow {
  /** Local file stem. */
  name: string;
  /** The registry's identifier, which may differ from the local name. */
  slug: string;
  /** The version on disk. */
  version: number;
  publisher: string | null;
  title: string | null;
  /** This harness published it, rather than installing someone else's. */
  published: boolean;
  installed_at: string;
  updated_at: string;
}

/** An earlier version of a workflow, kept when a save replaced it. */
export interface WorkflowVersion {
  id: string;
  /** When this content was saved, in unix seconds. */
  saved_at: number;
  node_count: number;
}

/** A deleted workflow in the bin, restorable until `expires_at`. */
export interface TrashedWorkflow {
  /** What the restore call takes. */
  id: string;
  name: string;
  description: string | null;
  node_count: number;
  /** Unix seconds. */
  deleted_at: number;
  /** Unix seconds; cleared out after this. */
  expires_at: number;
}

/** `improvements:` — review the workflow's runs every N per project. */
export interface ImprovementsConfig {
  every: number;
}

/** One value a run is started with (mirrors `WorkflowInput`). */
export interface WorkflowInputSpec {
  description?: string;
  /** Absent means text. */
  type?: "string" | "integer" | "number" | "boolean";
  /** Kept as text, as the server reads it. */
  default?: string;
  required?: boolean;
  /** Text only: the values allowed. */
  options?: string[];
}

/** How much a workflow has been run, counted by the name runs started under. */
export interface WorkflowUsage {
  /** Every run on record. */
  runs: number;
  /** The runs among them in the last `recent_days` days. */
  recent_runs: number;
  recent_days: number;
  /** Absent when it has never run. */
  last_run_at?: string;
  last_run_id?: string;
  last_status?: string;
}

/** Something set up to start a workflow without a person choosing it. */
export interface WorkflowStarter {
  /** `workflow`: another workflow's report starts it from its Apply button. */
  kind: "trigger" | "schedule" | "linear" | "workflow";
  name: string;
  project?: string;
  /** False when it is switched off. */
  enabled: boolean;
}

export interface WorkflowSummary {
  name: string;
  source: AuthoringSource;
  description: string | null;
  node_count: number;
  /**
   * This project workflow shadows a built-in of the same name. The built-in
   * then vanishes from the listing, so without this an override is
   * indistinguishable from a workflow written from scratch.
   */
  overrides_bundled: boolean;
  /** Declarative nav/report surfaces; absent for workflows that opt out. */
  ui?: WorkflowUi | null;
  /** Present when the workflow has improvement suggestions switched on. */
  improvements?: ImprovementsConfig | null;
  /** The values a run is started with, by name. Absent: none. */
  inputs?: Record<string, WorkflowInputSpec>;
  /** Absent when nobody recorded who wrote it. */
  authorship?: WorkflowAuthorship | null;
  /**
   * Present when this workflow came from the library rather than being written
   * here. Read from the local record, so it is right with the registry down.
   */
  installed?: InstalledWorkflow | null;
  /** Absent when the server has no run history to read. */
  usage?: WorkflowUsage;
  /** The triggers, schedules and bindings that start it. Absent: none. */
  starters?: WorkflowStarter[];
}

export interface WorkflowSource {
  name: string;
  source: AuthoringSource;
  yaml: string;
  /** A bundled default of this name exists → this workflow can be reset to it
   *  (true for bundled workflows + their project overrides; false for custom). */
  has_bundled_default: boolean;
}

export interface NodeSummary {
  id: string;
  kind: string;
  depends_on: string[];
}

export interface ValidationResult {
  valid: boolean;
  error: string | null;
  nodes: NodeSummary[];
  /** Runs, but will not do what it says (e.g. effort an agent ignores). */
  warnings?: string[];
}

export interface NodeKindInfo {
  kind: string;
  label: string;
  description: string;
  ai: boolean;
}

export interface ProviderInfo {
  id: string;
  label: string;
  models: string[];
  /** Models the installed CLI is too old for; never also in `models`. */
  unavailable?: UnavailableModel[];
  /** The agent takes an effort level; the editor hides Effort when not. */
  takes_effort?: boolean;
}

export interface UnavailableModel {
  id: string;
  /** The oldest CLI version that knows the model. */
  min_cli: string;
  /** The version installed now. */
  installed: string;
}

export interface CommandInfo {
  name: string;
  source: AuthoringSource;
}
export interface PrebuiltStep {
  id: string;
  label: string;
  description: string;
  node: EditorNode;
}

export interface Catalog {
  node_kinds: NodeKindInfo[];
  providers: ProviderInfo[];
  commands: CommandInfo[];
  context_modes: string[];
  trigger_rules: string[];
  prebuilt_steps: PrebuiltStep[];
  /** Steps people saved in the builder. Absent from an older server. */
  saved_steps?: SavedStep[];
}

/** A step someone saved from the builder: inserted as a copy, like a prebuilt one. */
export interface SavedStep extends PrebuiltStep {
  created_by_label: string | null;
  created_at: string;
  /** Whether the caller may delete it: whoever saved it, or an admin. */
  deletable: boolean;
}

/** The node-kind discriminators (the single body each editor node carries). */
export type NodeKindId =
  | "prompt"
  | "command"
  | "bash"
  | "loop"
  | "script"
  | "approval"
  | "cancel"
  | "linear"
  | "route"
  | "grafana"
  | "sentry";

export type ContextMode = "fresh" | "shared";
export type TriggerRule =
  | "all_success"
  | "one_success"
  | "none_failed_min_one_success"
  | "all_done"
  | "one_failed";
export type ScriptRuntime = "bun" | "uv";
/** Reasoning-effort override for AI bodies, forwarded as `--effort` to
 * Claude and `--thinking` to omp. Higher effort suits high-leverage steps like planning. */
export type EffortLevel = "low" | "medium" | "high" | "xhigh" | "max";

/** Loop body config (mirrors `LoopConfig`, editor-relevant fields). */
export interface EditorLoop {
  prompt: string;
  until: string;
  max_iterations: number;
  provider?: string;
  model?: string;
}

/**
 * Linear body config (mirrors `LinearAction`): exactly one key set, matching
 * the parser's `linear.*` discriminators. The editor keeps the same one-of
 * shape rather than a `{ action, value }` pair, so what the canvas produces is
 * the YAML the server accepts.
 */
export interface EditorLinear {
  move_state?: string;
  comment?: string;
  add_labels?: string[];
  remove_labels?: string[];
}

/**
 * Grafana body (mirrors `GrafanaStep`): one of `loki`/`prometheus` holds the
 * query. Instant at `time`, or a range from `start` to `end` every `step`.
 */
export interface EditorGrafana {
  loki?: string;
  prometheus?: string;
  time?: string;
  start?: string;
  end?: string;
  step?: string;
  limit?: number;
  datasource?: string;
}

/**
 * Sentry body (mirrors `SentryStep`): an `issues` search, or one `issue`.
 */
export interface EditorSentry {
  issues?: string;
  issue?: string;
  latest_event?: boolean;
  sort?: string;
  period?: string;
  limit?: number;
}

/** One way out of a route node (mirrors `RouteOption`). */
export interface EditorRouteOption {
  /** What downstream steps compare against: `$id.output.route == 'name'`. */
  name: string;
  /** Read by the model when it chooses; ignored by rules. */
  description?: string;
  /** A rule that picks this route without asking a model. */
  when?: string;
}

/**
 * Route body config (mirrors `RouteConfig`): rules first, then the model
 * (when there is a prompt), then the default.
 */
export interface EditorRoute {
  prompt?: string;
  routes: EditorRouteOption[];
  default?: string;
}

/** Approval body config (mirrors `ApprovalConfig`, editor-relevant fields). */
export interface EditorApproval {
  message: string;
  capture_response?: boolean;
  on_reject?: string;
}

/** One entry of a step's `mcp:` list: a server name, or a server and some of its tools. */
export type McpEntry = string | { server: string; tools: string[] };

/**
 * The flat, editor-facing node shape — mirrors the YAML node the parser accepts
 * (`RawNode`): an id, edges, AI options, and exactly one body field. The active
 * body field determines the node's kind.
 */
export interface EditorNode {
  id: string;
  depends_on?: string[];
  provider?: string;
  model?: string;
  /** Reasoning-effort override (claude/pi only); undefined → agent default. */
  effort?: EffortLevel;
  context?: ContextMode;
  trigger_rule?: TriggerRule;
  timeout?: number;
  /** Category id for overview grouping/colouring (from the categories registry). */
  category?: string;
  /** The group the step is drawn in: a box on the canvas that folds to one step. */
  group?: string;
  /** Artifact file this node produces (relative to the artifacts dir). */
  artifact?: string;
  /** Conditional-execution expression evaluated after trigger_rule. */
  when?: string;
  /** JSON schema the AI body's output should match (prompt/command nodes). */
  output_format?: unknown;
  /** Re-runs of this node alone on failure. */
  retries?: number;
  /** Per-node tool hooks, kept as written (no editor UI yet). */
  hooks?: unknown;
  /**
   * Outside MCP servers for this step's agent. A bare name gets every tool the
   * admin enabled on that server; `{ server, tools }` narrows to some of them.
   */
  mcp?: McpEntry[];
  /** Post this step's output to the Linear issue when the run completes. */
  linear_comment?: boolean;
  /** `false` takes the headless browser away from this step. On by default. */
  browser?: boolean;
  /** This step grades the run; its grade is recorded under the scorer. */
  scorer?: ScorerConfig;
  // Mutually exclusive bodies:
  prompt?: string;
  bash?: string;
  command?: string;
  script?: string;
  runtime?: ScriptRuntime;
  /** Script dependencies (uv only). */
  deps?: string[];
  loop?: EditorLoop;
  approval?: EditorApproval;
  cancel?: string;
  linear?: EditorLinear;
  route?: EditorRoute;
  grafana?: EditorGrafana;
  sentry?: EditorSentry;
}

/** A whole workflow in the flat editor shape (round-trips to YAML via js-yaml). */
export interface EditorWorkflow {
  name: string;
  description?: string;
  provider?: string;
  model?: string;
  nodes: EditorNode[];
  /** Declarative nav/report surfaces — round-tripped so the builder never
   *  silently drops a workflow's left-nav entry or report tab on save. */
  ui?: WorkflowUi | null;
  /** Improvement suggestions from the workflow's own runs — round-tripped for
   *  the same reason. */
  improvements?: ImprovementsConfig | null;
  /** The workflow runs Linear epics itself — round-tripped for the same
   *  reason; without it the server hands its epics to the supervisor. */
  handles_epics?: boolean;
  /** Declared inputs — round-tripped so a save from the canvas keeps them. */
  inputs?: Record<string, WorkflowInputSpec>;
}
