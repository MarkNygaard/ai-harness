import Dagre from "@dagrejs/dagre";
import { type Edge, type Node, MarkerType, Position } from "@xyflow/react";
import type { NodeStatus, NodeView } from "@/types/run";
import { exitsOfWhen } from "@/components/editor/graph";
import { boxId, foldedId, membersByGroup } from "@/lib/step-groups";
import { usageCost } from "@/lib/cost";
import { elapsedMs, statusColor, totalTokens } from "./format";

export const NODE_WIDTH = 224;
export const NODE_HEIGHT = 72;
/** Height of one route exit row under a route node's card. */
export const EXIT_ROW_HEIGHT = 20;

export interface RunNodeData extends Record<string, unknown> {
  view: NodeView;
  /** The exit a finished route node took, if its output says. */
  taken: string | null;
}

/** A group of steps, as its folded single step or as the box around them. */
export interface GroupData extends Record<string, unknown> {
  name: string;
  views: NodeView[];
}

/** A node's rendered height: route nodes grow one row per exit. */
export function nodeHeight(v: NodeView): number {
  return v.routes.length
    ? NODE_HEIGHT + v.routes.length * EXIT_ROW_HEIGHT
    : NODE_HEIGHT;
}

/** The route a route node's output (`{"route": "<name>", …}`) names. */
export function takenRoute(v: NodeView): string | null {
  if (!v.routes.length || !v.output) return null;
  try {
    const route = (JSON.parse(v.output) as { route?: unknown }).route;
    return typeof route === "string" && v.routes.includes(route) ? route : null;
  } catch {
    return null;
  }
}

/** Each group's steps on this run, in the order the groups first appear. */
export function groupsOf(views: NodeView[]): Map<string, NodeView[]> {
  return membersByGroup(views, (v) => v.group);
}

/**
 * The groups a run opens unfolded: the ones holding a step that is running or
 * has failed, which is where somebody opening the run wants to look. The rest
 * start folded.
 */
export function openByDefault(views: NodeView[]): Set<string> {
  const open = new Set<string>();
  for (const v of views)
    if (v.group && (v.status === "running" || v.status === "failed"))
      open.add(v.group);
  return open;
}

const DONE: ReadonlySet<NodeStatus> = new Set([
  "success",
  "failed",
  "skipped",
  "cancelled",
]);

export interface GroupSummary {
  /** One status for the whole group, for its colour. */
  status: NodeStatus;
  done: number;
  total: number;
  /** The steps running now. */
  running: NodeView[];
  /** First start to last end, or to `now` while a step is unfinished. */
  elapsed: number | null;
  tokens: number;
  /** Notional cost so far, each step priced at its own model. */
  cost: number;
}

/** What a folded group shows in place of its steps. */
export function summarize(views: NodeView[], now: number): GroupSummary {
  const has = (s: NodeStatus) => views.some((v) => v.status === s);
  const done = views.filter((v) => DONE.has(v.status)).length;
  const status: NodeStatus = has("running")
    ? "running"
    : has("failed")
      ? "failed"
      : has("cancelled")
        ? "cancelled"
        : done < views.length
          ? // Between two steps nothing is running, but the group is under way.
            done > 0
            ? "running"
            : "pending"
          : has("success")
            ? "success"
            : "skipped";
  const starts = views
    .map((v) => v.started_at)
    .filter((s): s is string => !!s)
    .sort();
  const ends = views
    .map((v) => v.ended_at)
    .filter((s): s is string => !!s)
    .sort();
  const finished = done === views.length && ends.length > 0;
  return {
    status,
    done,
    total: views.length,
    running: views.filter((v) => v.status === "running"),
    elapsed: elapsedMs(
      starts[0] ?? null,
      finished ? ends[ends.length - 1] : null,
      now,
    ),
    tokens: views.reduce((sum, v) => sum + totalTokens(v.usage), 0),
    cost: views.reduce((sum, v) => sum + usageCost(v.model, v.usage), 0),
  };
}

type FlowNode = Node<RunNodeData> | Node<GroupData>;

/**
 * Compute a left-to-right Dagre layout for a run's nodes. Edges come from each
 * node's `depends_on`; a step behind a route node gets one edge per exit its
 * `when:` names, leaving from that exit's handle, as in the editor. An edge is
 * "active" when its downstream node is running (drives the animated
 * highlight).
 *
 * A group named in `folded` is drawn as one step carrying its members' edges;
 * any other group gets a box around its steps. Pure — deterministic for a
 * given input.
 */
