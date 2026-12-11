import { createContext, useContext, useState } from "react";
import { Handle, NodeToolbar, Position, type NodeProps } from "@xyflow/react";
import { ChevronDown, ChevronRight, Layers, Loader2 } from "lucide-react";
import { cn } from "@/lib/utils";
import { useNow } from "@/lib/useNow";
import { formatCost } from "@/lib/cost";
import { type GroupData, summarize } from "./layout";
import {
  formatDuration,
  formatTokens,
  statusColor,
  statusLabel,
} from "./format";

/** What a group's own controls do: fold or unfold it, or open one step. */
export interface GroupActions {
  toggle: (name: string) => void;
  openStep: (id: string) => void;
}

export const GroupActionsContext = createContext<GroupActions>({
  toggle: () => {},
  openStep: () => {},
});

/**
 * A folded group: one step standing in for several. It carries their combined
 * status, how many have finished, what is running, and time and cost so far.
 * Clicking it unfolds the group; hovering lists the steps inside, each of
 * which opens directly.
 */
export function GroupNode({ data }: NodeProps) {
  const { name, views } = data as GroupData;
  const [hover, setHover] = useState(false);
  const { openStep } = useContext(GroupActionsContext);
  const live = views.some((v) => v.status === "running");
  const now = useNow(live);
  const s = summarize(views, now);
  const color = statusColor(s.status);
  const running = s.running.length > 0;

  return (
    <div
      className="relative"
      onMouseEnter={() => setHover(true)}
      onMouseLeave={() => setHover(false)}
    >
      <Handle
        type="target"
        position={Position.Left}
        className="!h-2 !w-2 !border-0 !bg-border"
      />
      {/* The second edge behind the card says "several steps". */}
      <div
        className="absolute inset-0 translate-x-1 translate-y-1 rounded-lg border border-border bg-card"
        aria-hidden
      />
      <div
        className={cn(
          "relative flex w-56 cursor-pointer flex-col gap-1.5 rounded-lg border bg-card px-3 py-2 shadow-sm",
          running && "shadow-[0_0_0_3px_var(--status-running)]/20",
        )}
        style={{ borderColor: color, borderWidth: running ? 2 : 1 }}
        title="Show the steps in this group"
      >
        <div className="flex items-center gap-1.5">
          {running ? (
            <Loader2
              className="h-3 w-3 shrink-0 animate-spin"
              style={{ color }}
            />
          ) : (
            <Layers className="h-3 w-3 shrink-0" style={{ color }} />
          )}
          <span className="truncate text-[13px] font-semibold text-card-foreground">
            {name}
          </span>
          <ChevronRight className="ml-auto h-3.5 w-3.5 shrink-0 text-muted-foreground" />
        </div>

        <div className="flex items-center justify-between gap-2 text-[11px] text-muted-foreground">
          <span className="truncate">
            <span style={{ color }}>{statusLabel(s.status)}</span>
            <span className="tabular-nums">
              {" "}
              · {s.done} of {s.total} done
            </span>
          </span>
          {s.elapsed != null && (
            <span className="shrink-0 tabular-nums">
              {formatDuration(s.elapsed)}
            </span>
          )}
        </div>

        <div className="flex items-center justify-between gap-2 text-[10px] text-muted-foreground">
          <span className="min-w-0 truncate font-mono">
            {running
              ? s.running.map((v) => v.id).join(", ")
              : `${s.total} step${s.total === 1 ? "" : "s"}`}
          </span>
          {s.tokens > 0 && (
            <span className="shrink-0 whitespace-nowrap tabular-nums">
              {formatTokens(s.tokens)} tok
              {s.cost > 0 ? ` · ${formatCost(s.cost)}` : ""}
            </span>
          )}
        </div>
      </div>
      <Handle
        type="source"
        position={Position.Right}
        className="!h-2 !w-2 !border-0 !bg-border"
      />

      {/* In the toolbar layer, above every step: a list inside the node would
          sit under whichever step is drawn after this one. Padding, not an
          offset, keeps the pointer inside on the way down to it. */}
      <NodeToolbar isVisible={hover} position={Position.Bottom} offset={0}>
        <div className="w-64 pt-2">
          <ul className="rounded-lg border border-border bg-popover p-1 text-popover-foreground shadow-xl">
            {views.map((v) => (
              <li key={v.id}>
                <button
                  type="button"
                  className="flex w-full items-center gap-2 rounded-md px-2 py-1 text-left text-[11px] hover:bg-accent hover:text-accent-foreground"
                  onClick={(e) => {
                    // The list is this node's as far as React is concerned,
                    // and a click on the node unfolds the group. Opening a
                    // step is not that.
                    e.stopPropagation();
                    openStep(v.id);
                  }}
                >
                  <span
                    className="h-2 w-2 shrink-0 rounded-full"
                    style={{ background: statusColor(v.status) }}
                    aria-hidden
                  />
                  <span className="min-w-0 flex-1 truncate font-mono">
                    {v.id}
                  </span>
                  <span className="shrink-0 text-muted-foreground">
                    {statusLabel(v.status)}
                  </span>
                </button>
              </li>
            ))}
          </ul>
        </div>
      </NodeToolbar>
    </div>
  );
}

/**
 * The box around an unfolded group's steps. Its header names the group and
 * folds it again; the rest is see-through to the canvas.
 */
export function GroupBox({ data }: NodeProps) {
  const { name, views } = data as GroupData;
  const { toggle } = useContext(GroupActionsContext);
  const s = summarize(views, 0);
  return (
    <div className="h-full w-full rounded-xl border border-border bg-muted/40">
      <button
        type="button"
        className="pointer-events-auto flex max-w-full items-center gap-1 rounded-md px-2 py-1 text-[11px] font-medium text-muted-foreground hover:text-foreground"
        title="Fold this group into one step"
        onClick={(e) => {
          e.stopPropagation();
          toggle(name);
        }}
      >
        <ChevronDown className="h-3.5 w-3.5 shrink-0" />
        <span className="truncate">{name}</span>
        <span className="shrink-0 tabular-nums opacity-70">
          {s.done}/{s.total}
        </span>
      </button>
    </div>
  );
}
