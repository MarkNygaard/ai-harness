import { describe, expect, it } from "vitest";
import { layoutRun, openByDefault, summarize } from "./layout";
import type { NodeView } from "@/types/run";

function view(
  id: string,
  depends_on: string[],
  status: NodeView["status"] = "success",
): NodeView {
  return {
    id,
    depends_on,
    routes: [],
    when: null,
    status,
    provider: null,
    model: null,
    iterations: 1,
    usage: { input: null, output: null, cache_read: null, cache_write: null },
    note: null,
    output: "",
    started_at: null,
    ended_at: null,
    category: null,
    group: null,
    artifact: null,
    artifact_content: null,
    activity: null,
    activityLog: [],
    liveProgress: null,
  };
}

describe("layoutRun", () => {
  it("builds one edge per dependency and positions every node", () => {
    const { nodes, edges } = layoutRun([
      view("a", []),
      view("b", ["a"]),
      view("c", ["a", "b"]),
    ]);
    expect(nodes).toHaveLength(3);
    expect(edges.map((e) => e.id).sort()).toEqual(["a->b", "a->c", "b->c"]);
    // Dagre assigns finite coordinates.
    for (const n of nodes) {
      expect(Number.isFinite(n.position.x)).toBe(true);
      expect(Number.isFinite(n.position.y)).toBe(true);
    }
  });

  it("drops edges to nodes that aren't present", () => {
    const { edges } = layoutRun([view("b", ["ghost"])]);
    expect(edges).toHaveLength(0);
  });

  it("animates edges into a running node", () => {
    const { edges } = layoutRun([view("a", []), view("b", ["a"], "running")]);
    expect(edges[0].animated).toBe(true);
  });

  it("leaves a route node from the exit each step's when: names", () => {
    const kind = {
      ...view("kind", []),
      routes: ["epic", "piece", "skip", "task"],
      output: JSON.stringify({ route: "task", reason: "", by: "rule" }),
    };
    const route = (r: string) => `$kind.output.route == '${r}'`;
    const { nodes, edges } = layoutRun([
      kind,
      { ...view("epic-start", ["kind"]), when: route("epic") },
      {
        ...view("ack", ["kind"]),
        when: `${route("task")} || ${route("piece")}`,
      },
      { ...view("after", ["kind"]) },
    ]);
    const handles = edges
      .map((e) => `${e.sourceHandle ?? "-"}->${e.target}`)
      .sort();
    expect(handles).toEqual([
      "-->after",
      "epic->epic-start",
      "piece->ack",
      "task->ack",
    ]);
    expect(nodes.find((n) => n.id === "kind")?.data.taken).toBe("task");
    // The exit the route didn't take fades behind the one it did.
    const opacity = (id: string) =>
      Number(edges.find((e) => e.id === id)?.style?.opacity);
    expect(opacity("kind.epic->epic-start")).toBeLessThan(
      opacity("kind.task->ack"),
    );
  });

  it("positions every node with nothing folded, as before", () => {
    const { nodes } = layoutRun([view("a", []), view("b", ["a"])]);
    expect(nodes.map((n) => n.type)).toEqual(["run", "run"]);
  });
});

/** a -> (b -> c, b -> d) -> e, with x beside the group. */
function grouped(status: NodeView["status"] = "success"): NodeView[] {
  const inGroup = (v: NodeView): NodeView => ({ ...v, group: "Build" });
  return [
    view("a", []),
    inGroup(view("b", ["a"])),
    inGroup(view("c", ["b"], status)),
    inGroup(view("d", ["b"])),
    view("x", ["a"]),
    view("e", ["c", "d", "x"]),
  ];
}

