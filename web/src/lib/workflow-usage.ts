/**
 * Which workflows are in use: when each last ran and what is set up to start
 * it. Read by the workflows page to point out the ones nobody uses.
 */
import type {
  WorkflowStarter,
  WorkflowSummary,
  WorkflowUsage,
} from "@/types/authoring";

/** No run for this long, and nothing set up to start it: unused. */
export const UNUSED_AFTER_DAYS = 60;

const DAY_MS = 86_400_000;

/** When it last ran, in ms since the epoch; `null` when it never has. */
export function lastRunMs(usage: WorkflowUsage | undefined): number | null {
  if (!usage?.last_run_at) return null;
  const ms = Date.parse(usage.last_run_at);
  return Number.isNaN(ms) ? null : ms;
}

/**
 * Nothing would miss this workflow: it has not run in `UNUSED_AFTER_DAYS`
 * days and no switched-on trigger, schedule, Linear binding or other workflow
 * starts it.
 *
 * Only a workflow that can be deleted is ever unused, so a built-in never is.
 * Nor is one whose run history is unknown: that is no evidence either way.
 */
export function isUnused(wf: WorkflowSummary, now: number): boolean {
  if (wf.source !== "project" || !wf.usage) return false;
  if (wf.starters?.some((s) => s.enabled)) return false;
  const last = lastRunMs(wf.usage);
  return last === null || now - last > UNUSED_AFTER_DAYS * DAY_MS;
}

/** "Never run", "Ran today", "Ran 3 days ago · 12 runs in 30 days". */
export function usageText(usage: WorkflowUsage, now: number): string {
  const last = lastRunMs(usage);
  if (last === null) return "Never run";
  const days = Math.floor(Math.max(0, now - last) / DAY_MS);
  const when =
    days === 0 ? "today" : days === 1 ? "yesterday" : `${days} days ago`;
  if (usage.recent_runs === 0) return `Ran ${when}`;
  const runs = `${usage.recent_runs} run${usage.recent_runs === 1 ? "" : "s"}`;
  return `Ran ${when} · ${runs} in ${usage.recent_days} days`;
}

export type WorkflowSort = "name" | "recent" | "stale";

/**
 * The workflows in the chosen order. `recent` puts the latest run first and
 * `stale` the longest-idle first; a workflow that never ran is the stalest.
 * Ties, and `name`, keep the order given, which is the server's by name.
 */
export function sortWorkflows(
  workflows: WorkflowSummary[],
  sort: WorkflowSort,
): WorkflowSummary[] {
  if (sort === "name") return workflows;
  const at = (wf: WorkflowSummary) => lastRunMs(wf.usage) ?? -Infinity;
  const sign = sort === "recent" ? -1 : 1;
  return workflows
    .map((wf, i) => ({ wf, i }))
    .sort((a, b) => {
      const d = at(a.wf) - at(b.wf);
      return d === 0 || Number.isNaN(d) ? a.i - b.i : sign * d;
    })
    .map(({ wf }) => wf);
}

const KIND_LABEL: Record<WorkflowStarter["kind"], [string, string]> = {
  trigger: ["trigger", "triggers"],
  schedule: ["schedule", "schedules"],
  linear: ["Linear binding", "Linear bindings"],
  workflow: ["workflow", "workflows"],
};

export interface StarterGroup {
  kind: WorkflowStarter["kind"];
  /** "2 triggers", "1 schedule". */
  label: string;
  /** One line per starter, for a tooltip: "Nightly audit (shop), off". */
  detail: string;
  /** False when every one of them is switched off. */
  enabled: boolean;
}

/** A workflow's starters, one entry per kind, in a fixed order. */
export function starterGroups(starters: WorkflowStarter[]): StarterGroup[] {
  const kinds = ["trigger", "schedule", "linear", "workflow"] as const;
  return kinds.flatMap((kind) => {
    const of = starters.filter((s) => s.kind === kind);
    if (of.length === 0) return [];
    const [one, many] = KIND_LABEL[kind];
    return [
      {
        kind,
        label: `${of.length} ${of.length === 1 ? one : many}`,
        detail: of
          .map(
            (s) =>
              s.name +
              (s.project ? ` (${s.project})` : "") +
              (s.enabled ? "" : ", off"),
          )
          .join("\n"),
        enabled: of.some((s) => s.enabled),
      },
    ];
  });
}
