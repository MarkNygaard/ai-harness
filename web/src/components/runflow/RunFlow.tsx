import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Background,
  BackgroundVariant,
  Controls,
  ReactFlow,
  useReactFlow,
  type NodeTypes,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import type { NodeView } from "@/types/run";
import { useTheme } from "@/lib/theme";
import { highlightEdges } from "@/lib/edge-highlight";
import { type GroupData, groupsOf, layoutRun, openByDefault } from "./layout";
import { RunNode } from "./RunNode";
import { GroupActionsContext, GroupBox, GroupNode } from "./GroupNode";
import { StepDialog } from "./StepDialog";

const nodeTypes: NodeTypes = {
  run: RunNode,
  foldedGroup: GroupNode,
  groupBox: GroupBox,
};

const FIT = { padding: 0.15 };

/**
 * A view the viewer asked for by folding or unfolding a group: the steps to
 * bring into view, or `null` for the whole graph. `seq` makes each request a
 * new one, so asking twice for the same group moves the view twice.
 */
interface Focus {
  seq: number;
  ids: string[] | null;
}

/**
 * Keep the whole graph in view as steps appear.
 *
 * React Flow's `fitView` prop fits **once**, on first render. A run that is
 * still going gains nodes as it goes, so the view stays fitted to the two or
 * three steps that existed at mount and everything after lands off-screen —
 * which reads as the page opening zoomed in, and only on live runs, which is
 * why it seemed intermittent.
 *
 * Refitting stops the moment the viewer pans or zooms. Someone who has moved
 * the view is looking at something, and yanking it back every time a step
 * finishes would be worse than the bug. `onMoveStart` passes `null` for
 * programmatic moves, so our own fits do not count as interaction.
 */
function FitToSteps({
  signature,
  moved,
  focus,
}: {
  signature: string;
  moved: boolean;
  focus: Focus | null;
}) {
  const { fitView } = useReactFlow();
  // The request already answered, so a later change of steps doesn't replay it.
  const answered = useRef(0);
  useEffect(() => {
    const asked = focus && focus.seq !== answered.current ? focus : null;
    if (!asked && moved) return;
    // After paint: nodes have to be measured before they can be fitted, and on
    // the first render of a freshly-mounted graph they are not yet.
    const frame = requestAnimationFrame(() => {
      if (!asked) {
        void fitView(FIT);
        return;
      }
      answered.current = asked.seq;
      // Unfolding zooms to the group, and no closer than full size; folding
      // goes back to the whole run.
      void fitView({
        padding: asked.ids ? 0.3 : FIT.padding,
        duration: 350,
        maxZoom: 1,
        nodes: asked.ids?.map((id) => ({ id })),
      });
    });
    return () => cancelAnimationFrame(frame);
  }, [signature, moved, focus, fitView]);
  return null;
}

/**
 * Renders the actual executed workflow DAG: one node per step (with live status,
 * elapsed time, provider/model, tokens, hover details) and dependency edges that
 * animate while a downstream step is running. Steps the workflow puts in a
 * group share a box, which folds into a single step.
 */
export function RunFlow({ nodes: views }: { nodes: NodeView[] }) {
  // React Flow paints its own controls and edges, so it has to be told
  // which theme is active rather than inheriting it from the page.
  const { resolved } = useTheme();
  // Groups start folded, apart from the one where something is running or has
  // failed, and follow the run from there. A group the viewer folds or unfolds
  // by hand stays as they left it.
  const [chosen, setChosen] = useState<ReadonlyMap<string, boolean>>(new Map());
  const folded = useMemo(() => {
    const open = openByDefault(views);
    const out = new Set<string>();
    for (const name of groupsOf(views).keys())
      if (!(chosen.get(name) ?? open.has(name))) out.add(name);
    return out;
  }, [views, chosen]);
  const { nodes, edges } = useMemo(
    () => layoutRun(views, folded),
    [views, folded],
  );
  // Pointing at a step brings out what it connects to.
  const [hoverId, setHoverId] = useState<string | null>(null);
  const shownEdges = useMemo(
    () => highlightEdges(edges, hoverId),
    [edges, hoverId],
  );
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [moved, setMoved] = useState(false);
  const [focus, setFocus] = useState<Focus | null>(null);
  const foldedRef = useRef(folded);
  foldedRef.current = folded;
  const viewsRef = useRef(views);
  viewsRef.current = views;
  const toggle = useCallback((name: string) => {
    const unfold = foldedRef.current.has(name);
    setChosen((prev) => new Map(prev).set(name, unfold));
    setFocus((prev) => ({
      seq: (prev?.seq ?? 0) + 1,
      ids: unfold
        ? viewsRef.current.filter((v) => v.group === name).map((v) => v.id)
        : null,
    }));
    // Unfolding is the viewer choosing where to look, so the view stops
    // following the run; folding hands it back.
    setMoved(unfold);
  }, []);
  const groupActions = useMemo(
    () => ({ toggle, openStep: setSelectedId }),
    [toggle],
  );
  // Which steps are on screen. Ids rather than a count, so a step being
  // replaced rather than added still refits.
  const signature = useMemo(() => nodes.map((n) => n.id).join("|"), [nodes]);
  const movedRef = useRef(moved);
  movedRef.current = moved;

  if (views.length === 0) {
    return (
      <div className="flex h-full items-center justify-center text-sm text-muted-foreground">
        No steps to display.
      </div>
    );
  }

  const selected = views.find((v) => v.id === selectedId) ?? null;

  return (
    <GroupActionsContext.Provider value={groupActions}>
      <ReactFlow
        nodes={nodes}
        edges={shownEdges}
        nodeTypes={nodeTypes}
        fitView
        fitViewOptions={FIT}
        onMoveStart={(event) => {
          // `null` is one of our own `fitView` calls; only a real gesture
          // means the viewer has taken over.
          if (event && !movedRef.current) setMoved(true);
        }}
        minZoom={0.2}
        maxZoom={1.5}
        nodesConnectable={false}
        onNodeMouseEnter={(_e, n) => {
          if (n.type !== "groupBox") setHoverId(n.id);
        }}
        onNodeMouseLeave={() => setHoverId(null)}
        onNodeClick={(_e, n) => {
          if (n.type === "run") setSelectedId(n.id);
          else if (n.type === "foldedGroup") toggle((n.data as GroupData).name);
        }}
        colorMode={resolved}
        proOptions={{ hideAttribution: true }}
        className="bg-transparent"
      >
        <Background
          variant={BackgroundVariant.Dots}
          gap={20}
          size={1}
          color="var(--border)"
        />
        <Controls showInteractive={false} className="border-border! bg-card!" />
        <FitToSteps signature={signature} moved={moved} focus={focus} />
      </ReactFlow>
      <StepDialog view={selected} onClose={() => setSelectedId(null)} />
    </GroupActionsContext.Provider>
  );
}
