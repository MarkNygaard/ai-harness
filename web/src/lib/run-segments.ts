import type { RunSummary } from "@/types/run";

/**
 * A task's runs, with back-to-back runs of the same workflow folded into one.
 *
 * A task is every run sharing a title, which for a Linear issue is its build,
 * revisions and merge: a handful of different workflows. A scheduled job that
 * keeps its title runs the same workflow dozens of times a day, and one label
 * per run pushed the row's title out and the labels past the card's edge.
 * Folded, that job is one label with a count, and an issue's journey still
 * reads build → revise → merge.
 */
export interface RunSegment {
  workflow: string;
  /** Chronological, oldest first, like the task's own runs. */
  runs: RunSummary[];
  /** The newest run: the one the label shows and opens. */
  latest: RunSummary;
}

export function runSegments(runs: RunSummary[]): RunSegment[] {
  const segments: RunSegment[] = [];
  for (const run of runs) {
    const last = segments[segments.length - 1];
    if (last && last.workflow === run.workflow_name) {
      last.runs.push(run);
      last.latest = run;
    } else {
      segments.push({ workflow: run.workflow_name, runs: [run], latest: run });
    }
  }
  return segments;
}

/** "12 runs: 10 completed, 2 failed", most common status first. */
export function describeSegment(segment: RunSegment): string {
  const counts = new Map<string, number>();
  for (const r of segment.runs)
    counts.set(r.status, (counts.get(r.status) ?? 0) + 1);
  const parts = [...counts.entries()]
    .sort((a, b) => b[1] - a[1])
    .map(([status, n]) => `${n} ${status}`);
  return `${segment.runs.length} runs: ${parts.join(", ")}`;
}
