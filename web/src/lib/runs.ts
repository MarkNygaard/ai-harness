/**
 * Data layer for the control-plane **runs** API.
 *
 * - `useRuns()`        — poll `GET /api/runs` for the list view.
 * - `useRunDetail(id)` — `GET /api/runs/{id}` (404s until a run finishes, since
 *                        runs persist on completion; we poll so it appears).
 * - `useCreateRun()`   — `POST /api/runs`.
 * - `useRunStream()`   — low-level SSE reader of `GET /api/runs/{id}/stream`.
 * - `useRunView(id)`   — the combined, render-ready view: persisted detail when
 *                        available, otherwise the live accumulator fed by SSE.
 */
import { useCallback, useEffect, useMemo, useReducer, useRef } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch, apiJson } from "./api";
import type {
  Activity,
  ActivityPage,
  CreateRunPairRequest,
  CreateRunPairResponse,
  CreateRunRequest,
  CreateRunResponse,
  JudgePairRequest,
  JudgePairResponse,
  ModelRef,
  NodeMeta,
  NodeStatus,
  NodeView,
  RunDailyCount,
  RunDetail,
  RunEvent,
  RunPairResponse,
  RunStatus,
  RunSummary,
} from "@/types/run";

const EMPTY_USAGE = {
  input: null,
  output: null,
  cache_read: null,
  cache_write: null,
};

/**
 * How far along a node is, for merging the live stream with persisted state.
 * pending < running < terminal. Equal rank → prefer the persisted row (it
 * carries the finished output/usage the live event may lack).
 */
const STATUS_RANK: Record<NodeStatus, number> = {
  pending: 0,
  running: 1,
  success: 2,
  failed: 2,
  skipped: 2,
  cancelled: 2,
};

interface RunsListOptions {
  project?: string | null;
  unassigned?: boolean;
}

function runsListPath({
  project,
  unassigned = false,
}: RunsListOptions): string {
  const params = new URLSearchParams();
  if (unassigned) {
    params.set("unassigned", "true");
  } else if (project) {
    params.set("project", project);
  }
  const query = params.toString();
  return query ? `/api/runs?${query}` : "/api/runs";
}

export function useRuns({
  project = null,
  unassigned = false,
}: RunsListOptions = {}) {
  return useQuery<RunSummary[], Error>({
    queryKey: ["runs", project, unassigned],
    queryFn: ({ signal }) =>
      apiJson<RunSummary[]>(runsListPath({ project, unassigned }), { signal }),
    refetchInterval: 5_000,
  });
}

export function useRunsSummary(days = 14) {
  return useQuery<RunDailyCount[], Error>({
    queryKey: ["runs-summary", days],
    queryFn: ({ signal }) =>
      apiJson<RunDailyCount[]>(`/api/runs/summary?days=${days}`, { signal }),
    refetchInterval: 10_000,
  });
}

export function useRunDetail(id: string | null, live: boolean) {
  return useQuery<RunDetail, Error>({
    queryKey: ["run", id],
    queryFn: ({ signal }) => apiJson<RunDetail>(`/api/runs/${id}`, { signal }),
    enabled: !!id,
    // While a run may still be executing, poll so the persisted detail appears
    // as soon as it finishes; a missing run simply 404s until then.
    retry: false,
    refetchInterval: live ? 4_000 : false,
  });
}

export function useCreateRun() {
  const qc = useQueryClient();
  return useMutation<CreateRunResponse, Error, CreateRunRequest>({
    mutationFn: (body) =>
      apiJson<CreateRunResponse>("/api/runs", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      }),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["runs"] }),
  });
}

/** The distinct provider+model pairs a workflow uses — the A/B swap candidates. */
export function useWorkflowModels(
  workflow: string | null,
  project: string | null,
) {
  return useQuery<ModelRef[], Error>({
    queryKey: ["workflow-models", workflow, project],
    queryFn: ({ signal }) => {
      const params = new URLSearchParams({ workflow: workflow ?? "" });
      if (project) params.set("project", project);
      return apiJson<ModelRef[]>(`/api/runs/workflow-models?${params}`, {
        signal,
      });
    },
    enabled: !!workflow,
    retry: false,
  });
}

