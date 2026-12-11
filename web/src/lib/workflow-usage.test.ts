import { describe, expect, it } from "vitest";
import {
  isUnused,
  sortWorkflows,
  starterGroups,
  usageText,
} from "@/lib/workflow-usage";
import type { WorkflowSummary, WorkflowUsage } from "@/types/authoring";

const NOW = Date.parse("2026-12-11T12:00:00Z");
const daysAgo = (n: number) => new Date(NOW - n * 86_400_000).toISOString();

function usage(last: number | null, recent = 0): WorkflowUsage {
  return {
    runs: last === null ? 0 : Math.max(1, recent),
    recent_runs: recent,
    recent_days: 30,
    ...(last === null ? {} : { last_run_at: daysAgo(last) }),
  };
}

function wf(
  name: string,
  over: Partial<WorkflowSummary> = {},
): WorkflowSummary {
  return {
    name,
    source: "project",
    description: null,
    node_count: 1,
    overrides_bundled: false,
    ...over,
  };
}

describe("isUnused", () => {
  it("is a custom workflow that never ran or last ran long ago", () => {
    expect(isUnused(wf("a", { usage: usage(null) }), NOW)).toBe(true);
    expect(isUnused(wf("a", { usage: usage(90) }), NOW)).toBe(true);
    expect(isUnused(wf("a", { usage: usage(10, 1) }), NOW)).toBe(false);
  });

  it("is not one that something switched on still starts", () => {
    const starter = { kind: "schedule", name: "Nightly" } as const;
    const on = [{ ...starter, enabled: true }];
    const off = [{ ...starter, enabled: false }];
    expect(isUnused(wf("a", { usage: usage(null), starters: on }), NOW)).toBe(
      false,
    );
    expect(isUnused(wf("a", { usage: usage(null), starters: off }), NOW)).toBe(
      true,
    );
  });

  it("is never a built-in, nor a workflow with no history to judge by", () => {
    expect(
      isUnused(wf("a", { source: "bundled", usage: usage(null) }), NOW),
    ).toBe(false);
    expect(isUnused(wf("a"), NOW)).toBe(false);
  });
});

describe("usageText", () => {
  it("says when it last ran and how often lately", () => {
    expect(usageText(usage(null), NOW)).toBe("Never run");
    expect(usageText(usage(0, 1), NOW)).toBe("Ran today · 1 run in 30 days");
    expect(usageText(usage(3, 12), NOW)).toBe(
      "Ran 3 days ago · 12 runs in 30 days",
    );
    expect(usageText(usage(45), NOW)).toBe("Ran 45 days ago");
  });
});

describe("sortWorkflows", () => {
  const list = [
    wf("a", { usage: usage(5, 1) }),
    wf("b", { usage: usage(null) }),
    wf("c", { usage: usage(1, 1) }),
    wf("d", { usage: usage(null) }),
  ];
  const names = (ws: WorkflowSummary[]) => ws.map((w) => w.name).join("");

  it("orders by last run either way, a never-run one being the stalest", () => {
    expect(names(sortWorkflows(list, "name"))).toBe("abcd");
    expect(names(sortWorkflows(list, "recent"))).toBe("cabd");
    expect(names(sortWorkflows(list, "stale"))).toBe("bdac");
  });
});

describe("starterGroups", () => {
  it("counts each kind and dims one that is all switched off", () => {
    const groups = starterGroups([
      { kind: "schedule", name: "Nightly", project: "shop", enabled: false },
      { kind: "trigger", name: "On label", project: "shop", enabled: true },
      { kind: "trigger", name: "Webhook", enabled: false },
    ]);
    expect(groups.map((g) => [g.label, g.enabled])).toEqual([
      ["2 triggers", true],
      ["1 schedule", false],
    ]);
    expect(groups[0].detail).toBe("On label (shop)\nWebhook, off");
  });
});
