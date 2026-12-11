import { useMemo, useState } from "react";
import { ChevronDown, ChevronRight, Search } from "lucide-react";
import { cn } from "@/lib/utils";
import {
  InputGroup,
  InputGroupAddon,
  InputGroupInput,
} from "@/components/ui/input-group";
import type { EditorNode } from "@/types/authoring";
import { nodeKind } from "@/lib/workflow-yaml";
import { KIND_ICON } from "./EditorNode";

/** A stretch of the outline: one group's steps, or steps outside any group. */
export interface OutlineSection {
  /** The group's name; `null` for steps that are in none. */
  group: string | null;
  steps: EditorNode[];
}

/**
 * The workflow's steps in the order they are written, with each group's steps
 * kept together under the group's first step, and only those matching `query`
 * (in a step's id, or in the name of its group). Pure.
 */
export function outline(nodes: EditorNode[], query: string): OutlineSection[] {
  const q = query.trim().toLowerCase();
  const matches = (n: EditorNode) =>
    !q ||
    n.id.toLowerCase().includes(q) ||
    (n.group ?? "").toLowerCase().includes(q);
  const sections: OutlineSection[] = [];
  const byGroup = new Map<string, OutlineSection>();
  for (const n of nodes) {
    if (!matches(n)) continue;
    if (n.group) {
      let section = byGroup.get(n.group);
      if (!section) {
        section = { group: n.group, steps: [] };
        byGroup.set(n.group, section);
        sections.push(section);
      }
      section.steps.push(n);
      continue;
    }
    const last = sections[sections.length - 1];
    if (last && last.group === null) last.steps.push(n);
    else sections.push({ group: null, steps: [n] });
  }
  return sections;
}

/** The steps that depend on each step: its ways on. */
export function dependents(nodes: EditorNode[]): Map<string, string[]> {
  const out = new Map<string, string[]>();
  for (const n of nodes)
    for (const dep of n.depends_on ?? [])
      out.set(dep, [...(out.get(dep) ?? []), n.id]);
  return out;
}

/**
 * Every step of the workflow as a list: the way to find one in a graph too big
 * to scan. Picking a step selects it and brings it into view; the selected
 * step lists what it runs after and what it leads to, each a way to jump
 * there. Pointing at a row brings out that step's edges on the canvas.
 */
export function Outline({
  nodes,
  folded,
  selectedId,
  onGo,
  onHover,
  onToggleGroup,
}: {
  nodes: EditorNode[];
  /** The groups folded on the canvas. */
  folded: ReadonlySet<string>;
  selectedId: string | null;
  onGo: (id: string) => void;
  onHover: (id: string | null) => void;
  onToggleGroup: (name: string) => void;
}) {
  const [query, setQuery] = useState("");
  const sections = useMemo(() => outline(nodes, query), [nodes, query]);
  const after = useMemo(() => dependents(nodes), [nodes]);
  const shown = sections.reduce((n, s) => n + s.steps.length, 0);

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex-none p-2">
        <InputGroup>
          <InputGroupAddon>
            <Search />
          </InputGroupAddon>
          <InputGroupInput
            type="search"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Find a step"
            aria-label="Find a step"
          />
        </InputGroup>
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-2 pb-2">
        {nodes.length === 0 && (
          <p className="px-2 text-[11px] leading-snug text-muted-foreground">
            No steps yet. Add one from Blocks.
          </p>
        )}
        {nodes.length > 0 && shown === 0 && (
          <p className="px-2 text-[11px] leading-snug text-muted-foreground">
            No step or group matches.
          </p>
        )}
        {sections.map((section, i) => (
          <div key={section.group ?? `-${i}`} className="mb-1">
            {section.group && (
              <button
                type="button"
                className="flex w-full items-center gap-1 rounded-md px-1 py-1 text-left text-[11px] font-medium text-muted-foreground hover:text-foreground"
                title={
                  folded.has(section.group)
                    ? "Folded on the canvas. Click to unfold."
                    : "Click to fold this group into one step on the canvas."
                }
                onClick={() => onToggleGroup(section.group!)}
              >
                {folded.has(section.group) ? (
                  <ChevronRight className="h-3.5 w-3.5 shrink-0" />
                ) : (
                  <ChevronDown className="h-3.5 w-3.5 shrink-0" />
                )}
                <span className="truncate">{section.group}</span>
                <span className="shrink-0 tabular-nums opacity-70">
                  {section.steps.length}
                </span>
              </button>
            )}
            <ul
              className={cn(
                section.group && "ml-2 border-l border-border pl-1",
              )}
            >
              {section.steps.map((n) => {
                const Icon = KIND_ICON[nodeKind(n)];
                const selected = n.id === selectedId;
                return (
                  <li key={n.id}>
                    <button
                      type="button"
                      aria-current={selected || undefined}
                      className={cn(
                        "flex w-full items-center gap-2 rounded-md px-2 py-1 text-left text-[12px] hover:bg-accent hover:text-accent-foreground",
                        selected && "bg-secondary font-medium",
                      )}
                      onClick={() => onGo(n.id)}
                      onMouseEnter={() => onHover(n.id)}
                      onMouseLeave={() => onHover(null)}
                    >
                      <Icon className="h-3.5 w-3.5 shrink-0 text-accent-orange" />
                      <span className="truncate font-mono">
                        {n.id || "(unnamed)"}
                      </span>
                    </button>
                    {selected && (
                      <div className="mb-1 ml-7 flex flex-col gap-0.5 text-[11px]">
                        <Links
                          label="Runs after"
                          ids={n.depends_on ?? []}
                          onGo={onGo}
                          onHover={onHover}
                        />
                        <Links
                          label="Leads to"
                          ids={after.get(n.id) ?? []}
                          onGo={onGo}
                          onHover={onHover}
                        />
                      </div>
                    )}
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
      </div>
    </div>
  );
}

/** The steps on one side of the selected step, each a jump to it. */
function Links({
  label,
  ids,
  onGo,
  onHover,
}: {
  label: string;
  ids: string[];
  onGo: (id: string) => void;
  onHover: (id: string | null) => void;
}) {
  if (ids.length === 0) return null;
  return (
    <div className="flex flex-wrap items-baseline gap-x-1.5 gap-y-0.5">
      <span className="text-muted-foreground">{label}</span>
      {ids.map((id) => (
        <button
          key={id}
          type="button"
          className="truncate font-mono text-foreground underline decoration-border underline-offset-2 hover:decoration-foreground"
          onClick={() => onGo(id)}
          onMouseEnter={() => onHover(id)}
          onMouseLeave={() => onHover(null)}
        >
          {id}
        </button>
      ))}
    </div>
  );
}