/** `POST /api/runs/pair` — start both arms of an A/B comparison. */
export function useCreateRunPair() {
  const qc = useQueryClient();
  return useMutation<CreateRunPairResponse, Error, CreateRunPairRequest>({
    mutationFn: (body) =>
      apiJson<CreateRunPairResponse>("/api/runs/pair", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      }),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["runs"] }),
  });
}

/** `GET /api/runs/pair/{id}` — both arms with full detail, for the comparison. */
export function useRunPair(pairId: string | null, live: boolean) {
  return useQuery<RunPairResponse, Error>({
    queryKey: ["run-pair", pairId],
    queryFn: ({ signal }) =>
      apiJson<RunPairResponse>(`/api/runs/pair/${pairId}`, { signal }),
    enabled: !!pairId,
    retry: false,
    refetchInterval: live ? 4_000 : false,
  });
}

/** `POST /api/runs/pair/{id}/judge` — score both arms (optional judge model). */
export function useJudgePair(pairId: string | null) {
  const qc = useQueryClient();
  return useMutation<JudgePairResponse, Error, JudgePairRequest>({
    mutationFn: (body) =>
      apiJson<JudgePairResponse>(`/api/runs/pair/${pairId}/judge`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      }),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["run-pair", pairId] }),
  });
}

/** `POST /api/runs/{id}/cancel` — stop a running run. */
export function useCancelRun() {
  const qc = useQueryClient();
  return useMutation<void, Error, string>({
    mutationFn: async (id) => {
      await apiFetch(`/api/runs/${id}/cancel`, { method: "POST" });
    },
    onSuccess: (_data, id) => {
      qc.invalidateQueries({ queryKey: ["runs"] });
      qc.invalidateQueries({ queryKey: ["run", id] });
    },
  });
}

/**
 * `POST /api/runs/{id}/rerun` — start a fresh run of the same workflow + inputs
 * as run `{id}`. Resolves to the new run's id (the original is untouched).
 */
export function useRerunRun() {
  const qc = useQueryClient();
  return useMutation<CreateRunResponse, Error, string>({
    mutationFn: (id) =>
      apiJson<CreateRunResponse>(`/api/runs/${id}/rerun`, { method: "POST" }),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["runs"] }),
  });
}

/** `DELETE /api/runs/{id}` — remove a run from the list. */
export function useDeleteRun() {
  const qc = useQueryClient();
  return useMutation<void, Error, string>({
    mutationFn: async (id) => {
      await apiFetch(`/api/runs/${id}`, { method: "DELETE" });
    },
    onSuccess: () => qc.invalidateQueries({ queryKey: ["runs"] }),
  });
}

/**
 * Read `GET /runs/{id}/stream` as SSE, parsing each `data:` line into a
 * [`RunEvent`] and invoking `onEvent`. `onClose(streaming)` fires once when the
 * stream ends — `streaming=false` means the run was not live (already finished
 * or unknown), the signal to fall back to the persisted detail.
 */
