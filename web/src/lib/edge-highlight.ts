import type { Edge } from "@xyflow/react";

const MUTED = "var(--muted-foreground)";
const STRONG = "var(--foreground)";

/**
 * Bring out the edges of one step: those into and out of `id` are drawn at
 * full strength, above the rest, which fade. In a dense graph this is how you
 * see what a step connects to. An edge that already has a colour of its own
 * (a running step's) keeps it. With no `id` the edges are returned as given.
 */
export function highlightEdges(edges: Edge[], id: string | null): Edge[] {
  if (id == null) return edges;
  if (!edges.some((e) => e.source === id || e.target === id)) return edges;
  return edges.map((e) => {
    const base = Number(e.style?.opacity ?? 1);
    if (e.source !== id && e.target !== id)
      return { ...e, style: { ...e.style, opacity: base * 0.3 } };
    const stroke = e.style?.stroke === MUTED ? STRONG : e.style?.stroke;
    const marker = e.markerEnd;
    return {
      ...e,
      zIndex: 1,
      style: {
        ...e.style,
        stroke,
        opacity: 1,
        strokeWidth: Math.max(2, Number(e.style?.strokeWidth ?? 1)),
      },
      markerEnd:
        marker && typeof marker === "object"
          ? { ...marker, color: marker.color === MUTED ? STRONG : marker.color }
          : marker,
    };
  });
}
