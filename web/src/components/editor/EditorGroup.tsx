import { Handle, Position, type NodeProps } from "@xyflow/react";
import {
  ChevronDown,
  ChevronRight,
  Layers,
  Pencil,
  Ungroup,
} from "lucide-react";
import type { EditorGroupData } from "./graph";
import { useEditorActions } from "./context";

/**
 * A folded group on the editor canvas: one step standing in for several, with
 * their edges. Clicking it unfolds the group. It is a picture of the steps,
 * not a step, so nothing connects to it and it can't be deleted.
 */
export function EditorGroupNode({ data }: NodeProps) {
  const { name, steps } = data as EditorGroupData;
  return (
    <div
      className="relative h-full w-full cursor-pointer"
      title="Show the steps in this group"
    >
      <Handle
        type="target"
        position={Position.Top}
        isConnectable={false}
        className="!h-2 !w-2 !border-0 !bg-border"
      />
      {/* The second edge behind the card says "several steps". */}
      <div
        className="absolute inset-0 translate-x-1 translate-y-1 rounded-lg border border-border bg-card"
        aria-hidden
      />
      <div className="relative flex h-full items-center gap-2 rounded-lg border border-border bg-card px-3 shadow-sm">
        <Layers className="h-4 w-4 shrink-0 text-accent-orange" />
        <div className="min-w-0 flex-1">
          <div
            className="truncate text-[13px] font-semibold text-card-foreground"
            title={name}
          >
            {name}
          </div>
          <div className="truncate text-[10px] text-muted-foreground">
            Group · {steps.length} step{steps.length === 1 ? "" : "s"}
          </div>
        </div>
        <ChevronRight className="h-4 w-4 shrink-0 text-muted-foreground" />
      </div>
      <Handle
        type="source"
        position={Position.Bottom}
        isConnectable={false}
        className="!h-2 !w-2 !border-0 !bg-border"
      />
    </div>
  );
}

/**
 * The box around an unfolded group's steps. Its header folds the group,
 * renames it, or takes the steps out of it; the rest is see-through to the
 * canvas.
 */
export function EditorGroupBox({ data }: NodeProps) {
  const { name, steps } = data as EditorGroupData;
  const { onToggleGroup, onRenameGroup, onUngroup } = useEditorActions();
  const iconButton =
    "rounded p-1 text-muted-foreground hover:bg-secondary hover:text-foreground";
  return (
    <div className="h-full w-full rounded-xl border border-border bg-muted/40">
      <div className="pointer-events-auto flex items-center gap-0.5 px-1 pt-0.5">
        <button
          type="button"
          className="flex min-w-0 items-center gap-1 rounded-md px-1 py-1 text-[11px] font-medium text-muted-foreground hover:text-foreground"
          title="Fold this group into one step"
          onClick={() => onToggleGroup(name)}
        >
          <ChevronDown className="h-3.5 w-3.5 shrink-0" />
          <span className="truncate">{name}</span>
          <span className="shrink-0 tabular-nums opacity-70">
            {steps.length}
          </span>
        </button>
        <button
          type="button"
          className={`${iconButton} ml-auto`}
          title="Rename this group"
          aria-label={`Rename group ${name}`}
          onClick={() => onRenameGroup(name)}
        >
          <Pencil className="h-3 w-3" />
        </button>
        <button
          type="button"
          className={iconButton}
          title="Ungroup: the steps stay, the box goes"
          aria-label={`Ungroup ${name}`}
          onClick={() => onUngroup(name)}
        >
          <Ungroup className="h-3 w-3" />
        </button>
      </div>
    </div>
  );
}