export function useRunStream(
  id: string | null,
  onEvent: (event: RunEvent) => void,
  onClose?: (wasStreaming: boolean) => void,
): void {
  const onEventRef = useRef(onEvent);
  const onCloseRef = useRef(onClose);
  useEffect(() => {
    onEventRef.current = onEvent;
    onCloseRef.current = onClose;
  });

  useEffect(() => {
    if (!id) return;
    const controller = new AbortController();
    let streaming = false;

    (async () => {
      try {
        const resp = await apiFetch(`/api/runs/${id}/stream`, {
          signal: controller.signal,
          headers: { Accept: "text/event-stream" },
        });
        streaming = true;
        if (!resp.body) return;
        const reader = resp.body.getReader();
        const decoder = new TextDecoder();
        let buf = "";
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          buf += decoder.decode(value, { stream: true });
          const parts = buf.split("\n\n");
          buf = parts.pop() ?? "";
          for (const part of parts) {
            const dataLine = part
              .split("\n")
              .find((l) => l.startsWith("data:"));
            if (!dataLine) continue;
            try {
              onEventRef.current(
                JSON.parse(dataLine.slice(5).trim()) as RunEvent,
              );
            } catch {
              // malformed SSE line — skip
            }
          }
        }
      } catch (err) {
        // A 404 (run not streaming) surfaces as ApiError; treat as "not live".
        if (err instanceof Error && err.name === "AbortError") return;
      } finally {
        if (!controller.signal.aborted) onCloseRef.current?.(streaming);
      }
    })();

    return () => controller.abort();
  }, [id]);
}

/** How often to poll the durable activity log while a run is live (ms). */
const ACTIVITY_POLL_MS = 1_500;

/**
 * Poll `GET /runs/{id}/activity` while `enabled`, replaying each new line as a
 * synthetic `node_progress` event into `onEvent` so it flows through the same
 * reducer as the live stream. This is the **durable** source of the progress
 * overlay: unlike the SSE stream it reads from Postgres, so it shows activity
 * regardless of when the page connected, across a refresh, or for a run another
 * process owns. A per-run cursor (`after`) means each poll fetches only what's
 * new; a long backlog is paged until drained.
 */
export function useRunActivity(
  id: string | null,
  enabled: boolean,
  onEvents: (events: RunEvent[]) => void,
): void {
  const onEventsRef = useRef(onEvents);
  useEffect(() => {
    onEventsRef.current = onEvents;
  });
  // Highest activity id seen, so each poll fetches only newer lines. Reset when
  // the run id changes (a new run starts its own log from 0).
  const cursorRef = useRef(0);
  useEffect(() => {
    cursorRef.current = 0;
  }, [id]);

  useEffect(() => {
    if (!id || !enabled) return;
    const controller = new AbortController();
    let inFlight = false;

    const poll = async () => {
      // Skip if a prior poll (e.g. draining a large backlog) is still running,
      // so slow responses can't stack up.
      if (inFlight) return;
      inFlight = true;
      try {
        // Drain the backlog: a page is capped server-side, so keep paging while
        // a full page comes back (a just-opened, long-running step).
        for (;;) {
          const page = await apiJson<ActivityPage>(
            `/api/runs/${id}/activity?after=${cursorRef.current}`,
            { signal: controller.signal },
          );
          if (!page.events.length) break;
          // One batched dispatch per page → one re-render, not one per line.
          onEventsRef.current(
            page.events.map((e) => ({
              type: "node_progress",
              node_id: e.node_id,
              activity: {
                kind: e.kind,
                text: e.text,
                detail: e.detail,
                tool_id: e.tool_id,
                is_error: e.is_error,
                // Carry the row time so paired call/result cards can show elapsed.
                ts: e.created_at,
              },
            })),
          );
          cursorRef.current = page.last;
          if (page.events.length < 1000) break;
        }
      } catch {
        // Transient (network / abort / 503) — just retry on the next tick.
      } finally {
        inFlight = false;
      }
    };

    void poll(); // fetch immediately so activity shows without a tick's delay
    const timer = setInterval(() => void poll(), ACTIVITY_POLL_MS);
    return () => {
      controller.abort();
      clearInterval(timer);
    };
  }, [id, enabled]);
}

// ── Live accumulator ───────────────────────────────────────────────────────

interface LiveState {
  workflow: string | null;
  status: RunStatus;
  nodes: Record<string, NodeView>;
  order: string[];
}

type LiveAction =
  | { type: "event"; event: RunEvent; now: string }
  | { type: "events"; events: RunEvent[]; now: string }
  | { type: "reset" };

