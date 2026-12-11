/**
 * Types for the control-plane **runs** API (harness-dag execution model).
 * Mirrors the Rust DTOs in `harness-persist` and the `RunEvent` enum in
 * `harness-dag` (serde `tag = "type"`, snake_case).
 */

/**
 * Terminal node status, plus two derived live states (`pending` = declared but
 * not yet started, `running` = executing) that the graph uses before a node is
 * persisted. Neither live state is ever stored.
 */
export type NodeStatus =
  "pending" | "running" | "success" | "failed" | "skipped" | "cancelled";
/**
 * Terminal run status, plus the two non-terminal ones: "running", and "queued"
 * for a run that has been accepted and is waiting for a concurrency slot.
 */
export type RunStatus =
  "queued" | "running" | "completed" | "failed" | "cancelled";

/** Per-invocation token usage; counters a provider doesn't report are null. */
export interface Usage {
  input: number | null;
  output: number | null;
  cache_read: number | null;
  cache_write: number | null;
}

/** Static DAG topology entry: a node id and what it depends on. */
export interface NodeMeta {
  id: string;
  depends_on: string[];
  /** Optional category id for overview grouping/colouring. */
  category?: string | null;
  /** The group the step is drawn in; absent for an ungrouped step. */
  group?: string | null;
  /** Declared artifact path (relative to the run's artifacts dir). */
  artifact?: string | null;
  /** A route node's exit names, in order; absent for other nodes. */
  routes?: string[];
  /** The node's `when:` — names the route exit(s) it is reached through. */
  when?: string | null;
}

/** A run row for the list view (matches `RunSummary`). */
export interface RunSummary {
  id: string;
  workflow_name: string;
  /** Human task title (the trigger title); null for older/CLI runs. */
  title: string | null;
  /** The task spec; null in list responses and for older/CLI runs. */
  description: string | null;
  status: RunStatus;
  project: string | null;
  node_count: number;
  recorded_at: string;
  /** Earliest node start across the run (ISO); null when no node has timing. */
  started_at: string | null;
  /** Latest node end across the run (ISO); null when no node has finished. */
  ended_at: string | null;
  /** A/B pairing: shared id linking the two arms; null for a normal run. */
  ab_pair_id: string | null;
  /** Which arm of the pair this run is — "a" or "b"; null if not paired. */
  ab_arm: string | null;
  /** Display label for the arm's substituted model (e.g. "cursor/composer-2.5"). */
  ab_label: string | null;
  /**
   * Which door the run came in through: "ui" | "mcp" | "linear-webhook" |
   * "linear-poller", or the coarse "linear" on rows written before the split.
   * Null on runs from before any of this was recorded.
   */
  trigger_source: string | null;
  /**
   * Who asked for the run, as `Name <email>` — either half may be missing.
   * Null when nobody was identified.
   */
  trigger_actor: string | null;
  /**
   * The trigger (Linear trigger, webhook or schedule) that started the run,
   * when one did. Null when a person or another part of the harness did.
   */
  trigger_id?: string | null;
  /** The workflow inputs the run was started with, by name, as text. */
  inputs?: Record<string, string> | null;
  /**
   * Their harness account id. Null when the person has no account here (a
   * colleague who works only in Linear); `trigger_actor` still names them.
   */
  triggered_by: string | null;
}
/** One (project, day, status) tally from the runs summary endpoint. */
export interface RunDailyCount {
  project: string | null;
  day: string; // ISO timestamp at UTC midnight
  status: "completed" | "failed" | "cancelled";
  count: number;
}

/** A persisted per-node row (matches `PersistedNode`). */
export interface PersistedNode {
  node_id: string;
  ordinal: number;
  status: NodeStatus;
  provider: string | null;
  model: string | null;
  output: string;
  iterations: number;
  converged: boolean | null;
  note: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  cache_read: number | null;
  cache_write: number | null;
  started_at: string | null;
  ended_at: string | null;
  artifact_content: string | null;
}

/** A run plus its task spec, node rows, and topology (matches `RunDetail`). */
export interface RunDetail extends RunSummary {
  nodes: PersistedNode[];
  graph: NodeMeta[];
}

/** Per-node execution record carried in `node_finished` events (`NodeRun`). */
export interface NodeRun {
  id: string;
  status: NodeStatus;
  provider: string | null;
  model: string | null;
  output: string;
  usage: Usage;
  iterations: number;
  converged: boolean | null;
  note: string | null;
  artifact_content?: string | null;
  started_at?: string | null;
  ended_at?: string | null;
}

/** Live run events (SSE). Discriminated on `type`. */
export type RunEvent =
  | {
      type: "run_started";
      workflow: string;
      total_nodes: number;
      nodes: NodeMeta[];
    }
  | {
      type: "node_started";
      node_id: string;
      provider: string | null;
      model: string | null;
    }
  | { type: "node_finished"; node: NodeRun }
  | { type: "node_progress"; node_id: string; activity: Activity }
  | { type: "run_finished"; status: RunStatus };

/**
 * What kind of live activity a line is (matches `harness_dag::ActivityKind`),
 * so the UI renders it as a distinct card:
 * - `text` — assistant prose or a `📋`/`🔁` progress marker;
 * - `tool` — a tool call (`text` = tool name, `detail` = input summary);
 * - `tool_result` — a tool's output (`detail` = a snippet).
 */
export type ActivityKind = "text" | "tool" | "tool_result";

