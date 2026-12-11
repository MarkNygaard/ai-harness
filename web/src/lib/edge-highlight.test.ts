import { describe, expect, it } from "vitest";
import { MarkerType, type Edge } from "@xyflow/react";
import { highlightEdges } from "./edge-highlight";

const edge = (source: string, target: string, stroke: string): Edge => ({
  id: `${source}->${target}`,
  source,
  target,
  style: { stroke, strokeWidth: 1.5, opacity: 0.5 },
  markerEnd: { type: MarkerType.ArrowClosed, color: stroke },
});
const MUTED = "var(--muted-foreground)";
const EDGES = [
  edge("a", "b", MUTED),
  edge("b", "c", MUTED),
  edge("c", "d", MUTED),
];

describe("highlightEdges", () => {
  it("returns the edges as given when no step is picked, or it has none", () => {
    expect(highlightEdges(EDGES, null)).toBe(EDGES);
    expect(highlightEdges(EDGES, "elsewhere")).toBe(EDGES);
  });

  it("brings out a step's edges, in and out, and fades the rest", () => {
    const [ab, bc, cd] = highlightEdges(EDGES, "b");
    for (const e of [ab, bc]) {
      expect(e.style).toMatchObject({
        stroke: "var(--foreground)",
        opacity: 1,
        strokeWidth: 2,
      });
      expect(e.markerEnd).toMatchObject({ color: "var(--foreground)" });
      expect(e.zIndex).toBe(1);
    }
    expect(cd.style?.opacity).toBeCloseTo(0.15);
    expect(cd.style?.stroke).toBe(MUTED);
  });

  it("keeps a colour an edge already has, such as a running step's", () => {
    const [live] = highlightEdges(
      [edge("a", "b", "var(--status-running)")],
      "b",
    );
    expect(live.style?.stroke).toBe("var(--status-running)");
    expect(live.markerEnd).toMatchObject({ color: "var(--status-running)" });
  });
});