function seedNode(meta: NodeMeta): NodeView {
  return {
    id: meta.id,
    depends_on: meta.depends_on,
    routes: meta.routes ?? [],
    when: meta.when ?? null,
    status: "pending",
    provider: null,
    model: null,
    iterations: 0,
    usage: { ...EMPTY_USAGE },
    note: null,
    output: "",
    started_at: null,
    ended_at: null,
    category: meta.category ?? null,
    group: meta.group ?? null,
    artifact: meta.artifact ?? null,
    artifact_content: null,
    activity: null,
    activityLog: [],
    liveProgress: null,
  };
}

/** Max activity lines kept per node in the live feed (oldest dropped). */
const ACTIVITY_LOG_CAP = 200;

/**
 * Parse a progress marker at the start of an activity line into live progress,
 * else null. `📋 n/N` is the implement agent's plan-task counter; `🔁 n/N` is a
 * loop's executor-emitted iteration counter. The leading marker avoids
 * false-matching other "n/m" text in normal activity.
 */
function parseLiveProgress(
  activity: Activity | null,
): { done: number; total: number; kind: "task" | "loop" } | null {
  // Markers ride on text activities; a tool/result line never carries one.
  if (!activity || activity.kind !== "text") return null;
  const m = /^(📋|🔁)\s*(\d+)\s*\/\s*(\d+)/.exec(activity.text);
  if (!m) return null;
  const kind = m[1] === "🔁" ? "loop" : "task";
  const done = Number(m[2]);
  const total = Number(m[3]);
  if (!total || done > total) return null;
  return { done, total, kind };
}

/** Two activities are "the same line" (for dedup) when kind, text, and detail
 * match — so two distinct tool calls (same name, different command) aren't
 * collapsed, but an omp re-emit of the identical line is. */
function sameActivity(a: Activity | undefined, b: Activity): boolean {
  return (
    a !== undefined &&
    a.kind === b.kind &&
    a.text === b.text &&
    (a.detail ?? null) === (b.detail ?? null)
  );
}

/**
 * Reduce live actions into the accumulated view. Pure (now injected). The
 * `events` (plural) action folds a whole batch in one dispatch — used by the
 * activity poll, which can replay a large backlog on load and would otherwise
 * trigger one re-render per line.
 */
export function liveReducer(state: LiveState, action: LiveAction): LiveState {
  if (action.type === "reset") {
    return { workflow: null, status: "running", nodes: {}, order: [] };
  }
  if (action.type === "events") {
    return action.events.reduce(
      (s, event) => reduceEvent(s, event, action.now),
      state,
    );
  }
  return reduceEvent(state, action.event, action.now);
}

/**
 * Record a step in the render order, if it is not there already.
 *
 * `order` used to be set only by `run_started`, which fires once at the very
 * beginning. Any session that connected to the stream *after* that — a page
 * opened mid-run, or a reconnect — therefore had an empty order and fell back
 * to whichever nodes happened to have arrived since, so the graph could render
 * a single step and drop the rest.
 *
 * Execution order is not declaration order, so this is a fallback rather than
 * a substitute: the persisted topology still wins whenever it is available.
 * What it guarantees is that the live path alone never renders *fewer* steps
 * than it has seen.
 */
function withOrder(order: string[], id: string): string[] {
  return order.includes(id) ? order : [...order, id];
}

