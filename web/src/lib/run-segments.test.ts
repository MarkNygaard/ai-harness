import { describe, expect, it } from "vitest";
import { describeSegment, runSegments } from "./run-segments";
import type { RunSummary } from "@/types/run";

const run = (id: string, workflow_name: string, status = "completed") =>
  ({ id, workflow_name, status }) as RunSummary;

describe("runSegments", () => {
  it("folds back-to-back runs of one workflow and keeps the newest", () => {
    const segs = runSegments([
      run("1", "resolve-conflicts"),
      run("2", "resolve-conflicts", "failed"),
      run("3", "resolve-conflicts"),
    ]);
    expect(segs).toHaveLength(1);
    expect(segs[0].runs.map((r) => r.id)).toEqual(["1", "2", "3"]);
    expect(segs[0].latest.id).toBe("3");
  });

  it("keeps an issue's journey in order, one label per step", () => {
    const segs = runSegments([
      run("1", "task"),
      run("2", "revise-task"),
      run("3", "revise-task"),
      run("4", "task-merge"),
    ]);
    expect(segs.map((s) => [s.workflow, s.runs.length])).toEqual([
      ["task", 1],
      ["revise-task", 2],
      ["task-merge", 1],
    ]);
  });

  it("does not fold the same workflow across another one", () => {
    const segs = runSegments([
      run("1", "task"),
      run("2", "review-pr"),
      run("3", "task"),
    ]);
    expect(segs.map((s) => s.workflow)).toEqual(["task", "review-pr", "task"]);
  });

  it("describes the statuses, most common first", () => {
    const [seg] = runSegments([
      run("1", "w", "failed"),
      run("2", "w"),
      run("3", "w"),
    ]);
    expect(describeSegment(seg)).toBe("3 runs: 2 completed, 1 failed");
  });
});