export function layoutRun(
  views: NodeView[],
  folded: ReadonlySet<string> = new Set(),
): {
  nodes: FlowNode[];
  edges: Edge[];
} {
  const g = new Dagre.graphlib.Graph({ compound: true }).setDefaultEdgeLabel(
    () => ({}),
  );
  g.setGraph({
    rankdir: "LR",
    nodesep: 28,
    ranksep: 64,
    marginx: 24,
    marginy: 24,
  });

  const byId = new Map(views.map((v) => [v.id, v]));
  const taken = new Map(views.map((v) => [v.id, takenRoute(v)]));
  const groups = groupsOf(views);
  const isFolded = (v: NodeView) => !!v.group && folded.has(v.group);
  /** Where a step is drawn: itself, or its folded group's single step. */
  const owner = (v: NodeView) => (isFolded(v) ? foldedId(v.group!) : v.id);

  for (const [name, members] of groups) {
    if (folded.has(name)) {
      g.setNode(foldedId(name), { width: NODE_WIDTH, height: NODE_HEIGHT });
    } else {
      g.setNode(boxId(name), {});
      for (const v of members) g.setParent(v.id, boxId(name));
    }
  }
  for (const v of views)
    if (!isFolded(v))
      g.setNode(v.id, { width: NODE_WIDTH, height: nodeHeight(v) });

  // One drawn edge per pair of ends and exit; folding can land several real
  // edges on the same one.
  const drawn = new Map<
    string,
    {
      source: string;
      target: string;
      handle: string | undefined;
      active: boolean;
      passed: boolean;
    }
  >();
  for (const v of views) {
    const exits = exitsOfWhen(v.when ?? undefined) ?? [];
    for (const dep of v.depends_on) {
      const from = byId.get(dep);
      if (!from) continue; // tolerate dangling refs
      const source = owner(from);
      const target = owner(v);
      if (source === target) continue; // inside a folded group
      g.setEdge(source, target);
      const routes = exits
        .filter(([s, r]) => s === dep && from.routes.includes(r))
        .map(([, r]) => r);
      const through: Array<string | undefined> = routes.length
        ? routes
        : [undefined];
      for (const route of through) {
        const active = v.status === "running";
        // Once the route has decided, the exits it didn't take fade further.
        const decided = taken.get(dep);
        const passed =
          route === undefined || decided == null || decided === route;
        // A folded group has one way out, whatever exit the edge left by.
        const handle = isFolded(from) ? undefined : route;
        const id =
          handle === undefined
            ? `${source}->${target}`
            : `${source}.${handle}->${target}`;
        const hit = drawn.get(id);
        if (hit) {
          hit.active ||= active;
          hit.passed ||= passed;
        } else {
          drawn.set(id, { source, target, handle, active, passed });
        }
      }
    }
  }

  const edges: Edge[] = [...drawn].map(
    ([id, { source, target, handle, active, passed }]) => ({
      id,
      source,
      target,
      sourceHandle: handle,
      animated: active,
      style: {
        stroke: active ? statusColor("running") : "var(--muted-foreground)",
        strokeWidth: active ? 2 : 1.5,
        opacity: active ? 0.9 : passed ? 0.35 : 0.15,
      },
      markerEnd: {
        type: MarkerType.ArrowClosed,
        width: 14,
        height: 14,
        color: active ? statusColor("running") : "var(--muted-foreground)",
      },
    }),
  );

  Dagre.layout(g);

  const at = (id: string, width: number, height: number) => {
    const pos = g.node(id);
    return {
      x: (pos?.x ?? 0) - width / 2,
      y: (pos?.y ?? 0) - height / 2,
    };
  };
  const nodes: FlowNode[] = [];
  // Boxes first: they sit behind the steps they hold.
  for (const [name, members] of groups) {
    if (folded.has(name)) continue;
    const box = g.node(boxId(name));
    const width = box?.width ?? 0;
    const height = box?.height ?? 0;
    nodes.push({
      id: boxId(name),
      type: "groupBox",
      position: at(boxId(name), width, height),
      data: { name, views: members },
      width,
      height,
      draggable: false,
      selectable: false,
      zIndex: -1,
      // Only its header takes clicks; the rest lets the canvas pan.
      style: { pointerEvents: "none" },
    });
  }
  for (const [name, members] of groups) {
    if (!folded.has(name)) continue;
    nodes.push({
      id: foldedId(name),
      // Not "group": that is one of React Flow's own types, with its own styles.
      type: "foldedGroup",
      position: at(foldedId(name), NODE_WIDTH, NODE_HEIGHT),
      data: { name, views: members },
      sourcePosition: Position.Right,
      targetPosition: Position.Left,
      draggable: false,
    });
  }
  for (const v of views) {
    if (isFolded(v)) continue;
    nodes.push({
      id: v.id,
      type: "run",
      position: at(v.id, NODE_WIDTH, nodeHeight(v)),
      data: { view: v, taken: taken.get(v.id) ?? null },
      sourcePosition: Position.Right,
      targetPosition: Position.Left,
      draggable: false,
    });
  }

  return { nodes, edges };
}