/** Reduce one live [`RunEvent`] into the accumulated view. Pure (now injected). */
function reduceEvent(
  state: LiveState,
  event: RunEvent,
  now: string,
): LiveState {
  switch (event.type) {
    case "run_started": {
      const nodes: Record<string, NodeView> = {};
      for (const meta of event.nodes) nodes[meta.id] = seedNode(meta);
      return {
        workflow: event.workflow,
        status: "running",
        nodes,
        order: event.nodes.map((n) => n.id),
      };
    }
    case "node_started": {
      const prev =
        state.nodes[event.node_id] ??
        seedNode({ id: event.node_id, depends_on: [] });
      return {
        ...state,
        order: withOrder(state.order, event.node_id),
        nodes: {
          ...state.nodes,
          [event.node_id]: {
            ...prev,
            status: "running",
            provider: event.provider,
            model: event.model,
            started_at: prev.started_at ?? now,
            activity: null,
            activityLog: [],
            liveProgress: null,
          },
        },
      };
    }
    case "node_progress": {
      const prev =
        state.nodes[event.node_id] ??
        seedNode({ id: event.node_id, depends_on: [] });
      // Append to the live feed, skipping a repeat of the last line (omp
      // re-emits the same status line as it ticks) and capping the history.
      const last = prev.activityLog[prev.activityLog.length - 1];
      const activityLog = sameActivity(last, event.activity)
        ? prev.activityLog
        : [...prev.activityLog, event.activity].slice(-ACTIVITY_LOG_CAP);
      // Progress is sticky: only a fresh marker updates it, so the badge
      // persists through the tool-call lines between markers.
      const liveProgress =
        parseLiveProgress(event.activity) ?? prev.liveProgress;
      return {
        ...state,
        order: withOrder(state.order, event.node_id),
        nodes: {
          ...state.nodes,
          [event.node_id]: {
            ...prev,
            activity: event.activity,
            activityLog,
            liveProgress,
          },
        },
      };
    }
    case "node_finished": {
      const n = event.node;
      const prev = state.nodes[n.id] ?? seedNode({ id: n.id, depends_on: [] });
      return {
        ...state,
        order: withOrder(state.order, n.id),
        nodes: {
          ...state.nodes,
          [n.id]: {
            ...prev,
            status: n.status,
            provider: n.provider ?? prev.provider,
            model: n.model ?? prev.model,
            iterations: n.iterations,
            usage: n.usage,
            note: n.note,
            output: n.output,
            started_at: n.started_at ?? prev.started_at,
            ended_at: n.ended_at ?? now,
            artifact_content: n.artifact_content ?? prev.artifact_content,
            activity: null,
            activityLog: [],
            liveProgress: null,
          },
        },
      };
    }
    case "run_finished":
      return { ...state, status: event.status };
    default:
      return state;
  }
}

/**
 * Build render-ready [`NodeView`]s from a persisted [`RunDetail`]. Pure.
 *
 * Seeds from the full DAG **topology** (`detail.graph`) so every declared step
 * shows — not-yet-run ones as `pending` — then overlays each persisted node's
 * status/usage/output. This makes a still-running run (or one triggered
 * out-of-band, where this client never streamed the `run_started` event) render
 * the whole graph on load instead of only finished steps. Falls back to the
 * persisted node rows when no topology is stored (older runs).
 */
export function nodesFromDetail(detail: RunDetail): NodeView[] {
  const byId = new Map(detail.nodes.map((n) => [n.node_id, n]));
  const skeleton = detail.graph.length
    ? detail.graph.map((g) => ({
        id: g.id,
        depends_on: g.depends_on,
        routes: g.routes ?? [],
        when: g.when ?? null,
        category: g.category ?? null,
        group: g.group ?? null,
        artifact: g.artifact ?? null,
      }))
    : detail.nodes.map((n) => ({
        id: n.node_id,
        depends_on: [] as string[],
        routes: [] as string[],
        when: null,
        category: null,
        group: null,
        artifact: null,
      }));
  return skeleton.map(
    ({ id, depends_on, routes, when, category, group, artifact }) => {
      const n = byId.get(id);
      return {
        id,
        depends_on,
        routes,
        when,
        status: n?.status ?? "pending",
        provider: n?.provider ?? null,
        model: n?.model ?? null,
        iterations: n?.iterations ?? 0,
        usage: {
          input: n?.input_tokens ?? null,
          output: n?.output_tokens ?? null,
          cache_read: n?.cache_read ?? null,
          cache_write: n?.cache_write ?? null,
        },
        note: n?.note ?? null,
        output: n?.output ?? "",
        started_at: n?.started_at ?? null,
        ended_at: n?.ended_at ?? null,
        category,
        group,
        artifact: artifact ?? null,
        artifact_content: n?.artifact_content ?? null,
        // Live-only; persisted detail never carries activity.
        activity: null,
        activityLog: [],
        liveProgress: null,
      };
    },
  );
}