describe("layoutRun with groups", () => {
  it("draws a folded group as one step carrying its members' edges", () => {
    const { nodes, edges } = layoutRun(grouped(), new Set(["Build"]));
    expect(nodes.map((n) => n.id).sort()).toEqual([
      "a",
      "e",
      "group:Build",
      "x",
    ]);
    // b->c and b->d are inside; c->e and d->e become one edge.
    expect(edges.map((e) => e.id).sort()).toEqual([
      "a->group:Build",
      "a->x",
      "group:Build->e",
      "x->e",
    ]);
  });

  it("animates the edge into a folded group whose step is running", () => {
    const { edges } = layoutRun(grouped("running"), new Set(["Build"]));
    expect(edges.find((e) => e.id === "a->group:Build")?.animated).toBe(false);
    const views = grouped();
    views[1] = { ...views[1], status: "running" };
    const into = layoutRun(views, new Set(["Build"])).edges.find(
      (e) => e.id === "a->group:Build",
    );
    expect(into?.animated).toBe(true);
  });

  it("boxes an unfolded group around its steps and no others", () => {
    const { nodes } = layoutRun(grouped());
    const box = nodes.find((n) => n.id === "group-box:Build");
    expect(box?.type).toBe("groupBox");
    const left = box!.position.x;
    const top = box!.position.y;
    const right = left + (box!.width ?? 0);
    const bottom = top + (box!.height ?? 0);
    const inside = (id: string) => {
      const n = nodes.find((m) => m.id === id)!;
      return (
        n.position.x >= left &&
        n.position.x + 224 <= right &&
        n.position.y >= top &&
        n.position.y + 72 <= bottom
      );
    };
    const apart = (id: string) => {
      const n = nodes.find((m) => m.id === id)!;
      return (
        n.position.x >= right ||
        n.position.x + 224 <= left ||
        n.position.y >= bottom ||
        n.position.y + 72 <= top
      );
    };
    expect(["b", "c", "d"].every(inside)).toBe(true);
    expect(["a", "x", "e"].every(apart)).toBe(true);
    // The box comes before the steps, so it is painted behind them.
    expect(nodes[0].id).toBe("group-box:Build");
  });

  it("leaves a folded group by one exit, and fades it if no route led on", () => {
    const route = (r: string) => `$kind.output.route == '${r}'`;
    const kind: NodeView = {
      ...view("kind", []),
      group: "Intake",
      routes: ["epic", "task"],
      output: JSON.stringify({ route: "task" }),
    };
    const { edges } = layoutRun(
      [
        kind,
        { ...view("epic-start", ["kind"]), when: route("epic") },
        { ...view("build", ["kind"]), when: route("task") },
      ],
      new Set(["Intake"]),
    );
    expect(edges.every((e) => e.sourceHandle === undefined)).toBe(true);
    const opacity = (id: string) =>
      Number(edges.find((e) => e.id === id)?.style?.opacity);
    expect(opacity("group:Intake->epic-start")).toBeLessThan(
      opacity("group:Intake->build"),
    );
  });
});

describe("openByDefault", () => {
  it("opens the group where a step is running or has failed", () => {
    expect([...openByDefault(grouped())]).toEqual([]);
    expect([...openByDefault(grouped("running"))]).toEqual(["Build"]);
    expect([...openByDefault(grouped("failed"))]).toEqual(["Build"]);
  });
});

describe("summarize", () => {
  const at = (iso: string) => Date.parse(iso);
  it("counts finished steps and names what is running", () => {
    const views = grouped("running").filter((v) => v.group === "Build");
    views[2] = { ...views[2], status: "pending" };
    const s = summarize(views, 0);
    expect([s.status, s.done, s.total]).toEqual(["running", 1, 3]);
    expect(s.running.map((v) => v.id)).toEqual(["c"]);
  });

  it("reads as under way between two steps, and as failed once one has", () => {
    const [b, c, d] = grouped().filter((v) => v.group === "Build");
    const pending: NodeView = { ...d, status: "pending" };
    expect(summarize([b, c, pending], 0).status).toBe("running");
    expect(summarize([b, { ...c, status: "failed" }, pending], 0).status).toBe(
      "failed",
    );
    expect(
      summarize(
        [b, c, pending].map((v) => ({ ...v, status: "pending" as const })),
        0,
      ).status,
    ).toBe("pending");
    expect(summarize([b, { ...c, status: "skipped" }], 0).status).toBe(
      "success",
    );
  });

  it("times a group from its first start to its last end", () => {
    const [b, c] = grouped().filter((v) => v.group === "Build");
    const first = {
      ...b,
      started_at: "2026-01-01T00:00:00Z",
      ended_at: "2026-01-01T00:01:00Z",
    };
    const second = {
      ...c,
      started_at: "2026-01-01T00:01:00Z",
      ended_at: "2026-01-01T00:03:00Z",
    };
    expect(summarize([first, second], 0).elapsed).toBe(180_000);
    // Still going: measured to now.
    const going = { ...second, status: "running" as const, ended_at: null };
    expect(summarize([first, going], at("2026-01-01T00:02:00Z")).elapsed).toBe(
      120_000,
    );
  });
});