/** One live activity (matches `harness_dag::Activity`). */
export interface Activity {
  kind: ActivityKind;
  /** Primary line: assistant text, or a tool name for `tool`. */
  text: string;
  /** Secondary detail: tool input summary or result snippet; absent for text. */
  detail?: string | null;
  /** Tool-call correlation id: pairs a `tool` with its `tool_result` (and lets
   * the UI time it). Absent for text / unidentified tools. */
  tool_id?: string | null;
  /** Whether a `tool_result` reported failure (✗ vs ✓). Absent/false otherwise. */
  is_error?: boolean;
  /** When this activity was recorded (ISO). Populated by the activity poll from
   * the row's `created_at`, so paired tool calls/results can show elapsed time.
   * Frontend-only — never sent on the live `Activity` itself. */
  ts?: string | null;
}

/**
 * One durable activity row (matches `harness_persist::ActivityEvent`). The
 * append-only backing for the live feed; the UI pages through these by `id`
 * (the cursor) via `GET /api/runs/{id}/activity?after=<id>`. The `kind`/`text`/
 * `detail` fields are exactly an [`Activity`] plus the row's id/node/time.
 */
export interface ActivityEvent extends Activity {
  id: number;
  node_id: string;
  created_at: string;
}

/** One page of activity replay: the new lines plus the cursor to poll next. */
export interface ActivityPage {
  events: ActivityEvent[];
  last: number;
}

export interface CreateRunRequest {
  workflow: string;
  /** Names the task (exposed to nodes as `$TASK_TITLE`). */
  title?: string;
  /** The task spec — `$ARGUMENTS` / `$USER_MESSAGE` / `$TASK_DESCRIPTION`. */
  description?: string;
  real?: boolean;
  base_branch?: string | null;
  /** Project to run within; its repo checkout becomes the workspace. */
  project?: string | null;
  /** Values for the workflow's declared inputs, by name. */
  inputs?: Record<string, string | number | boolean>;
}

export interface CreateRunResponse {
  run_id: string;
}

/** A provider+model reference (matches the server `ModelRef`). */
export interface ModelRef {
  provider: string;
  model: string;
}

/**
 * Trigger an A/B pair: two runs of one task where the `swap_from` steps use
 * `variant_a` (arm A) vs `variant_b` (arm B). Matches the server
 * `CreateRunPairRequest`.
 */
export interface CreateRunPairRequest {
  workflow: string;
  title?: string;
  description?: string;
  real?: boolean;
  base_branch?: string | null;
  project?: string | null;
  swap_from: ModelRef;
  variant_a: ModelRef;
  variant_b: ModelRef;
}

export interface CreateRunPairResponse {
  pair_id: string;
  run_id_a: string;
  run_id_b: string;
}

/** A pairwise quality verdict from the `judge-ab` workflow. */
export interface AbVerdict {
  winner: "a" | "b" | "tie";
  score_a: number;
  score_b: number;
  reasoning: string;
  /** % of arm A's final change produced by the shared late reviewers (gpt/sonnet). */
  review_share_a?: number;
  /** % of arm B's final change produced by the shared late reviewers. */
  review_share_b?: number;
  /** Whether the cheap implementer carried the work, or the reviewers rescued it. */
  review_assessment?: string;
  /** Arm A: how completely/correctly the implementer fulfilled its plan (0–100). */
  plan_fidelity_a?: number;
  /** Arm B: how completely/correctly the implementer fulfilled its plan (0–100). */
  plan_fidelity_b?: number;
  /** Whether each implementer executed its plan faithfully, or left gaps. */
  plan_assessment?: string;
}

/** The judge run for a pair: its run id, status, and parsed verdict (if done). */
export interface AbJudge {
  run_id: string;
  status: RunStatus | string;
  verdict: AbVerdict | null;
}

/** Both arms of an A/B pair (`GET /api/runs/pair/{id}`), ordered a → b. */
export interface RunPairResponse {
  pair_id: string;
  runs: RunDetail[];
  /** The quality judgement, once one has been requested; null otherwise. */
  judge: AbJudge | null;
}

/** `POST /api/runs/pair/{id}/judge` body — optional judge-model override. */
export interface JudgePairRequest {
  judge_model?: ModelRef;
}

export interface JudgePairResponse {
  judge_run_id: string;
}

/**
 * A unified, render-ready view of a single node: topology (depends_on) merged
 * with the latest known status, timing, provider/model and token usage. Built
 * by the graph from either a persisted `RunDetail` or accumulated live events.
 */
export interface NodeView {
  id: string;
  depends_on: string[];
  /** A route node's exit names, in order; empty for other nodes. */
  routes: string[];
  /** The node's `when:` (which route exit(s) lead to it), if any. */
  when: string | null;
  status: NodeStatus;
  provider: string | null;
  model: string | null;
  iterations: number;
  usage: Usage;
  note: string | null;
  output: string;
  started_at: string | null;
  ended_at: string | null;
  /** Category id (from the DAG topology), for overview grouping/colouring. */
  category: string | null;
  /** The group the step is drawn in (from the DAG topology), if any. */
  group: string | null;
  artifact: string | null;
  artifact_content: string | null;
  /** Latest activity shown while the node is running (cleared when the node
   * starts or finishes). */
  activity: Activity | null;
  /** Accumulated activity feed (deduped, capped) shown in the inspect dialog
   * while the node runs. Cleared when the node starts or finishes. */
  activityLog: Activity[];
  /** Live-only progress while the node runs, parsed from progress markers and
   * sticky across activity updates (so it persists between markers), cleared
   * when the node starts or finishes. Two kinds: `task` — the implement step's
   * `📋 n/N` plan-task counter; `loop` — a review/verify loop's `🔁 n/N`
   * iteration counter, where `total` is the *max* (the loop stops early when it
   * converges). Null when the step reports no progress. */
  liveProgress: { done: number; total: number; kind: "task" | "loop" } | null;
}