export interface RunView {
  workflow: string | null;
  /** The task title (persisted); null until/unless set. */
  title: string | null;
  /** The task spec (persisted); null until/unless set. */
  description: string | null;
  status: RunStatus;
  nodes: NodeView[];
  /** True while the run is executing (driven by SSE, not yet persisted). */
  live: boolean;
  /** Project the run executed in; null for older/CLI runs. */
  project: string | null;
  /** When the run row was last recorded (ISO); null if not yet persisted. */
  recordedAt: string | null;
  /** Who asked for the run (`Name <email>`); null when nobody was identified. */
  triggerActor: string | null;
  /** Which door the run came in through; null on rows predating attribution. */
  triggerSource: string | null;
  /** The trigger that started the run, when one did. */
  triggerId: string | null;
  /** The workflow inputs the run was started with, by name. */
  inputs: Record<string, string> | null;
}

/**
 * The combined run view. The full DAG topology (from the persisted detail, which
 * exists from run-start) is the skeleton; live SSE state and persisted node rows
 * are merged onto it per node. The graph therefore always shows every step and
 * only updates states in place — it never collapses to the subset the live
 * stream happened to observe (e.g. when the page subscribed mid-run).
 */
export function useRunView(id: string | null): RunView {
  const [state, dispatch] = useReducer(liveReducer, {
    workflow: null,
    status: "running",
    nodes: {},
    order: [],
  });
  const qc = useQueryClient();
  const wasRunning = useRef(true);
  // Reset the accumulator when the run id changes.
  useEffect(() => {
    dispatch({ type: "reset" });
    wasRunning.current = true;
  }, [id]);
  // SSE drives node start/finish + run status with low latency. Activity
  // (`node_progress`) now comes from the durable poll below — which works even
  // when the SSE subscription is missed (late connect / refresh / cross-process)
  // — so drop it from the stream to avoid double-feeding the same lines.
  const handleStreamEvent = useCallback((event: RunEvent) => {
    if (event.type === "node_progress") return;
    dispatch({ type: "event", event, now: new Date().toISOString() });
  }, []);
  const handleActivity = useCallback((events: RunEvent[]) => {
    dispatch({ type: "events", events, now: new Date().toISOString() });
  }, []);
  useRunStream(id, handleStreamEvent);
  // When the live stream reports the run is finished, invalidate the cached
  // detail so the UI picks up the final persisted state (including artifact
  // content captured after the workflow completes but before record_run).
  useEffect(() => {
    if (wasRunning.current && state.status !== "running" && id) {
      wasRunning.current = false;
      qc.invalidateQueries({ queryKey: ["run", id] });
    }
    if (state.status === "running") {
      wasRunning.current = true;
    }
  }, [state.status, id, qc]);
  // Keep polling the persisted detail until *either* the live stream or the
  // persisted row reports a terminal status (covers a refresh after finish).
  const liveTerminal = state.status !== "running";
  const detail = useRunDetail(id, !liveTerminal);
  // Poll the durable activity log while the run is live. Stop once *either*
  // signal is terminal: the live stream saw `run_finished`, or — on a refresh
  // where SSE never connected — the persisted row is already terminal.
  const persistedTerminal = detail.data
    ? detail.data.status !== "running"
    : false;
  useRunActivity(id, !(liveTerminal || persistedTerminal), handleActivity);
  return useRunViewMemo(state, detail.data, liveTerminal, id);
}

function useRunViewMemo(
  state: LiveState,
  d: RunDetail | undefined,
  liveTerminal: boolean,
  id: string | null,
): RunView {
  // The steps rendered last time, so a render can never show fewer than the one
  // before it. Held in a ref rather than state: it is a floor on the output, not
  // an input anyone should re-render on.
  const known = useRef<string[]>([]);
  const knownFor = useRef<string | null>(null);
  // A floor is only meaningful within one run — carried across, the previous
  // run's steps would haunt the next one. Cleared during render rather than in
  // an effect, so the first render of a new run is already correct.
  if (knownFor.current !== id) {
    knownFor.current = id;
    known.current = [];
  }
  const keepKnown = useCallback((order: string[]) => {
    const merged = order.length
      ? [...order, ...known.current.filter((id) => !order.includes(id))]
      : known.current;
    known.current = merged;
    return merged;
  }, []);
  return useMemo<RunView>(() => {
    // Persisted view always carries the full topology (unstarted steps included).
    const persisted = d ? nodesFromDetail(d) : [];
    const persistedById = new Map(persisted.map((n) => [n.id, n]));

    // Render order: the full topology when we have it, else the live order.
    //
    // Unioned with whatever was rendered a moment ago, because **a run's
    // topology only ever grows**. Losing a step is always a bug, and the
    // symptom — the graph collapsing to just the running step, restored by a
    // refresh — is indistinguishable from the run itself going wrong. If the
    // persisted detail is briefly unavailable, keeping the steps already on
    // screen is strictly better than dropping them.
    const live = state.order.length ? state.order : Object.keys(state.nodes);
    const order = keepKnown(
      persisted.length ? persisted.map((n) => n.id) : live,
    );

    // Merge per node: keep whichever source is furthest along. Live carries the
    // realtime `running` state; the persisted row carries finished output/usage.
    // Edges always come from the persisted topology (live may have missed
    // `run_started` and so lack depends_on).
    const nodes: NodeView[] = order.map((nid) => {
      const p = persistedById.get(nid);
      const l = state.nodes[nid];
      const chosen =
        p && l
          ? STATUS_RANK[l.status] > STATUS_RANK[p.status]
            ? l
            : p
          : (p ?? l ?? seedNode({ id: nid, depends_on: [] }));
      const depends_on = p?.depends_on ?? chosen.depends_on;
      const routes = p?.routes ?? chosen.routes;
      const when = p ? p.when : chosen.when;
      const group = p ? p.group : chosen.group;
      // `activity`/`activityLog`/`liveProgress` are live-only (the persisted row
      // never carries them). Always take the live node's so a running node shows
      // its progress even when the persisted row — also "running" — wins the
      // status-rank tie above.
      const activity = l?.activity ?? chosen.activity ?? null;
      const activityLog = l?.activityLog?.length
        ? l.activityLog
        : chosen.activityLog;
      const liveProgress = l?.liveProgress ?? chosen.liveProgress ?? null;
      return depends_on === chosen.depends_on &&
        routes === chosen.routes &&
        when === chosen.when &&
        group === chosen.group &&
        activity === chosen.activity &&
        activityLog === chosen.activityLog &&
        liveProgress === chosen.liveProgress
        ? chosen
        : {
            ...chosen,
            depends_on,
            routes,
            when,
            group,
            activity,
            activityLog,
            liveProgress,
          };
    });

    const status = liveTerminal ? state.status : (d?.status ?? state.status);
    return {
      workflow: d?.workflow_name ?? state.workflow ?? null,
      title: d?.title ?? null,
      description: d?.description ?? null,
      status,
      nodes,
      live: status === "running",
      project: d?.project ?? null,
      recordedAt: d?.recorded_at ?? null,
      // Attribution is only ever persisted — the live stream carries node
      // events, not who asked — so this stays null until the detail arrives.
      triggerActor: d?.trigger_actor ?? null,
      triggerSource: d?.trigger_source ?? null,
      triggerId: d?.trigger_id ?? null,
      inputs: d?.inputs ?? null,
    };
  }, [d, state, liveTerminal, keepKnown, id]);
}
